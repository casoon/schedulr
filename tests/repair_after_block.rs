//! A repair after a new restriction: a solved timetable, then one period is blocked for every
//! group, and the repair has to move what sat there — few moves, no new conflicts.
//!
//! The shape is the one that broke in practice (timbra plan 53, 2026-10-12): every lesson that
//! leaves the blocked period lands on a slot where its group, teacher or room is already busy,
//! so no single move lowers the conflict count. Only chains of moves — the displaced lesson
//! pushes another one on — repair it.

use schedulr::{
    Activity, ActivityId, ActivityRelation, ActivityRelationConstraint, Assignment, Participant,
    ParticipantId, RepairOptions, RepairOutcome, Resource, ResourceId, ResourceRequirement,
    SchedulingProblem, Solution, SolveOptions, TimeWindow, compile,
};
use std::collections::BTreeMap;
use std::time::Duration;

/// Five days of six periods.
const WEEK: i64 = 30;
const GROUPS: u64 = 8;
const ACTIVITIES_PER_GROUP: u64 = 24;
const TEACHERS: u64 = 12;

fn problem(blocked: Option<i64>) -> SchedulingProblem {
    let resources: Vec<Resource> = (1..=GROUPS)
        .map(|group| Resource::new(ResourceId(group), format!("room{group}"), 1))
        .collect();
    let mut participants: Vec<Participant> = (1..=GROUPS)
        .map(|group| {
            let participant = Participant::new(ParticipantId(group), format!("group{group}"));
            match blocked {
                Some(slot) => participant.with_blocked_window(TimeWindow::new(slot, slot + 1)),
                None => participant,
            }
        })
        .collect();
    participants.extend(
        (1..=TEACHERS)
            .map(|teacher| Participant::new(ParticipantId(100 + teacher), format!("t{teacher}"))),
    );
    let mut activities = Vec::new();
    for group in 1..=GROUPS {
        for index in 0..ACTIVITIES_PER_GROUP {
            let id = ActivityId(group * 100 + index);
            // Two teachers per group share its lessons; neighbouring groups share a teacher, so
            // the groups are coupled the way a real staff couples classes.
            let teacher = 100 + ((group * 3 + index % 2) % TEACHERS) + 1;
            activities.push(
                Activity::new(id, format!("g{group}l{index}"), TimeWindow::new(0, WEEK), 1)
                    .with_requirement(ResourceRequirement::new(ResourceId(group), 1))
                    .with_participant(ParticipantId(group))
                    .with_participant(ParticipantId(teacher)),
            );
        }
    }
    SchedulingProblem::new(resources, participants, activities)
}

fn starts(solution: &Solution) -> BTreeMap<ActivityId, i64> {
    solution
        .assignments
        .iter()
        .map(|assignment| (assignment.activity, assignment.window.start))
        .collect()
}

#[test]
fn a_new_block_is_repaired_by_moving_few_lessons() {
    let free = compile(&problem(None)).expect("compiles");
    let baseline = free
        .solve_with(&SolveOptions {
            time_limit: Some(Duration::from_secs(5)),
            ..SolveOptions::default()
        })
        .solution
        .expect("the free instance is solvable");

    // Block the slot the most lessons sit in.
    let mut load: BTreeMap<i64, usize> = BTreeMap::new();
    for start in starts(&baseline).values() {
        *load.entry(*start).or_default() += 1;
    }
    let (&blocked, &displaced) = load.iter().max_by_key(|(_, count)| **count).unwrap();
    let restricted = compile(&problem(Some(blocked))).expect("compiles");
    assert!(
        !restricted.check(&baseline).is_feasible,
        "the block must break the baseline"
    );

    let repaired = restricted
        .repair_with_outcome(
            &baseline,
            &RepairOptions {
                time_limit: Duration::from_secs(5),
                ..RepairOptions::default()
            },
        )
        .result;
    let solution = repaired.solution.unwrap_or_else(|| {
        let left = repaired
            .best_effort
            .as_ref()
            .map(|reached| restricted.check(reached).hard_violations.len());
        panic!("no repair of {displaced} displaced lessons; conflicts left: {left:?}")
    });
    assert!(restricted.check(&solution).is_feasible);

    let before = starts(&baseline);
    let moved = starts(&solution)
        .iter()
        .filter(|(activity, start)| before.get(activity) != Some(start))
        .count();
    println!("{displaced} in the blocked slot, {moved} moved");
    // Every displaced lesson moves; chains move some more, but nowhere near a re-solve.
    assert!(moved >= displaced);
    assert!(
        moved <= displaced * 4,
        "{moved} moves for {displaced} displaced lessons"
    );
}

/// An activity the baseline does not name must not cost the rest of the baseline: everything it
/// does name stays, and only the missing activity is placed.
#[test]
fn a_gap_in_the_baseline_is_filled_and_the_rest_stays() {
    let compiled = compile(&problem(None)).expect("compiles");
    let complete = compiled
        .solve_with(&SolveOptions {
            time_limit: Some(Duration::from_secs(5)),
            ..SolveOptions::default()
        })
        .solution
        .expect("solvable");
    let missing = [ActivityId(100), ActivityId(305), ActivityId(812)];
    let mut gappy = complete;
    gappy
        .assignments
        .retain(|assignment| !missing.contains(&assignment.activity));

    let solution = compiled
        .repair(
            &gappy,
            &RepairOptions {
                time_limit: Duration::from_secs(2),
                ..RepairOptions::default()
            },
        )
        .solution
        .expect("the gaps can be filled");

    assert!(compiled.check(&solution).is_feasible);
    let after = starts(&solution);
    assert_eq!(after.len(), gappy.assignments.len() + missing.len());
    let moved = starts(&gappy)
        .iter()
        .filter(|(activity, start)| after[activity] != **start)
        .count();
    assert!(moved <= missing.len(), "{moved} moved for three gaps");
}

/// Eight activities tied to the same start sit in a slot that closes, and every other slot is
/// taken for seven of the eight. They can only leave together, and only if others make room.
#[test]
fn tied_activities_leave_a_closed_slot_together_and_push_others_on() {
    const PEOPLE: u64 = 8;
    const SLOTS: i64 = 9;
    let build = |closed: bool| {
        let people = (1..=PEOPLE)
            .map(|id| {
                let person = Participant::new(ParticipantId(id), format!("p{id}"));
                if closed {
                    person.with_blocked_window(TimeWindow::new(0, 1))
                } else {
                    person
                }
            })
            .collect();
        let activity = |id: u64, person: u64| {
            Activity::new(
                ActivityId(id),
                format!("a{id}"),
                TimeWindow::new(0, SLOTS),
                1,
            )
            .with_participant(ParticipantId(person))
        };
        let mut activities: Vec<Activity> = (1..=PEOPLE).map(|id| activity(id, id)).collect();
        // Everybody has seven more activities in the eight remaining slots.
        activities.extend((1..=PEOPLE).flat_map(|p| (1..=7).map(move |n| activity(p * 10 + n, p))));
        (2..=PEOPLE).fold(
            SchedulingProblem::new(vec![], people, activities),
            |problem, id| {
                problem.with_relation(ActivityRelationConstraint::new(
                    ActivityId(1),
                    ActivityId(id),
                    ActivityRelation::SameStart,
                ))
            },
        )
    };
    // The free slot of each person is a different one, so no slot is free for all eight.
    let mut assignments: Vec<Assignment> = Vec::new();
    for person in 1..=PEOPLE {
        let at = |id: u64, start: i64| {
            Assignment::new(ActivityId(id), TimeWindow::new(start, start + 1))
        };
        assignments.push(at(person, 0));
        let free = person as i64;
        for (n, start) in (1..SLOTS).filter(|&start| start != free).enumerate() {
            assignments.push(at(person * 10 + n as u64 + 1, start));
        }
    }
    let baseline = Solution {
        assignments,
        score: Default::default(),
        score_components: Vec::new(),
    };
    assert!(
        compile(&build(false)).unwrap().check(&baseline).is_feasible,
        "the baseline holds while the slot is open"
    );

    let closed = compile(&build(true)).unwrap();
    let solution = closed
        .repair(
            &baseline,
            &RepairOptions {
                time_limit: Duration::from_secs(1),
                ..RepairOptions::default()
            },
        )
        .solution
        .expect("the eight can move together");

    assert!(closed.check(&solution).is_feasible);
    let after = starts(&solution);
    let moved = starts(&baseline)
        .iter()
        .filter(|(activity, start)| after[activity] != **start)
        .count();
    // The eight themselves, and in any slot seven people have to make room.
    assert!(moved <= 15, "{moved} moved");
}

/// A room out of a shared set closes for good. What was in it moves to another room or another
/// time; the activities in the other rooms have no reason to move in time beyond making room.
#[test]
fn a_closed_room_is_left_and_the_rest_stays() {
    const ROOMS: u64 = 4;
    let build = |closed: Option<ResourceId>| {
        let resources = (1..=ROOMS)
            .map(|id| {
                let room = Resource::new(ResourceId(id), format!("lab{id}"), 1).with_type("lab");
                if closed == Some(ResourceId(id)) {
                    room.with_blocked_window(TimeWindow::new(0, WEEK))
                } else {
                    room
                }
            })
            .collect();
        let participants = (1..=GROUPS)
            .map(|id| Participant::new(ParticipantId(id), format!("group{id}")))
            .collect();
        // Ten of twenty-four activities per group need a lab: 80 in 90 remaining lab periods.
        let activities = (1..=GROUPS)
            .flat_map(|group| {
                (0..ACTIVITIES_PER_GROUP).map(move |index| {
                    let activity = Activity::new(
                        ActivityId(group * 100 + index),
                        format!("g{group}l{index}"),
                        TimeWindow::new(0, WEEK),
                        1,
                    )
                    .with_participant(ParticipantId(group));
                    if index < 10 {
                        activity.with_requirement(ResourceRequirement::matching("lab", 1))
                    } else {
                        activity
                    }
                })
            })
            .collect();
        SchedulingProblem::new(resources, participants, activities)
    };
    let baseline = compile(&build(None))
        .expect("compiles")
        .solve_with(&SolveOptions {
            time_limit: Some(Duration::from_secs(5)),
            ..SolveOptions::default()
        })
        .solution
        .expect("solvable");
    let closed = ResourceId(1);
    let displaced = baseline
        .assignments
        .iter()
        .filter(|assignment| assignment.resources.contains(&closed))
        .count();
    assert!(displaced > 0);

    let restricted = compile(&build(Some(closed))).expect("compiles");
    let solution = restricted
        .repair(
            &baseline,
            &RepairOptions {
                time_limit: Duration::from_secs(2),
                ..RepairOptions::default()
            },
        )
        .solution
        .expect("three labs are enough");
    assert!(restricted.check(&solution).is_feasible);
    let before = starts(&baseline);
    let moved = starts(&solution)
        .iter()
        .filter(|(activity, start)| before[activity] != **start)
        .count();
    println!("{displaced} in the closed room, {moved} moved in time");
    assert!(
        moved <= displaced * 2,
        "{moved} moved in time for {displaced} in the closed room"
    );
}

/// Two weeks in minutes: ten people with six one-hour activities each, every one in one of two
/// rooms at the same hour of the day. The first activity may start at `earliest` or later.
fn minutes(earliest: i64) -> (SchedulingProblem, Solution) {
    const HORIZON: i64 = 14 * 24 * 60;
    let resources = (1..=2)
        .map(|id| Resource::new(ResourceId(id), format!("room{id}"), 5).with_type("room"))
        .collect();
    let participants = (1..=10)
        .map(|id| Participant::new(ParticipantId(id), format!("p{id}")))
        .collect();
    let mut activities: Vec<Activity> = Vec::new();
    let mut assignments = Vec::new();
    for person in 1..=10u64 {
        for day in 0..6 {
            let id = ActivityId(person * 10 + day);
            let start = (day as i64 + 2) * 24 * 60 + 9 * 60;
            let from = if activities.is_empty() { earliest } else { 0 };
            activities.push(
                Activity::new(id, format!("a{}", id.0), TimeWindow::new(from, HORIZON), 60)
                    .with_participant(ParticipantId(person))
                    .with_requirement(ResourceRequirement::matching("room", 1)),
            );
            assignments.push(
                Assignment::new(id, TimeWindow::new(start, start + 60))
                    .with_resource(ResourceId(1 + person % 2)),
            );
        }
    }
    let baseline = Solution {
        assignments,
        score: Default::default(),
        score_components: Vec::new(),
    };
    (
        SchedulingProblem::new(resources, participants, activities),
        baseline,
    )
}

/// Repairs `baseline` and returns how many of its activities have another start afterwards.
fn moved_in_minutes(problem: &SchedulingProblem, baseline: &Solution) -> usize {
    let compiled = compile(problem).expect("compiles");
    let repaired = compiled.repair_with_outcome(
        baseline,
        &RepairOptions {
            time_limit: Duration::from_secs(2),
            ..RepairOptions::default()
        },
    );
    assert_eq!(repaired.outcome, RepairOutcome::Repaired);
    let solution = repaired.result.solution.expect("there is plenty of room");
    assert!(compiled.check(&solution).is_feasible);
    let after = starts(&solution);
    starts(baseline)
        .iter()
        .filter(|(activity, start)| after[activity] != **start)
        .count()
}

/// The horizon is too long for the placement by units. A gap in the baseline must not cost the
/// rest of it there either: what is reported as a repair is one.
#[test]
fn a_gap_in_a_baseline_over_a_long_horizon_costs_nothing_else() {
    let (problem, mut baseline) = minutes(0);
    baseline.assignments.remove(17);
    assert_eq!(moved_in_minutes(&problem, &baseline), 0);
}

/// The same for a start that is no longer allowed: only that activity moves.
#[test]
fn a_start_no_longer_allowed_over_a_long_horizon_moves_nothing_else() {
    let (_, baseline) = minutes(0);
    let (problem, _) = minutes(baseline.assignments[0].window.start + 60);
    assert_eq!(moved_in_minutes(&problem, &baseline), 1);
}
