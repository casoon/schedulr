//! Search over **units**: activities that start together move together.
//!
//! The searches in `unifier` change one variable at a time. A unit of several tied activities
//! crosses no gap that way: the first member to leave breaks its ties, and every later step looks
//! worse than going back. Here a step takes a whole unit out, puts it somewhere else and places
//! again whatever had to make room, until everything has a place or the step is taken back. The
//! same steps complete a partial schedule and improve a complete one.
//!
//! Who and what is free is known from the occupancy ([`Placer::plan`]). Every other hard rule is
//! asked from the constraint graph once a unit is in place, and whoever breaks it has to leave
//! too, so no rule needs to be known here.
//!
//! References:
//! - Müller, T., Rudová, H., & Barták, R. (2005). *Minimal perturbation problem in course
//!   timetabling*. PATAT 2004, LNCS 3616, 126-146.
//! - Burke, E. K., & Bykov, Y. (2017). *The late acceptance hill-climbing heuristic*. European
//!   Journal of Operational Research, 258(1), 70-78.

use crate::batch::HoleRule;
use crate::construct::{Attempt, Lcg, Placements, Placer, bucket_of};
use crate::model::ActivityId;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::Instant;
use unifier::propagation::ConstraintId;
use unifier::score::{HardSoftScore, ScoreLevel};
use unifier::solver::{CancellationToken, SharedIncumbent};
use unifier::{ScoreCalculator, VariableId};

/// How many free starts are compared by score before a unit takes one.
const FREE_OPTIONS: usize = 6;

/// How many starts that need others to leave are tried for a unit before it counts as stuck.
const EVICTION_OPTIONS: usize = 4;

/// How many units may have to leave because of rules the occupancy does not know.
const RULE_EVICTIONS: usize = 6;

/// How many units one improving step may place before it is taken back.
const CHAIN_LENGTH: usize = 12;

/// A step is accepted if it is no worse than the state this many steps ago.
const HISTORY: usize = 200;

/// After this many steps without a better state a round of the search ends. The next one starts from
/// the best state and leaves it in another direction: up to [`KICKS`] steps are taken whatever they
/// cost. Around a baseline it starts from the baseline again, unless the round found the best state.
const PATIENCE: usize = 1_000;
const KICKS: usize = 6;

/// How many more activities than before may be away from the baseline while a step is under way.
const DETOUR: usize = 6;

/// The constraints a place free by occupancy cannot break.
const OCCUPANCY_RULES: [&str; 2] = ["NoOverlap", "AlternativeResourceCapacity"];

/// When a search has to end.
pub(crate) struct Stop<'a> {
    pub(crate) deadline: Option<Instant>,
    pub(crate) cancellation: Option<&'a CancellationToken>,
}

impl Stop<'_> {
    fn reached(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
            || self
                .cancellation
                .is_some_and(CancellationToken::is_cancelled)
    }
}

/// One change to the state, and what takes it back.
enum Change {
    Taken(Placements),
    Placed(usize, Vec<(VariableId, i64)>),
}

/// What it takes for a free place to be allowed by every rule.
enum RuleCost {
    Nothing,
    /// Somebody has to leave, at this price or more.
    AtLeast(usize),
    /// Nobody could leave to change it.
    Unpayable,
}

pub(crate) struct UnitSearch<'p, 'a> {
    placer: &'p Placer<'a>,
    state: Attempt,
    /// A value for every variable; a unit without a place keeps its last one.
    values: HashMap<VariableId, i64>,
    /// The values of the placed units only — what the hard rules are asked about.
    placed: HashMap<VariableId, i64>,
    score: HardSoftScore,
    objectives: HashMap<VariableId, Vec<usize>>,
    variables: Vec<Vec<VariableId>>,
    /// Per unit the hard rules about it: all of them, and those the occupancy does not answer.
    rules: Vec<Vec<ConstraintId>>,
    further_rules: Vec<Vec<ConstraintId>>,
    /// Around a baseline, the units that are not where it has them, those without a place included.
    away: BTreeSet<usize>,
    pending: VecDeque<usize>,
    /// How often a unit had to leave: the more often, the more it costs to ask it again.
    evicted: Vec<usize>,
    /// The unit a step is about; it does not leave again within the step.
    pinned: Option<usize>,
    changes: Vec<Change>,
    /// What the search started with.
    start: (Placements, Vec<usize>),
    rng: Lcg,
}

impl<'p, 'a> UnitSearch<'p, 'a> {
    /// Starts with `kept` in place and the `open` units still to be placed.
    pub(crate) fn new(
        placer: &'p Placer<'a>,
        (kept, open): (Placements, Vec<usize>),
        seed: u64,
    ) -> Self {
        let graph = &placer.internal.graph;
        let mut objectives: HashMap<VariableId, Vec<usize>> = HashMap::new();
        for (index, objective) in graph.objectives().iter().enumerate() {
            for &variable in objective.scope() {
                objectives.entry(variable).or_default().push(index);
            }
        }
        let somewhere = |index: usize| {
            let unit = &placer.units[index];
            unit.members.iter().map(move |&(id, offset)| {
                (id, placer.fallback_placement(id, unit.starts[0] + offset))
            })
        };
        let placed: HashMap<VariableId, i64> = kept
            .iter()
            .flat_map(|(id, placement)| placer.values_of(*id, placement))
            .collect();
        let mut values = placed.clone();
        for (id, placement) in open.iter().flat_map(|&index| somewhere(index)) {
            values.extend(placer.values_of(id, &placement));
        }
        let variables: Vec<Vec<VariableId>> = (0..placer.units.len())
            .map(|index| {
                somewhere(index)
                    .flat_map(|(id, placement)| placer.values_of(id, &placement))
                    .map(|(variable, _)| variable)
                    .collect()
            })
            .collect();
        let rules: Vec<Vec<ConstraintId>> = variables
            .iter()
            .map(|variables: &Vec<VariableId>| {
                let rules: BTreeSet<ConstraintId> = variables
                    .iter()
                    .flat_map(|&variable| graph.constraints_for_variable(variable))
                    .copied()
                    .collect();
                rules.into_iter().collect()
            })
            .collect();
        let further_rules = rules
            .iter()
            .map(|rules| {
                rules
                    .iter()
                    .copied()
                    .filter(|&id| {
                        !graph
                            .get_constraint(id)
                            .is_some_and(|rule| OCCUPANCY_RULES.contains(&rule.name()))
                    })
                    .collect()
            })
            .collect();
        let score = ScoreCalculator.calculate_score(graph, &values);
        let mut state = placer.nothing_placed();
        placer.commit(kept.clone(), &mut state);
        let mut search = Self {
            placer,
            state,
            values,
            placed,
            score,
            objectives,
            variables,
            rules,
            further_rules,
            away: BTreeSet::new(),
            pending: open.iter().copied().collect(),
            start: (kept, open),
            evicted: vec![0; placer.units.len()],
            pinned: None,
            changes: Vec::new(),
            rng: Lcg(seed),
        };
        search.find_away();
        search
    }

    /// Places everything that has no place yet, others making room where they have to. Returns
    /// whether that succeeded; if not, the state is the one that left the least over.
    pub(crate) fn complete(&mut self, stop: &Stop<'_>) -> bool {
        self.part_clashing_units();
        let mut best: Option<(usize, Placements, VecDeque<usize>)> = None;
        let mut stuck = 0;
        while let Some(unit) = self.pending.pop_front() {
            self.changes.clear();
            if stop.reached() {
                self.pending.push_front(unit);
                break;
            }
            if self.place(unit) {
                stuck = 0;
            } else {
                self.pending.push_back(unit);
                stuck += 1;
                if stuck >= self.pending.len() {
                    break;
                }
            }
            let left = self.waiting();
            if left > 0 && best.as_ref().is_none_or(|(held, _, _)| left < *held) {
                best = Some((left, self.placements(), self.pending.clone()));
            }
        }
        self.changes.clear();
        if self.pending.is_empty() {
            // So far the score also spoke of the units that had no place.
            self.score = ScoreCalculator.calculate_score(&self.placer.internal.graph, &self.values);
            return self.score.is_feasible();
        }
        if let Some((_, placements, pending)) = best {
            self.restore(placements);
            self.pending = pending;
        }
        false
    }

    /// [`Self::complete`], started over until it succeeds if a rule about holes in a day is among
    /// what has to hold: how the days are cut decides early whether the rest still fits, and no
    /// single step changes that. Ends with the attempt that left the least over.
    pub(crate) fn persist(&mut self, stop: &Stop<'_>) -> bool {
        if self.complete(stop) {
            return true;
        }
        if !self.placer.minds_holes() {
            return false;
        }
        let mut best = (self.waiting(), self.placements(), self.pending.clone());
        while !stop.reached() {
            let (kept, open) = self.start.clone();
            self.restore(kept);
            self.pending = open.into();
            self.evicted.fill(0);
            if self.complete(stop) {
                return true;
            }
            if self.waiting() < best.0 {
                best = (self.waiting(), self.placements(), self.pending.clone());
            }
        }
        self.restore(best.1);
        self.pending = best.2;
        false
    }

    /// How many activities have no place.
    fn waiting(&self) -> usize {
        self.pending.iter().map(|&unit| self.size(unit)).sum()
    }

    /// Moves units until `stop`, keeping what makes the schedule better, and offers every
    /// improvement to `incumbent`. Needs a state in which everything has a place.
    pub(crate) fn improve(&mut self, stop: &Stop<'_>, incumbent: &SharedIncumbent) {
        let movable: Vec<usize> = (0..self.placer.units.len())
            .filter(|&unit| self.is_movable(unit) || self.has_choice(unit))
            .collect();
        incumbent.offer(&self.values, self.score);
        if movable.is_empty() || self.objectives.is_empty() {
            return;
        }
        let mut best = self.score;
        let mut best_placements = self.placements();
        let mut history = vec![self.score; HISTORY];
        let mut step = 0usize;
        // The best of the current round, and how many steps ago that was.
        let mut reached = best;
        let mut since = 0usize;
        let mut found_best = false;
        let mut kicks = 0usize;
        while !stop.reached() {
            step += 1;
            since += 1;
            if since > PATIENCE {
                if found_best || !self.start_over(stop) {
                    self.restore(best_placements.clone());
                    kicks = 1 + self.below(KICKS);
                }
                history.fill(self.score);
                reached = self.score;
                found_best = false;
                since = 0;
            }
            self.changes.clear();
            let before = self.score;
            let slot = step % HISTORY;
            let moved = self.step(&movable);
            let kicked = kicks > 0;
            if moved && (kicked || self.score >= before || self.score >= history[slot]) {
                if kicked {
                    kicks -= 1;
                    history.fill(self.score);
                }
                if self.score > best {
                    best = self.score;
                    best_placements = self.placements();
                    found_best = true;
                    incumbent.offer(&self.values, best);
                }
                if self.score > reached {
                    reached = self.score;
                    since = 0;
                }
            } else {
                self.take_back(0);
                self.score = before;
            }
            history[slot] = self.score;
        }
    }

    /// Completes the baseline once more, on another way. Returns whether that led to a schedule.
    fn start_over(&mut self, stop: &Stop<'_>) -> bool {
        if self.placer.rules.known.is_empty() {
            return false;
        }
        let (kept, open) = self.start.clone();
        self.restore(kept);
        self.pending = open.into();
        self.evicted.fill(0);
        let complete = self.complete(stop);
        self.pending.clear();
        complete
    }

    /// The assignment reached: units without a place go where they break the fewest rules.
    pub(crate) fn into_values(mut self) -> HashMap<VariableId, i64> {
        let graph = &self.placer.internal.graph;
        while let Some(index) = self.pending.pop_front() {
            let unit = &self.placer.units[index];
            let best = unit
                .starts
                .iter()
                .map(|anchor| {
                    let values: Vec<(VariableId, i64)> = unit
                        .members
                        .iter()
                        .flat_map(|&(id, offset)| {
                            let placement = self.placer.fallback_placement(id, anchor + offset);
                            self.placer.values_of(id, &placement)
                        })
                        .collect();
                    self.placed.extend(values.iter().copied());
                    let broken = graph
                        .check_adjacent(&self.placed, &self.variables[index])
                        .len();
                    (broken, values)
                })
                .min_by_key(|&(broken, _)| broken);
            let (_, values) = best.expect("a unit has at least one start");
            self.placed.extend(values.iter().copied());
        }
        self.placed
    }

    /// One improving step: another place for one unit, and a place for everybody it displaces.
    fn step(&mut self, movable: &[usize]) -> bool {
        // Around a baseline the units that left it are the ones worth moving: half the time back
        // to where they were, half the time somewhere else that costs the others less.
        let index = if self.away.is_empty() || self.below(8) == 0 {
            movable[self.below(movable.len())]
        } else {
            let nth = self.below(self.away.len());
            *self.away.iter().nth(nth).expect("below the length")
        };
        let away_before = self.away_size();
        let unit = &self.placer.units[index];
        let home = self.home(index).filter(|_| self.below(2) == 0);
        let anchor = home.unwrap_or_else(|| unit.starts[self.below(unit.starts.len())]);

        for &unit in &self.pending {
            self.evicted[unit] = 0;
        }
        self.pending.clear();
        self.take_out(index);
        let Some((placements, blockers)) =
            self.placer
                .plan(unit, anchor, home.is_some(), &self.state, &mut self.rng)
        else {
            return false;
        };
        self.pinned = Some(index);
        let mut asked = Vec::new();
        let mut done = self.put(index, placements, &blockers);
        let mut placed = 1;
        while done && let Some(next) = self.pending.pop_front() {
            asked.push(next);
            placed += 1;
            done = placed <= CHAIN_LENGTH
                && self.away_size() <= away_before + DETOUR
                && self.place(next);
        }
        self.pinned = None;
        asked.extend(self.pending.drain(..));
        for unit in asked {
            self.evicted[unit] = 0;
        }
        done
    }

    /// Finds a place for a unit without one: the best of a few free ones, or the one that costs
    /// the others least. On failure nothing has changed.
    fn place(&mut self, index: usize) -> bool {
        let unit = &self.placer.units[index];
        let home = self.home(index);
        let mut anchors = unit.starts.clone();
        self.rng.mix(&mut anchors);
        anchors.sort_by_key(|&anchor| Some(anchor) != home);
        let mut free = Vec::new();
        let mut taken = Vec::new();
        for anchor in anchors {
            let Some((placements, blockers)) =
                self.placer
                    .plan(unit, anchor, false, &self.state, &mut self.rng)
            else {
                continue;
            };
            if blockers.is_empty() {
                // A free place that breaks a rule asks somebody to leave as well.
                match self.rule_cost(index, &placements) {
                    RuleCost::Nothing => {
                        let torn = self.placer.holes_torn_by(&placements, &self.state);
                        free.push((Reverse(torn), placements));
                        if home == Some(anchor) || free.len() == FREE_OPTIONS {
                            break;
                        }
                    }
                    RuleCost::AtLeast(cost) => {
                        let cost = cost * (2 + self.below(3));
                        taken.push((cost, placements, blockers));
                    }
                    RuleCost::Unpayable => {}
                }
            } else if blockers.iter().all(|&other| self.may_leave(other)) {
                // Not always the cheapest one: the same choice every time leads the same way.
                let cost: usize = blockers.iter().map(|&other| self.cost(other)).sum();
                let cost = cost * (2 + self.below(3));
                taken.push((cost, placements, blockers));
            }
        }
        if let Some((_, placements)) = free
            .into_iter()
            .max_by_key(|(torn, placements)| (*torn, self.score_with(placements)))
        {
            return self.put(index, placements, &BTreeSet::new());
        }
        taken.sort_by_key(|&(cost, _, _)| cost);
        taken
            .into_iter()
            .take(EVICTION_OPTIONS)
            .any(|(_, placements, blockers)| self.put(index, placements, &blockers))
    }

    /// Puts a unit in place, the `blockers` and whoever breaks a rule with it leaving. On failure
    /// nothing has changed.
    fn put(&mut self, index: usize, placements: Placements, blockers: &BTreeSet<usize>) -> bool {
        let mark = self.changes.len();
        let score = self.score;
        let waiting = self.pending.len();
        if !blockers.iter().all(|&other| self.may_leave(other)) {
            return false;
        }
        for &other in blockers {
            self.evict(other);
        }
        let values = self.values_of(&placements);
        let previous = self.assign(&values);
        self.placed.extend(values);
        self.placer.commit(placements, &mut self.state);
        self.note_away(index);
        self.changes.push(Change::Placed(index, previous));
        if self.clear_rules(index) {
            return true;
        }
        self.take_back(mark);
        self.score = score;
        for other in self.pending.drain(waiting..) {
            self.evicted[other] -= 1;
        }
        false
    }

    /// Lets units leave until the placed `index` breaks no rule.
    fn clear_rules(&mut self, index: usize) -> bool {
        let buckets = self.buckets(index);
        for _ in 0..RULE_EVICTIONS {
            let Some(others) = self.rule_breakers(index, &self.rules[index], &buckets) else {
                return true;
            };
            if others.is_empty() {
                return false;
            }
            let first = self.below(others.len());
            let (before, after) = others.split_at(first);
            let cheapest = after
                .iter()
                .chain(before)
                .copied()
                .min_by_key(|&other| self.cost(other));
            self.evict(cheapest.expect("not empty"));
        }
        self.rule_breakers(index, &self.rules[index], &buckets)
            .is_none()
    }

    /// Who could leave to repair the first rule `index` breaks, or `None` if it breaks none. Many
    /// rules name everybody they are about; those in the same bucket are the ones that count.
    fn rule_breakers(
        &self,
        index: usize,
        rules: &[ConstraintId],
        buckets: &BTreeSet<usize>,
    ) -> Option<Vec<usize>> {
        let internal = self.placer.internal;
        let (id, broken) = rules
            .iter()
            .filter_map(|&id| Some((id, internal.graph.get_constraint(id)?)))
            .find(|(_, rule)| !rule.is_satisfied(&self.placed))?;
        if let Some(rule) = internal.hole_rules.get(&id) {
            return Some(self.hole_closers(index, rule));
        }
        let involved = broken.explain(&self.placed).map_or_else(
            || broken.scope().to_vec(),
            |explanation| explanation.involved,
        );
        let others: BTreeSet<usize> = involved
            .iter()
            .filter_map(|variable| internal.activity_by_variable.get(variable))
            .map(|id| self.placer.unit_of[id])
            .filter(|&other| other != index && self.is_placed(other) && self.may_leave(other))
            .collect();
        let near: Vec<usize> = others
            .iter()
            .copied()
            .filter(|&other| !self.buckets(other).is_disjoint(buckets))
            .collect();
        Some(if near.is_empty() {
            others.into_iter().collect()
        } else {
            near
        })
    }

    /// Who could leave to repair a rule about holes: the activity that needs somebody to be there, if
    /// it is not the one just placed, and otherwise whoever could fill the hole.
    fn hole_closers(&self, index: usize, rule: &HoleRule) -> Vec<usize> {
        let may_go = |other: usize| other != index && self.may_leave(other);
        if let HoleRule::Presence(activity, _) = rule {
            let covered = self.placer.unit_of[activity];
            if may_go(covered) {
                return vec![covered];
            }
        }
        self.placer
            .hole_fillers(rule, &self.state)
            .into_iter()
            .filter(|&other| may_go(other))
            .collect()
    }

    /// Separates kept units that break a rule together: the smaller one leaves.
    fn part_clashing_units(&mut self) {
        for index in 0..self.placer.units.len() {
            while self.is_placed(index)
                && let Some(others) =
                    self.rule_breakers(index, &self.rules[index], &self.buckets(index))
            {
                let smallest = others.into_iter().min_by_key(|&other| self.size(other));
                match smallest {
                    Some(other)
                        if !self.may_leave(index) || self.size(other) <= self.size(index) =>
                    {
                        self.evict(other);
                    }
                    _ if self.may_leave(index) => self.evict(index),
                    _ => break,
                }
            }
        }
        self.changes.clear();
    }

    /// What the rules ask for before `index`, which has no place, may take `placements`.
    fn rule_cost(&mut self, index: usize, placements: &Placements) -> RuleCost {
        self.placed.extend(self.values_of(placements));
        let buckets = placements
            .iter()
            .map(|(_, placement)| bucket_of(&self.placer.rules.buckets, placement.start))
            .collect();
        let cost = match self.rule_breakers(index, &self.further_rules[index], &buckets) {
            None => RuleCost::Nothing,
            Some(others) => others
                .into_iter()
                .map(|other| self.cost(other))
                .min()
                .map_or(RuleCost::Unpayable, RuleCost::AtLeast),
        };
        for variable in &self.variables[index] {
            self.placed.remove(variable);
        }
        cost
    }

    fn evict(&mut self, index: usize) {
        self.take_out(index);
        self.evicted[index] += 1;
        self.pending.push_back(index);
    }

    fn take_out(&mut self, index: usize) {
        let placements = self.placer.units[index]
            .members
            .iter()
            .map(|&(id, _)| (id, self.placer.remove(id, &mut self.state)))
            .collect();
        for variable in &self.variables[index] {
            self.placed.remove(variable);
        }
        self.changes.push(Change::Taken(placements));
        self.note_away(index);
    }

    fn note_away(&mut self, index: usize) {
        if self.placer.rules.known.is_empty() {
            return;
        }
        if self.is_placed(index) && self.is_at_home(index) {
            self.away.remove(&index);
        } else {
            self.away.insert(index);
        }
    }

    fn find_away(&mut self) {
        for index in 0..self.placer.units.len() {
            self.note_away(index);
        }
    }

    fn away_size(&self) -> usize {
        self.away.iter().map(|&index| self.size(index)).sum()
    }

    /// Takes back every change since `mark`. The score is the caller's to restore.
    fn take_back(&mut self, mark: usize) {
        while self.changes.len() > mark {
            match self.changes.pop().expect("longer than the mark") {
                Change::Taken(placements) => {
                    self.placed.extend(self.values_of(&placements));
                    let index = self.placer.unit_of[&placements[0].0];
                    self.placer.commit(placements, &mut self.state);
                    self.note_away(index);
                }
                Change::Placed(index, previous) => {
                    for &(id, _) in &self.placer.units[index].members {
                        self.placer.remove(id, &mut self.state);
                    }
                    for variable in &self.variables[index] {
                        self.placed.remove(variable);
                    }
                    self.values.extend(previous);
                }
            }
        }
    }

    fn placements(&self) -> Placements {
        self.state
            .placements
            .iter()
            .map(|(&id, placement)| (id, placement.clone()))
            .collect()
    }

    fn restore(&mut self, placements: Placements) {
        self.placed = self.values_of(&placements).into_iter().collect();
        self.values.extend(
            self.placed
                .iter()
                .map(|(&variable, &value)| (variable, value)),
        );
        self.score = ScoreCalculator.calculate_score(&self.placer.internal.graph, &self.values);
        self.state = self.placer.nothing_placed();
        self.placer.commit(placements, &mut self.state);
        self.find_away();
    }

    /// Writes `values` with the score following, and returns what they replace.
    fn assign(&mut self, values: &[(VariableId, i64)]) -> Vec<(VariableId, i64)> {
        let objectives = self.placer.internal.graph.objectives();
        let mut previous = Vec::with_capacity(values.len());
        for &(variable, value) in values {
            let old = self.values[&variable];
            previous.push((variable, old));
            if old == value {
                continue;
            }
            for &index in self.objectives.get(&variable).into_iter().flatten() {
                let objective = &objectives[index];
                let change = objective.delta(&mut self.values, variable, value);
                match objective.level() {
                    ScoreLevel::Strong => self.score.strong += change,
                    ScoreLevel::Medium => self.score.medium += change,
                    ScoreLevel::Weak => self.score.weak += change,
                }
                self.score.soft += change;
            }
            self.values.insert(variable, value);
        }
        previous
    }

    /// The score with `placements` made, without making them.
    fn score_with(&mut self, placements: &Placements) -> HardSoftScore {
        let before = self.score;
        let values = self.values_of(placements);
        let previous = self.assign(&values);
        let score = self.score;
        self.values.extend(previous);
        self.score = before;
        score
    }

    fn values_of(&self, placements: &Placements) -> Vec<(VariableId, i64)> {
        placements
            .iter()
            .flat_map(|(id, placement)| self.placer.values_of(*id, placement))
            .collect()
    }

    /// The start the baseline has `index` at, if that is still open to it.
    fn home(&self, index: usize) -> Option<i64> {
        let unit = &self.placer.units[index];
        let (id, offset) = unit.members[0];
        let anchor = self.placer.rules.known.get(&id)?.window.start - offset;
        unit.starts.contains(&anchor).then_some(anchor)
    }

    fn is_at_home(&self, index: usize) -> bool {
        self.placer.units[index].members.iter().all(|(id, _)| {
            let placement = &self.state.placements[id];
            self.placer.rules.known.get(id).is_some_and(|known| {
                known.window.start == placement.start
                    && placement
                        .resources
                        .iter()
                        .all(|resource| known.resources.contains(resource))
                    && placement
                        .participants
                        .iter()
                        .all(|participant| known.participants.contains(participant))
            })
        })
    }

    /// What it costs to ask a unit to leave: a unit that already left the baseline is asked first.
    fn cost(&self, index: usize) -> usize {
        let known = !self.placer.rules.known.is_empty() && !self.away.contains(&index);
        self.size(index) * (1 + self.evicted[index]) * if known { 3 } else { 1 }
    }

    fn may_leave(&self, index: usize) -> bool {
        self.pinned != Some(index) && self.is_movable(index)
    }

    fn is_movable(&self, index: usize) -> bool {
        self.placer.units[index].starts.len() > 1
    }

    fn has_choice(&self, index: usize) -> bool {
        self.placer.units[index]
            .members
            .iter()
            .any(|&(id, _)| self.placer.has_choice(id))
    }

    fn is_placed(&self, index: usize) -> bool {
        let id: ActivityId = self.placer.units[index].members[0].0;
        self.state.placements.contains_key(&id)
    }

    fn buckets(&self, index: usize) -> BTreeSet<usize> {
        self.placer.units[index]
            .members
            .iter()
            .map(|(id, _)| bucket_of(&self.placer.rules.buckets, self.state.placements[id].start))
            .collect()
    }

    fn size(&self, index: usize) -> usize {
        self.placer.units[index].members.len()
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.rng.next() as usize) % bound
    }
}
