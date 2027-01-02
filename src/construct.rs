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
//! not be placed lies somewhere. [`crate::unit_search`] makes room for that and improves the
//! result; whatever it leaves over goes to the repair in `unifier`
//! (`LocalSearchSolver::repair_from`), and only the result goes through the usual check.

use crate::batch::{HoleRule, InternalCompiled, Slots, common_candidates, load_bucket_ranges};
use crate::day_bounds::{DayLimits, Stretch, uncovered};
use crate::model::{
    ActivityId, ActivityRelation, Assignment, DayRuleKind, EntityRef, ParticipantId, ResourceId,
    SchedulingProblem, Solution, TimeWindow,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use unifier::constraint::PropagationResult;
use unifier::{BucketRange, PropagationEngine, TrailedDomains, VariableId};

/// How many restarts at most. A failed attempt moves the unit that failed to the front for the
/// next one — the order learns, the randomness spreads.
const ATTEMPTS: u32 = 60;

/// Above this horizon length the construction gives up: one occupancy array per holder would be
/// too large, and such fine time grids are not what it is built for.
const MAX_HORIZON: i64 = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Holder {
    Participant(ParticipantId),
    Resource(ResourceId),
    /// A part of a participant, see [`crate::DayBounds::with_part`], by its place in
    /// [`InternalCompiled::parts`]. It only keeps the books on its days: what it attends may overlap.
    Part(usize),
}

/// Activities whose starts are rigidly tied together (same start, fixed offset) are placed as
/// one unit: `offset` is the distance to the anchor's start.
pub(crate) struct Unit {
    pub(crate) members: Vec<(ActivityId, i64)>,
    /// The anchor starts at which every member gets an allowed start.
    pub(crate) starts: Vec<i64>,
}

/// Activities with where and with what they go.
pub(crate) type Placements = Vec<(ActivityId, Placement)>;

/// What the placement decided for an activity.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Placement {
    pub(crate) start: i64,
    /// The chosen resource per requirement slot.
    pub(crate) resources: Vec<ResourceId>,
    /// The chosen participant per requirement slot.
    pub(crate) participants: Vec<ParticipantId>,
}

/// Deterministic randomness, the same generator as in `unifier` — one seed, one result.
pub(crate) struct Lcg(pub(crate) u64);

impl Lcg {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 11
    }

    pub(crate) fn mix<T>(&mut self, items: &mut [T]) {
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
    counts: HashMap<Holder, Vec<u32>>,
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

    fn free(&self, holder: Holder, capacity: u32, start: i64, end: i64) -> bool {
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
            *count += 1;
        }
    }

    /// Takes back one [`Self::take`] with the same arguments.
    fn give_back(&mut self, holder: Holder, start: i64, end: i64) {
        let range = self.range(start, end);
        if let Some(slots) = self.counts.get_mut(&holder) {
            for count in &mut slots[range] {
                *count -= 1;
            }
        }
    }
}

impl InternalCompiled {
    /// Everything placing activities as units needs, or `None` where it does not apply (empty
    /// domain after propagation, horizon too long, no activities).
    ///
    /// With a `baseline`, what it says about an activity is tried first.
    pub(crate) fn placer<'a>(
        &'a self,
        problem: &'a SchedulingProblem,
        baseline: Option<&'a Solution>,
    ) -> Option<Placer<'a>> {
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
            let mut values = domains.get(&start)?.values();
            if values.is_empty() {
                return None;
            }
            // On a long horizon the propagation leaves closed starts in the middle of a domain.
            // They would count as places next to what somebody already has.
            if !self.hole_rules.is_empty() {
                let calendar: Vec<_> = self
                    .graph
                    .constraints_for_variable(start)
                    .iter()
                    .filter_map(|&id| self.graph.get_constraint(id))
                    .filter(|rule| rule.scope() == [start])
                    .collect();
                let open = |&value: &i64| {
                    let alone = HashMap::from([(start, value)]);
                    calendar.iter().all(|rule| rule.is_satisfied(&alone))
                };
                if values.iter().any(open) {
                    values.retain(open);
                }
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
        let capacities: HashMap<ResourceId, u32> = problem
            .resources
            .iter()
            .map(|resource| (resource.id(), resource.capacity()))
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

        // Whose days may only have so many holes, and which activities need somebody's to have none.
        let mut days: HashMap<Holder, Vec<Arc<DayLimits>>> = HashMap::new();
        let mut presences: HashMap<ActivityId, Vec<Holder>> = HashMap::new();
        for rule in self.hole_rules.values() {
            match rule {
                HoleRule::Day(holders, limits) => {
                    for &holder in holders {
                        let held = days.entry(holder).or_default();
                        // Both limits of one `DayBounds` share their days.
                        if !held.iter().any(|other| Arc::ptr_eq(other, limits)) {
                            held.push(limits.clone());
                        }
                    }
                }
                HoleRule::Presence(activity, participant) => presences
                    .entry(*activity)
                    .or_default()
                    .push(Holder::Participant(*participant)),
            }
        }

        // Per slot the candidates the domains still allow.
        let resources = open_candidates(&self.selected_resources, &domains);
        let participants = open_candidates(&self.selected_participants, &domains);
        let fixed = self
            .activities
            .keys()
            .map(|&activity| (activity, self.fixed_holders(activity)))
            .collect();
        let unit_of = units
            .iter()
            .enumerate()
            .flat_map(|(index, unit)| unit.members.iter().map(move |&(id, _)| (id, index)))
            .collect();
        Some(Placer {
            internal: self,
            units,
            unit_of,
            domains,
            resources,
            participants,
            fixed,
            origin,
            length,
            rules: Rules {
                capacities,
                choice_group,
                group_candidates,
                pattern_group,
                start_limits,
                active_limits,
                buckets,
                breaks,
                days,
                presences,
                closed,
                known,
            },
        })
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
        holders.extend(
            self.parts
                .iter()
                .enumerate()
                .filter(|(_, attended)| attended.contains(&activity))
                .map(|(index, _)| Holder::Part(index)),
        );
        holders.sort_unstable();
        holders.dedup();
        holders
    }
}

/// Places the activities of one compiled problem as units.
pub(crate) struct Placer<'a> {
    pub(crate) internal: &'a InternalCompiled,
    pub(crate) units: Vec<Unit>,
    pub(crate) unit_of: HashMap<ActivityId, usize>,
    /// The domains after propagation.
    domains: TrailedDomains,
    /// Per activity and requirement slot, the candidates the domains still allow.
    resources: HashMap<ActivityId, Vec<Vec<ResourceId>>>,
    participants: HashMap<ActivityId, Vec<Vec<ParticipantId>>>,
    /// Whom and what an activity needs in any case.
    fixed: HashMap<ActivityId, Vec<Holder>>,
    origin: i64,
    length: usize,
    pub(crate) rules: Rules<'a>,
}

impl Placer<'_> {
    /// Plain attempts to place everything, and what the best of them left over.
    pub(crate) fn plain_attempts(&self, deadline: Option<Instant>) -> (Placements, Vec<usize>) {
        let mut order: Vec<usize> = (0..self.units.len()).collect();
        self.tightest_first(&mut order);
        let mut best: Option<(Vec<usize>, BTreeMap<ActivityId, Placement>)> = None;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                break;
            }
            let mut rng = Lcg(0x5eed_c0de ^ u64::from(attempt).wrapping_mul(0x9e37_79b9));
            let mut state = self.nothing_placed();
            let mut failed: Vec<usize> = Vec::new();
            for &index in &order {
                let unit = &self.units[index];
                let mut starts = unit.starts.clone();
                rng.mix(&mut starts);
                self.without_new_holes(unit, &mut starts, &state);
                // What does not fit is left out for now, so that it displaces nothing.
                match starts
                    .iter()
                    .find_map(|&anchor| self.try_place(unit, anchor, &state, &mut rng))
                {
                    Some(placements) => self.commit(placements, &mut state),
                    None => failed.push(index),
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
            order.sort_by_key(|&index| self.needs_presence(index));
        }
        let (failed, placements) = best.expect("the first attempt always runs");
        (placements.into_iter().collect(), failed)
    }

    /// What of `values` may stay, and the units that have to be placed. A unit stays only as a
    /// whole, with its members at the distances the relations ask for.
    pub(crate) fn split(&self, values: &HashMap<VariableId, i64>) -> (Placements, Vec<usize>) {
        let mut held = self.held(values);
        held.retain(|&activity, placement| {
            let end = placement.start + self.length(activity);
            self.holders(activity, placement)
                .into_iter()
                .all(|holder| is_open(&self.rules.closed, holder, placement.start, end))
        });
        let (kept, mut open): (Vec<usize>, Vec<usize>) =
            (0..self.units.len()).partition(|&index| {
                let mut anchors = self.units[index]
                    .members
                    .iter()
                    .map(|(id, offset)| held.get(id).map(|placement| placement.start - offset));
                let first = anchors.next().flatten();
                first.is_some() && anchors.all(|anchor| anchor == first)
            });
        self.tightest_first(&mut open);
        let kept = kept
            .iter()
            .flat_map(|&index| &self.units[index].members)
            .map(|(id, _)| (*id, held[id].clone()))
            .collect();
        (kept, open)
    }

    /// Tightest unit first: little start choice, many members, long duration.
    fn tightest_first(&self, order: &mut [usize]) {
        Lcg(0x5eed_c0de).mix(order);
        order.sort_by_key(|&index| {
            let unit = &self.units[index];
            let duration: i64 = unit.members.iter().map(|&(id, _)| self.length(id)).sum();
            (
                self.needs_presence(index),
                unit.starts.len(),
                std::cmp::Reverse(unit.members.len()),
                std::cmp::Reverse(duration),
            )
        });
    }

    /// Whether somebody has to be occupied already wherever the unit goes. Such a unit goes last.
    fn needs_presence(&self, index: usize) -> bool {
        self.units[index]
            .members
            .iter()
            .any(|(id, _)| self.rules.presences.contains_key(id))
    }

    /// Whether any rule asks for days without holes.
    pub(crate) fn minds_holes(&self) -> bool {
        !self.rules.days.is_empty() || !self.rules.presences.is_empty()
    }

    /// Keeps the starts that tear no hole into anybody's day, those that close one first.
    fn without_new_holes(&self, unit: &Unit, starts: &mut Vec<i64>, state: &Attempt) {
        if !self.minds_holes() {
            return;
        }
        let mut rated: Vec<(i64, i64)> = starts
            .iter()
            .map(|&anchor| {
                let at: Vec<(ActivityId, i64)> = unit
                    .members
                    .iter()
                    .map(|&(id, offset)| (id, anchor + offset))
                    .collect();
                let own = at
                    .iter()
                    .flat_map(|&(id, start)| {
                        let end = start + self.length(id);
                        self.fixed[&id]
                            .iter()
                            .map(move |&holder| (holder, start, end))
                    })
                    .collect::<Vec<_>>();
                (self.holes_torn(&own, &at, state), anchor)
            })
            .filter(|&(torn, _)| torn <= 0)
            .collect();
        rated.sort_by_key(|&(torn, _)| torn);
        *starts = rated.into_iter().map(|(_, anchor)| anchor).collect();
    }

    /// How many more units it takes to close every hole with `own` occupied as well than without;
    /// less than 0 if it closes some. `at` are the activities behind `own` with their starts.
    fn holes_torn(
        &self,
        own: &[(Holder, i64, i64)],
        at: &[(ActivityId, i64)],
        state: &Attempt,
    ) -> i64 {
        let mut torn = 0;
        for (index, &(holder, _, _)) in own.iter().enumerate() {
            let first = own[..index].iter().all(|&(other, _, _)| other != holder);
            let Some(limits) = self.rules.days.get(&holder).filter(|_| first) else {
                continue;
            };
            let mut before = self.stretches(holder, None, state);
            let mut after = before.clone();
            after.extend(
                own.iter()
                    .filter(|&&(other, _, _)| other == holder)
                    .map(|&(_, start, end)| (start, end)),
            );
            torn += limits
                .iter()
                .map(|limits| limits.missing(&mut after) - limits.missing(&mut before))
                .sum::<i64>();
        }
        for &(activity, start) in at {
            for &holder in self.rules.presences.get(&activity).into_iter().flatten() {
                let mut held = self.stretches(holder, None, state);
                held.sort_unstable();
                torn += uncovered(start, start + self.length(activity), &held);
            }
        }
        torn
    }

    /// [`Self::holes_torn`] for a unit with everything chosen.
    pub(crate) fn holes_torn_by(&self, placements: &Placements, state: &Attempt) -> i64 {
        if !self.minds_holes() {
            return 0;
        }
        let at: Vec<(ActivityId, i64)> = placements
            .iter()
            .map(|(id, placement)| (*id, placement.start))
            .collect();
        let own: Vec<(Holder, i64, i64)> = placements
            .iter()
            .flat_map(|(id, placement)| {
                let end = placement.start + self.length(*id);
                self.holders(*id, placement)
                    .into_iter()
                    .map(move |holder| (holder, placement.start, end))
            })
            .collect();
        self.holes_torn(&own, &at, state)
    }

    /// When `holder` is occupied, by everything but the unit `without`.
    fn stretches(&self, holder: Holder, without: Option<usize>, state: &Attempt) -> Vec<Stretch> {
        state
            .held
            .get(&holder)
            .into_iter()
            .flatten()
            .filter(|(_, _, id)| without.is_none_or(|unit| self.unit_of[id] != unit))
            .map(|&(start, end, _)| (start, end))
            .collect()
    }

    /// The units that could leave to close the holes `rule` complains about: those whose going tears
    /// no further one, such as the last of a day, or whoever could go where somebody is missing.
    pub(crate) fn hole_fillers(&self, rule: &HoleRule, state: &Attempt) -> BTreeSet<usize> {
        match rule {
            HoleRule::Day(holders, limits) => holders
                .iter()
                .flat_map(|&holder| {
                    let missing = limits.missing(&mut self.stretches(holder, None, state));
                    let mut units = self.held_by(holder, state);
                    units.retain(|&unit| {
                        let mut rest = self.stretches(holder, Some(unit), state);
                        missing > 0 && limits.missing(&mut rest) <= missing
                    });
                    units
                })
                .collect(),
            HoleRule::Presence(activity, participant) => {
                let Some(placement) = state.placements.get(activity) else {
                    return BTreeSet::new();
                };
                let (from, to) = (placement.start, placement.start + self.length(*activity));
                let holder = Holder::Participant(*participant);
                let covers = |unit: usize| {
                    let unit = &self.units[unit];
                    unit.starts.iter().any(|anchor| {
                        unit.members.iter().any(|&(id, offset)| {
                            let start = anchor + offset;
                            self.fixed[&id].contains(&holder)
                                && start < to
                                && from < start + self.length(id)
                                && state
                                    .occupancy
                                    .free(holder, 1, start, start + self.length(id))
                        })
                    })
                };
                self.held_by(holder, state)
                    .into_iter()
                    .filter(|&unit| covers(unit))
                    .collect()
            }
        }
    }

    fn held_by(&self, holder: Holder, state: &Attempt) -> BTreeSet<usize> {
        state
            .held
            .get(&holder)
            .into_iter()
            .flatten()
            .map(|(_, _, id)| self.unit_of[id])
            .collect()
    }

    /// Whether a flexible requirement of `activity` has more than one candidate.
    pub(crate) fn has_choice(&self, activity: ActivityId) -> bool {
        let resources = self.resources.get(&activity).into_iter().flatten();
        let participants = self.participants.get(&activity).into_iter().flatten();
        resources.map(Vec::len).any(|count| count > 1)
            || participants.map(Vec::len).any(|count| count > 1)
    }

    pub(crate) fn nothing_placed(&self) -> Attempt {
        Attempt::new((self.origin, self.length))
    }

    /// Places `unit` at `anchor` where nothing in `state` is in the way.
    fn try_place(
        &self,
        unit: &Unit,
        anchor: i64,
        state: &Attempt,
        rng: &mut Lcg,
    ) -> Option<Placements> {
        let Rules {
            pattern_group,
            start_limits,
            active_limits,
            buckets,
            known,
            ..
        } = &self.rules;
        let rules = &self.rules;
        // Whether a holder may still become active in this bucket: already active, or room left.
        let mut opened: HashMap<Holder, Vec<usize>> = HashMap::new();
        let may_be_active =
            |opened: &HashMap<Holder, Vec<usize>>, holder: Holder, bucket: usize| {
                let Some(&limit) = active_limits.get(&holder) else {
                    return true;
                };
                let used = state.active.get(&holder);
                if used.is_some_and(|set| set.contains_key(&bucket))
                    || opened.get(&holder).is_some_and(|new| new.contains(&bucket))
                {
                    return true;
                }
                used.map_or(0, BTreeMap::len) + opened.get(&holder).map_or(0, Vec::len) < limit
            };
        // Starts this unit itself already claims per (rule, day).
        let mut own_starts: HashMap<(usize, usize), u64> = HashMap::new();
        // What this unit itself already occupies: two members may not share a holder.
        let mut own: Vec<(Holder, i64, i64)> = Vec::new();
        let capacity = |holder: Holder| rules.capacity(holder);
        let mut result = Vec::with_capacity(unit.members.len());
        for &(activity, offset) in &unit.members {
            let start = anchor + offset;
            let end = start + self.length(activity);
            let bucket = bucket_of(buckets, start);
            for &holder in &self.fixed[&activity] {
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
            for slot in self.resources.get(&activity).into_iter().flatten() {
                let mut candidates: Vec<ResourceId> = slot.clone();
                rng.mix(&mut candidates);
                if let Some(known) = known.get(&activity) {
                    candidates.sort_by_key(|resource| !known.resources.contains(resource));
                }
                let resource = candidates.into_iter().find(|&resource| {
                    let holder = Holder::Resource(resource);
                    state.occupancy.free(holder, capacity(holder), start, end)
                        && is_open(&rules.closed, holder, start, end)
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
            for slot in self.participants.get(&activity).into_iter().flatten() {
                let mut options = self.agreed(activity, slot, state);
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
                        && is_open(&rules.closed, holder, start, end)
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

    pub(crate) fn commit(&self, placements: Placements, state: &mut Attempt) {
        let Rules {
            choice_group,
            group_candidates,
            pattern_group,
            start_limits,
            active_limits,
            buckets,
            ..
        } = &self.rules;
        for (activity, placement) in placements {
            let duration = self.length(activity);
            let (start, end) = (placement.start, placement.start + duration);
            let bucket = bucket_of(buckets, start);
            for holder in self.holders(activity, &placement) {
                if active_limits.contains_key(&holder) {
                    *state
                        .active
                        .entry(holder)
                        .or_default()
                        .entry(bucket)
                        .or_default() += 1;
                }
                state.occupancy.take(holder, start, end);
                state
                    .held
                    .entry(holder)
                    .or_default()
                    .push((start, end, activity));
            }
            for &participant in &placement.participants {
                *state.load.entry(participant).or_default() += duration;
            }
            if let Some(&group) = choice_group.get(&activity) {
                let settled = state.chosen.entry(group).or_insert_with(|| {
                    let shared = placement
                        .participants
                        .iter()
                        .copied()
                        .filter(|participant| group_candidates[group].contains(participant))
                        .collect();
                    (shared, 0)
                });
                settled.1 += 1;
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

    /// Takes a placed activity out again: the exact opposite of [`Self::commit`].
    pub(crate) fn remove(&self, activity: ActivityId, state: &mut Attempt) -> Placement {
        let placement = state
            .placements
            .remove(&activity)
            .expect("only placed activities are removed");
        let duration = self.length(activity);
        let (start, end) = (placement.start, placement.start + duration);
        let bucket = bucket_of(&self.rules.buckets, start);
        for holder in self.holders(activity, &placement) {
            if let Some(active) = state.active.get_mut(&holder)
                && let Some(count) = active.get_mut(&bucket)
            {
                *count -= 1;
                if *count == 0 {
                    active.remove(&bucket);
                }
            }
            state.occupancy.give_back(holder, start, end);
            if let Some(held) = state.held.get_mut(&holder)
                && let Some(index) = held.iter().position(|&(_, _, id)| id == activity)
            {
                held.swap_remove(index);
            }
        }
        for participant in &placement.participants {
            *state.load.entry(*participant).or_default() -= duration;
        }
        if let Some(group) = self.rules.choice_group.get(&activity)
            && let Some(settled) = state.chosen.get_mut(group)
        {
            settled.1 -= 1;
            if settled.1 == 0 {
                state.chosen.remove(group);
            }
        }
        for &(rule, _) in self.rules.start_limits.get(&activity).into_iter().flatten() {
            if let Some(count) = state
                .starts
                .get_mut(&(rule, day_of(&self.rules.buckets, start)))
            {
                *count -= 1;
            }
        }
        if let Some(&pattern) = self.rules.pattern_group.get(&activity)
            && let Some(blocks) = state.pattern_blocks.get_mut(&(pattern, bucket))
            && let Some(index) = blocks.iter().position(|&block| block == (start, end))
        {
            blocks.swap_remove(index);
        }
        placement
    }

    /// Where and with what `unit` goes at `anchor`, and the units that have to leave for it. A free
    /// candidate is taken before one somebody has to leave for. `None` where nobody's leaving
    /// helps. With `as_known` only what the baseline chose is a candidate.
    pub(crate) fn plan(
        &self,
        unit: &Unit,
        anchor: i64,
        as_known: bool,
        state: &Attempt,
        rng: &mut Lcg,
    ) -> Option<(Placements, BTreeSet<usize>)> {
        let rules = &self.rules;
        let mut blockers = BTreeSet::new();
        let mut own: Vec<(Holder, i64, i64)> = Vec::new();
        for &(activity, offset) in &unit.members {
            let start = anchor + offset;
            let end = start + self.length(activity);
            for &holder in &self.fixed[&activity] {
                if overlaps(&own, holder, start, end) {
                    return None;
                }
                own.push((holder, start, end));
                blockers.extend(self.in_the_way(holder, start, end, state));
            }
        }
        let mut placements = Vec::with_capacity(unit.members.len());
        for &(activity, offset) in &unit.members {
            let start = anchor + offset;
            let end = start + self.length(activity);
            let known = rules.known.get(&activity);
            // The cheapest candidate of a slot: the baseline's if it is free, any free one, or the
            // one the fewest further units have to leave.
            let mut pick = |candidates: Vec<(Holder, bool)>, blockers: &mut BTreeSet<usize>| {
                let mut best: Option<((usize, bool), Holder, BTreeSet<usize>)> = None;
                for (holder, is_known) in candidates {
                    if (as_known && !is_known)
                        || overlaps(&own, holder, start, end)
                        || !is_open(&rules.closed, holder, start, end)
                    {
                        continue;
                    }
                    let leaving = self.in_the_way(holder, start, end, state);
                    let cost = (leaving.difference(blockers).count(), !is_known);
                    if best.as_ref().is_none_or(|(held, _, _)| cost < *held) {
                        best = Some((cost, holder, leaving));
                    }
                    if cost == (0, false) {
                        break;
                    }
                }
                let (_, holder, leaving) = best?;
                own.push((holder, start, end));
                blockers.extend(leaving);
                Some(holder)
            };
            let mut resources = Vec::new();
            for slot in self.resources.get(&activity).into_iter().flatten() {
                let mut slot = slot.clone();
                rng.mix(&mut slot);
                let candidates = slot
                    .into_iter()
                    .map(|id| {
                        let is_known = known.is_some_and(|known| known.resources.contains(&id));
                        (Holder::Resource(id), is_known)
                    })
                    .collect();
                let Holder::Resource(picked) = pick(candidates, &mut blockers)? else {
                    unreachable!("a resource slot offers resources");
                };
                resources.push(picked);
            }
            let mut participants = Vec::new();
            for slot in self.participants.get(&activity).into_iter().flatten() {
                let mut slot = self.agreed(activity, slot, state);
                rng.mix(&mut slot);
                slot.sort_by_key(|id| state.load.get(id).copied().unwrap_or(0));
                let candidates = slot
                    .into_iter()
                    .map(|id| {
                        let is_known = known.is_some_and(|known| known.participants.contains(&id));
                        (Holder::Participant(id), is_known)
                    })
                    .collect();
                let Holder::Participant(picked) = pick(candidates, &mut blockers)? else {
                    unreachable!("a participant slot offers participants");
                };
                participants.push(picked);
            }
            placements.push((
                activity,
                Placement {
                    start,
                    resources,
                    participants,
                },
            ));
        }
        // A break the unit would close needs one free run back: the one the fewest units hold.
        for &(holder, _, _) in &own {
            for (from, to, run) in rules.lost_breaks(holder, &own, &state.occupancy) {
                let in_the_way = (from..=to - run)
                    .filter(|&start| !overlaps(&own, holder, start, start + run))
                    .map(|start| self.holding(holder, start, start + run, state))
                    .min_by_key(|units| units.difference(&blockers).count())?;
                blockers.extend(in_the_way);
            }
        }
        Some((placements, blockers))
    }

    /// The units that hold `holder` somewhere in `[start, end)`.
    fn holding(&self, holder: Holder, start: i64, end: i64, state: &Attempt) -> BTreeSet<usize> {
        state
            .held
            .get(&holder)
            .into_iter()
            .flatten()
            .filter(|&&(from, to, _)| from < end && start < to)
            .map(|(_, _, id)| self.unit_of[id])
            .collect()
    }

    /// The units that have to leave before `holder` can take on something in `[start, end)`.
    fn in_the_way(&self, holder: Holder, start: i64, end: i64, state: &Attempt) -> BTreeSet<usize> {
        let capacity = self.rules.capacity(holder);
        if state.occupancy.free(holder, capacity, start, end) {
            return BTreeSet::new();
        }
        // Of several at once only as many leave as have to, the smallest first.
        let mut holding: Vec<usize> = self
            .holding(holder, start, end, state)
            .into_iter()
            .collect();
        holding.sort_by_key(|&index| self.units[index].members.len());
        let staying = capacity.saturating_sub(1) as usize;
        holding.truncate(holding.len().saturating_sub(staying));
        holding.into_iter().collect()
    }

    /// The candidates of a participant slot that fit what the choice group of `activity` settled
    /// on, or all of them where none does.
    fn agreed(
        &self,
        activity: ActivityId,
        slot: &[ParticipantId],
        state: &Attempt,
    ) -> Vec<ParticipantId> {
        let rules = &self.rules;
        let agreed = rules.choice_group.get(&activity).map(|group| {
            state
                .chosen
                .get(group)
                .map_or(&rules.group_candidates[*group], |(chosen, _)| chosen)
        });
        match agreed {
            Some(agreed) if slot.iter().any(|option| agreed.contains(option)) => slot
                .iter()
                .copied()
                .filter(|option| agreed.contains(option))
                .collect(),
            _ => slot.to_vec(),
        }
    }

    pub(crate) fn length(&self, activity: ActivityId) -> i64 {
        i64::try_from(self.internal.activities[&activity].duration()).unwrap_or(0)
    }

    /// Everybody and everything a placed activity occupies.
    pub(crate) fn holders(&self, activity: ActivityId, placement: &Placement) -> Vec<Holder> {
        let mut holders = self.fixed[&activity].clone();
        holders.extend(placement.resources.iter().map(|&r| Holder::Resource(r)));
        holders.extend(
            placement
                .participants
                .iter()
                .map(|&p| Holder::Participant(p)),
        );
        holders
    }

    /// The placements in `values` the narrowed domains still allow: a start left to the activity and
    /// one candidate per requirement slot.
    fn held(&self, values: &HashMap<VariableId, i64>) -> BTreeMap<ActivityId, Placement> {
        let allows = |variable: VariableId| {
            values.get(&variable).is_some_and(|&value| {
                self.domains
                    .get(&variable)
                    .is_some_and(|domain| domain.contains(value))
            })
        };
        self.internal
            .variables
            .iter()
            .filter(|(_, (start, end))| allows(*start) && allows(*end))
            .filter_map(|(&activity, (start, _))| {
                Some((
                    activity,
                    Placement {
                        start: values[start],
                        resources: chosen(
                            self.internal.selected_resources.get(&activity),
                            values,
                            allows,
                        )?,
                        participants: chosen(
                            self.internal.selected_participants.get(&activity),
                            values,
                            allows,
                        )?,
                    },
                ))
            })
            .collect()
    }

    /// A placement without regard to conflicts: the baseline's candidate per slot, or the first.
    pub(crate) fn fallback_placement(&self, activity: ActivityId, start: i64) -> Placement {
        let known = self.rules.known.get(&activity);
        Placement {
            start,
            resources: preferred(
                self.resources.get(&activity),
                known.map_or(&[], |known| &known.resources),
            ),
            participants: preferred(
                self.participants.get(&activity),
                known.map_or(&[], |known| &known.participants),
            ),
        }
    }

    /// A placement as values for the start, end and selection variables of its activity.
    pub(crate) fn values_of(
        &self,
        activity: ActivityId,
        placement: &Placement,
    ) -> Vec<(VariableId, i64)> {
        let internal = self.internal;
        let (start, end) = internal.variables[&activity];
        let mut values = vec![
            (start, placement.start),
            (end, placement.start + self.length(activity)),
        ];
        for (slot, chosen) in internal
            .selected_resources
            .get(&activity)
            .into_iter()
            .flatten()
            .zip(&placement.resources)
        {
            for &(resource, presence) in slot {
                values.push((presence, i64::from(resource == *chosen)));
            }
        }
        for (slot, chosen) in internal
            .selected_participants
            .get(&activity)
            .into_iter()
            .flatten()
            .zip(&placement.participants)
        {
            for &(participant, presence) in slot {
                values.push((presence, i64::from(participant == *chosen)));
            }
        }
        values
    }
}

/// The state of one attempt.
pub(crate) struct Attempt {
    occupancy: Occupancy,
    /// Per (block-shape group, bucket) the placed blocks — two blocks of the same group may not
    /// touch within a bucket, otherwise they would read as one longer block.
    pattern_blocks: HashMap<(usize, usize), Vec<(i64, i64)>>,
    /// Per (start upper bound, day), how many activities already start there.
    starts: HashMap<(usize, usize), u64>,
    /// Per holder with a bucket limit, how many placed activities each of its active buckets has.
    active: HashMap<Holder, BTreeMap<usize, u32>>,
    /// Whom each choice group settled on — the shared candidates its first placed activity took —
    /// and how many of its activities are placed.
    chosen: HashMap<usize, (BTreeSet<ParticipantId>, usize)>,
    /// What each holder is taken by.
    held: HashMap<Holder, Vec<(i64, i64, ActivityId)>>,
    /// Occupied time per selectable participant, so that the choice spreads out.
    load: HashMap<ParticipantId, i64>,
    pub(crate) placements: BTreeMap<ActivityId, Placement>,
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
            held: HashMap::new(),
            load: HashMap::new(),
            placements: BTreeMap::new(),
        }
    }
}

/// The rules an attempt observes while placing — bundled, because every placement needs all of
/// them.
pub(crate) struct Rules<'a> {
    capacities: HashMap<ResourceId, u32>,
    choice_group: HashMap<ActivityId, usize>,
    /// Per choice group, the participants all its activities could take.
    group_candidates: Vec<BTreeSet<ParticipantId>>,
    pattern_group: HashMap<ActivityId, usize>,
    start_limits: HashMap<ActivityId, Vec<(usize, u64)>>,
    active_limits: HashMap<Holder, usize>,
    pub(crate) buckets: Vec<BucketRange>,
    breaks: HashMap<Holder, Vec<(i64, i64, i64)>>,
    /// What the holes in the days of a holder are measured by.
    days: HashMap<Holder, Vec<Arc<DayLimits>>>,
    /// Who has to be occupied while an activity takes place.
    presences: HashMap<ActivityId, Vec<Holder>>,
    closed: HashMap<Holder, Closed<'a>>,
    /// What the baseline says about an activity: its choices are tried first.
    pub(crate) known: HashMap<ActivityId, &'a Assignment>,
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

    fn capacity(&self, holder: Holder) -> u32 {
        match holder {
            Holder::Participant(_) => 1,
            Holder::Part(_) => u32::MAX,
            Holder::Resource(resource) => self.capacities.get(&resource).copied().unwrap_or(1),
        }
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
    !matches!(holder, Holder::Part(_))
        && own
            .iter()
            .any(|&(other, from, to)| other == holder && from < end && start < to)
}

/// Per slot the candidates whose presence `domains` still allow.
fn open_candidates<T: Copy>(
    slots: &Slots<T>,
    domains: &TrailedDomains,
) -> HashMap<ActivityId, Vec<Vec<T>>> {
    slots
        .iter()
        .map(|(&activity, slots)| {
            let open = slots
                .iter()
                .map(|slot| {
                    slot.iter()
                        .filter(|(_, presence)| {
                            domains
                                .get(presence)
                                .is_some_and(|domain| domain.contains(1))
                        })
                        .map(|&(candidate, _)| candidate)
                        .collect()
                })
                .collect();
            (activity, open)
        })
        .collect()
}

/// Per slot the first candidate among `wanted`, or else the slot's first.
fn preferred<T: Copy + PartialEq>(slots: Option<&Vec<Vec<T>>>, wanted: &[T]) -> Vec<T> {
    slots
        .into_iter()
        .flatten()
        .filter_map(|slot| {
            slot.iter()
                .find(|candidate| wanted.contains(candidate))
                .or(slot.first())
                .copied()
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

pub(crate) fn bucket_of(buckets: &[BucketRange], value: i64) -> usize {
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
    use crate::batch::InternalCompiled;
    use crate::unit_search::UnitSearch;
    use crate::{
        Activity, ActivityId, DayTemplate, MaximumBucketStarts, Participant,
        ParticipantChoiceGroup, ParticipantId, ParticipantRequirement, ScheduleTemplate,
        SchedulingProblem, SlotTemplate, TimeWindow, compile,
    };
    use unifier::Assignment;

    fn placed(internal: &InternalCompiled, problem: &SchedulingProblem) -> Assignment {
        let placer = internal.placer(problem, None).expect("placeable");
        UnitSearch::new(&placer, placer.plain_attempts(None), 1).into_values()
    }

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

        let start = placed(&internal, &problem);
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

        let start = placed(&internal, &problem);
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
