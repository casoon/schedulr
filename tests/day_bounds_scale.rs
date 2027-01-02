//! How large a problem with hard day bounds is still solved: nobody may have a hole in a day, and
//! every day begins in the first or the second unit.
//!
//! The instances are drawn from a known plan, so they are solvable. Every client is occupied most of
//! the time, every activity needs a member of staff who is fixed in advance and may be needed nearly
//! as often, about every tenth activity needs the one shared resource, and a few are tied together.
//! There is little slack anywhere, and moving one activity to a free place nearly always leaves a
//! hole behind.

use schedulr::{
    Activity, ActivityId, ActivityRelation, ActivityRelationConstraint, Assignment, DayBounds,
    DayTemplate, MaximumBucketStarts, Participant, ParticipantId, RepairOptions, Resource,
    ResourceId, ResourceRequirement, ScheduleTemplate, SchedulingProblem, ScoreLevel, ScoreRule,
    SlotTemplate, Solution, SolveOptions, SolveStatus, TimeWindow, compile,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

const DAYS: i64 = 5;
const SHARED: ResourceId = ResourceId(1);

#[derive(Clone, Copy)]
struct Shape {
    clients: u64,
    /// Units per day, and how many weeks the horizon has.
    units: i64,
    weeks: i64,
    /// Fewest and most units a client is occupied in per week.
    occupied: (i64, i64),
    staff: usize,
    /// Units a week a member of staff is needed in at most.
    staff_load: usize,
    ties: usize,
    /// Whether the activities come as courses: a client sees the same staff several times a week, at
    /// most twice a day, courses of two have a day in between, and some clients are escorted by
    /// somebody who comes only while they are there.
    courses: bool,
    /// Whether every day of a client asks for as much as its shortest day in the known plan has.
    filled: bool,
    seed: u64,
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

struct Drawn {
    problem: SchedulingProblem,
    plan: Solution,
}

/// Which units of a week a client is occupied in: every day from its first or second unit on,
/// without a hole.
fn busy(shape: &Shape, rng: &mut Lcg) -> Vec<i64> {
    let (least, most) = shape.occupied;
    let total = least + rng.below((most - least + 1) as usize) as i64;
    let mut days = vec![(0, shape.units); DAYS as usize];
    for _ in total..DAYS * shape.units {
        let day = rng.below(days.len());
        let (from, to) = &mut days[day];
        if *from == 0 && rng.below(3) == 0 {
            *from = 1;
        } else {
            *to -= 1;
        }
    }
    days.iter()
        .enumerate()
        .flat_map(|(day, &(from, to))| (from..to).map(move |unit| day as i64 * shape.units + unit))
        .collect()
}

/// Client, unit of the week and member of staff of everything that takes place in a week; `None`
/// where the draw ran out of staff.
fn draw(shape: &Shape, rng: &mut Lcg) -> Option<Vec<(u64, i64, usize)>> {
    let occupied: Vec<Vec<i64>> = (0..shape.clients).map(|_| busy(shape, rng)).collect();
    let mut load = vec![0; shape.staff];
    let mut plan = Vec::new();
    for unit in 0..DAYS * shape.units {
        let clients =
            (0..shape.clients).filter(|&client| occupied[client as usize].contains(&unit));
        // The first of the staff are asked for more often than the last.
        let mut free: Vec<(usize, usize)> = (0..shape.staff)
            .filter(|&staff| load[staff] < shape.staff_load)
            .map(|staff| (rng.below(100) + 60 * staff / shape.staff, staff))
            .collect();
        free.sort_unstable();
        for client in clients {
            let known = |staff: usize| {
                let units: Vec<i64> = plan
                    .iter()
                    .filter(|&&(other, _, by)| (other, by) == (client, staff))
                    .map(|&(_, unit, _)| unit / shape.units)
                    .collect();
                let today = units.iter().filter(|&&day| day == unit / shape.units);
                (1..5).contains(&units.len()) && today.count() < 2
            };
            let at = free
                .iter()
                .position(|&(_, staff)| shape.courses && known(staff))
                .unwrap_or(0);
            if free.is_empty() {
                return None;
            }
            let (_, staff) = free.remove(at);
            load[staff] += 1;
            plan.push((client, unit, staff));
        }
    }
    Some(plan)
}

/// The problem and the plan it was drawn from. In the second week everything takes place as in the
/// first one, except for some activities that come every other week.
fn drawn(shape: Shape) -> Drawn {
    let mut rng = Lcg(shape.seed);
    let mut plan = std::iter::repeat_with(|| draw(&shape, &mut rng))
        .take(100)
        .flatten()
        .next()
        .expect("enough staff");
    rng.shuffle(&mut plan);

    let week = DAYS * shape.units;
    let horizon = week * shape.weeks;
    let mut activities = Vec::new();
    let mut assignments = Vec::new();
    let mut relations = Vec::new();
    let mut shared = vec![false; week as usize];
    // Never all of the week, so that some of it can close.
    let mut wanted = (plan.len() / 10).min(week as usize * 3 / 4);
    // With two weeks every tenth activity takes place in one of them only, and another one of the
    // same client with other staff in the other.
    for (at, &(client, unit, staff)) in plan.iter().enumerate() {
        let needs_shared = wanted > 0 && !shared[unit as usize];
        if needs_shared {
            wanted -= 1;
            shared[unit as usize] = true;
        }
        let alternates = shape.weeks > 1 && at % 10 == 9;
        for turn in 0..shape.weeks {
            let id = ActivityId(1 + (at as i64 * shape.weeks + turn) as u64);
            let window = if alternates {
                TimeWindow::new(turn * week, (turn + 1) * week)
            } else {
                TimeWindow::new(0, horizon)
            };
            let mut activity = Activity::new(id, format!("a{at}"), window, 1)
                .with_participant(ParticipantId(1 + client))
                .with_participant(ParticipantId(1000 + staff as u64));
            let start = turn * week + unit;
            let mut assignment = Assignment::new(id, TimeWindow::new(start, start + 1))
                .with_participant(ParticipantId(1 + client))
                .with_participant(ParticipantId(1000 + staff as u64));
            if needs_shared {
                activity = activity.with_requirement(ResourceRequirement::new(SHARED, 1));
                assignment = assignment.with_resource(SHARED);
            }
            activities.push(activity);
            assignments.push(assignment);
            if turn > 0 && !alternates {
                relations.push(ActivityRelationConstraint::new(
                    ActivityId(id.0 - turn as u64),
                    id,
                    ActivityRelation::FixedOffset {
                        offset: turn * week,
                    },
                ));
            }
        }
    }
    // Ties between activities of different clients that happen to share a unit.
    let first_of = |at: usize| ActivityId(1 + at as u64 * shape.weeks as u64);
    let mut tied = vec![false; plan.len()];
    let mut ties = shape.ties;
    for at in 0..plan.len() {
        let partner = (at + 1..plan.len()).find(|&other| plan[other].1 == plan[at].1);
        if let Some(other) = partner
            && ties > 0
            && !tied[at]
            && !tied[other]
            && (shape.weeks == 1 || (at % 10 != 9 && other % 10 != 9))
        {
            ties -= 1;
            tied[at] = true;
            tied[other] = true;
            relations.push(ActivityRelationConstraint::new(
                first_of(at),
                first_of(other),
                ActivityRelation::SameStart,
            ));
        }
    }

    // Per client and member of staff, what they do together in each week.
    let mut courses: BTreeMap<(u64, usize, i64), Vec<(ActivityId, i64)>> = BTreeMap::new();
    if shape.courses {
        for (at, &(client, unit, staff)) in plan.iter().enumerate() {
            for turn in 0..shape.weeks {
                let id = ActivityId(1 + (at as i64 * shape.weeks + turn) as u64);
                let course = courses.entry((client, staff, turn)).or_default();
                course.push((id, unit / shape.units));
            }
        }
        // An escort for every other client, six units a week.
        for client in (0..shape.clients).step_by(2) {
            let units: Vec<i64> = plan
                .iter()
                .filter(|&&(other, _, _)| other == client)
                .map(|&(_, unit, _)| unit)
                .take(6)
                .collect();
            for (at, unit) in units.into_iter().enumerate() {
                let id = ActivityId(100_000 + client * 10 + at as u64);
                activities.push(
                    Activity::new(id, "escort", TimeWindow::new(0, week), 1)
                        .with_participant(ParticipantId(3000 + client))
                        .with_presence_of(ParticipantId(1 + client)),
                );
                assignments.push(
                    Assignment::new(id, TimeWindow::new(unit, unit + 1))
                        .with_participant(ParticipantId(3000 + client)),
                );
            }
        }
    }

    let bounds = DayBounds::new().with_maximum_idle(0).with_latest_start(1);
    let shortest = |client: u64| {
        let on = |day: i64| {
            let units = plan
                .iter()
                .filter(|&&(other, unit, _)| other == client && unit / shape.units == day);
            units.count() as u64
        };
        (0..DAYS).map(on).min().unwrap_or(0)
    };
    let clients = (0..shape.clients).map(|client| {
        let bounds = if shape.filled {
            bounds.clone().with_minimum_load(shortest(client))
        } else {
            bounds.clone()
        };
        Participant::new(ParticipantId(1 + client), format!("client {client}"))
            .with_day_bounds(bounds)
    });
    let staff = (0..shape.staff as u64)
        .map(|staff| Participant::new(ParticipantId(1000 + staff), format!("staff {staff}")));
    let escorts = (0..shape.clients)
        .map(|client| Participant::new(ParticipantId(3000 + client), format!("escort {client}")));
    let template = (0..DAYS).fold(ScheduleTemplate::new(week), |template, day| {
        template.with_day(
            (0..shape.units).fold(DayTemplate::new(day * shape.units), |day, unit| {
                day.with_slot(SlotTemplate::new(format!("u{unit}"), unit, 1))
            }),
        )
    });
    let problem = relations.into_iter().fold(
        SchedulingProblem::new(
            vec![Resource::new(SHARED, "shared", 1)],
            clients.chain(staff).chain(escorts).collect(),
            activities,
        )
        .with_schedule_template(template),
        SchedulingProblem::with_relation,
    );
    let problem = courses.into_values().fold(problem, |problem, course| {
        let ids: Vec<ActivityId> = course.iter().map(|&(id, _)| id).collect();
        let on = |day: i64| course.iter().filter(|&&(_, other)| other == day).count() as u64;
        let most = (0..DAYS).map(on).max().unwrap_or(0);
        let apart = (1..DAYS).all(|day| on(day - 1) == 0 || on(day) == 0);
        let problem = if ids.len() == 2 && apart {
            problem.with_no_adjacent_days(&ids, None)
        } else {
            problem
        };
        problem.with_maximum_bucket_starts(MaximumBucketStarts::new(ids, most.max(2)))
    });
    let plan = Solution {
        assignments,
        score: Default::default(),
        score_components: Vec::new(),
    };
    let check = compile(&problem).expect("compiles").check(&plan);
    assert!(check.is_feasible, "{:?}", check.hard_violations);
    Drawn { problem, plan }
}

/// Solves the instance and returns how long that took.
fn solved(shape: Shape, limit: Duration) -> Duration {
    let Drawn { problem, plan } = drawn(shape);
    let compiled = compile(&problem).expect("compiles");
    let started = Instant::now();
    let result = compiled.solve_with(&SolveOptions {
        time_limit: Some(limit),
        ..SolveOptions::default()
    });
    let took = started.elapsed();
    let left = result.best_effort.as_ref().map(|reached| {
        let check = compiled.check(reached);
        let mut names: Vec<String> = check
            .hard_violations
            .into_iter()
            .map(|conflict| conflict.constraint_name)
            .collect();
        names.sort();
        names
    });
    println!(
        "seed {}: {} activities, {:?} after {took:.2?}, left over: {left:?}",
        shape.seed,
        plan.assignments.len(),
        result.status
    );
    assert_eq!(result.status, SolveStatus::Feasible);
    let solution = result.solution.expect("feasible");
    assert!(compiled.check(&solution).is_feasible);
    took
}

/// The shared resource closes for `closed` units on the second day of the known plan. Returns how many
/// activities that displaces and how many the repair moves.
fn repaired(shape: Shape, closed: i64, limit: Duration) -> (usize, usize) {
    let Drawn { mut problem, plan } = drawn(shape);
    let window = TimeWindow::new(shape.units, shape.units + closed);
    problem.resources[0] = problem.resources[0].clone().with_blocked_window(window);
    let compiled = compile(&problem).expect("compiles");
    let displaced = compiled
        .check(&plan)
        .hard_violations
        .iter()
        .flat_map(|conflict| conflict.involved.iter().copied())
        .collect::<BTreeSet<ActivityId>>();
    let result = compiled.repair(
        &plan,
        &RepairOptions {
            time_limit: limit,
            ..RepairOptions::default()
        },
    );
    let solution = result.solution.expect("one closed day leaves enough room");
    assert!(compiled.check(&solution).is_feasible);
    let before: BTreeMap<ActivityId, i64> = plan
        .assignments
        .iter()
        .map(|assignment| (assignment.activity, assignment.window.start))
        .collect();
    let moved = solution
        .assignments
        .iter()
        .filter(|assignment| before[&assignment.activity] != assignment.window.start)
        .count();
    println!(
        "seed {}: {} displaced, {moved} of {} moved",
        shape.seed,
        displaced.len(),
        plan.assignments.len()
    );
    (displaced.len(), moved)
}

const SMALL: Shape = Shape {
    clients: 8,
    units: 6,
    weeks: 1,
    occupied: (25, 27),
    staff: 14,
    staff_load: 26,
    ties: 4,
    courses: false,
    filled: false,
    seed: 1,
};

const LARGE: Shape = Shape {
    clients: 18,
    units: 8,
    weeks: 2,
    occupied: (28, 32),
    staff: 34,
    staff_load: 26,
    ties: 8,
    courses: false,
    filled: false,
    seed: 1,
};

#[test]
fn days_without_holes_are_planned_for_eight_clients() {
    solved(SMALL, Duration::from_secs(10));
}

#[test]
#[ignore = "measures: several instances one after the other"]
fn days_without_holes_over_many_draws() {
    let failed: Vec<u64> = (1..=10)
        .filter(|&seed| {
            std::panic::catch_unwind(|| solved(Shape { seed, ..SMALL }, Duration::from_secs(10)))
                .is_err()
        })
        .collect();
    assert!(failed.is_empty(), "no plan for {failed:?}");
}

#[test]
#[ignore = "measures: several instances one after the other"]
fn courses_without_holes_over_many_draws() {
    let shape = |seed| Shape {
        courses: true,
        seed,
        ..SMALL
    };
    let failed: Vec<u64> = (1..=10)
        .filter(|&seed| {
            std::panic::catch_unwind(|| solved(shape(seed), Duration::from_secs(10))).is_err()
        })
        .collect();
    assert!(failed.is_empty(), "no plan for {failed:?}");
}

/// Half-empty weeks: without the minimum load whole days would stay free.
const FILLED: Shape = Shape {
    occupied: (19, 23),
    staff_load: 20,
    courses: true,
    filled: true,
    ..SMALL
};

#[test]
fn no_day_stays_short_for_eight_clients() {
    solved(FILLED, Duration::from_secs(10));
}

#[test]
#[ignore = "measures: several instances one after the other"]
fn no_day_stays_short_over_many_draws() {
    let failed: Vec<u64> = (1..=10)
        .filter(|&seed| {
            std::panic::catch_unwind(|| solved(Shape { seed, ..FILLED }, Duration::from_secs(10)))
                .is_err()
        })
        .collect();
    assert!(failed.is_empty(), "no plan for {failed:?}");
}

#[test]
#[ignore = "large: up to a minute per draw"]
fn courses_without_holes_are_planned_for_eighteen_clients_over_two_weeks() {
    let shape = |seed| Shape {
        courses: true,
        seed,
        ..LARGE
    };
    let failed: Vec<u64> = (1..=3)
        .filter(|&seed| {
            std::panic::catch_unwind(|| solved(shape(seed), Duration::from_secs(60))).is_err()
        })
        .collect();
    assert!(failed.is_empty(), "no plan for {failed:?}");
}

#[test]
#[ignore = "large: up to a minute per draw"]
fn days_without_holes_are_planned_for_eighteen_clients_over_two_weeks() {
    let failed: Vec<u64> = (1..=3)
        .filter(|&seed| {
            std::panic::catch_unwind(|| solved(Shape { seed, ..LARGE }, Duration::from_secs(60)))
                .is_err()
        })
        .collect();
    assert!(failed.is_empty(), "no plan for {failed:?}");
}

#[test]
fn a_repair_of_days_without_holes_stays_close() {
    let shape = Shape {
        courses: true,
        ..SMALL
    };
    let (displaced, moved) = repaired(shape, 3, Duration::from_secs(5));
    assert!(moved >= displaced);
    assert!(moved <= 6 * displaced, "{moved} moved for {displaced}");
}

#[test]
#[ignore = "measures: several instances one after the other"]
fn repairs_of_days_without_holes_over_many_draws() {
    for courses in [false, true] {
        for seed in 1..=5 {
            repaired(
                Shape {
                    seed,
                    courses,
                    ..SMALL
                },
                3,
                Duration::from_secs(5),
            );
        }
        for seed in 1..=2 {
            repaired(
                Shape {
                    seed,
                    courses,
                    ..LARGE
                },
                4,
                Duration::from_secs(20),
            );
        }
    }
}

/// Half days as wishes: everything is wanted in the half of the day the known plan has it in.
#[test]
#[ignore = "measures: spends its whole budget"]
fn wishes_are_followed_within_days_without_holes() {
    let shape = Shape {
        courses: true,
        ..SMALL
    };
    let Drawn { problem, plan } = drawn(shape);
    let half = |start: i64| {
        let from = start / 3 * 3;
        TimeWindow::new(from, from + 3)
    };
    let problem = plan.assignments.iter().fold(problem, |problem, wanted| {
        problem.with_score_rule(ScoreRule::prefer_window(
            "wanted",
            ScoreLevel::Medium,
            wanted.activity,
            half(wanted.window.start),
            1,
        ))
    });
    let compiled = compile(&problem).expect("compiles");
    let started = Instant::now();
    let solution = compiled
        .solve_with(&SolveOptions {
            time_limit: Some(Duration::from_secs(10)),
            ..SolveOptions::default()
        })
        .solution
        .expect("solvable");
    assert!(compiled.check(&solution).is_feasible);
    let missed = -solution.score.medium;
    println!(
        "{missed} of {} missed after {:.1?}",
        plan.assignments.len(),
        started.elapsed()
    );
    // A plan that ignores the wishes misses nine out of ten.
    assert!(
        missed <= plan.assignments.len() as i64 * 2 / 3,
        "{missed} missed"
    );
}
