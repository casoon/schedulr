use crate::batch::{
    InternalCompiled, StabilityAssignment, StabilityBaseline, compile_with_stability,
    duration_as_i64,
};
use crate::{
    ActivityId, CancellationToken, CompiledProblem, ScoreLevel, ScoreRule, ScoreRuleKind, Solution,
    SolveOptions, SolveResult,
};
use std::collections::BTreeSet;
use std::time::Duration;
use unifier::solver::SharedIncumbent;
use unifier::{Assignment, LnsSolver, SolverOptions, VariableId};

#[derive(Debug, Clone)]
pub struct RepairOptions {
    pub change_penalty: i64,
    /// `Strong` penalty for a resource/participant selection deviating from the baseline
    /// (plan 31, E0.2). `None` means "use [`Self::change_penalty`]", so a caller that only tunes
    /// the start penalty does not have to name this one as well (plan: "Default = change_penalty").
    pub assignment_change_penalty: Option<i64>,
    /// Activities whose time, participants and resources are pinned to their baseline values
    /// (plan 31, E0.2).
    pub frozen: BTreeSet<ActivityId>,
    /// Handle a caller can use to interrupt the repair search from another thread/task.
    pub cancellation: Option<CancellationToken>,
    pub destroy_fraction: f64,
    pub time_limit: Duration,
}

impl Default for RepairOptions {
    fn default() -> Self {
        Self {
            change_penalty: 1_000_000,
            assignment_change_penalty: None,
            frozen: BTreeSet::new(),
            cancellation: None,
            destroy_fraction: 0.3,
            time_limit: Duration::from_secs(1),
        }
    }
}

/// Whether [`CompiledProblem::repair_with_outcome`] actually repaired from the baseline or had to
/// fall back to a fresh solve because the stability-augmented problem did not compile
/// (plan 31, E0.2). A caller that shows a plan as a "repair" must check this first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairOutcome {
    /// The large neighbourhood search ran from the baseline.
    Repaired,
    /// Compilation failed and a fresh solve produced the plan instead. It keeps to the time
    /// limit, the cancellation token and the `frozen` activities, but to nothing else of the
    /// baseline.
    FellBackToSolve,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairResult {
    pub outcome: RepairOutcome,
    pub result: SolveResult,
}

impl InternalCompiled {
    /// `values` with a value in its domain for every variable: the nearest one where a value is not
    /// allowed any more, the first start and the first open candidates where there is none.
    ///
    /// `LnsSolver::solve_from` drops a baseline that leaves out as much as one variable and solves
    /// afresh. What breaks a rule here it repairs.
    fn filled_up(&self, mut values: Assignment) -> Assignment {
        let domains = self.graph.domains();
        let nearest = |variable: VariableId, wanted: i64| {
            let domain = &domains[&variable];
            if domain.contains(wanted) {
                return wanted;
            }
            domain
                .values()
                .into_iter()
                .min_by_key(|value| value.abs_diff(wanted))
                .expect("a validated graph has no empty domain")
        };
        for (id, &(start, end)) in &self.variables {
            let wanted = values.get(&start).copied().unwrap_or(i64::MIN);
            let at = nearest(start, wanted);
            values.insert(start, at);
            values.insert(
                end,
                nearest(end, at + duration_as_i64(self.activities[id].duration())),
            );
        }
        let slots = |variables: Vec<VariableId>| {
            let taken = variables
                .iter()
                .copied()
                .find(|variable| values.get(variable) == Some(&1) && domains[variable].contains(1))
                .or_else(|| {
                    variables
                        .iter()
                        .copied()
                        .find(|variable| domains[variable].contains(1))
                });
            variables
                .into_iter()
                .map(|variable| {
                    (
                        variable,
                        nearest(variable, i64::from(taken == Some(variable))),
                    )
                })
                .collect::<Vec<_>>()
        };
        let resources = self.selected_resources.values().flatten();
        let participants = self.selected_participants.values().flatten();
        let chosen: Vec<(VariableId, i64)> = resources
            .map(|slot| slot.iter().map(|&(_, variable)| variable).collect())
            .chain(participants.map(|slot| slot.iter().map(|&(_, variable)| variable).collect()))
            .flat_map(slots)
            .collect();
        values.extend(chosen);
        values
    }
}

impl CompiledProblem {
    /// Re-solves around a baseline using a strong penalty per changed assignment and LNS.
    ///
    /// The returned [`SolveResult`] is exactly [`Self::repair_with_outcome`]'s `result`; use that
    /// method when the caller must distinguish a repair from a fallback solve.
    pub fn repair(&self, baseline: &Solution, options: &RepairOptions) -> SolveResult {
        self.repair_with_outcome(baseline, options).result
    }

    /// Like [`Self::repair`], but reports whether a fresh solve was substituted because the
    /// stability-augmented problem failed to compile (plan 31, E0.2).
    pub fn repair_with_outcome(
        &self,
        baseline: &Solution,
        options: &RepairOptions,
    ) -> RepairResult {
        let mut problem = self.problem.clone();
        problem
            .score_rules
            .extend(baseline.assignments.iter().map(|assignment| ScoreRule {
                category: "stability".to_string(),
                level: ScoreLevel::Strong,
                activity: assignment.activity,
                weight: options.change_penalty,
                kind: ScoreRuleKind::KeepStart(assignment.window.start),
            }));
        let mut stability = StabilityBaseline {
            assignments: baseline
                .assignments
                .iter()
                .map(|assignment| {
                    (
                        assignment.activity,
                        StabilityAssignment {
                            start: assignment.window.start,
                            resources: assignment.resources.iter().copied().collect(),
                            participants: assignment.participants.iter().copied().collect(),
                        },
                    )
                })
                .collect(),
            assignment_change_penalty: options
                .assignment_change_penalty
                .unwrap_or(options.change_penalty),
            frozen: options.frozen.clone(),
        };
        let Ok(compiled) = compile_with_stability(&problem, Some(&stability)) else {
            stability
                .assignments
                .retain(|activity, _| options.frozen.contains(activity));
            let pinned = compile_with_stability(&self.problem, Some(&stability))
                .expect("pinning variables of a problem that compiled cannot make it invalid");
            return RepairResult {
                outcome: RepairOutcome::FellBackToSolve,
                result: pinned.solve_with(&SolveOptions {
                    time_limit: Some(options.time_limit),
                    cancellation_token: options.cancellation.clone(),
                    ..SolveOptions::default()
                }),
            };
        };
        // The unit search keeps what may stay, and it alone moves activities that are tied together
        // or that only a chain of others can make room for.
        let named = compiled.internal.assignment_map(baseline);
        let units = compiled
            .internal
            .placer(&problem, Some(baseline))
            .map(|placer| (placer, named.clone()));
        let values = compiled.internal.filled_up(named);
        let incumbent = SharedIncumbent::new();
        let outcome = compiled.internal.alongside(
            units.as_ref(),
            &SolverOptions {
                time_limit: Some(options.time_limit),
                cancellation_token: options.cancellation.clone(),
                ..SolverOptions::default()
            },
            &incumbent,
            |solver_options| {
                LnsSolver::new(options.destroy_fraction).solve_from(
                    &compiled.internal.graph,
                    &values,
                    solver_options,
                )
            },
        );
        RepairResult {
            outcome: RepairOutcome::Repaired,
            result: compiled.internal.solve_result(outcome),
        }
    }
}
