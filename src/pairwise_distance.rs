//! Minimum distance between all starts of a holder as **one** constraint — the soft form of
//! `MinimumBreak` (timbra plan/69, step 0), and the part of the hard form that depends on whom
//! the search selects.
//!
//! The hard form posts one `MinimumDistance` per pair the holder certainly has. As a preference
//! that would be a separate objective per pair, and objectives are scanned on every move:
//! n(n-1)/2 of them for n appointments. The same goes for a holder who is a candidate in many
//! activities. Here one constraint counts all pairs that are too close.

use std::collections::HashMap;
use unifier::VariableId;
use unifier::constraint::{Assignment, Constraint, Explanation, PropagationResult};
use unifier::model::domain::TrailedDomains;

#[derive(Debug, Clone)]
pub(crate) struct PairwiseDistance {
    /// Starts of the activities the holder certainly has.
    certain: Vec<VariableId>,
    /// `(start, presence)` of the activities the holder is a candidate for, sorted by start.
    selectable: Vec<(VariableId, VariableId)>,
    min_distance: i64,
    /// Whether pairs of two certain starts are left to other constraints.
    skip_certain_pairs: bool,
    scope: Vec<VariableId>,
}

impl PairwiseDistance {
    pub(crate) fn new(
        certain: Vec<VariableId>,
        mut selectable: Vec<(VariableId, VariableId)>,
        min_distance: i64,
    ) -> Self {
        selectable.sort_unstable();
        let mut scope = certain.clone();
        scope.extend(
            selectable
                .iter()
                .flat_map(|&(start, presence)| [start, presence]),
        );
        scope.sort_unstable();
        scope.dedup();
        Self {
            certain,
            selectable,
            min_distance,
            skip_certain_pairs: false,
            scope,
        }
    }

    /// Counts only pairs with at least one selectable activity — for the hard rule, whose certain
    /// pairs have a `MinimumDistance` of their own.
    pub(crate) fn without_certain_pairs(mut self) -> Self {
        self.skip_certain_pairs = true;
        self
    }

    /// Starts of the activities the holder is selected for. One that fills two requirements of the
    /// same activity still has that activity once.
    fn selected<'a>(
        &'a self,
        assignment: &'a HashMap<VariableId, i64>,
    ) -> impl Iterator<Item = VariableId> + 'a {
        let mut last = None;
        self.selectable
            .iter()
            .filter(|(_, presence)| assignment.get(presence) == Some(&1))
            .map(|&(start, _)| start)
            .filter(move |&start| last.replace(start) != Some(start))
    }

    fn count(&self, assignment: &HashMap<VariableId, i64>) -> u32 {
        let certain: Vec<i64> = self
            .certain
            .iter()
            .filter_map(|start| assignment.get(start).copied())
            .collect();
        let mut all = certain.clone();
        all.extend(
            self.selected(assignment)
                .filter_map(|start| assignment.get(&start).copied()),
        );
        let pairs = self.close_pairs(all);
        if self.skip_certain_pairs {
            pairs - self.close_pairs(certain)
        } else {
            pairs
        }
    }

    /// Pairs of `values` with `|a - b| < min_distance`. Sorted, then two pointers: O(n log n)
    /// instead of O(n²).
    fn close_pairs(&self, mut values: Vec<i64>) -> u32 {
        values.sort_unstable();
        let mut pairs = 0u32;
        let mut upper = 0;
        for (index, &value) in values.iter().enumerate() {
            upper = upper.max(index + 1);
            while upper < values.len() && values[upper].saturating_sub(value) < self.min_distance {
                upper += 1;
            }
            pairs = pairs.saturating_add(u32::try_from(upper - index - 1).unwrap_or(u32::MAX));
        }
        pairs
    }
}

impl Constraint for PairwiseDistance {
    fn name(&self) -> &str {
        "MinimumBreak"
    }

    fn scope(&self) -> &[VariableId] {
        &self.scope
    }

    fn is_satisfied(&self, assignment: &HashMap<VariableId, i64>) -> bool {
        self.count(assignment) == 0
    }

    /// Every pair that is too close counts: moving one appointment away is visible to the search.
    fn violations(&self, assignment: &HashMap<VariableId, i64>) -> u32 {
        self.count(assignment)
    }

    /// Names every activity in a pair that is too close and involves a selected one.
    fn explain(&self, assignment: &Assignment) -> Option<Explanation> {
        let value = |start: VariableId| Some((start, *assignment.get(&start)?));
        let selected: Vec<(VariableId, i64)> =
            self.selected(assignment).filter_map(value).collect();
        let others: Vec<(VariableId, i64)> = self
            .certain
            .iter()
            .copied()
            .filter_map(value)
            .chain(selected.iter().copied())
            .collect();
        let mut involved: Vec<VariableId> = selected
            .iter()
            .flat_map(|&(start, at)| {
                others
                    .iter()
                    .filter(move |&&(other, value)| {
                        other != start && (at - value).abs() < self.min_distance
                    })
                    .flat_map(move |&(other, _)| [start, other])
            })
            .collect();
        involved.sort_unstable();
        involved.dedup();
        (!involved.is_empty()).then(|| Explanation {
            constraint_name: "MinimumBreak",
            involved,
            message: format!(
                "starts are closer than the minimum distance of {}",
                self.min_distance
            ),
        })
    }

    /// No domain filtering: the certain pairs of the hard form filter through their own
    /// constraints, and for the others the holder is not decided yet.
    fn propagate(&self, _domains: &mut TrailedDomains) -> PropagationResult {
        PropagationResult::Success { changed: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_every_pair_closer_than_the_distance() {
        let vars = [VariableId(0), VariableId(1), VariableId(2), VariableId(3)];
        let rule = PairwiseDistance::new(vars.to_vec(), Vec::new(), 2);
        // Some pairs of 0,1,2 are too close: (0,1), (1,2); 0 and 2 are 2 apart — enough.
        let assignment = HashMap::from([(vars[0], 0), (vars[1], 1), (vars[2], 2), (vars[3], 10)]);
        assert_eq!(rule.violations(&assignment), 2);

        let same_slot = HashMap::from([(vars[0], 5), (vars[1], 5), (vars[2], 5)]);
        assert_eq!(rule.violations(&same_slot), 3);

        let apart = HashMap::from([(vars[0], 0), (vars[1], 2), (vars[2], 4)]);
        assert!(rule.is_satisfied(&apart));
    }

    #[test]
    fn counts_a_selectable_start_only_once_it_is_selected() {
        let [a, b, c, on_c, also_c] = [0, 1, 2, 3, 4].map(VariableId);
        // `c` is offered by two requirements; `a` and `b` are certain and too close by themselves.
        let all = PairwiseDistance::new(vec![a, b], vec![(c, on_c), (c, also_c)], 2);
        let conditional = all.clone().without_certain_pairs();
        let mut assignment = HashMap::from([(a, 0), (b, 1), (c, 1), (on_c, 0), (also_c, 0)]);
        assert_eq!(all.violations(&assignment), 1);
        assert_eq!(conditional.violations(&assignment), 0);

        assignment.extend([(on_c, 1), (also_c, 1)]);
        assert_eq!(
            all.violations(&assignment),
            3,
            "c counts once, against a and b"
        );
        assert_eq!(conditional.violations(&assignment), 2);
        let explanation = conditional.explain(&assignment).expect("violated");
        assert_eq!(explanation.involved, vec![a, b, c]);
    }
}
