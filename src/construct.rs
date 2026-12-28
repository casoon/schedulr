//! Greedy construction over **activities** instead of over variables (timbra plan/61).
//!
//! The construction in `unifier` assigns variable by variable: first a start, at some point later
//! the resource choice of the same activity. On 580 activities it did not get near a feasible
//! schedule that way, while a greedy placement that decides start, resources and participants
//! **together** per activity found one in milliseconds. This module is that placement,
//! domain-free: it knows activities, participants, resources and the relations between them,
//! nothing beyond that.
//!
//! The result is a **starting assignment**, not a result. It need not satisfy every hard rule —
//! it does not know minimum distances, daily loads and no-overlap relations, and whatever could
//! not be placed lies somewhere. The repair in `unifier` (`LocalSearchSolver::repair_from`) builds
//! on it, and only the result of the repair goes through the usual check.

use crate::batch::{InternalCompiled, common_candidates, load_bucket_ranges};
use crate::model::{
    ActivityId, ActivityRelation, Assignment, DayRuleKind, EntityRef, ParticipantId, ResourceId,
    SchedulingProblem, Solution, TimeWindow,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::time::Instant;
use unifier::constraint::PropagationResult;
use unifier::{BucketRange, PropagationEngine, TrailedDomains, VariableId};

/// How many restarts at most. A failed attempt moves the unit that failed to the front for the
/// next one — the order learns, the randomness spreads.
const ATTEMPTS: u32 = 60;

/// How often an attempt may push placed units out to make room, and how many starts it tries for it
/// per unit.
const MAX_EVICTION_STEPS: usize = 400;
const EVICTION_OPTIONS: usize = 8;

/// Above this horizon length the construction gives up: one occupancy array per holder would be
/// too large, and such fine time grids are not what it is built for.
const MAX_HORIZON: i64 = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Holder {
    Participant(ParticipantId),
    Resource(ResourceId),
}

/// Activities whose starts are rigidly tied together (same start, fixed offset) are placed as
/// one unit: `offset` is the distance to the anchor's start.
struct Unit {
    members: Vec<(ActivityId, i64)>,
    /// The anchor starts at which every member gets an allowed start.
    starts: Vec<i64>,
}

/// What the placement decided for an activity.
#[derive(Clone)]
struct Placement {
    start: i64,
    /// The chosen resource per requirement slot.
    resources: Vec<ResourceId>,
    /// The chosen participant per requirement slot.
    participants: Vec<ParticipantId>,
}

/// Deterministic randomness, the same generator as in `unifier` — one seed, one result.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 11
    }

    fn mix<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            let other = (self.next() as usize) % (index + 1);
            items.swap(index, other);
        }
    }
}

/// Occupancy per holder as a counter per time unit across the horizon.
struct Occupancy {
    origin: i64,
    length: usize,
    counts: HashMap<Holder, Vec<u16>>,
}

impl Occupancy {
    fn new(origin: i64, length: usize) -> Self {
        Self {
            origin,
            length,
            counts: HashMap::new(),
        }
    }

    fn range(&self, start: i64, end: i64) -> std::ops::Range<usize> {
        let from = (start - self.origin).clamp(0, self.length as i64) as usize;
        let to = (end - self.origin).clamp(0, self.length as i64) as usize;
        from..to
    }

    fn free(&self, holder: Holder, capacity: u16, start: i64, end: i64) -> bool {
        match self.counts.get(&holder) {
            None => capacity > 0,
            Some(slots) => slots[self.range(start, end)]
                .iter()
                .all(|&count| count < capacity),
        }
    }

    fn take(&mut self, holder: Holder, start: i64, end: i64) {
        let range = self.range(start, end);
        let length = self.length;
        let slots = self.counts.entry(holder).or_insert_with(|| vec![0; length]);
        for count in &mut slots[range] {
            *count = count.saturating_add(1);
        }
    }
}

impl InternalCompiled {
    /// A complete starting assignment of all start, end and selection variables that places the
    /// activities with as few conflicts as possible — or `None` where the construction does not
    /// apply (empty domain after propagation, horizon too long, no activities).
    pub(crate) fn greedy_start(
        &self,
        problem: &SchedulingProblem,
        deadline: Option<Instant>,
    ) -> Option<HashMap<VariableId, i64>> {
        self.greedy_start_from(problem, None, deadline)
    }

    /// Like [`Self::greedy_start`], but around a baseline: what the problem still allows stays
    /// exactly where it is, clashes included, and only the rest is placed — activities the
    /// baseline does not name, and activities it puts where they may no longer be. Activities
    /// tied to one of those move along with it.
    pub(crate) fn greedy_start_from(
        &self,
        problem: &SchedulingProblem,
        baseline: Option<&Solution>,
        deadline: Option<Instant>,
    ) -> Option<HashMap<VariableId, i64>> {
        if self.activities.is_empty() {
            return None;
        }
        let mut domains = TrailedDomains::new(self.graph.domains().clone());
        if PropagationEngine::new().propagate(&self.graph, &mut domains, None)
            == PropagationResult::Conflict
        {
            return None;
        }

        // Allowed starts per activity: whatever propagation left, so including calendar
        // closures, breaks and day boundaries.
        let mut allowed: BTreeMap<ActivityId, Vec<i64>> = BTreeMap::new();
        for (&activity, &(start, _)) in &self.variables {
            let values = domains.get(&start)?.values();
            if values.is_empty() {
                return None;
            }
            allowed.insert(activity, values);
        }
        let origin = self
            .activities
            .values()
            .map(|activity| activity.allowed_window().start)
            .min()?;
        let horizon_end = self
            .activities
            .values()
            .map(|activity| activity.allowed_window().end)
            .max()?;
        if horizon_end - origin > MAX_HORIZON {
            return None;
        }
        let length = usize::try_from(horizon_end - origin).ok()?;

        let units = self.units(problem, &allowed);
        let known: HashMap<ActivityId, &Assignment> = baseline
            .iter()
            .flat_map(|baseline| &baseline.assignments)
            .map(|assignment| (assignment.activity, assignment))
            .collect();
        // When a candidate may not be used. For what an activity needs in any case the domains
        // already say so.
        let closed: HashMap<Holder, Closed<'_>> = problem
            .resources
            .iter()
            .map(|resource| {
                (
                    Holder::Resource(resource.id()),
                    (resource.unavailable_ranges(), resource.blocked_windows()),
                )
            })
            .chain(problem.participants.iter().map(|participant| {
                (
                    Holder::Participant(participant.id()),
                    (
                        participant.unavailable_ranges(),
                        participant.blocked_windows(),
                    ),
                )
            }))
            .filter(|(_, (starts, windows))| !starts.is_empty() || !windows.is_empty())
            .collect();
        let mut held =
            baseline.map_or_else(BTreeMap::new, |baseline| self.held(baseline, &domains));
        held.retain(|&activity, placement| {
            let end = placement.start + self.length(activity);
            self.holders(activity, placement)
                .into_iter()
                .all(|holder| is_open(&closed, holder, placement.start, end))
        });
        // A unit stays only as a whole, with its members at the distances the relations ask for.
        let (kept, open): (Vec<usize>, Vec<usize>) = (0..units.len()).partition(|&index| {
            let mut anchors = units[index]
                .members
                .iter()
                .map(|(id, offset)| held.get(id).map(|placement| placement.start - offset));
            let first = anchors.next().flatten();
            first.is_some() && anchors.all(|anchor| anchor == first)
        });
        let kept: Vec<(ActivityId, Placement)> = kept
            .iter()
            .flat_map(|&index| &units[index].members)
            .map(|(id, _)| (*id, held[id].clone()))
            .collect();
        let frame = (origin, length);
        let capacities: HashMap<ResourceId, u16> = problem
            .resources
            .iter()
            .map(|resource| {
                (
                    resource.id(),
                    u16::try_from(resource.capacity()).unwrap_or(u16::MAX),
                )
            })
            .collect();
        let choice_group: HashMap<ActivityId, usize> = problem
            .participant_choice_groups
            .iter()
            .enumerate()
            .flat_map(|(index, group)| group.activities.iter().map(move |&id| (id, index)))
            .collect();
        let group_candidates: Vec<BTreeSet<ParticipantId>> = problem
            .participant_choice_groups
            .iter()
            .map(|group| common_candidates(group, &self.selected_participants))
            .collect();
        // Two blocks of the same group that touch read as one longer block. Avoiding that is
        // only right where no allowed shape requires a block longer than the activities
        // themselves — otherwise exactly that merging is required.
        let pattern_group: HashMap<ActivityId, usize> = problem
            .bucket_load_patterns
            .iter()
            .enumerate()
            .filter(|(_, pattern)| pattern.is_active())
            .filter(|(_, pattern)| {
                let longest_activity = pattern
                    .activities
                    .iter()
                    .filter_map(|id| self.activities.get(id))
                    .map(|activity| activity.duration())
                    .max()
                    .unwrap_or(0);
                pattern
                    .allowed
                    .iter()
                    .flatten()
                    .all(|&block| block <= longest_activity)
            })
            .flat_map(|(index, pattern)| pattern.activities.iter().map(move |&id| (id, index)))
            .collect();
        // Per activity the start upper bounds it counts towards (index, bound).
        let mut start_limits: HashMap<ActivityId, Vec<(usize, u64)>> = HashMap::new();
        for (index, rule) in problem.maximum_bucket_starts.iter().enumerate() {
            for &activity in &rule.activities {
                start_limits
                    .entry(activity)
                    .or_default()
                    .push((index, rule.limit));
            }
        }
        // Holders that may only be active in a few buckets.
        let active_limits: HashMap<Holder, usize> = problem
            .maximum_active_buckets
            .iter()
            .filter_map(|rule| {
                let holder = match rule.entity {
                    EntityRef::Participant(participant) => Holder::Participant(participant),
                    EntityRef::Resource(resource) => Holder::Resource(resource),
                    // An activity is never "active on days" — the rule speaks about holders.
                    EntityRef::Activity(_) => return None,
                };
                Some((holder, usize::try_from(rule.limit).unwrap_or(usize::MAX)))
            })
            .collect();
        let activity_list: Vec<_> = self.activities.values().cloned().collect();
        let buckets = load_bucket_ranges(problem, &activity_list);

        // A free run every day, wherever it fits in the window: (window start, end, length).
        let mut breaks: HashMap<Holder, Vec<(i64, i64, i64)>> = HashMap::new();
        for rule in problem
            .day_rules
            .iter()
            .filter(|rule| rule.penalty.is_none())
        {
            let DayRuleKind::FreeRunWithin {
                start_offset,
                end_offset,
                min_run,
            } = rule.kind
            else {
                continue;
            };
            let holder = match rule.entity {
                EntityRef::Participant(participant) => Holder::Participant(participant),
                EntityRef::Resource(resource) => Holder::Resource(resource),
                EntityRef::Activity(_) => continue,
            };
            let min_run = i64::try_from(min_run).unwrap_or(i64::MAX);
            breaks
                .entry(holder)
                .or_default()
                .extend(buckets.iter().map(|bucket| {
                    (
                        bucket.start + start_offset,
                        (bucket.start + end_offset).min(bucket.end),
                        min_run,
                    )
                }));
        }

        // Tightest unit first: little start choice, many members, long duration.
        let mut order = open;
        let mut rng = Lcg(0x5eed_c0de);
        rng.mix(&mut order);
        order.sort_by_key(|&index| {
            let unit = &units[index];
            let duration: u64 = unit
                .members
                .iter()
                .map(|(id, _)| self.activities[id].duration())
                .sum();
            (
                unit.starts.len(),
                std::cmp::Reverse(unit.members.len()),
                std::cmp::Reverse(duration),
            )
        });

        let rules = Rules {
            capacities: &capacities,
            choice_group: &choice_group,
            group_candidates: &group_candidates,
            pattern_group: &pattern_group,
            start_limits: &start_limits,
            active_limits: &active_limits,
            buckets: &buckets,
            breaks: &breaks,
            closed: &closed,
            known: &known,
        };
        if baseline.is_some() {
            return Some(self.place_around(&units, &kept, &order, &rules, frame, deadline));
        }
        // Half the time for plain attempts, the rest for making room for what they leave over.
        let now = Instant::now();
        let halfway = deadline.map(|deadline| now + deadline.saturating_duration_since(now) / 2);
        let mut best: Option<(Vec<usize>, BTreeMap<ActivityId, Placement>)> = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 && halfway.is_some_and(|halfway| Instant::now() >= halfway) {
                break;
            }
            let mut rng = Lcg(0x5eed_c0de ^ u64::from(attempt).wrapping_mul(0x9e37_79b9));
            let mut state = Attempt::new(frame);
            let mut failed: Vec<usize> = Vec::new();
            for &index in &order {
                let unit = &units[index];
                let mut starts = unit.starts.clone();
                rng.mix(&mut starts);
                let placed = starts
                    .iter()
                    .find_map(|&anchor| self.try_place(unit, anchor, &state, &rules, &mut rng));
                match placed {
                    Some(placements) => self.commit(placements, &mut state, &rules),
                    None => {
                        failed.push(index);
                        // Put it somewhere, but do not occupy: the repair moves it, and the
                        // remaining units are not displaced by it.
                        let anchor = starts[0];
                        for &(activity, offset) in &unit.members {
                            let placement =
                                self.fallback_placement(activity, anchor + offset, &known);
                            state.placements.insert(activity, placement);
                        }
                    }
                }
            }
            let first_failure = failed.first().copied();
            if best
                .as_ref()
                .is_none_or(|(held, _)| failed.len() < held.len())
            {
                best = Some((failed, state.placements));
            }
            let Some(failed) = first_failure else {
                break;
            };
            order.retain(|&index| index != failed);
            order.insert(0, failed);
        }

        let (failed, placements) = best?;
        if failed.is_empty() {
            return Some(self.to_assignment(&placements));
        }
        let left_over: HashSet<ActivityId> = failed
            .iter()
            .flat_map(|&index| &units[index].members)
            .map(|&(id, _)| id)
            .collect();
        let placed: Vec<(ActivityId, Placement)> = placements
            .into_iter()
            .filter(|(id, _)| !left_over.contains(id))
            .collect();
        Some(self.place_around(&units, &placed, &failed, &rules, frame, deadline))
    }

    /// Places the `open` units around the `kept` placements. Where nothing is free, a unit takes the
    /// place of others and those are placed again — the chain a full plan needs, in whole units.
    /// Of several attempts the one with the fewest violations wins, then the fewest moves.
    fn place_around(
        &self,
        units: &[Unit],
        kept: &[(ActivityId, Placement)],
        open: &[usize],
        rules: &Rules<'_>,
        frame: (i64, usize),
        deadline: Option<Instant>,
    ) -> HashMap<VariableId, i64> {
        let unit_of: HashMap<ActivityId, usize> = units
            .iter()
            .enumerate()
            .flat_map(|(index, unit)| unit.members.iter().map(move |&(id, _)| (id, index)))
            .collect();
        let late = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
        let attempts = if open.is_empty() { 1 } else { ATTEMPTS };
        let mut best: Option<((usize, usize), HashMap<VariableId, i64>)> = None;
        for attempt in 0..attempts {
            if attempt > 0 && late() {
                break;
            }
            let mut rng = Lcg(0x5eed_c0de ^ u64::from(attempt).wrapping_mul(0x9e37_79b9));
            let mut state = Attempt::new(frame);
            self.commit(kept.to_vec(), &mut state, rules);
            let mut pending: VecDeque<usize> = open.iter().copied().collect();
            let mut evicted = vec![0usize; units.len()];
            let mut unplaced = Vec::new();
            let mut steps = 0;
            while let Some(index) = pending.pop_front() {
                let unit = &units[index];
                let mut starts = unit.starts.clone();
                rng.mix(&mut starts);
                // Where the baseline has the unit comes first; it may only lack a resource.
                starts.sort_by_key(|&anchor| !rules.is_known_start(unit, anchor));
                if let Some(placements) = starts
                    .iter()
                    .find_map(|&anchor| self.try_place(unit, anchor, &state, rules, &mut rng))
                {
                    self.commit(placements, &mut state, rules);
                    continue;
                }
                steps += 1;
                if steps > MAX_EVICTION_STEPS || late() {
                    unplaced.push((index, starts[0]));
                    continue;
                }
                let mut options: Vec<(usize, i64, BTreeSet<usize>)> = starts
                    .iter()
                    .filter_map(|&anchor| {
                        let blockers = self.blockers(unit, anchor, &state, rules, &unit_of);
                        let movable = blockers.iter().all(|&other| units[other].starts.len() > 1);
                        // Who was pushed out before costs more, so two units do not trade places
                        // forever.
                        let cost = blockers
                            .iter()
                            .map(|&other| units[other].members.len() * (1 + evicted[other]))
                            .sum();
                        (movable && !blockers.is_empty()).then_some((cost, anchor, blockers))
                    })
                    .collect();
                options.sort_by_key(|&(cost, _, _)| cost);
                let fallback = options.first().map_or(starts[0], |&(_, anchor, _)| anchor);
                let taken =
                    options
                        .into_iter()
                        .take(EVICTION_OPTIONS)
                        .find_map(|(_, anchor, blockers)| {
                            let mut without = Attempt::new(frame);
                            let staying = state
                                .placements
                                .iter()
                                .filter(|(id, _)| !blockers.contains(&unit_of[*id]))
                                .map(|(&id, placement)| (id, placement.clone()))
                                .collect();
                            self.commit(staying, &mut without, rules);
                            let placements =
                                self.try_place(unit, anchor, &without, rules, &mut rng)?;
                            self.commit(placements, &mut without, rules);
                            Some((without, blockers))
                        });
                let Some((without, blockers)) = taken else {
                    unplaced.push((index, fallback));
                    continue;
                };
                state = without;
                for other in blockers {
                    evicted[other] += 1;
                    pending.push_back(other);
                }
            }
            for (index, anchor) in unplaced {
                for &(activity, offset) in &units[index].members {
                    let placement = self.fallback_placement(activity, anchor + offset, rules.known);
                    state.placements.insert(activity, placement);
                }
            }
            let moved = state
                .placements
                .iter()
                .filter(|(id, placement)| {
                    rules
                        .known
                        .get(id)
                        .is_some_and(|known| known.window.start != placement.start)
                })
                .count();
            let assignment = self.to_assignment(&state.placements);
            let proposed: Vec<(VariableId, i64)> = assignment
                .iter()
                .map(|(&variable, &value)| (variable, value))
                .collect();
            let violations = self
                .graph
                .check_incremental(&HashMap::new(), &proposed)
                .len();
            if best
                .as_ref()
                .is_none_or(|(held, _)| (violations, moved) < *held)
            {
                best = Some(((violations, moved), assignment));
            }
            if matches!(best, Some(((0, 0), _))) {
                break;
            }
        }
        best.expect("the first attempt always runs").1
    }

    /// The units that hold what `unit` needs at `anchor`.
    fn blockers(
        &self,
        unit: &Unit,
        anchor: i64,
        state: &Attempt,
        rules: &Rules<'_>,
        unit_of: &HashMap<ActivityId, usize>,
    ) -> BTreeSet<usize> {
        let mut blockers = BTreeSet::new();
        for &(activity, offset) in &unit.members {
            let start = anchor + offset;
            let end = start + self.length(activity);
            let is_free = |holder: Holder| {
                state
                    .occupancy
                    .free(holder, rules.capacity(holder), start, end)
            };
            let mut needed: Vec<Holder> = self
                .fixed_holders(activity)
                .into_iter()
                .filter(|&holder| !is_free(holder))
                .collect();
            let known = rules.known.get(&activity);
            // A slot with a free candidate asks nobody to leave; otherwise the baseline's choice
            // is the one to clear, unless it is not available then. Where no candidate is,
            // nobody's leaving helps.
            for slot in self.selected_resources.get(&activity).into_iter().flatten() {
                let open: Vec<ResourceId> = slot
                    .iter()
                    .map(|&(id, _)| id)
                    .filter(|&id| is_open(rules.closed, Holder::Resource(id), start, end))
                    .collect();
                if !open.iter().any(|&id| is_free(Holder::Resource(id))) {
                    let wanted = open
                        .iter()
                        .find(|id| known.is_some_and(|known| known.resources.contains(id)))
                        .or(open.first());
                    let Some(&wanted) = wanted else {
                        return BTreeSet::new();
                    };
                    needed.push(Holder::Resource(wanted));
                }
            }
            for slot in self
                .selected_participants
                .get(&activity)
                .into_iter()
                .flatten()
            {
                let open: Vec<ParticipantId> = slot
                    .iter()
                    .map(|&(id, _)| id)
                    .filter(|&id| is_open(rules.closed, Holder::Participant(id), start, end))
                    .collect();
                if !open.iter().any(|&id| is_free(Holder::Participant(id))) {
                    let wanted = open
                        .iter()
                        .find(|id| known.is_some_and(|known| known.participants.contains(id)))
                        .or(open.first());
                    let Some(&wanted) = wanted else {
                        return BTreeSet::new();
                    };
                    needed.push(Holder::Participant(wanted));
                }
            }
            if needed.is_empty() {
                continue;
            }
            for (&other, placement) in &state.placements {
                if placement.start < end
                    && start < placement.start + self.length(other)
                    && self
                        .holders(other, placement)
                        .iter()
                        .any(|holder| needed.contains(holder))
                {
                    blockers.insert(unit_of[&other]);
                }
            }
        }
        // A break the unit would close needs one free run back: the one the fewest units hold.
        let own: Vec<(Holder, i64, i64)> = unit
            .members
            .iter()
            .flat_map(|&(activity, offset)| {
                let start = anchor + offset;
                let end = start + self.length(activity);
                self.fixed_holders(activity)
                    .into_iter()
                    .map(move |holder| (holder, start, end))
            })
            .collect();
        for &(holder, _, _) in &own {
            for (from, to, run) in rules.lost_breaks(holder, &own, &state.occupancy) {
                let in_the_way = (from..=to - run)
                    .filter(|&start| !overlaps(&own, holder, start, start + run))
                    .map(|start| {
                        state
                            .placements
                            .iter()
                            .filter(|(id, placement)| {
                                placement.start < start + run
                                    && start < placement.start + self.length(**id)
                                    && self.holders(**id, placement).contains(&holder)
                            })
                            .map(|(id, _)| unit_of[id])
                            .collect::<BTreeSet<usize>>()
                    })
                    .min_by_key(|units| units.difference(&blockers).count());
                blockers.extend(in_the_way.into_iter().flatten());
            }
        }
        blockers
    }

    fn length(&self, activity: ActivityId) -> i64 {
        i64::try_from(self.activities[&activity].duration()).unwrap_or(0)
    }

    /// Everybody and everything a placed activity occupies.
    fn holders(&self, activity: ActivityId, placement: &Placement) -> Vec<Holder> {
        let mut holders = self.fixed_holders(activity);
        holders.extend(placement.resources.iter().map(|&r| Holder::Resource(r)));
        holders.extend(
            placement
                .participants
                .iter()
                .map(|&p| Holder::Participant(p)),
        );
        holders
    }

    /// The baseline placements the narrowed domains still allow: a start left to the activity and
    /// one candidate per requirement slot.
    fn held(
        &self,
        baseline: &Solution,
        domains: &TrailedDomains,
    ) -> BTreeMap<ActivityId, Placement> {
        let values = self.assignment_map(baseline);
        let allows = |variable: VariableId| {
            values.get(&variable).is_some_and(|&value| {
                domains
                    .get(&variable)
                    .is_some_and(|domain| domain.contains(value))
            })
        };
        self.variables
            .iter()
            .filter(|(_, (start, end))| allows(*start) && allows(*end))
            .filter_map(|(&activity, (start, _))| {
                Some((
                    activity,
                    Placement {
                        start: values[start],
                        resources: chosen(self.selected_resources.get(&activity), &values, allows)?,
                        participants: chosen(
                            self.selected_participants.get(&activity),
                            &values,
                            allows,
                        )?,
                    },
                ))
            })
            .collect()
    }

    /// Joins activities via `SameStart` and `FixedOffset` into units with fixed offsets.
    /// Hard relations only: the search may also give up a preferred simultaneity.
    fn units(
        &self,
        problem: &SchedulingProblem,
        allowed: &BTreeMap<ActivityId, Vec<i64>>,
    ) -> Vec<Unit> {
        let mut edges: HashMap<ActivityId, Vec<(ActivityId, i64)>> = HashMap::new();
        for relation in problem.relations.iter().filter(|r| r.penalty.is_none()) {
            let offset = match relation.relation {
                ActivityRelation::SameStart => 0,
                ActivityRelation::FixedOffset { offset } => offset,
                _ => continue,
            };
            if !allowed.contains_key(&relation.first) || !allowed.contains_key(&relation.second) {
                continue;
            }
            edges
                .entry(relation.first)
                .or_default()
                .push((relation.second, offset));
            edges
                .entry(relation.second)
                .or_default()
                .push((relation.first, -offset));
        }
        let mut seen: HashSet<ActivityId> = HashSet::new();
        let mut units = Vec::new();
        for &root in allowed.keys() {
            if !seen.insert(root) {
                continue;
            }
            let mut members = vec![(root, 0i64)];
            let mut queue = VecDeque::from([(root, 0i64)]);
            while let Some((current, offset)) = queue.pop_front() {
                for &(next, delta) in edges.get(&current).into_iter().flatten() {
                    if seen.insert(next) {
                        members.push((next, offset + delta));
                        queue.push_back((next, offset + delta));
                    }
                }
            }
            let member_sets: Vec<(HashSet<i64>, i64)> = members
                .iter()
                .map(|(id, offset)| (allowed[id].iter().copied().collect(), *offset))
                .collect();
            let starts = allowed[&root]
                .iter()
                .copied()
                .filter(|&anchor| {
                    member_sets
                        .iter()
                        .all(|(set, offset)| set.contains(&(anchor + offset)))
                })
                .collect::<Vec<_>>();
            // Without a common start the unit can still be placed — just not conflict-free.
            let starts = if starts.is_empty() {
                allowed[&root].clone()
            } else {
                starts
            };
            units.push(Unit { members, starts });
        }
        units
    }

    /// The fixed holders of an activity: participants (including those from resolved groups),
    /// required participants and required resources.
    fn fixed_holders(&self, activity: ActivityId) -> Vec<Holder> {
        let mut holders: Vec<Holder> = self.activities[&activity]
            .participants()
            .iter()
            .map(|&participant| Holder::Participant(participant))
            .collect();
        holders.extend(
            self.fixed_participants
                .get(&activity)
                .into_iter()
                .flatten()
                .map(|&participant| Holder::Participant(participant)),
        );
        holders.extend(
            self.fixed_resources
                .get(&activity)
                .into_iter()
                .flatten()
                .map(|&resource| Holder::Resource(resource)),
        );
        holders.sort_unstable();
        holders.dedup();
        holders
    }

    fn try_place(
        &self,
        unit: &Unit,
        anchor: i64,
        state: &Attempt,
        rules: &Rules<'_>,
        rng: &mut Lcg,
    ) -> Option<Vec<(ActivityId, Placement)>> {
        let Rules {
            choice_group,
            group_candidates,
            pattern_group,
            start_limits,
            active_limits,
            buckets,
            known,
            ..
        } = *rules;
        // Whether a holder may still become active in this bucket: already active, or room left.
        let mut opened: HashMap<Holder, Vec<usize>> = HashMap::new();
        let may_be_active =
            |opened: &HashMap<Holder, Vec<usize>>, holder: Holder, bucket: usize| {
                let Some(&limit) = active_limits.get(&holder) else {
                    return true;
                };
                let used = state.active.get(&holder);
                if used.is_some_and(|set| set.contains(&bucket))
                    || opened.get(&holder).is_some_and(|new| new.contains(&bucket))
                {
                    return true;
                }
                used.map_or(0, BTreeSet::len) + opened.get(&holder).map_or(0, Vec::len) < limit
            };
        // Starts this unit itself already claims per (rule, day).
        let mut own_starts: HashMap<(usize, usize), u64> = HashMap::new();
        // What this unit itself already occupies: two members may not share a holder.
        let mut own: Vec<(Holder, i64, i64)> = Vec::new();
        let capacity = |holder: Holder| rules.capacity(holder);
        let mut result = Vec::with_capacity(unit.members.len());
        for &(activity, offset) in &unit.members {
            let start = anchor + offset;
            let end = start + i64::try_from(self.activities[&activity].duration()).ok()?;
            let bucket = bucket_of(buckets, start);
            for holder in self.fixed_holders(activity) {
                if !state.occupancy.free(holder, capacity(holder), start, end)
                    || overlaps(&own, holder, start, end)
                    || !may_be_active(&opened, holder, bucket)
                {
                    return None;
                }
                own.push((holder, start, end));
                opened.entry(holder).or_default().push(bucket);
            }
            for &(rule, limit) in start_limits.get(&activity).into_iter().flatten() {
                let key = (rule, day_of(buckets, start));
                let used = state.starts.get(&key).copied().unwrap_or(0)
                    + own_starts.get(&key).copied().unwrap_or(0);
                if used >= limit {
                    return None;
                }
                *own_starts.entry(key).or_default() += 1;
            }
            if let Some(&pattern) = pattern_group.get(&activity) {
                let bucket = bucket_of(buckets, start);
                let touches = state
                    .pattern_blocks
                    .get(&(pattern, bucket))
                    .into_iter()
                    .flatten()
                    .any(|&(from, to)| start <= to && from <= end);
                if touches {
                    return None;
                }
            }
            let mut resources = Vec::new();
            for slot in self.selected_resources.get(&activity).into_iter().flatten() {
                let mut candidates: Vec<ResourceId> =
                    slot.iter().map(|&(resource, _)| resource).collect();
                rng.mix(&mut candidates);
                if let Some(known) = known.get(&activity) {
                    candidates.sort_by_key(|resource| !known.resources.contains(resource));
                }
                let resource = candidates.into_iter().find(|&resource| {
                    let holder = Holder::Resource(resource);
                    state.occupancy.free(holder, capacity(holder), start, end)
                        && is_open(rules.closed, holder, start, end)
                        && !overlaps(&own, holder, start, end)
                        && may_be_active(&opened, holder, bucket)
                })?;
                own.push((Holder::Resource(resource), start, end));
                opened
                    .entry(Holder::Resource(resource))
                    .or_default()
                    .push(bucket);
                resources.push(resource);
            }
            let mut participants = Vec::new();
            // Whom a choice group may still pick: what it settled on, before that everyone all its
            // activities could take.
            let agreed = choice_group
                .get(&activity)
                .map(|group| state.chosen.get(group).unwrap_or(&group_candidates[*group]));
            for slot in self
                .selected_participants
                .get(&activity)
                .into_iter()
                .flatten()
            {
                let mut options: Vec<ParticipantId> =
                    slot.iter().map(|&(participant, _)| participant).collect();
                if let Some(agreed) = agreed
                    && options.iter().any(|option| agreed.contains(option))
                {
                    options.retain(|option| agreed.contains(option));
                }
                rng.mix(&mut options);
                options.sort_by_key(|option| {
                    (
                        known
                            .get(&activity)
                            .is_none_or(|known| !known.participants.contains(option)),
                        state.load.get(option).copied().unwrap_or(0),
                    )
                });
                let picked = options.into_iter().find(|&option| {
                    let holder = Holder::Participant(option);
                    state.occupancy.free(holder, 1, start, end)
                        && is_open(rules.closed, holder, start, end)
                        && !overlaps(&own, holder, start, end)
                        && may_be_active(&opened, holder, bucket)
                })?;
                own.push((Holder::Participant(picked), start, end));
                opened
                    .entry(Holder::Participant(picked))
                    .or_default()
                    .push(bucket);
                participants.push(picked);
            }
            result.push((
                activity,
                Placement {
                    start,
                    resources,
                    participants,
                },
            ));
        }
        own.iter()
            .all(|&(holder, _, _)| rules.lost_breaks(holder, &own, &state.occupancy).is_empty())
            .then_some(result)
    }

    fn commit(
        &self,
        placements: Vec<(ActivityId, Placement)>,
        state: &mut Attempt,
        rules: &Rules<'_>,
    ) {
        let Rules {
            choice_group,
            group_candidates,
            pattern_group,
            start_limits,
            active_limits,
            buckets,
            ..
        } = *rules;
        for (activity, placement) in placements {
            let duration = self.length(activity);
            let (start, end) = (placement.start, placement.start + duration);
            let bucket = bucket_of(buckets, start);
            for holder in self.holders(activity, &placement) {
                if active_limits.contains_key(&holder) {
                    state.active.entry(holder).or_default().insert(bucket);
                }
            }
            for holder in self.fixed_holders(activity) {
                state.occupancy.take(holder, start, end);
            }
            for &resource in &placement.resources {
                state.occupancy.take(Holder::Resource(resource), start, end);
            }
            for &participant in &placement.participants {
                state
                    .occupancy
                    .take(Holder::Participant(participant), start, end);
                *state.load.entry(participant).or_default() += duration;
            }
            if let Some(&group) = choice_group.get(&activity) {
                state.chosen.entry(group).or_insert_with(|| {
                    placement
                        .participants
                        .iter()
                        .copied()
                        .filter(|participant| group_candidates[group].contains(participant))
                        .collect()
                });
            }
            for &(rule, _) in start_limits.get(&activity).into_iter().flatten() {
                *state
                    .starts
                    .entry((rule, day_of(buckets, start)))
                    .or_default() += 1;
            }
            if let Some(&pattern) = pattern_group.get(&activity) {
                state
                    .pattern_blocks
                    .entry((pattern, bucket_of(buckets, start)))
                    .or_default()
                    .push((start, end));
            }
            state.placements.insert(activity, placement);
        }
    }

    /// A placement without regard to conflicts: the baseline's candidate per slot, or the first.
    fn fallback_placement(
        &self,
        activity: ActivityId,
        start: i64,
        known: &HashMap<ActivityId, &Assignment>,
    ) -> Placement {
        let known = known.get(&activity);
        Placement {
            start,
            resources: preferred(
                self.selected_resources.get(&activity),
                known.map_or(&[], |known| &known.resources),
            ),
            participants: preferred(
                self.selected_participants.get(&activity),
                known.map_or(&[], |known| &known.participants),
            ),
        }
    }

    /// Translates the placements into values for start, end and selection variables. Whatever
    /// is missing here, `repair_from` sets itself.
    fn to_assignment(
        &self,
        placements: &BTreeMap<ActivityId, Placement>,
    ) -> HashMap<VariableId, i64> {
        let mut assignment = HashMap::new();
        for (activity, placement) in placements {
            let Some(&(start, end)) = self.variables.get(activity) else {
                continue;
            };
            let duration = i64::try_from(self.activities[activity].duration()).unwrap_or(0);
            assignment.insert(start, placement.start);
            assignment.insert(end, placement.start + duration);
            for (slot, chosen) in self
                .selected_resources
                .get(activity)
                .into_iter()
                .flatten()
                .zip(&placement.resources)
            {
                for &(resource, presence) in slot {
                    assignment.insert(presence, i64::from(resource == *chosen));
                }
            }
            for (slot, chosen) in self
                .selected_participants
                .get(activity)
                .into_iter()
                .flatten()
                .zip(&placement.participants)
            {
                for &(participant, presence) in slot {
                    assignment.insert(presence, i64::from(participant == *chosen));
                }
            }
        }
        assignment
    }
}

/// The state of one attempt.
struct Attempt {
    occupancy: Occupancy,
    /// Per (block-shape group, bucket) the placed blocks — two blocks of the same group may not
    /// touch within a bucket, otherwise they would read as one longer block.
    pattern_blocks: HashMap<(usize, usize), Vec<(i64, i64)>>,
    /// Per (start upper bound, day), how many activities already start there.
    starts: HashMap<(usize, usize), u64>,
    /// Per holder with a bucket limit, the buckets in which it is already active.
    active: HashMap<Holder, BTreeSet<usize>>,
    /// Whom each choice group settled on: the shared candidates its first placed activity took.
    chosen: HashMap<usize, BTreeSet<ParticipantId>>,
    /// Occupied time per selectable participant, so that the choice spreads out.
    load: HashMap<ParticipantId, i64>,
    placements: BTreeMap<ActivityId, Placement>,
}

impl Attempt {
    /// Nothing placed yet, on a horizon of (origin, length).
    fn new((origin, length): (i64, usize)) -> Self {
        Self {
            occupancy: Occupancy::new(origin, length),
            pattern_blocks: HashMap::new(),
            starts: HashMap::new(),
            active: HashMap::new(),
            chosen: HashMap::new(),
            load: HashMap::new(),
            placements: BTreeMap::new(),
        }
    }
}

/// The rules an attempt observes while placing — bundled, because every placement needs all of
/// them.
#[derive(Clone, Copy)]
struct Rules<'a> {
    capacities: &'a HashMap<ResourceId, u16>,
    choice_group: &'a HashMap<ActivityId, usize>,
    /// Per choice group, the participants all its activities could take.
    group_candidates: &'a [BTreeSet<ParticipantId>],
    pattern_group: &'a HashMap<ActivityId, usize>,
    start_limits: &'a HashMap<ActivityId, Vec<(usize, u64)>>,
    active_limits: &'a HashMap<Holder, usize>,
    buckets: &'a [BucketRange],
    breaks: &'a HashMap<Holder, Vec<(i64, i64, i64)>>,
    closed: &'a HashMap<Holder, Closed<'a>>,
    /// What the baseline says about an activity: its choices are tried first.
    known: &'a HashMap<ActivityId, &'a Assignment>,
}

impl Rules<'_> {
    /// The break windows of `holder` that `own` reaches into and that keep no free run.
    fn lost_breaks(
        &self,
        holder: Holder,
        own: &[(Holder, i64, i64)],
        occupancy: &Occupancy,
    ) -> Vec<(i64, i64, i64)> {
        let clear = |start: i64, end: i64| {
            occupancy.free(holder, 1, start, end) && !overlaps(own, holder, start, end)
        };
        self.breaks
            .get(&holder)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&(from, to, run)| {
                overlaps(own, holder, from, to)
                    && !(from..=to - run).any(|start| clear(start, start + run))
            })
            .collect()
    }

    fn capacity(&self, holder: Holder) -> u16 {
        match holder {
            Holder::Participant(_) => 1,
            Holder::Resource(resource) => self.capacities.get(&resource).copied().unwrap_or(1),
        }
    }

    fn is_known_start(&self, unit: &Unit, anchor: i64) -> bool {
        unit.members.iter().any(|(id, offset)| {
            self.known
                .get(id)
                .is_some_and(|known| known.window.start == anchor + offset)
        })
    }
}

/// Start ranges (inclusive) and windows in which a holder is not available.
type Closed<'a> = (&'a [(i64, i64)], &'a [TimeWindow]);

fn is_open(closed: &HashMap<Holder, Closed<'_>>, holder: Holder, start: i64, end: i64) -> bool {
    closed.get(&holder).is_none_or(|(starts, windows)| {
        !starts
            .iter()
            .any(|&(from, to)| (from..=to).contains(&start))
            && !windows
                .iter()
                .any(|window| window.start < end && start < window.end)
    })
}

/// Whether one of the `own` stretches of `holder` reaches into `[start, end)`.
fn overlaps(own: &[(Holder, i64, i64)], holder: Holder, start: i64, end: i64) -> bool {
    own.iter()
        .any(|&(other, from, to)| other == holder && from < end && start < to)
}

/// Per slot the first candidate among `wanted`, or else the slot's first.
fn preferred<T: Copy + PartialEq>(
    slots: Option<&Vec<Vec<(T, VariableId)>>>,
    wanted: &[T],
) -> Vec<T> {
    slots
        .into_iter()
        .flatten()
        .filter_map(|slot| {
            slot.iter()
                .find(|(candidate, _)| wanted.contains(candidate))
                .or(slot.first())
                .map(|&(candidate, _)| candidate)
        })
        .collect()
}

/// The candidate each slot takes in `values`, or `None` if a slot takes none, several, or one
/// that is no longer allowed.
fn chosen<T: Copy>(
    slots: Option<&Vec<Vec<(T, VariableId)>>>,
    values: &HashMap<VariableId, i64>,
    allows: impl Fn(VariableId) -> bool,
) -> Option<Vec<T>> {
    slots
        .into_iter()
        .flatten()
        .map(|slot| {
            let mut taken = slot
                .iter()
                .filter(|(_, presence)| values.get(presence) == Some(&1));
            match (taken.next(), taken.next()) {
                (Some(&(candidate, presence)), None) if allows(presence) => Some(candidate),
                _ => None,
            }
        })
        .collect()
}

fn bucket_of(buckets: &[BucketRange], value: i64) -> usize {
    buckets
        .iter()
        .find(|range| range.start <= value && value < range.end)
        .map_or(usize::MAX, |range| range.bucket)
}

/// The concrete day a start lies in. Unlike [`bucket_of`], the same day of two cycles is two days.
fn day_of(buckets: &[BucketRange], value: i64) -> usize {
    buckets
        .iter()
        .position(|range| range.start <= value && value < range.end)
        .unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use crate::{
        Activity, ActivityId, DayTemplate, MaximumBucketStarts, Participant,
        ParticipantChoiceGroup, ParticipantId, ParticipantRequirement, ScheduleTemplate,
        SchedulingProblem, SlotTemplate, TimeWindow, compile,
    };

    /// A cap on starts holds per concrete day, so one start per day places five activities in five
    /// one-day cycles.
    #[test]
    fn a_placement_uses_the_same_day_of_every_cycle() {
        let ids = [1, 2, 3, 4, 5].map(ActivityId);
        let day = (0..4).fold(DayTemplate::new(0), |day, slot| {
            day.with_slot(SlotTemplate::new(format!("s{slot}"), slot, 1))
        });
        let problem = SchedulingProblem::new(
            vec![],
            vec![],
            ids.iter()
                .map(|&id| Activity::new(id, "lesson", TimeWindow::new(0, 20), 1))
                .collect(),
        )
        .with_schedule_template(ScheduleTemplate::new(4).with_day(day))
        .with_maximum_bucket_starts(MaximumBucketStarts::new(ids.to_vec(), 1));
        let internal = compile(&problem).unwrap().internal;

        let start = internal.greedy_start(&problem, None).expect("placeable");
        let assignment: Vec<_> = start.iter().map(|(&var, &value)| (var, value)).collect();
        let violations = internal
            .graph
            .check_incremental(&Default::default(), &assignment);
        assert!(violations.is_empty(), "{violations:?}");
    }

    /// The placement fills every participant requirement of an activity, and a choice group picks
    /// somebody all its activities could take — here 2 and one of 4, 5 for each of three.
    #[test]
    fn a_placement_fills_every_participant_slot_and_keeps_groups_together() {
        let from = |candidates: &[u64]| {
            candidates
                .iter()
                .fold(ParticipantRequirement::matching(), |requirement, &id| {
                    requirement.with_candidate(ParticipantId(id))
                })
        };
        let activity = |id: u64, first: &[u64]| {
            Activity::new(ActivityId(id), format!("a{id}"), TimeWindow::new(0, 3), 1)
                .with_participant_requirement(from(first))
                .with_participant_requirement(from(&[4, 5]))
        };
        let ids = [1, 2, 3].map(ActivityId);
        let problem = SchedulingProblem::new(
            vec![],
            (1..=5)
                .map(|id| Participant::new(ParticipantId(id), format!("p{id}")))
                .collect(),
            vec![
                activity(1, &[1, 2]),
                activity(2, &[2, 3]),
                activity(3, &[1, 2, 3]),
            ],
        )
        .with_participant_choice_group(ParticipantChoiceGroup::new(ids.to_vec()));
        let internal = compile(&problem).unwrap().internal;

        let start = internal.greedy_start(&problem, None).expect("placeable");
        let assignment: Vec<_> = start.iter().map(|(&var, &value)| (var, value)).collect();
        let violations = internal
            .graph
            .check_incremental(&Default::default(), &assignment);
        assert!(violations.is_empty(), "{violations:?}");
        assert!(
            internal
                .graph
                .variables()
                .keys()
                .all(|variable| start.contains_key(variable))
        );
    }
}
