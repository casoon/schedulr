//! Integration tests for the `ParticipantChoiceGroup` hard constraint (plan 33.1).
//!
//! A group of activities must select the **same** participant for their candidate requirement.
//! The primitive is domain-neutral: it is what lets a course's several terms be taught by one
//! teacher without the engine knowing what a teacher or a course is.

use schedulr::{
    Activity, ActivityId, Assignment, Participant, ParticipantChoiceGroup, ParticipantId,
    ParticipantRequirement, SchedulingProblem, Solution, SolveStatus, TimeWindow, compile,
};

/// A one-hour activity whose teacher is chosen from `candidates`, free in `[0, 2)`.
fn activity(id: u64, candidates: &[u64]) -> Activity {
    let mut requirement = ParticipantRequirement::matching();
    for candidate in candidates {
        requirement = requirement.with_candidate(ParticipantId(*candidate));
    }
    Activity::new(
        ActivityId(id),
        format!("activity {id}"),
        TimeWindow::new(0, 2),
        1,
    )
    .with_participant_requirement(requirement)
}

fn teachers() -> Vec<Participant> {
    vec![
        Participant::new(ParticipantId(1), "Teacher 1"),
        Participant::new(ParticipantId(2), "Teacher 2"),
    ]
}

/// Both activities must pick the same teacher, even though each alone is free to pick either.
#[test]
fn the_group_forces_the_same_participant_across_its_activities() {
    let problem = SchedulingProblem::new(
        vec![],
        teachers(),
        vec![activity(1, &[1, 2]), activity(2, &[1, 2])],
    )
    .with_participant_choice_group(ParticipantChoiceGroup::new(vec![
        ActivityId(1),
        ActivityId(2),
    ]));

    let solution = compile(&problem)
        .expect("the group has a common candidate")
        .solve()
        .solution
        .expect("a plan exists");

    let chosen = |id: u64| {
        solution
            .assignments
            .iter()
            .find(|assignment| assignment.activity == ActivityId(id))
            .expect("activity is assigned")
            .participants
            .clone()
    };
    assert_eq!(
        chosen(1),
        chosen(2),
        "both activities pick the same teacher"
    );
}

/// Both activities share the candidate set, but each candidate is unavailable in exactly one of
/// the two windows: no single teacher can carry both, so the group is infeasible.
#[test]
fn the_group_is_infeasible_when_no_common_participant_has_time() {
    let first = activity(1, &[1, 2]);
    let second = Activity::new(ActivityId(2), "activity 2", TimeWindow::new(1, 2), 1)
        .with_participant_requirement(
            ParticipantRequirement::matching()
                .with_candidate(ParticipantId(1))
                .with_candidate(ParticipantId(2)),
        );
    let teacher_one = Participant::new(ParticipantId(1), "Teacher 1").with_unavailable_range(1, 1);
    let teacher_two = Participant::new(ParticipantId(2), "Teacher 2").with_unavailable_range(0, 0);

    let problem =
        SchedulingProblem::new(vec![], vec![teacher_one, teacher_two], vec![first, second])
            .with_participant_choice_group(ParticipantChoiceGroup::new(vec![
                ActivityId(1),
                ActivityId(2),
            ]));

    assert_eq!(
        compile(&problem).unwrap().solve().status,
        SolveStatus::Infeasible
    );
}

/// An empty intersection is refused at compile time with an explanation instead of an opaque
/// infeasibility.
#[test]
fn an_empty_intersection_is_a_compile_error() {
    let problem = SchedulingProblem::new(
        vec![],
        teachers(),
        vec![activity(1, &[1]), activity(2, &[2])],
    )
    .with_participant_choice_group(ParticipantChoiceGroup::new(vec![
        ActivityId(1),
        ActivityId(2),
    ]));

    let error = compile(&problem).expect_err("no common candidate");
    assert!(
        error
            .messages()
            .iter()
            .any(|message| message.contains("no common candidate")),
        "{:?}",
        error.messages()
    );
}

/// A solution that splits the group across two teachers is reported under the stable constraint
/// name in `check`.
#[test]
fn a_split_choice_is_a_named_conflict_in_check() {
    let compiled = compile(
        &SchedulingProblem::new(
            vec![],
            teachers(),
            vec![activity(1, &[1, 2]), activity(2, &[1, 2])],
        )
        .with_participant_choice_group(ParticipantChoiceGroup::new(vec![
            ActivityId(1),
            ActivityId(2),
        ])),
    )
    .unwrap();

    let solution = Solution {
        assignments: vec![
            Assignment::new(ActivityId(1), TimeWindow::new(0, 1))
                .with_participant(ParticipantId(1)),
            Assignment::new(ActivityId(2), TimeWindow::new(1, 2))
                .with_participant(ParticipantId(2)),
        ],
        score: Default::default(),
        score_components: vec![],
    };
    let check = compiled.check(&solution);

    assert!(!check.is_feasible);
    assert!(
        check
            .hard_violations
            .iter()
            .any(|conflict| conflict.constraint_name == "ParticipantChoiceGroup"),
        "{:?}",
        check.hard_violations
    );
}

/// The same split is reported through the atomic change-evaluation path.
#[test]
fn a_split_choice_is_a_named_conflict_in_evaluate_changes() {
    let compiled = compile(
        &SchedulingProblem::new(
            vec![],
            teachers(),
            vec![activity(1, &[1, 2]), activity(2, &[1, 2])],
        )
        .with_participant_choice_group(ParticipantChoiceGroup::new(vec![
            ActivityId(1),
            ActivityId(2),
        ])),
    )
    .unwrap();

    let baseline = Solution {
        assignments: vec![
            Assignment::new(ActivityId(1), TimeWindow::new(0, 1))
                .with_participant(ParticipantId(1)),
            Assignment::new(ActivityId(2), TimeWindow::new(1, 2))
                .with_participant(ParticipantId(2)),
        ],
        score: Default::default(),
        score_components: vec![],
    };
    let evaluation = compiled.evaluate_changes(
        &baseline,
        &[schedulr::ChangeRequest::Move {
            activity: ActivityId(1),
            window: TimeWindow::new(0, 1),
        }],
    );

    assert!(!evaluation.is_feasible);
    assert!(
        evaluation
            .hard_violations
            .iter()
            .any(|conflict| conflict.constraint_name == "ParticipantChoiceGroup"),
        "{:?}",
        evaluation.hard_violations
    );
}

fn grouped(participants: u64, activities: Vec<Activity>) -> SchedulingProblem {
    let ids = activities.iter().map(Activity::id).collect();
    SchedulingProblem::new(
        vec![],
        (1..=participants)
            .map(|id| Participant::new(ParticipantId(id), format!("Teacher {id}")))
            .collect(),
        activities,
    )
    .with_participant_choice_group(ParticipantChoiceGroup::new(ids))
}

fn plan(chosen: [&[u64]; 2]) -> Solution {
    Solution {
        assignments: chosen
            .iter()
            .enumerate()
            .map(|(index, participants)| {
                let start = index as i64;
                let mut assignment = Assignment::new(
                    ActivityId(start as u64 + 1),
                    TimeWindow::new(start, start + 1),
                );
                assignment.participants =
                    participants.iter().map(|&id| ParticipantId(id)).collect();
                assignment
            })
            .collect(),
        score: Default::default(),
        score_components: vec![],
    }
}

/// With {1, 2} and {2, 3} only teacher 2 can carry both. Picking 1 and 3 leaves the shared
/// candidate alike in both activities — unchosen — and used to pass as an agreement.
#[test]
fn a_candidate_only_one_activity_has_is_no_agreement() {
    let compiled = compile(&grouped(
        3,
        vec![activity(1, &[1, 2]), activity(2, &[2, 3])],
    ))
    .unwrap();

    let solution = compiled.solve().solution.expect("teacher 2 can do both");
    for assignment in &solution.assignments {
        assert_eq!(assignment.participants, vec![ParticipantId(2)]);
    }

    assert!(compiled.check(&plan([&[2], &[2]])).is_feasible);
    let split = compiled.check(&plan([&[1], &[3]]));
    assert!(!split.is_feasible);
    assert_eq!(
        split.hard_violations[0].constraint_name,
        "ParticipantChoiceGroup"
    );
    assert_eq!(
        split.hard_violations[0].involved,
        vec![ActivityId(1), ActivityId(2)]
    );
}

/// If the only shared candidate has no time, there is no plan — not one with two teachers.
#[test]
fn the_group_is_infeasible_when_the_shared_candidate_is_unavailable() {
    let mut problem = grouped(3, vec![activity(1, &[1, 2]), activity(2, &[2, 3])]);
    problem.participants[1] =
        Participant::new(ParticipantId(2), "Teacher 2").with_unavailable_range(0, 1);
    assert_eq!(
        compile(&problem).unwrap().solve().status,
        SolveStatus::Infeasible
    );
}

/// Every requirement counts, not just the first: both activities need a teacher (1, 2) and an
/// assistant (3, 4), and the assistants have to agree as well.
#[test]
fn the_group_covers_every_requirement_of_its_activities() {
    let staffed = |id: u64| {
        activity(id, &[1, 2]).with_participant_requirement(
            ParticipantRequirement::matching()
                .with_candidate(ParticipantId(3))
                .with_candidate(ParticipantId(4)),
        )
    };
    let compiled = compile(&grouped(4, vec![staffed(1), staffed(2)])).unwrap();

    let solution = compiled.solve().solution.expect("a plan exists");
    assert_eq!(
        solution.assignments[0].participants,
        solution.assignments[1].participants
    );
    assert!(compiled.check(&plan([&[1, 3], &[1, 3]])).is_feasible);
    assert!(!compiled.check(&plan([&[1, 3], &[1, 4]])).is_feasible);
}
