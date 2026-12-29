//! Tight schedules in which groups of activities share a start, drawn from a known solution: every
//! team of four people has the same busy slots, some of its activities are tied across the team,
//! every activity has a host, and some need a scarce resource.
//!
//! A search that changes one activity at a time gets nowhere here: a tied activity can only leave
//! together with the others, and only if those in the way go somewhere else as well.

use schedulr::{
    Activity, ActivityId, ActivityRelation, ActivityRelationConstraint, Assignment, Participant,
    ParticipantId, RepairOptions, Resource, ResourceId, ResourceRequirement, SchedulingProblem,
    ScoreLevel, ScoreRule, ScoreRuleKind, Solution, SolveOptions, TimeWindow, compile,
};
use std::collections::BTreeMap;
use std::time::Duration;

const SLOTS: i64 = 40;
const PEOPLE: u64 = 4;

struct Shape {
    teams: u64,
    hosts: u64,
    /// How many of the 40 slots every person is busy in, and in how many of them the team is tied.
    busy: usize,
    tied: usize,
    /// In how many slots a scarce resource is needed, and by how many activities each time.
    scarce: usize,
    parallel: usize,
}

/// A small deterministic generator, so that the instance is the same in every run.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % bound as u64) as usize
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for index in (1..items.len()).rev() {
            let other = self.below(index + 1);
            items.swap(index, other);
        }
    }
}

/// The problem and the solution it was drawn from. There are two scarce resources; `closed` closes
/// the second one.
fn drawn(shape: &Shape, closed: bool) -> (SchedulingProblem, Solution) {
    let mut rng = Lcg(11);
    let mut hosts: Vec<Vec<u64>> = (0..SLOTS)
        .map(|_| {
            let mut hosts: Vec<u64> = (0..shape.hosts).collect();
            rng.shuffle(&mut hosts);
            hosts
        })
        .collect();
    // (team, person, index, slot, host)
    let mut plan: Vec<(u64, u64, usize, i64, u64)> = Vec::new();
    for team in 0..shape.teams {
        let mut slots: Vec<i64> = (0..SLOTS).collect();
        rng.shuffle(&mut slots);
        for person in 0..PEOPLE {
            for (index, &slot) in slots.iter().take(shape.busy).enumerate() {
                let host = hosts[slot as usize].pop().expect("enough hosts");
                plan.push((team, person, index, slot, host));
            }
        }
    }
    let mut order: Vec<usize> = (0..plan.len()).collect();
    rng.shuffle(&mut order);
    // At most one per team and slot: a tied group that needs both could not do with one.
    let mut used: BTreeMap<i64, Vec<u64>> = BTreeMap::new();
    let mut scarce: BTreeMap<usize, ResourceId> = BTreeMap::new();
    for at in order {
        let (team, _, _, slot, _) = plan[at];
        if !used.contains_key(&slot) && used.len() == shape.scarce {
            continue;
        }
        let teams = used.entry(slot).or_default();
        if teams.len() < shape.parallel && !teams.contains(&team) {
            teams.push(team);
            scarce.insert(at, ResourceId(teams.len() as u64));
        }
    }

    let mut activities = Vec::new();
    let mut assignments = Vec::new();
    let mut relations = Vec::new();
    for (at, &(team, person, index, slot, host)) in plan.iter().enumerate() {
        let id = ActivityId(at as u64 + 1);
        let mut activity = Activity::new(id, format!("a{at}"), TimeWindow::new(0, SLOTS), 1)
            .with_participant(ParticipantId(team * PEOPLE + person + 1))
            .with_participant(ParticipantId(1000 + host));
        let mut assignment = Assignment::new(id, TimeWindow::new(slot, slot + 1));
        if let Some(&resource) = scarce.get(&at) {
            activity = activity.with_requirement(ResourceRequirement::matching("scarce", 1));
            assignment = assignment.with_resource(resource);
        }
        activities.push(activity);
        assignments.push(assignment);
        if index < shape.tied && person > 0 {
            relations.push(ActivityRelationConstraint::new(
                ActivityId(id.0 - person * shape.busy as u64),
                id,
                ActivityRelation::SameStart,
            ));
        }
    }
    let participants = (1..=shape.teams * PEOPLE)
        .chain(1000..1000 + shape.hosts)
        .map(|id| Participant::new(ParticipantId(id), format!("p{id}")))
        .collect();
    let resources = (1..=2)
        .map(|id| {
            let resource = Resource::new(ResourceId(id), format!("r{id}"), 1).with_type("scarce");
            if closed && id == 2 {
                resource.with_blocked_window(TimeWindow::new(0, SLOTS))
            } else {
                resource
            }
        })
        .collect();
    let problem = relations.into_iter().fold(
        SchedulingProblem::new(resources, participants, activities),
        SchedulingProblem::with_relation,
    );
    let solution = Solution {
        assignments,
        score: Default::default(),
        score_components: Vec::new(),
    };
    assert!(closed || compile(&problem).unwrap().check(&solution).is_feasible);
    (problem, solution)
}

fn starts(solution: &Solution) -> BTreeMap<ActivityId, i64> {
    solution
        .assignments
        .iter()
        .map(|assignment| (assignment.activity, assignment.window.start))
        .collect()
}

#[test]
fn a_tight_problem_with_tied_groups_and_a_scarce_resource_is_solved() {
    let shape = Shape {
        teams: 8,
        hosts: 34,
        busy: 37,
        tied: 20,
        scarce: 36,
        parallel: 1,
    };
    let (problem, _) = drawn(&shape, true);
    let compiled = compile(&problem).expect("compiles");
    let result = compiled.solve_with(&SolveOptions {
        time_limit: Some(Duration::from_secs(10)),
        ..SolveOptions::default()
    });
    let left = result
        .best_effort
        .as_ref()
        .map(|reached| compiled.check(reached).hard_violations.len());
    let solution = result
        .solution
        .unwrap_or_else(|| panic!("no schedule; conflicts left: {left:?}"));
    assert!(compiled.check(&solution).is_feasible);
}

#[test]
fn a_repair_among_tied_groups_stays_close_to_the_baseline() {
    let shape = Shape {
        teams: 8,
        hosts: 36,
        busy: 35,
        tied: 12,
        scarce: 18,
        parallel: 2,
    };
    let (problem, baseline) = drawn(&shape, true);
    let compiled = compile(&problem).expect("compiles");
    let solution = compiled
        .repair(
            &baseline,
            &RepairOptions {
                time_limit: Duration::from_secs(5),
                ..RepairOptions::default()
            },
        )
        .solution
        .expect("one resource is enough");
    assert!(compiled.check(&solution).is_feasible);
    let after = starts(&solution);
    let moved = starts(&baseline)
        .iter()
        .filter(|(activity, start)| after[activity] != **start)
        .count();
    println!("{} displaced, {moved} moved", shape.scarce);
    // Measured: 46 to 56 of 1120.
    assert!(moved <= 120, "{moved} moved for {} displaced", shape.scarce);
}

#[test]
fn tied_groups_move_to_where_they_are_wanted() {
    // Everything is tied, and wanted in the quarter of the slots where the known solution has it.
    let shape = Shape {
        teams: 2,
        hosts: 16,
        busy: 26,
        tied: 26,
        scarce: 0,
        parallel: 0,
    };
    let (problem, wanted) = drawn(&shape, false);
    let quarter = |start: i64| {
        let from = start / 10 * 10;
        TimeWindow::new(from, from + 10)
    };
    let problem = wanted
        .assignments
        .iter()
        .fold(problem, |problem, assignment| {
            problem.with_score_rule(ScoreRule {
                category: "wanted".to_string(),
                level: ScoreLevel::Medium,
                activity: assignment.activity,
                weight: 1,
                kind: ScoreRuleKind::PreferWindow(quarter(assignment.window.start)),
            })
        });
    let compiled = compile(&problem).expect("compiles");
    let solution = compiled
        .solve_with(&SolveOptions {
            time_limit: Some(Duration::from_secs(5)),
            ..SolveOptions::default()
        })
        .solution
        .expect("solvable");
    assert!(compiled.check(&solution).is_feasible);
    let after = starts(&solution);
    let missed = starts(&wanted)
        .iter()
        .filter(|(activity, start)| quarter(after[activity]) != quarter(**start))
        .count();
    println!("{missed} of {} missed", wanted.assignments.len());
    // A schedule that ignores the wishes misses three quarters, 156 of 208; measured: 48 to 52.
    assert!(missed <= 104, "{missed} missed");
}
