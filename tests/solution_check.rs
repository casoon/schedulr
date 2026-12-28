//! E0.1: `CompiledProblem::check` is the whole-solution counterpart of the per-activity
//! no-op probe — same constraints, same verdicts, but one call and no mutation (plan 31).

use schedulr::{
    Activity, ActivityId, Assignment, CompiledProblem, Conflict, Participant,
    ParticipantConflictPolicy, ParticipantId, ParticipantRequirement, Resource, ResourceId,
    ResourceRequirement, SchedulingProblem, Solution, TimeWindow, compile,
};
use std::collections::BTreeSet;

/// One typed room with a single candidate: the requirement is resolved by the solver, so each
/// activity carries a presence variable and an `ExactlyOne` over it — the flexible case the
/// no-op probes and the whole-solution check must agree on.
fn flexible_room() -> CompiledProblem {
    let requirement = ResourceRequirement::matching("room", 1);
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 3), 1)
        .with_requirement(requirement.clone());
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 3), 1)
        .with_requirement(requirement);
    compile(&SchedulingProblem::new(
        vec![Resource::new(ResourceId(1), "A204", 1).with_type("room")],
        vec![],
        vec![first, second],
    ))
    .unwrap()
}

fn valid_assignments() -> Vec<Assignment> {
    vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 1)).with_resource(ResourceId(1)),
        Assignment::new(ActivityId(2), TimeWindow::new(1, 2)).with_resource(ResourceId(1)),
    ]
}

fn solution(assignments: Vec<Assignment>) -> Solution {
    Solution {
        assignments,
        score: schedulr::Score::default(),
        score_components: Vec::new(),
    }
}

fn one_person_two_lessons(policy: ParticipantConflictPolicy) -> CompiledProblem {
    compile(
        &SchedulingProblem::new(
            vec![],
            vec![Participant::new(ParticipantId(1), "Alex")],
            vec![
                Activity::new(ActivityId(1), "first", TimeWindow::new(0, 2), 1)
                    .with_participant(ParticipantId(1)),
                Activity::new(ActivityId(2), "second", TimeWindow::new(0, 2), 1)
                    .with_participant(ParticipantId(1)),
            ],
        )
        .with_participant_conflict_policy(policy),
    )
    .unwrap()
}

fn conflict_keys(conflicts: &[Conflict]) -> BTreeSet<String> {
    conflicts
        .iter()
        .map(|conflict| format!("{conflict:?}"))
        .collect()
}

#[test]
fn a_valid_solution_has_no_conflicts_and_keeps_its_score() {
    let compiled = flexible_room();
    let solved = compiled.solve().solution.expect("fixture is feasible");

    let check = compiled.check(&solved);

    assert!(check.is_feasible);
    assert!(check.hard_violations.is_empty());
    assert!(check.warnings.is_empty());
    assert!(check.explanations.is_empty());
    assert_eq!(check.score, solved.score);
}

#[test]
fn a_resource_collision_is_a_blocking_violation() {
    let compiled = flexible_room();
    let overlapping = solution(vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 1)).with_resource(ResourceId(1)),
        Assignment::new(ActivityId(2), TimeWindow::new(0, 1)).with_resource(ResourceId(1)),
    ]);

    let check = compiled.check(&overlapping);

    assert!(!check.is_feasible);
    assert!(
        check.hard_violations.iter().any(|conflict| {
            conflict.constraint_name == "AlternativeResourceCapacity"
                || conflict.constraint_name == "NoOverlap"
        }),
        "{:?}",
        check.hard_violations
    );
}

#[test]
fn a_participant_collision_follows_the_configured_policy() {
    let overlapping = solution(vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 1)).with_participant(ParticipantId(1)),
        Assignment::new(ActivityId(2), TimeWindow::new(0, 1)).with_participant(ParticipantId(1)),
    ]);

    let advisory = one_person_two_lessons(ParticipantConflictPolicy::Advisory).check(&overlapping);
    assert!(advisory.is_feasible);
    assert!(advisory.hard_violations.is_empty());
    let reported = advisory
        .warnings
        .iter()
        .filter(|conflict| {
            conflict.entity == Some(schedulr::EntityRef::Participant(ParticipantId(1)))
        })
        .count();
    assert!(reported >= 1, "{:?}", advisory.warnings);

    let blocking = one_person_two_lessons(ParticipantConflictPolicy::Blocking).check(&overlapping);
    assert!(!blocking.is_feasible);
    assert!(
        blocking
            .hard_violations
            .iter()
            .any(|conflict| conflict.entity
                == Some(schedulr::EntityRef::Participant(ParticipantId(1)))),
        "{:?}",
        blocking.hard_violations
    );
    assert!(blocking.warnings.is_empty());
}

#[test]
fn an_unknown_activity_is_reported_per_activity_without_panicking() {
    let compiled = flexible_room();
    let mut stale = solution(valid_assignments());
    stale
        .assignments
        .push(Assignment::new(ActivityId(99), TimeWindow::new(2, 3)).with_resource(ResourceId(1)));

    let check = compiled.check(&stale);

    assert!(!check.is_feasible);
    let unknown: Vec<_> = check
        .hard_violations
        .iter()
        .filter(|conflict| conflict.constraint_name == "ActivityDomain")
        .collect();
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].involved, vec![ActivityId(99)]);
}

#[test]
fn a_missing_assignment_is_reported_as_unassigned() {
    let compiled = flexible_room();
    // Only activity 1 is placed; activity 2 is left out of the solution.
    let partial = solution(vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 1)).with_resource(ResourceId(1)),
    ]);

    let check = compiled.check(&partial);

    assert!(!check.is_feasible);
    let unassigned: Vec<_> = check
        .hard_violations
        .iter()
        .filter(|conflict| conflict.constraint_name == "Unassigned")
        .collect();
    assert_eq!(unassigned.len(), 1);
    assert_eq!(unassigned[0].involved, vec![ActivityId(2)]);
}

#[test]
fn check_does_not_mutate_the_solution() {
    let compiled = flexible_room();
    let candidate = solution(valid_assignments());
    let untouched = candidate.clone();

    let _ = compiled.check(&candidate);

    assert_eq!(candidate, untouched);
}

/// The whole-solution check must equal the union of the per-activity no-op probes
/// `evaluate_move` runs — the semantics `validate_version` relied on before E0.1.
#[test]
fn check_equals_the_union_of_no_op_probes() {
    let compiled = flexible_room();
    let conflicting = solution(vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 1)).with_resource(ResourceId(1)),
        Assignment::new(ActivityId(2), TimeWindow::new(0, 1)).with_resource(ResourceId(1)),
    ]);

    let check = compiled.check(&conflicting);

    let mut probed = Vec::new();
    for assignment in &conflicting.assignments {
        let evaluation =
            compiled.evaluate_move(&conflicting, assignment.activity, assignment.window);
        probed.extend(evaluation.hard_violations);
        probed.extend(evaluation.warnings);
    }
    let probed_keys = conflict_keys(&probed);
    let mut checked_keys = conflict_keys(&check.hard_violations);
    checked_keys.extend(conflict_keys(&check.warnings));

    assert_eq!(probed_keys, checked_keys);
}

/// One activity, two requirements over the same pool of two capacity-1 instances — the shape
/// a treatment step needing two devices produces.
fn two_instances_of_one_type() -> CompiledProblem {
    compile(&SchedulingProblem::new(
        vec![
            Resource::new(ResourceId(1), "device-a", 1).with_type("device"),
            Resource::new(ResourceId(2), "device-b", 1).with_type("device"),
        ],
        vec![],
        vec![
            Activity::new(ActivityId(1), "step", TimeWindow::new(0, 10), 2)
                .with_requirement(ResourceRequirement::matching("device", 1))
                .with_requirement(ResourceRequirement::matching("device", 1)),
        ],
    ))
    .unwrap()
}

#[test]
fn a_schedule_using_two_instances_of_one_type_checks_out() {
    let compiled = two_instances_of_one_type();
    let solved = compiled.solve().solution.expect("fixture is feasible");
    assert_eq!(
        solved.assignments[0].resources.len(),
        2,
        "the fixture is only interesting if both requirements were resolved"
    );

    let check = compiled.check(&solved);

    // Used to report four conflicts on this perfectly good schedule — two `ExactlyOne` and
    // both capacity constraints. `Solution` lists the activity's resources without saying
    // which requirement took which, and the projection back onto the model marked *every*
    // presence variable whose resource appears, so both requirements claimed both instances.
    assert!(
        check.is_feasible,
        "the solver's own schedule is reported as infeasible: {:?}",
        check.hard_violations
    );
    assert!(check.hard_violations.is_empty());
}

#[test]
fn a_schedule_putting_both_requirements_on_one_instance_is_still_rejected() {
    let compiled = two_instances_of_one_type();

    // Only one instance named, so one requirement is unaccounted for — no assignment of
    // requirements to instances can satisfy both, and the check must say so rather than
    // quietly matching what it can.
    let check = compiled.check(&solution(vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 2)).with_resource(ResourceId(1)),
    ]));

    assert!(
        !check.is_feasible,
        "a schedule that resolves only one of two requirements must not pass"
    );
}

fn people(count: u64) -> Vec<Participant> {
    (1..=count)
        .map(|id| Participant::new(ParticipantId(id), format!("person {id}")))
        .collect()
}

/// Whatever the search returns must read back as the same plan: its own schedule checks out, at
/// the score it was found with.
fn assert_round_trip(problem: &SchedulingProblem) -> Solution {
    let compiled = compile(problem).unwrap();
    let solved = compiled.solve().solution.expect("fixture is feasible");
    let check = compiled.check(&solved);
    assert!(
        check.is_feasible,
        "the solver's own schedule is refused: {:?}",
        check.hard_violations
    );
    assert_eq!(check.score, solved.score);
    solved
}

/// Two requirements over the same people used to be read back as both people in both.
#[test]
fn a_schedule_choosing_two_people_from_one_pool_checks_out() {
    let anyone = ParticipantRequirement::matching;
    let problem = SchedulingProblem::new(
        vec![],
        people(3),
        vec![
            Activity::new(ActivityId(1), "pair", TimeWindow::new(0, 1), 1)
                .with_participant_requirement(anyone())
                .with_participant_requirement(anyone()),
        ],
    );
    let solved = assert_round_trip(&problem);
    assert_eq!(solved.assignments[0].participants.len(), 2);
}

/// Person 1 attends anyway and is also offered as a choice; the choice is somebody else.
#[test]
fn a_fixed_participant_is_not_read_as_the_chosen_one() {
    let problem = SchedulingProblem::new(
        vec![],
        people(2),
        vec![
            Activity::new(ActivityId(1), "lesson", TimeWindow::new(0, 1), 1)
                .with_participant(ParticipantId(1))
                .with_participant_requirement(ParticipantRequirement::matching()),
        ],
    );
    let solved = assert_round_trip(&problem);
    assert_eq!(
        solved.assignments[0].participants,
        vec![ParticipantId(1), ParticipantId(2)]
    );

    // Person 1 alone leaves the choice open — a person is missing, not double-booked.
    let alone = solution(vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 1)).with_participant(ParticipantId(1)),
    ]);
    assert!(!compile(&problem).unwrap().check(&alone).is_feasible);
}

/// The same for resources — and one with room for both may be the fixed and the chosen one.
#[test]
fn a_fixed_resource_is_told_apart_from_the_chosen_one() {
    let problem = |capacity: u32| {
        SchedulingProblem::new(
            vec![
                Resource::new(ResourceId(1), "first", capacity),
                Resource::new(ResourceId(2), "second", 1),
            ],
            vec![],
            vec![
                Activity::new(ActivityId(1), "step", TimeWindow::new(0, 1), 1)
                    .with_requirement(ResourceRequirement::new(ResourceId(1), 1))
                    .with_requirement(ResourceRequirement::matching("resource", 1)),
            ],
        )
    };
    let solved = assert_round_trip(&problem(1));
    assert_eq!(
        solved.assignments[0].resources,
        vec![ResourceId(1), ResourceId(2)]
    );
    assert_round_trip(&problem(2));

    let only_first = solution(vec![
        Assignment::new(ActivityId(1), TimeWindow::new(0, 1)).with_resource(ResourceId(1)),
    ]);
    let feasible = |capacity: u32| {
        compile(&problem(capacity))
            .unwrap()
            .check(&only_first)
            .is_feasible
    };
    assert!(feasible(2));
    assert!(!feasible(1));
}

/// One activity in room 1 with person 1, allowed in `[0, 4)`.
fn fixed_activity() -> CompiledProblem {
    compile(&SchedulingProblem::new(
        vec![
            Resource::new(ResourceId(1), "A204", 1),
            Resource::new(ResourceId(2), "B101", 1),
        ],
        people(2),
        vec![
            Activity::new(ActivityId(1), "lesson", TimeWindow::new(0, 4), 1)
                .with_requirement(ResourceRequirement::new(ResourceId(1), 1))
                .with_participant(ParticipantId(1)),
        ],
    ))
    .unwrap()
}

fn domain_messages(assignments: Vec<Assignment>) -> Vec<String> {
    let check = fixed_activity().check(&solution(assignments));
    assert_eq!(check.is_feasible, check.hard_violations.is_empty());
    for conflict in &check.hard_violations {
        assert_eq!(conflict.constraint_name, "ActivityDomain");
        assert_eq!(conflict.involved, vec![ActivityId(1)]);
    }
    check
        .hard_violations
        .into_iter()
        .map(|conflict| conflict.message)
        .collect()
}

#[test]
fn a_window_outside_the_activity_domain_is_refused() {
    for window in [TimeWindow::new(4, 5), TimeWindow::new(-1, 0)] {
        assert_eq!(
            domain_messages(vec![Assignment::new(ActivityId(1), window)]),
            vec!["assigned window is outside the activity domain"]
        );
    }
}

#[test]
fn a_missing_required_resource_or_participant_is_refused() {
    let assignment = || Assignment::new(ActivityId(1), TimeWindow::new(0, 1));
    assert_eq!(
        domain_messages(vec![
            assignment()
                .with_resource(ResourceId(2))
                .with_participant(ParticipantId(1))
        ]),
        vec!["required resource A204 is not assigned"]
    );
    assert_eq!(
        domain_messages(vec![
            assignment()
                .with_resource(ResourceId(1))
                .with_participant(ParticipantId(2))
        ]),
        vec!["required participant person 1 is not assigned"]
    );
    // Listing nobody and nothing leaves both unstated: the activity has them without a choice.
    assert!(domain_messages(vec![assignment()]).is_empty());
}

#[test]
fn a_second_assignment_of_one_activity_is_refused() {
    let assignment = |start| Assignment::new(ActivityId(1), TimeWindow::new(start, start + 1));
    assert_eq!(
        domain_messages(vec![assignment(0), assignment(2)]),
        vec!["activity is assigned more than once"]
    );
}
