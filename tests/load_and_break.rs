//! Integration tests for the MaximumDailyLoad and MinimumBreak hard constraints (plan 25, unit A5).
//!
//! Exercises the generic engine primitives through the domain-agnostic `schedulr` API: resources,
//! participants, activities and period buckets derived from a [`ScheduleTemplate`].

use schedulr::{
    AcademicPeriod, Activity, ActivityId, DayTemplate, MaximumDailyLoad, MinimumBreak, Participant,
    ParticipantId, ParticipantPool, ParticipantPoolId, ParticipantRequirement, Resource,
    ResourceId, ResourceRequirement, ScheduleTemplate, SchedulingProblem, ScoreLevel, SlotTemplate,
    SoftPenalty, SolveStatus, TimeWindow, compile,
};

/// As a preference, the same over-limit input that is infeasible as a rule solves — and every
/// unit over the limit is charged to the penalty's category.
#[test]
fn a_soft_daily_load_charges_the_excess_instead_of_failing() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let lessons: Vec<Activity> = (1..=3)
        .map(|id| {
            Activity::new(ActivityId(id), format!("l{id}"), TimeWindow::new(0, 3), 1)
                .with_participant(teacher.id())
        })
        .collect();
    let problem = SchedulingProblem::new(vec![], vec![teacher.clone()], lessons)
        .with_maximum_daily_load(
            MaximumDailyLoad::for_participant(teacher.id(), 1).soft(SoftPenalty::new(
                "daily load",
                ScoreLevel::Medium,
                4,
            )),
        );

    let result = compile(&problem).unwrap().solve();
    assert_eq!(result.status, SolveStatus::Feasible);
    let solution = result.solution.expect("a preference never blocks a plan");
    assert_eq!(solution.score.hard, 0);
    let charged: i64 = solution
        .score_components
        .iter()
        .filter(|component| component.category == "daily load")
        .map(|component| component.value)
        .sum();
    assert_eq!(charged, -8, "two units over a limit of 1, at weight 4");
}

/// Where the preference can be met, the solver meets it: two lessons on two days.
#[test]
fn a_soft_daily_load_still_spreads_when_it_can() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 7), 1)
        .with_participant(teacher.id());
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 7), 1)
        .with_participant(teacher.id());
    let problem = SchedulingProblem::new(vec![], vec![teacher], vec![first, second])
        .with_calendar(period(0, 7), two_day_template())
        .with_maximum_daily_load(
            MaximumDailyLoad::for_participant(ParticipantId(1), 1).soft(SoftPenalty::new(
                "daily load",
                ScoreLevel::Medium,
                1,
            )),
        );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(solution.score.medium, 0, "one lesson per day costs nothing");
}

/// Two "days" within a 10-unit cycle: day 0 covers `[0, 5)`, day 1 covers `[5, 10)`.
fn two_day_template() -> ScheduleTemplate {
    ScheduleTemplate::new(10)
        .with_day(
            DayTemplate::new(0)
                .with_slot(SlotTemplate::new("d0-s0", 0, 1))
                .with_slot(SlotTemplate::new("d0-s1", 1, 1))
                .with_slot(SlotTemplate::new("d0-s2", 2, 1))
                .with_slot(SlotTemplate::new("d0-s3", 3, 1))
                .with_slot(SlotTemplate::new("d0-s4", 4, 1)),
        )
        .with_day(
            DayTemplate::new(5)
                .with_slot(SlotTemplate::new("d1-s0", 0, 1))
                .with_slot(SlotTemplate::new("d1-s1", 1, 1)),
        )
}

fn period(start: i64, end: i64) -> AcademicPeriod {
    AcademicPeriod {
        window: TimeWindow::new(start, end),
    }
}

/// Exactly at the per-bucket limit is allowed; one unit more is infeasible.
#[test]
fn daily_load_at_the_limit_is_allowed_but_one_over_is_infeasible() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    // No calendar: the whole modeled horizon `[0, 2)` is a single bucket.
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 2), 1)
        .with_participant(teacher.id());
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 2), 1)
        .with_participant(teacher.id());

    let solve = |limit: u64| {
        let problem = SchedulingProblem::new(
            vec![],
            vec![teacher.clone()],
            vec![first.clone(), second.clone()],
        )
        .with_maximum_daily_load(MaximumDailyLoad::for_participant(teacher.id(), limit));
        compile(&problem).unwrap().solve().status
    };

    assert_eq!(
        solve(2),
        SolveStatus::Feasible,
        "two unit-length lessons exactly at the limit of 2 must fit"
    );
    assert_eq!(
        solve(1),
        SolveStatus::Infeasible,
        "the same two lessons exceed a limit of 1 by one unit"
    );
}

/// Above the limit, the solver spreads the assignments across the day buckets.
#[test]
fn daily_load_moves_an_activity_to_another_day_bucket() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 7), 1)
        .with_participant(teacher.id());
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 7), 1)
        .with_participant(teacher.id());
    let problem = SchedulingProblem::new(vec![], vec![teacher], vec![first, second])
        .with_calendar(period(0, 7), two_day_template())
        .with_maximum_daily_load(MaximumDailyLoad::for_participant(ParticipantId(1), 1));

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let starts: Vec<i64> = solution
        .assignments
        .iter()
        .map(|assignment| assignment.window.start)
        .collect();
    let day_of = |start: i64| if start < 5 { 0 } else { 1 };
    assert_ne!(
        day_of(starts[0]),
        day_of(starts[1]),
        "a per-day limit of 1 forces the two unit lessons onto different days: {starts:?}"
    );
}

/// Half-open bucket boundaries: value 4 is the last slot of day 0, value 5 the first of day 1.
#[test]
fn daily_load_respects_day_bucket_boundaries() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let pinned = Activity::new(ActivityId(1), "pinned", TimeWindow::new(4, 5), 1)
        .with_participant(teacher.id());
    let free = Activity::new(ActivityId(2), "free", TimeWindow::new(0, 7), 1)
        .with_participant(teacher.id());
    let problem = SchedulingProblem::new(vec![], vec![teacher], vec![pinned, free])
        .with_calendar(period(0, 7), two_day_template())
        .with_maximum_daily_load(MaximumDailyLoad::for_participant(ParticipantId(1), 1));

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let start_of = |activity: ActivityId| {
        solution
            .assignments
            .iter()
            .find(|assignment| assignment.activity == activity)
            .unwrap()
            .window
            .start
    };
    assert_eq!(start_of(ActivityId(1)), 4);
    assert!(
        start_of(ActivityId(2)) >= 5,
        "start 4 fills day 0, so the free lesson must move to day 1 (start >= 5)"
    );
}

/// The same day of two cycles is two days: a lesson on day 0 of the second cycle leaves the limit
/// of day 0 in the first cycle untouched, but not that of its own day.
#[test]
fn daily_load_counts_the_same_day_of_two_cycles_separately() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let solve = |free_window: TimeWindow| {
        let pinned = Activity::new(ActivityId(1), "pinned", TimeWindow::new(14, 15), 1)
            .with_participant(teacher.id());
        let free =
            Activity::new(ActivityId(2), "free", free_window, 1).with_participant(teacher.id());
        let problem = SchedulingProblem::new(vec![], vec![teacher.clone()], vec![pinned, free])
            .with_calendar(period(0, 20), two_day_template())
            .with_maximum_daily_load(MaximumDailyLoad::for_participant(ParticipantId(1), 1));
        compile(&problem).unwrap().solve().status
    };

    assert_eq!(
        solve(TimeWindow::new(0, 5)),
        SolveStatus::Feasible,
        "day 0 of the first cycle has its own limit"
    );
    assert_eq!(
        solve(TimeWindow::new(10, 14)),
        SolveStatus::Infeasible,
        "day 0 of the second cycle is already full"
    );
}

/// With a 24-hour cycle every calendar day is one bucket, hard and soft: three hours a day fit a
/// limit of three on each of two days, and a fourth hour on the second day is one too many.
#[test]
fn daily_load_with_a_one_day_cycle_applies_to_every_day() {
    let every_hour = (0..24).fold(DayTemplate::new(0), |day, hour| {
        day.with_slot(SlotTemplate::new(format!("{hour:02}:00"), hour, 3))
    });
    let problem = |last_day_hours: u64, load: MaximumDailyLoad| {
        let shift = |id: u64, start: i64, hours: u64| {
            let end = start + i64::try_from(hours).unwrap();
            Activity::new(ActivityId(id), "shift", TimeWindow::new(start, end), hours)
                .with_participant(ParticipantId(1))
        };
        SchedulingProblem::new(
            vec![],
            vec![Participant::new(ParticipantId(1), "Ana")],
            vec![
                shift(1, 9, 3),
                shift(2, 33, 3),
                shift(3, 40, last_day_hours),
            ],
        )
        .with_calendar(
            period(0, 48),
            ScheduleTemplate::new(24).with_day(every_hour.clone()),
        )
        .with_maximum_daily_load(load)
    };
    let hard = |limit: u64| MaximumDailyLoad::for_participant(ParticipantId(1), limit);
    let status = |problem: &SchedulingProblem| compile(problem).unwrap().solve().status;

    assert_eq!(status(&problem(1, hard(4))), SolveStatus::Feasible);
    assert_eq!(status(&problem(1, hard(3))), SolveStatus::Infeasible);

    let soft = hard(3).soft(SoftPenalty::new("daily load", ScoreLevel::Medium, 1));
    let solution = compile(&problem(1, soft))
        .unwrap()
        .solve()
        .solution
        .unwrap();
    assert_eq!(
        solution.score.medium, -1,
        "only the one hour over the limit on the second day costs"
    );
}

/// An activity across midnight counts in each day with the hours that lie there.
#[test]
fn daily_load_splits_an_activity_across_two_days() {
    let night = Activity::new(ActivityId(1), "night", TimeWindow::new(4, 6), 2)
        .with_participant(ParticipantId(1));
    let next_cycle = Activity::new(ActivityId(2), "next", TimeWindow::new(15, 16), 1)
        .with_participant(ParticipantId(1));
    let status = |limit: u64| {
        let problem = SchedulingProblem::new(
            vec![],
            vec![Participant::new(ParticipantId(1), "Ana")],
            vec![night.clone(), next_cycle.clone()],
        )
        .with_schedule_template(two_day_template())
        .with_maximum_daily_load(MaximumDailyLoad::for_participant(ParticipantId(1), limit));
        compile(&problem).unwrap().solve().status
    };
    assert_eq!(
        status(1),
        SolveStatus::Feasible,
        "one hour on each of three days"
    );
    assert_eq!(status(0), SolveStatus::Infeasible);
}

/// An activity shared by several entities is counted for each of them separately; resources and
/// participants are tracked independently.
#[test]
fn daily_load_counts_each_participant_and_resource_separately() {
    let first_teacher = Participant::new(ParticipantId(1), "Teacher A");
    let second_teacher = Participant::new(ParticipantId(2), "Teacher B");
    let room = Resource::new(ResourceId(1), "Room", 1);

    let joint = Activity::new(ActivityId(1), "joint", TimeWindow::new(0, 2), 1)
        .with_participant(first_teacher.id())
        .with_participant(second_teacher.id())
        .with_requirement(ResourceRequirement::new(room.id(), 1));
    let solo = Activity::new(ActivityId(2), "solo", TimeWindow::new(0, 2), 1)
        .with_participant(first_teacher.id())
        .with_requirement(ResourceRequirement::new(room.id(), 1));

    let solve = |loads: Vec<MaximumDailyLoad>| {
        let mut problem = SchedulingProblem::new(
            vec![room.clone()],
            vec![first_teacher.clone(), second_teacher.clone()],
            vec![joint.clone(), solo.clone()],
        );
        for load in loads {
            problem = problem.with_maximum_daily_load(load);
        }
        compile(&problem).unwrap().solve().status
    };

    // Teacher A attends both activities: 2 units.
    assert_eq!(
        solve(vec![MaximumDailyLoad::for_participant(ParticipantId(1), 2)]),
        SolveStatus::Feasible
    );
    assert_eq!(
        solve(vec![MaximumDailyLoad::for_participant(ParticipantId(1), 1)]),
        SolveStatus::Infeasible,
        "teacher A accumulates both lessons"
    );
    // Teacher B attends only the joint activity: 1 unit.
    assert_eq!(
        solve(vec![MaximumDailyLoad::for_participant(ParticipantId(2), 1)]),
        SolveStatus::Feasible
    );
    // The room is occupied by both activities (back-to-back): 2 units.
    assert_eq!(
        solve(vec![MaximumDailyLoad::for_resource(ResourceId(1), 1)]),
        SolveStatus::Infeasible,
        "the room accumulates both activities separately from any participant"
    );
}

/// A minimum break exactly satisfied is allowed; a too-short one is rejected.
#[test]
fn minimum_break_is_satisfied_exactly_and_rejected_when_too_short() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let pinned = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 1), 1)
        .with_participant(teacher.id());

    let solve = |window: TimeWindow, min_distance: i64| {
        let free = Activity::new(ActivityId(2), "second", window, 1).with_participant(teacher.id());
        let problem =
            SchedulingProblem::new(vec![], vec![teacher.clone()], vec![pinned.clone(), free])
                .with_minimum_break(MinimumBreak::for_participant(teacher.id(), min_distance));
        compile(&problem).unwrap().solve()
    };

    // The minimum distance of 2 is exactly met by starting at 2.
    let result = solve(TimeWindow::new(0, 4), 2);
    let solution = result
        .solution
        .expect("feasible at exactly the minimum distance");
    let free_start = solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(2))
        .unwrap()
        .window
        .start;
    assert_eq!(
        free_start, 2,
        "the solver takes the earliest start meeting the distance"
    );

    // The only candidate start (1) is closer than the minimum -> infeasible.
    assert_eq!(
        solve(TimeWindow::new(1, 2), 2).status,
        SolveStatus::Infeasible
    );
}

/// `MinimumBreak` is an independent concept: it constrains the distance between two assignments
/// without any `BreakTemplate`, and only takes effect when it is actually added.
#[test]
fn minimum_break_is_an_independent_rule() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 1), 1)
        .with_participant(teacher.id());
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(2, 3), 1)
        .with_participant(teacher.id());

    // Two lessons two units apart: no minimum-break rule, so this is fine.
    let without_break = SchedulingProblem::new(
        vec![],
        vec![teacher.clone()],
        vec![first.clone(), second.clone()],
    );
    assert_eq!(
        compile(&without_break).unwrap().solve().status,
        SolveStatus::Feasible
    );

    // A minimum break of 3 leaves the second lesson without a valid start -> infeasible.
    let with_break = SchedulingProblem::new(vec![], vec![teacher], vec![first, second])
        .with_minimum_break(MinimumBreak::for_participant(ParticipantId(1), 3));
    assert_eq!(
        compile(&with_break).unwrap().solve().status,
        SolveStatus::Infeasible
    );
}

/// An entity chosen out of a candidate pool counts toward the bucket load exactly like a fixed
/// assignment: with a per-bucket cap of 1 on participant A, the pool-selected lesson A would
/// otherwise take must fall to B.
#[test]
fn daily_load_counts_a_participant_chosen_from_a_candidate_pool() {
    let first_teacher = Participant::new(ParticipantId(1), "Teacher A");
    // B cannot attend the first lesson's window, so that lesson's pool choice is forced onto A.
    let second_teacher =
        Participant::new(ParticipantId(2), "Teacher B").with_unavailable_range(0, 2);
    let pool = ParticipantPool::new(
        ParticipantPoolId(1),
        "Teachers",
        [first_teacher.id(), second_teacher.id()],
    );
    // Both lessons need exactly one participant chosen out of {A, B}.
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 2), 1)
        .with_participant_requirement(ParticipantRequirement::from_pool(pool.id));
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(2, 4), 1)
        .with_participant_requirement(ParticipantRequirement::from_pool(pool.id));

    let solve = |limit: Option<u64>| {
        let mut problem = SchedulingProblem::new(
            vec![],
            vec![first_teacher.clone(), second_teacher.clone()],
            vec![first.clone(), second.clone()],
        )
        .with_participant_pool(pool.clone());
        if let Some(limit) = limit {
            problem = problem.with_maximum_daily_load(MaximumDailyLoad::for_participant(
                first_teacher.id(),
                limit,
            ));
        }
        let solution = compile(&problem)
            .unwrap()
            .solve()
            .solution
            .expect("both lessons fit");
        let selected = |activity: ActivityId| {
            solution
                .assignments
                .iter()
                .find(|assignment| assignment.activity == activity)
                .unwrap()
                .participants
                .clone()
        };
        (selected(ActivityId(1)), selected(ActivityId(2)))
    };

    // Without the cap the first lesson lands on A (B is unavailable) and the second defaults to A,
    // so A would be assigned to both lessons.
    assert_eq!(
        solve(None),
        (vec![ParticipantId(1)], vec![ParticipantId(1)]),
        "baseline: the pool selection defaults to A for both lessons"
    );

    // The cap of 1 on A must move the second lesson's pool selection to B.
    assert_eq!(
        solve(Some(1)),
        (vec![ParticipantId(1)], vec![ParticipantId(2)]),
        "the load cap must force one pool selection to B"
    );
}

/// A participant bound through a single-candidate requirement is still counted: the requirement's
/// exactly-one forces the selection, so two lessons served that way exceed a per-bucket cap of 1.
#[test]
fn daily_load_counts_a_participant_bound_by_a_single_candidate_requirement() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let requirement = ParticipantRequirement::matching().with_candidate(teacher.id());
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 2), 1)
        .with_participant_requirement(requirement.clone());
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 2), 1)
        .with_participant_requirement(requirement);

    let solve = |limit: u64| {
        let problem = SchedulingProblem::new(
            vec![],
            vec![teacher.clone()],
            vec![first.clone(), second.clone()],
        )
        .with_maximum_daily_load(MaximumDailyLoad::for_participant(teacher.id(), limit));
        compile(&problem).unwrap().solve().status
    };

    assert_eq!(solve(2), SolveStatus::Feasible);
    assert_eq!(
        solve(1),
        SolveStatus::Infeasible,
        "a participant chosen through a requirement must count toward the load cap"
    );
}

/// `MinimumBreak` also pairs a participant bound through a single-candidate requirement, keeping
/// it apart from that participant's fixed assignment.
#[test]
fn minimum_break_pairs_a_participant_bound_by_a_single_candidate_requirement() {
    let teacher = Participant::new(ParticipantId(1), "Teacher");
    let pinned = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 1), 1)
        .with_participant(teacher.id());
    let flexible = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 4), 1)
        .with_participant_requirement(
            ParticipantRequirement::matching().with_candidate(teacher.id()),
        );
    let problem = SchedulingProblem::new(vec![], vec![teacher], vec![pinned, flexible])
        .with_minimum_break(MinimumBreak::for_participant(ParticipantId(1), 2));

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let second_start = solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(2))
        .unwrap()
        .window
        .start;
    assert_eq!(
        second_start, 2,
        "the requirement-bound lesson must be paired with the fixed one and take the earliest start \
         satisfying the break"
    );
}

/// Two lessons side by side for anyone of `people` teachers, no two starts of teacher 1 closer
/// than 3.
fn choosing_with_a_break(people: u64, rule: MinimumBreak) -> SchedulingProblem {
    let lesson = |id: u64, start: i64| {
        Activity::new(
            ActivityId(id),
            format!("lesson {id}"),
            TimeWindow::new(start, start + 1),
            1,
        )
        .with_participant_requirement(
            (1..=people).fold(ParticipantRequirement::matching(), |requirement, id| {
                requirement.with_candidate(ParticipantId(id))
            }),
        )
    };
    SchedulingProblem::new(
        vec![],
        (1..=people)
            .map(|id| Participant::new(ParticipantId(id), format!("Teacher {id}")))
            .collect(),
        vec![lesson(1, 0), lesson(2, 1)],
    )
    .with_minimum_break(rule)
}

/// A break binds a person the solver chooses as much as one who is named: teacher 1 cannot take
/// both lessons, and if teacher 2 has the same rule nobody can, but one each still works.
#[test]
fn minimum_break_binds_a_participant_chosen_from_several() {
    let rule = |id: u64| MinimumBreak::for_participant(ParticipantId(id), 3);
    let problem = choosing_with_a_break(2, rule(1)).with_minimum_break(rule(2));
    let compiled = compile(&problem).unwrap();
    let mut solution = compiled.solve().solution.expect("one lesson each");
    assert_ne!(
        solution.assignments[0].participants,
        solution.assignments[1].participants
    );
    assert!(compiled.check(&solution).is_feasible);

    for assignment in &mut solution.assignments {
        assignment.participants = vec![ParticipantId(1)];
    }
    let check = compiled.check(&solution);
    assert!(!check.is_feasible);
    let conflict = &check.hard_violations[0];
    assert_eq!(conflict.constraint_name, "MinimumBreak");
    assert_eq!(conflict.involved, vec![ActivityId(1), ActivityId(2)]);

    // With somebody named outright in the other lesson, the pair counts just the same.
    let mut named = choosing_with_a_break(2, rule(1));
    named.activities[0] = Activity::new(ActivityId(1), "named", TimeWindow::new(0, 1), 1)
        .with_participant(ParticipantId(1));
    let solution = compile(&named).unwrap().solve().solution.unwrap();
    assert_eq!(solution.assignments[1].participants, vec![ParticipantId(2)]);
}

#[test]
fn a_soft_minimum_break_charges_a_participant_chosen_from_several() {
    let rule = MinimumBreak::for_participant(ParticipantId(1), 3).soft(SoftPenalty::new(
        "break",
        ScoreLevel::Medium,
        5,
    ));
    let compiled = compile(&choosing_with_a_break(2, rule)).unwrap();
    let mut solution = compiled.solve().solution.unwrap();
    assert_eq!(solution.score.medium, 0);
    for assignment in &mut solution.assignments {
        assignment.participants = vec![ParticipantId(1)];
    }
    let check = compiled.check(&solution);
    assert!(check.is_feasible);
    assert_eq!(check.score.medium, -5);
}

/// A person offered by the second requirement of an activity carries its load, too.
#[test]
fn daily_load_counts_a_participant_chosen_by_a_second_requirement() {
    let only = |id: u64| ParticipantRequirement::matching().with_candidate(ParticipantId(id));
    let solve = |limit: u64| {
        let problem = SchedulingProblem::new(
            vec![],
            [1, 2]
                .map(|id| Participant::new(ParticipantId(id), format!("Teacher {id}")))
                .to_vec(),
            vec![
                Activity::new(ActivityId(1), "lesson", TimeWindow::new(0, 2), 2)
                    .with_participant_requirement(only(1).with_candidate(ParticipantId(2)))
                    .with_participant_requirement(only(1)),
            ],
        )
        .with_maximum_daily_load(MaximumDailyLoad::for_participant(ParticipantId(1), limit));
        compile(&problem).unwrap().solve().status
    };
    assert_eq!(solve(2), SolveStatus::Feasible);
    assert_eq!(solve(1), SolveStatus::Infeasible);
}
