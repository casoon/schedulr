use schedulr::{
    AcademicPeriod, Activity, ActivityId, ActivityRelation, ActivityRelationConstraint,
    AssignmentChange, BreakTemplate, DayTemplate, GroupMembership, Participant, ParticipantGroup,
    ParticipantGroupId, ParticipantId, ParticipantPool, ParticipantPoolId, ParticipantRequirement,
    Recurrence, RepairOptions, Resource, ResourceId, ResourcePool, ResourcePoolId,
    ResourceRequirement, ScheduleTemplate, SchedulingProblem, ScoreLevel, ScoreRule, SlotTemplate,
    Solution, SolveStatus, TimeWindow, compare, compile,
};
use std::time::Duration;

#[test]
fn matching_resources_choose_non_conflicting_alternatives() {
    let first_room = Resource::new(ResourceId(1), "Lab A", 1)
        .with_type("room")
        .with_feature("lab");
    let second_room = Resource::new(ResourceId(2), "Lab B", 1)
        .with_type("room")
        .with_feature("lab");
    let requirement = ResourceRequirement::matching("room", 1).with_feature("lab");
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 1), 1)
        .with_requirement(requirement.clone());
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 1), 1)
        .with_requirement(requirement);

    let result = compile(&SchedulingProblem::new(
        vec![first_room, second_room],
        vec![],
        vec![first, second],
    ))
    .unwrap()
    .solve();
    let solution = result.solution.unwrap();

    assert_ne!(
        solution.assignments[0].resources,
        solution.assignments[1].resources
    );
}

#[test]
fn infeasible_alternative_resources_have_an_explanation() {
    let rooms = vec![
        Resource::new(ResourceId(1), "Lab A", 1).with_type("room"),
        Resource::new(ResourceId(2), "Lab B", 1).with_type("room"),
    ];
    let activities = (1..=3)
        .map(|id| {
            Activity::new(
                ActivityId(id),
                format!("activity {id}"),
                TimeWindow::new(0, 1),
                1,
            )
            .with_requirement(ResourceRequirement::matching("room", 1))
        })
        .collect();
    let compiled = compile(&SchedulingProblem::new(rooms, vec![], activities)).unwrap();
    let result = compiled.solve();

    assert_eq!(result.status, SolveStatus::Infeasible);
    let conflicts = compiled.explain(&result);
    assert!(!conflicts.is_empty());
    assert!(conflicts.iter().any(|conflict| {
        conflict.constraint_name == "AlternativeResourceCapacity"
            && conflict.message.contains("unresolved alternatives")
    }));
}

/// A size such as seats is not parallel capacity: a 32-seat room still hosts one activity at a
/// time when the size lives in its own dimension.
#[test]
fn minimum_capacity_in_a_named_dimension_does_not_add_parallel_units() {
    let room = Resource::new(ResourceId(1), "Room 1", 1)
        .with_type("room")
        .with_capacity_dimension("seats", 32);
    let activities = (1..=2)
        .map(|id| {
            Activity::new(
                ActivityId(id),
                format!("activity {id}"),
                TimeWindow::new(0, 1),
                1,
            )
            .with_requirement(
                ResourceRequirement::matching("room", 1).with_minimum_capacity_in("seats", 25),
            )
        })
        .collect();

    let result = compile(&SchedulingProblem::new(vec![room], vec![], activities))
        .unwrap()
        .solve();

    assert_eq!(result.status, SolveStatus::Infeasible);
}

#[test]
fn minimum_capacity_in_a_named_dimension_filters_matching_resources() {
    let small = Resource::new(ResourceId(1), "Small", 1)
        .with_type("room")
        .with_capacity_dimension("seats", 20);
    let large = Resource::new(ResourceId(2), "Large", 1)
        .with_type("room")
        .with_capacity_dimension("seats", 30);
    let unsized_room = Resource::new(ResourceId(3), "Unsized", 1).with_type("room");
    let activity = Activity::new(ActivityId(1), "lesson", TimeWindow::new(0, 1), 1)
        .with_requirement(
            ResourceRequirement::matching("room", 1).with_minimum_capacity_in("seats", 25),
        );

    let solution = compile(&SchedulingProblem::new(
        vec![small, large, unsized_room],
        vec![],
        vec![activity],
    ))
    .unwrap()
    .solve()
    .solution
    .unwrap();

    assert_eq!(solution.assignments[0].resources, vec![ResourceId(2)]);
}

#[test]
fn participant_pool_chooses_a_non_conflicting_participant() {
    let first_teacher = Participant::new(ParticipantId(1), "Müller");
    let second_teacher = Participant::new(ParticipantId(2), "Schmidt");
    let fixed = Activity::new(ActivityId(1), "fixed", TimeWindow::new(0, 1), 1)
        .with_participant(first_teacher.id());
    let flexible = Activity::new(ActivityId(2), "flexible", TimeWindow::new(0, 1), 1)
        .with_participant_requirement(ParticipantRequirement::from_pool(ParticipantPoolId(1)));
    let problem = SchedulingProblem::new(
        vec![],
        vec![first_teacher, second_teacher],
        vec![fixed, flexible],
    )
    .with_participant_pool(ParticipantPool::new(
        ParticipantPoolId(1),
        "math teachers",
        [ParticipantId(1), ParticipantId(2)],
    ));

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let assignment = solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(2))
        .unwrap();
    assert_eq!(assignment.participants, vec![ParticipantId(2)]);
}

#[test]
fn named_resource_pool_limits_the_candidate_set() {
    let first = Resource::new(ResourceId(1), "Pool member", 1);
    let second = Resource::new(ResourceId(2), "Outside", 1);
    let activity = Activity::new(ActivityId(1), "pooled", TimeWindow::new(0, 1), 1)
        .with_requirement(ResourceRequirement::from_pool(ResourcePoolId(1), 1));
    let problem =
        SchedulingProblem::new(vec![first, second], vec![], vec![activity]).with_resource_pool(
            ResourcePool::new(ResourcePoolId(1), "preferred rooms", [ResourceId(1)]),
        );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(solution.assignments[0].resources, vec![ResourceId(1)]);
}

#[test]
fn hierarchical_and_overlapping_group_memberships_block_double_booking() {
    let learner = Participant::new(ParticipantId(1), "Learner");
    let parent = ParticipantGroup::new(ParticipantGroupId(1), "Year");
    let subgroup = ParticipantGroup::new(ParticipantGroupId(2), "Lab group");
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 1), 1)
        .with_participant_group(parent.id);
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 1), 1)
        .with_participant(learner.id());
    let problem = SchedulingProblem::new(vec![], vec![learner], vec![first, second])
        .with_participant_group(parent)
        .with_participant_group(subgroup)
        .with_group_membership(GroupMembership::subgroup(
            ParticipantGroupId(1),
            ParticipantGroupId(2),
        ))
        .with_group_membership(GroupMembership::participant(
            ParticipantGroupId(2),
            ParticipantId(1),
        ));

    assert_eq!(
        compile(&problem).unwrap().solve().status,
        SolveStatus::Infeasible
    );
}

#[test]
fn periodic_calendar_handles_cycles_and_absolute_exceptions() {
    let template = ScheduleTemplate::new(10)
        .with_day(DayTemplate::new(0).with_slot(SlotTemplate::new("first", 1, 1)))
        .with_unavailable_range(1, 1);
    let activity = Activity::new(ActivityId(1), "A week or B week", TimeWindow::new(0, 20), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![activity]).with_calendar(
        AcademicPeriod {
            window: TimeWindow::new(0, 20),
        },
        template,
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(solution.assignments[0].window.start, 11);
}

#[test]
fn break_template_blocks_activities_that_would_overlap_it() {
    // "first" (offset 0, duration 1) overlaps the 0..2 break; "second"
    // (offset 2, duration 1) starts right after it, so only offset 2 remains.
    let template = ScheduleTemplate::new(10).with_day(
        DayTemplate::new(0)
            .with_slot(SlotTemplate::new("first", 0, 1))
            .with_slot(SlotTemplate::new("second", 2, 1))
            .with_break(BreakTemplate {
                name: "Break".to_string(),
                window: TimeWindow::new(0, 2),
            }),
    );
    let activity = Activity::new(ActivityId(1), "after the break", TimeWindow::new(0, 4), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![activity]).with_calendar(
        AcademicPeriod {
            window: TimeWindow::new(0, 4),
        },
        template,
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(solution.assignments[0].window.start, 2);
}

#[test]
fn resource_unavailable_range_blocks_the_early_slot() {
    // AllowedTime via a fixed (exact) resource requirement: the gym is unavailable
    // 0..=3, so the earliest usable start is 4, not the naive earliest, 0.
    let gym = Resource::new(ResourceId(1), "Gym", 1).with_unavailable_range(0, 3);
    let activity = Activity::new(ActivityId(1), "Sport", TimeWindow::new(0, 10), 1)
        .with_requirement(ResourceRequirement::new(ResourceId(1), 1));
    let problem = SchedulingProblem::new(vec![gym], vec![], vec![activity]);

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(solution.assignments[0].window.start, 4);
}

#[test]
fn participant_availability_makes_the_solver_pick_the_other_candidate() {
    // Availability via a flexible participant requirement: the only feasible slot
    // (start 0) is unavailable for Krüger, so the solver must pick Bauer instead —
    // proving the calendar restriction is applied per-candidate, not globally.
    let unavailable = Participant::new(ParticipantId(1), "Krüger").with_unavailable_range(0, 0);
    let available = Participant::new(ParticipantId(2), "Bauer");
    let activity = Activity::new(ActivityId(1), "Maths", TimeWindow::new(0, 1), 1)
        .with_participant_requirement(
            ParticipantRequirement::matching()
                .with_candidate(ParticipantId(1))
                .with_candidate(ParticipantId(2)),
        );
    let problem = SchedulingProblem::new(vec![], vec![unavailable, available], vec![activity]);

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(solution.assignments[0].participants, vec![ParticipantId(2)]);
}

#[test]
fn same_start_relation_forces_two_unrelated_activities_to_align() {
    // Activity 1 is pinned to start 3; activity 2 is otherwise free (and would
    // naturally start at 0). SameStart must drag it to 3 instead.
    let pinned = Activity::new(ActivityId(1), "pinned", TimeWindow::new(3, 4), 1);
    let free = Activity::new(ActivityId(2), "free", TimeWindow::new(0, 5), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![pinned, free]).with_relation(
        ActivityRelationConstraint::new(ActivityId(1), ActivityId(2), ActivityRelation::SameStart),
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let free_start = solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(2))
        .unwrap()
        .window
        .start;
    assert_eq!(free_start, 3);
}

#[test]
fn consecutive_relation_starts_the_second_activity_exactly_when_the_first_ends() {
    let first = Activity::new(ActivityId(1), "theory", TimeWindow::new(0, 2), 2);
    let second = Activity::new(ActivityId(2), "lab", TimeWindow::new(0, 10), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![first, second]).with_relation(
        ActivityRelationConstraint::new(
            ActivityId(1),
            ActivityId(2),
            ActivityRelation::Consecutive,
        ),
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let second_start = solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(2))
        .unwrap()
        .window
        .start;
    assert_eq!(second_start, 2);
}

#[test]
fn precedence_relation_enforces_a_minimum_gap() {
    let first = Activity::new(ActivityId(1), "theory", TimeWindow::new(0, 1), 1);
    let second = Activity::new(ActivityId(2), "lab", TimeWindow::new(0, 10), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![first, second]).with_relation(
        ActivityRelationConstraint::new(
            ActivityId(1),
            ActivityId(2),
            ActivityRelation::Precedence { min_gap: 3 },
        ),
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let second_start = solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(2))
        .unwrap()
        .window
        .start;
    assert_eq!(second_start, 4);
}

#[test]
fn no_overlap_relation_keeps_two_unrelated_activities_apart() {
    // Neither activity shares a resource or participant, so nothing else would
    // stop them from occupying the same slot; only the relation does.
    let first = Activity::new(ActivityId(1), "assembly", TimeWindow::new(0, 2), 2);
    let second = Activity::new(ActivityId(2), "free period", TimeWindow::new(0, 10), 2);
    let problem = SchedulingProblem::new(vec![], vec![], vec![first, second]).with_relation(
        ActivityRelationConstraint::new(ActivityId(1), ActivityId(2), ActivityRelation::NoOverlap),
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let second_start = solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(2))
        .unwrap()
        .window
        .start;
    assert_eq!(second_start, 2);
}

#[test]
fn tiered_scores_drive_solving_and_explain_move_deltas() {
    let activity = Activity::new(ActivityId(1), "math", TimeWindow::new(0, 2), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![activity])
        .with_score_rule(ScoreRule::prefer_window(
            "important morning",
            ScoreLevel::Strong,
            ActivityId(1),
            TimeWindow::new(0, 1),
            1,
        ))
        .with_score_rule(ScoreRule::prefer_window(
            "nice afternoon",
            ScoreLevel::Medium,
            ActivityId(1),
            TimeWindow::new(1, 2),
            1_000,
        ));
    let compiled = compile(&problem).unwrap();
    let solution = compiled.solve().solution.unwrap();

    assert_eq!(solution.assignments[0].window.start, 0);
    assert_eq!(solution.score_components.len(), 2);
    let moved = compiled.evaluate_move(&solution, ActivityId(1), TimeWindow::new(1, 2));
    assert!(moved.is_feasible);
    assert_eq!(moved.score_delta.strong, -1);
    assert_eq!(moved.score_delta.medium, 1_000);
    assert_eq!(compiled.suggest(&solution, TimeWindow::new(1, 2)).len(), 1);

    let mut changed = solution.clone();
    changed.assignments[0].window = TimeWindow::new(1, 2);
    assert!(matches!(
        compare(&solution, &changed).changes.as_slice(),
        [AssignmentChange::Changed { .. }]
    ));
}

#[test]
fn analyze_counts_participants_the_solver_still_chooses() {
    let exact = |id| {
        Activity::new(ActivityId(id), "exact", TimeWindow::new(0, 4), 1)
            .with_participant_requirement(ParticipantRequirement::new(ParticipantId(1)))
    };
    let chosen = Activity::new(ActivityId(3), "chosen", TimeWindow::new(0, 4), 2)
        .with_participant_requirement(
            ParticipantRequirement::matching()
                .with_candidate(ParticipantId(2))
                .with_candidate(ParticipantId(3)),
        );
    let problem = SchedulingProblem::new(
        vec![],
        vec![
            Participant::new(ParticipantId(1), "fixed"),
            Participant::new(ParticipantId(2), "candidate a"),
            Participant::new(ParticipantId(3), "candidate b"),
        ],
        vec![exact(1), exact(2), chosen],
    );
    let analysis = compile(&problem).unwrap().analyze();
    let required = |id| {
        analysis
            .bottlenecks
            .iter()
            .find(|bottleneck| {
                bottleneck.entity == schedulr::EntityRef::Participant(ParticipantId(id))
            })
            .map(|bottleneck| bottleneck.required)
    };

    assert_eq!(required(1), Some(2));
    assert_eq!(required(2), Some(1));
    assert_eq!(required(3), Some(1));
}

/// Spreading demand over candidates must not round each share up: four one-slot activities that
/// may use any of four rooms fill a quarter of the rooms' time, not all of it.
#[test]
fn analyze_spreads_demand_over_candidates_without_rounding_up() {
    let rooms = (1..=4)
        .map(|id| Resource::new(ResourceId(id), format!("room {id}"), 1).with_type("room"))
        .collect();
    let teachers = (1..=4)
        .map(|id| Participant::new(ParticipantId(id), format!("teacher {id}")))
        .collect();
    let activities = (1..=4)
        .map(|id| {
            let teacher = (1..=4).fold(ParticipantRequirement::matching(), |requirement, id| {
                requirement.with_candidate(ParticipantId(id))
            });
            Activity::new(ActivityId(id), "lesson", TimeWindow::new(0, 4), 1)
                .with_requirement(ResourceRequirement::matching("room", 1))
                .with_participant_requirement(teacher)
        })
        .collect();
    let analysis = compile(&SchedulingProblem::new(rooms, teachers, activities))
        .unwrap()
        .analyze();

    for bottleneck in &analysis.bottlenecks {
        assert_eq!(bottleneck.required, 1, "{}", bottleneck.name);
        assert!(
            (bottleneck.utilization - 0.25).abs() < 1e-9,
            "{}: {}",
            bottleneck.name,
            bottleneck.utilization
        );
    }
    assert!((analysis.feasibility_percent - 75.0).abs() < 1e-9);
}

#[test]
fn feasibility_is_the_headroom_of_the_busiest_bottleneck() {
    // One participant, `demand` one-slot activities in a horizon of 10: empty, 90 %, full and
    // overbooked.
    let analyze = |demand: u64, horizon: i64| {
        let person = Participant::new(ParticipantId(1), "Person");
        let activities = (0..demand)
            .map(|id| {
                Activity::new(ActivityId(id + 1), "a", TimeWindow::new(0, horizon), 1)
                    .with_participant_requirement(
                        ParticipantRequirement::matching().with_candidate(person.id()),
                    )
            })
            .collect();
        compile(&SchedulingProblem::new(vec![], vec![person], activities))
            .unwrap()
            .analyze()
    };
    assert_eq!(analyze(0, 10).feasibility_percent, 100.0);
    assert!((analyze(9, 10).feasibility_percent - 10.0).abs() < 1e-9);
    assert_eq!(analyze(10, 10).feasibility_percent, 0.0);
    assert_eq!(analyze(12, 10).feasibility_percent, 0.0);
}

#[test]
fn analyze_runs_without_solving_and_repair_minimizes_changes() {
    let old_room = Resource::new(ResourceId(1), "Shared room", 2);
    let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 2), 1)
        .with_requirement(ResourceRequirement::new(old_room.id(), 1));
    let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 2), 1)
        .with_requirement(ResourceRequirement::new(old_room.id(), 1));
    let activities = vec![first, second];
    let old = compile(&SchedulingProblem::new(
        vec![old_room],
        vec![],
        activities.clone(),
    ))
    .unwrap();
    let baseline = old.solve().solution.unwrap();
    let current = compile(&SchedulingProblem::new(
        vec![Resource::new(ResourceId(1), "Shared room", 1)],
        vec![],
        activities,
    ))
    .unwrap();

    assert!(!current.analyze().bottlenecks.is_empty());
    let repaired = current
        .repair(
            &baseline,
            &RepairOptions {
                time_limit: Duration::from_millis(100),
                destroy_fraction: 0.9,
                ..RepairOptions::default()
            },
        )
        .solution
        .unwrap();
    assert_eq!(compare(&baseline, &repaired).changes.len(), 1);
}

fn start_of(solution: &Solution, activity: ActivityId) -> i64 {
    solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == activity)
        .expect("assignment for activity")
        .window
        .start
}

#[test]
fn fixed_offset_relation_places_second_exactly_offset_after_first() {
    // Activity 1 is pinned to start 3; activity 2 is otherwise free (and would naturally start at
    // 0). FixedOffset { offset: 5 } must place activity 2 at `3 + 5 = 8` — second = first + offset.
    let first = Activity::new(ActivityId(1), "anchor", TimeWindow::new(3, 4), 1);
    let second = Activity::new(ActivityId(2), "lagged", TimeWindow::new(0, 12), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![first, second]).with_relation(
        ActivityRelationConstraint::new(
            ActivityId(1),
            ActivityId(2),
            ActivityRelation::FixedOffset { offset: 5 },
        ),
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(start_of(&solution, ActivityId(2)), 8);
}

#[test]
fn fixed_offset_relation_accepts_a_negative_offset() {
    // `add_equal` supports both signs, so a negative offset must place `second` before `first`:
    // activity 1 pinned to 5, offset -2 gives activity 2 a start of 3.
    let first = Activity::new(ActivityId(1), "anchor", TimeWindow::new(5, 6), 1);
    let second = Activity::new(ActivityId(2), "earlier", TimeWindow::new(0, 10), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![first, second]).with_relation(
        ActivityRelationConstraint::new(
            ActivityId(1),
            ActivityId(2),
            ActivityRelation::FixedOffset { offset: -2 },
        ),
    );

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(start_of(&solution, ActivityId(2)), 3);
}

#[test]
fn fixed_offset_zero_behaves_exactly_like_same_start() {
    let build = |relation: ActivityRelation| {
        let pinned = Activity::new(ActivityId(1), "pinned", TimeWindow::new(3, 4), 1);
        let free = Activity::new(ActivityId(2), "free", TimeWindow::new(0, 5), 1);
        let problem = SchedulingProblem::new(vec![], vec![], vec![pinned, free]).with_relation(
            ActivityRelationConstraint::new(ActivityId(1), ActivityId(2), relation),
        );
        compile(&problem).unwrap().solve().solution.unwrap()
    };

    let via_offset = build(ActivityRelation::FixedOffset { offset: 0 });
    let via_same_start = build(ActivityRelation::SameStart);

    assert_eq!(start_of(&via_offset, ActivityId(2)), 3);
    assert_eq!(
        start_of(&via_offset, ActivityId(2)),
        start_of(&via_same_start, ActivityId(2))
    );
}

#[test]
fn violated_fixed_offset_is_infeasible() {
    // Both windows force a start of 0, but the relation demands `second = first + 3`.
    let first = Activity::new(ActivityId(1), "anchor", TimeWindow::new(0, 1), 1);
    let second = Activity::new(ActivityId(2), "lagged", TimeWindow::new(0, 1), 1);
    let problem = SchedulingProblem::new(vec![], vec![], vec![first, second]).with_relation(
        ActivityRelationConstraint::new(
            ActivityId(1),
            ActivityId(2),
            ActivityRelation::FixedOffset { offset: 3 },
        ),
    );

    let result = compile(&problem).unwrap().solve();
    assert_eq!(result.status, SolveStatus::Infeasible);
    assert!(result.solution.is_none());
}

#[test]
fn fixed_offset_combined_with_capacity_limit_is_feasible_only_when_apart() {
    let room = Resource::new(ResourceId(1), "Room", 1);
    let build = |offset: i64| {
        let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 5), 1)
            .with_requirement(ResourceRequirement::new(room.id(), 1));
        let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 5), 1)
            .with_requirement(ResourceRequirement::new(room.id(), 1));
        let problem = SchedulingProblem::new(vec![room.clone()], vec![], vec![first, second])
            .with_relation(ActivityRelationConstraint::new(
                ActivityId(1),
                ActivityId(2),
                ActivityRelation::FixedOffset { offset },
            ));
        compile(&problem).unwrap().solve()
    };

    // Offset 0 forces both one-unit activities onto the same start: the capacity-1 room rejects it.
    assert_eq!(build(0).status, SolveStatus::Infeasible);
    // Offset 1 lifts the second one time unit apart, so the single room can hold both.
    assert_eq!(build(1).status, SolveStatus::Feasible);
}

#[test]
fn recurring_activity_expands_instances_at_k_times_step() {
    // The template is only a blueprint: three instances named by the caller, each with the
    // template's duration and a window shifted by `k * step`.
    let template = Activity::new(ActivityId(99), "slot", TimeWindow::new(0, 2), 2);
    let recurrence = Recurrence {
        step: 4,
        instances: vec![
            (0, ActivityId(10)),
            (1, ActivityId(11)),
            (2, ActivityId(12)),
        ],
    };
    let problem = SchedulingProblem::new(vec![], vec![], vec![])
        .with_recurring_activity(template, recurrence);

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    assert_eq!(solution.assignments.len(), 3);
    for (k, id) in [
        (0_i64, ActivityId(10)),
        (1, ActivityId(11)),
        (2, ActivityId(12)),
    ] {
        let window = solution
            .assignments
            .iter()
            .find(|assignment| assignment.activity == id)
            .unwrap()
            .window;
        assert_eq!(window.start, k * 4);
        assert_eq!(
            window.end - window.start,
            2,
            "instance {k} keeps the duration"
        );
    }
    // The template id itself is not part of the problem.
    assert!(
        !solution
            .assignments
            .iter()
            .any(|assignment| assignment.activity == ActivityId(99))
    );
}

#[test]
fn recurring_activity_instance_index_controls_the_shift_not_the_vector_position() {
    // The `u32` is the instance index k, not the position in the vector: unordered and
    // non-contiguous indices must still be laid out at exactly `(k_j - k_i) * step` apart, even
    // though the wide template window would let the solver place them freely.
    let template = Activity::new(ActivityId(99), "slot", TimeWindow::new(0, 20), 1);
    let recurrence = Recurrence {
        step: 5,
        instances: vec![
            (0, ActivityId(10)),
            (5, ActivityId(15)),
            (2, ActivityId(12)),
        ],
    };
    let problem = SchedulingProblem::new(vec![], vec![], vec![])
        .with_recurring_activity(template, recurrence);

    let solution = compile(&problem).unwrap().solve().solution.unwrap();
    let anchor = start_of(&solution, ActivityId(10));
    assert_eq!(start_of(&solution, ActivityId(12)) - anchor, 10);
    assert_eq!(start_of(&solution, ActivityId(15)) - anchor, 25);
    assert_eq!(
        start_of(&solution, ActivityId(15)) - start_of(&solution, ActivityId(12)),
        15
    );
}

#[test]
fn recurring_activities_of_different_templates_only_compete_on_overlapping_windows() {
    let room = Resource::new(ResourceId(1), "Room", 1);
    let template = |id: ActivityId, window: TimeWindow| {
        Activity::new(id, "slot", window, 2)
            .with_requirement(ResourceRequirement::new(room.id(), 1))
    };
    let build = |second_window: TimeWindow| {
        compile(
            &SchedulingProblem::new(vec![room.clone()], vec![], vec![])
                .with_recurring_activity(
                    template(ActivityId(1), TimeWindow::new(0, 2)),
                    Recurrence {
                        step: 0,
                        instances: vec![(0, ActivityId(11))],
                    },
                )
                .with_recurring_activity(
                    template(ActivityId(2), second_window),
                    Recurrence {
                        step: 0,
                        instances: vec![(0, ActivityId(12))],
                    },
                ),
        )
        .unwrap()
        .solve()
    };

    // Disjoint windows: the two instances never touch the same time unit, so one room is enough.
    assert_eq!(build(TimeWindow::new(2, 4)).status, SolveStatus::Feasible);
    // Overlapping windows: both instances need the same single-unit slot, so it is infeasible.
    assert_eq!(build(TimeWindow::new(0, 2)).status, SolveStatus::Infeasible);
}
