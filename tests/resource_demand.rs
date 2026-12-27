//! What an activity demands of a resource it names itself: all of its requirements together, and
//! never more than the resource has.

use schedulr::{
    Activity, ActivityId, Resource, ResourceId, ResourceRequirement, SchedulingProblem,
    SolveStatus, TimeWindow, compile,
};

fn compile_errors(resource: Resource, requirements: Vec<ResourceRequirement>) -> Vec<String> {
    let activity = requirements.into_iter().fold(
        Activity::new(ActivityId(1), "activity", TimeWindow::new(0, 1), 1),
        Activity::with_requirement,
    );
    match compile(&SchedulingProblem::new(
        vec![resource],
        vec![],
        vec![activity],
    )) {
        Ok(_) => Vec::new(),
        Err(error) => error.messages().to_vec(),
    }
}

/// Two exact requirements of one unit each plus a flexible one of two make four units on a
/// capacity of three. Only the first exact requirement used to be counted.
#[test]
fn all_exact_requirements_count_next_to_a_flexible_one() {
    let solve = |capacity: u32| {
        let twice = Activity::new(ActivityId(1), "twice", TimeWindow::new(0, 1), 1)
            .with_requirement(ResourceRequirement::new(ResourceId(1), 1))
            .with_requirement(ResourceRequirement::new(ResourceId(1), 1));
        let flexible = Activity::new(ActivityId(2), "flexible", TimeWindow::new(0, 1), 1)
            .with_requirement(ResourceRequirement::matching("resource", 2));
        compile(&SchedulingProblem::new(
            vec![Resource::new(ResourceId(1), "machine", capacity)],
            vec![],
            vec![twice, flexible],
        ))
        .unwrap()
        .solve()
        .status
    };
    assert_eq!(solve(3), SolveStatus::Infeasible);
    assert_eq!(solve(4), SolveStatus::Feasible);
}

#[test]
fn more_units_than_the_capacity_are_a_compile_error() {
    for capacity in [1, 5] {
        let errors = compile_errors(
            Resource::new(ResourceId(1), "room", capacity),
            vec![ResourceRequirement::new(ResourceId(1), 20)],
        );
        assert_eq!(
            errors,
            vec![format!(
                "activity a1 requires 20 units of resource r1, which has {capacity}"
            )]
        );
    }
    let together = compile_errors(
        Resource::new(ResourceId(1), "room", 1),
        vec![
            ResourceRequirement::new(ResourceId(1), 1),
            ResourceRequirement::new(ResourceId(1), 1),
        ],
    );
    assert_eq!(together.len(), 1, "{together:?}");
}

/// A named dimension is a size the resource must have; it does not use up parallel units.
#[test]
fn a_dimension_requirement_checks_the_size_of_the_resource() {
    let seats = || {
        vec![ResourceRequirement::for_dimension(
            ResourceId(1),
            "seats",
            20,
        )]
    };
    let room = || Resource::new(ResourceId(1), "room", 1);

    assert_eq!(
        compile_errors(room().with_capacity_dimension("seats", 1), seats()),
        vec!["activity a1 requires 20 seats of resource r1, which has 1"]
    );
    assert_eq!(compile_errors(room(), seats()).len(), 1);
    assert!(compile_errors(room().with_capacity_dimension("seats", 20), seats()).is_empty());
}
