---
title: Conflicts and errors
description: The structure of a Conflict, which constraint names you will see and what they mean, and the validation messages of CompileError.
order: 2
---

## Conflict

`explain`, `check`, `SchedulingState::check_feasibility`, `commit` and `evaluate_move` report
problems as `Conflict` values:

| Field | Content |
| --- | --- |
| `severity` | `Blocking` or `Advisory` |
| `constraint_name` | Name of the violated constraint, see below |
| `involved` | The `ActivityId`s taking part |
| `entity` | The `Resource`, `Participant` or `Activity` concerned, if any |
| `message` | Readable text, prefixed with the resource or participant name |

Every conflict is `Blocking` except one kind: a double-booked participant is `Advisory` by default,
because a booking desk may accept it. Batch `solve` still treats participant double-booking as a
hard constraint and never returns a plan with it. A problem that cannot tolerate a double-booked
person says so with `ParticipantConflictPolicy::Blocking` — then that conflict is reported exactly
like a resource conflict (a timetable does this: one teacher cannot be in two lessons). The policy
covers nothing else: a broken hard rule about a person, such as a `DayRule` or an absence, blocks
under either policy.

```rust
let problem = SchedulingProblem::new(resources, participants, activities)
    .with_participant_conflict_policy(ParticipantConflictPolicy::Blocking);
```

## Constraint names

| Name | Raised when |
| --- | --- |
| `NoOverlap` | Two activities overlap on a resource with capacity 1, on a participant, or across a `NoOverlap` relation |
| `Cumulative` | Activities on a resource with capacity above 1 exceed that capacity |
| `AlternativeResourceCapacity` | The candidates of flexible requirements cannot hold all activities |
| `Precedence` | A `Precedence` relation is violated |
| `Equal` | A `SameStart`, `Consecutive` or `FixedOffset` relation is violated (including the instances of a recurring activity) |
| `PeriodicValues` | A start lies outside the slot calendar or on an exception |
| `ForbiddenValues` | A start lies in an unavailable range of a resource or participant |
| `ParticipantChoiceGroup` | The activities of a participant choice group do not choose the same participant |
| `MaximumBucketLoad` | A `MaximumDailyLoad` or `MaximumBucketStarts` limit is exceeded |
| `BucketBlockPattern` | A bucket's occupancy does not match its `BucketLoadPattern` |
| `MaximumActiveBuckets` | An entity is active in more buckets than `MaximumActiveBuckets` allows |
| `MinimumDistance` | Two activities an entity has without a choice are closer than a `MinimumBreak` requires |
| `MinimumBreak` | The same, where the entity was chosen for at least one of the activities |
| `MinimumDailyLoad`, `MaximumDailySpan`, `MinimumGapBetweenBuckets`, `FreeRunWithin`, `MaximumOccupancyAtOffsets` | A `DayRule` of the matching `DayRuleKind` is violated |
| `MaximumDailyIdle` | A day of a participant has more free units between activities than its `DayBounds` allow; `involved` are the activities of the days concerned |
| `MinimumDailyLoad` of a participant with `DayBounds::with_minimum_load` | A day has fewer occupied units than asked for; `involved` are the activities of the days concerned, none if those days are empty |
| `LatestDailyStart` | The first activity of a day starts later than the participant's `DayBounds` allow; `involved` as above |
| `AdjacentBuckets` | Activities of a `with_no_adjacent_days` set start in consecutive bucket windows; `involved` are those in the windows concerned |
| `OutsidePresence` | An activity lies outside the time the participant of its `with_presence_of` is occupied; `entity` and `involved` are that activity |
| `MaximumDistinctPerBucket` | More distinct groups start in one bucket than the limit allows |
| `Model` | `SchedulingState` received invalid input, for example an unknown activity to exclude |
| `ActivityDomain` | A change names an unknown activity or a window outside the activity's domain, or `check` got an assignment that is wrong by itself, see [check](../../guides/analysis-and-repair/#check) |
| `Unassigned` | `check` found a modeled activity without an assignment in the solution |

A rule about a participant or a set of activities covers the whole horizon. `evaluate_move`,
`evaluate_changes` and `conflicts_in_place` therefore report a broken day of a participant for every
activity of that participant, also for one on another day; `involved` tells which activities the
conflict is about.

In a partial plan, `MaximumDailyIdle`, `LatestDailyStart`, `MinimumDailyLoad` of `DayBounds` and `OutsidePresence` are reported only once
the activities without a place could no longer close the holes.

Only hard rules raise conflicts. A rule made soft with `.soft(...)`, a `ConsecutiveRunLimit`
and every [goal](../../guides/goals/) are preferences: what they cost appears in
`score_components` under their category, not as a `Conflict`.

Messages for overlaps name the intervals, for example:

```text
Blocking NoOverlap [a1, a2]: Lab 1: Intervals [9, 11) and [10, 12) overlap
Advisory NoOverlap [a1, a2]: Chris: Intervals [9, 11) and [10, 12) overlap
```

## CompileError

`compile` validates the whole problem first and returns every problem at once.
`CompileError::messages()` lists them; `Display` joins them with `; `. The checks:

- duplicate resource, participant or activity ids;
- a resource with zero capacity;
- an activity with an invalid window (end not after start, window shorter than the duration, or
  duration 0);
- unknown resources, participants, groups, pools or subgroups in activities, memberships and pools;
- a participant with a pause in its `DayBounds` that ends before it starts;
- a zero-unit resource requirement;
- requirements naming a resource that together demand more units, or more of a named dimension, than
  it has;
- a requirement with no matching resource or participant;
- a participant group cycle;
- a schedule template with a cycle length of 0 or less, or without any slot;
- an activity outside the academic period;
- a score rule for an unknown activity or with a weight of 0 or less;
- an activity relation with an unknown activity, or relating an activity to itself;
- a `MaximumDailyLoad`, `MinimumBreak`, `DayRule`, `IsolatedBlockGoal`, `JointPresenceGoal` or
  `ConcurrentFreeGoal` naming an unknown resource or participant, or an activity;
- a `TimePreference` naming an unknown resource or participant, or with a window that ends before
  it starts;
- a `ParticipantChoiceGroup` with an unknown activity, an activity without a solver-chosen
  participant, or no candidate common to all its activities.

From the [conflicts example](../../../showcase/explain-conflicts/):

```text
CompileError: resource r1 has zero capacity
CompileError: activity a1 has an invalid time window
CompileError: activity a2 requires unknown resource r9
CompileError: duplicate activity id a2
```
