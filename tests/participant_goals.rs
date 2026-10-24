//! Participant costs and load limits (timbra plan/70): what choosing a candidate participant
//! costs, and what carrying too much costs.

use schedulr::{
    Activity, ActivityId, EntityRef, LoadLimitGoal, Participant, ParticipantCostGoal,
    ParticipantId, ParticipantRequirement, SchedulingProblem, ScoreLevel, Solution, TimeWindow,
    compile,
};

const A: ParticipantId = ParticipantId(1);
const B: ParticipantId = ParticipantId(2);

fn people() -> Vec<Participant> {
    vec![Participant::new(A, "A"), Participant::new(B, "B")]
}

/// A one-slot activity in `window` whose participant is A or B.
fn either(id: u64, window: TimeWindow) -> Activity {
    Activity::new(ActivityId(id), format!("a{id}"), window, 1).with_participant_requirement(
        ParticipantRequirement::matching()
            .with_candidate(A)
            .with_candidate(B),
    )
}

fn goal(
    activities: &[u64],
    costs: Vec<(ParticipantId, i64)>,
    default_cost: i64,
) -> ParticipantCostGoal {
    ParticipantCostGoal {
        category: "choice".to_string(),
        level: ScoreLevel::Medium,
        weight: 3,
        activities: activities.iter().copied().map(ActivityId).collect(),
        costs,
        default_cost,
    }
}

fn solve(problem: SchedulingProblem) -> Solution {
    compile(&problem)
        .expect("compiles")
        .solve()
        .solution
        .expect("solves")
}

fn participants_of(solution: &Solution, id: u64) -> Vec<ParticipantId> {
    solution
        .assignments
        .iter()
        .find(|assignment| assignment.activity == ActivityId(id))
        .expect("placed")
        .participants
        .clone()
}

/// "Keep the one from last time": A costs nothing, everyone else the default — A is chosen.
#[test]
fn the_cheaper_participant_wins() {
    let solution = solve(
        SchedulingProblem::new(vec![], people(), vec![either(1, TimeWindow::new(0, 2))])
            .with_participant_cost_goal(goal(&[1], vec![(A, 0)], 1)),
    );
    assert_eq!(participants_of(&solution, 1), vec![A]);
    assert_eq!(solution.score.medium, 0);
}

/// The cost is a preference, not a rule: with A busy at the only possible time, B takes the
/// activity and the cost shows in the score — weight times the default cost.
#[test]
fn the_expensive_participant_is_taken_when_the_cheap_one_cannot() {
    let busy = Activity::new(ActivityId(2), "busy", TimeWindow::new(0, 1), 1).with_participant(A);
    let solution = solve(
        SchedulingProblem::new(
            vec![],
            people(),
            vec![either(1, TimeWindow::new(0, 1)), busy],
        )
        .with_participant_conflict_policy(schedulr::ParticipantConflictPolicy::Blocking)
        .with_participant_cost_goal(goal(&[1], vec![(A, 0)], 1)),
    );
    assert_eq!(participants_of(&solution, 1), vec![B]);
    assert_eq!(solution.score.medium, -3);
}

/// A fixed participant is not a choice: an activity without a candidate requirement costs nothing,
/// even if its participant is not listed.
#[test]
fn fixed_participants_cost_nothing() {
    let fixed = Activity::new(ActivityId(1), "fixed", TimeWindow::new(0, 2), 1).with_participant(B);
    let solution = solve(
        SchedulingProblem::new(vec![], people(), vec![fixed]).with_participant_cost_goal(goal(
            &[1],
            vec![(A, 0)],
            1,
        )),
    );
    assert_eq!(solution.score.medium, 0);
}

/// A load limit: A may carry one unit. A is cheaper for both activities, so without the limit A
/// takes both; with it, the second goes to B — the limit outweighs B's cost.
#[test]
fn a_load_limit_moves_work_to_someone_else() {
    let problem = || {
        SchedulingProblem::new(
            vec![],
            people(),
            vec![
                either(1, TimeWindow::new(0, 2)),
                either(2, TimeWindow::new(0, 2)),
            ],
        )
        .with_participant_conflict_policy(schedulr::ParticipantConflictPolicy::Blocking)
        .with_participant_cost_goal(goal(&[1, 2], vec![(A, 0)], 1))
    };
    let unlimited = solve(problem());
    assert_eq!(participants_of(&unlimited, 1), vec![A]);
    assert_eq!(participants_of(&unlimited, 2), vec![A]);

    let limited = solve(problem().with_load_limit_goal(LoadLimitGoal {
        category: "load".to_string(),
        level: ScoreLevel::Medium,
        weight: 10,
        entity: EntityRef::Participant(A),
        limit: 1,
    }));
    let mut chosen = vec![participants_of(&limited, 1), participants_of(&limited, 2)];
    chosen.sort();
    assert_eq!(chosen, vec![vec![A], vec![B]]);
    assert_eq!(limited.score.medium, -3);
}
