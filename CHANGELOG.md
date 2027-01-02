# Changelog

All notable changes to schedulr are listed here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and schedulr follows
[Semantic Versioning](https://semver.org/): before 1.0, a minor version can contain breaking
changes.

This file starts with 0.14.0; earlier releases are recorded by their git tags.

## [Unreleased]

## [0.16.0] - 2027-01-02

### Added

- **Booking desk:** `ProposedActivity::with_presence_of` keeps a booking inside the occupied time of
  a participant; `SchedulingState` holds the `DayBounds` of its participants.
- **Day rules:** `DayBounds` limit the free time inside a participant's day and how late a day may
  begin, hard or as a preference; the solver builds days without holes. Details:
  [days without holes](https://casoon.github.io/schedulr/docs/guides/day-rules/#days-without-holes).
- **Day rules:** `with_no_adjacent_days` keeps at least one day between the activities of a set.
  Details:
  [groups of activities](https://casoon.github.io/schedulr/docs/guides/day-rules/#groups-of-activities-per-bucket).
- **Day rules:** `DayBounds::with_minimum_load` asks for a number of occupied units on every open day,
  also on one that would otherwise stay free. Details:
  [days without holes](https://casoon.github.io/schedulr/docs/guides/day-rules/#days-without-holes).
- **Day rules:** `DayBounds::with_part` measures the idle time of a participant that splits up for
  each part on its own. Details:
  [participants that split up](https://casoon.github.io/schedulr/docs/guides/day-rules/#participants-that-split-up).
- **Model:** `Activity::with_presence_of` keeps an activity inside time in which a participant is
  occupied by others. Details:
  [activities](https://casoon.github.io/schedulr/docs/guides/modeling/#activities).

## [0.15.1] - 2026-12-29

### Changed

- **Repair:** `repair` stays closer to the baseline in full plans with activities tied by `SameStart`
  or `FixedOffset`: it moves them as one, starts from the baseline several times and keeps the
  closest schedule. Details:
  [analysis and repair](https://casoon.github.io/schedulr/docs/guides/analysis-and-repair/#repair).
- **Solving:** more time now also improves tied activities. The default strategy
  `ConstructThenPortfolio` runs a fifth worker that moves them as one; it uses five threads instead
  of four.

### Fixed

- **Repair:** over a horizon of more than 20,000 time units, one missing activity or one start that
  is no longer allowed dropped the whole baseline, and the fresh solve was reported as `Repaired`.
  The rest of the baseline is kept there as well.
- **Repair:** `repair` keeps a baseline that leaves activities out: it places only those and those
  that may no longer stay where they are. One missing activity used to drop the whole baseline.
- **Repair:** a closed resource or an absent participant that was chosen from candidates counts as
  displaced; the activity takes another candidate at the same time where one is free.
- **Repair:** activities tied by `SameStart` or `FixedOffset` leave a closed window together, and
  others make room for them. In a full plan the repair could end with such a relation broken.
- **Solving:** tightly tied problems are solved that used to end in a near-solution: activities tied
  by `SameStart` or `FixedOffset` are placed as one and push others on, also as one. The start
  schedule now leaves room for a `FreeRunWithin` break and uses no candidate while it is not
  available.

## [0.15.0] - 2026-12-28

### Breaking

- **Checking:** `check` refuses windows outside an activity's domain, activities assigned twice and
  missing required resources or participants; `ChangeRequest::Swap` refuses windows the other
  activity may not take. Details:
  [analysis and repair](https://casoon.github.io/schedulr/docs/guides/analysis-and-repair/#check).
- **Conflicts:** `ParticipantConflictPolicy` decides only about double-booked participants. A broken
  hard rule about a person is blocking under either policy; see
  [conflicts](https://casoon.github.io/schedulr/docs/reference/conflicts/).
- **Dependencies:** schedulr builds on `unifier` 0.7 instead of 0.6; `conflicts_in_place` uses
  its `ValidatedGraph::check_adjacent`.
- **Day rules:** `MaximumDailyLoad` and `MaximumBucketStarts` limit every single day instead of
  adding up the same day of all cycles. Plans over several cycles may carry more than before; with a
  24-hour cycle the limit no longer covers the whole horizon. Details:
  [day and bucket rules](https://casoon.github.io/schedulr/docs/guides/day-rules/#buckets).
- **Model:** `compile` refuses a resource requirement above the capacity of the resource it names, and
  `ResourceRequirement::for_dimension` checks its dimension. Several requirements naming the same
  resource add up.
- **Model:** `SchedulingProblem` has the new public fields `participant_cost_goals` and
  `load_limit_goals`; code that writes it as a struct literal instead of calling
  `SchedulingProblem::new` has to set them.

### Added

- **Explaining:** `CompiledProblem::conflicts_in_place` answers for many activities at once what
  `evaluate_changes` reports for a move onto the window each already holds, in one pass over the
  solution and without scoring (`InPlaceConflicts`).
- **Goals:** `ParticipantCostGoal` prices the participants activities choose from a candidate
  requirement (`SchedulingProblem::with_participant_cost_goal`), see the goals guide.
- **Goals:** `LoadLimitGoal` puts a soft cap on one entity's total load over the horizon
  (`SchedulingProblem::with_load_limit_goal`).

### Changed

- **Booking:** `SchedulingState` books a concrete resource for a pool, type or candidate
  requirement and lists it, with the participants, in `assignment(id)`; see
  [booking single activities](https://casoon.github.io/schedulr/docs/guides/booking-desk/).
- **Dependencies:** the minimum supported Rust version is stated as 1.88, which the code and
  `pathwise` already needed, instead of 1.87.
- **Explain:** `feasibility_percent` is the headroom of the most loaded bottleneck (100 minus the
  highest utilisation, limited to 0..100) instead of 100 divided by it, so it drops below 10 once a
  resource is more than 90 percent booked; see
  [analysis and repair](https://casoon.github.io/schedulr/docs/guides/analysis-and-repair/).
- **Website:** the [start page](https://casoon.github.io/schedulr/) shows a recorded run of the
  `workshop_plan` example and a diagram of how a problem is compiled, solved and explained; the
  full quickstart code lives in the
  [documentation](https://casoon.github.io/schedulr/docs/getting-started/quickstart/).
- **Website:** the project site uses the current shared theme (0.30.4); the footer follows the page
  language and links the matching CASOON service page.
- **Contributors:** the crate is published to crates.io from a tag workflow (`release-crates.yml`) through Trusted Publishing, after approval in the `crates-io` environment.

### Fixed

- **Booking:** `SchedulingState` no longer books the same resource twice when it is requested through
  a pool, a type or candidates.
- **Checking:** `check` accepts valid plans in which two requirements of an activity share a pool, or
  a fixed resource or participant is also a candidate.
- **Day rules:** `MinimumBreak` also applies to activities a resource or participant is chosen for.
- **Explain:** `analyze` spreads demand over candidate resources and participants as exact
  shares instead of rounding each share up, so a one-slot activity with many candidate rooms no
  longer counts as a full slot in every one of them.
- **Goals:** idle time, `SpreadActivityOverDays` and `ConsecutiveRunLimit` treat the same day of two
  cycles as two days, so the time between them is no longer a gap.
- **Goals:** `MinimizeGroupIdle` counts activities whose group member is chosen by the solver.
- **Model:** a `ParticipantChoiceGroup` always agrees on one participant, also when its activities
  have different candidates or several participant requirements.
- **Repair:** `repair` keeps and freezes activities with several requirements over one pool, at no
  stability cost for an unchanged plan.
- **Repair:** the fallback to a fresh solve respects `time_limit`, `cancellation` and `frozen`.

## [0.14.0] - 2026-10-24

### Breaking

- **Dependencies:** schedulr builds on `unifier` 0.6 instead of 0.5. The re-exported
  `CancellationToken` is now the `pathwise` 0.3 type that unifier 0.6 uses.

### Added

- **Day rules:** `DayRule` with `DayRuleKind` shapes one entity's occupancy per period bucket —
  minimum load, maximum span, a break between buckets, a free run inside a window, and a limit
  on sections of the window (`SchedulingProblem::with_day_rule`).
- **Day rules:** `MaximumDistinctPerBucket` limits how many distinct groups of activities start in
  one bucket, e.g. at most five subjects a day (`with_distinct_per_bucket`).
- **Goals:** `IsolatedBlockGoal`, `JointPresenceGoal` and `ConcurrentFreeGoal` score lone blocks,
  days without shared activities and too many entities free at once.
- **Goals:** `ActivityGoal` (`ActivityGoalKind`, `ProximityMode`) scores the distribution of a set
  of activities across buckets.
- **Goals:** `ResourceCostGoal` ranks the resources activities use (fallback rooms, a home room);
  `RoomChangeGoal` scores resource changes and travel between locations.
- **Goals:** `IdleBounds` keeps one entity's free time inside a band and penalizes long gaps;
  `TimePreference` scores occupancy of wanted or unwanted time windows.
- **Soft rules:** `SoftPenalty` turns a hard rule — day rules, daily load, bucket patterns, bucket
  starts, active buckets, minimum breaks, activity relations — into a preference via `soft`.
- **Model:** `Activity::with_allowed_window` restricts where an activity may start.
- **Model:** `ResourceRequirement::with_minimum_capacity_in` checks a minimum size such as seats
  against a named capacity dimension; `units` stays the number of parallel uses. Details:
  [Modeling](https://casoon.github.io/schedulr/docs/guides/modeling/).

### Changed

- **Solving:** resource capacity counts every unit over the limit instead of one violation per
  resource, so repairs no longer pile up clashes on one room or teacher; `explain` names only
  the overlapping activities.
- **Solving:** free-time, distribution and resource-capacity scoring answer a move locally
  (`Objective::delta`, `Constraint::move_violations`), several times more steps per second in
  timetable repairs.
- **Explain:** `analyze` counts participants from requirements, with demand spread over the
  candidates.
- **Contributors:** ITC-2007 Track 3 instances (comp01, comp11) as an external benchmark with
  independent scoring; a repair test for a period blocked in a full timetable.
