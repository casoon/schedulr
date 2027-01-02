use crate::active_buckets::ActiveBucketLimit;
use crate::bucket_rules::{
    ActivityGoalObjective, ActivityGoalShape, BucketRule, BucketRuleKind, ChoiceCostObjective,
    ConcurrentFreeObjective, DistinctPerBucket, GoalTask, IsolatedBlockObjective,
    JointPresenceObjective, JointTask, LoadLimitObjective, Proximity, RoomChangeObjective,
    RoomOptions, RoomTask, Track,
};
use crate::construct::{Holder, Placer};
use crate::day_bounds::{AdjacentBuckets, DayBound, DayBoundsRule, DayLimits, OutsidePresence};
use crate::model::{
    AbortReason, Activity, ActivityGoalKind, ActivityId, ActivityRelation, Assignment,
    CompileError, Conflict, ConflictSeverity, DayBounds, DayRuleKind, EntityRef, GroupMember,
    IdleBounds, Participant, ParticipantChoiceGroup, ParticipantGroupId, ParticipantId,
    ParticipantRequirement, ProximityMode, Resource, ResourceId, ResourcePool, ResourceRequirement,
    SchedulingProblem, Score, ScoreComponent, ScoreLevel, ScoreRule, ScoreRuleKind, SoftGoal,
    SoftGoalKind, SoftPenalty, Solution, SolutionCheck, SolveResult, SolveStatistics, SolveStatus,
    TimeWindow, bucket_windows,
};
use crate::pairwise_distance::PairwiseDistance;
use crate::unit_search::{Stop, UnitSearch};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use unifier::constraint::{
    Assignment as UnifierAssignment, BucketBlockPattern, BucketRange, BucketedTask, Constraint,
    Equal, Explanation, MaximumBucketLoad, NoOverlap, Precedence, PropagationResult,
};
use unifier::model::domain::{Domain, TrailedDomains};
use unifier::propagation::{ConstraintId, ConstraintViolation, ValidatedGraph};
use unifier::score::{
    ConstraintPenalty, Objective, ScoreCalculator, ScoreLevel as UnifierScoreLevel,
};
pub use unifier::solver::CancellationToken;
use unifier::solver::{
    AbortReason as UnifierAbortReason, BacktrackingSolver, BranchAndBoundSolver, LocalSearchSolver,
    ParallelSolver, SearchStatistics, SharedIncumbent, SolveOutcome,
    SolveStatus as UnifierSolveStatus, SolverOptions,
};
use unifier::{ForbiddenValues, ModelBuilder, VariableId};

/// Parameters controlling one [`CompiledProblem::solve_with`] run: how long to search and
/// how to interrupt it early. `solve()` is a convenience default of this with no
/// cancellation and a 10 second time limit — the same default `unifier`'s own
/// `SolverOptions` uses.
#[derive(Debug, Clone)]
pub struct SolveOptions {
    /// Maximum duration to search. `None` means no time limit.
    pub time_limit: Option<Duration>,
    /// Handle a caller can use to interrupt the search from another thread/task.
    pub cancellation_token: Option<CancellationToken>,
    /// How to spend the budget. See [`SolveStrategy`].
    pub strategy: SolveStrategy,
}

impl Default for SolveOptions {
    fn default() -> Self {
        Self {
            time_limit: Some(Duration::from_secs(10)),
            cancellation_token: None,
            strategy: SolveStrategy::default(),
        }
    }
}

/// How [`CompiledProblem::solve_with`] spends its budget.
///
/// All of these end at the same guard: a schedule that violates hard constraints is never
/// returned, whichever strategy produced it (see `InternalCompiled::solve_result`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SolveStrategy {
    /// Construct a feasible schedule, then improve it with Branch & Bound.
    ///
    /// Two phases so that finding *a* schedule and finding a *good* one stay separate questions:
    /// the optimizer starts bounded by a schedule that already exists instead of searching for
    /// its first complete assignment on the clock.
    ConstructThenOptimize,
    /// Construct a feasible schedule, then hand it to the four-worker portfolio (Backtracking,
    /// Local Search, LNS, Branch & Bound over a shared incumbent) for the remaining budget.
    ///
    /// The default, because a tree search alone plateaus where a repair-based one does not: on
    /// the reference instances this both reached schedules [`Self::ConstructThenOptimize`] never
    /// found in the same budget and roughly tripled the quality of the ones it did find. A fifth
    /// worker moves activities tied by `SameStart` or `FixedOffset` as one, which none of the four
    /// does. It costs five threads and as many copies of the model.
    ///
    /// Which of several equally good schedules comes back depends on how the workers happen to
    /// be scheduled, so two runs over the same problem can return different arrangements of the
    /// same quality. Pick [`Self::ConstructThenOptimize`] where a run has to be repeatable.
    #[default]
    ConstructThenPortfolio,
    /// One Branch & Bound run over the whole budget, with no construction phase.
    ///
    /// The shape the search had before construction was split out, kept so a benchmark can say
    /// what the split is worth rather than assuming it.
    OptimizeOnly,
}

/// Divides the run's time limit into the share `CompiledProblem::search` gives its
/// construction phase before the optimizer takes over.
///
/// Construction stops at the first hard-feasible assignment, so it only spends its whole share
/// on problems where it finds none — and there the remainder is not lost either, it goes to an
/// unseeded optimizer run, which is exactly what a single-phase search would have done.
const CONSTRUCTION_BUDGET_DIVISOR: u32 = 2;

/// The share of the construction phase the greedy placement uses at most before the repair takes
/// over. One attempt costs milliseconds; the limit only kicks in on very large models.
const GREEDY_BUDGET_DIVISOR: u32 = 10;

/// The share of the construction phase after which making room for what the placement left over
/// gives way to the repair.
const UNIT_BUDGET_DIVISOR: u32 = 2;

/// Where the randomness of the unit search starts; one seed, one sequence of steps.
pub(crate) const UNIT_SEED: u64 = 0x5eed_c0de;

/// The share of the construction phase the tree search gets up front — enough to solve or refute
/// a small model, too little to use up the time on a large one.
const QUICK_TREE_BUDGET_DIVISOR: u32 = 10;

fn solver_options(time_limit: Option<Duration>, options: &SolveOptions) -> SolverOptions {
    SolverOptions {
        time_limit,
        cancellation_token: options.cancellation_token.clone(),
        ..SolverOptions::default()
    }
}

#[derive(Debug)]
pub struct CompiledProblem {
    pub(crate) internal: InternalCompiled,
    pub(crate) problem: SchedulingProblem,
}

/// Per activity, one entry per flexible requirement (a *slot*), each holding that slot's candidates
/// with the presence variable standing for "this slot takes this candidate".
pub(crate) type Slots<T> = BTreeMap<ActivityId, Vec<Vec<(T, VariableId)>>>;

#[derive(Debug)]
pub(crate) struct InternalCompiled {
    pub(crate) graph: ValidatedGraph,
    pub(crate) activities: BTreeMap<ActivityId, Activity>,
    pub(crate) variables: BTreeMap<ActivityId, (VariableId, VariableId)>,
    pub(crate) activity_by_variable: HashMap<VariableId, ActivityId>,
    /// Per activity, one entry per *requirement slot*, each holding that slot's candidate
    /// resources with the presence variable standing for "this slot takes this resource".
    ///
    /// Grouped rather than flat because an activity can hold several requirements over one
    /// pool, and then "which resources does this activity use" and "which resource does this
    /// requirement use" are different questions — [`InternalCompiled::assignment_map`] needs
    /// the second one to map a `Solution` back onto the model. Consumers that only need the
    /// first flatten this.
    pub(crate) selected_resources: Slots<ResourceId>,
    pub(crate) fixed_resources: BTreeMap<ActivityId, Vec<ResourceId>>,
    /// The participant counterpart of [`Self::selected_resources`], grouped the same way.
    pub(crate) selected_participants: Slots<ParticipantId>,
    pub(crate) fixed_participants: BTreeMap<ActivityId, Vec<ParticipantId>>,
    selected_capacity_constraints: Vec<(ConstraintId, Arc<SelectedResourceCapacity>)>,
    constraint_entities: HashMap<ConstraintId, EntityRef>,
    /// The hard rules about holes in somebody's days, for whoever has to close them.
    pub(crate) hole_rules: HashMap<ConstraintId, HoleRule>,
    /// What the parts with hard bounds attend; [`Holder::Part`] counts them.
    pub(crate) parts: Vec<Vec<ActivityId>>,
    /// The constraints that keep a participant from being in two places at once. Only these follow
    /// [`SchedulingProblem::participant_conflict_policy`]: a booking desk may treat two
    /// appointments of the same person colliding as a warning. Every other rule about a person —
    /// availability, day rules, active buckets — is as hard as the caller declared it.
    participant_collisions: HashSet<ConstraintId>,
    /// Resolved from [`SchedulingProblem::participant_conflict_policy`] once, at compile time.
    participant_conflict_severity: ConflictSeverity,
    resource_capacities: BTreeMap<ResourceId, u32>,
    resource_names: BTreeMap<ResourceId, String>,
    participant_names: BTreeMap<ParticipantId, String>,
}

/// A hard rule that a hole in a participant's occupied time breaks.
#[derive(Debug, Clone)]
pub(crate) enum HoleRule {
    /// One limit of a [`crate::DayBounds`], and in whose days it looks for holes: the participant's or
    /// those of its parts.
    Day(Vec<Holder>, Arc<DayLimits>),
    /// The activity needs the participant to be occupied, see [`Activity::with_presence_of`].
    Presence(ActivityId, ParticipantId),
}

pub fn compile(problem: &SchedulingProblem) -> Result<CompiledProblem, CompileError> {
    compile_with_stability(problem, None)
}

/// Compiles `problem`, optionally attaching the baseline-stability preference and frozen domains
/// [`crate::repair`] needs (plan 31, E0.2). Crate-internal: stability never becomes part of the
/// public [`SchedulingProblem`] vocabulary.
pub(crate) fn compile_with_stability(
    problem: &SchedulingProblem,
    stability: Option<&StabilityBaseline>,
) -> Result<CompiledProblem, CompileError> {
    build_problem_internal(problem, stability).map(|internal| CompiledProblem {
        internal,
        problem: problem.clone(),
    })
}

/// Baseline values a stable repair holds on to (plan 31, E0.2).
///
/// `assignment_change_penalty` is the `Strong` penalty for a presence variable deviating from its
/// baseline value; `frozen` activities have their time **and** resource/participant selections
/// fixed to the baseline domain values.
#[derive(Debug)]
pub(crate) struct StabilityBaseline {
    pub(crate) assignments: BTreeMap<ActivityId, StabilityAssignment>,
    pub(crate) assignment_change_penalty: i64,
    pub(crate) frozen: BTreeSet<ActivityId>,
}

#[derive(Debug)]
pub(crate) struct StabilityAssignment {
    pub(crate) start: i64,
    pub(crate) resources: BTreeSet<ResourceId>,
    pub(crate) participants: BTreeSet<ParticipantId>,
}

impl CompiledProblem {
    /// Solves with a 10 second time limit and no cancellation. Use
    /// [`CompiledProblem::solve_with`] to control the time limit or to pass a
    /// [`CancellationToken`] the caller can cancel from elsewhere.
    pub fn solve(&self) -> SolveResult {
        self.solve_with(&SolveOptions::default())
    }

    /// Solves under the given [`SolveOptions`] (time limit, cancellation), constructing a
    /// feasible schedule first and optimizing it with whatever budget is left (see
    /// `CompiledProblem::search`).
    pub fn solve_with(&self, options: &SolveOptions) -> SolveResult {
        self.internal.solve_result(self.search(options))
    }

    /// Searches in two phases — construct, then optimize — and returns whichever produced the
    /// better schedule.
    ///
    /// Branch & Bound records a solution only once it reaches a *complete* assignment, so on a
    /// problem whose first complete assignment sits deep in the tree it can spend the entire
    /// budget and return nothing at all. Splitting the run decouples the two questions: phase
    /// one asks "does any assignment satisfy the hard constraints" and stops at the first one
    /// it finds; phase two spends the remaining budget improving that assignment's objectives,
    /// bounded by it from its first node onwards instead of searching unbounded.
    ///
    /// The schedule from phase one is never lost: if the optimizer runs out of time before it
    /// can so much as adopt the incumbent, its empty outcome is dropped in favour of phase
    /// one's. A run therefore returns a feasible schedule whenever one was reachable at all.
    fn search(&self, options: &SolveOptions) -> SolveOutcome {
        let graph = &self.internal.graph;
        if graph.objectives().is_empty() {
            // Nothing to optimize, so construction is already the whole search.
            return self.construct(options.time_limit, options);
        }
        if options.strategy == SolveStrategy::OptimizeOnly {
            return BranchAndBoundSolver::new()
                .solve(graph, &solver_options(options.time_limit, options));
        }

        let construction_limit = options
            .time_limit
            .map(|limit| limit / CONSTRUCTION_BUDGET_DIVISOR);
        let construction = self.construct(construction_limit, options);

        // Objectives cannot make unsatisfiable hard constraints satisfiable, so an exhausted
        // construction search proves infeasibility for the whole run, not just for phase one.
        if construction.status == UnifierSolveStatus::Infeasible {
            return construction;
        }

        let construction_statistics = construction.statistics;
        let mut optimizer_options = solver_options(
            options
                .time_limit
                .map(|limit| limit.saturating_sub(construction_statistics.elapsed)),
            options,
        );
        let incumbent = SharedIncumbent::new();
        if let Some(solution) = &construction.solution {
            incumbent.offer(&solution.assignment, solution.score);
            optimizer_options.shared_incumbent = Some(incumbent.clone());
        }

        let optimized = match options.strategy {
            SolveStrategy::ConstructThenPortfolio => {
                let start = construction
                    .reached()
                    .map(|solution| solution.assignment.clone());
                let placer = start
                    .and_then(|start| Some((self.internal.placer(&self.problem, None)?, start)));
                self.internal.alongside(
                    placer.as_ref(),
                    &optimizer_options,
                    &incumbent,
                    |options| ParallelSolver::new().solve(graph, options),
                )
            }
            _ => BranchAndBoundSolver::new().solve(graph, &optimizer_options),
        };
        let optimizer_statistics = optimized.statistics;
        let mut outcome = if optimized.solution.is_some() {
            optimized
        } else {
            // The construction is the fallback — but the information *how far* lives in the
            // optimizer: it kept working on the construction's result and is the only one that
            // knows how close the run came to the end. Without this line it silently dropped out
            // here, and the caller got "no schedule" instead of "this is how far I got"
            // (plan/51, B4).
            let reached = optimized.best_effort;
            let mut fallback = construction;
            // If both have only a near-solution, the closer one counts. The construction's is its
            // deepest descent, the rest filled with first values; the portfolio then kept working
            // on it with local search. Previously the construction won as soon as it had one at
            // all — on 580 appointments a 300 s run thus returned the same state as a 20 s run,
            // all appointments in the first hour (timbra plan/61).
            if fallback.solution.is_none() {
                fallback.best_effort = match (fallback.best_effort.take(), reached) {
                    (Some(own), Some(other)) => {
                        Some(if other.score > own.score { other } else { own })
                    }
                    (own, other) => own.or(other),
                };
            }
            fallback
        };
        outcome.statistics = SearchStatistics {
            nodes_expanded: construction_statistics.nodes_expanded
                + optimizer_statistics.nodes_expanded,
            elapsed: construction_statistics.elapsed + optimizer_statistics.elapsed,
        };
        outcome
    }

    /// Phase one: first a short tree search, then a greedy placement over activities
    /// (`construct.rs`), repaired by local search.
    ///
    /// The tree search first, because on small models it finds a schedule in milliseconds or
    /// proves that none exists — the repair cannot prove that. On large models it assigns
    /// variable by variable and on 580 activities did not get near a feasible schedule, which the
    /// greedy placement, deciding start, resources and participants together per activity, found
    /// in milliseconds (timbra plan/61). That is why it only gets a tenth.
    ///
    /// Without a time limit it stays with the tree search: the repair, with objectives, only stops
    /// at the limit.
    fn construct(&self, limit: Option<Duration>, options: &SolveOptions) -> SolveOutcome {
        let graph = &self.internal.graph;
        let Some(limit) = limit else {
            return BacktrackingSolver::new().solve(graph, &solver_options(None, options));
        };
        let started = Instant::now();
        let tree = BacktrackingSolver::new().solve(
            graph,
            &solver_options(Some(limit / QUICK_TREE_BUDGET_DIVISOR), options),
        );
        if tree.solution.is_some() || tree.status == UnifierSolveStatus::Infeasible {
            return tree;
        }
        let remaining = limit.saturating_sub(started.elapsed());
        let Some(placer) = self.internal.placer(&self.problem, None) else {
            return BacktrackingSolver::new()
                .solve(graph, &solver_options(Some(remaining), options));
        };
        let placing = Instant::now();
        let attempts = placer.plain_attempts(Some(placing + remaining / GREEDY_BUDGET_DIVISOR));
        let mut search = UnitSearch::new(&placer, attempts, UNIT_SEED);
        // The repair moves one activity at a time and so never closes a hole in a full day.
        let patience = if self.internal.hole_rules.is_empty() {
            remaining / UNIT_BUDGET_DIVISOR
        } else {
            remaining - remaining / GREEDY_BUDGET_DIVISOR
        };
        search.persist(&Stop {
            deadline: Some(placing + patience),
            cancellation: options.cancellation_token.as_ref(),
        });
        let start = search.into_values();
        let mut repaired = LocalSearchSolver::default().repair_from(
            graph,
            &start,
            &solver_options(Some(limit.saturating_sub(started.elapsed())), options),
        );
        if repaired.solution.is_none() {
            // Neither of the two got through: the closer near-solution counts.
            repaired.best_effort = match (repaired.best_effort.take(), tree.best_effort) {
                (Some(own), Some(other)) => Some(if other.score > own.score { other } else { own }),
                (own, other) => own.or(other),
            };
        }
        repaired.statistics = SearchStatistics {
            nodes_expanded: tree.statistics.nodes_expanded + repaired.statistics.nodes_expanded,
            elapsed: started.elapsed(),
        };
        repaired
    }

    pub fn explain(&self, result: &SolveResult) -> Vec<Conflict> {
        if result.solution.is_some() {
            return Vec::new();
        }
        let proposed: Vec<(VariableId, i64)> = self
            .internal
            .graph
            .domains()
            .iter()
            .filter(|(_, domain)| domain.len() == 1)
            .map(|(&variable, domain)| (variable, domain.min().expect("singleton domain")))
            .collect();
        let assignment = proposed.iter().copied().collect::<UnifierAssignment>();
        let mut violations = self
            .internal
            .graph
            .check_incremental(&UnifierAssignment::new(), &proposed);
        let mut reported = violations
            .iter()
            .map(|violation| violation.constraint_id)
            .collect::<BTreeSet<_>>();
        for (constraint_id, constraint) in &self.internal.selected_capacity_constraints {
            if reported.contains(constraint_id) {
                continue;
            }
            if let Some(explanation) = constraint.explain_pessimistic(&assignment) {
                violations.push(ConstraintViolation {
                    constraint_id: *constraint_id,
                    constraint_name: explanation.constraint_name.to_string(),
                    involved: explanation.involved,
                    message: explanation.message,
                });
                reported.insert(*constraint_id);
            }
        }
        self.internal.conflicts_from_violations(violations)
    }

    /// Checks a complete or partial [`Solution`] against every constraint without changing it
    /// (plan 31, E0.1). Equivalent to the union of the no-op probes
    /// [`CompiledProblem::evaluate_move`] would run per assignment, but in one call.
    ///
    /// On top of that every assignment is checked by itself: an unknown activity, a second
    /// assignment of the same one, a window outside its domain, and a resource or participant it
    /// requires outright but does not list become a blocking `ActivityDomain` conflict each. An
    /// assignment listing no resources (or participants) at all leaves them unstated, which is not
    /// a conflict. Activities the solution omits become a blocking `Unassigned` conflict each — a
    /// partial solution is reported, never rejected by a panic.
    pub fn check(&self, solution: &Solution) -> SolutionCheck {
        self.internal.check(solution)
    }
}

pub(crate) fn build_internal(
    resources: &[Resource],
    participants: &[Participant],
    activities: &[Activity],
    resource_pools: &[ResourcePool],
) -> Result<InternalCompiled, CompileError> {
    let mut problem = SchedulingProblem::new(
        resources.to_vec(),
        participants.to_vec(),
        activities.to_vec(),
    );
    problem.resource_pools = resource_pools.to_vec();
    build_problem_internal(&problem, None)
}

fn build_problem_internal(
    problem: &SchedulingProblem,
    stability: Option<&StabilityBaseline>,
) -> Result<InternalCompiled, CompileError> {
    let mut errors = validate_input(problem);
    let expanded_activities = expand_group_participants(problem, &mut errors);
    if !errors.is_empty() {
        return Err(CompileError::new(errors));
    }

    let mut builder = ModelBuilder::new();
    let mut resource_map = BTreeMap::new();
    let mut participant_map = BTreeMap::new();
    let mut compiled_resources = Vec::new();
    let mut resource_entities = HashMap::new();

    for resource in &problem.resources {
        let compiled = builder.new_resource(resource.name(), resource.capacity());
        resource_map.insert(resource.id(), compiled.id());
        resource_entities.insert(compiled.id(), EntityRef::Resource(resource.id()));
        compiled_resources.push(compiled);
    }
    for participant in &problem.participants {
        let compiled = builder.new_resource(participant.name(), 1);
        participant_map.insert(participant.id(), compiled.id());
        resource_entities.insert(compiled.id(), EntityRef::Participant(participant.id()));
        compiled_resources.push(compiled);
    }

    let mut compiled_activities = Vec::new();
    let mut variables = BTreeMap::new();
    let mut activity_by_variable = HashMap::new();
    let mut flexible_requirements = Vec::new();
    let mut flexible_participant_requirements = Vec::new();
    let mut fixed_resources: BTreeMap<ActivityId, Vec<ResourceId>> = BTreeMap::new();
    let mut fixed_participants: BTreeMap<ActivityId, Vec<ParticipantId>> = BTreeMap::new();
    // Who a calendar closure belongs to. Without this mapping a violated calendar only reports
    // "ForbiddenValues constraint is violated" — true and useless. The map that pulls the names
    // from it is only built after compiling, so they are collected here.
    let mut calendar_entities: Vec<(ConstraintId, EntityRef)> = Vec::new();

    for activity in &expanded_activities {
        let duration = duration_as_i64(activity.duration());
        let window = activity.allowed_window();
        let latest_start = window.end.saturating_sub(duration);
        let interval = builder.new_interval(
            activity.name(),
            window.start..=latest_start,
            activity.duration(),
            window.start.saturating_add(duration)..=window.end,
        );
        variables.insert(activity.id(), (interval.start(), interval.end()));
        activity_by_variable.insert(interval.start(), activity.id());
        activity_by_variable.insert(interval.end(), activity.id());

        if let (Some(period), Some(template)) =
            (problem.academic_period, problem.schedule_template.as_ref())
        {
            builder.add_periodic_calendar(
                interval.start(),
                template.cycle_length,
                template.allowed_starts_for(activity.duration()),
                // A calendar closure is a window that **nobody may occupy** — not merely one in
                // which nothing may start. `PeriodicValues` forbids start values, so the closure is
                // widened forwards by the duration: an activity of length d starting at s occupies
                // [s, s+d) and hits the closure's closed range [a, b] exactly when
                // s >= a - d + 1 and s <= b. Without that, a double lesson starting before it would run right into it.
                template
                    .unavailable_ranges
                    .iter()
                    .map(|&(start, end)| (start.saturating_sub(duration - 1), end)),
            );
            if window.start < period.window.start || window.end > period.window.end {
                errors.push(format!(
                    "activity {} lies outside the academic period",
                    activity.id()
                ));
            }
        }

        let interval_start = interval.start();
        let mut compiled = builder.new_activity(activity.name(), interval);
        for requirement in activity.requirements() {
            let candidates = resolve_requirement(problem, requirement);
            if candidates.len() == 1 && requirement.exact_resource().is_some() {
                let resource = candidates[0];
                compiled.require_resource(resource_map[&resource], requirement.parallel_units());
                calendar_entities.extend(
                    apply_resource_calendar(
                        &mut builder,
                        problem,
                        interval_start,
                        resource,
                        duration,
                    )
                    .map(|constraint| (constraint, EntityRef::Resource(resource))),
                );
                fixed_resources
                    .entry(activity.id())
                    .or_default()
                    .push(resource);
            } else {
                flexible_requirements.push((activity.id(), requirement.clone(), candidates));
            }
        }
        for &participant in activity.participants() {
            compiled.require_resource(participant_map[&participant], 1);
            calendar_entities.extend(
                apply_participant_calendar(
                    &mut builder,
                    problem,
                    interval_start,
                    participant,
                    duration,
                )
                .map(|constraint| (constraint, EntityRef::Participant(participant))),
            );
        }
        for requirement in activity.participant_requirements() {
            let candidates = resolve_participant_requirement(problem, requirement);
            if candidates.len() == 1 && requirement.exact_participant().is_some() {
                let participant = candidates[0];
                compiled.require_resource(participant_map[&participant], 1);
                calendar_entities.extend(
                    apply_participant_calendar(
                        &mut builder,
                        problem,
                        interval_start,
                        participant,
                        duration,
                    )
                    .map(|constraint| (constraint, EntityRef::Participant(participant))),
                );
                fixed_participants
                    .entry(activity.id())
                    .or_default()
                    .push(participant);
            } else {
                flexible_participant_requirements.push((activity.id(), candidates));
            }
        }
        compiled_activities.push(compiled);
    }

    if !errors.is_empty() {
        return Err(CompileError::new(errors));
    }

    // ParticipantChoiceGroup (plan 33.1): every activity of a group must pick the same
    // participant, so their candidate sets are intersected. An empty intersection can never be
    // satisfied and is refused here, with an explanation, instead of surfacing as an opaque
    // infeasibility later.
    let candidate_sets: BTreeMap<ActivityId, BTreeSet<ParticipantId>> = expanded_activities
        .iter()
        .map(|activity| {
            let candidates = activity
                .participant_requirements()
                .iter()
                .filter(|requirement| requirement.exact_participant().is_none())
                .flat_map(|requirement| resolve_participant_requirement(problem, requirement))
                .collect::<BTreeSet<_>>();
            (activity.id(), candidates)
        })
        .collect();
    for group in &problem.participant_choice_groups {
        let mut intersection: Option<BTreeSet<ParticipantId>> = None;
        for activity in &group.activities {
            let Some(candidates) = candidate_sets.get(activity) else {
                errors.push(format!(
                    "participant choice group references unknown activity {activity}"
                ));
                continue;
            };
            if candidates.is_empty() {
                errors.push(format!(
                    "activity {activity} in a participant choice group has no flexible participant \
                     requirement to agree on"
                ));
                continue;
            }
            intersection = Some(match intersection {
                None => candidates.clone(),
                Some(current) => current.intersection(candidates).copied().collect(),
            });
        }
        if let Some(intersection) = intersection
            && intersection.is_empty()
        {
            errors.push(format!(
                "participant choice group [{}] has no common candidate: the activities cannot \
                 agree on one participant",
                group
                    .activities
                    .iter()
                    .map(|activity| activity.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if !errors.is_empty() {
        return Err(CompileError::new(errors));
    }

    let mut selected_resources: Slots<ResourceId> = BTreeMap::new();
    let mut selected_participants: Slots<ParticipantId> = BTreeMap::new();
    let compiled_by_activity: BTreeMap<_, _> = expanded_activities
        .iter()
        .zip(&compiled_activities)
        .map(|(domain, compiled)| (domain.id(), compiled))
        .collect();
    for relation in &problem.relations {
        let first_interval = compiled_by_activity[&relation.first].interval();
        let second_interval = compiled_by_activity[&relation.second].interval();
        let constraint: Arc<dyn Constraint> = match relation.relation {
            ActivityRelation::SameStart => Arc::new(Equal::new(
                first_interval.start(),
                second_interval.start(),
                0,
            )),
            ActivityRelation::Consecutive => {
                Arc::new(Equal::new(first_interval.end(), second_interval.start(), 0))
            }
            ActivityRelation::Precedence { min_gap } => {
                Arc::new(Precedence::new(first_interval, second_interval, min_gap))
            }
            // `Equal::new(v1, v2, k)` means `v1 = v2 + k`; the relation wants
            // `second.start = first.start + offset`, so `second` is `v1`.
            ActivityRelation::FixedOffset { offset } => Arc::new(Equal::new(
                second_interval.start(),
                first_interval.start(),
                offset,
            )),
            ActivityRelation::NoOverlap => {
                let first_duration = duration_of(&expanded_activities, relation.first);
                let second_duration = duration_of(&expanded_activities, relation.second);
                Arc::new(NoOverlap::from_intervals(
                    &[first_interval.clone(), second_interval.clone()],
                    &[first_duration, second_duration],
                ))
            }
        };
        match &relation.penalty {
            None => {
                builder.add_constraint(constraint);
            }
            Some(penalty) => add_penalty(&mut builder, penalty, constraint),
        }
    }
    let mut flexible_tasks: BTreeMap<ResourceId, Vec<SelectedTask>> = BTreeMap::new();
    for (activity_id, requirement, candidates) in flexible_requirements {
        let presences = candidates
            .iter()
            .map(|resource| builder.new_presence_var(format!("{activity_id}_on_{resource}")))
            .collect::<Vec<_>>();
        builder.add_exactly_one(presences.clone(), 1);
        selected_resources.entry(activity_id).or_default().push(
            candidates
                .iter()
                .copied()
                .zip(presences.iter().copied())
                .collect(),
        );
        for (&resource, &presence) in candidates.iter().zip(&presences) {
            let interval = compiled_by_activity[&activity_id].interval();
            calendar_entities.extend(
                apply_optional_resource_calendar(
                    &mut builder,
                    problem,
                    interval.start(),
                    resource,
                    presence,
                    duration_as_i64(duration_of(&expanded_activities, activity_id)),
                )
                .map(|constraint| (constraint, EntityRef::Resource(resource))),
            );
            flexible_tasks
                .entry(resource)
                .or_default()
                .push(SelectedTask {
                    start: interval.start(),
                    duration: duration_as_i64(
                        expanded_activities
                            .iter()
                            .find(|activity| activity.id() == activity_id)
                            .expect("compiled activity exists")
                            .duration(),
                    ),
                    demand: requirement.parallel_units(),
                    presence: Some(presence),
                });
        }
    }
    let mut flexible_participant_tasks: BTreeMap<ParticipantId, Vec<SelectedTask>> =
        BTreeMap::new();
    for (activity_id, candidates) in flexible_participant_requirements {
        let presences = candidates
            .iter()
            .map(|participant| {
                builder.new_presence_var(format!("{activity_id}_with_{participant}"))
            })
            .collect::<Vec<_>>();
        builder.add_exactly_one(presences.clone(), 1);
        selected_participants.entry(activity_id).or_default().push(
            candidates
                .iter()
                .copied()
                .zip(presences.iter().copied())
                .collect(),
        );
        for (&participant, &presence) in candidates.iter().zip(&presences) {
            let interval = compiled_by_activity[&activity_id].interval();
            calendar_entities.extend(
                apply_optional_participant_calendar(
                    &mut builder,
                    problem,
                    interval.start(),
                    participant,
                    presence,
                    duration_as_i64(duration_of(&expanded_activities, activity_id)),
                )
                .map(|constraint| (constraint, EntityRef::Participant(participant))),
            );
            flexible_participant_tasks
                .entry(participant)
                .or_default()
                .push(SelectedTask {
                    start: interval.start(),
                    duration: duration_as_i64(
                        expanded_activities
                            .iter()
                            .find(|activity| activity.id() == activity_id)
                            .expect("compiled activity exists")
                            .duration(),
                    ),
                    demand: 1,
                    presence: Some(presence),
                });
        }
    }

    // One constraint per participant choice group (plan 33.1). The time variables are in its scope
    // too, so a `check_incremental` after any move re-validates the group's agreement instead of
    // skipping a constraint whose presence variables did not move.
    for group in &problem.participant_choice_groups {
        if group.activities.is_empty() {
            continue;
        }
        let choices: Vec<Vec<Vec<VariableId>>> = common_candidates(group, &selected_participants)
            .into_iter()
            .map(|candidate| {
                group
                    .activities
                    .iter()
                    .map(|activity| presences_of(&selected_participants, *activity, candidate))
                    .collect()
            })
            .collect();
        let starts = group
            .activities
            .iter()
            .map(|activity| variables[activity].0)
            .collect();
        builder.add_constraint(Arc::new(ParticipantChoiceGroupConstraint::new(
            choices, starts,
        )));
    }

    let resource_constraints = builder
        .compile_scheduling_model(&compiled_activities, &compiled_resources, &[])
        .map_err(|model_errors| {
            errors.extend(model_errors.into_iter().map(|error| error.to_string()));
            CompileError::new(errors.clone())
        })?;
    let mut constraint_entities: HashMap<ConstraintId, EntityRef> = resource_constraints
        .into_iter()
        .map(|(resource, constraint)| (constraint, resource_entities[&resource]))
        .collect();
    let mut participant_collisions: HashSet<ConstraintId> = constraint_entities
        .iter()
        .filter(|(_, entity)| matches!(entity, EntityRef::Participant(_)))
        .map(|(constraint, _)| *constraint)
        .collect();
    constraint_entities.extend(calendar_entities);

    let resource_capacities: BTreeMap<ResourceId, u32> = problem
        .resources
        .iter()
        .map(|resource| (resource.id(), resource.capacity()))
        .collect();
    let mut selected_capacity_constraints = Vec::new();
    for (resource, mut tasks) in flexible_tasks {
        for activity in &expanded_activities {
            let demand = exact_units(activity, resource);
            if demand > 0 {
                tasks.push(SelectedTask {
                    start: variables[&activity.id()].0,
                    duration: duration_as_i64(activity.duration()),
                    demand,
                    presence: None,
                });
            }
        }
        let selected_constraint = Arc::new(SelectedResourceCapacity::new(
            tasks,
            resource_capacities[&resource],
        ));
        let constraint = builder.add_constraint(selected_constraint.clone());
        constraint_entities.insert(constraint, EntityRef::Resource(resource));
        selected_capacity_constraints.push((constraint, selected_constraint));
    }

    for (participant, mut tasks) in flexible_participant_tasks {
        for activity in &expanded_activities {
            if is_fixed_participant(activity, participant, &fixed_participants) {
                tasks.push(SelectedTask {
                    start: variables[&activity.id()].0,
                    duration: duration_as_i64(activity.duration()),
                    demand: 1,
                    presence: None,
                });
            }
        }
        let selected_constraint = Arc::new(SelectedResourceCapacity::new(tasks, 1));
        let constraint = builder.add_constraint(selected_constraint.clone());
        constraint_entities.insert(constraint, EntityRef::Participant(participant));
        participant_collisions.insert(constraint);
        selected_capacity_constraints.push((constraint, selected_constraint));
    }

    // MaximumDailyLoad: cap the occupied duration each entity accumulates per concrete day.
    if !problem.maximum_daily_loads.is_empty() {
        let ranges = concrete_bucket_ranges(problem, &expanded_activities);
        for rule in &problem.maximum_daily_loads {
            let tasks = load_tasks_for(
                &expanded_activities,
                &variables,
                &fixed_participants,
                &selected_resources,
                &selected_participants,
                rule.entity,
            );
            if tasks.is_empty() {
                continue;
            }
            let limit = i64::try_from(rule.limit).unwrap_or(i64::MAX);
            match &rule.penalty {
                None => builder.add_maximum_bucket_load(tasks, ranges.clone(), limit),
                Some(penalty) => add_penalty(
                    &mut builder,
                    penalty,
                    Arc::new(MaximumBucketLoad::new(tasks, ranges.clone(), limit)),
                ),
            }
        }
    }

    // BucketLoadPattern: a group of activities must occupy one of the allowed teaching shapes per
    // bucket (plan 25, C1). Unlike the load caps, this constrains the *shape* of the occupied
    // intervals — consecutive blocks, so two adjacent periods count as one double block.
    if !problem.bucket_load_patterns.is_empty() {
        let ranges = load_bucket_ranges(problem, &expanded_activities);
        for pattern in &problem.bucket_load_patterns {
            if !pattern.is_active() {
                continue;
            }
            let tasks = pattern_tasks_for(&expanded_activities, &variables, &pattern.activities);
            if tasks.is_empty() {
                continue;
            }
            let allowed: Vec<Vec<i64>> = pattern
                .allowed
                .iter()
                .map(|blocks| {
                    blocks
                        .iter()
                        .map(|block| i64::try_from(*block).unwrap_or(i64::MAX))
                        .collect()
                })
                .collect();
            match &pattern.penalty {
                None => builder.add_bucket_block_pattern(tasks, ranges.clone(), allowed),
                Some(penalty) => add_penalty(
                    &mut builder,
                    penalty,
                    Arc::new(BucketBlockPattern::new(tasks, ranges.clone(), allowed)),
                ),
            }
        }
    }

    // MaximumActiveBuckets: whether an entity is in a bucket at all, not how much.
    if !problem.maximum_active_buckets.is_empty() {
        let ranges = load_bucket_ranges(problem, &expanded_activities);
        for rule in &problem.maximum_active_buckets {
            let tasks = load_tasks_for(
                &expanded_activities,
                &variables,
                &fixed_participants,
                &selected_resources,
                &selected_participants,
                rule.entity,
            );
            if tasks.is_empty() {
                continue;
            }
            let limit = Arc::new(ActiveBucketLimit::new(
                tasks,
                ranges.clone(),
                usize::try_from(rule.limit).unwrap_or(usize::MAX),
            ));
            match &rule.penalty {
                None => {
                    let constraint = builder.add_constraint(limit);
                    constraint_entities.insert(constraint, rule.entity);
                }
                Some(penalty) => add_penalty(&mut builder, penalty, limit),
            }
        }
    }

    // MaximumBucketStarts: count starts per concrete day, not time — one unit-length marker task
    // per activity.
    if !problem.maximum_bucket_starts.is_empty() {
        let ranges = concrete_bucket_ranges(problem, &expanded_activities);
        for rule in &problem.maximum_bucket_starts {
            let tasks: Vec<BucketedTask> = rule
                .activities
                .iter()
                .filter_map(|id| variables.get(id))
                .map(|&(start, _)| BucketedTask::new(start, 1, 1))
                .collect();
            if tasks.len() as u64 <= rule.limit {
                continue;
            }
            let limit = i64::try_from(rule.limit).unwrap_or(i64::MAX);
            match &rule.penalty {
                None => builder.add_maximum_bucket_load(tasks, ranges.clone(), limit),
                Some(penalty) => add_penalty(
                    &mut builder,
                    penalty,
                    Arc::new(MaximumBucketLoad::new(tasks, ranges.clone(), limit)),
                ),
            }
        }
    }

    // MinimumBreak: minimum distance between any two of an entity's activities. Pairs the entity
    // certainly has get one `MinimumDistance` each, which filters domains; pairs involving an
    // activity it is only a candidate for count once it is selected (see `PairwiseDistance`).
    for rule in &problem.minimum_breaks {
        if rule.min_distance <= 0 {
            continue;
        }
        let activity_ids = entity_activity_ids(
            &expanded_activities,
            &fixed_resources,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
            rule.entity,
        );
        let certain: Vec<VariableId> = activity_ids.iter().map(|id| variables[id].0).collect();
        let selectable: Vec<(VariableId, VariableId)> = load_tasks_for(
            &expanded_activities,
            &variables,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
            rule.entity,
        )
        .into_iter()
        .filter(|task| !certain.contains(&task.start))
        .filter_map(|task| Some((task.start, task.presence?)))
        .collect();
        if let Some(penalty) = &rule.penalty {
            // One objective over all pairs, not one per pair: objectives are scanned on every
            // move, and an entity with n activities has n(n-1)/2 pairs.
            add_penalty(
                &mut builder,
                penalty,
                Arc::new(PairwiseDistance::new(
                    certain,
                    selectable,
                    rule.min_distance,
                )),
            );
            continue;
        }
        if !selectable.is_empty() {
            let constraint = builder.add_constraint(Arc::new(
                PairwiseDistance::new(certain, selectable, rule.min_distance)
                    .without_certain_pairs(),
            ));
            constraint_entities.insert(constraint, rule.entity);
        }
        for (index, &first) in activity_ids.iter().enumerate() {
            for &second in &activity_ids[index + 1..] {
                builder.add_minimum_distance(
                    variables[&first].0,
                    variables[&second].0,
                    rule.min_distance,
                );
            }
        }
    }

    if let Some(stability) = stability {
        apply_stability(
            &mut builder,
            stability,
            &expanded_activities,
            &variables,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
            &resource_capacities,
        );
    }

    let rule_buckets = Arc::new(load_bucket_ranges(problem, &expanded_activities));
    for rule in &problem.score_rules {
        let Some(&(start, _)) = variables.get(&rule.activity) else {
            continue;
        };
        builder.add_scored_objective(
            &rule.category,
            score_level(rule.level),
            Arc::new(RuleObjective::new(
                start,
                rule.clone(),
                rule_buckets.clone(),
            )),
        );
    }

    // Problem-level soft goals: like score rules these are scored objectives, but they span the
    // whole problem instead of one activity.
    for goal in &problem.soft_goals {
        let objective = soft_goal_objective(
            problem,
            goal,
            &expanded_activities,
            &variables,
            &fixed_resources,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
        );
        builder.add_scored_objective(&goal.category, score_level(goal.level), objective);
    }

    // Consecutive-run limits: problem-level soft goals over a caller-chosen group of activities.
    for rule in &problem.consecutive_run_limits {
        let tasks: Vec<(VariableId, i64)> = rule
            .activities
            .iter()
            .filter_map(|id| {
                let &(start, _) = variables.get(id)?;
                let activity = expanded_activities.iter().find(|a| a.id() == *id)?;
                Some((start, duration_as_i64(activity.duration())))
            })
            .collect();
        if tasks.len() < 2 {
            continue;
        }
        builder.add_scored_objective(
            &rule.category,
            score_level(rule.level),
            Arc::new(RunObjective::new(
                rule.weight,
                tasks,
                load_bucket_ranges(problem, &expanded_activities),
                i64::try_from(rule.max_run).unwrap_or(i64::MAX),
            )),
        );
    }

    // Idle bounds: one entity's free time between its assignments, per bucket, summed.
    for rule in &problem.idle_bounds {
        let track = load_tasks_for(
            &expanded_activities,
            &variables,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
            rule.entity,
        );
        if track.is_empty() {
            continue;
        }
        builder.add_scored_objective(
            &rule.category,
            score_level(rule.level),
            Arc::new(IdleBoundsObjective::new(
                track,
                load_bucket_ranges(problem, &expanded_activities),
                rule.clone(),
            )),
        );
    }

    // Day rules, distinct caps and day goals (plan 69, package A).
    let day_ranges = load_bucket_ranges(problem, &expanded_activities);
    let tasks_for = |entity: EntityRef| {
        load_tasks_for(
            &expanded_activities,
            &variables,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
            entity,
        )
    };
    let as_i64 = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
    for rule in &problem.day_rules {
        let tasks = tasks_for(rule.entity);
        if tasks.is_empty() {
            continue;
        }
        let kind = match rule.kind {
            DayRuleKind::MinimumLoad { limit } => BucketRuleKind::MinimumLoad {
                limit: as_i64(limit),
            },
            DayRuleKind::MaximumSpan { limit } => BucketRuleKind::MaximumSpan {
                limit: as_i64(limit),
            },
            DayRuleKind::MinimumGapBetween { limit } => BucketRuleKind::MinimumGapBetween {
                limit: as_i64(limit),
            },
            DayRuleKind::FreeRunWithin {
                start_offset,
                end_offset,
                min_run,
            } => BucketRuleKind::FreeRunWithin {
                start_offset,
                end_offset,
                min_run: as_i64(min_run),
            },
            DayRuleKind::MaximumAtOffsets {
                start_offset,
                end_offset,
                limit,
            } => BucketRuleKind::MaximumAtOffsets {
                start_offset,
                end_offset,
                limit: as_i64(limit),
            },
        };
        let constraint = Arc::new(BucketRule::new(Track::new(tasks, day_ranges.clone()), kind));
        match &rule.penalty {
            None => {
                let id = builder.add_constraint(constraint);
                constraint_entities.insert(id, rule.entity);
            }
            Some(penalty) => add_penalty(&mut builder, penalty, constraint),
        }
    }
    for rule in &problem.distinct_per_bucket {
        if rule.groups.len() as u64 <= rule.limit {
            continue;
        }
        let tasks: Vec<(BucketedTask, usize)> = rule
            .groups
            .iter()
            .enumerate()
            .flat_map(|(key, group)| {
                group
                    .iter()
                    .filter_map(|id| variables.get(id))
                    .map(move |&(start, _)| (BucketedTask::new(start, 1, 1), key))
            })
            .collect();
        let constraint = Arc::new(DistinctPerBucket::new(
            tasks,
            day_ranges.clone(),
            usize::try_from(rule.limit).unwrap_or(usize::MAX),
        ));
        match &rule.penalty {
            None => {
                builder.add_constraint(constraint);
            }
            Some(penalty) => add_penalty(&mut builder, penalty, constraint),
        }
    }

    let concrete_days = concrete_bucket_ranges(problem, &expanded_activities);
    let horizon = (
        expanded_activities
            .iter()
            .map(|activity| activity.allowed_window().start)
            .min()
            .unwrap_or(0),
        expanded_activities
            .iter()
            .map(|activity| activity.allowed_window().end)
            .max()
            .unwrap_or(0),
    );
    let mut hole_rules: HashMap<ConstraintId, HoleRule> = HashMap::new();
    let mut parts: Vec<Vec<ActivityId>> = Vec::new();
    for participant in &problem.participants {
        let entity = EntityRef::Participant(participant.id());
        for bounds in participant.day_bounds() {
            let (by_part, whole) = bounds.clone().split_by_part();
            let limits = |bounds: &DayBounds| {
                Arc::new(DayLimits::new(
                    &concrete_days,
                    horizon,
                    bounds,
                    participant.blocked_windows(),
                ))
            };
            let mut rules: Vec<(DayBoundsRule, HoleRule)> = Vec::new();
            if let Some(bounds) = by_part {
                let ids: BTreeSet<ActivityId> = bounds.parts().iter().flatten().copied().collect();
                let ids: Vec<ActivityId> = ids.into_iter().collect();
                let tasks_of =
                    |ids: &[ActivityId]| pattern_tasks_for(&expanded_activities, &variables, ids);
                let limits = limits(&bounds);
                let rule = DayBoundsRule::of_parts(
                    limits.clone(),
                    tasks_of(&ids),
                    bounds.parts().iter().map(|ids| tasks_of(ids)).collect(),
                );
                let mut holders = Vec::new();
                if bounds.penalty().is_none() {
                    for ids in bounds.parts() {
                        holders.push(Holder::Part(parts.len()));
                        parts.push(ids.clone());
                    }
                }
                rules.push((rule, HoleRule::Day(holders, limits)));
            }
            let tasks = tasks_for(entity);
            if !tasks.is_empty() {
                let limits = limits(&whole);
                let idle = whole.maximum_idle().map(|_| DayBound::MaximumIdle);
                let late = whole.latest_start().map(|_| DayBound::LatestStart);
                let short = whole.minimum_load().map(|_| DayBound::MinimumLoad);
                rules.extend(idle.into_iter().chain(late).chain(short).map(|bound| {
                    (
                        DayBoundsRule::new(bound, limits.clone(), tasks.clone()),
                        HoleRule::Day(vec![Holder::Participant(participant.id())], limits.clone()),
                    )
                }));
            }
            for (rule, holes) in rules {
                let constraint = Arc::new(rule);
                match bounds.penalty() {
                    None => {
                        let id = builder.add_constraint(constraint);
                        constraint_entities.insert(id, entity);
                        hole_rules.insert(id, holes);
                    }
                    Some(penalty) => add_penalty(&mut builder, penalty, constraint),
                }
            }
        }
    }
    for activity in &expanded_activities {
        for &participant in activity.presence_of() {
            let id = builder.add_constraint(Arc::new(OutsidePresence::new(
                (
                    activity.id(),
                    variables[&activity.id()].0,
                    duration_as_i64(activity.duration()),
                ),
                participant,
                tasks_for(EntityRef::Participant(participant)),
            )));
            constraint_entities.insert(id, EntityRef::Activity(activity.id()));
            hole_rules.insert(id, HoleRule::Presence(activity.id(), participant));
        }
    }
    for (activities, penalty) in problem.no_adjacent_days() {
        if activities.len() < 2 {
            continue;
        }
        let starts = activities.iter().map(|id| variables[id].0).collect();
        let constraint = Arc::new(AdjacentBuckets::new(starts, day_ranges.clone()));
        match &penalty {
            None => {
                builder.add_constraint(constraint);
            }
            Some(penalty) => add_penalty(&mut builder, penalty, constraint),
        }
    }

    for goal in &problem.isolated_block_goals {
        let tasks = tasks_for(goal.entity);
        if tasks.is_empty() {
            continue;
        }
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(IsolatedBlockObjective::new(
                Track::new(tasks, day_ranges.clone()),
                goal.split_offset,
                as_i64(goal.max_units),
                goal.weight,
            )),
        );
    }
    for goal in &problem.joint_presence_goals {
        let anchor = tasks_for(goal.anchor);
        if anchor.is_empty() {
            continue;
        }
        // A shared task is one both have — the same start variable —, present if both are.
        let companion = tasks_for(goal.companion);
        let joint: Vec<JointTask> = anchor
            .iter()
            .flat_map(|task| {
                companion
                    .iter()
                    .filter(|other| other.start == task.start)
                    .map(|other| JointTask {
                        start: task.start,
                        presences: task.presence.into_iter().chain(other.presence).collect(),
                    })
            })
            .collect();
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(JointPresenceObjective::new(
                Track::new(anchor, day_ranges.clone()),
                joint,
                goal.weight,
            )),
        );
    }
    for goal in &problem.concurrent_free_goals {
        let tracks: Vec<Track> = goal
            .entities
            .iter()
            .map(|&entity| tasks_for(entity))
            .filter(|tasks| !tasks.is_empty())
            .map(|tasks| Track::new(tasks, day_ranges.clone()))
            .collect();
        if tracks.len() as u64 <= goal.limit {
            continue;
        }
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(ConcurrentFreeObjective::new(
                tracks,
                goal.start_offset,
                goal.end_offset,
                as_i64(goal.limit),
                goal.weight,
            )),
        );
    }

    // Distribution goals over sets of activities (plan 69, package B).
    let goal_task = |id: &ActivityId, group: usize| {
        let &(start, _) = variables.get(id)?;
        let activity = expanded_activities.iter().find(|a| a.id() == *id)?;
        Some(GoalTask {
            start,
            duration: duration_as_i64(activity.duration()),
            group,
        })
    };
    for goal in &problem.activity_goals {
        let flat = |ids: &[ActivityId]| -> Vec<GoalTask> {
            ids.iter()
                .enumerate()
                .filter_map(|(index, id)| goal_task(id, index))
                .collect()
        };
        let (tasks, shape) = match &goal.kind {
            ActivityGoalKind::NotOnAdjacentBuckets { activities } => {
                (flat(activities), ActivityGoalShape::NotOnAdjacentBuckets)
            }
            ActivityGoalKind::OffsetVariety { activities } => {
                (flat(activities), ActivityGoalShape::OffsetVariety)
            }
            ActivityGoalKind::OffsetStability { activities } => {
                (flat(activities), ActivityGoalShape::OffsetStability)
            }
            ActivityGoalKind::StartsWithinOffsets {
                activities,
                start_offset,
                end_offset,
                min,
                max,
            } => (
                flat(activities),
                ActivityGoalShape::StartsWithinOffsets {
                    start_offset: *start_offset,
                    end_offset: *end_offset,
                    min: as_i64(*min),
                    max: as_i64(*max),
                },
            ),
            ActivityGoalKind::Proximity { groups, mode } => (
                groups
                    .iter()
                    .enumerate()
                    .flat_map(|(group, ids)| ids.iter().filter_map(move |id| goal_task(id, group)))
                    .collect(),
                ActivityGoalShape::Proximity {
                    mode: match mode {
                        ProximityMode::AvoidAdjacent => Proximity::AvoidAdjacent,
                        ProximityMode::AvoidSameBucket => Proximity::AvoidSameBucket,
                        ProximityMode::PreferAdjacent => Proximity::PreferAdjacent,
                    },
                },
            ),
            ActivityGoalKind::BlockAtEdges {
                activities,
                min_length,
                edges,
            } => (
                flat(activities),
                ActivityGoalShape::BlockAtEdges {
                    min_length: as_i64(*min_length),
                    edges: edges.clone(),
                },
            ),
        };
        if tasks.len() < 2 && !matches!(shape, ActivityGoalShape::StartsWithinOffsets { .. }) {
            continue;
        }
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(ActivityGoalObjective::new(
                tasks,
                day_ranges.clone(),
                shape,
                goal.weight,
            )),
        );
    }

    // Resource costs and room changes (plan 69, package C).
    let room_options = |id: &ActivityId| -> RoomOptions {
        let mut options: RoomOptions = fixed_resources
            .get(id)
            .into_iter()
            .flatten()
            .map(|resource| (*resource, None))
            .collect();
        options.extend(
            selected_resources
                .get(id)
                .into_iter()
                .flatten()
                .flatten()
                .map(|(resource, presence)| (*resource, Some(*presence))),
        );
        options
    };
    for goal in &problem.resource_cost_goals {
        let tasks: Vec<RoomOptions> = goal
            .activities
            .iter()
            .map(&room_options)
            .filter(|options| !options.is_empty())
            .collect();
        if tasks.is_empty() {
            continue;
        }
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(ChoiceCostObjective::new(
                "ResourceCost",
                tasks,
                goal.costs.iter().copied().collect(),
                goal.default_cost,
                goal.weight,
            )),
        );
    }
    for goal in &problem.participant_cost_goals {
        let tasks: Vec<Vec<(ParticipantId, Option<VariableId>)>> = goal
            .activities
            .iter()
            .filter_map(|id| selected_participants.get(id))
            .map(|slots| {
                slots
                    .iter()
                    .flatten()
                    .map(|&(participant, presence)| (participant, Some(presence)))
                    .collect()
            })
            .collect();
        if tasks.is_empty() {
            continue;
        }
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(ChoiceCostObjective::new(
                "ParticipantCost",
                tasks,
                goal.costs.iter().copied().collect(),
                goal.default_cost,
                goal.weight,
            )),
        );
    }
    for goal in &problem.room_change_goals {
        let starts: HashMap<VariableId, ActivityId> = variables
            .iter()
            .map(|(id, &(start, _))| (start, *id))
            .collect();
        let tasks: Vec<RoomTask> = tasks_for(goal.entity)
            .into_iter()
            .filter_map(|task| {
                let id = starts.get(&task.start)?;
                Some(RoomTask {
                    start: task.start,
                    duration: task.duration,
                    presence: task.presence,
                    rooms: room_options(id),
                })
            })
            .collect();
        if tasks.len() < 2 {
            continue;
        }
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(RoomChangeObjective::new(
                tasks,
                day_ranges.clone(),
                goal.locations.iter().copied().collect(),
                goal.travel_gap,
                goal.change_weight,
                goal.travel_weight,
            )),
        );
    }

    for goal in &problem.load_limit_goals {
        let tasks = load_tasks_for(
            &expanded_activities,
            &variables,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
            goal.entity,
        );
        if tasks.is_empty() {
            continue;
        }
        builder.add_scored_objective(
            &goal.category,
            score_level(goal.level),
            Arc::new(LoadLimitObjective::new(tasks, goal.limit, goal.weight)),
        );
    }

    // Time preferences: occupancy of one entity measured against valued windows.
    for preference in &problem.time_preferences {
        if preference.windows.is_empty() {
            continue;
        }
        let tasks = load_tasks_for(
            &expanded_activities,
            &variables,
            &fixed_participants,
            &selected_resources,
            &selected_participants,
            preference.entity,
        );
        if tasks.is_empty() {
            continue;
        }
        builder.add_scored_objective(
            &preference.category,
            score_level(preference.level),
            Arc::new(TimePreferenceObjective::new(tasks, &preference.windows)),
        );
    }

    let graph = builder.build().map_err(|model_errors| {
        CompileError::new(model_errors.into_iter().map(|e| e.to_string()).collect())
    })?;

    Ok(InternalCompiled {
        graph,
        activities: expanded_activities
            .into_iter()
            .map(|activity| (activity.id(), activity))
            .collect(),
        variables,
        activity_by_variable,
        selected_resources,
        fixed_resources,
        selected_participants,
        fixed_participants,
        selected_capacity_constraints,
        constraint_entities,
        hole_rules,
        parts,
        participant_collisions,
        participant_conflict_severity: problem.participant_conflict_policy.severity(),
        resource_capacities,
        resource_names: problem
            .resources
            .iter()
            .map(|resource| (resource.id(), resource.name().to_string()))
            .collect(),
        participant_names: problem
            .participants
            .iter()
            .map(|participant| (participant.id(), participant.name().to_string()))
            .collect(),
    })
}

impl InternalCompiled {
    /// Runs `solver` and, next to it, the unit search from the given values; the better of the two
    /// results counts. The searches in `unifier` move one variable at a time and so never move
    /// activities that are tied together.
    pub(crate) fn alongside(
        &self,
        units: Option<&(Placer<'_>, UnifierAssignment)>,
        options: &SolverOptions,
        incumbent: &SharedIncumbent,
        solver: impl FnOnce(&SolverOptions) -> SolveOutcome,
    ) -> SolveOutcome {
        let Some((placer, start)) = units else {
            return solver(options);
        };
        let done = CancellationToken::new();
        let deadline = options.time_limit.map(|limit| Instant::now() + limit);
        let mut outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                let stop = Stop {
                    deadline,
                    cancellation: Some(&done),
                };
                let mut search = UnitSearch::new(placer, placer.split(start), UNIT_SEED);
                if search.persist(&stop) {
                    search.improve(&stop, incumbent);
                }
            });
            let outcome = solver(options);
            done.cancel();
            outcome
        });
        if let Some((assignment, score)) = incumbent.best()
            && outcome
                .solution
                .as_ref()
                .is_none_or(|held| score > held.score)
        {
            outcome.solution = Some(unifier::Solution { assignment, score });
            outcome.status = UnifierSolveStatus::Feasible;
            outcome.best_effort = None;
        }
        outcome
    }

    pub(crate) fn variables_for(&self, activity: ActivityId) -> (VariableId, VariableId) {
        self.variables[&activity]
    }

    pub(crate) fn knows_activity(&self, activity: ActivityId) -> bool {
        self.variables.contains_key(&activity)
    }

    pub(crate) fn check_incremental(
        &self,
        committed: &UnifierAssignment,
        proposed: &[(VariableId, i64)],
    ) -> Vec<Conflict> {
        self.conflicts_from_violations(self.graph.check_incremental(committed, proposed))
    }

    /// The conflicts of the constraints adjacent to `activity`'s time, against `committed` as it
    /// stands — what [`Self::check_incremental`] reports for a move onto the current window,
    /// without copying the assignment.
    pub(crate) fn check_in_place(
        &self,
        committed: &UnifierAssignment,
        activity: ActivityId,
    ) -> Vec<Conflict> {
        let (start, end) = self.variables_for(activity);
        self.conflicts_from_violations(self.graph.check_adjacent(committed, &[start, end]))
    }

    pub(crate) fn assignment_map(&self, solution: &Solution) -> UnifierAssignment {
        let mut assignment = UnifierAssignment::new();
        for item in &solution.assignments {
            if let Some(&(start, end)) = self.variables.get(&item.activity) {
                assignment.insert(start, item.window.start);
                assignment.insert(end, item.window.end);
            }
            let Some(activity) = self.activities.get(&item.activity) else {
                continue;
            };
            if let Some(slots) = self.selected_resources.get(&item.activity) {
                let named = item.resources.iter().copied();
                SlotMatch::resources(activity, slots, named, &self.resource_capacities)
                    .assign_presences(&mut assignment);
            }
            if let Some(slots) = self.selected_participants.get(&item.activity) {
                let named = item.participants.iter().copied();
                SlotMatch::participants(activity, slots, named, &self.fixed_participants)
                    .assign_presences(&mut assignment);
            }
        }
        assignment
    }

    pub(crate) fn check(&self, solution: &Solution) -> SolutionCheck {
        let mut hard_violations = Vec::new();
        let mut warnings = Vec::new();

        let mut assigned = BTreeSet::new();
        for assignment in &solution.assignments {
            hard_violations.extend(self.domain_conflicts(assignment));
            if !assigned.insert(assignment.activity) {
                hard_violations.push(domain_conflict(
                    assignment.activity,
                    "activity is assigned more than once".to_string(),
                ));
            }
        }
        hard_violations.extend(
            self.variables
                .keys()
                .filter(|activity| !assigned.contains(activity))
                .map(|&activity| Conflict {
                    severity: ConflictSeverity::Blocking,
                    constraint_name: "Unassigned".to_string(),
                    involved: vec![activity],
                    entity: Some(EntityRef::Activity(activity)),
                    message: format!("activity {activity} is not assigned"),
                }),
        );

        let assignment = self.assignment_map(solution);
        let proposed = assignment
            .iter()
            .map(|(&variable, &value)| (variable, value));
        for conflict in self.conflicts_from_violations(
            self.graph
                .check_incremental(&UnifierAssignment::new(), &proposed.collect::<Vec<_>>()),
        ) {
            match conflict.severity {
                ConflictSeverity::Blocking => hard_violations.push(conflict),
                ConflictSeverity::Advisory => warnings.push(conflict),
            }
        }

        SolutionCheck {
            is_feasible: hard_violations.is_empty(),
            explanations: hard_violations
                .iter()
                .chain(&warnings)
                .map(|conflict| conflict.message.clone())
                .collect(),
            hard_violations,
            warnings,
            score: self.score_for(&assignment),
            score_components: self.score_components(&assignment),
        }
    }

    /// What is wrong with one assignment taken by itself, which no constraint sees: constraints
    /// speak about the values of variables, not about the domains those values must come from nor
    /// about entities the activity has without a choice.
    ///
    /// An assignment that lists no resources (or no participants) at all says nothing about them;
    /// what the activity requires outright is then taken as given.
    fn domain_conflicts(&self, assignment: &Assignment) -> Vec<Conflict> {
        let id = assignment.activity;
        let Some(activity) = self.activities.get(&id) else {
            return vec![domain_conflict(
                id,
                "solution refers to an activity that is not part of the problem".to_string(),
            )];
        };
        let mut conflicts = Vec::new();
        if !activity.admits(assignment.window) {
            conflicts.push(domain_conflict(
                id,
                "assigned window is outside the activity domain".to_string(),
            ));
        }
        if !assignment.resources.is_empty() {
            let required = self.fixed_resources.get(&id).into_iter().flatten();
            let missing: BTreeSet<_> = required
                .filter(|resource| !assignment.resources.contains(resource))
                .collect();
            conflicts.extend(missing.into_iter().map(|resource| {
                domain_conflict(
                    id,
                    format!(
                        "required resource {} is not assigned",
                        self.resource_names[resource]
                    ),
                )
            }));
        }
        if !assignment.participants.is_empty() {
            let exact = self.fixed_participants.get(&id).into_iter().flatten();
            let missing: BTreeSet<_> = activity
                .participants()
                .iter()
                .chain(exact)
                .filter(|participant| !assignment.participants.contains(participant))
                .collect();
            conflicts.extend(missing.into_iter().map(|participant| {
                domain_conflict(
                    id,
                    format!(
                        "required participant {} is not assigned",
                        self.participant_names[participant]
                    ),
                )
            }));
        }
        conflicts
    }

    pub(crate) fn score_for(&self, assignment: &UnifierAssignment) -> Score {
        score_from_unifier(ScoreCalculator.calculate_score(&self.graph, assignment))
    }

    pub(crate) fn score_components(&self, assignment: &UnifierAssignment) -> Vec<ScoreComponent> {
        self.graph
            .objectives()
            .iter()
            .map(|objective| ScoreComponent {
                category: objective.category().to_string(),
                level: public_score_level(objective.level()),
                value: objective.evaluate(assignment),
                activity: if is_problem_level_objective(objective.as_ref()) {
                    None
                } else {
                    objective
                        .scope()
                        .iter()
                        .find_map(|variable| self.activity_by_variable.get(variable).copied())
                },
            })
            .collect()
    }

    /// Turns a search outcome into a [`SolveResult`] — and refuses to pass on a schedule that
    /// does not hold this crate's own hard constraints.
    ///
    /// The search reports what it believes about the assignment it returns, and that belief has
    /// been wrong: a portfolio once reported success on a schedule breaking 83 hard rules,
    /// because each layer trusted the one below it. This crate owns the model, so it is the one
    /// that has to look, and it looks on every run — one pass over the constraints, against a
    /// search that just spent seconds over millions of nodes.
    pub(crate) fn solve_result(&self, outcome: SolveOutcome) -> SolveResult {
        let mut statistics = SolveStatistics {
            nodes_expanded: outcome.statistics.nodes_expanded,
            elapsed_millis: outcome.statistics.elapsed.as_millis(),
            optimal: matches!(outcome.status, UnifierSolveStatus::Optimal),
        };
        let status = match outcome.status {
            UnifierSolveStatus::Optimal | UnifierSolveStatus::Feasible => SolveStatus::Feasible,
            UnifierSolveStatus::Infeasible => SolveStatus::Infeasible,
            UnifierSolveStatus::Aborted(reason) => SolveStatus::Aborted(abort_reason(reason)),
        };
        if let Some(solution) = &outcome.solution
            && !self.holds_hard_constraints(&solution.assignment)
        {
            // Whatever the search claimed about this assignment, it is not a schedule. Nothing
            // is known about the problem itself either, so neither `Feasible` nor `Infeasible`
            // would be honest, and an optimum that violates the rules is not an optimum.
            statistics.optimal = false;
            // Withheld as a schedule, kept as an answer: this is the closest complete
            // assignment the search produced, and the caller has a right to see how close.
            let best_effort = outcome
                .solution
                .map(|solution| self.public_solution(solution));
            return SolveResult {
                status: SolveStatus::Aborted(AbortReason::RejectedSolution),
                solution: None,
                best_effort,
                statistics,
            };
        }

        // `unifier` fills `best_effort` only while it has no solution of its own, so the two
        // cannot both arrive here — the `if let` below leaves it `None` whenever a schedule
        // exists.
        let best_effort = outcome
            .best_effort
            .map(|solution| self.public_solution(solution));
        let solution = outcome
            .solution
            .map(|solution| self.public_solution(solution));

        SolveResult {
            status,
            solution,
            best_effort,
            statistics,
        }
    }

    /// Whether `assignment` covers the model and breaks none of its hard constraints.
    ///
    /// Judged on the search's own assignment rather than on the [`Solution`] handed to callers:
    /// it is what the search made its claim about, and it needs no mapping back.
    fn holds_hard_constraints(&self, assignment: &UnifierAssignment) -> bool {
        self.graph
            .variables()
            .keys()
            .all(|variable| assignment.contains_key(variable))
            && ScoreCalculator
                .calculate_score(&self.graph, assignment)
                .is_feasible()
    }

    fn public_solution(&self, solution: unifier::Solution) -> Solution {
        let mut assignments =
            self.activities
                .values()
                .map(|activity| {
                    let (start, _) = self.variables[&activity.id()];
                    let start_value = solution.assignment[&start];
                    let mut assignment = Assignment::new(
                        activity.id(),
                        TimeWindow::new(
                            start_value,
                            start_value.saturating_add(duration_as_i64(activity.duration())),
                        ),
                    );
                    if let Some(resources) = self.fixed_resources.get(&activity.id()) {
                        assignment.resources.extend(resources);
                    }
                    if let Some(slots) = self.selected_resources.get(&activity.id()) {
                        assignment
                            .resources
                            .extend(slots.iter().flatten().filter_map(|&(resource, presence)| {
                                (solution.assignment.get(&presence) == Some(&1)).then_some(resource)
                            }));
                    }
                    assignment.resources.sort_unstable();
                    assignment.resources.dedup();
                    assignment
                        .participants
                        .extend(activity.participants().iter().copied());
                    if let Some(participants) = self.fixed_participants.get(&activity.id()) {
                        assignment.participants.extend(participants);
                    }
                    if let Some(slots) = self.selected_participants.get(&activity.id()) {
                        assignment
                            .participants
                            .extend(slots.iter().flatten().filter_map(
                                |&(participant, presence)| {
                                    (solution.assignment.get(&presence) == Some(&1))
                                        .then_some(participant)
                                },
                            ));
                    }
                    assignment.participants.sort_unstable();
                    assignment.participants.dedup();
                    assignment
                })
                .collect::<Vec<_>>();
        assignments.sort_by_key(|assignment| assignment.activity);
        Solution {
            assignments,
            score: score_from_unifier(solution.score),
            score_components: self.score_components(&solution.assignment),
        }
    }

    fn conflicts_from_violations(&self, violations: Vec<ConstraintViolation>) -> Vec<Conflict> {
        violations
            .into_iter()
            .map(|violation| {
                let entity = self
                    .constraint_entities
                    .get(&violation.constraint_id)
                    .copied();
                let is_collision = self
                    .participant_collisions
                    .contains(&violation.constraint_id);
                let (severity, entity_name) = match entity {
                    Some(EntityRef::Participant(id)) => (
                        if is_collision {
                            self.participant_conflict_severity
                        } else {
                            ConflictSeverity::Blocking
                        },
                        self.participant_names.get(&id).map(String::as_str),
                    ),
                    Some(EntityRef::Resource(id)) => (
                        ConflictSeverity::Blocking,
                        self.resource_names.get(&id).map(String::as_str),
                    ),
                    _ => (ConflictSeverity::Blocking, None),
                };
                let mut involved: Vec<ActivityId> = violation
                    .involved
                    .iter()
                    .filter_map(|variable| self.activity_by_variable.get(variable).copied())
                    .collect();
                involved.sort_unstable();
                involved.dedup();
                let message = entity_name.map_or(violation.message.clone(), |name| {
                    format!("{name}: {}", violation.message)
                });
                Conflict {
                    severity,
                    constraint_name: violation.constraint_name,
                    involved,
                    entity,
                    message,
                }
            })
            .collect()
    }
}

/// A blocking complaint about one assignment itself, not about a constraint between several.
fn domain_conflict(activity: ActivityId, message: String) -> Conflict {
    Conflict {
        severity: ConflictSeverity::Blocking,
        constraint_name: "ActivityDomain".to_string(),
        involved: vec![activity],
        entity: Some(EntityRef::Activity(activity)),
        message,
    }
}

fn validate_input(problem: &SchedulingProblem) -> Vec<String> {
    let resource_ids: BTreeMap<_, _> = problem
        .resources
        .iter()
        .map(|resource| (resource.id(), resource))
        .collect();
    let participant_ids: BTreeSet<_> = problem.participants.iter().map(Participant::id).collect();
    let group_ids: BTreeSet<_> = problem
        .participant_groups
        .iter()
        .map(|group| group.id)
        .collect();
    let pool_ids: BTreeMap<_, _> = problem
        .resource_pools
        .iter()
        .map(|pool| (pool.id, pool))
        .collect();
    let participant_pool_ids: BTreeMap<_, _> = problem
        .participant_pools
        .iter()
        .map(|pool| (pool.id, pool))
        .collect();
    let mut errors = Vec::new();
    let mut seen_resources = BTreeSet::new();
    for resource in &problem.resources {
        if !seen_resources.insert(resource.id()) {
            errors.push(format!("duplicate resource id {}", resource.id()));
        }
        if resource.capacity() == 0 {
            errors.push(format!("resource {} has zero capacity", resource.id()));
        }
    }
    let mut seen_participants = BTreeSet::new();
    for participant in &problem.participants {
        if !seen_participants.insert(participant.id()) {
            errors.push(format!("duplicate participant id {}", participant.id()));
        }
        if participant
            .day_bounds()
            .iter()
            .flat_map(DayBounds::pauses)
            .any(|pause| pause.end < pause.start)
        {
            errors.push(format!(
                "participant {} has a pause that ends before it starts",
                participant.id()
            ));
        }
    }
    for membership in &problem.group_memberships {
        if !group_ids.contains(&membership.group) {
            errors.push(format!("unknown participant group {}", membership.group));
        }
        match membership.member {
            GroupMember::Participant(id) if !participant_ids.contains(&id) => {
                errors.push(format!("unknown participant {id} in group membership"));
            }
            GroupMember::Group(id) if !group_ids.contains(&id) => {
                errors.push(format!("unknown subgroup {id}"));
            }
            _ => {}
        }
    }
    for pool in &problem.resource_pools {
        for resource in &pool.resources {
            if !resource_ids.contains_key(resource) {
                errors.push(format!(
                    "pool {} references unknown resource {resource}",
                    pool.id
                ));
            }
        }
    }
    for pool in &problem.participant_pools {
        for participant in &pool.participants {
            if !participant_ids.contains(participant) {
                errors.push(format!(
                    "participant pool {} references unknown participant {participant}",
                    pool.id
                ));
            }
        }
    }
    let mut seen_activities = BTreeSet::new();
    for activity in &problem.activities {
        if !seen_activities.insert(activity.id()) {
            errors.push(format!("duplicate activity id {}", activity.id()));
        }
        let window_duration = activity.allowed_window().duration();
        if !activity.allowed_window().is_valid()
            || window_duration.is_none_or(|duration| duration < activity.duration())
            || activity.duration() == 0
        {
            errors.push(format!(
                "activity {} has an invalid time window",
                activity.id()
            ));
        }
        for group in activity.participant_groups() {
            if !group_ids.contains(group) {
                errors.push(format!(
                    "activity {} references unknown group {group}",
                    activity.id()
                ));
            }
        }
        for requirement in activity.requirements() {
            if requirement.units() == 0 {
                errors.push(format!(
                    "activity {} has a zero-unit resource requirement",
                    activity.id()
                ));
            }
            if let Some(resource) = requirement.exact_resource()
                && !resource_ids.contains_key(&resource)
            {
                errors.push(format!(
                    "activity {} requires unknown resource {resource}",
                    activity.id()
                ));
            }
            if let Some(pool) = requirement.pool()
                && !pool_ids.contains_key(&pool)
            {
                errors.push(format!(
                    "activity {} references unknown pool {pool}",
                    activity.id()
                ));
            }
            if resolve_requirement(problem, requirement).is_empty() {
                errors.push(format!(
                    "activity {} has no matching resource for a requirement",
                    activity.id()
                ));
            }
        }
        // Exact requirements are not filtered by capacity like flexible ones, and a resource with
        // capacity 1 is compiled to a plain no-overlap that never looks at the units.
        let mut exact_demand: BTreeMap<(ResourceId, &str), u32> = BTreeMap::new();
        for requirement in activity.requirements() {
            if let Some(resource) = requirement.exact_resource() {
                let demand = exact_demand
                    .entry((resource, requirement.dimension()))
                    .or_default();
                *demand = demand.saturating_add(requirement.units());
            }
        }
        for ((id, dimension), demand) in exact_demand {
            let Some(resource) = resource_ids.get(&id) else {
                continue;
            };
            let capacity = resource.capacities().get(dimension).copied().unwrap_or(0);
            // A resource with no capacity at all is already reported above.
            if demand > capacity && resource.capacity() > 0 {
                errors.push(format!(
                    "activity {} requires {demand} {dimension} of resource {id}, which has \
                     {capacity}",
                    activity.id()
                ));
            }
        }
        for participant in activity.participants() {
            if !participant_ids.contains(participant) {
                errors.push(format!(
                    "activity {} references unknown participant {participant}",
                    activity.id()
                ));
            }
        }
        for participant in activity.presence_of() {
            if !participant_ids.contains(participant) {
                errors.push(format!(
                    "activity {} requires the presence of unknown participant {participant}",
                    activity.id()
                ));
            }
        }
        for requirement in activity.participant_requirements() {
            if let Some(participant) = requirement.exact_participant()
                && !participant_ids.contains(&participant)
            {
                errors.push(format!(
                    "activity {} requires unknown participant {participant}",
                    activity.id()
                ));
            }
            if let Some(pool) = requirement.pool()
                && !participant_pool_ids.contains_key(&pool)
            {
                errors.push(format!(
                    "activity {} references unknown participant pool {pool}",
                    activity.id()
                ));
            }
            if resolve_participant_requirement(problem, requirement).is_empty() {
                errors.push(format!(
                    "activity {} has no matching participant for a requirement",
                    activity.id()
                ));
            }
        }
    }
    if let Some(template) = &problem.schedule_template {
        if template.cycle_length <= 0 {
            errors.push("schedule template cycle length must be positive".to_string());
        }
        if template.allowed_starts().is_empty() {
            errors.push("schedule template must contain at least one slot".to_string());
        }
    }
    for rule in &problem.score_rules {
        if !seen_activities.contains(&rule.activity) {
            errors.push(format!(
                "score rule references unknown activity {}",
                rule.activity
            ));
        }
        if rule.weight <= 0 {
            errors.push(format!(
                "score rule '{}' must have a positive weight",
                rule.category
            ));
        }
    }
    for relation in &problem.relations {
        if !seen_activities.contains(&relation.first) {
            errors.push(format!(
                "activity relation references unknown activity {}",
                relation.first
            ));
        }
        if !seen_activities.contains(&relation.second) {
            errors.push(format!(
                "activity relation references unknown activity {}",
                relation.second
            ));
        }
        if relation.first == relation.second {
            errors.push(format!(
                "activity relation cannot relate activity {} to itself",
                relation.first
            ));
        }
    }
    for load in &problem.maximum_daily_loads {
        match load.entity {
            EntityRef::Resource(resource) if !resource_ids.contains_key(&resource) => errors.push(
                format!("maximum daily load references unknown resource {resource}"),
            ),
            EntityRef::Participant(participant) if !participant_ids.contains(&participant) => {
                errors.push(format!(
                    "maximum daily load references unknown participant {participant}"
                ));
            }
            EntityRef::Activity(activity) => errors.push(format!(
                "maximum daily load must reference a resource or participant, not activity {activity}"
            )),
            _ => {}
        }
    }
    // Plan 69, package A: every entity a day rule or goal names must exist.
    let mut named: Vec<(EntityRef, &str)> = Vec::new();
    named.extend(
        problem
            .day_rules
            .iter()
            .map(|rule| (rule.entity, "day rule")),
    );
    named.extend(
        problem
            .isolated_block_goals
            .iter()
            .map(|goal| (goal.entity, "isolated block goal")),
    );
    for goal in &problem.joint_presence_goals {
        named.push((goal.anchor, "joint presence goal"));
        named.push((goal.companion, "joint presence goal"));
    }
    for goal in &problem.concurrent_free_goals {
        named.extend(
            goal.entities
                .iter()
                .map(|&entity| (entity, "concurrent free goal")),
        );
    }
    for (entity, label) in named {
        match entity {
            EntityRef::Resource(resource) if !resource_ids.contains_key(&resource) => {
                errors.push(format!("{label} references unknown resource {resource}"));
            }
            EntityRef::Participant(participant) if !participant_ids.contains(&participant) => {
                errors.push(format!(
                    "{label} references unknown participant {participant}"
                ));
            }
            EntityRef::Activity(activity) => errors.push(format!(
                "{label} must reference a resource or participant, not activity {activity}"
            )),
            _ => {}
        }
    }
    for preference in &problem.time_preferences {
        match preference.entity {
            EntityRef::Resource(resource) if !resource_ids.contains_key(&resource) => errors.push(
                format!("time preference references unknown resource {resource}"),
            ),
            EntityRef::Participant(participant) if !participant_ids.contains(&participant) => {
                errors.push(format!(
                    "time preference references unknown participant {participant}"
                ));
            }
            _ => {}
        }
        if preference
            .windows
            .iter()
            .any(|(window, _)| window.end < window.start)
        {
            errors.push("time preference window ends before it starts".to_string());
        }
    }
    for minimum_break in &problem.minimum_breaks {
        match minimum_break.entity {
            EntityRef::Resource(resource) if !resource_ids.contains_key(&resource) => errors.push(
                format!("minimum break references unknown resource {resource}"),
            ),
            EntityRef::Participant(participant) if !participant_ids.contains(&participant) => {
                errors.push(format!(
                    "minimum break references unknown participant {participant}"
                ));
            }
            EntityRef::Activity(activity) => errors.push(format!(
                "minimum break must reference a resource or participant, not activity {activity}"
            )),
            _ => {}
        }
    }
    errors
}

fn resolve_requirement(
    problem: &SchedulingProblem,
    requirement: &ResourceRequirement,
) -> Vec<ResourceId> {
    if let Some(resource) = requirement.exact_resource() {
        return vec![resource];
    }
    let pool_members = requirement.pool().and_then(|pool_id| {
        problem
            .resource_pools
            .iter()
            .find(|pool| pool.id == pool_id)
            .map(|pool| pool.resources.iter().copied().collect::<BTreeSet<_>>())
    });
    problem
        .resources
        .iter()
        .filter(|resource| {
            requirement
                .resource_type()
                .is_none_or(|kind| resource.resource_type() == kind)
                && requirement.fits_capacity_of(resource)
                && requirement
                    .required_features()
                    .is_subset(resource.features())
                && (requirement.candidates().is_empty()
                    || requirement.candidates().contains(&resource.id()))
        })
        .filter(|resource| {
            pool_members
                .as_ref()
                .is_none_or(|members| members.contains(&resource.id()))
        })
        .map(Resource::id)
        .collect()
}

pub(crate) fn resolve_participant_requirement(
    problem: &SchedulingProblem,
    requirement: &ParticipantRequirement,
) -> Vec<ParticipantId> {
    if let Some(participant) = requirement.exact_participant() {
        return vec![participant];
    }
    let pool_members = requirement.pool().and_then(|pool_id| {
        problem
            .participant_pools
            .iter()
            .find(|pool| pool.id == pool_id)
            .map(|pool| pool.participants.iter().copied().collect::<BTreeSet<_>>())
    });
    problem
        .participants
        .iter()
        .filter(|participant| {
            requirement.candidates().is_empty()
                || requirement.candidates().contains(&participant.id())
        })
        .filter(|participant| {
            pool_members
                .as_ref()
                .is_none_or(|members| members.contains(&participant.id()))
        })
        .map(Participant::id)
        .collect()
}

/// Restricts `start` to avoid `resource`'s unavailable ranges (AllowedTime), unconditionally —
/// for use where `resource` is guaranteed to be booked for the activity.
fn apply_resource_calendar(
    builder: &mut ModelBuilder,
    problem: &SchedulingProblem,
    start: VariableId,
    resource: ResourceId,
    duration: i64,
) -> Option<ConstraintId> {
    let found = problem
        .resources
        .iter()
        .find(|candidate| candidate.id() == resource)?;
    let ranges = forbidden_start_ranges(
        found.unavailable_ranges(),
        found.blocked_windows(),
        duration,
    );
    (!ranges.is_empty()).then(|| builder.add_calendar(start, &ranges))
}

/// Restricts `start` to avoid `participant`'s unavailable ranges (Availability), unconditionally —
/// for use where `participant` is guaranteed to attend the activity.
fn apply_participant_calendar(
    builder: &mut ModelBuilder,
    problem: &SchedulingProblem,
    start: VariableId,
    participant: ParticipantId,
    duration: i64,
) -> Option<ConstraintId> {
    let found = problem
        .participants
        .iter()
        .find(|candidate| candidate.id() == participant)?;
    let ranges = forbidden_start_ranges(
        found.unavailable_ranges(),
        found.blocked_windows(),
        duration,
    );
    (!ranges.is_empty()).then(|| builder.add_calendar(start, &ranges))
}

/// Restricts `start` to avoid `resource`'s unavailable ranges (AllowedTime), but only if
/// `resource` is the one actually selected for the activity (`presence`).
fn apply_optional_resource_calendar(
    builder: &mut ModelBuilder,
    problem: &SchedulingProblem,
    start: VariableId,
    resource: ResourceId,
    presence: VariableId,
    duration: i64,
) -> Option<ConstraintId> {
    let found = problem
        .resources
        .iter()
        .find(|candidate| candidate.id() == resource)?;
    let ranges = forbidden_start_ranges(
        found.unavailable_ranges(),
        found.blocked_windows(),
        duration,
    );
    (!ranges.is_empty()).then(|| {
        let forbidden = ranges
            .iter()
            .flat_map(|&(range_start, range_end)| range_start..=range_end);
        builder.add_optional(Arc::new(ForbiddenValues::new(start, forbidden)), presence)
    })
}

/// Restricts `start` to avoid `participant`'s unavailable ranges (Availability), but only if
/// `participant` is the one actually selected for the activity (`presence`).
fn apply_optional_participant_calendar(
    builder: &mut ModelBuilder,
    problem: &SchedulingProblem,
    start: VariableId,
    participant: ParticipantId,
    presence: VariableId,
    duration: i64,
) -> Option<ConstraintId> {
    let found = problem
        .participants
        .iter()
        .find(|candidate| candidate.id() == participant)?;
    let ranges = forbidden_start_ranges(
        found.unavailable_ranges(),
        found.blocked_windows(),
        duration,
    );
    (!ranges.is_empty()).then(|| {
        let forbidden = ranges
            .iter()
            .flat_map(|&(range_start, range_end)| range_start..=range_end);
        builder.add_optional(Arc::new(ForbiddenValues::new(start, forbidden)), presence)
    })
}

/// The start slots an entity's unavailability forbids, as inclusive ranges: the ranges themselves
/// (start semantics) plus every start that would *occupy* a blocked window of this `duration`.
fn forbidden_start_ranges(
    unavailable: &[(i64, i64)],
    blocked: &[TimeWindow],
    duration: i64,
) -> Vec<(i64, i64)> {
    let mut ranges = unavailable.to_vec();
    ranges.extend(
        blocked
            .iter()
            .map(|window| window.blocked_starts(duration))
            .filter(|starts| !starts.is_empty())
            .map(|starts| (*starts.start(), *starts.end())),
    );
    ranges
}

fn expand_group_participants(
    problem: &SchedulingProblem,
    errors: &mut Vec<String>,
) -> Vec<Activity> {
    let memberships: BTreeMap<ParticipantGroupId, Vec<GroupMember>> = problem
        .participant_groups
        .iter()
        .map(|group| {
            (
                group.id,
                problem
                    .group_memberships
                    .iter()
                    .filter(|membership| membership.group == group.id)
                    .map(|membership| membership.member)
                    .collect(),
            )
        })
        .collect();
    problem
        .activities
        .iter()
        .map(|activity| {
            let mut expanded = activity.clone();
            let mut participants = activity
                .participants()
                .iter()
                .copied()
                .collect::<BTreeSet<_>>();
            for group in activity.participant_groups() {
                expand_group(
                    *group,
                    &memberships,
                    &mut BTreeSet::new(),
                    &mut participants,
                    errors,
                );
            }
            for participant in participants {
                if !expanded.participants().contains(&participant) {
                    expanded = expanded.with_participant(participant);
                }
            }
            expanded
        })
        .collect()
}

fn expand_group(
    group: ParticipantGroupId,
    memberships: &BTreeMap<ParticipantGroupId, Vec<GroupMember>>,
    visiting: &mut BTreeSet<ParticipantGroupId>,
    participants: &mut BTreeSet<ParticipantId>,
    errors: &mut Vec<String>,
) {
    if !visiting.insert(group) {
        errors.push(format!("participant group cycle contains {group}"));
        return;
    }
    for member in memberships.get(&group).into_iter().flatten() {
        match member {
            GroupMember::Participant(participant) => {
                participants.insert(*participant);
            }
            GroupMember::Group(subgroup) => {
                expand_group(*subgroup, memberships, visiting, participants, errors);
            }
        }
    }
    visiting.remove(&group);
}

#[derive(Debug, Clone)]
struct RuleObjective {
    variable: VariableId,
    rule: ScoreRule,
    scope: [VariableId; 1],
    /// The period buckets, for rules that speak about a position *inside* a bucket.
    buckets: Arc<Vec<BucketRange>>,
}

impl RuleObjective {
    fn new(variable: VariableId, rule: ScoreRule, buckets: Arc<Vec<BucketRange>>) -> Self {
        Self {
            variable,
            rule,
            scope: [variable],
            buckets,
        }
    }

    /// Whether `value`'s offset from the start of its bucket lies in `[from, to)`. A value in no
    /// bucket is never in the preferred stretch.
    fn within_bucket(&self, value: i64, from: i64, to: i64) -> bool {
        self.buckets
            .iter()
            .find(|range| range.start <= value && value < range.end)
            .is_some_and(|range| (from..to).contains(&(value - range.start)))
    }

    fn contribution(&self, value: i64) -> i64 {
        match self.rule.kind {
            ScoreRuleKind::PreferWithinBucket {
                start_offset,
                end_offset,
            } => {
                if self.within_bucket(value, start_offset, end_offset) {
                    0
                } else {
                    self.rule.weight.saturating_neg()
                }
            }
            ScoreRuleKind::AvoidWithinBucket {
                start_offset,
                end_offset,
            } => {
                if self.within_bucket(value, start_offset, end_offset) {
                    self.rule.weight.saturating_neg()
                } else {
                    0
                }
            }
            ScoreRuleKind::PreferWindow(window) => {
                if window.start <= value && value < window.end {
                    0
                } else {
                    self.rule.weight.saturating_neg()
                }
            }
            ScoreRuleKind::KeepStart(start) => {
                if value == start {
                    0
                } else {
                    self.rule.weight.saturating_neg()
                }
            }
        }
    }
}

impl Objective for RuleObjective {
    fn name(&self) -> &str {
        "ScheduleScoreRule"
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        assignment
            .get(&self.variable)
            .map_or(0, |&value| self.contribution(value))
    }

    fn optimistic_bound(&self, domains: &HashMap<VariableId, Domain>) -> i64 {
        domains.get(&self.variable).map_or(0, |domain| {
            let can_avoid_penalty = match self.rule.kind {
                ScoreRuleKind::PreferWindow(window) => domain.min().is_some_and(|min| {
                    domain
                        .max()
                        .is_some_and(|max| min < window.end && max >= window.start)
                }),
                ScoreRuleKind::KeepStart(start) => domain.contains(start),
                ScoreRuleKind::PreferWithinBucket {
                    start_offset,
                    end_offset,
                } => domain
                    .values()
                    .into_iter()
                    .any(|value| self.within_bucket(value, start_offset, end_offset)),
                ScoreRuleKind::AvoidWithinBucket {
                    start_offset,
                    end_offset,
                } => domain
                    .values()
                    .into_iter()
                    .any(|value| !self.within_bucket(value, start_offset, end_offset)),
            };
            if can_avoid_penalty {
                0
            } else {
                self.rule.weight.saturating_neg()
            }
        })
    }
}

/// Attaches the baseline-stability preferences and frozen domains of a stable repair (plan 31,
/// E0.2): each presence variable gets a `Strong` "stay at the baseline value" objective, and every
/// frozen activity has its time and selection variables narrowed to the baseline values.
#[allow(clippy::too_many_arguments)]
fn apply_stability(
    builder: &mut ModelBuilder,
    stability: &StabilityBaseline,
    activities: &[Activity],
    variables: &BTreeMap<ActivityId, (VariableId, VariableId)>,
    fixed_participants: &BTreeMap<ActivityId, Vec<ParticipantId>>,
    selected_resources: &Slots<ResourceId>,
    selected_participants: &Slots<ParticipantId>,
    resource_capacities: &BTreeMap<ResourceId, u32>,
) {
    for (activity, baseline) in &stability.assignments {
        let Some(&(start, end)) = variables.get(activity) else {
            continue;
        };
        let model = activities
            .iter()
            .find(|candidate| candidate.id() == *activity)
            .expect("compiled activity exists");
        let mut selections: Vec<(VariableId, i64)> = Vec::new();
        if let Some(slots) = selected_resources.get(activity) {
            let named = baseline.resources.iter().copied();
            let taken = SlotMatch::resources(model, slots, named, resource_capacities).closest();
            selections.extend(baseline_values(slots, &taken));
        }
        if let Some(slots) = selected_participants.get(activity) {
            let named = baseline.participants.iter().copied();
            let taken = SlotMatch::participants(model, slots, named, fixed_participants).closest();
            selections.extend(baseline_values(slots, &taken));
        }
        for &(presence, value) in &selections {
            builder.add_scored_objective(
                "stability",
                score_level(ScoreLevel::Strong),
                Arc::new(PresenceObjective::new(
                    presence,
                    value,
                    stability.assignment_change_penalty,
                )),
            );
        }
        if !stability.frozen.contains(activity) {
            continue;
        }
        builder.add_allowed_values(start, [baseline.start]);
        builder.add_allowed_values(
            end,
            [baseline
                .start
                .saturating_add(duration_as_i64(model.duration()))],
        );
        for (presence, value) in selections {
            builder.add_allowed_values(presence, [value]);
        }
    }
}

/// The value each presence variable of `slots` has when slot `i` takes `taken[i]`.
fn baseline_values<T: Copy + PartialEq>(
    slots: &[Vec<(T, VariableId)>],
    taken: &[Option<T>],
) -> Vec<(VariableId, i64)> {
    slots
        .iter()
        .zip(taken)
        .flat_map(|(slot, taken)| {
            slot.iter()
                .map(move |&(candidate, presence)| (presence, i64::from(*taken == Some(candidate))))
        })
        .collect()
}

/// Penalises a presence variable that leaves its baseline value (plan 31, E0.2) — the
/// assignment-side analogue of [`RuleObjective`]'s `KeepStart`.
#[derive(Debug, Clone)]
struct PresenceObjective {
    variable: VariableId,
    target: i64,
    weight: i64,
    scope: [VariableId; 1],
}

impl PresenceObjective {
    fn new(variable: VariableId, target: i64, weight: i64) -> Self {
        Self {
            variable,
            target,
            weight,
            scope: [variable],
        }
    }
}

impl Objective for PresenceObjective {
    fn name(&self) -> &str {
        "StabilityAssignment"
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        if assignment.get(&self.variable) == Some(&self.target) {
            0
        } else {
            self.weight.saturating_neg()
        }
    }

    fn optimistic_bound(&self, domains: &HashMap<VariableId, Domain>) -> i64 {
        if domains
            .get(&self.variable)
            .is_some_and(|domain| domain.contains(self.target))
        {
            0
        } else {
            self.weight.saturating_neg()
        }
    }
}

#[derive(Debug, Clone)]
struct SelectedTask {
    start: VariableId,
    duration: i64,
    demand: u32,
    presence: Option<VariableId>,
}

#[derive(Debug, Clone)]
struct SelectedResourceCapacity {
    tasks: Vec<SelectedTask>,
    capacity: u32,
    scope: Vec<VariableId>,
}

impl SelectedResourceCapacity {
    fn new(tasks: Vec<SelectedTask>, capacity: u32) -> Self {
        let mut scope = Vec::new();
        for task in &tasks {
            scope.push(task.start);
            if let Some(presence) = task.presence {
                scope.push(presence);
            }
        }
        scope.sort_unstable();
        scope.dedup();
        Self {
            tasks,
            capacity,
            scope,
        }
    }

    fn overloaded(&self, assignment: &HashMap<VariableId, i64>) -> bool {
        let mut events = self
            .tasks
            .iter()
            .filter_map(|task| {
                if task
                    .presence
                    .is_some_and(|presence| assignment.get(&presence) != Some(&1))
                {
                    return None;
                }
                let start = *assignment.get(&task.start)?;
                Some((
                    (start, i64::from(task.demand)),
                    (start.saturating_add(task.duration), -i64::from(task.demand)),
                ))
            })
            .flat_map(|(start, end)| [start, end])
            .collect::<Vec<_>>();
        events.sort_unstable();
        let mut load = 0i64;
        events.into_iter().any(|(_, delta)| {
            load = load.saturating_add(delta);
            load > i64::from(self.capacity)
        })
    }

    /// How far the resource is overloaded, and which tasks take part. Every unit of demand
    /// above capacity counts once, so two clashes cost more than one — what a local search
    /// needs to tell a better assignment from a worse one inside an already broken resource.
    /// The involved starts are those of tasks running while the resource is over capacity.
    fn overload(&self, assignment: &HashMap<VariableId, i64>) -> (u32, Vec<VariableId>) {
        let mut events = self.events(assignment, None);
        events.sort_unstable();
        let mut involved = Vec::new();
        let excess = self.sweep(&events, Some(&mut involved));
        involved.sort_unstable();
        involved.dedup();
        (excess, involved)
    }

    /// `(time, delta, task)` per present, assigned task — except those starting at `skip`. At
    /// equal times ends sort before starts, as in [`Self::overloaded`].
    fn events(
        &self,
        assignment: &HashMap<VariableId, i64>,
        skip: Option<VariableId>,
    ) -> Vec<(i64, i64, usize)> {
        let mut events = Vec::with_capacity(self.tasks.len() * 2);
        for (index, task) in self.tasks.iter().enumerate() {
            if Some(task.start) == skip
                || task
                    .presence
                    .is_some_and(|presence| assignment.get(&presence) != Some(&1))
            {
                continue;
            }
            let Some(&start) = assignment.get(&task.start) else {
                continue;
            };
            let demand = i64::from(task.demand);
            events.push((start, demand, index));
            events.push((start.saturating_add(task.duration), -demand, index));
        }
        events
    }

    /// Every unit of demand above capacity over sorted `events`; with `involved`, also the starts
    /// of the tasks running while the resource is over capacity.
    fn sweep(
        &self,
        events: &[(i64, i64, usize)],
        mut involved: Option<&mut Vec<VariableId>>,
    ) -> u32 {
        let capacity = i64::from(self.capacity);
        let mut load = 0i64;
        let mut active: Vec<usize> = Vec::new();
        let mut excess = 0i64;
        for &(_, delta, index) in events {
            load = load.saturating_add(delta);
            if delta < 0 {
                if involved.is_some() {
                    active.retain(|&running| running != index);
                }
                continue;
            }
            if let Some(involved) = involved.as_deref_mut() {
                active.push(index);
                if delta > 0 && load > capacity {
                    involved.extend(active.iter().map(|&running| self.tasks[running].start));
                }
            }
            if delta > 0 && load > capacity {
                excess = excess.saturating_add((load - capacity).min(delta));
            }
        }
        u32::try_from(excess).unwrap_or(u32::MAX)
    }

    fn explain_pessimistic(&self, assignment: &UnifierAssignment) -> Option<Explanation> {
        let mut pessimistic = assignment.clone();
        for task in &self.tasks {
            if let Some(presence) = task.presence {
                pessimistic.entry(presence).or_insert(1);
            }
        }
        self.overloaded(&pessimistic).then(|| Explanation {
            constraint_name: "AlternativeResourceCapacity",
            involved: self.scope.clone(),
            message: format!(
                "capacity {} is insufficient for the unresolved alternatives",
                self.capacity
            ),
        })
    }
}

impl Constraint for SelectedResourceCapacity {
    fn name(&self) -> &str {
        "AlternativeResourceCapacity"
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn is_satisfied(&self, assignment: &HashMap<VariableId, i64>) -> bool {
        !self.overloaded(assignment)
    }

    fn violations(&self, assignment: &HashMap<VariableId, i64>) -> u32 {
        let mut events = self.events(assignment, None);
        events.sort_unstable();
        self.sweep(&events, None)
    }

    /// The other tasks' events are read and sorted once per move; per candidate only the moved
    /// tasks' events are merged in and swept. A move of a presence variable has no such shortcut.
    fn move_violations<'s>(
        &'s self,
        assignment: &HashMap<VariableId, i64>,
        var: VariableId,
    ) -> Option<Box<dyn Fn(i64) -> u32 + 's>> {
        if self.tasks.iter().any(|task| task.presence == Some(var)) {
            return None;
        }
        let mut base = self.events(assignment, Some(var));
        base.sort_unstable();
        let moved: Vec<(usize, i64, i64)> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| {
                task.start == var
                    && !task
                        .presence
                        .is_some_and(|presence| assignment.get(&presence) != Some(&1))
            })
            .map(|(index, task)| (index, task.duration, i64::from(task.demand)))
            .collect();
        Some(Box::new(move |value| {
            let mut events = base.clone();
            for &(index, duration, demand) in &moved {
                for event in [
                    (value, demand, index),
                    (value.saturating_add(duration), -demand, index),
                ] {
                    let at = events.partition_point(|existing| *existing < event);
                    events.insert(at, event);
                }
            }
            self.sweep(&events, None)
        }))
    }

    /// Names the clashing tasks, not the whole scope: a resource carries every activity that
    /// may use it, and a repair that picks from all of them mostly moves an uninvolved one.
    fn explain(&self, assignment: &UnifierAssignment) -> Option<Explanation> {
        let (excess, involved) = self.overload(assignment);
        (excess > 0).then(|| Explanation {
            constraint_name: "AlternativeResourceCapacity",
            involved,
            message: format!("selected resource capacity {} is exceeded", self.capacity),
        })
    }

    /// Reports the overload that is already certain, instead of leaving every one of them to
    /// the leaf check.
    ///
    /// This used to return `Success` unconditionally — the constraint could not fail a search
    /// node, only a complete assignment. That is what made a step needing two instances of one
    /// resource type pathological: the two requirement slots are two tasks on the *same* start
    /// variable, the search fixes their presences near the root, and if both land on the same
    /// capacity-1 instance, nothing says so until every start time underneath has been tried
    /// (plan/19 in the Avilo repository measured 1,116,987 nodes for a problem with a single
    /// activity, two resources and a ten-hour window).
    ///
    /// The rule reports only what holds regardless of time: **tasks sharing a start variable
    /// belong to one activity and therefore always overlap**, so their demands can be added up
    /// without knowing when that activity runs. Zero-duration tasks are left out — they occupy
    /// no interval, and [`Self::overloaded`] does not count them either, because their end
    /// event cancels their start event at the same instant.
    ///
    /// Deliberately no second rule for "everything in scope is decided, so run the full
    /// overload check here": that costs a pass over the whole scope on every propagation, and
    /// a busy resource's scope is every activity that may use it. Measured on
    /// `tests/solver_scale.rs`, it cost the tree search its 24-activity instance inside the
    /// five-second budget — a check that arrives one node earlier is not worth slowing every
    /// node down. The leaf check already covers that case.
    ///
    /// # Complexity
    /// Time: O(T^2) worst case over this resource's tasks T, but T is the number of tasks that
    /// may use *one* resource and the inner scan stops at the first group hit; no allocation.
    fn propagate(&self, domains: &mut TrailedDomains) -> PropagationResult {
        let mut demand_per_start: Vec<(VariableId, i64)> = Vec::new();
        for task in &self.tasks {
            if task.duration <= 0 {
                continue;
            }
            let surely_present = match task.presence {
                None => true,
                Some(presence) => domains
                    .get(&presence)
                    .is_some_and(|domain| domain.len() == 1 && domain.min() == Some(1)),
            };
            if !surely_present {
                continue;
            }
            let demand = i64::from(task.demand);
            match demand_per_start
                .iter_mut()
                .find(|(start, _)| *start == task.start)
            {
                Some((_, total)) => {
                    *total += demand;
                    if *total > i64::from(self.capacity) {
                        return PropagationResult::Conflict;
                    }
                }
                None => {
                    if demand > i64::from(self.capacity) {
                        return PropagationResult::Conflict;
                    }
                    demand_per_start.push((task.start, demand));
                }
            }
        }
        PropagationResult::Success { changed: false }
    }

    /// Mirrors [`Self::propagate`]'s rule so the bound Branch & Bound derives from
    /// `optimistic_score` sees the same certain overload. The trait default would fall back to
    /// [`Self::is_satisfied`], which reads only the assignment and therefore answers "not
    /// violated yet" for exactly the case this constraint can already rule out.
    fn is_satisfiable(
        &self,
        domains: &HashMap<VariableId, Domain>,
        assignment: &HashMap<VariableId, i64>,
    ) -> bool {
        let mut demand_per_start: Vec<(VariableId, i64)> = Vec::new();
        for task in &self.tasks {
            if task.duration <= 0 {
                continue;
            }
            let surely_present = match task.presence {
                None => true,
                Some(presence) => {
                    assignment.get(&presence) == Some(&1)
                        || domains
                            .get(&presence)
                            .is_some_and(|domain| domain.len() == 1 && domain.min() == Some(1))
                }
            };
            if !surely_present {
                continue;
            }
            let demand = i64::from(task.demand);
            match demand_per_start
                .iter_mut()
                .find(|(start, _)| *start == task.start)
            {
                Some((_, total)) => {
                    *total += demand;
                    if *total > i64::from(self.capacity) {
                        return false;
                    }
                }
                None => {
                    if demand > i64::from(self.capacity) {
                        return false;
                    }
                    demand_per_start.push((task.start, demand));
                }
            }
        }
        self.is_satisfied(assignment)
    }
}

/// The activities of a [`ParticipantChoiceGroup`] agree on a participant (plan 33.1): each of the
/// candidates they share is chosen by all of them or by none, and at least one is chosen. Named
/// so a violation reaches `check` and `evaluate_changes` under the stable key
/// `ParticipantChoiceGroup`.
///
/// The second half is what rules out a candidate only some of the activities have: with {1, 2} and
/// {2, 3}, picking 1 and 3 treats the shared candidate 2 alike — neither chooses it.
#[derive(Debug, Clone)]
struct ParticipantChoiceGroupConstraint {
    /// Shared candidate -> activity -> the presence variables standing for "this activity chooses
    /// this candidate", one per slot offering it.
    choices: Vec<Vec<Vec<VariableId>>>,
    starts: Vec<VariableId>,
    scope: Vec<VariableId>,
}

impl ParticipantChoiceGroupConstraint {
    fn new(choices: Vec<Vec<Vec<VariableId>>>, starts: Vec<VariableId>) -> Self {
        let mut scope: Vec<VariableId> = choices.iter().flatten().flatten().copied().collect();
        scope.extend(&starts);
        scope.sort_unstable();
        scope.dedup();
        Self {
            choices,
            starts,
            scope,
        }
    }

    /// Whether an activity chooses a candidate; `None` while a slot is still undecided.
    fn chosen(presences: &[VariableId], assignment: &HashMap<VariableId, i64>) -> Option<bool> {
        if presences.iter().any(|var| assignment.get(var) == Some(&1)) {
            return Some(true);
        }
        presences
            .iter()
            .all(|var| assignment.contains_key(var))
            .then_some(false)
    }
}

impl Constraint for ParticipantChoiceGroupConstraint {
    fn name(&self) -> &str {
        "ParticipantChoiceGroup"
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn is_satisfied(&self, assignment: &HashMap<VariableId, i64>) -> bool {
        self.violations(assignment) == 0
    }

    /// One per candidate the activities treat differently, plus one if no shared candidate can be
    /// everybody's choice any more.
    fn violations(&self, assignment: &HashMap<VariableId, i64>) -> u32 {
        let mut split = 0;
        let mut agreeable = false;
        for activities in &self.choices {
            let chosen: Vec<Option<bool>> = activities
                .iter()
                .map(|presences| Self::chosen(presences, assignment))
                .collect();
            let refused = chosen.contains(&Some(false));
            split += u32::from(refused && chosen.contains(&Some(true)));
            agreeable |= !refused;
        }
        split + u32::from(!agreeable)
    }

    fn explain(&self, assignment: &UnifierAssignment) -> Option<Explanation> {
        (!self.is_satisfied(assignment)).then(|| Explanation {
            constraint_name: "ParticipantChoiceGroup",
            involved: self.starts.clone(),
            message: "the group's activities must choose the same participant".to_string(),
        })
    }

    fn propagate(&self, domains: &mut TrailedDomains) -> PropagationResult {
        let selectable = |domains: &TrailedDomains, var: &VariableId| {
            domains.get(var).is_some_and(|domain| domain.contains(1))
        };
        let certain = |domains: &TrailedDomains, var: &VariableId| {
            domains
                .get(var)
                .is_some_and(|domain| domain.contains(1) && !domain.contains(0))
        };
        let possible: Vec<bool> = self
            .choices
            .iter()
            .map(|activities| {
                activities
                    .iter()
                    .all(|presences| presences.iter().any(|var| selectable(domains, var)))
            })
            .collect();
        let only_one = possible.iter().filter(|&&possible| possible).count() == 1;
        if !possible.contains(&true) {
            return PropagationResult::Conflict;
        }
        let mut changed = false;
        for (activities, &possible) in self.choices.iter().zip(&possible) {
            if !possible {
                // Somebody cannot choose this candidate, so nobody may.
                for &var in activities.iter().flatten() {
                    changed |= domains.mutate(var, |domain| domain.remove(1)) == Some(true);
                    if domains.get(&var).is_some_and(|domain| domain.is_empty()) {
                        return PropagationResult::Conflict;
                    }
                }
                continue;
            }
            let required = only_one || activities.iter().flatten().any(|var| certain(domains, var));
            if !required {
                continue;
            }
            // Everybody must choose this candidate; where one slot is left for it, it takes it.
            for presences in activities {
                let mut open = presences.iter().filter(|var| selectable(domains, var));
                if let (Some(&var), None) = (open.next(), open.next()) {
                    changed |= domains.mutate(var, |domain| domain.remove(0)) == Some(true);
                }
            }
        }
        PropagationResult::Success { changed }
    }
}

fn score_level(level: ScoreLevel) -> UnifierScoreLevel {
    match level {
        ScoreLevel::Strong => UnifierScoreLevel::Strong,
        ScoreLevel::Medium => UnifierScoreLevel::Medium,
        ScoreLevel::Weak => UnifierScoreLevel::Weak,
    }
}

fn public_score_level(level: UnifierScoreLevel) -> ScoreLevel {
    match level {
        UnifierScoreLevel::Strong => ScoreLevel::Strong,
        UnifierScoreLevel::Medium => ScoreLevel::Medium,
        UnifierScoreLevel::Weak => ScoreLevel::Weak,
    }
}

fn score_from_unifier(score: unifier::HardSoftScore) -> Score {
    Score {
        hard: score.hard,
        strong: score.strong,
        medium: score.medium,
        weak: score.weak,
        soft: score.soft,
    }
}

fn abort_reason(reason: UnifierAbortReason) -> AbortReason {
    match reason {
        UnifierAbortReason::Cancelled => AbortReason::Cancelled,
        UnifierAbortReason::Timeout => AbortReason::Timeout,
        UnifierAbortReason::NodeLimit => AbortReason::NodeLimit,
        UnifierAbortReason::LocalOptimum => AbortReason::LocalOptimum,
    }
}

pub(crate) fn duration_as_i64(duration: u64) -> i64 {
    i64::try_from(duration).unwrap_or(i64::MAX)
}

/// Collects the load tasks an entity accumulates, mirroring how the capacity constraints gather
/// their tasks: fixed requirements unconditionally, flexible (alternative) candidates gated by
/// their presence variable. Resource tasks weigh their requirement's units; participant tasks
/// weigh 1.
fn load_tasks_for(
    activities: &[Activity],
    variables: &BTreeMap<ActivityId, (VariableId, VariableId)>,
    fixed_participants: &BTreeMap<ActivityId, Vec<ParticipantId>>,
    selected_resources: &Slots<ResourceId>,
    selected_participants: &Slots<ParticipantId>,
    entity: EntityRef,
) -> Vec<BucketedTask> {
    let mut tasks = Vec::new();
    for activity in activities {
        let Some(&(start, _)) = variables.get(&activity.id()) else {
            continue;
        };
        let duration = duration_as_i64(activity.duration());
        match entity {
            EntityRef::Resource(resource) => {
                let exact = exact_units(activity, resource);
                if exact > 0 {
                    tasks.push(BucketedTask::new(start, duration, i64::from(exact)));
                }
                let slots = selected_resources.get(&activity.id()).into_iter().flatten();
                for (slot, units) in slots.zip(slot_units(activity)) {
                    tasks.extend(
                        slot.iter()
                            .filter(|(candidate, _)| *candidate == resource)
                            .map(|&(_, presence)| {
                                BucketedTask::new(start, duration, i64::from(units))
                                    .with_presence(presence)
                            }),
                    );
                }
            }
            EntityRef::Participant(participant) => {
                if is_fixed_participant(activity, participant, fixed_participants) {
                    tasks.push(BucketedTask::new(start, duration, 1));
                } else {
                    tasks.extend(
                        presences_of(selected_participants, activity.id(), participant)
                            .into_iter()
                            .map(|presence| {
                                BucketedTask::new(start, duration, 1).with_presence(presence)
                            }),
                    );
                }
            }
            // Only the time preferences name an activity: its own occupancy (plan 69).
            EntityRef::Activity(id) => {
                if activity.id() == id {
                    tasks.push(BucketedTask::new(start, duration, 1));
                }
            }
        }
    }
    tasks
}

/// Parallel units `activity` takes of `resource` through exact requirements, all of them
/// together; 0 if it names the resource in none.
fn exact_units(activity: &Activity, resource: ResourceId) -> u32 {
    activity
        .requirements()
        .iter()
        .filter(|requirement| requirement.exact_resource() == Some(resource))
        .fold(0, |sum, requirement| {
            sum.saturating_add(requirement.parallel_units())
        })
}

/// The parallel units each of `activity`'s flexible resource requirements takes, in slot order.
fn slot_units(activity: &Activity) -> impl Iterator<Item = u32> {
    activity
        .requirements()
        .iter()
        .filter(|requirement| requirement.exact_resource().is_none())
        .map(ResourceRequirement::parallel_units)
}

/// Whether `participant` attends `activity` without being a choice: named directly, through a
/// group, or by an exact requirement.
fn is_fixed_participant(
    activity: &Activity,
    participant: ParticipantId,
    fixed_participants: &BTreeMap<ActivityId, Vec<ParticipantId>>,
) -> bool {
    activity.participants().contains(&participant)
        || fixed_participants
            .get(&activity.id())
            .is_some_and(|participants| participants.contains(&participant))
}

/// The presence variables standing for "`activity` takes `candidate`", one per slot offering it.
fn presences_of<T: Copy + PartialEq>(
    slots: &Slots<T>,
    activity: ActivityId,
    candidate: T,
) -> Vec<VariableId> {
    slots
        .get(&activity)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|(other, _)| *other == candidate)
        .map(|&(_, presence)| presence)
        .collect()
}

/// The participants every activity of `group` could choose — the ones it can agree on.
pub(crate) fn common_candidates(
    group: &ParticipantChoiceGroup,
    selected_participants: &Slots<ParticipantId>,
) -> BTreeSet<ParticipantId> {
    group
        .activities
        .iter()
        .map(|activity| {
            selected_participants
                .get(activity)
                .into_iter()
                .flatten()
                .flatten()
                .map(|&(participant, _)| participant)
                .collect::<BTreeSet<_>>()
        })
        .reduce(|common, candidates| common.intersection(&candidates).copied().collect())
        .unwrap_or_default()
}

/// Returns the activities for which `entity` is deterministically assigned: either fixed outright
/// (fixed resource/participant), or bound through a requirement whose candidate set the engine
/// resolved to exactly that one entity — `exactly_one` then forces its presence, so the assignment
/// holds for every solution. Activities the entity is only one of several candidates for are not
/// listed: whether it has them is up to the search.
fn entity_activity_ids(
    activities: &[Activity],
    fixed_resources: &BTreeMap<ActivityId, Vec<ResourceId>>,
    fixed_participants: &BTreeMap<ActivityId, Vec<ParticipantId>>,
    selected_resources: &Slots<ResourceId>,
    selected_participants: &Slots<ParticipantId>,
    entity: EntityRef,
) -> Vec<ActivityId> {
    activities
        .iter()
        .filter(|activity| match entity {
            EntityRef::Resource(resource) => {
                fixed_resources
                    .get(&activity.id())
                    .is_some_and(|resources| resources.contains(&resource))
                    || guaranteed_candidate(selected_resources.get(&activity.id()), resource)
            }
            EntityRef::Participant(participant) => {
                is_fixed_participant(activity, participant, fixed_participants)
                    || guaranteed_candidate(selected_participants.get(&activity.id()), participant)
            }
            EntityRef::Activity(_) => false,
        })
        .map(Activity::id)
        .collect()
}

/// True when *one* slot has `entity` as its only candidate: the requirement's exactly-one then
/// forces the selection. The other slots' candidates say nothing about that one.
fn guaranteed_candidate<T: Copy + PartialEq>(
    slots: Option<&Vec<Vec<(T, VariableId)>>>,
    entity: T,
) -> bool {
    slots.is_some_and(|slots| {
        slots
            .iter()
            .any(|slot| slot.len() == 1 && slot[0].0 == entity)
    })
}

/// Reads the entities a [`Solution`] names for one activity back as "which slot took which".
///
/// An `Assignment` lists resources and participants as sets: it does not say which requirement
/// took which, nor which of them the activity has anyway. Marking every presence variable whose
/// candidate appears there is wrong as soon as two slots share a pool, or a candidate is also
/// fixed — the check would then report `ExactlyOne` and capacity violations on a perfectly good
/// schedule.
struct SlotMatch<'a, T> {
    slots: &'a [Vec<(T, VariableId)>],
    /// Units each slot takes of its candidate.
    units: Vec<u32>,
    /// Named candidates with the units the activity's fixed demand leaves of them.
    free: BTreeMap<T, u32>,
    /// Named candidates only a slot can account for, because nothing fixed does.
    open: BTreeSet<T>,
}

impl<'a> SlotMatch<'a, ResourceId> {
    fn resources(
        activity: &Activity,
        slots: &'a [Vec<(ResourceId, VariableId)>],
        named: impl IntoIterator<Item = ResourceId>,
        capacities: &BTreeMap<ResourceId, u32>,
    ) -> Self {
        Self::new(slots, slot_units(activity).collect(), named, |resource| {
            let exact = exact_units(activity, resource);
            let capacity = capacities.get(&resource).copied().unwrap_or(0);
            (capacity.saturating_sub(exact), exact > 0)
        })
    }
}

impl<'a> SlotMatch<'a, ParticipantId> {
    fn participants(
        activity: &Activity,
        slots: &'a [Vec<(ParticipantId, VariableId)>],
        named: impl IntoIterator<Item = ParticipantId>,
        fixed_participants: &BTreeMap<ActivityId, Vec<ParticipantId>>,
    ) -> Self {
        Self::new(slots, vec![1; slots.len()], named, |participant| {
            let fixed = is_fixed_participant(activity, participant, fixed_participants);
            (u32::from(!fixed), fixed)
        })
    }
}

impl<'a, T: Copy + Ord> SlotMatch<'a, T> {
    /// `available` answers, per entity, the units left for the slots and whether the activity has
    /// it anyway.
    fn new(
        slots: &'a [Vec<(T, VariableId)>],
        units: Vec<u32>,
        named: impl IntoIterator<Item = T>,
        available: impl Fn(T) -> (u32, bool),
    ) -> Self {
        let mut free = BTreeMap::new();
        let mut open = BTreeSet::new();
        for entity in named {
            if !slots.iter().flatten().any(|&(other, _)| other == entity) {
                continue;
            }
            let (left, fixed) = available(entity);
            free.insert(entity, left);
            if !fixed {
                open.insert(entity);
            }
        }
        Self {
            slots,
            units,
            free,
            open,
        }
    }

    /// The candidate each slot takes, such that every named one is accounted for and none is
    /// overbooked — or `None` if the named entities describe no schedule this model can produce.
    ///
    /// Plain backtracking: the slot count is the number of requirements on one activity, which is
    /// a handful, and every slot is tried against at most that many named entities.
    fn exact(&self) -> Option<Vec<T>> {
        let mut taken = Vec::with_capacity(self.slots.len());
        self.assign(&mut self.free.clone(), &mut self.open.clone(), &mut taken)
            .then_some(taken)
    }

    fn assign(
        &self,
        free: &mut BTreeMap<T, u32>,
        open: &mut BTreeSet<T>,
        taken: &mut Vec<T>,
    ) -> bool {
        let index = taken.len();
        if open.len() > self.slots.len() - index {
            return false;
        }
        let Some(slot) = self.slots.get(index) else {
            return true;
        };
        let units = self.units[index];
        for &(candidate, _) in slot {
            let Some(left) = free.get(&candidate).copied().filter(|&left| left >= units) else {
                continue;
            };
            free.insert(candidate, left - units);
            let covered = open.remove(&candidate);
            taken.push(candidate);
            if self.assign(free, open, taken) {
                return true;
            }
            taken.pop();
            if covered {
                open.insert(candidate);
            }
            free.insert(candidate, left);
        }
        false
    }

    /// [`Self::exact`] where it exists; otherwise as many slots as possible get a named candidate
    /// of their own, in slot order, and the rest get none — what a repair can still hold on to
    /// when the baseline names somebody who is no longer a candidate.
    fn closest(&self) -> Vec<Option<T>> {
        if let Some(taken) = self.exact() {
            return taken.into_iter().map(Some).collect();
        }
        let mut open = self.open.clone();
        self.slots
            .iter()
            .map(|slot| {
                let taken = slot
                    .iter()
                    .map(|&(candidate, _)| candidate)
                    .find(|candidate| open.contains(candidate))?;
                open.remove(&taken);
                Some(taken)
            })
            .collect()
    }

    /// Writes [`Self::closest`] to the slots' presence variables.
    ///
    /// Without an exact match no choice of candidates explains the solution, and the constraints
    /// should be the ones to say so: a slot nobody is left for stays empty, a named candidate no
    /// slot is left for is marked in every slot offering it. Either breaks an exactly-one.
    fn assign_presences(&self, assignment: &mut UnifierAssignment) {
        let taken = self.closest();
        let mut unplaced = self.open.clone();
        for entity in taken.iter().flatten() {
            unplaced.remove(entity);
        }
        for (slot, taken) in self.slots.iter().zip(taken) {
            for &(candidate, presence) in slot {
                let selected = taken == Some(candidate) || unplaced.contains(&candidate);
                assignment.insert(presence, i64::from(selected));
            }
        }
    }
}

/// Builds the half-open value ranges one load constraint is checked against. Delegates to
/// [`bucket_windows`] so the solver and every caller reasoning about blocks share one notion of
/// a bucket (plan 25, C1).
pub(crate) fn load_bucket_ranges(
    problem: &SchedulingProblem,
    activities: &[Activity],
) -> Vec<BucketRange> {
    let (Some(min_value), Some(max_value)) = (
        activities.iter().map(|a| a.allowed_window().start).min(),
        activities.iter().map(|a| a.allowed_window().end).max(),
    ) else {
        return Vec::new();
    };
    bucket_windows(problem.schedule_template.as_ref(), min_value, max_value)
        .into_iter()
        .map(|entry| BucketRange::new(entry.window.start, entry.window.end, entry.bucket))
        .collect()
}

/// The [`load_bucket_ranges`] that overlap the activities' windows, numbered from 0 so that every
/// range is a bucket of its own: Monday of week A and Monday of week B are two days.
fn concrete_bucket_ranges(
    problem: &SchedulingProblem,
    activities: &[Activity],
) -> Vec<BucketRange> {
    load_bucket_ranges(problem, activities)
        .into_iter()
        .filter(|range| {
            activities
                .iter()
                .any(|activity| activity.allowed_window().start < range.end)
                && activities
                    .iter()
                    .any(|activity| range.start < activity.allowed_window().end)
        })
        .enumerate()
        .map(|(index, range)| BucketRange::new(range.start, range.end, index))
        .collect()
}

/// Collects the tasks a block-pattern rule constrains: one task per listed activity, always
/// present (an activity's slot is decided in every solution, so the pattern can judge its shape).
///
/// Listed ids that are not part of the expanded model are skipped, mirroring [`load_tasks_for`]; a
/// caller building the rule from the same activity list it hands to the problem therefore never
/// loses an activity silently.
fn pattern_tasks_for(
    activities: &[Activity],
    variables: &BTreeMap<ActivityId, (VariableId, VariableId)>,
    activity_ids: &[ActivityId],
) -> Vec<BucketedTask> {
    activity_ids
        .iter()
        .filter_map(|id| {
            let &(start, _) = variables.get(id)?;
            Some(BucketedTask::new(
                start,
                duration_as_i64(duration_of(activities, *id)),
                1,
            ))
        })
        .collect()
}

fn duration_of(activities: &[Activity], id: ActivityId) -> u64 {
    activities
        .iter()
        .find(|activity| activity.id() == id)
        .map_or(0, Activity::duration)
}

/// [`Objective::name`] shared by every problem-level soft goal. Besides serving as the fallback
/// category it marks an objective as problem-level, which [`InternalCompiled::score_components`]
/// uses to report `activity == None` for it.
const SOFT_GOAL_OBJECTIVE_NAME: &str = "ProblemSoftGoal";

/// Builds the single [`Objective`] implementing one problem-level [`SoftGoal`].
///
/// All four kinds are answered by the same primitives the hard rules use: the period buckets come
/// from [`load_bucket_ranges`], participant tasks from [`load_tasks_for`], and resource selections
/// from the compiled presence variables. The objective sits behind
/// [`unifier::dsl::ModelBuilder::add_scored_objective`] so `category`/`level` are taken from the
/// goal.
#[allow(clippy::too_many_arguments)]
fn soft_goal_objective(
    problem: &SchedulingProblem,
    goal: &SoftGoal,
    activities: &[Activity],
    variables: &BTreeMap<ActivityId, (VariableId, VariableId)>,
    fixed_resources: &BTreeMap<ActivityId, Vec<ResourceId>>,
    fixed_participants: &BTreeMap<ActivityId, Vec<ParticipantId>>,
    selected_resources: &Slots<ResourceId>,
    selected_participants: &Slots<ParticipantId>,
) -> Arc<dyn Objective> {
    match goal.kind {
        SoftGoalKind::MinimizeParticipantIdle => {
            let ranges = load_bucket_ranges(problem, activities);
            let tracks = problem
                .participants
                .iter()
                .map(|participant| {
                    load_tasks_for(
                        activities,
                        variables,
                        fixed_participants,
                        selected_resources,
                        selected_participants,
                        EntityRef::Participant(participant.id()),
                    )
                })
                .collect();
            Arc::new(IdleObjective::new(goal.weight, tracks, ranges))
        }
        SoftGoalKind::MinimizeGroupIdle => {
            let ranges = load_bucket_ranges(problem, activities);
            let memberships = group_memberships(problem);
            let tracks = problem
                .participant_groups
                .iter()
                .map(|group| {
                    let members = group_member_participants(group.id, &memberships);
                    activities
                        .iter()
                        .flat_map(|activity| {
                            let task = BucketedTask::new(
                                variables[&activity.id()].0,
                                duration_as_i64(activity.duration()),
                                1,
                            );
                            if members.iter().any(|&member| {
                                is_fixed_participant(activity, member, fixed_participants)
                            }) {
                                return vec![task];
                            }
                            // The group is busy as soon as one of its members is chosen.
                            members
                                .iter()
                                .flat_map(|&member| {
                                    presences_of(selected_participants, activity.id(), member)
                                })
                                .map(|presence| task.with_presence(presence))
                                .collect()
                        })
                        .collect()
                })
                .collect();
            Arc::new(IdleObjective::new(goal.weight, tracks, ranges))
        }
        SoftGoalKind::RoomStability => {
            let groups = activities_by_name(activities, variables, |activity, _| {
                let mut entries: Vec<(ResourceId, Option<VariableId>)> = Vec::new();
                if let Some(resources) = fixed_resources.get(&activity.id()) {
                    entries.extend(resources.iter().map(|&resource| (resource, None)));
                }
                if let Some(slots) = selected_resources.get(&activity.id()) {
                    entries.extend(
                        slots
                            .iter()
                            .flatten()
                            .map(|&(resource, presence)| (resource, Some(presence))),
                    );
                }
                entries
            });
            Arc::new(RoomStabilityObjective::new(goal.weight, groups))
        }
        SoftGoalKind::SpreadActivityOverDays => {
            let ranges = load_bucket_ranges(problem, activities);
            let groups = activities_by_name(activities, variables, |_, start| start);
            Arc::new(SpreadObjective::new(goal.weight, groups, ranges))
        }
    }
}

/// Groups activities that share a name, in name order, applying `payload` to each occurrence
/// together with its start variable. Activities without a compiled interval are skipped.
fn activities_by_name<T>(
    activities: &[Activity],
    variables: &BTreeMap<ActivityId, (VariableId, VariableId)>,
    payload: impl Fn(&Activity, VariableId) -> T,
) -> Vec<Vec<T>> {
    let mut groups: BTreeMap<String, Vec<T>> = BTreeMap::new();
    for activity in activities {
        let Some(&(start, _)) = variables.get(&activity.id()) else {
            continue;
        };
        groups
            .entry(activity.name().to_string())
            .or_default()
            .push(payload(activity, start));
    }
    groups.into_values().collect()
}

/// Adds `constraint` as a preference: its violation count, times the penalty's weight, is scored
/// under the penalty's category and level instead of ruling assignments out.
fn add_penalty(builder: &mut ModelBuilder, penalty: &SoftPenalty, constraint: Arc<dyn Constraint>) {
    builder.add_scored_objective(
        &penalty.category,
        score_level(penalty.level),
        Arc::new(ConstraintPenalty::new(constraint, penalty.weight)),
    );
}

/// Penalty of `amount` scaled by `weight`, expressed as a soft-score contribution (never positive
/// for a non-negative weight, since solvers maximise the soft score).
fn soft_penalty(weight: i64, amount: i64) -> i64 {
    amount.saturating_mul(weight).saturating_neg()
}

/// Optimistic (never-underestimating) bound for a [`soft_penalty`] contribution. For a
/// non-negative weight the contribution is at most `0`; a negative weight would make the
/// contribution positive, so no finite bound below `i64::MAX` is sound and pruning is disabled
/// instead.
fn soft_optimistic_bound(weight: i64) -> i64 {
    if weight < 0 { i64::MAX } else { 0 }
}

/// The concrete bucket window a value falls in, as its index in the half-open [`BucketRange`]s
/// produced by [`load_bucket_ranges`]. Not [`BucketRange::bucket`], which repeats every cycle:
/// Monday of week A and Monday of week B are two days, and the time between them is not a gap.
fn bucket_of(ranges: &[BucketRange], value: i64) -> Option<usize> {
    ranges
        .iter()
        .position(|range| range.start <= value && value < range.end)
}

/// Total free time between consecutive occupied intervals of one track inside each bucket. Only
/// present tasks with an assigned start contribute; intervals overlapping a bucket boundary are
/// attributed to their start's bucket, mirroring how [`load_bucket_ranges`] segments a horizon.
fn track_idle(
    track: &[BucketedTask],
    ranges: &[BucketRange],
    assignment: &HashMap<VariableId, i64>,
) -> i64 {
    track_gaps(track, ranges, assignment)
        .into_iter()
        .fold(0i64, i64::saturating_add)
}

/// The free stretches between a track's assignments, one entry per gap, inside each bucket — the
/// time before the first and after the last assignment of a bucket is not a gap.
fn track_gaps(
    track: &[BucketedTask],
    ranges: &[BucketRange],
    assignment: &HashMap<VariableId, i64>,
) -> Vec<i64> {
    track_gaps_in(track, ranges, assignment, None)
}

/// [`track_gaps`], restricted to the buckets in `only` when given. Gaps never cross a bucket, so
/// the restriction is exact: the sum over all buckets is the sum of the restricted sums.
fn track_gaps_in(
    track: &[BucketedTask],
    ranges: &[BucketRange],
    assignment: &HashMap<VariableId, i64>,
    only: Option<&[usize]>,
) -> Vec<i64> {
    let mut per_bucket: BTreeMap<usize, Vec<(i64, i64)>> = BTreeMap::new();
    for task in track {
        if let Some(presence) = task.presence
            && assignment.get(&presence) != Some(&1)
        {
            continue;
        }
        let Some(&start) = assignment.get(&task.start) else {
            continue;
        };
        let Some(bucket) = bucket_of(ranges, start) else {
            continue;
        };
        if only.is_some_and(|only| !only.contains(&bucket)) {
            continue;
        }
        per_bucket
            .entry(bucket)
            .or_default()
            .push((start, start.saturating_add(task.duration)));
    }
    let mut gaps = Vec::new();
    for intervals in per_bucket.values_mut() {
        intervals.sort_unstable();
        let mut cursor = intervals[0].1;
        for &(start, end) in &intervals[1..] {
            if start > cursor {
                gaps.push(start - cursor);
            }
            cursor = cursor.max(end);
        }
    }
    gaps
}

/// One entity's free time held inside `[min, max]`, plus a cost for every long gap
/// ([`IdleBounds`]).
#[derive(Debug)]
struct IdleBoundsObjective {
    track: Vec<BucketedTask>,
    ranges: Vec<BucketRange>,
    rule: IdleBounds,
    scope: Vec<VariableId>,
}

impl IdleBoundsObjective {
    fn new(track: Vec<BucketedTask>, ranges: Vec<BucketRange>, rule: IdleBounds) -> Self {
        let mut scope: Vec<VariableId> = track
            .iter()
            .flat_map(|task| std::iter::once(task.start).chain(task.presence))
            .collect();
        scope.sort_unstable();
        scope.dedup();
        Self {
            track,
            ranges,
            rule,
            scope,
        }
    }
}

impl Objective for IdleBoundsObjective {
    fn name(&self) -> &str {
        SOFT_GOAL_OBJECTIVE_NAME
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let gaps = track_gaps(&self.track, &self.ranges, assignment);
        let total = gaps.iter().copied().fold(0i64, i64::saturating_add);
        let min = i64::try_from(self.rule.min).unwrap_or(i64::MAX);
        let max = i64::try_from(self.rule.max).unwrap_or(i64::MAX);
        let outside = (total - max).max(0).saturating_add((min - total).max(0));
        let long = gaps
            .iter()
            .filter(|&&gap| gap >= self.rule.long_gap)
            .count() as i64;
        soft_penalty(self.rule.weight, outside)
            .saturating_add(soft_penalty(self.rule.long_gap_weight, long))
    }

    fn optimistic_bound(&self, _domains: &HashMap<VariableId, Domain>) -> i64 {
        soft_optimistic_bound(self.rule.weight.min(self.rule.long_gap_weight))
    }
}

/// Minimises free time between a participant's (or a group's aggregated) assignments.
#[derive(Debug, Clone)]
struct IdleObjective {
    weight: i64,
    /// One track per participant or group; each entry is an occupied interval.
    tracks: Vec<Vec<BucketedTask>>,
    ranges: Vec<BucketRange>,
    scope: Vec<VariableId>,
    /// The tracks each start or presence variable appears in — what a move of it can change.
    tracks_of: HashMap<VariableId, Vec<usize>>,
}

impl IdleObjective {
    fn new(weight: i64, tracks: Vec<Vec<BucketedTask>>, ranges: Vec<BucketRange>) -> Self {
        let mut scope = Vec::new();
        let mut tracks_of: HashMap<VariableId, Vec<usize>> = HashMap::new();
        for (index, track) in tracks.iter().enumerate() {
            for task in track {
                scope.push(task.start);
                tracks_of.entry(task.start).or_default().push(index);
                if let Some(presence) = task.presence {
                    scope.push(presence);
                    tracks_of.entry(presence).or_default().push(index);
                }
            }
        }
        scope.sort_unstable();
        scope.dedup();
        for owners in tracks_of.values_mut() {
            owners.dedup();
        }
        Self {
            weight,
            tracks,
            ranges,
            scope,
            tracks_of,
        }
    }

    /// The buckets `var` occupies in `track` under `assignment`: of the tasks it starts, or whose
    /// presence it decides.
    fn buckets_of(
        &self,
        track: &[BucketedTask],
        var: VariableId,
        assignment: &HashMap<VariableId, i64>,
        into: &mut Vec<usize>,
    ) {
        for task in track {
            if task.start != var && task.presence != Some(var) {
                continue;
            }
            if let Some(bucket) = assignment
                .get(&task.start)
                .and_then(|&start| bucket_of(&self.ranges, start))
                && !into.contains(&bucket)
            {
                into.push(bucket);
            }
        }
    }
}

impl Objective for IdleObjective {
    fn name(&self) -> &str {
        SOFT_GOAL_OBJECTIVE_NAME
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let mut idle = 0i64;
        for track in &self.tracks {
            idle = idle.saturating_add(track_idle(track, &self.ranges, assignment));
        }
        soft_penalty(self.weight, idle)
    }

    /// Only the tracks `var` is in, and of those only the buckets it leaves and enters: gaps
    /// never cross a bucket, so nothing else can change. One objective holds every person's
    /// track, and evaluating all of them for every candidate value was most of a move's cost.
    fn delta(
        &self,
        assignment: &mut HashMap<VariableId, i64>,
        var: VariableId,
        new_value: i64,
    ) -> i64 {
        let Some(owners) = self.tracks_of.get(&var) else {
            return 0;
        };
        let gaps = |assignment: &HashMap<VariableId, i64>, buckets: &[usize]| {
            owners
                .iter()
                .flat_map(|&index| {
                    track_gaps_in(&self.tracks[index], &self.ranges, assignment, Some(buckets))
                })
                .fold(0i64, i64::saturating_add)
        };
        // The buckets before and after the move, so both sides count the same ground.
        let mut buckets = Vec::with_capacity(2);
        for &index in owners {
            self.buckets_of(&self.tracks[index], var, assignment, &mut buckets);
        }
        let previous = assignment.insert(var, new_value);
        for &index in owners {
            self.buckets_of(&self.tracks[index], var, assignment, &mut buckets);
        }
        let after = gaps(assignment, &buckets);
        match previous {
            Some(value) => assignment.insert(var, value),
            None => assignment.remove(&var),
        };
        let before = gaps(assignment, &buckets);
        soft_penalty(self.weight, after).saturating_sub(soft_penalty(self.weight, before))
    }

    fn optimistic_bound(&self, _domains: &HashMap<VariableId, Domain>) -> i64 {
        soft_optimistic_bound(self.weight)
    }
}

/// Minimises the number of distinct resources used by occurrences sharing an activity name, over
/// and above the single resource such a group can be reduced to.
///
/// Outer vec: one entry per activity name. Middle vec: one entry per occurrence. Inner vec: the
/// `(resource, selection variable)` pairs each occurrence may use.
type ResourceSelections = Vec<Vec<Vec<(ResourceId, Option<VariableId>)>>>;

#[derive(Debug, Clone)]
struct RoomStabilityObjective {
    weight: i64,
    /// Group -> occurrence -> `(resource, selection variable)`. A `None` selection variable marks
    /// a resource the activity requires unconditionally.
    groups: ResourceSelections,
    scope: Vec<VariableId>,
}

impl RoomStabilityObjective {
    fn new(weight: i64, groups: ResourceSelections) -> Self {
        let mut scope = Vec::new();
        for group in &groups {
            for occurrence in group {
                for &(_, presence) in occurrence {
                    if let Some(presence) = presence {
                        scope.push(presence);
                    }
                }
            }
        }
        scope.sort_unstable();
        scope.dedup();
        Self {
            weight,
            groups,
            scope,
        }
    }
}

impl Objective for RoomStabilityObjective {
    fn name(&self) -> &str {
        SOFT_GOAL_OBJECTIVE_NAME
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let mut instability = 0i64;
        for group in &self.groups {
            let mut used = BTreeSet::new();
            for occurrence in group {
                for &(resource, presence) in occurrence {
                    if presence.is_none_or(|presence| assignment.get(&presence) == Some(&1)) {
                        used.insert(resource);
                    }
                }
            }
            instability = instability
                .saturating_add(i64::try_from(used.len().saturating_sub(1)).unwrap_or(i64::MAX));
        }
        soft_penalty(self.weight, instability)
    }

    fn optimistic_bound(&self, _domains: &HashMap<VariableId, Domain>) -> i64 {
        soft_optimistic_bound(self.weight)
    }
}

/// Penalises occurrences of the same activity name that share a period bucket, so the solver
/// spreads them across buckets instead of clustering them.
#[derive(Debug, Clone)]
struct SpreadObjective {
    weight: i64,
    /// One group per activity name, holding each occurrence's start variable.
    groups: Vec<Vec<VariableId>>,
    ranges: Vec<BucketRange>,
    scope: Vec<VariableId>,
    /// The groups each start variable belongs to.
    groups_of: HashMap<VariableId, Vec<usize>>,
}

impl SpreadObjective {
    fn new(weight: i64, groups: Vec<Vec<VariableId>>, ranges: Vec<BucketRange>) -> Self {
        let mut scope: Vec<VariableId> = groups.iter().flatten().copied().collect();
        scope.sort_unstable();
        scope.dedup();
        let mut groups_of: HashMap<VariableId, Vec<usize>> = HashMap::new();
        for (index, group) in groups.iter().enumerate() {
            for &start in group {
                let owners = groups_of.entry(start).or_default();
                if !owners.contains(&index) {
                    owners.push(index);
                }
            }
        }
        Self {
            weight,
            groups,
            ranges,
            scope,
            groups_of,
        }
    }

    /// Collisions of `group` inside `buckets`: `n(n-1)/2` for a bucket holding `n` of its
    /// occurrences, the same count [`Objective::evaluate`] sums over every bucket.
    fn collisions_in(
        &self,
        group: &[VariableId],
        buckets: &[usize],
        assignment: &HashMap<VariableId, i64>,
    ) -> i64 {
        buckets
            .iter()
            .map(|&bucket| {
                let count = group
                    .iter()
                    .filter(|start| {
                        assignment
                            .get(start)
                            .and_then(|&value| bucket_of(&self.ranges, value))
                            == Some(bucket)
                    })
                    .count() as i64;
                count.saturating_mul(count.saturating_sub(1)) / 2
            })
            .fold(0i64, i64::saturating_add)
    }
}

impl Objective for SpreadObjective {
    fn name(&self) -> &str {
        SOFT_GOAL_OBJECTIVE_NAME
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let mut collisions = 0i64;
        for group in &self.groups {
            let mut per_bucket: BTreeMap<usize, i64> = BTreeMap::new();
            for &start_var in group {
                let Some(&start) = assignment.get(&start_var) else {
                    continue;
                };
                let Some(bucket) = bucket_of(&self.ranges, start) else {
                    continue;
                };
                let count = per_bucket.entry(bucket).or_insert(0);
                *count = count.saturating_add(1);
            }
            for count in per_bucket.values() {
                collisions =
                    collisions.saturating_add(count.saturating_mul(count.saturating_sub(1)) / 2);
            }
        }
        soft_penalty(self.weight, collisions)
    }

    /// Only the groups `var` belongs to, and only the bucket it leaves and the one it enters.
    fn delta(
        &self,
        assignment: &mut HashMap<VariableId, i64>,
        var: VariableId,
        new_value: i64,
    ) -> i64 {
        let Some(owners) = self.groups_of.get(&var) else {
            return 0;
        };
        let old_bucket = assignment
            .get(&var)
            .and_then(|&value| bucket_of(&self.ranges, value));
        let new_bucket = bucket_of(&self.ranges, new_value);
        if old_bucket == new_bucket {
            return 0;
        }
        let buckets: Vec<usize> = [old_bucket, new_bucket].into_iter().flatten().collect();
        let count = |assignment: &HashMap<VariableId, i64>| {
            owners
                .iter()
                .map(|&index| self.collisions_in(&self.groups[index], &buckets, assignment))
                .fold(0i64, i64::saturating_add)
        };
        let before = count(assignment);
        let previous = assignment.insert(var, new_value);
        let after = count(assignment);
        match previous {
            Some(value) => assignment.insert(var, value),
            None => assignment.remove(&var),
        };
        soft_penalty(self.weight, after).saturating_sub(soft_penalty(self.weight, before))
    }

    fn optimistic_bound(&self, _domains: &HashMap<VariableId, Domain>) -> i64 {
        soft_optimistic_bound(self.weight)
    }
}

/// Scores one entity's occupancy against valued windows ([`TimePreference`]).
///
/// The windows are folded into a prefix sum over their span once, so a task's contribution is
/// two lookups whatever the number of windows. Memory is one entry per time unit of the span.
#[derive(Debug)]
struct TimePreferenceObjective {
    tasks: Vec<BucketedTask>,
    /// First time value the prefix covers.
    origin: i64,
    /// `prefix[i]` is the summed value of `[origin, origin + i)`.
    prefix: Vec<i64>,
    /// Never-underestimating bound: every occupied unit in the best window.
    bound: i64,
    scope: Vec<VariableId>,
}

impl TimePreferenceObjective {
    fn new(tasks: Vec<BucketedTask>, windows: &[(TimeWindow, i64)]) -> Self {
        let origin = windows.iter().map(|(w, _)| w.start).min().unwrap_or(0);
        let end = windows.iter().map(|(w, _)| w.end).max().unwrap_or(origin);
        let span = usize::try_from(end.saturating_sub(origin)).unwrap_or(0);
        let mut per_unit = vec![0i64; span];
        for (window, value) in windows {
            let from = usize::try_from(window.start - origin).unwrap_or(0);
            let to = usize::try_from(window.end - origin).unwrap_or(0).min(span);
            for unit in per_unit.iter_mut().take(to).skip(from) {
                *unit = unit.saturating_add(*value);
            }
        }
        let mut prefix = Vec::with_capacity(span + 1);
        prefix.push(0i64);
        for unit in &per_unit {
            prefix.push(prefix.last().copied().unwrap_or(0).saturating_add(*unit));
        }
        let best = per_unit.iter().copied().max().unwrap_or(0).max(0);
        let bound = tasks.iter().fold(0i64, |acc, task| {
            acc.saturating_add(
                best.saturating_mul(task.duration)
                    .saturating_mul(task.demand),
            )
        });
        let mut scope: Vec<VariableId> = tasks
            .iter()
            .flat_map(|task| std::iter::once(task.start).chain(task.presence))
            .collect();
        scope.sort_unstable();
        scope.dedup();
        Self {
            tasks,
            origin,
            prefix,
            bound,
            scope,
        }
    }

    /// Summed value of `[from, to)`, clipped to the span.
    fn value_between(&self, from: i64, to: i64) -> i64 {
        let last = self.prefix.len() as i64 - 1;
        let from = (from - self.origin).clamp(0, last);
        let to = (to - self.origin).clamp(0, last);
        if to <= from {
            return 0;
        }
        self.prefix[to as usize] - self.prefix[from as usize]
    }
}

impl Objective for TimePreferenceObjective {
    fn name(&self) -> &str {
        SOFT_GOAL_OBJECTIVE_NAME
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let mut total = 0i64;
        for task in &self.tasks {
            if task
                .presence
                .is_some_and(|presence| assignment.get(&presence) != Some(&1))
            {
                continue;
            }
            let Some(&start) = assignment.get(&task.start) else {
                continue;
            };
            total = total.saturating_add(
                self.value_between(start, start.saturating_add(task.duration))
                    .saturating_mul(task.demand),
            );
        }
        total
    }

    fn optimistic_bound(&self, _domains: &HashMap<VariableId, Domain>) -> i64 {
        self.bound
    }
}

/// Penalises back-to-back runs of one group's activities longer than `max_run` inside a bucket
/// ([`ConsecutiveRunLimit`]).
#[derive(Debug)]
struct RunObjective {
    weight: i64,
    tasks: Vec<(VariableId, i64)>,
    ranges: Vec<BucketRange>,
    max_run: i64,
    scope: Vec<VariableId>,
}

impl RunObjective {
    fn new(
        weight: i64,
        tasks: Vec<(VariableId, i64)>,
        ranges: Vec<BucketRange>,
        max_run: i64,
    ) -> Self {
        let mut scope: Vec<VariableId> = tasks.iter().map(|(start, _)| *start).collect();
        scope.sort_unstable();
        scope.dedup();
        Self {
            weight,
            tasks,
            ranges,
            max_run,
            scope,
        }
    }
}

impl Objective for RunObjective {
    fn name(&self) -> &str {
        SOFT_GOAL_OBJECTIVE_NAME
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn evaluate(&self, assignment: &HashMap<VariableId, i64>) -> i64 {
        let mut per_bucket: BTreeMap<usize, Vec<(i64, i64)>> = BTreeMap::new();
        for &(start_var, duration) in &self.tasks {
            let Some(&start) = assignment.get(&start_var) else {
                continue;
            };
            let Some(bucket) = bucket_of(&self.ranges, start) else {
                continue;
            };
            per_bucket
                .entry(bucket)
                .or_default()
                .push((start, start.saturating_add(duration)));
        }
        let mut excess = 0i64;
        for intervals in per_bucket.values_mut() {
            intervals.sort_unstable();
            let mut run: Option<(i64, i64)> = None;
            for &(start, end) in intervals.iter() {
                run = match run {
                    Some((from, to)) if start <= to => Some((from, to.max(end))),
                    Some((from, to)) => {
                        excess = excess.saturating_add((to - from - self.max_run).max(0));
                        Some((start, end))
                    }
                    None => Some((start, end)),
                };
            }
            if let Some((from, to)) = run {
                excess = excess.saturating_add((to - from - self.max_run).max(0));
            }
        }
        soft_penalty(self.weight, excess)
    }

    fn optimistic_bound(&self, _domains: &HashMap<VariableId, Domain>) -> i64 {
        soft_optimistic_bound(self.weight)
    }
}

/// True when `objective` is one of the problem-level soft goals built by [`soft_goal_objective`].
fn is_problem_level_objective(objective: &dyn Objective) -> bool {
    objective.name() == SOFT_GOAL_OBJECTIVE_NAME
}

/// Participant memberships grouped by their group, mirroring how [`expand_group_participants`]
/// reads them.
fn group_memberships(
    problem: &SchedulingProblem,
) -> BTreeMap<ParticipantGroupId, Vec<GroupMember>> {
    let mut memberships: BTreeMap<ParticipantGroupId, Vec<GroupMember>> = BTreeMap::new();
    for membership in &problem.group_memberships {
        memberships
            .entry(membership.group)
            .or_default()
            .push(membership.member);
    }
    memberships
}

/// Every participant reachable from `group`, following subgroup memberships. Cycles are tolerated
/// (each group is visited once) since soft goals are built after input validation.
fn group_member_participants(
    group: ParticipantGroupId,
    memberships: &BTreeMap<ParticipantGroupId, Vec<GroupMember>>,
) -> BTreeSet<ParticipantId> {
    let mut participants = BTreeSet::new();
    let mut visiting = BTreeSet::new();
    collect_group_participants(group, memberships, &mut visiting, &mut participants);
    participants
}

fn collect_group_participants(
    group: ParticipantGroupId,
    memberships: &BTreeMap<ParticipantGroupId, Vec<GroupMember>>,
    visiting: &mut BTreeSet<ParticipantGroupId>,
    participants: &mut BTreeSet<ParticipantId>,
) {
    if !visiting.insert(group) {
        return;
    }
    for member in memberships.get(&group).into_iter().flatten() {
        match member {
            GroupMember::Participant(participant) => {
                participants.insert(*participant);
            }
            GroupMember::Group(subgroup) => {
                collect_group_participants(*subgroup, memberships, visiting, participants);
            }
        }
    }
    visiting.remove(&group);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The prepared evaluator of `SelectedResourceCapacity` agrees with `violations` for every
    /// candidate value (timbra Plan 53); a presence variable gets no evaluator.
    #[test]
    fn capacity_move_violations_agree_with_violations() {
        let starts: Vec<VariableId> = (0..10).map(VariableId).collect();
        for capacity in [1, 2] {
            let tasks: Vec<SelectedTask> = (0..14)
                .map(|index| SelectedTask {
                    start: starts[index % 10],
                    duration: [1, 2, 0, 3][index % 4],
                    demand: [1, 1, 2][index % 3],
                    presence: (index % 5 == 0).then(|| VariableId(100 + index as u32)),
                })
                .collect();
            let constraint = SelectedResourceCapacity::new(tasks, capacity);
            assert!(
                constraint
                    .move_violations(&HashMap::new(), VariableId(100))
                    .is_none()
            );

            let mut seed = 0xd1b5_4a32_d192_ed03u64 + u64::from(capacity);
            let mut next = |bound: u64| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed % bound
            };
            let mut assignment = HashMap::new();
            for &start in &starts {
                if next(6) > 0 {
                    assignment.insert(start, next(16) as i64);
                }
            }
            for index in (0..14).filter(|index| index % 5 == 0) {
                assignment.insert(VariableId(100 + index), next(2) as i64);
            }
            for step in 0..1_500 {
                let var = starts[next(10) as usize];
                let by_value = constraint
                    .move_violations(&assignment, var)
                    .expect("an evaluator");
                for value in 0..18 {
                    let mut moved = assignment.clone();
                    moved.insert(var, value);
                    assert_eq!(
                        by_value(value),
                        constraint.violations(&moved),
                        "capacity {capacity}, step {step}: {var:?} to {value}"
                    );
                }
                if next(2) == 0 {
                    assignment.insert(var, next(16) as i64);
                } else if next(4) == 0 {
                    assignment.remove(&var);
                }
            }
        }
    }

    /// Plan 53 (timbra): `IdleObjective` and `SpreadObjective` answer a move with a delta over
    /// the touched tracks and buckets only. It has to equal the difference of two full
    /// evaluations, for every move — starts, presences, values outside every bucket, variables
    /// in several tracks or groups, unassigned ones.
    #[test]
    fn the_local_deltas_equal_two_full_evaluations() {
        let ranges: Vec<BucketRange> = (0..5)
            .map(|day| BucketRange::new(day * 6, day * 6 + 6, day as usize))
            .collect();
        let starts: Vec<VariableId> = (0..30).map(VariableId).collect();
        let presence = |index: u32| (index < 10).then(|| VariableId(100 + index));
        let task = |index: u32| {
            let task = BucketedTask::new(starts[index as usize], 1 + i64::from(index % 2), 1);
            match presence(index) {
                Some(var) => task.with_presence(var),
                None => task,
            }
        };
        // Overlapping membership: most tasks sit in two tracks, as a lesson sits with its class
        // and its teacher.
        let tracks: Vec<Vec<BucketedTask>> = (0..6)
            .map(|track| {
                (0..30)
                    .filter(|i| i % 6 == track || (i * 7) % 6 == track)
                    .map(task)
                    .collect()
            })
            .collect();
        let groups: Vec<Vec<VariableId>> = (0..8)
            .map(|group| {
                (0..30)
                    .filter(|i| i % 8 == group || *i == 3)
                    .map(|i| starts[i as usize])
                    .collect()
            })
            .collect();
        let objectives: Vec<Box<dyn Objective>> = vec![
            Box::new(IdleObjective::new(3, tracks, ranges.clone())),
            Box::new(SpreadObjective::new(2, groups, ranges)),
        ];

        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        let mut assignment: HashMap<VariableId, i64> = HashMap::new();
        for (index, &start) in starts.iter().enumerate() {
            if next(10) > 0 {
                assignment.insert(start, next(32) as i64);
            }
            if let Some(var) = presence(index as u32) {
                assignment.insert(var, next(2) as i64);
            }
        }
        let variables: Vec<VariableId> = starts
            .iter()
            .copied()
            .chain((0..10).map(|i| VariableId(100 + i)))
            .collect();

        for step in 0..5_000 {
            let var = variables[next(variables.len() as u64) as usize];
            let value = if var.0 >= 100 {
                next(2) as i64
            } else {
                next(32) as i64
            };
            for objective in &objectives {
                let before = objective.evaluate(&assignment);
                let unchanged = assignment.clone();
                let delta = objective.delta(&mut assignment, var, value);
                assert_eq!(
                    assignment, unchanged,
                    "step {step}: delta must restore the assignment"
                );
                let mut moved = assignment.clone();
                moved.insert(var, value);
                assert_eq!(
                    delta,
                    objective.evaluate(&moved) - before,
                    "step {step}: {:?} moving {var:?} to {value}",
                    objective
                );
            }
            if next(2) == 0 {
                assignment.insert(var, value);
            }
        }
    }

    /// The guard in `InternalCompiled::solve_result`: an assignment that breaks a hard
    /// constraint must not be handed on as a schedule, whatever the search claims about it.
    ///
    /// The problem itself is satisfiable — two four-unit activities fit one after the other in a
    /// ten-unit window — so a rejection here can only come from the returned assignment, not from
    /// the model.
    #[test]
    fn an_assignment_violating_hard_constraints_is_withheld() {
        let room = Resource::new(ResourceId(1), "Room", 1);
        let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 10), 4)
            .with_requirement(ResourceRequirement::new(room.id(), 1));
        let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 10), 4)
            .with_requirement(ResourceRequirement::new(room.id(), 1));
        let compiled = compile(&SchedulingProblem::new(
            vec![room],
            vec![],
            vec![first, second],
        ))
        .expect("problem compiles");

        // Both activities start at 0, so both hold the one unary resource at once. No real search
        // returns this; a broken portfolio did, on 83 rules at a time, and reported success.
        let mut assignment: HashMap<VariableId, i64> = HashMap::new();
        for &(start, end) in compiled.internal.variables.values() {
            assignment.insert(start, 0);
            assignment.insert(end, 4);
        }
        let claimed = unifier::Solution {
            assignment,
            score: unifier::HardSoftScore::feasible(0),
        };

        // Pin down what makes this assignment invalid, so the rejection below cannot pass for
        // some unrelated reason.
        let check = compiled
            .internal
            .check(&compiled.internal.public_solution(claimed.clone()));
        assert!(
            check
                .hard_violations
                .iter()
                .any(|conflict| conflict.constraint_name == "NoOverlap"),
            "expected the double-booked resource to show up, got {:?}",
            check.hard_violations
        );
        assert!(
            !compiled
                .internal
                .holds_hard_constraints(&claimed.assignment),
            "and the guard has to see it on the search's own assignment, which is what it reads"
        );

        let outcome = SolveOutcome {
            status: UnifierSolveStatus::Feasible,
            solution: Some(claimed),
            statistics: SearchStatistics::default(),
            bound: None,
            best_effort: None,
        };

        let result = compiled.internal.solve_result(outcome);

        assert_eq!(
            result.status,
            SolveStatus::Aborted(AbortReason::RejectedSolution)
        );
        assert!(
            result.solution.is_none(),
            "an assignment that breaks the rules must not leave as a schedule"
        );
        assert!(
            !result.statistics.optimal,
            "an optimum that violates hard constraints is not an optimum"
        );
    }

    /// The guard stays out of the way of a schedule that does hold: same problem, an arrangement
    /// that actually works, passed through untouched.
    #[test]
    fn a_valid_assignment_passes_the_guard() {
        let room = Resource::new(ResourceId(1), "Room", 1);
        let first = Activity::new(ActivityId(1), "first", TimeWindow::new(0, 10), 4)
            .with_requirement(ResourceRequirement::new(room.id(), 1));
        let second = Activity::new(ActivityId(2), "second", TimeWindow::new(0, 10), 4)
            .with_requirement(ResourceRequirement::new(room.id(), 1));
        let compiled = compile(&SchedulingProblem::new(
            vec![room],
            vec![],
            vec![first, second],
        ))
        .expect("problem compiles");

        let result = compiled.solve();

        assert_eq!(result.status, SolveStatus::Feasible);
        assert!(result.solution.is_some());
    }
}
