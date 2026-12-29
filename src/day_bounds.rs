//! Rules about where the free time of a holder may lie: how much of it inside a day, how late a day
//! may begin and how much of every day has to be occupied ([`DayBoundsRule`]), no two of a set of tasks in consecutive bucket windows
//! ([`AdjacentBuckets`]), and a task only while somebody is occupied ([`OutsidePresence`]).
//!
//! A hole in a day is nothing final: whatever has no place yet may still fill it. A partial
//! assignment therefore breaks these rules as soon as the holes ask for more than everything that is
//! still open can give, and not before. A search that asks after every placement is told in time, and
//! never loses a solution to it.
//!
//! [`DayLimits`] is the arithmetic behind the day bounds, shared with the placement in
//! [`crate::construct`], which knows the same holes from its own books.

use crate::batch::duration_as_i64;
use crate::model::{ActivityId, DayBounds, ParticipantId, TimeWindow};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use unifier::VariableId;
use unifier::constraint::{
    Assignment, BucketRange, BucketedTask, Constraint, Explanation, PropagationResult,
};
use unifier::model::domain::{Domain, TrailedDomains};

/// Occupied time `[start, end)`.
pub(crate) type Stretch = (i64, i64);

/// One concrete bucket window as a [`DayBounds`] sees it.
#[derive(Debug, Clone)]
struct Day {
    start: i64,
    end: i64,
    /// Where being free is no idle time, sorted, disjoint and inside the window.
    closed: Vec<Stretch>,
    /// The last start allowed for the first activity.
    deadline: Option<i64>,
    /// How many units have to be occupied, on a day without any activity as well.
    wanted: i64,
}

impl Day {
    /// Units of `[from, to)` in which being free counts.
    fn open(&self, from: i64, to: i64) -> i64 {
        let closed: i64 = self
            .closed
            .iter()
            .map(|&(start, end)| (end.min(to) - start.max(from)).max(0))
            .sum();
        (to - from).max(0) - closed
    }

    /// How many units `first` is late, 0 if it is not.
    fn late(&self, first: i64) -> i64 {
        match self.deadline {
            Some(deadline) if first > deadline => self.open(deadline, first).max(1),
            _ => 0,
        }
    }
}

/// What an active day looks like.
#[derive(Debug, Clone, Copy)]
struct DayUse {
    day: usize,
    first: i64,
    /// Where the last activity ends.
    last: i64,
    idle: i64,
    late: i64,
    /// Units occupied.
    busy: i64,
}

/// The days of one [`DayBounds`] and what it asks of them.
#[derive(Debug)]
pub(crate) struct DayLimits {
    days: Vec<Day>,
    max_idle: Option<i64>,
}

impl DayLimits {
    /// `horizon` is the time in which anything can take place at all.
    pub(crate) fn new(
        ranges: &[BucketRange],
        horizon: Stretch,
        bounds: &DayBounds,
        blocked: &[TimeWindow],
    ) -> Self {
        let min_load = bounds.minimum_load().map_or(0, duration_as_i64);
        let mut windows: Vec<Stretch> = bounds
            .pauses()
            .iter()
            .chain(blocked)
            .map(|window| (window.start, window.end))
            .collect();
        merge(&mut windows);
        let mut days: Vec<Day> = ranges
            .iter()
            .map(|range| {
                let closed: Vec<Stretch> = windows
                    .iter()
                    .map(|&(start, end)| (start.max(range.start), end.min(range.end)))
                    .filter(|(start, end)| start < end)
                    .collect();
                // The closed stretches are merged, so only the first one can cover the start.
                let first_open = match closed.first() {
                    Some(&(start, end)) if start == range.start => end,
                    _ => range.start,
                };
                let deadline = bounds
                    .latest_start()
                    .filter(|_| first_open < range.end)
                    .map(|offset| range.start.saturating_add(offset).max(first_open));
                let mut day = Day {
                    start: range.start,
                    end: range.end,
                    closed,
                    deadline,
                    wanted: 0,
                };
                day.wanted =
                    min_load.min(day.open(day.start.max(horizon.0), day.end.min(horizon.1)));
                day
            })
            .collect();
        days.sort_unstable_by_key(|day| day.start);
        Self {
            days,
            max_idle: bounds.maximum_idle().map(duration_as_i64),
        }
    }

    /// The active days of all `parts` together. A unit is idle if one of them is idle in it.
    fn uses_of_parts(&self, parts: &[Vec<Stretch>]) -> Vec<DayUse> {
        let mut uses: BTreeMap<usize, (DayUse, Vec<Stretch>)> = BTreeMap::new();
        for stretches in parts {
            for used in self.uses(stretches) {
                let day = &self.days[used.day];
                let (all, holes) = uses.entry(used.day).or_insert((used, Vec::new()));
                all.first = all.first.min(used.first);
                all.last = all.last.max(used.last);
                let mut cursor = used.first;
                for &(from, to) in stretches {
                    if from < day.end && day.start < to {
                        holes.push((cursor, from));
                        cursor = cursor.max(to);
                    }
                }
            }
        }
        uses.into_values()
            .map(|(mut all, mut holes)| {
                merge(&mut holes);
                let day = &self.days[all.day];
                all.idle = holes.iter().map(|&(from, to)| day.open(from, to)).sum();
                all
            })
            .collect()
    }

    /// The active days of `stretches`, which are sorted by start.
    fn uses(&self, stretches: &[Stretch]) -> Vec<DayUse> {
        let mut uses: Vec<DayUse> = Vec::with_capacity(self.days.len());
        for &(from, to) in stretches {
            let first_day = self.days.partition_point(|day| day.end <= from);
            for (index, day) in self.days.iter().enumerate().skip(first_day) {
                if day.start >= to {
                    break;
                }
                let (from, to) = (from.max(day.start), to.min(day.end));
                match uses.iter().rposition(|used| used.day == index) {
                    Some(at) => {
                        let used = &mut uses[at];
                        used.idle += day.open(used.last, from);
                        used.busy += (to - from.max(used.last)).max(0);
                        used.last = used.last.max(to);
                    }
                    None => uses.push(DayUse {
                        day: index,
                        first: from,
                        last: to,
                        idle: 0,
                        late: day.late(from),
                        busy: to - from,
                    }),
                }
            }
        }
        uses
    }

    fn excess_idle(&self, used: &DayUse) -> i64 {
        self.max_idle.map_or(0, |limit| (used.idle - limit).max(0))
    }

    /// The days with less occupied than they have to be, with how much is occupied.
    fn short(&self, uses: &[DayUse]) -> Vec<(&Day, i64)> {
        self.days
            .iter()
            .enumerate()
            .filter(|(_, day)| day.wanted > 0)
            .map(|(index, day)| {
                let used = uses.iter().find(|used| used.day == index);
                (day, used.map_or(0, |used| used.busy))
            })
            .filter(|(day, busy)| *busy < day.wanted)
            .collect()
    }

    fn shortfall(&self, uses: &[DayUse]) -> i64 {
        self.short(uses)
            .iter()
            .map(|(day, busy)| day.wanted - busy)
            .sum()
    }

    /// How far `stretches` are from holding every limit, in units to be added. A unit that closes a
    /// hole on a day that is short as well counts for both, so filling a day from its edge is worth
    /// more than beginning a hole. The stretches need not be sorted.
    pub(crate) fn missing(&self, stretches: &mut [Stretch]) -> i64 {
        stretches.sort_unstable();
        let uses = self.uses(stretches);
        let holes: i64 = uses
            .iter()
            .map(|used| match self.max_idle {
                _ if used.late == 0 => self.excess_idle(used),
                // Something has to go before the day, and what it leaves free up to there is idle.
                Some(limit) => (used.late + used.idle - limit).max(1),
                None => 1,
            })
            .sum();
        holes + self.shortfall(&uses)
    }
}

/// Sorts and joins what overlaps or touches; empty stretches go.
fn merge(stretches: &mut Vec<Stretch>) {
    stretches.retain(|(start, end)| start < end);
    stretches.sort_unstable();
    stretches.dedup_by(|next, held| {
        let joined = next.0 <= held.1;
        if joined {
            held.1 = held.1.max(next.1);
        }
        joined
    });
}

/// What an assignment says about the tasks of a holder.
struct Occupied {
    /// Of the tasks that are certain, sorted by start.
    stretches: Vec<Stretch>,
    /// Total duration of the tasks that may still go anywhere, or turn out not to be the holder's.
    open: i64,
    /// The durations [`Self::open`] adds up.
    open_tasks: Vec<i64>,
}

/// Where `task` lies: `Some(None)` while that is open, `None` if the holder does not have it.
fn placed(task: &BucketedTask, assignment: &HashMap<VariableId, i64>) -> Option<Option<Stretch>> {
    let present = match task.presence {
        None => true,
        Some(presence) => match assignment.get(&presence) {
            Some(1) => true,
            Some(_) => return None,
            None => false,
        },
    };
    Some(
        assignment
            .get(&task.start)
            .filter(|_| present)
            .map(|&start| (start, start.saturating_add(task.duration.max(1)))),
    )
}

fn occupied(tasks: &[BucketedTask], assignment: &HashMap<VariableId, i64>) -> Occupied {
    let mut stretches = Vec::with_capacity(tasks.len());
    let mut open_tasks = Vec::new();
    for task in tasks {
        match placed(task, assignment) {
            Some(Some(stretch)) => stretches.push(stretch),
            Some(None) => open_tasks.push(task.duration.max(1)),
            None => {}
        }
    }
    stretches.sort_unstable();
    Occupied {
        stretches,
        open: open_tasks
            .iter()
            .fold(0i64, |sum, &units| sum.saturating_add(units)),
        open_tasks,
    }
}

fn scope_of(
    tasks: &[BucketedTask],
    further: impl IntoIterator<Item = VariableId>,
) -> Vec<VariableId> {
    let mut scope: Vec<VariableId> = tasks
        .iter()
        .flat_map(|task| std::iter::once(task.start).chain(task.presence))
        .chain(further)
        .collect();
    scope.sort_unstable();
    scope.dedup();
    scope
}

fn to_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

fn units(count: i64) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} unit{plural}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DayBound {
    MaximumIdle,
    LatestStart,
    MinimumLoad,
}

impl DayBound {
    const fn name(self) -> &'static str {
        match self {
            Self::MaximumIdle => "MaximumDailyIdle",
            Self::LatestStart => "LatestDailyStart",
            Self::MinimumLoad => "MinimumDailyLoad",
        }
    }
}

/// Whether `domain` has a value in `[from, to)`.
fn reaches(domain: &Domain, from: i64, to: i64) -> bool {
    let (Some(first), Some(last)) = (domain.min(), domain.max()) else {
        return false;
    };
    let inside = |value: i64| from <= value && value < to;
    if first >= to || last < from {
        false
    } else if inside(first) || inside(last) || domain.len() as i64 == last - first + 1 {
        true
    } else {
        domain.values().into_iter().any(inside)
    }
}

/// One of the limits of a [`DayBounds`], over all days of the horizon: the open tasks can fill a
/// hole on one day or on another, but not on both.
#[derive(Debug)]
pub(crate) struct DayBoundsRule {
    bound: DayBound,
    limits: Arc<DayLimits>,
    tasks: Vec<BucketedTask>,
    /// The tasks of every part, if idle time is measured by part.
    parts: Vec<Vec<BucketedTask>>,
    /// Of the shortest day; how many days one task can begin follows from it.
    shortest: i64,
    scope: Vec<VariableId>,
}

impl DayBoundsRule {
    pub(crate) fn new(bound: DayBound, limits: Arc<DayLimits>, tasks: Vec<BucketedTask>) -> Self {
        let scope = scope_of(&tasks, []);
        let shortest = limits
            .days
            .iter()
            .map(|day| day.end - day.start)
            .min()
            .unwrap_or(1)
            .max(1);
        Self {
            bound,
            limits,
            tasks,
            parts: Vec::new(),
            shortest,
            scope,
        }
    }

    /// The limit of the idle time in the days of `parts`; `tasks` are those of all of them.
    pub(crate) fn of_parts(
        limits: Arc<DayLimits>,
        tasks: Vec<BucketedTask>,
        parts: Vec<Vec<BucketedTask>>,
    ) -> Self {
        Self {
            parts,
            ..Self::new(DayBound::MaximumIdle, limits, tasks)
        }
    }

    fn uses(&self, assignment: &HashMap<VariableId, i64>, all: &Occupied) -> Vec<DayUse> {
        if self.parts.is_empty() {
            return self.limits.uses(&all.stretches);
        }
        let parts: Vec<Vec<Stretch>> = self
            .parts
            .iter()
            .map(|tasks| occupied(tasks, assignment).stretches)
            .collect();
        self.limits.uses_of_parts(&parts)
    }

    fn count(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let occupied = occupied(&self.tasks, assignment);
        let uses = self.uses(assignment, &occupied);
        match self.bound {
            DayBound::MaximumIdle => {
                let missing: i64 = uses.iter().map(|used| self.limits.excess_idle(used)).sum();
                (missing - occupied.open).max(0)
            }
            DayBound::LatestStart => {
                let late = uses.iter().filter(|used| used.late > 0).count() as i64;
                // One open task begins one day, or several if it runs from one into the next.
                let begun: i64 = occupied
                    .open_tasks
                    .iter()
                    .map(|units| 1 + (units - 1).saturating_add(self.shortest - 1) / self.shortest)
                    .fold(0, i64::saturating_add);
                if late <= begun {
                    0
                } else {
                    uses.iter().map(|used| used.late).sum()
                }
            }
            DayBound::MinimumLoad => (self.limits.shortfall(&uses) - occupied.open).max(0),
        }
    }
}

impl Constraint for DayBoundsRule {
    fn name(&self) -> &str {
        self.bound.name()
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn is_satisfied(&self, assignment: &HashMap<VariableId, i64>) -> bool {
        self.count(assignment) == 0
    }

    fn violations(&self, assignment: &HashMap<VariableId, i64>) -> u32 {
        to_u32(self.count(assignment))
    }

    /// Beyond [`Self::is_satisfied`], every single day needs an open task that can still get there.
    fn is_satisfiable(
        &self,
        domains: &HashMap<VariableId, Domain>,
        assignment: &HashMap<VariableId, i64>,
    ) -> bool {
        if !self.is_satisfied(assignment) {
            return false;
        }
        let open: Vec<(&Domain, i64)> = self
            .tasks
            .iter()
            .filter(|task| placed(task, assignment) == Some(None))
            .filter_map(|task| Some((domains.get(&task.start)?, task.duration.max(1))))
            .collect();
        let within = |from: i64, to: i64| -> i64 {
            open.iter()
                .filter(|(domain, units)| reaches(domain, from - units + 1, to))
                .map(|(_, units)| units)
                .sum()
        };
        let uses = self.uses(assignment, &occupied(&self.tasks, assignment));
        if self.bound == DayBound::MinimumLoad {
            return self
                .limits
                .short(&uses)
                .iter()
                .all(|(day, busy)| day.wanted - busy <= within(day.start, day.end));
        }
        uses.iter().all(|used| {
            let day = &self.limits.days[used.day];
            match self.bound {
                DayBound::MaximumIdle => {
                    let excess = self.limits.excess_idle(used);
                    excess == 0 || excess <= within(used.first, used.last)
                }
                DayBound::LatestStart => {
                    used.late == 0
                        || day.deadline.is_some_and(|deadline| {
                            open.iter().any(|(domain, units)| {
                                reaches(domain, day.start - units + 1, deadline + 1)
                            })
                        })
                }
                DayBound::MinimumLoad => true,
            }
        })
    }

    /// Names what lies on the days that break the limit, and nothing on the others.
    fn explain(&self, assignment: &Assignment) -> Option<Explanation> {
        if self.is_satisfied(assignment) {
            return None;
        }
        let uses = self.uses(assignment, &occupied(&self.tasks, assignment));
        let broken: Vec<(&Day, String)> = match self.bound {
            DayBound::MaximumIdle => uses
                .iter()
                .filter(|used| self.limits.excess_idle(used) > 0)
                .map(|used| {
                    let day = &self.limits.days[used.day];
                    let message = format!(
                        "{} free between activities in [{}, {}), at most {} allowed",
                        units(used.idle),
                        day.start,
                        day.end,
                        self.limits.max_idle.unwrap_or(0)
                    );
                    (day, message)
                })
                .collect(),
            DayBound::LatestStart => uses
                .iter()
                .filter(|used| used.late > 0)
                .map(|used| {
                    let day = &self.limits.days[used.day];
                    let message = format!(
                        "first activity in [{}, {}) starts at {}, at the latest {} allowed",
                        day.start,
                        day.end,
                        used.first,
                        day.deadline.unwrap_or(day.start)
                    );
                    (day, message)
                })
                .collect(),
            DayBound::MinimumLoad => self
                .limits
                .short(&uses)
                .into_iter()
                .map(|(day, busy)| {
                    let message = format!(
                        "{} occupied in [{}, {}), at least {} required",
                        units(busy),
                        day.start,
                        day.end,
                        day.wanted
                    );
                    (day, message)
                })
                .collect(),
        };
        let involved = self
            .tasks
            .iter()
            .filter(|task| {
                placed(task, assignment)
                    .flatten()
                    .is_some_and(|(from, to)| {
                        broken
                            .iter()
                            .any(|(day, _)| from < day.end && day.start < to)
                    })
            })
            .flat_map(|task| std::iter::once(task.start).chain(task.presence))
            .collect();
        let messages: Vec<String> = broken.into_iter().map(|(_, message)| message).collect();
        Some(Explanation {
            constraint_name: self.bound.name(),
            involved,
            message: messages.join("; "),
        })
    }

    /// No domain filtering: which hole is filled by what only settles with the other tasks. A
    /// search is turned back by [`Self::is_satisfied`] on the partial assignment.
    fn propagate(&self, _domains: &mut TrailedDomains) -> PropagationResult {
        PropagationResult::Success { changed: false }
    }
}

/// No two of the starts in consecutive bucket windows.
#[derive(Debug)]
pub(crate) struct AdjacentBuckets {
    starts: Vec<VariableId>,
    /// Sorted by start.
    ranges: Vec<BucketRange>,
}

impl AdjacentBuckets {
    pub(crate) fn new(mut starts: Vec<VariableId>, mut ranges: Vec<BucketRange>) -> Self {
        starts.sort_unstable();
        starts.dedup();
        ranges.sort_unstable_by_key(|range| range.start);
        Self { starts, ranges }
    }

    fn bucket(&self, start: i64) -> Option<usize> {
        self.ranges
            .iter()
            .position(|range| range.start <= start && start < range.end)
    }

    /// How many of the starts already lie in each window.
    fn used(&self, assignment: &HashMap<VariableId, i64>) -> BTreeMap<usize, i64> {
        let mut used = BTreeMap::new();
        for start in self.starts.iter().filter_map(|var| assignment.get(var)) {
            if let Some(bucket) = self.bucket(*start) {
                *used.entry(bucket).or_insert(0) += 1;
            }
        }
        used
    }

    /// The first of each two consecutive windows in use, with how many starts would have to leave
    /// one of the two.
    fn pairs(&self, assignment: &HashMap<VariableId, i64>) -> Vec<(usize, i64)> {
        let used = self.used(assignment);
        used.iter()
            .filter_map(|(&bucket, &count)| Some((bucket, count.min(*used.get(&(bucket + 1))?))))
            .collect()
    }
}

impl Constraint for AdjacentBuckets {
    fn name(&self) -> &str {
        "AdjacentBuckets"
    }

    fn scope(&self) -> &[VariableId] {
        &self.starts
    }

    /// A further start only adds windows, so what a partial assignment breaks stays broken.
    fn is_satisfied(&self, assignment: &HashMap<VariableId, i64>) -> bool {
        self.pairs(assignment).is_empty()
    }

    fn violations(&self, assignment: &HashMap<VariableId, i64>) -> u32 {
        to_u32(self.pairs(assignment).iter().map(|(_, count)| count).sum())
    }

    fn explain(&self, assignment: &Assignment) -> Option<Explanation> {
        let pairs = self.pairs(assignment);
        if pairs.is_empty() {
            return None;
        }
        let involved = self
            .starts
            .iter()
            .copied()
            .filter(|var| {
                assignment
                    .get(var)
                    .and_then(|&start| self.bucket(start))
                    .is_some_and(|at| {
                        pairs
                            .iter()
                            .any(|&(bucket, _)| at == bucket || at == bucket + 1)
                    })
            })
            .collect();
        let message = pairs
            .iter()
            .map(|&(bucket, _)| {
                let (first, second) = (self.ranges[bucket], self.ranges[bucket + 1]);
                format!(
                    "activities start in the consecutive buckets [{}, {}) and [{}, {})",
                    first.start, first.end, second.start, second.end
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        Some(Explanation {
            constraint_name: "AdjacentBuckets",
            involved,
            message,
        })
    }

    /// Whatever has its place closes the windows next to it to the others.
    fn propagate(&self, domains: &mut TrailedDomains) -> PropagationResult {
        let mut changed = false;
        for &decided in &self.starts {
            let Some(bucket) = domains
                .get(&decided)
                .filter(|domain| domain.len() == 1)
                .and_then(Domain::min)
                .and_then(|start| self.bucket(start))
            else {
                continue;
            };
            let closed: Vec<BucketRange> = [bucket.checked_sub(1), Some(bucket + 1)]
                .into_iter()
                .flatten()
                .filter_map(|index| self.ranges.get(index).copied())
                .collect();
            for &other in self.starts.iter().filter(|&&other| other != decided) {
                let Some(domain) = domains.get(&other) else {
                    continue;
                };
                let lost: Vec<i64> = domain
                    .values()
                    .into_iter()
                    .filter(|&start| {
                        closed
                            .iter()
                            .any(|range| range.start <= start && start < range.end)
                    })
                    .collect();
                if remove(domains, other, &lost, &mut changed) {
                    return PropagationResult::Conflict;
                }
            }
        }
        PropagationResult::Success { changed }
    }
}

/// Takes `values` from the domain of `variable`; returns whether that left nothing.
fn remove(
    domains: &mut TrailedDomains,
    variable: VariableId,
    values: &[i64],
    changed: &mut bool,
) -> bool {
    if values.is_empty() {
        return false;
    }
    *changed |= domains
        .mutate(variable, |domain| {
            values.iter().filter(|&&value| domain.remove(value)).count() > 0
        })
        .unwrap_or(false);
    domains.get(&variable).is_some_and(Domain::is_empty)
}

/// A task lies entirely inside time in which a participant is occupied by others.
#[derive(Debug)]
pub(crate) struct OutsidePresence {
    start: VariableId,
    duration: i64,
    /// What the participant is occupied by, the task itself left out.
    others: Vec<BucketedTask>,
    activity: ActivityId,
    participant: ParticipantId,
    scope: Vec<VariableId>,
}

impl OutsidePresence {
    pub(crate) fn new(
        (activity, start, duration): (ActivityId, VariableId, i64),
        participant: ParticipantId,
        occupancy: Vec<BucketedTask>,
    ) -> Self {
        let others: Vec<BucketedTask> = occupancy
            .into_iter()
            .filter(|task| task.start != start)
            .collect();
        let scope = scope_of(&others, [start]);
        Self {
            start,
            duration,
            others,
            activity,
            participant,
            scope,
        }
    }

    fn uncovered(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let Some(&start) = assignment.get(&self.start) else {
            return 0;
        };
        let occupied = occupied(&self.others, assignment);
        (uncovered(start, start + self.duration, &occupied.stretches) - occupied.open).max(0)
    }
}

/// Units of `[from, to)` none of the `stretches`, which are sorted by start, covers.
pub(crate) fn uncovered(from: i64, to: i64, stretches: &[Stretch]) -> i64 {
    let mut cursor = from;
    let mut missing = 0;
    for &(start, end) in stretches {
        if start >= to {
            break;
        }
        missing += (start - cursor).max(0);
        cursor = cursor.max(end);
    }
    missing + (to - cursor).max(0)
}

impl Constraint for OutsidePresence {
    fn name(&self) -> &str {
        "OutsidePresence"
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn is_satisfied(&self, assignment: &HashMap<VariableId, i64>) -> bool {
        self.uncovered(assignment) == 0
    }

    fn violations(&self, assignment: &HashMap<VariableId, i64>) -> u32 {
        to_u32(self.uncovered(assignment))
    }

    fn explain(&self, assignment: &Assignment) -> Option<Explanation> {
        let missing = self.uncovered(assignment);
        let &start = assignment.get(&self.start)?;
        (missing > 0).then(|| Explanation {
            constraint_name: "OutsidePresence",
            involved: vec![self.start],
            message: format!(
                "{} of activity {} in [{start}, {}) outside the time participant {} is occupied",
                units(missing),
                self.activity,
                start + self.duration,
                self.participant
            ),
        })
    }

    /// Removes the starts at which some unit is out of reach for everything the participant may do.
    fn propagate(&self, domains: &mut TrailedDomains) -> PropagationResult {
        let mut reach: Vec<Stretch> = Vec::new();
        for task in &self.others {
            let possible = task
                .presence
                .is_none_or(|presence| domains.get(&presence).is_none_or(|own| own.contains(1)));
            let Some(domain) = domains.get(&task.start).filter(|_| possible) else {
                continue;
            };
            let (Some(first), Some(last)) = (domain.min(), domain.max()) else {
                continue;
            };
            if domain.len() as i64 == last - first + 1 {
                reach.push((first, last.saturating_add(task.duration)));
            } else {
                reach.extend(
                    domain
                        .values()
                        .into_iter()
                        .map(|start| (start, start.saturating_add(task.duration))),
                );
            }
        }
        merge(&mut reach);
        let Some(domain) = domains.get(&self.start) else {
            return PropagationResult::Success { changed: false };
        };
        let lost: Vec<i64> = domain
            .values()
            .into_iter()
            .filter(|&start| {
                let at = reach.partition_point(|&(_, end)| end < start + self.duration);
                reach.get(at).is_none_or(|&(from, _)| from > start)
            })
            .collect();
        let mut changed = false;
        if remove(domains, self.start, &lost, &mut changed) {
            return PropagationResult::Conflict;
        }
        PropagationResult::Success { changed }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two days of four units.
    const DAYS: [Stretch; 2] = [(0, 4), (4, 8)];

    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, bound: i64) -> i64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) % bound as u64) as i64
        }
    }

    fn ranges() -> Vec<BucketRange> {
        DAYS.iter()
            .enumerate()
            .map(|(index, &(start, end))| BucketRange::new(start, end, index))
            .collect()
    }

    /// Four tasks at the variables 0 to 3, the last one an option with its presence at 4.
    fn tasks(rng: &mut Lcg) -> Vec<BucketedTask> {
        (0..4)
            .map(|var| {
                let task = BucketedTask::new(VariableId(var), 1 + rng.below(2), 1);
                if var == 3 {
                    task.with_presence(VariableId(4))
                } else {
                    task
                }
            })
            .collect()
    }

    /// Every way to give the open ones of the variables 0 to 4 a value.
    fn completions(partial: &Assignment) -> Vec<Assignment> {
        (0..5)
            .map(VariableId)
            .fold(vec![partial.clone()], |all, var| {
                if partial.contains_key(&var) {
                    return all;
                }
                let values = if var.0 == 4 { 0..2 } else { 0..7 };
                all.iter()
                    .flat_map(|held| {
                        values.clone().map(move |value| {
                            let mut next = held.clone();
                            next.insert(var, value);
                            next
                        })
                    })
                    .collect()
            })
    }

    /// Which units the tasks occupy, one by one.
    fn busy(tasks: &[BucketedTask], assignment: &Assignment) -> [bool; 9] {
        let mut busy = [false; 9];
        for task in tasks {
            if task.presence.is_none_or(|var| assignment[&var] == 1) {
                let start = assignment[&task.start];
                for unit in start..start + task.duration {
                    busy[unit as usize] = true;
                }
            }
        }
        busy
    }

    /// A partial assignment is judged broken only if no completion holds the rule, and a complete one
    /// exactly as `expected` counts it unit by unit.
    fn agrees(
        rule: &dyn Constraint,
        rng: &mut Lcg,
        expected: impl Fn(&Assignment) -> u32,
    ) -> (usize, usize) {
        let (mut broken_early, mut open) = (0, 0);
        let mut partial = Assignment::new();
        for var in 0..5 {
            if rng.below(4) > 0 {
                let value = if var == 4 { rng.below(2) } else { rng.below(7) };
                partial.insert(VariableId(var), value);
            }
        }
        // Some of the starts an open task had are gone already.
        let mut domains: HashMap<VariableId, Domain> = (0..5)
            .map(|var| {
                let all: Vec<i64> = if var == 4 {
                    vec![0, 1]
                } else {
                    (0..7).collect()
                };
                let left: Vec<i64> = all.iter().copied().filter(|_| rng.below(3) > 0).collect();
                let left = if left.is_empty() { all } else { left };
                (VariableId(var), Domain::from_values(left))
            })
            .collect();
        for (&var, &value) in &partial {
            domains.insert(var, Domain::range(value, value));
        }
        let completions = completions(&partial);
        let mut possible = false;
        let mut still_possible = false;
        for complete in &completions {
            let count = expected(complete);
            assert_eq!(rule.violations(complete), count, "{rule:?} at {complete:?}");
            assert_eq!(rule.is_satisfied(complete), count == 0);
            assert_eq!(rule.explain(complete).is_some(), count > 0);
            possible |= count == 0;
            still_possible |= count == 0
                && complete
                    .iter()
                    .all(|(var, &value)| partial.contains_key(var) || domains[var].contains(value));
        }
        assert!(
            rule.is_satisfiable(&domains, &partial) || !still_possible,
            "{rule:?} gives up {partial:?} too early with {domains:?}"
        );
        if completions.len() > 1 {
            assert!(
                rule.is_satisfied(&partial) || !possible,
                "{rule:?} gives up {partial:?} too early"
            );
            if rule.is_satisfied(&partial) {
                open += 1;
            } else {
                broken_early += 1;
            }
        }
        (broken_early, open)
    }

    #[test]
    fn day_bounds_count_units_and_never_give_up_too_early() {
        let mut rng = Lcg(3);
        let mut seen = (0, 0);
        for _ in 0..1500 {
            let limit = rng.below(2);
            let offset = rng.below(3);
            let pause = rng.below(8);
            let blocked = rng.below(8);
            let bounds = DayBounds::new()
                .with_maximum_idle(limit as u64)
                .with_latest_start(offset)
                .with_pause(TimeWindow::new(pause, pause + 1 + rng.below(2)));
            let blocked = TimeWindow::new(blocked, blocked + 1);
            let least = rng.below(4);
            let bounds = bounds.with_minimum_load(least as u64);
            let limits = Arc::new(DayLimits::new(&ranges(), (0, 8), &bounds, &[blocked]));
            let closed = |unit: i64| {
                [bounds.pauses()[0], blocked]
                    .iter()
                    .any(|window| window.start <= unit && unit < window.end)
            };
            let tasks = tasks(&mut rng);
            // Per day the first and the last busy unit.
            let edges = |assignment: &Assignment| {
                let busy = busy(&tasks, assignment);
                DAYS.map(|(start, end)| {
                    let mut units = (start..end).filter(|&unit| busy[unit as usize]);
                    let first = units.next()?;
                    Some((first, units.next_back().unwrap_or(first), busy))
                })
            };
            let idle = DayBoundsRule::new(DayBound::MaximumIdle, limits.clone(), tasks.clone());
            let result = agrees(&idle, &mut rng, |assignment| {
                edges(assignment)
                    .into_iter()
                    .flatten()
                    .map(|(first, last, busy)| {
                        let free = (first..last)
                            .filter(|&unit| !busy[unit as usize] && !closed(unit))
                            .count() as i64;
                        (free - limit).max(0) as u32
                    })
                    .sum()
            });
            seen = (seen.0 + result.0, seen.1 + result.1);
            // Every task belongs to one part, to the other or to both.
            let parts = [1, 2].map(|part| -> Vec<BucketedTask> {
                let attended = tasks.iter().enumerate();
                attended
                    .filter(|(index, _)| (index % 3 + 1) & part != 0)
                    .map(|(_, task)| *task)
                    .collect()
            });
            let split = DayBoundsRule::of_parts(limits.clone(), tasks.clone(), parts.to_vec());
            let result = agrees(&split, &mut rng, |assignment| {
                let busy = parts.each_ref().map(|part| busy(part, assignment));
                DAYS.iter()
                    .map(|&(start, end)| {
                        let waits = |unit: i64| {
                            busy.iter().any(|busy| {
                                let busy = |unit: i64| busy[unit as usize];
                                !busy(unit) && (start..unit).any(busy) && (unit + 1..end).any(busy)
                            })
                        };
                        let free = (start..end)
                            .filter(|&unit| waits(unit) && !closed(unit))
                            .count() as i64;
                        (free - limit).max(0) as u32
                    })
                    .sum()
            });
            seen = (seen.0 + result.0, seen.1 + result.1);
            let short = DayBoundsRule::new(DayBound::MinimumLoad, limits.clone(), tasks.clone());
            let result = agrees(&short, &mut rng, |assignment| {
                let busy = busy(&tasks, assignment);
                DAYS.iter()
                    .map(|&(start, end)| {
                        let open = (start..end).filter(|&unit| !closed(unit)).count() as i64;
                        let used = (start..end).filter(|&unit| busy[unit as usize]).count() as i64;
                        (least.min(open) - used).max(0) as u32
                    })
                    .sum()
            });
            seen = (seen.0 + result.0, seen.1 + result.1);
            let late = DayBoundsRule::new(DayBound::LatestStart, limits, tasks.clone());
            let result = agrees(&late, &mut rng, |assignment| {
                DAYS.iter()
                    .zip(edges(assignment))
                    .filter_map(|(&(start, end), edges)| {
                        let (first, _, _) = edges?;
                        let open = (start..end).find(|&unit| !closed(unit))?;
                        let deadline = open.max(start + offset);
                        let units = (deadline..first).filter(|&unit| !closed(unit)).count();
                        (first > deadline).then_some(units.max(1) as u32)
                    })
                    .sum()
            });
            seen = (seen.0 + result.0, seen.1 + result.1);
        }
        assert!(seen.0 > 50 && seen.1 > 50, "both cases occur: {seen:?}");
    }

    #[test]
    fn presence_counts_units_and_never_gives_up_too_early() {
        let mut rng = Lcg(5);
        let mut seen = (0, 0);
        for _ in 0..1500 {
            let tasks = tasks(&mut rng);
            let duration = 1 + rng.below(2);
            let mut occupancy = tasks.clone();
            occupancy[0] = BucketedTask::new(VariableId(0), duration, 1);
            let rule = OutsidePresence::new(
                (ActivityId(1), VariableId(0), duration),
                ParticipantId(1),
                occupancy,
            );
            let result = agrees(&rule, &mut rng, |assignment| {
                let busy = busy(&tasks[1..], assignment);
                let start = assignment[&VariableId(0)];
                (start..start + duration)
                    .filter(|&unit| !busy[unit as usize])
                    .count() as u32
            });
            seen = (seen.0 + result.0, seen.1 + result.1);
        }
        assert!(seen.0 > 50 && seen.1 > 50, "both cases occur: {seen:?}");
    }

    /// The propagation removes a start only if no completion allows it.
    #[test]
    fn propagation_keeps_every_start_that_is_still_possible() {
        let mut rng = Lcg(7);
        let mut removed = 0;
        for round in 0..300 {
            let mut domains: HashMap<VariableId, Domain> = (0..4)
                .map(|var| {
                    let values: Vec<i64> = (0..7).filter(|_| rng.below(3) == 0).collect();
                    (
                        VariableId(var),
                        Domain::from_values(if values.is_empty() { vec![2] } else { values }),
                    )
                })
                .collect();
            domains.insert(VariableId(4), Domain::range(0, rng.below(2)));
            let rule: Box<dyn Constraint> = if round % 2 == 0 {
                Box::new(OutsidePresence::new(
                    (ActivityId(1), VariableId(0), 1),
                    ParticipantId(1),
                    tasks(&mut rng),
                ))
            } else {
                Box::new(AdjacentBuckets::new(
                    (0..3).map(VariableId).collect(),
                    (0..4)
                        .map(|day| BucketRange::new(day * 2, day * 2 + 2, day as usize))
                        .collect(),
                ))
            };
            let mut narrowed = TrailedDomains::new(domains.clone());
            let conflict = rule.propagate(&mut narrowed) == PropagationResult::Conflict;
            for complete in completions(&Assignment::new()) {
                let allowed = complete
                    .iter()
                    .all(|(var, &value)| domains[var].contains(value));
                if allowed && rule.is_satisfied(&complete) {
                    assert!(!conflict, "{rule:?} gives up {domains:?}");
                    for (var, &value) in &complete {
                        assert!(narrowed.get(var).unwrap().contains(value), "{rule:?}");
                    }
                }
            }
            removed += usize::from(
                conflict
                    || (0..5)
                        .any(|var| narrowed.get(&VariableId(var)) != domains.get(&VariableId(var))),
            );
        }
        assert!(removed > 50, "{removed}");
    }

    #[test]
    fn adjacent_buckets_name_only_the_neighbours() {
        let rule = AdjacentBuckets::new(
            (0..4).map(VariableId).collect(),
            (0..6)
                .map(|day| BucketRange::new(day * 2, day * 2 + 2, day as usize))
                .collect(),
        );
        // Days 0, 1, 1 and 3.
        let assignment: Assignment = [(0, 1), (1, 2), (2, 3), (3, 6)]
            .map(|(var, start)| (VariableId(var), start))
            .into();
        assert_eq!(rule.violations(&assignment), 1);
        assert_eq!(
            rule.explain(&assignment).unwrap().involved,
            [0, 1, 2].map(VariableId)
        );
    }
}
