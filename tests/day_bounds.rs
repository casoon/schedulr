//! Bounds on the free time inside a participant's days, days between the activities of a set, and
//! activities that need somebody to be occupied — hard, as a preference, and in every place that
//! judges a plan.

use schedulr::{
    AcademicPeriod, Activity, ActivityId, Assignment, ChangeRequest, CompiledProblem, Conflict,
    ConflictSeverity, DayBounds, DayTemplate, EntityRef, Participant, ParticipantGroup,
    ParticipantGroupId, ParticipantId, ParticipantRequirement, ProposedActivity, RepairOptions,
    Resource, ResourceId, ResourceRequirement, ScheduleTemplate, SchedulingProblem,
    SchedulingState, ScoreLevel, SlotTemplate, SoftPenalty, Solution, SolveOptions, SolveResult,
    SolveStatus, TimeWindow, compile,
};
use std::time::Duration;

const ANA: ParticipantId = ParticipantId(1);
const BEN: ParticipantId = ParticipantId(2);

/// Days of six units, `days` of them in a cycle.
fn cycle(days: i64) -> ScheduleTemplate {
    (0..days).fold(ScheduleTemplate::new(days * 6), |template, day| {
        template.with_day((0..6).fold(DayTemplate::new(day * 6), |day, unit| {
            day.with_slot(SlotTemplate::new(format!("u{unit}"), unit, 1))
        }))
    })
}

fn session(id: u64, from: i64, to: i64) -> Activity {
    Activity::new(
        ActivityId(id),
        format!("s{id}"),
        TimeWindow::new(from, to),
        1,
    )
}

fn problem(people: Vec<Participant>, activities: Vec<Activity>) -> SchedulingProblem {
    SchedulingProblem::new(vec![], people, activities).with_schedule_template(cycle(3))
}

fn ana(bounds: DayBounds) -> Participant {
    Participant::new(ANA, "Ana").with_day_bounds(bounds)
}

/// Sessions 1, 2, … of Ana, all of them free to go anywhere in the first `days` days.
fn sessions(count: u64, days: i64) -> Vec<Activity> {
    (1..=count)
        .map(|id| session(id, 0, days * 6).with_participant(ANA))
        .collect()
}

/// The plan that starts the activities 1, 2, … at `starts`.
fn plan(problem: &SchedulingProblem, starts: &[i64]) -> Solution {
    Solution {
        assignments: starts
            .iter()
            .zip(&problem.activities)
            .map(|(&start, activity)| {
                let end = start + activity.duration() as i64;
                Assignment::new(activity.id(), TimeWindow::new(start, end))
            })
            .collect(),
        score: Default::default(),
        score_components: Vec::new(),
    }
}

fn solve(compiled: &CompiledProblem) -> SolveResult {
    compiled.solve_with(&SolveOptions {
        time_limit: Some(Duration::from_secs(2)),
        ..SolveOptions::default()
    })
}

fn starts(solution: &Solution) -> Vec<i64> {
    solution
        .assignments
        .iter()
        .map(|assignment| assignment.window.start)
        .collect()
}

fn ids(ids: &[u64]) -> Vec<ActivityId> {
    ids.iter().copied().map(ActivityId).collect()
}

/// `broken` is reported by every judgement of a plan as the one blocking conflict `name` of
/// `involved`; the plan before the change of `moved` to its broken place is fine.
#[track_caller]
fn reported_everywhere(
    problem: &SchedulingProblem,
    (fine, broken): (&[i64], &[i64]),
    moved: u64,
    name: &str,
    entity: Option<EntityRef>,
    involved: &[u64],
) {
    let compiled = compile(problem).expect("compiles");
    let expected = |conflicts: &[Conflict]| {
        let [conflict] = conflicts else {
            panic!("one conflict expected: {conflicts:?}");
        };
        assert_eq!(conflict.constraint_name, name, "{conflict:?}");
        assert_eq!(conflict.severity, ConflictSeverity::Blocking);
        assert_eq!(conflict.entity, entity, "{conflict:?}");
        assert_eq!(conflict.involved, ids(involved), "{conflict:?}");
    };
    let (fine, broken) = (plan(problem, fine), plan(problem, broken));
    let check = compiled.check(&fine);
    assert!(check.is_feasible, "{:?}", check.hard_violations);
    expected(&compiled.check(&broken).hard_violations);

    let moved = ActivityId(moved);
    let window = broken
        .assignments
        .iter()
        .find(|assignment| assignment.activity == moved)
        .unwrap()
        .window;
    let in_place = compiled.conflicts_in_place(&broken, &[moved]);
    expected(&in_place[0].hard_violations);
    let evaluation = compiled.evaluate_move(&fine, moved, window);
    assert!(!evaluation.is_feasible);
    expected(&evaluation.hard_violations);
    let change = ChangeRequest::Move {
        activity: moved,
        window,
    };
    let evaluation = compiled.evaluate_changes(&fine, &[change]);
    assert!(!evaluation.is_feasible);
    expected(&evaluation.hard_violations);
    assert!(
        compiled
            .suggest(&fine, window)
            .iter()
            .all(|suggestion| suggestion.activity != moved)
    );
}

#[test]
fn a_hole_in_a_day_is_reported_with_the_sessions_of_that_day() {
    let bounds = DayBounds::new().with_maximum_idle(1);
    let problem = problem(vec![ana(bounds)], sessions(4, 3));
    reported_everywhere(
        &problem,
        (&[0, 2, 6, 8], &[0, 3, 6, 8]),
        2,
        "MaximumDailyIdle",
        Some(EntityRef::Participant(ANA)),
        &[1, 2],
    );
    let check = compile(&problem)
        .unwrap()
        .check(&plan(&problem, &[0, 3, 6, 8]));
    assert_eq!(
        check.hard_violations[0].message,
        "Ana: 2 units free between activities in [0, 6), at most 1 allowed"
    );
}

#[test]
fn a_late_day_is_reported_with_its_sessions() {
    let bounds = DayBounds::new().with_latest_start(1);
    let problem = problem(vec![ana(bounds)], sessions(4, 3));
    reported_everywhere(
        &problem,
        (&[0, 5, 7, 8], &[0, 5, 9, 8]),
        3,
        "LatestDailyStart",
        Some(EntityRef::Participant(ANA)),
        &[3, 4],
    );
}

/// A day that loses its last session is as short as one that has too few.
#[test]
fn a_short_day_is_reported_with_its_sessions_even_if_it_has_none() {
    let bounds = DayBounds::new().with_minimum_load(2);
    let problem = problem(vec![ana(bounds)], sessions(7, 3));
    reported_everywhere(
        &problem,
        (&[0, 3, 6, 8, 12, 14, 9], &[0, 10, 6, 8, 12, 14, 9]),
        2,
        "MinimumDailyLoad",
        Some(EntityRef::Participant(ANA)),
        &[1],
    );
    let conflicts = compile(&problem)
        .unwrap()
        .check(&plan(&problem, &[10, 11, 6, 8, 12, 14, 9]))
        .hard_violations;
    assert_eq!(conflicts.len(), 1, "{conflicts:?}");
    assert!(conflicts[0].involved.is_empty());
    assert_eq!(
        conflicts[0].message,
        "Ana: 0 units occupied in [0, 6), at least 2 required"
    );
}

/// What is closed cannot be asked for: a whole day asks for nothing, a part for what is left.
#[test]
fn a_minimum_load_asks_for_no_more_than_the_open_time() {
    let bounds = DayBounds::new()
        .with_minimum_load(3)
        .with_pause(TimeWindow::new(6, 7));
    let person = ana(bounds)
        .with_blocked_window(TimeWindow::new(8, 11))
        .with_blocked_window(TimeWindow::new(12, 18));
    let problem = problem(vec![person], sessions(5, 3));
    let compiled = compile(&problem).unwrap();
    let fine = plan(&problem, &[0, 1, 2, 7, 11]);
    assert!(compiled.check(&fine).is_feasible);
    let check = compiled.check(&plan(&problem, &[0, 1, 2, 3, 11]));
    assert_eq!(
        check.hard_violations[0].message,
        "Ana: 1 unit occupied in [6, 12), at least 2 required"
    );
}

#[test]
fn a_solved_plan_leaves_no_day_too_short() {
    let per_day = |bounds: DayBounds| -> Vec<usize> {
        // The first two days would hold everything, and every session prefers them.
        let problem = (1..=10).fold(problem(vec![ana(bounds)], sessions(10, 3)), |all, id| {
            all.with_score_rule(schedulr::ScoreRule::prefer_window(
                "early",
                ScoreLevel::Medium,
                ActivityId(id),
                TimeWindow::new(0, 12),
                1,
            ))
        });
        let result = solve(&compile(&problem).unwrap());
        let starts = starts(&result.solution.expect("solvable"));
        (0..3)
            .map(|day| starts.iter().filter(|&&start| start / 6 == day).count())
            .collect()
    };
    let bounds = DayBounds::new().with_minimum_load(3);
    let days = per_day(bounds.clone());
    assert!(days.iter().all(|&count| count >= 3), "{days:?}");
    // As a weak preference it gives way to the wish.
    let soft = bounds.soft(SoftPenalty::new("short", ScoreLevel::Weak, 1));
    assert_eq!(per_day(soft)[2], 0);
}

#[test]
fn neighbouring_days_are_reported_with_the_two_sessions() {
    let activities = (1..=4).map(|id| session(id, 0, 36)).collect();
    let problem = problem(vec![], activities)
        // An id the problem does not have is ignored.
        .with_no_adjacent_days(&ids(&[1, 2, 3, 99]), None);
    reported_everywhere(
        &problem,
        // Two on the first day are allowed, and so is session 4 next to them.
        (&[0, 3, 18, 6], &[0, 7, 18, 6]),
        2,
        "AdjacentBuckets",
        None,
        &[1, 2],
    );
}

#[test]
fn a_session_outside_the_presence_is_reported_alone() {
    let checkup =
        Activity::new(ActivityId(3), "check-up", TimeWindow::new(0, 18), 2).with_presence_of(ANA);
    let mut activities = sessions(2, 3);
    activities.push(checkup);
    let problem = problem(vec![Participant::new(ANA, "Ana")], activities);
    reported_everywhere(
        &problem,
        (&[2, 3, 2], &[2, 3, 3]),
        3,
        "OutsidePresence",
        Some(EntityRef::Activity(ActivityId(3))),
        &[3],
    );
    // It is the shift that moves away here, but the check-up that is left behind.
    reported_everywhere(
        &problem,
        (&[2, 3, 2], &[2, 9, 2]),
        2,
        "OutsidePresence",
        Some(EntityRef::Activity(ActivityId(3))),
        &[3],
    );
}

#[test]
fn a_solved_plan_holds_the_day_bounds() {
    let bounds = DayBounds::new().with_maximum_idle(0).with_latest_start(1);
    // Session 1 has to be at the end of a day: everything else fills the day before it.
    let mut activities = sessions(5, 1);
    activities[0] = session(1, 5, 6).with_participant(ANA);
    let compiled = compile(&problem(vec![ana(bounds)], activities)).unwrap();
    let result = solve(&compiled);
    assert_eq!(result.status, SolveStatus::Feasible);
    let mut starts = starts(&result.solution.unwrap());
    starts.sort_unstable();
    assert_eq!(starts, [1, 2, 3, 4, 5]);
}

#[test]
fn a_solved_plan_keeps_a_day_between() {
    // Five days, three sessions: the first, the third and the fifth.
    let activities = (1..=3).map(|id| session(id, 0, 30)).collect();
    let problem = SchedulingProblem::new(vec![], vec![], activities)
        .with_schedule_template(cycle(5))
        .with_maximum_bucket_starts(schedulr::MaximumBucketStarts::new(ids(&[1, 2, 3]), 1))
        .with_no_adjacent_days(&ids(&[1, 2, 3]), None);
    let result = solve(&compile(&problem).unwrap());
    let mut days: Vec<i64> = starts(&result.solution.expect("solvable"))
        .iter()
        .map(|start| start / 6)
        .collect();
    days.sort_unstable();
    assert_eq!(days, [0, 2, 4]);
}

#[test]
fn a_solved_plan_holds_the_presence() {
    // The shift is two units at the end of the second day, and nobody says so but the shift.
    let activities = vec![
        session(1, 10, 11).with_participant(ANA),
        session(2, 11, 12).with_participant(ANA),
        Activity::new(ActivityId(3), "check-up", TimeWindow::new(0, 18), 2).with_presence_of(ANA),
    ];
    let result = solve(&compile(&problem(vec![Participant::new(ANA, "Ana")], activities)).unwrap());
    assert_eq!(starts(&result.solution.expect("solvable")), [10, 11, 10]);
}

/// The other way round: the check-up is fixed, and the shift has to be there.
#[test]
fn the_shift_goes_where_somebody_needs_it() {
    let mut activities = sessions(3, 3);
    activities.push(
        Activity::new(ActivityId(4), "check-up", TimeWindow::new(8, 11), 3).with_presence_of(ANA),
    );
    let result = solve(&compile(&problem(vec![Participant::new(ANA, "Ana")], activities)).unwrap());
    let mut starts = starts(&result.solution.expect("solvable"));
    starts[..3].sort_unstable();
    assert_eq!(starts, [8, 9, 10, 8]);
}

#[test]
fn the_soft_forms_cost_what_they_are_missed_by() {
    let soft = |category: &str| SoftPenalty::new(category, ScoreLevel::Medium, 3);
    let bounds = DayBounds::new()
        .with_maximum_idle(0)
        .with_latest_start(0)
        .soft(soft("compact"));
    let mut activities = vec![
        session(1, 2, 3).with_participant(ANA),
        session(2, 5, 6).with_participant(ANA),
        session(3, 6, 7),
    ];
    activities[2] = activities[2].clone().with_participant(BEN);
    let people = vec![ana(bounds), Participant::new(BEN, "Ben")];
    let problem =
        problem(people, activities).with_no_adjacent_days(&ids(&[1, 3]), Some(soft("rest")));
    let result = solve(&compile(&problem).unwrap());
    let solution = result.solution.expect("preferences rule nothing out");
    // Two units idle, two units late, one pair of neighbouring days.
    assert_eq!(solution.score.medium, -3 * (2 + 2 + 1));
    let of = |category: &str| -> i64 {
        solution
            .score_components
            .iter()
            .filter(|component| component.category == category)
            .map(|component| component.value)
            .sum()
    };
    assert_eq!((of("compact"), of("rest")), (-12, -3));
}

/// Hard and soft bounds of the same participant stand side by side.
#[test]
fn a_stricter_preference_next_to_a_hard_limit() {
    let person = ana(DayBounds::new().with_maximum_idle(2)).with_day_bounds(
        DayBounds::new().with_maximum_idle(0).soft(SoftPenalty::new(
            "compact",
            ScoreLevel::Weak,
            1,
        )),
    );
    let problem = problem(vec![person], sessions(2, 1));
    let compiled = compile(&problem).unwrap();
    let check = compiled.check(&plan(&problem, &[0, 3]));
    assert!(check.is_feasible);
    assert_eq!(check.score.weak, -2);
    assert!(!compiled.check(&plan(&problem, &[0, 4])).is_feasible);
}

#[test]
fn pauses_and_blocked_windows_excuse_free_time() {
    let bounds = DayBounds::new()
        .with_maximum_idle(0)
        .with_latest_start(1)
        .with_pause(TimeWindow::new(3, 4))
        .with_pause(TimeWindow::new(6, 7));
    let person = ana(bounds).with_blocked_window(TimeWindow::new(7, 9));
    let problem = problem(vec![person], sessions(4, 2));
    let compiled = compile(&problem).unwrap();
    let broken = |starts: &[i64]| -> Vec<String> {
        compiled
            .check(&plan(&problem, starts))
            .hard_violations
            .into_iter()
            .map(|conflict| conflict.constraint_name)
            .collect()
    };
    // The pause in the first day is no hole, and the second day opens at 9 only.
    assert!(broken(&[1, 2, 4, 9]).is_empty());
    // An activity may still use the pause.
    assert!(broken(&[1, 2, 3, 9]).is_empty());
    assert_eq!(broken(&[1, 2, 5, 9]), ["MaximumDailyIdle"]);
    assert_eq!(broken(&[1, 2, 4, 10]), ["LatestDailyStart"]);
}

/// The first day of the second cycle is a day of its own, and the neighbour of the last day of the
/// first one.
#[test]
fn two_cycles_have_days_of_their_own() {
    let bounds = DayBounds::new().with_maximum_idle(0);
    let problem = problem(vec![ana(bounds)], sessions(2, 6));
    let compiled = compile(&problem).unwrap();
    // The same day of both cycles, the first early and the second late.
    assert!(compiled.check(&plan(&problem, &[0, 23])).is_feasible);
    assert!(!compiled.check(&plan(&problem, &[18, 23])).is_feasible);

    let together = problem.clone().with_no_adjacent_days(&ids(&[1, 2]), None);
    let last_and_first = [17, 18];
    let check = compile(&together)
        .unwrap()
        .check(&plan(&together, &last_and_first));
    assert_eq!(check.hard_violations[0].constraint_name, "AdjacentBuckets");
    let apart = problem
        .with_no_adjacent_days(&ids(&[1]), None)
        .with_no_adjacent_days(&ids(&[2]), None);
    assert!(
        compile(&apart)
            .unwrap()
            .check(&plan(&apart, &last_and_first))
            .is_feasible
    );
}

/// A choice counts once it is made, and a group stands for its members.
#[test]
fn occupancy_comes_from_groups_and_choices_as_well() {
    let team = ParticipantGroupId(1);
    let bounds = DayBounds::new().with_maximum_idle(0);
    let either = ParticipantRequirement::matching()
        .with_candidate(ANA)
        .with_candidate(BEN);
    let problem = problem(
        vec![ana(bounds), Participant::new(BEN, "Ben")],
        vec![
            session(1, 0, 1).with_participant_group(team),
            session(2, 2, 3).with_participant_group(team),
            session(3, 1, 2).with_participant_requirement(either),
        ],
    )
    .with_participant_group(ParticipantGroup::new(team, "team"))
    .with_group_membership(schedulr::GroupMembership::participant(team, ANA));
    let compiled = compile(&problem).unwrap();
    let solution = solve(&compiled).solution.expect("solvable");
    assert_eq!(solution.assignments[2].participants, [ANA]);
    let swap = ChangeRequest::ReplaceParticipant {
        activity: ActivityId(3),
        from: ANA,
        to: BEN,
    };
    let evaluation = compiled.evaluate_changes(&solution, &[swap]);
    assert_eq!(
        evaluation.hard_violations[0].constraint_name,
        "MaximumDailyIdle"
    );
}

/// A team that splits up: Ana stands for both halves, session 2 is for the first half only and
/// session 3 for the second. Both are hers, so neither leaves a hole in her own days.
fn halves(bounds: DayBounds) -> DayBounds {
    bounds.with_part(ids(&[1, 2, 4])).with_part(ids(&[1, 3, 4]))
}

#[test]
fn a_part_waits_while_the_other_one_is_busy() {
    let split = problem(
        vec![ana(halves(DayBounds::new().with_maximum_idle(0)))],
        sessions(4, 1),
    );
    let compiled = compile(&split).unwrap();
    let names = |starts: &[i64]| -> Vec<(String, Option<EntityRef>)> {
        compiled
            .check(&plan(&split, starts))
            .hard_violations
            .into_iter()
            .map(|conflict| (conflict.constraint_name, conflict.entity))
            .collect()
    };
    let idle = [(
        "MaximumDailyIdle".to_string(),
        Some(EntityRef::Participant(ANA)),
    )];
    // Both halves wait for each other between the sessions for everybody.
    assert_eq!(names(&[0, 1, 2, 3]), idle);
    // The second half comes back only for its own session.
    assert_eq!(names(&[0, 2, 3, 1]), idle);
    assert!(names(&[1, 0, 3, 2]).is_empty());
    let whole = problem(
        vec![ana(DayBounds::new().with_maximum_idle(0))],
        sessions(4, 1),
    );
    assert!(
        compile(&whole)
            .unwrap()
            .check(&plan(&whole, &[0, 1, 2, 3]))
            .is_feasible
    );
}

#[test]
fn a_unit_in_which_several_parts_wait_costs_once() {
    let penalty = SoftPenalty::new("waiting", ScoreLevel::Weak, 3);
    let bounds = halves(DayBounds::new().with_maximum_idle(0)).soft(penalty);
    let problem = problem(vec![ana(bounds)], sessions(4, 1));
    let compiled = compile(&problem).unwrap();
    let cost = |starts: &[i64]| compiled.check(&plan(&problem, starts)).score.weak;
    assert_eq!(cost(&[1, 0, 3, 2]), 0);
    // One half waits in unit 1 and the other in unit 2.
    assert_eq!(cost(&[0, 1, 2, 3]), -6);
    // Nobody is busy in units 1 and 2, and only the second half in unit 4.
    assert_eq!(cost(&[0, 3, 4, 5]), -12);
}

/// The other bounds stay with the participant, and a part may attend what the participant does not.
#[test]
fn parts_are_about_idle_time_only() {
    let bounds = DayBounds::new()
        .with_maximum_idle(0)
        .with_latest_start(0)
        .with_part(ids(&[1, 2, 77]));
    let mut activities = sessions(1, 1);
    activities.push(session(2, 0, 6));
    let problem = problem(vec![ana(bounds)], activities);
    let compiled = compile(&problem).unwrap();
    let names = |starts: &[i64]| -> Vec<String> {
        compiled
            .check(&plan(&problem, starts))
            .hard_violations
            .into_iter()
            .map(|conflict| conflict.constraint_name)
            .collect()
    };
    assert!(names(&[0, 1]).is_empty());
    assert_eq!(names(&[0, 2]), ["MaximumDailyIdle"]);
    assert_eq!(names(&[1, 0]), ["LatestDailyStart"]);
}

#[test]
fn a_solved_plan_leaves_no_part_waiting() {
    // On each of three days four sessions for everybody and one for either half.
    let everybody = (1..=12).map(|id| session(id, 0, 18).with_participant(ANA));
    let either = (13..=18).map(|id| session(id, 0, 18).with_participant(ANA));
    let part = |odd: u64| (1..=12).chain((13..=18).filter(move |id| id % 2 == odd));
    let bounds = DayBounds::new()
        .with_maximum_idle(0)
        .with_part(part(1).map(ActivityId))
        .with_part(part(0).map(ActivityId));
    let problem = problem(vec![ana(bounds)], everybody.chain(either).collect());
    let compiled = compile(&problem).unwrap();
    let result = solve(&compiled);
    let solution = result.solution.expect("solvable");
    assert!(compiled.check(&solution).is_feasible);
}

/// What has no place yet can still fill the hole, and a plan that leaves it out is told only that.
#[test]
fn an_incomplete_plan_is_no_broken_one_yet() {
    let bounds = DayBounds::new().with_maximum_idle(0);
    let problem = problem(vec![ana(bounds)], sessions(3, 1));
    let compiled = compile(&problem).unwrap();
    let names = |starts: &[i64]| -> Vec<String> {
        compiled
            .check(&plan(&problem, starts))
            .hard_violations
            .into_iter()
            .map(|conflict| conflict.constraint_name)
            .collect()
    };
    assert_eq!(names(&[0, 2]), ["Unassigned"]);
    assert_eq!(names(&[0, 3]), ["Unassigned", "MaximumDailyIdle"]);
}

#[test]
fn bounds_nobody_can_hold_never_end_in_a_plan() {
    let compact = || ana(DayBounds::new().with_maximum_idle(0).with_latest_start(1));
    let fixed = |starts: &[i64]| {
        starts
            .iter()
            .zip(1..)
            .map(|(&start, id)| session(id, start, start + 1).with_participant(ANA))
            .collect::<Vec<_>>()
    };
    let checkup = |start: i64| session(9, start, start + 1).with_presence_of(ANA);
    let mut absent = fixed(&[0, 1]);
    absent.push(checkup(2));
    // Six sessions a day fill the first day, the seventh may not begin the second one in time.
    let mut full = sessions(6, 1);
    full.push(session(7, 9, 12).with_participant(ANA));
    let cases = [
        problem(vec![compact()], fixed(&[0, 2])),
        problem(vec![compact()], fixed(&[2, 3])),
        problem(vec![compact()], full),
        problem(vec![compact()], absent),
        problem(vec![compact()], vec![checkup(0)]),
        problem(vec![compact()], fixed(&[0, 6])).with_no_adjacent_days(&ids(&[1, 2]), None),
        // Three days that ask for two each, and five sessions.
        problem(
            vec![ana(DayBounds::new().with_minimum_load(2))],
            sessions(5, 3),
        ),
    ];
    for (index, problem) in cases.iter().enumerate() {
        let compiled = compile(problem).unwrap();
        let result = solve(&compiled);
        assert_eq!(result.status, SolveStatus::Infeasible, "case {index}");
        assert!(result.solution.is_none());
    }
}

/// Too large to be refuted by trying everything: the answer is the closest plan, not a wrong one.
#[test]
fn a_large_problem_without_a_plan_ends_in_the_closest_one() {
    // Two people of thirty hours each, whose late sessions leave holes nothing can fill.
    let people = [ANA, BEN].map(|id| {
        Participant::new(id, "p")
            .with_day_bounds(DayBounds::new().with_maximum_idle(0).with_latest_start(0))
    });
    let mut activities: Vec<Activity> = (0..24)
        .map(|id| session(id + 1, 0, 30).with_participant([ANA, BEN][id as usize % 2]))
        .collect();
    for (id, day) in (100..).zip(0..5) {
        activities.push(session(id, day * 6 + 5, day * 6 + 6).with_participant(ANA));
    }
    let problem = SchedulingProblem::new(vec![], people.to_vec(), activities)
        .with_schedule_template(cycle(5));
    let compiled = compile(&problem).unwrap();
    let result = solve(&compiled);
    assert!(result.solution.is_none());
    assert_ne!(result.status, SolveStatus::Feasible);
    if let Some(reached) = result.best_effort {
        assert!(!compiled.check(&reached).is_feasible);
    }
}

/// Three clients whose days are full to the last session but one, and a room each session needs.
fn clinic(closed: Option<TimeWindow>) -> SchedulingProblem {
    let bounds = DayBounds::new().with_maximum_idle(0).with_latest_start(1);
    let people = (1..=3)
        .map(|id| Participant::new(ParticipantId(id), "client").with_day_bounds(bounds.clone()))
        .collect();
    let mut rooms: Vec<Resource> = (1..=2)
        .map(|id| Resource::new(ResourceId(id), format!("room {id}"), 1 + id as u32))
        .collect();
    if let Some(window) = closed {
        rooms[0] = rooms[0].clone().with_blocked_window(window);
    }
    let activities = (0..45)
        .map(|id| {
            session(id + 1, 0, 18)
                .with_participant(ParticipantId(id / 15 + 1))
                .with_requirement(ResourceRequirement::new(
                    ResourceId(1 + u64::from(id % 5 != 0)),
                    1,
                ))
        })
        .collect();
    SchedulingProblem::new(rooms, people, activities).with_schedule_template(cycle(3))
}

fn repaired(problem: &SchedulingProblem, baseline: &Solution) -> Solution {
    let compiled = compile(problem).unwrap();
    let solution = compiled
        .repair(
            baseline,
            &RepairOptions {
                time_limit: Duration::from_secs(3),
                ..RepairOptions::default()
            },
        )
        .solution
        .expect("repairable");
    let check = compiled.check(&solution);
    assert!(check.is_feasible, "{:?}", check.hard_violations);
    solution
}

fn moved(before: &Solution, after: &Solution) -> usize {
    starts(before)
        .iter()
        .zip(starts(after))
        .filter(|(before, after)| **before != *after)
        .count()
}

#[test]
fn a_repair_stays_close_to_days_without_holes() {
    let open = clinic(None);
    let baseline = solve(&compile(&open).unwrap()).solution.expect("solvable");
    // The first room closes on the second day.
    let window = TimeWindow::new(6, 12);
    let displaced = baseline
        .assignments
        .iter()
        .filter(|assignment| {
            assignment.resources == [ResourceId(1)] && window.occupies(assignment.window.start, 1)
        })
        .count();
    let after = repaired(&clinic(Some(window)), &baseline);
    let moved = moved(&baseline, &after);
    println!("{displaced} displaced, {moved} moved");
    assert!(moved >= displaced);
    assert!(moved <= 2 * displaced + 2, "{moved} moved for {displaced}");
}

#[test]
fn a_repair_closes_the_holes_of_the_baseline() {
    let compact = clinic(None);
    let baseline = solve(&compile(&compact).unwrap())
        .solution
        .expect("solvable");
    // The same plan, but the first session of one day and the third of another traded for a place
    // behind the day where there is one.
    let mut torn = baseline.clone();
    let mut gone = 0;
    for client in 0..3usize {
        for day in 0..3 {
            let sessions: Vec<usize> = (client * 15..(client + 1) * 15)
                .filter(|&at| torn.assignments[at].window.start / 6 == day)
                .collect();
            let start = |at: usize| torn.assignments[at].window.start;
            let last = sessions.iter().copied().map(start).max().unwrap();
            if last % 6 == 5 {
                continue;
            }
            let third = sessions
                .iter()
                .copied()
                .find(|&at| start(at) % 6 == 2)
                .unwrap();
            torn.assignments[third].window = TimeWindow::new(last + 1, last + 2);
            gone += 1;
        }
    }
    assert!(gone > 0, "no day had room behind it");
    assert!(!compile(&compact).unwrap().check(&torn).is_feasible);
    let after = repaired(&compact, &torn);
    println!("{gone} torn, {} moved", moved(&torn, &after));
    assert!(moved(&torn, &after) <= 3 * gone);
}

/// Time in minutes: hours of 45 with a break of 10 after each and a longer one at noon, all of them
/// pauses, in days that begin at midnight.
#[test]
fn days_without_holes_are_planned_by_the_minute() {
    const DAY: i64 = 1440;
    let hours = [480, 535, 590, 645, 750, 805, 860];
    let template = (0..5).fold(ScheduleTemplate::new(5 * DAY), |template, day| {
        template.with_day(
            hours
                .iter()
                .fold(DayTemplate::new(day * DAY), |day, &hour| {
                    day.with_slot(SlotTemplate::new(format!("h{hour}"), hour, 45))
                }),
        )
    });
    let bounds = (0..5).fold(
        DayBounds::new().with_maximum_idle(0).with_latest_start(535),
        |bounds, day| {
            hours.windows(2).fold(bounds, |bounds, pair| {
                bounds.with_pause(TimeWindow::new(
                    day * DAY + pair[0] + 45,
                    day * DAY + pair[1],
                ))
            })
        },
    );
    let horizon = TimeWindow::new(0, 5 * DAY);
    let people = (1..=6)
        .map(|id| Participant::new(ParticipantId(id), "client").with_day_bounds(bounds.clone()))
        .chain((11..=18).map(|id| Participant::new(ParticipantId(id), "staff")))
        .collect();
    let activities = (0..6 * 28)
        .map(|at| {
            Activity::new(ActivityId(at + 1), format!("s{at}"), horizon, 45)
                .with_participant(ParticipantId(at / 28 + 1))
                .with_participant(ParticipantId(11 + (at / 28 + at) % 8))
        })
        .collect();
    let problem = SchedulingProblem::new(vec![], people, activities)
        .with_calendar(AcademicPeriod { window: horizon }, template);
    let compiled = compile(&problem).unwrap();
    let result = solve(&compiled);
    let solution = result.solution.expect("solvable");
    assert!(compiled.check(&solution).is_feasible);
}

#[test]
fn a_problem_that_names_nobody_is_refused() {
    let unknown = problem(vec![], vec![session(1, 0, 6).with_presence_of(BEN)]);
    assert_eq!(
        compile(&unknown).unwrap_err().messages(),
        ["activity a1 requires the presence of unknown participant p2"]
    );
    let pause = DayBounds::new().with_pause(TimeWindow::new(3, 2));
    assert_eq!(
        compile(&problem(vec![ana(pause)], sessions(1, 1)))
            .unwrap_err()
            .messages(),
        ["participant p1 has a pause that ends before it starts"]
    );
}

#[test]
fn what_was_asked_for_can_be_read_back() {
    let penalty = SoftPenalty::new("compact", ScoreLevel::Weak, 1);
    let bounds = DayBounds::new()
        .with_maximum_idle(1)
        .with_latest_start(2)
        .with_minimum_load(3)
        .with_pause(TimeWindow::new(3, 4))
        .with_part(ids(&[1, 2]))
        .soft(penalty.clone());
    assert_eq!(bounds.parts(), [ids(&[1, 2])]);
    assert_eq!(bounds.minimum_load(), Some(3));
    assert_eq!(bounds.maximum_idle(), Some(1));
    assert_eq!(bounds.latest_start(), Some(2));
    assert_eq!(bounds.pauses(), [TimeWindow::new(3, 4)]);
    assert_eq!(bounds.penalty(), Some(&penalty));
    let problem = problem(vec![ana(bounds.clone())], sessions(3, 3))
        .with_no_adjacent_days(&ids(&[1, 2]), None)
        .with_no_adjacent_days(&ids(&[2, 3]), Some(penalty.clone()));
    assert_eq!(problem.participants[0].day_bounds(), [bounds]);
    assert_eq!(
        problem.no_adjacent_days(),
        [(ids(&[1, 2]), None), (ids(&[2, 3]), Some(penalty))]
    );
    assert_eq!(session(1, 0, 1).with_presence_of(BEN).presence_of(), [BEN]);
}

/// The state has no calendar: its whole horizon is one day, and nights are pauses.
#[test]
fn a_booking_desk_holds_the_bounds_as_well() {
    let night = DayBounds::new()
        .with_maximum_idle(1)
        // Bookings come one by one, so nobody asks for a full day yet.
        .with_minimum_load(12)
        .with_pause(TimeWindow::new(18, 32));
    let mut desk = SchedulingState::new([], [ana(night), Participant::new(BEN, "Ben")], []);
    let booking = |start: i64, end: i64| {
        ProposedActivity::new("shift", TimeWindow::new(start, end)).with_participant(ANA)
    };
    desk.commit(booking(15, 18)).unwrap();
    let next = desk.commit(booking(32, 34)).unwrap();
    let conflicts = desk.commit(booking(36, 37)).unwrap_err();
    assert_eq!(conflicts[0].constraint_name, "MaximumDailyIdle");

    let checkup = |start: i64| {
        ProposedActivity::new("check-up", TimeWindow::new(start, start + 1))
            .with_participant(BEN)
            .with_presence_of(ANA)
    };
    assert_eq!(
        desk.commit(checkup(34)).unwrap_err()[0].constraint_name,
        "OutsidePresence"
    );
    let held = desk.commit(checkup(32)).unwrap();
    assert_eq!(desk.proposal_for(held).unwrap().presence_of(), [ANA]);
    // The shift may not leave the check-up behind.
    let conflicts = desk.commit(booking(33, 35).excluding(next)).unwrap_err();
    assert_eq!(conflicts[0].constraint_name, "OutsidePresence");
    assert_eq!(conflicts[0].involved, [held]);
}
