use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::RangeInclusive;

pub const DEFAULT_CAPACITY_DIMENSION: &str = "units";

macro_rules! identifier {
    ($name:ident, $prefix:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub u64);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }
    };
}

identifier!(ResourceId, "r");
identifier!(ParticipantId, "p");
identifier!(ActivityId, "a");
identifier!(ParticipantGroupId, "pg");
identifier!(ResourcePoolId, "rp");
identifier!(ParticipantPoolId, "pp");

/// Half-open integer time interval `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeWindow {
    pub start: i64,
    pub end: i64,
}

impl TimeWindow {
    pub const fn new(start: i64, end: i64) -> Self {
        Self { start, end }
    }

    pub const fn is_valid(self) -> bool {
        self.start < self.end
    }

    pub fn duration(self) -> Option<u64> {
        u64::try_from(self.end.checked_sub(self.start)?).ok()
    }

    /// The start slots an activity of `duration` may **not** use because it would occupy part of
    /// this window — the occupancy rule, not the "start inside the range" one.
    ///
    /// `[start, start + duration)` touching `[self.start, self.end)`: blocking the single hour 9
    /// forbids a start at 8 only for a two-hour activity, and forbids 9 for every activity. Because
    /// the window is half-open, a blocked house is `[s, s + 1)`, never `[s, s + 1]`.
    pub fn blocked_starts(self, duration: i64) -> RangeInclusive<i64> {
        self.start.saturating_sub(duration).saturating_add(1)..=self.end.saturating_sub(1)
    }

    /// `self.blocked_starts(duration).contains(&start)`, for callers that only need to ask.
    pub fn occupies(self, start: i64, duration: i64) -> bool {
        self.blocked_starts(duration).contains(&start)
    }
}

/// Capacity-constrained entity consumed by activities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    id: ResourceId,
    name: String,
    capacities: BTreeMap<String, u32>,
    attributes: BTreeMap<String, String>,
    resource_type: String,
    features: BTreeSet<String>,
    unavailable_ranges: Vec<(i64, i64)>,
    blocked_windows: Vec<TimeWindow>,
}

impl Resource {
    pub fn new(id: ResourceId, name: impl Into<String>, capacity: u32) -> Self {
        let capacities = BTreeMap::from([(DEFAULT_CAPACITY_DIMENSION.to_string(), capacity)]);
        Self {
            id,
            name: name.into(),
            capacities,
            attributes: BTreeMap::new(),
            resource_type: "resource".to_string(),
            features: BTreeSet::new(),
            unavailable_ranges: Vec::new(),
            blocked_windows: Vec::new(),
        }
    }

    pub fn with_capacity_dimension(mut self, dimension: impl Into<String>, capacity: u32) -> Self {
        self.capacities.insert(dimension.into(), capacity);
        self
    }

    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    pub fn with_type(mut self, resource_type: impl Into<String>) -> Self {
        self.resource_type = resource_type.into();
        self
    }

    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.features.insert(feature.into());
        self
    }

    /// Marks `[start, end]` (inclusive) as a time range this resource cannot be booked in,
    /// e.g. a gym only usable 08–16 (AllowedTime: forbid the hours outside that window).
    pub fn with_unavailable_range(mut self, start: i64, end: i64) -> Self {
        self.unavailable_ranges.push((start, end));
        self
    }

    pub const fn id(&self) -> ResourceId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn capacity(&self) -> u32 {
        self.capacities[DEFAULT_CAPACITY_DIMENSION]
    }

    pub fn capacities(&self) -> &BTreeMap<String, u32> {
        &self.capacities
    }

    pub fn attributes(&self) -> &BTreeMap<String, String> {
        &self.attributes
    }

    pub fn resource_type(&self) -> &str {
        &self.resource_type
    }

    pub fn features(&self) -> &BTreeSet<String> {
        &self.features
    }

    pub fn unavailable_ranges(&self) -> &[(i64, i64)] {
        &self.unavailable_ranges
    }

    /// Blocks a whole window instead of a start: no activity may **occupy** any part of it, however
    /// long it is. Unlike [`Self::with_unavailable_range`] this is duration-aware — see
    /// [`TimeWindow::blocked_starts`].
    pub fn with_blocked_window(mut self, window: TimeWindow) -> Self {
        self.blocked_windows.push(window);
        self
    }

    pub fn blocked_windows(&self) -> &[TimeWindow] {
        &self.blocked_windows
    }
}

/// Named set of interchangeable resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourcePool {
    pub id: ResourcePoolId,
    pub name: String,
    pub resources: Vec<ResourceId>,
}

impl ResourcePool {
    pub fn new(
        id: ResourcePoolId,
        name: impl Into<String>,
        resources: impl IntoIterator<Item = ResourceId>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            resources: resources.into_iter().collect(),
        }
    }
}

/// Person or group whose simultaneous activities can be detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    id: ParticipantId,
    name: String,
    attributes: BTreeMap<String, String>,
    unavailable_ranges: Vec<(i64, i64)>,
    blocked_windows: Vec<TimeWindow>,
    day_bounds: Vec<DayBounds>,
}

/// Bounds on the shape of every day a participant is active in, attached with
/// [`Participant::with_day_bounds`].
///
/// A day is one concrete bucket window (see [`bucket_windows`]), so the same day of two cycles is
/// two days, and it is active if the participant occupies anything in it. Only
/// [`Self::with_minimum_load`] speaks about days without any activity as well. Hard unless
/// [`Self::soft`] turns the bounds into a preference.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayBounds {
    max_idle: Option<u64>,
    latest_start: Option<i64>,
    min_load: Option<u64>,
    pauses: Vec<TimeWindow>,
    parts: Vec<Vec<ActivityId>>,
    penalty: Option<SoftPenalty>,
}

impl DayBounds {
    /// Bounds that ask for nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// At most `limit` free units per day between the start of the first and the end of the last
    /// activity. Time inside a pause ([`Self::with_pause`]) or one of the participant's blocked
    /// windows is not free.
    pub fn with_maximum_idle(mut self, limit: u64) -> Self {
        self.max_idle = Some(limit);
        self
    }

    /// The first activity of a day starts at this offset from the start of the bucket window or
    /// earlier. Where everything up to and including the offset is pause or blocked, the first unit
    /// after that is the latest start instead.
    pub fn with_latest_start(mut self, offset: i64) -> Self {
        self.latest_start = Some(offset);
        self
    }

    /// At least `limit` occupied units on every day, also on one that would otherwise stay free —
    /// where [`DayRuleKind::MinimumLoad`] excuses a day without any activity. A day with less open
    /// time than `limit` has to be occupied as long as it is open; time inside a pause
    /// ([`Self::with_pause`]) or one of the participant's blocked windows is not open, so a day
    /// closed as a whole asks for nothing. Days are those the activities of the problem may use.
    pub fn with_minimum_load(mut self, limit: u64) -> Self {
        self.min_load = Some(limit);
        self
    }

    /// Adds a window, in absolute time, in which being free is no idle time. An activity may still
    /// take place in it.
    pub fn with_pause(mut self, window: TimeWindow) -> Self {
        self.pauses.push(window);
        self
    }

    /// Adds a part of a participant that stands for several and splits up at times, given by the
    /// activities this part attends. With parts, [`Self::with_maximum_idle`] looks at each of them:
    /// a unit is free if at least one part is free in it between its own first and last activity of
    /// the day, and it counts once however many parts that are. The other bounds stay with the
    /// participant as a whole.
    ///
    /// An activity can belong to several parts, and the participant need not take part in it.
    /// Activities the problem does not have are ignored.
    pub fn with_part(mut self, activities: impl IntoIterator<Item = ActivityId>) -> Self {
        self.parts.push(activities.into_iter().collect());
        self
    }

    /// Turns the bounds into a preference: every unit they are missed by costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }

    pub const fn maximum_idle(&self) -> Option<u64> {
        self.max_idle
    }

    pub const fn latest_start(&self) -> Option<i64> {
        self.latest_start
    }

    pub const fn minimum_load(&self) -> Option<u64> {
        self.min_load
    }

    pub fn pauses(&self) -> &[TimeWindow] {
        &self.pauses
    }

    /// What each part attends, see [`Self::with_part`].
    pub fn parts(&self) -> &[Vec<ActivityId>] {
        &self.parts
    }

    /// `None`: hard bounds.
    pub const fn penalty(&self) -> Option<&SoftPenalty> {
        self.penalty.as_ref()
    }

    /// The bound on the idle time of the parts, if there are any, and what is left for the
    /// participant as a whole.
    pub(crate) fn split_by_part(mut self) -> (Option<Self>, Self) {
        if self.parts.is_empty() || self.max_idle.is_none() {
            return (None, self);
        }
        let by_part = Self {
            latest_start: None,
            min_load: None,
            ..self.clone()
        };
        self.max_idle = None;
        (Some(by_part), self)
    }
}

/// Domain-neutral participant group. Memberships are stored separately so groups can overlap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantGroup {
    pub id: ParticipantGroupId,
    pub name: String,
}

/// Named set of interchangeable participants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantPool {
    pub id: ParticipantPoolId,
    pub name: String,
    pub participants: Vec<ParticipantId>,
}

impl ParticipantPool {
    pub fn new(
        id: ParticipantPoolId,
        name: impl Into<String>,
        participants: impl IntoIterator<Item = ParticipantId>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            participants: participants.into_iter().collect(),
        }
    }
}

impl ParticipantGroup {
    pub fn new(id: ParticipantGroupId, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupMember {
    Participant(ParticipantId),
    Group(ParticipantGroupId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupMembership {
    pub group: ParticipantGroupId,
    pub member: GroupMember,
}

impl GroupMembership {
    pub const fn participant(group: ParticipantGroupId, participant: ParticipantId) -> Self {
        Self {
            group,
            member: GroupMember::Participant(participant),
        }
    }

    pub const fn subgroup(group: ParticipantGroupId, subgroup: ParticipantGroupId) -> Self {
        Self {
            group,
            member: GroupMember::Group(subgroup),
        }
    }
}

impl Participant {
    pub fn new(id: ParticipantId, name: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            attributes: BTreeMap::new(),
            unavailable_ranges: Vec::new(),
            blocked_windows: Vec::new(),
            day_bounds: Vec::new(),
        }
    }

    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    /// Marks `[start, end]` (inclusive) as a time range this participant is unavailable in,
    /// e.g. a teacher not available on Tuesdays (Availability).
    ///
    /// This blocks **starts** inside the range. To forbid occupying the range at all — "the person
    /// is not bookable in these hours", whatever the activity's length — use
    /// [`Self::with_blocked_window`] instead.
    pub fn with_unavailable_range(mut self, start: i64, end: i64) -> Self {
        self.unavailable_ranges.push((start, end));
        self
    }

    /// Blocks a whole window instead of a start: no activity this participant attends may
    /// **occupy** any part of it, however long it is. That is what a timetable means by "this
    /// person is not available in the 3rd period" — see [`TimeWindow::blocked_starts`].
    pub fn with_blocked_window(mut self, window: TimeWindow) -> Self {
        self.blocked_windows.push(window);
        self
    }

    /// Bounds the shape of every day this participant is active in. Each call adds a rule of its own,
    /// so a hard limit and a stricter preference can stand side by side.
    pub fn with_day_bounds(mut self, bounds: DayBounds) -> Self {
        self.day_bounds.push(bounds);
        self
    }

    pub const fn id(&self) -> ParticipantId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn unavailable_ranges(&self) -> &[(i64, i64)] {
        &self.unavailable_ranges
    }

    pub fn blocked_windows(&self) -> &[TimeWindow] {
        &self.blocked_windows
    }

    pub fn day_bounds(&self) -> &[DayBounds] {
        &self.day_bounds
    }

    /// The participant without the rule that asks for occupied time: whoever takes bookings one by
    /// one starts with empty days.
    pub(crate) fn without_minimum_load(mut self) -> Self {
        for bounds in &mut self.day_bounds {
            bounds.min_load = None;
        }
        self
    }

    pub fn attributes(&self) -> &BTreeMap<String, String> {
        &self.attributes
    }
}

/// Exact capacity demand on a resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceRequirement {
    resource: Option<ResourceId>,
    resource_type: Option<String>,
    pool: Option<ResourcePoolId>,
    candidates: BTreeSet<ResourceId>,
    required_features: BTreeSet<String>,
    minimum_capacity: u32,
    minimum_capacity_dimension: String,
    dimension: String,
    units: u32,
    attributes: BTreeMap<String, String>,
}

impl ResourceRequirement {
    pub fn new(resource: ResourceId, units: u32) -> Self {
        Self {
            resource: Some(resource),
            resource_type: None,
            pool: None,
            candidates: BTreeSet::new(),
            required_features: BTreeSet::new(),
            minimum_capacity: units,
            minimum_capacity_dimension: DEFAULT_CAPACITY_DIMENSION.to_string(),
            dimension: DEFAULT_CAPACITY_DIMENSION.to_string(),
            units,
            attributes: BTreeMap::new(),
        }
    }

    /// Requires `resource` to offer at least `units` of a named capacity dimension — a size, such
    /// as 20 seats of a room (see [`Resource::with_capacity_dimension`]). `compile` refuses a
    /// resource that is smaller or lacks the dimension.
    ///
    /// Only [`DEFAULT_CAPACITY_DIMENSION`] is shared between simultaneous activities; for any
    /// other dimension the activity occupies one parallel unit of the resource, whatever its size.
    pub fn for_dimension(resource: ResourceId, dimension: impl Into<String>, units: u32) -> Self {
        let dimension = dimension.into();
        Self {
            resource: Some(resource),
            resource_type: None,
            pool: None,
            candidates: BTreeSet::new(),
            required_features: BTreeSet::new(),
            minimum_capacity: units,
            minimum_capacity_dimension: dimension.clone(),
            dimension,
            units,
            attributes: BTreeMap::new(),
        }
    }

    /// Declares a requirement resolved by type/capacity/features instead of a fixed resource.
    pub fn matching(resource_type: impl Into<String>, units: u32) -> Self {
        Self {
            resource: None,
            resource_type: Some(resource_type.into()),
            pool: None,
            candidates: BTreeSet::new(),
            required_features: BTreeSet::new(),
            minimum_capacity: units,
            minimum_capacity_dimension: DEFAULT_CAPACITY_DIMENSION.to_string(),
            dimension: DEFAULT_CAPACITY_DIMENSION.to_string(),
            units,
            attributes: BTreeMap::new(),
        }
    }

    pub fn from_pool(pool: ResourcePoolId, units: u32) -> Self {
        let mut requirement = Self::matching("resource", units);
        requirement.resource_type = None;
        requirement.pool = Some(pool);
        requirement
    }

    pub fn with_candidate(mut self, resource: ResourceId) -> Self {
        self.candidates.insert(resource);
        self
    }

    pub fn with_feature(mut self, feature: impl Into<String>) -> Self {
        self.required_features.insert(feature.into());
        self
    }

    pub fn with_minimum_capacity(mut self, capacity: u32) -> Self {
        self.minimum_capacity = capacity;
        self
    }

    /// Like `with_minimum_capacity`, but checked against a named capacity dimension (for example
    /// a size such as seats) instead of the parallel units. A resource without that dimension
    /// does not match.
    pub fn with_minimum_capacity_in(mut self, dimension: impl Into<String>, capacity: u32) -> Self {
        self.minimum_capacity_dimension = dimension.into();
        self.minimum_capacity = capacity;
        self
    }

    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    pub const fn resource(&self) -> ResourceId {
        self.resource
            .expect("resource() is only available for exact requirements")
    }

    pub const fn exact_resource(&self) -> Option<ResourceId> {
        self.resource
    }

    pub fn resource_type(&self) -> Option<&str> {
        self.resource_type.as_deref()
    }

    pub const fn pool(&self) -> Option<ResourcePoolId> {
        self.pool
    }

    pub fn candidates(&self) -> &BTreeSet<ResourceId> {
        &self.candidates
    }

    pub fn required_features(&self) -> &BTreeSet<String> {
        &self.required_features
    }

    pub const fn minimum_capacity(&self) -> u32 {
        self.minimum_capacity
    }

    pub fn minimum_capacity_dimension(&self) -> &str {
        &self.minimum_capacity_dimension
    }

    /// Whether `resource` is large enough in the minimum-capacity dimension.
    pub fn fits_capacity_of(&self, resource: &Resource) -> bool {
        resource
            .capacities()
            .get(&self.minimum_capacity_dimension)
            .is_some_and(|capacity| *capacity >= self.minimum_capacity)
    }

    pub fn dimension(&self) -> &str {
        &self.dimension
    }

    pub const fn units(&self) -> u32 {
        self.units
    }

    /// Units of [`DEFAULT_CAPACITY_DIMENSION`] the activity occupies while it runs: a size in
    /// another dimension is a property the resource must have, not something activities share.
    pub(crate) fn parallel_units(&self) -> u32 {
        if self.dimension == DEFAULT_CAPACITY_DIMENSION {
            self.units
        } else {
            1
        }
    }

    pub fn attributes(&self) -> &BTreeMap<String, String> {
        &self.attributes
    }
}

/// One participant chosen from an exact id, a named pool, or an explicit candidate set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantRequirement {
    participant: Option<ParticipantId>,
    pool: Option<ParticipantPoolId>,
    candidates: BTreeSet<ParticipantId>,
}

impl ParticipantRequirement {
    pub fn new(participant: ParticipantId) -> Self {
        Self {
            participant: Some(participant),
            pool: None,
            candidates: BTreeSet::new(),
        }
    }

    pub fn matching() -> Self {
        Self {
            participant: None,
            pool: None,
            candidates: BTreeSet::new(),
        }
    }

    pub fn from_pool(pool: ParticipantPoolId) -> Self {
        Self {
            participant: None,
            pool: Some(pool),
            candidates: BTreeSet::new(),
        }
    }

    pub fn with_candidate(mut self, participant: ParticipantId) -> Self {
        self.candidates.insert(participant);
        self
    }

    pub const fn exact_participant(&self) -> Option<ParticipantId> {
        self.participant
    }

    pub const fn pool(&self) -> Option<ParticipantPoolId> {
        self.pool
    }

    pub fn candidates(&self) -> &BTreeSet<ParticipantId> {
        &self.candidates
    }
}

/// Scheduling demand independent of any concrete solution assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    id: ActivityId,
    name: String,
    allowed_window: TimeWindow,
    duration: u64,
    participants: Vec<ParticipantId>,
    participant_groups: Vec<ParticipantGroupId>,
    participant_requirements: Vec<ParticipantRequirement>,
    requirements: Vec<ResourceRequirement>,
    presence_of: Vec<ParticipantId>,
    /// The sets of [`SchedulingProblem::with_no_adjacent_days`] this activity belongs to.
    separations: Vec<Separation>,
}

/// Membership of one activity in a set that keeps a day between its members. `SchedulingProblem` has
/// only public fields, so the sets live here instead of in a field of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Separation {
    set: usize,
    penalty: Option<SoftPenalty>,
}

impl Activity {
    pub fn new(
        id: ActivityId,
        name: impl Into<String>,
        allowed_window: TimeWindow,
        duration: u64,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            allowed_window,
            duration,
            participants: Vec::new(),
            participant_groups: Vec::new(),
            participant_requirements: Vec::new(),
            requirements: Vec::new(),
            presence_of: Vec::new(),
            separations: Vec::new(),
        }
    }

    pub fn with_participant(mut self, participant: ParticipantId) -> Self {
        self.participants.push(participant);
        self
    }

    pub fn with_requirement(mut self, requirement: ResourceRequirement) -> Self {
        self.requirements.push(requirement);
        self
    }

    /// The activity lies entirely inside time in which `participant` is occupied by other
    /// activities, such as a check-up during somebody's shift. A hard rule; it does not make the
    /// participant attend the activity.
    pub fn with_presence_of(mut self, participant: ParticipantId) -> Self {
        if !self.presence_of.contains(&participant) {
            self.presence_of.push(participant);
        }
        self
    }

    /// Replaces the window the activity may be placed in — e.g. pinning it to the start it has in
    /// an earlier solution, so that only its resources are chosen anew.
    pub fn with_allowed_window(mut self, window: TimeWindow) -> Self {
        self.allowed_window = window;
        self
    }

    pub fn with_participant_group(mut self, group: ParticipantGroupId) -> Self {
        self.participant_groups.push(group);
        self
    }

    pub fn with_participant_requirement(mut self, requirement: ParticipantRequirement) -> Self {
        self.participant_requirements.push(requirement);
        self
    }

    pub const fn id(&self) -> ActivityId {
        self.id
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub const fn allowed_window(&self) -> TimeWindow {
        self.allowed_window
    }

    pub const fn duration(&self) -> u64 {
        self.duration
    }

    pub fn participants(&self) -> &[ParticipantId] {
        &self.participants
    }

    pub fn participant_groups(&self) -> &[ParticipantGroupId] {
        &self.participant_groups
    }

    pub fn participant_requirements(&self) -> &[ParticipantRequirement] {
        &self.participant_requirements
    }

    pub fn requirements(&self) -> &[ResourceRequirement] {
        &self.requirements
    }

    /// Whose occupied time the activity has to lie in, see [`Self::with_presence_of`].
    pub fn presence_of(&self) -> &[ParticipantId] {
        &self.presence_of
    }

    /// Whether `window` has this activity's duration and lies inside its allowed window.
    pub(crate) fn admits(&self, window: TimeWindow) -> bool {
        window.duration() == Some(self.duration)
            && window.start >= self.allowed_window.start
            && window.end <= self.allowed_window.end
    }
}

/// Concrete placement of one activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub activity: ActivityId,
    pub window: TimeWindow,
    pub resources: Vec<ResourceId>,
    pub participants: Vec<ParticipantId>,
}

impl Assignment {
    pub const fn new(activity: ActivityId, window: TimeWindow) -> Self {
        Self {
            activity,
            window,
            resources: Vec::new(),
            participants: Vec::new(),
        }
    }

    pub fn with_resource(mut self, resource: ResourceId) -> Self {
        self.resources.push(resource);
        self
    }

    pub fn with_participant(mut self, participant: ParticipantId) -> Self {
        self.participants.push(participant);
        self
    }
}

/// Public score independent of the underlying solver representation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Score {
    pub hard: i64,
    pub strong: i64,
    pub medium: i64,
    pub weak: i64,
    pub soft: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ScoreLevel {
    Strong,
    Medium,
    Weak,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoreComponent {
    pub category: String,
    pub level: ScoreLevel,
    pub value: i64,
    pub activity: Option<ActivityId>,
}

/// A solved set of activity placements and its aggregate score.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Solution {
    pub assignments: Vec<Assignment>,
    pub score: Score,
    pub score_components: Vec<ScoreComponent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictSeverity {
    Blocking,
    Advisory,
}

/// How a conflict that names a [`Participant`] is reported (plan 26, §1).
///
/// The core detects a participant collision either way — this only decides the verdict. The
/// default keeps the booking-desk semantics: a double-booked person is reported, but accepting
/// it stays the caller's decision. A domain in which a person physically cannot be in two
/// places — one teacher, two lessons — opts into [`Self::Blocking`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ParticipantConflictPolicy {
    /// Report the collision as `Advisory`; the caller decides what to do with it.
    #[default]
    Advisory,
    /// Report the collision as `Blocking`, exactly like a resource collision.
    Blocking,
}

impl ParticipantConflictPolicy {
    /// The severity a `Participant`-named conflict is reported with under this policy.
    pub const fn severity(self) -> ConflictSeverity {
        match self {
            Self::Advisory => ConflictSeverity::Advisory,
            Self::Blocking => ConflictSeverity::Blocking,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntityRef {
    Resource(ResourceId),
    Participant(ParticipantId),
    Activity(ActivityId),
}

/// Structured scheduling conflict suitable for direct display or app-side localization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub severity: ConflictSeverity,
    pub constraint_name: String,
    pub involved: Vec<ActivityId>,
    pub entity: Option<EntityRef>,
    pub message: String,
}

/// The full verdict on one [`Solution`], obtained without mutating it (plan 31, E0.1).
///
/// Unlike the single-move [`crate::MoveEvaluation`] this checks every activity of the solution at
/// once. A partial solution is made explicit: every modeled activity without an assignment is
/// reported as a blocking `Unassigned` conflict, and an assignment naming an activity the problem
/// no longer contains is reported as a blocking `ActivityDomain` conflict — never a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolutionCheck {
    pub is_feasible: bool,
    pub hard_violations: Vec<Conflict>,
    pub warnings: Vec<Conflict>,
    /// The absolute score of the checked solution (not a delta).
    pub score: Score,
    pub score_components: Vec<ScoreComponent>,
    pub explanations: Vec<String>,
}

/// Exact single-activity change checked against a [`crate::SchedulingState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedActivity {
    name: String,
    window: TimeWindow,
    participants: Vec<ParticipantId>,
    requirements: Vec<ResourceRequirement>,
    presence_of: Vec<ParticipantId>,
    excluding: Option<ActivityId>,
}

/// One reusable slot inside a periodic schedule template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotTemplate {
    pub name: String,
    pub offset: i64,
    pub duration: u64,
}

impl SlotTemplate {
    pub fn new(name: impl Into<String>, offset: i64, duration: u64) -> Self {
        Self {
            name: name.into(),
            offset,
            duration,
        }
    }
}

/// A recurring break within a day (e.g. lunch, recess). `window` is
/// day-relative, like [`SlotTemplate::offset`]. No activity may be placed so
/// that it overlaps a break; see [`ScheduleTemplate::allowed_starts_for`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakTemplate {
    pub name: String,
    pub window: TimeWindow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayTemplate {
    pub day_offset: i64,
    pub slots: Vec<SlotTemplate>,
    pub breaks: Vec<BreakTemplate>,
}

impl DayTemplate {
    pub fn new(day_offset: i64) -> Self {
        Self {
            day_offset,
            slots: Vec::new(),
            breaks: Vec::new(),
        }
    }

    pub fn with_slot(mut self, slot: SlotTemplate) -> Self {
        self.slots.push(slot);
        self
    }

    pub fn with_break(mut self, break_template: BreakTemplate) -> Self {
        self.breaks.push(break_template);
        self
    }
}

/// Periodic slot model (one week, A/B weeks, or block cycle) plus absolute exceptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleTemplate {
    pub cycle_length: i64,
    pub days: Vec<DayTemplate>,
    pub unavailable_ranges: Vec<(i64, i64)>,
}

impl ScheduleTemplate {
    pub fn new(cycle_length: i64) -> Self {
        Self {
            cycle_length,
            days: Vec::new(),
            unavailable_ranges: Vec::new(),
        }
    }

    pub fn with_day(mut self, day: DayTemplate) -> Self {
        self.days.push(day);
        self
    }

    /// Marks `[start, end]` (inclusive) as a range of the cycle **no activity may occupy**.
    ///
    /// Duration-aware, unlike the same-named method on [`Resource`]: an activity that merely
    /// reaches into the range is refused as well, whatever its length. That is what a calendar
    /// closure means — the slots are gone for everyone, not just as starting points.
    ///
    /// The range is absolute: unlike the slots, it does not repeat every [`Self::cycle_length`].
    pub fn with_unavailable_range(mut self, start: i64, end: i64) -> Self {
        self.unavailable_ranges.push((start, end));
        self
    }

    pub fn allowed_starts(&self) -> BTreeSet<i64> {
        self.allowed_starts_for(0)
    }

    pub fn allowed_starts_for(&self, duration: u64) -> BTreeSet<i64> {
        let duration = duration as i64;
        self.days
            .iter()
            .flat_map(|day| {
                day.slots
                    .iter()
                    .filter(move |slot| slot.duration as i64 >= duration)
                    .filter_map(move |slot| {
                        let start = day.day_offset.saturating_add(slot.offset);
                        let end = start.saturating_add(duration);
                        let blocked = day.breaks.iter().any(|break_template| {
                            let break_start =
                                day.day_offset.saturating_add(break_template.window.start);
                            let break_end =
                                day.day_offset.saturating_add(break_template.window.end);
                            start < break_end && break_start < end
                        });
                        (!blocked).then_some(start)
                    })
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcademicPeriod {
    pub window: TimeWindow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScoreRuleKind {
    PreferWindow(TimeWindow),
    KeepStart(i64),
    /// Prefer a start whose offset from the start of its period bucket lies in
    /// `[start_offset, end_offset)` — the same stretch of every bucket, e.g. "not in the first
    /// unit of a day". [`Self::PreferWindow`] names one window over the whole horizon and cannot
    /// say that.
    PreferWithinBucket {
        start_offset: i64,
        end_offset: i64,
    },
    /// The opposite: penalise a start whose offset from the start of its bucket lies in
    /// `[start_offset, end_offset)` — "not directly after the lunch break", "no single lesson in
    /// the afternoon". Two separate stretches to avoid need two rules, one stretch to prefer
    /// would need its complement — which is why both kinds exist.
    AvoidWithinBucket {
        start_offset: i64,
        end_offset: i64,
    },
}

/// Named, inspectable scoring rule. Components are attached to each produced solution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoreRule {
    pub category: String,
    pub level: ScoreLevel,
    pub activity: ActivityId,
    pub weight: i64,
    pub kind: ScoreRuleKind,
}

impl ScoreRule {
    pub fn prefer_window(
        category: impl Into<String>,
        level: ScoreLevel,
        activity: ActivityId,
        window: TimeWindow,
        weight: i64,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            activity,
            weight,
            kind: ScoreRuleKind::PreferWindow(window),
        }
    }

    /// Penalises starts at offsets `[start_offset, end_offset)` inside every period bucket.
    pub fn avoid_within_bucket(
        category: impl Into<String>,
        level: ScoreLevel,
        activity: ActivityId,
        start_offset: i64,
        end_offset: i64,
        weight: i64,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            activity,
            weight,
            kind: ScoreRuleKind::AvoidWithinBucket {
                start_offset,
                end_offset,
            },
        }
    }

    /// Prefers starts at offsets `[start_offset, end_offset)` inside every period bucket.
    pub fn prefer_within_bucket(
        category: impl Into<String>,
        level: ScoreLevel,
        activity: ActivityId,
        start_offset: i64,
        end_offset: i64,
        weight: i64,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            activity,
            weight,
            kind: ScoreRuleKind::PreferWithinBucket {
                start_offset,
                end_offset,
            },
        }
    }
}

/// A hard temporal relation between two activities' start times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityRelation {
    /// `first` and `second` start at exactly the same time (SameTime).
    SameStart,
    /// `first` and `second` must not overlap in time (DifferentTime).
    NoOverlap,
    /// `second` starts exactly when `first` ends, no gap allowed (Consecutive).
    Consecutive,
    /// `first` ends at least `min_gap` time units before `second` starts (Precedence).
    Precedence { min_gap: i64 },
    /// `second` starts exactly `offset` time units after `first` starts:
    /// `second.start = first.start + offset`. A negative `offset` places `second` before `first`.
    ///
    /// Generalises [`Self::SameStart`] (which is `FixedOffset { offset: 0 }`) to a fixed, non-zero
    /// time lag between two activities — the primitive a caller needs to tie copies of a recurring
    /// pattern to their shifted positions.
    FixedOffset { offset: i64 },
}

/// Ties two activities together with an [`ActivityRelation`]. Unlike [`ScoreRule`], this is a
/// hard constraint: the solver never produces a solution that violates it — unless it carries a
/// [`SoftPenalty`] (see [`Self::soft`]), which makes a broken relation cost the penalty's weight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityRelationConstraint {
    pub first: ActivityId,
    pub second: ActivityId,
    pub relation: ActivityRelation,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl ActivityRelationConstraint {
    pub const fn new(first: ActivityId, second: ActivityId, relation: ActivityRelation) -> Self {
        Self {
            first,
            second,
            relation,
            penalty: None,
        }
    }

    /// Turns the rule into a preference: each counted violation costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }
}

/// Blueprint for expanding one template [`Activity`] into several instances that repeat every
/// `step` time units, each on the same relative position (plan 28, "Engine (`schedulr`, generic)").
///
/// The caller names the instances: `instances` is a list of `(k, id)` pairs where `k` is the
/// instance index — **not** the position in the vector — and `id` the [`ActivityId`] the instance
/// must be reported under. Ordering is irrelevant; the instance index is what carries meaning.
///
/// The template itself is only a plan and is **not** added as an activity by
/// [`SchedulingProblem::with_recurring_activity`]; the caller supplies an instance for every index
/// it wants, including any index whose window coincides with the template's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recurrence {
    /// Distance between two consecutive instances, in time units. Negative steps shift the
    /// higher-indexed instances *before* the lower-indexed ones.
    pub step: i64,
    /// `(k, id)` pairs: instance `k` is placed under `id` with the template's window shifted by
    /// `k * step`.
    pub instances: Vec<(u32, ActivityId)>,
}

/// What breaking a rule costs when the caller makes it a preference instead of a hard rule.
///
/// The rule's own violation count — the excess over a cap, the distance to an allowed shape — is
/// multiplied by `weight` and reported under `category` at `level` in
/// [`Solution::score_components`], exactly like a [`SoftGoal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftPenalty {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    /// Cost per counted violation (non-negative by convention).
    pub weight: i64,
}

impl SoftPenalty {
    pub fn new(category: impl Into<String>, level: ScoreLevel, weight: i64) -> Self {
        Self {
            category: category.into(),
            level,
            weight,
        }
    }
}

/// Hard cap on the total occupied duration one entity may accumulate inside a single period
/// bucket (e.g. one day): "sum of occupied duration per resource/participant and period bucket <=
/// limit".
///
/// Buckets come from the [`ScheduleTemplate`] — one per [`DayTemplate`] and cycle, so Monday of
/// week A and Monday of week B are two days with a limit each. An activity running past the end of
/// a day counts in each day with the part that lies there. Without a schedule template the whole
/// modeled horizon counts as a single bucket.
///
/// The limit is applied separately to each entity's assignments: a resource counts the activities
/// that require it (weighted by the requirement's units), a participant counts the activities it
/// attends.
///
/// With a [`SoftPenalty`] (see [`Self::soft`]) the cap becomes a preference: every unit over the
/// limit costs the penalty's weight instead of ruling the assignment out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaximumDailyLoad {
    /// Resource or participant the limit applies to.
    pub entity: EntityRef,
    /// Maximum occupied duration per bucket.
    pub limit: u64,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl MaximumDailyLoad {
    pub const fn new(entity: EntityRef, limit: u64) -> Self {
        Self {
            entity,
            limit,
            penalty: None,
        }
    }

    /// Turns the cap into a preference: each unit over the limit costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }

    pub const fn for_resource(resource: ResourceId, limit: u64) -> Self {
        Self::new(EntityRef::Resource(resource), limit)
    }

    pub const fn for_participant(participant: ParticipantId, limit: u64) -> Self {
        Self::new(EntityRef::Participant(participant), limit)
    }
}

/// One bucket a load rule is checked against: a half-open window plus the bucket it belongs to
/// (plan 25, C1). The bucket index repeats across cycles — the same day of the cycle has the same
/// index in every cycle. Only [`MaximumActiveBuckets`] counts per index, the other bucket rules
/// count per window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BucketWindow {
    pub bucket: usize,
    pub window: TimeWindow,
}

/// The buckets load rules are checked against, derived from the schedule template: each day
/// becomes a bucket, repeated once per cycle; without a valid template the whole horizon is one
/// bucket (plan 25, C1).
///
/// Public on purpose: a caller reasoning about teaching blocks ("is this course taught as a double
/// period plus singles?") must use the **same** bucket notion as the solver. A second, parallel
/// notion of "day" is exactly the divergence this avoids.
pub fn bucket_windows(
    template: Option<&ScheduleTemplate>,
    min_value: i64,
    max_value: i64,
) -> Vec<BucketWindow> {
    if min_value >= max_value {
        return Vec::new();
    }
    let Some(template) = template.filter(|template| template.cycle_length > 0) else {
        return vec![BucketWindow {
            bucket: 0,
            window: TimeWindow::new(min_value, max_value),
        }];
    };
    let mut offsets: Vec<i64> = template.days.iter().map(|day| day.day_offset).collect();
    offsets.sort_unstable();
    offsets.dedup();
    let Some(&first_offset) = offsets.first() else {
        return vec![BucketWindow {
            bucket: 0,
            window: TimeWindow::new(min_value, max_value),
        }];
    };
    let cycle = template.cycle_length;
    let mut ranges = Vec::new();
    for k in (min_value.div_euclid(cycle) - 1)..=(max_value.div_euclid(cycle) + 1) {
        for (bucket, &offset) in offsets.iter().enumerate() {
            let end_offset = offsets
                .get(bucket + 1)
                .copied()
                .unwrap_or(first_offset + cycle);
            let base = k.saturating_mul(cycle);
            ranges.push(BucketWindow {
                bucket,
                window: TimeWindow::new(
                    base.saturating_add(offset),
                    base.saturating_add(end_offset),
                ),
            });
        }
    }
    ranges
}

/// All activities in the group choose the **same** participant for their candidate requirement
/// (plan 33.1). A candidate only some of them have is therefore never chosen. Where activities have
/// several candidate requirements, this holds for the candidates all of them share: at least one
/// is chosen, and each is chosen by all activities or by none.
///
/// This is the engine primitive behind "one teacher per course": a course expanded into several
/// activities (its terms, and one instance per cycle week) must not be split across different
/// teachers. The group is domain-neutral — it only names activities whose participant
/// requirements are compiled to satisfy the equality per candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantChoiceGroup {
    /// The activities whose participant selection must agree.
    pub activities: Vec<ActivityId>,
}

impl ParticipantChoiceGroup {
    pub fn new(activities: Vec<ActivityId>) -> Self {
        Self { activities }
    }
}

/// Allowed shapes of a group of activities' teaching blocks, expressed over the schedule's own
/// buckets (plan 25, C1).
///
/// `allowed` holds multisets of **consecutive block durations**, order irrelevant: `[2, 1, 1]`
/// means "one double block and two single blocks", regardless of which buckets they land in.
/// The buckets themselves come from the [`ScheduleTemplate`] (see [`bucket_windows`]), so
/// schedulr never learns what a "day" or "week" is — the caller supplies the context.
/// An empty `allowed` list means "no pattern chosen", and the rule simply does not apply.
///
/// With a [`SoftPenalty`] (see [`Self::soft`]) the shape becomes a preference: the cost is the
/// penalty's weight times the distance to the nearest allowed shape — how many units would have to
/// move between blocks to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketLoadPattern {
    /// The activities this pattern constrains, e.g. all occurrences of one course.
    pub activities: Vec<ActivityId>,
    /// Allowed block multisets, e.g. `[[2, 1, 1], [1, 1, 1, 1]]`.
    pub allowed: Vec<Vec<u64>>,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl BucketLoadPattern {
    pub fn new(activities: Vec<ActivityId>, allowed: Vec<Vec<u64>>) -> Self {
        Self {
            activities,
            allowed,
            penalty: None,
        }
    }

    /// Turns the shape into a preference: each unit of distance to the nearest allowed shape costs
    /// `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }

    /// Whether the rule applies at all — a pattern without activities or without an allowed
    /// shape must never turn into a violation.
    pub fn is_active(&self) -> bool {
        !self.activities.is_empty() && !self.allowed.is_empty()
    }
}

/// The consecutive block durations this group occupies **per bucket**, in bucket order
/// (plan 25, C1). Two touching or overlapping assignments form one block, which is what makes
/// "a double period" observable at all; every block is reported as an absolute end, so callers
/// can compare block lengths without re-deriving the arithmetic.
pub fn bucket_load_blocks(
    assignments: &[(ActivityId, TimeWindow)],
    buckets: &[TimeWindow],
) -> Vec<Vec<i64>> {
    let mut blocks_per_bucket = Vec::with_capacity(buckets.len());
    for bucket in buckets {
        let mut segments: Vec<(i64, i64)> = assignments
            .iter()
            .filter_map(|(_, window)| {
                let start = window.start.max(bucket.start);
                let end = window.end.min(bucket.end);
                (start < end).then_some((start, end))
            })
            .collect();
        segments.sort_unstable();

        let mut blocks: Vec<(i64, i64)> = Vec::new();
        for (start, end) in segments {
            match blocks.last_mut() {
                // Touching counts as one block: a double period occupies two adjacent slots.
                Some(block) if start <= block.1 => block.1 = block.1.max(end),
                _ => blocks.push((start, end)),
            }
        }
        blocks_per_bucket.push(blocks.into_iter().map(|(start, end)| end - start).collect());
    }
    blocks_per_bucket
}

/// The group's block durations across all buckets, largest first — the comparable form of a
/// teaching pattern. `[2, 1, 1]` and `[1, 2, 1]` produce the same result (plan 25, C1).
pub fn bucket_load_pattern(
    assignments: &[(ActivityId, TimeWindow)],
    buckets: &[TimeWindow],
) -> Vec<i64> {
    let mut durations: Vec<i64> = bucket_load_blocks(assignments, buckets)
        .into_iter()
        .flatten()
        .collect();
    durations.sort_unstable_by(|left, right| right.cmp(left));
    durations
}

/// Whether the group's teaching blocks match one of the allowed patterns (order irrelevant,
/// plan 25, C1). A pattern that is not active is never violated.
pub fn matches_bucket_load_pattern(
    pattern: &BucketLoadPattern,
    assignments: &[(ActivityId, TimeWindow)],
    buckets: &[TimeWindow],
) -> bool {
    if !pattern.is_active() {
        return true;
    }
    let observed = bucket_load_pattern(assignments, buckets);
    pattern.allowed.iter().any(|allowed| {
        let mut allowed: Vec<i64> = allowed.iter().map(|block| *block as i64).collect();
        allowed.sort_unstable_by(|left, right| right.cmp(left));
        allowed == observed
    })
}

/// Hard cap on how many of a group of activities may **start** inside one period bucket — "at
/// most one lesson of this course per day".
///
/// Counts activities, not occupied time: a two-unit block counts once, which is what separates
/// this from [`MaximumDailyLoad`]. The buckets are the schedule template's own (see
/// [`bucket_windows`]), so what a bucket means stays the caller's business. Monday of week A and
/// Monday of week B are two days with a limit each.
///
/// With a [`SoftPenalty`] (see [`Self::soft`]) every start over the limit costs the penalty's
/// weight instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaximumBucketStarts {
    /// The activities counted together, e.g. all occurrences of one course.
    pub activities: Vec<ActivityId>,
    /// How many of them may start in the same bucket.
    pub limit: u64,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl MaximumBucketStarts {
    pub fn new(activities: Vec<ActivityId>, limit: u64) -> Self {
        Self {
            activities,
            limit,
            penalty: None,
        }
    }

    /// Turns the rule into a preference: each counted violation costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }
}

/// Hard cap on how many period buckets one entity is active in at all — "on at most four days".
///
/// Asks *whether* anything of the entity lies in a bucket, not how much: which buckets stay free
/// is left to the search, which is what separates it from blocking fixed windows. The same day of
/// every cycle is one bucket here.
///
/// With a [`SoftPenalty`] (see [`Self::soft`]) every bucket over the limit costs the penalty's
/// weight instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaximumActiveBuckets {
    /// Resource or participant the limit applies to.
    pub entity: EntityRef,
    /// How many buckets it may be active in.
    pub limit: u64,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl MaximumActiveBuckets {
    pub const fn new(entity: EntityRef, limit: u64) -> Self {
        Self {
            entity,
            limit,
            penalty: None,
        }
    }

    /// Turns the rule into a preference: each counted violation costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }

    pub const fn for_participant(participant: ParticipantId, limit: u64) -> Self {
        Self::new(EntityRef::Participant(participant), limit)
    }
}

/// Soft cap on how long a back-to-back run of a group's activities may get inside one period
/// bucket — "no more than two core-subject lessons in a row".
///
/// Activities of the group that touch or overlap form one run; every unit a run is longer than
/// `max_run` costs `weight` at `level`. A preference, not a rule: the caller decides which
/// activities belong together (one group per participant, typically), schedulr only measures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsecutiveRunLimit {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    /// Penalty per unit a run exceeds `max_run`.
    pub weight: i64,
    pub activities: Vec<ActivityId>,
    /// The longest run that costs nothing.
    pub max_run: u64,
}

impl ConsecutiveRunLimit {
    pub fn new(
        category: impl Into<String>,
        level: ScoreLevel,
        weight: i64,
        activities: Vec<ActivityId>,
        max_run: u64,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            weight,
            activities,
            max_run,
        }
    }
}

/// What a [`DayRule`] asks of one entity's occupancy, measured on the concrete bucket windows
/// (Monday of week A and Monday of week B are two days). A bucket is *active* when the entity
/// occupies anything in it. Offsets count from the start of each bucket window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayRuleKind {
    /// At least `limit` occupied units in every active bucket — "no day for a single lesson".
    MinimumLoad { limit: u64 },
    /// At most `limit` units from the first start to the last end in every bucket — the longest
    /// day someone has to be present, free periods included.
    MaximumSpan { limit: u64 },
    /// At least `limit` free units between two consecutive active buckets: from the last end to
    /// the end of the earlier window plus from the start of the later window to the first start —
    /// "no late evening followed by an early morning".
    MinimumGapBetween { limit: u64 },
    /// A free run of at least `min_run` units inside `[start_offset, end_offset)` of every active
    /// bucket — a lunch break somewhere in the lunch window.
    FreeRunWithin {
        start_offset: i64,
        end_offset: i64,
        min_run: u64,
    },
    /// At most `limit` occupied units, summed over all buckets, inside `[start_offset,
    /// end_offset)` of each window — "the last morning period at most twice a week".
    MaximumAtOffsets {
        start_offset: i64,
        end_offset: i64,
        limit: u64,
    },
}

/// A rule on the shape of one entity's occupancy inside each period bucket. Hard unless it
/// carries a [`SoftPenalty`] (see [`Self::soft`]); then every unit it misses by costs the weight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayRule {
    /// Resource or participant whose occupancy is measured.
    pub entity: EntityRef,
    pub kind: DayRuleKind,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl DayRule {
    pub fn new(entity: EntityRef, kind: DayRuleKind) -> Self {
        Self {
            entity,
            kind,
            penalty: None,
        }
    }

    /// Turns the rule into a preference: each counted unit costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }
}

/// At most `limit` distinct groups of activities start inside one period bucket — "at most five
/// different subjects a day". Each inner list is one group, e.g. all lessons of one course.
/// Hard unless it carries a [`SoftPenalty`]; then every group over the limit costs the weight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaximumDistinctPerBucket {
    pub groups: Vec<Vec<ActivityId>>,
    pub limit: u64,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl MaximumDistinctPerBucket {
    pub fn new(groups: Vec<Vec<ActivityId>>, limit: u64) -> Self {
        Self {
            groups,
            limit,
            penalty: None,
        }
    }

    /// Turns the cap into a preference: each group over the limit costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }
}

/// A lone block in one half of an active bucket costs `weight` — "nobody comes in for a single
/// period in the afternoon". `split_offset` divides each bucket window into two halves; a half
/// holding more than nothing but at most `max_units` occupied units counts as lone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolatedBlockGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    pub weight: i64,
    pub entity: EntityRef,
    pub split_offset: i64,
    pub max_units: u64,
}

/// Every bucket in which `anchor` is active but shares no activity with `companion` costs
/// `weight` — "the class teacher sees the class every day".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JointPresenceGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    pub weight: i64,
    pub anchor: EntityRef,
    pub companion: EntityRef,
}

/// More than `limit` of `entities` free at the same unit inside `[start_offset, end_offset)` of
/// their active buckets costs `weight` per entity over the limit and unit — "not every class at
/// lunch at once".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcurrentFreeGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    pub weight: i64,
    pub entities: Vec<EntityRef>,
    pub start_offset: i64,
    pub end_offset: i64,
    pub limit: u64,
}

/// What the resources a set of activities uses cost — a ranking of fallback rooms, a home room,
/// a room that fits the group's size. Every resource an activity uses (fixed or chosen from a
/// pool) costs its entry in `costs`, an unlisted one `default_cost`, times `weight`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceCostGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    pub weight: i64,
    pub activities: Vec<ActivityId>,
    pub costs: Vec<(ResourceId, i64)>,
    pub default_cost: i64,
}

/// What choosing a participant costs — the participant-side twin of [`ResourceCostGoal`]: "keep
/// the one chosen last time", "an unusual candidate only when nothing else works". Every
/// participant an activity **chooses** from a candidate requirement costs its entry in `costs`,
/// an unlisted one `default_cost`, times `weight`. Fixed participants are not a choice and cost
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParticipantCostGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    pub weight: i64,
    pub activities: Vec<ActivityId>,
    pub costs: Vec<(ParticipantId, i64)>,
    pub default_cost: i64,
}

/// A soft cap on how much one entity carries over the whole horizon — "no more than the agreed
/// hours". Every unit of occupied time (times demand) over `limit` costs `weight`, counting fixed
/// activities and the ones the entity is chosen for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadLimitGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    pub weight: i64,
    pub entity: EntityRef,
    pub limit: i64,
}

/// Resource changes of one entity inside each bucket: every two consecutive activities in
/// different resources cost `change_weight` — "fewer room changes for a teacher". When the two
/// resources lie at different `locations` and less than `travel_gap` units separate the
/// activities, that costs `travel_weight` on top — "time to walk to the annex".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomChangeGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    /// Resource or participant whose sequence of rooms is followed.
    pub entity: EntityRef,
    /// Location of a resource; resources without one never cause travel.
    pub locations: Vec<(ResourceId, u32)>,
    pub travel_gap: i64,
    pub change_weight: i64,
    pub travel_weight: i64,
}

/// How the activities of different groups of an [`ActivityGoalKind::Proximity`] should relate
/// inside one bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProximityMode {
    /// Directly back to back costs — "no two of these subjects in a row".
    AvoidAdjacent,
    /// Sharing a bucket at all costs — "not on the same day".
    AvoidSameBucket,
    /// Sharing a bucket without touching costs — "if on the same day, then back to back".
    PreferAdjacent,
}

/// What an [`ActivityGoal`] measures. Offsets count from the start of each bucket window; a
/// bucket is a concrete window (Monday of week A and of week B are two buckets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityGoalKind {
    /// Every pair of consecutive buckets that both see a start costs — "a two-period subject not on
    /// consecutive days".
    NotOnAdjacentBuckets { activities: Vec<ActivityId> },
    /// Every start on an offset already taken by another costs — "not always in the same period".
    OffsetVariety { activities: Vec<ActivityId> },
    /// Every distinct offset beyond the first costs — "always in the same period".
    OffsetStability { activities: Vec<ActivityId> },
    /// The number of starts inside `[start_offset, end_offset)` should lie in `[min, max]`; every
    /// start below or above costs — "at least once before the cut-off period".
    StartsWithinOffsets {
        activities: Vec<ActivityId>,
        start_offset: i64,
        end_offset: i64,
        min: u64,
        max: u64,
    },
    /// Pairs from **different** groups inside one bucket, judged by `mode`.
    Proximity {
        groups: Vec<Vec<ActivityId>>,
        mode: ProximityMode,
    },
    /// Every contiguous block of at least `min_length` units that neither starts nor ends at the
    /// bucket's start, its end or one of `edges` costs — "long blocks at the edge of a half day".
    BlockAtEdges {
        activities: Vec<ActivityId>,
        min_length: u64,
        edges: Vec<i64>,
    },
}

/// A distribution goal over a set of activities; every counted unit costs `weight` at `level`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    pub weight: i64,
    pub kind: ActivityGoalKind,
}

impl ActivityGoal {
    pub fn new(
        category: impl Into<String>,
        level: ScoreLevel,
        weight: i64,
        kind: ActivityGoalKind,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            weight,
            kind,
        }
    }
}

/// Soft bounds on one entity's free time between its assignments — "two to four free periods a
/// week, and no double free periods".
///
/// Free time is measured inside each period bucket, between the entity's first and last
/// assignment there, and summed over all buckets. Every unit below `min` or above `max` costs
/// `weight`; every single gap of at least `long_gap` units costs `long_gap_weight` on top. Unlike
/// the global [`SoftGoalKind::MinimizeParticipantIdle`], this names one entity and a target band,
/// so some free time can be wanted rather than merely tolerated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleBounds {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    /// Resource or participant whose free time is measured.
    pub entity: EntityRef,
    pub min: u64,
    pub max: u64,
    /// Cost per unit of free time outside `[min, max]`.
    pub weight: i64,
    /// A gap this long or longer counts as long.
    pub long_gap: i64,
    /// Cost per long gap; `0` ignores gap lengths.
    pub long_gap_weight: i64,
}

impl IdleBounds {
    /// Bounds without a long-gap cost; see [`Self::with_long_gaps`].
    pub fn new(
        category: impl Into<String>,
        level: ScoreLevel,
        entity: EntityRef,
        min: u64,
        max: u64,
        weight: i64,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            entity,
            min,
            max,
            weight,
            long_gap: 2,
            long_gap_weight: 0,
        }
    }

    /// Charges `weight` for every gap of at least `length` units.
    pub fn with_long_gaps(mut self, length: i64, weight: i64) -> Self {
        self.long_gap = length;
        self.long_gap_weight = weight;
        self
    }
}

/// A soft preference of one entity for or against time windows — "rather not on Monday morning",
/// "ideally the first two periods".
///
/// Every unit of time the entity occupies inside a window scores that window's `value`: positive
/// values are wanted and raise the score, negative ones are unwanted and lower it. A resource
/// counts its requirement's units, a participant counts once. Windows of one preference should
/// not overlap; where they do, both values apply. Which windows exist — every day of every cycle
/// week, say — is the caller's business: schedulr only measures occupancy against them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimePreference {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    pub level: ScoreLevel,
    /// Resource, participant or single activity whose occupancy is measured.
    pub entity: EntityRef,
    /// `(window, value per occupied unit)`.
    pub windows: Vec<(TimeWindow, i64)>,
}

impl TimePreference {
    pub fn new(
        category: impl Into<String>,
        level: ScoreLevel,
        entity: EntityRef,
        windows: Vec<(TimeWindow, i64)>,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            entity,
            windows,
        }
    }
}

/// Minimum distance between any two of an entity's assignments, e.g. a person-specific minimum
/// break between two of their activities.
///
/// Kept deliberately separate from a fixed [`BreakTemplate`] (which blocks a calendar window): this
/// constrains the relative placement of an entity's assignments. The distance is measured between
/// the assignments' start values, so to require a real free gap the caller includes the earlier
/// activity's duration in `min_distance`.
///
/// With a [`SoftPenalty`] (see [`Self::soft`]) every pair closer than `min_distance` costs the
/// penalty's weight instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinimumBreak {
    /// Resource or participant the distance applies to.
    pub entity: EntityRef,
    /// Minimum distance between any two of the entity's assignment start values.
    pub min_distance: i64,
    /// `None`: a hard rule. `Some`: a preference scored at the penalty's level.
    pub penalty: Option<SoftPenalty>,
}

impl MinimumBreak {
    pub const fn new(entity: EntityRef, min_distance: i64) -> Self {
        Self {
            entity,
            min_distance,
            penalty: None,
        }
    }

    /// Turns the rule into a preference: each counted violation costs `penalty.weight`.
    pub fn soft(mut self, penalty: SoftPenalty) -> Self {
        self.penalty = Some(penalty);
        self
    }

    pub const fn for_resource(resource: ResourceId, min_distance: i64) -> Self {
        Self::new(EntityRef::Resource(resource), min_distance)
    }

    pub const fn for_participant(participant: ParticipantId, min_distance: i64) -> Self {
        Self::new(EntityRef::Participant(participant), min_distance)
    }
}

/// A problem-level soft preference, contrasted with the activity-scoped [`ScoreRule`].
///
/// Every goal contributes to its [`ScoreLevel`] tier with its `weight`, and its contribution is
/// reported in [`Solution::score_components`] under `category` (with `activity == None`, since the
/// goal is not owned by a single activity). This lets a caller display exactly the goals it
/// configured and how much each one currently costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftGoalKind {
    /// Minimise free time (unoccupied spans) between one participant's assignments inside each
    /// period bucket.
    MinimizeParticipantIdle,
    /// Minimise free time between the aggregate occupancy of one participant group inside each
    /// period bucket. Occupancy is the union of the assignments of all members of the group.
    MinimizeGroupIdle,
    /// Prefer a stable resource assignment: occurrences that share an activity name should use as
    /// few distinct resources as possible.
    RoomStability,
    /// Spread occurrences that share an activity name across the period buckets instead of
    /// clustering several of them in the same bucket.
    SpreadActivityOverDays,
}

/// One problem-level soft goal.
///
/// Unlike [`ScoreRule`] this is not tied to a single activity: it applies to the whole
/// [`SchedulingProblem`] and is added through [`SchedulingProblem::with_soft_goal`]. The penalty a
/// goal accumulates always reduces the soft score, so a larger `weight` makes the goal dominate
/// other goals at the same [`ScoreLevel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftGoal {
    /// Stable category shown in [`Solution::score_components`].
    pub category: String,
    /// Lexicographic level the contribution is scored at.
    pub level: ScoreLevel,
    /// Multiplier applied to the goal's accumulated penalty (non-negative by convention).
    pub weight: i64,
    /// Which global preference this goal expresses.
    pub kind: SoftGoalKind,
}

impl SoftGoal {
    pub fn new(
        category: impl Into<String>,
        level: ScoreLevel,
        weight: i64,
        kind: SoftGoalKind,
    ) -> Self {
        Self {
            category: category.into(),
            level,
            weight,
            kind,
        }
    }
}

impl ProposedActivity {
    pub fn new(name: impl Into<String>, window: TimeWindow) -> Self {
        Self {
            name: name.into(),
            window,
            participants: Vec::new(),
            requirements: Vec::new(),
            presence_of: Vec::new(),
            excluding: None,
        }
    }

    pub fn with_participant(mut self, participant: ParticipantId) -> Self {
        self.participants.push(participant);
        self
    }

    pub fn with_requirement(mut self, requirement: ResourceRequirement) -> Self {
        self.requirements.push(requirement);
        self
    }

    /// The activity lies entirely inside time in which `participant` is occupied by other
    /// activities, see [`Activity::with_presence_of`].
    pub fn with_presence_of(mut self, participant: ParticipantId) -> Self {
        if !self.presence_of.contains(&participant) {
            self.presence_of.push(participant);
        }
        self
    }

    pub const fn excluding(mut self, activity: ActivityId) -> Self {
        self.excluding = Some(activity);
        self
    }

    pub fn add_participant(&mut self, participant: ParticipantId) {
        self.participants.push(participant);
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub const fn window(&self) -> TimeWindow {
        self.window
    }

    pub fn participants(&self) -> &[ParticipantId] {
        &self.participants
    }

    pub fn requirements(&self) -> &[ResourceRequirement] {
        &self.requirements
    }

    pub fn presence_of(&self) -> &[ParticipantId] {
        &self.presence_of
    }

    pub const fn excluded_activity(&self) -> Option<ActivityId> {
        self.excluding
    }
}

/// In-memory batch scheduling input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedulingProblem {
    pub resources: Vec<Resource>,
    pub participants: Vec<Participant>,
    pub activities: Vec<Activity>,
    pub resource_pools: Vec<ResourcePool>,
    pub participant_pools: Vec<ParticipantPool>,
    pub participant_groups: Vec<ParticipantGroup>,
    pub group_memberships: Vec<GroupMembership>,
    pub academic_period: Option<AcademicPeriod>,
    pub schedule_template: Option<ScheduleTemplate>,
    pub score_rules: Vec<ScoreRule>,
    pub relations: Vec<ActivityRelationConstraint>,
    pub maximum_daily_loads: Vec<MaximumDailyLoad>,
    pub minimum_breaks: Vec<MinimumBreak>,
    /// Allowed block shapes for groups of activities (plan 25, C1).
    pub bucket_load_patterns: Vec<BucketLoadPattern>,
    /// Caps on how many of a group of activities may start inside one period bucket.
    pub maximum_bucket_starts: Vec<MaximumBucketStarts>,
    /// Caps on how many period buckets one entity may be active in at all.
    pub maximum_active_buckets: Vec<MaximumActiveBuckets>,
    /// Soft caps on how long a back-to-back run of a group's activities may get.
    pub consecutive_run_limits: Vec<ConsecutiveRunLimit>,
    /// Soft preferences of one entity for or against time windows.
    pub time_preferences: Vec<TimePreference>,
    /// Soft bounds on one entity's free time between its assignments.
    pub idle_bounds: Vec<IdleBounds>,
    /// Rules on the shape of one entity's occupancy inside each period bucket.
    pub day_rules: Vec<DayRule>,
    /// Caps on how many distinct groups of activities start inside one period bucket.
    pub distinct_per_bucket: Vec<MaximumDistinctPerBucket>,
    /// Costs for a lone block in one part of an active period bucket.
    pub isolated_block_goals: Vec<IsolatedBlockGoal>,
    /// Costs for a bucket in which one entity is active without meeting another.
    pub joint_presence_goals: Vec<JointPresenceGoal>,
    /// Costs for too many entities being free at the same time.
    pub concurrent_free_goals: Vec<ConcurrentFreeGoal>,
    /// Distribution goals over sets of activities.
    pub activity_goals: Vec<ActivityGoal>,
    /// Costs for which resources a set of activities ends up using.
    pub resource_cost_goals: Vec<ResourceCostGoal>,
    /// Costs for which participants a set of activities chooses.
    pub participant_cost_goals: Vec<ParticipantCostGoal>,
    /// Soft caps on one entity's total load.
    pub load_limit_goals: Vec<LoadLimitGoal>,
    /// Costs for resource changes and travel between locations of one entity.
    pub room_change_goals: Vec<RoomChangeGoal>,
    /// Groups whose activities must select the same participant (plan 33.1).
    pub participant_choice_groups: Vec<ParticipantChoiceGroup>,
    pub soft_goals: Vec<SoftGoal>,
    /// How a collision between two activities of the same participant is reported (plan 26, §1).
    pub participant_conflict_policy: ParticipantConflictPolicy,
}

impl SchedulingProblem {
    pub fn new(
        resources: Vec<Resource>,
        participants: Vec<Participant>,
        activities: Vec<Activity>,
    ) -> Self {
        Self {
            resources,
            participants,
            activities,
            resource_pools: Vec::new(),
            participant_pools: Vec::new(),
            participant_groups: Vec::new(),
            group_memberships: Vec::new(),
            academic_period: None,
            schedule_template: None,
            score_rules: Vec::new(),
            relations: Vec::new(),
            maximum_daily_loads: Vec::new(),
            minimum_breaks: Vec::new(),
            bucket_load_patterns: Vec::new(),
            maximum_bucket_starts: Vec::new(),
            maximum_active_buckets: Vec::new(),
            consecutive_run_limits: Vec::new(),
            time_preferences: Vec::new(),
            idle_bounds: Vec::new(),
            day_rules: Vec::new(),
            distinct_per_bucket: Vec::new(),
            isolated_block_goals: Vec::new(),
            joint_presence_goals: Vec::new(),
            concurrent_free_goals: Vec::new(),
            activity_goals: Vec::new(),
            resource_cost_goals: Vec::new(),
            participant_cost_goals: Vec::new(),
            load_limit_goals: Vec::new(),
            room_change_goals: Vec::new(),
            participant_choice_groups: Vec::new(),
            soft_goals: Vec::new(),
            participant_conflict_policy: ParticipantConflictPolicy::default(),
        }
    }

    pub fn with_resource_pool(mut self, pool: ResourcePool) -> Self {
        self.resource_pools.push(pool);
        self
    }

    pub fn with_participant_pool(mut self, pool: ParticipantPool) -> Self {
        self.participant_pools.push(pool);
        self
    }

    pub fn with_participant_group(mut self, group: ParticipantGroup) -> Self {
        self.participant_groups.push(group);
        self
    }

    pub fn with_group_membership(mut self, membership: GroupMembership) -> Self {
        self.group_memberships.push(membership);
        self
    }

    pub fn with_calendar(
        mut self,
        academic_period: AcademicPeriod,
        schedule_template: ScheduleTemplate,
    ) -> Self {
        self.academic_period = Some(academic_period);
        self.schedule_template = Some(schedule_template);
        self
    }

    /// Attaches the schedule template **without** turning on the periodic calendar, which
    /// [`Self::with_calendar`] does together with it.
    ///
    /// The template supplies the bucket structure every load rule is measured against
    /// (plan 25, C1) — without it the whole horizon is a single bucket. Restricting starts to the
    /// template's slots is a separate decision and stays with the caller that also has an
    /// academic period.
    pub fn with_schedule_template(mut self, schedule_template: ScheduleTemplate) -> Self {
        self.schedule_template = Some(schedule_template);
        self
    }

    pub fn with_score_rule(mut self, rule: ScoreRule) -> Self {
        self.score_rules.push(rule);
        self
    }

    pub fn with_relation(mut self, relation: ActivityRelationConstraint) -> Self {
        self.relations.push(relation);
        self
    }

    /// Expands one template [`Activity`] into the instances named by `recurrence`, shifting the
    /// template's window by `k * step` for instance index `k` (plan 28).
    ///
    /// The template is a **blueprint only** and is not added to the problem — every activity the
    /// caller wants must appear in [`Recurrence::instances`] under the id it should be reported
    /// with. That keeps the caller in full control of naming and lets an index `k = 0` coincide
    /// with the template's own window without producing a duplicate.
    ///
    /// Each instance keeps the template's duration and its whole requirement set (resource and
    /// participant requirements, participant groups); only the time window moves. Shifting uses
    /// saturating arithmetic, so an unusually large `step` cannot wrap.
    ///
    /// The instances are tied together by [`ActivityRelation::FixedOffset`] relations in a **star**
    /// around the first entry of `instances`: every other instance is linked directly to that
    /// anchor with the exact total offset `(k - k_anchor) * step`. A chain (`k` to `k+1`) would need
    /// only `step` per link but lets the individual offsets add up, so a single wrong link — or a
    /// caller tweaking one relation — shifts everything downstream; in a star each instance's
    /// position is pinned by one independent equation, and one link is enough for the solver's
    /// bounds propagation to move the whole group. The anchor is the *first list entry*, not
    /// necessarily index `0`, so a caller may order the vector however it likes.
    pub fn with_recurring_activity(mut self, template: Activity, recurrence: Recurrence) -> Self {
        let mut anchor: Option<(i64, ActivityId)> = None;
        for &(k, id) in &recurrence.instances {
            let shift = i64::from(k).saturating_mul(recurrence.step);
            let window = template.allowed_window;
            self.activities.push(Activity {
                id,
                name: template.name.clone(),
                allowed_window: TimeWindow::new(
                    window.start.saturating_add(shift),
                    window.end.saturating_add(shift),
                ),
                duration: template.duration,
                participants: template.participants.clone(),
                participant_groups: template.participant_groups.clone(),
                participant_requirements: template.participant_requirements.clone(),
                requirements: template.requirements.clone(),
                presence_of: template.presence_of.clone(),
                separations: template.separations.clone(),
            });
            match anchor {
                None => anchor = Some((i64::from(k), id)),
                Some((anchor_k, anchor_id)) => {
                    self.relations.push(ActivityRelationConstraint::new(
                        anchor_id,
                        id,
                        ActivityRelation::FixedOffset {
                            offset: i64::from(k)
                                .saturating_sub(anchor_k)
                                .saturating_mul(recurrence.step),
                        },
                    ));
                }
            }
        }
        self
    }

    /// Adds a per-entity cap on the occupied duration within each period bucket.
    pub fn with_maximum_daily_load(mut self, load: MaximumDailyLoad) -> Self {
        self.maximum_daily_loads.push(load);
        self
    }

    /// Adds a per-entity minimum distance between any two of its assignments.
    pub fn with_minimum_break(mut self, minimum_break: MinimumBreak) -> Self {
        self.minimum_breaks.push(minimum_break);
        self
    }

    /// Adds an allowed teaching-shape rule for a group of activities (plan 25, C1).
    ///
    /// The rule is compiled as a hard constraint: the consecutive blocks the group occupies must
    /// form one of the pattern's allowed multisets. An inactive pattern (no activities or no
    /// allowed shape) is ignored rather than rejected — see [`BucketLoadPattern::is_active`].
    pub fn with_bucket_load_pattern(mut self, pattern: BucketLoadPattern) -> Self {
        self.bucket_load_patterns.push(pattern);
        self
    }

    /// Caps how many of a group of activities may start inside one period bucket.
    pub fn with_maximum_bucket_starts(mut self, rule: MaximumBucketStarts) -> Self {
        self.maximum_bucket_starts.push(rule);
        self
    }

    /// Caps how many period buckets one entity may be active in.
    pub fn with_maximum_active_buckets(mut self, rule: MaximumActiveBuckets) -> Self {
        self.maximum_active_buckets.push(rule);
        self
    }

    /// Adds a soft cap on back-to-back runs of a group of activities.
    pub fn with_consecutive_run_limit(mut self, rule: ConsecutiveRunLimit) -> Self {
        self.consecutive_run_limits.push(rule);
        self
    }

    /// Adds a rule on the shape of one entity's occupancy inside each period bucket.
    pub fn with_day_rule(mut self, rule: DayRule) -> Self {
        self.day_rules.push(rule);
        self
    }

    /// No two of `activities` start in directly consecutive bucket windows; several in the same one
    /// are allowed. `None` makes it a hard rule, a penalty a preference.
    ///
    /// The last day of a cycle and the first day of the next one are consecutive as well: sets that
    /// should not see each other are passed in separate calls. Each call adds a rule of its own.
    /// The activities have to be part of the problem already; other ids are ignored.
    pub fn with_no_adjacent_days(
        mut self,
        activities: &[ActivityId],
        penalty: Option<SoftPenalty>,
    ) -> Self {
        let set = self
            .activities
            .iter()
            .flat_map(|activity| &activity.separations)
            .map(|separation| separation.set + 1)
            .max()
            .unwrap_or(0);
        for activity in &mut self.activities {
            if activities.contains(&activity.id) {
                activity.separations.push(Separation {
                    set,
                    penalty: penalty.clone(),
                });
            }
        }
        self
    }

    /// The sets added with [`Self::with_no_adjacent_days`], each with its penalty.
    pub fn no_adjacent_days(&self) -> Vec<(Vec<ActivityId>, Option<SoftPenalty>)> {
        let mut sets: BTreeMap<usize, (Vec<ActivityId>, Option<SoftPenalty>)> = BTreeMap::new();
        for activity in &self.activities {
            for separation in &activity.separations {
                sets.entry(separation.set)
                    .or_insert_with(|| (Vec::new(), separation.penalty.clone()))
                    .0
                    .push(activity.id);
            }
        }
        sets.into_values().collect()
    }

    /// Adds a cap on how many distinct groups of activities start inside one period bucket.
    pub fn with_distinct_per_bucket(mut self, rule: MaximumDistinctPerBucket) -> Self {
        self.distinct_per_bucket.push(rule);
        self
    }

    /// Adds a cost for a lone block in one part of an active period bucket.
    pub fn with_isolated_block_goal(mut self, goal: IsolatedBlockGoal) -> Self {
        self.isolated_block_goals.push(goal);
        self
    }

    /// Adds a cost for a bucket in which one entity is active without meeting another.
    pub fn with_joint_presence_goal(mut self, goal: JointPresenceGoal) -> Self {
        self.joint_presence_goals.push(goal);
        self
    }

    /// Adds a cost for too many entities being free at the same time.
    pub fn with_concurrent_free_goal(mut self, goal: ConcurrentFreeGoal) -> Self {
        self.concurrent_free_goals.push(goal);
        self
    }

    /// Adds a cost for which resources a set of activities ends up using.
    pub fn with_resource_cost_goal(mut self, goal: ResourceCostGoal) -> Self {
        self.resource_cost_goals.push(goal);
        self
    }

    /// Adds a cost for which participants a set of activities chooses.
    pub fn with_participant_cost_goal(mut self, goal: ParticipantCostGoal) -> Self {
        self.participant_cost_goals.push(goal);
        self
    }

    /// Adds a soft cap on one entity's total load.
    pub fn with_load_limit_goal(mut self, goal: LoadLimitGoal) -> Self {
        self.load_limit_goals.push(goal);
        self
    }

    /// Adds a cost for resource changes and travel between locations of one entity.
    pub fn with_room_change_goal(mut self, goal: RoomChangeGoal) -> Self {
        self.room_change_goals.push(goal);
        self
    }

    /// Adds a distribution goal over a set of activities.
    pub fn with_activity_goal(mut self, goal: ActivityGoal) -> Self {
        self.activity_goals.push(goal);
        self
    }

    /// Adds soft bounds on one entity's free time between its assignments.
    pub fn with_idle_bounds(mut self, rule: IdleBounds) -> Self {
        self.idle_bounds.push(rule);
        self
    }

    /// Adds a soft preference of one entity for or against time windows.
    pub fn with_time_preference(mut self, preference: TimePreference) -> Self {
        self.time_preferences.push(preference);
        self
    }

    /// Adds a group whose activities must all select the same participant (plan 33.1).
    pub fn with_participant_choice_group(mut self, group: ParticipantChoiceGroup) -> Self {
        self.participant_choice_groups.push(group);
        self
    }

    /// Adds a problem-level soft goal scored at its own level and reported under its category.
    pub fn with_soft_goal(mut self, goal: SoftGoal) -> Self {
        self.soft_goals.push(goal);
        self
    }

    /// Decides whether two overlapping activities of the same participant block an arrangement or
    /// are only reported (plan 26, §1). Defaults to [`ParticipantConflictPolicy::Advisory`], which
    /// is the previous behaviour, so callers that do not care keep it unchanged.
    pub fn with_participant_conflict_policy(mut self, policy: ParticipantConflictPolicy) -> Self {
        self.participant_conflict_policy = policy;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    messages: Vec<String>,
}

impl CompileError {
    pub(crate) fn new(messages: Vec<String>) -> Self {
        Self { messages }
    }

    pub fn messages(&self) -> &[String] {
        &self.messages
    }
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.messages.join("; "))
    }
}

impl std::error::Error for CompileError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolveStatus {
    Feasible,
    Infeasible,
    Aborted(AbortReason),
}

/// Why a solve run stopped without reaching a conclusive result — mirrors
/// `unifier::solver::AbortReason` (except for [`AbortReason::RejectedSolution`], which this
/// crate decides on its own), kept as a distinct type here so callers never need to depend on
/// `unifier` directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    /// The caller's [`crate::CancellationToken`] was cancelled.
    Cancelled,
    /// The configured time limit elapsed.
    Timeout,
    /// The configured search node limit was reached.
    NodeLimit,
    /// A local-search-style solver reached a local optimum with no improving move
    /// available. This does not prove infeasibility or optimality.
    LocalOptimum,
    /// The search returned an assignment violating hard constraints, so it was withheld instead
    /// of being handed on as a schedule.
    ///
    /// This says something about the search, not about the problem: it is no evidence that a
    /// valid schedule does or does not exist. It is reported rather than swallowed because a
    /// schedule that quietly breaks the rules it was given is worse than no schedule at all.
    RejectedSolution,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolveResult {
    pub status: SolveStatus,
    pub solution: Option<Solution>,
    /// How far the run got when it could not return a schedule — a **complete** assignment that
    /// breaks hard constraints, deliberately kept outside [`Self::solution`] so no caller can
    /// mistake it for one.
    ///
    /// Set only while `solution` is `None`, so the two can never both be present. A run that
    /// reached nothing at all leaves it `None` too: "close" and "nowhere" are different answers
    /// and a caller that reports them alike is not reporting anything.
    ///
    /// It carries no reasons of its own. Hand it to [`crate::CompiledProblem::check`] and the verdict
    /// comes back in the same `Conflict` vocabulary every other explanation in this crate uses —
    /// a second way of saying "this rule is broken" would be a second thing to keep in step.
    pub best_effort: Option<Solution>,
    pub statistics: SolveStatistics,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SolveStatistics {
    pub nodes_expanded: u64,
    pub elapsed_millis: u128,
    pub optimal: bool,
}
