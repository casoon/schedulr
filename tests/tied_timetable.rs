//! A timetable with parallel groups, built from a known solution: ten periods a week in every
//! block of four classes run as four activities at the same time, and every class keeps one of two
//! midday periods free. A search that moves the four activities one by one tears them apart; they
//! have to be placed, and pushed on, as one.

use schedulr::{
    Activity, ActivityId, ActivityRelation, ActivityRelationConstraint, DayRule, DayRuleKind,
    DayTemplate, EntityRef, Participant, ParticipantId, ScheduleTemplate, SchedulingProblem,
    SlotTemplate, SolveOptions, TimeWindow, compile,
};
use std::time::Duration;

const DAYS: i64 = 5;
const PERIODS: i64 = 8;
const BLOCKS: u64 = 6;
const CLASSES: u64 = 4;
const TEACHERS: u64 = 26;
const TIED_PER_BLOCK: usize = 10;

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

fn problem() -> SchedulingProblem {
    let mut rng = Lcg(7);
    let class_id = |block: u64, class: u64| ParticipantId(1 + block * CLASSES + class);
    // Per block the periods with lessons: each day without one midday period and one more.
    let mut lessons: Vec<Vec<i64>> = Vec::new();
    for _ in 0..BLOCKS {
        let mut slots = Vec::new();
        for day in 0..DAYS {
            let midday = 3 + rng.below(2) as i64;
            let mut others: Vec<i64> = (0..PERIODS).filter(|&period| period != midday).collect();
            others.remove(rng.below(others.len()));
            slots.extend(others.into_iter().map(|period| day * PERIODS + period));
        }
        rng.shuffle(&mut slots);
        lessons.push(slots);
    }
    // Who teaches is drawn per period without repetition, so the drawn timetable is a solution.
    let mut free: Vec<Vec<u64>> = (0..DAYS * PERIODS)
        .map(|_| {
            let mut teachers: Vec<u64> = (0..TEACHERS).collect();
            rng.shuffle(&mut teachers);
            teachers
        })
        .collect();
    let mut activities = Vec::new();
    let mut relations = Vec::new();
    for (block, slots) in (0..BLOCKS).zip(&lessons) {
        for (index, &slot) in slots.iter().enumerate() {
            let first = ActivityId(activities.len() as u64 + 1);
            for class in 0..CLASSES {
                let id = ActivityId(activities.len() as u64 + 1);
                let teacher = free[slot as usize].pop().expect("enough teachers");
                activities.push(
                    Activity::new(
                        id,
                        format!("b{block}c{class}l{index}"),
                        TimeWindow::new(0, DAYS * PERIODS),
                        1,
                    )
                    .with_participant(class_id(block, class))
                    .with_participant(ParticipantId(1000 + teacher)),
                );
                if index < TIED_PER_BLOCK && id != first {
                    relations.push(ActivityRelationConstraint::new(
                        first,
                        id,
                        ActivityRelation::SameStart,
                    ));
                }
            }
        }
    }
    let classes: Vec<ParticipantId> = (0..BLOCKS)
        .flat_map(|block| (0..CLASSES).map(move |class| class_id(block, class)))
        .collect();
    let participants = classes
        .iter()
        .copied()
        .chain((0..TEACHERS).map(|teacher| ParticipantId(1000 + teacher)))
        .map(|id| Participant::new(id, format!("p{}", id.0)))
        .collect();
    let template = (0..DAYS).fold(ScheduleTemplate::new(DAYS * PERIODS), |template, day| {
        template.with_day(
            (0..PERIODS).fold(DayTemplate::new(day * PERIODS), |day, slot| {
                day.with_slot(SlotTemplate::new(format!("{slot}"), slot, 1))
            }),
        )
    });
    let problem =
        SchedulingProblem::new(vec![], participants, activities).with_schedule_template(template);
    let problem = relations
        .into_iter()
        .fold(problem, SchedulingProblem::with_relation);
    classes.into_iter().fold(problem, |problem, class| {
        problem.with_day_rule(DayRule::new(
            EntityRef::Participant(class),
            DayRuleKind::FreeRunWithin {
                start_offset: 3,
                end_offset: 5,
                min_run: 1,
            },
        ))
    })
}

#[test]
fn a_timetable_with_parallel_groups_and_midday_breaks_is_found() {
    let compiled = compile(&problem()).expect("compiles");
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
        .unwrap_or_else(|| panic!("no timetable; conflicts left: {left:?}"));
    assert!(compiled.check(&solution).is_feasible);
}
