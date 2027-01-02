use crate::batch::{InternalCompiled, build_internal};
use crate::model::{
    Activity, ActivityId, Assignment, Conflict, ConflictSeverity, EntityRef, Participant,
    ParticipantId, ProposedActivity, Resource, ResourceId, ResourcePool, ResourcePoolId,
    ResourceRequirement,
};
use std::collections::{BTreeMap, BTreeSet};
use unifier::VariableId;
use unifier::constraint::Assignment as UnifierAssignment;

/// In-memory snapshot used for synchronous single-activity feasibility checks.
#[derive(Debug, Default)]
pub struct SchedulingState {
    resources: BTreeMap<ResourceId, Resource>,
    participants: BTreeMap<ParticipantId, Participant>,
    resource_pools: BTreeMap<ResourcePoolId, ResourcePool>,
    committed: BTreeMap<ActivityId, Committed>,
    activities_by_resource: BTreeMap<ResourceId, BTreeSet<ActivityId>>,
    activities_by_participant: BTreeMap<ParticipantId, BTreeSet<ActivityId>>,
    next_activity_id: u64,
}

/// A committed activity with the resources it was given.
#[derive(Debug)]
struct Committed {
    activity: Activity,
    assignment: Assignment,
    /// The resource and parallel units each requirement booked — what `assignment.resources`
    /// condenses to a set.
    booked: Vec<(ResourceId, u32)>,
}

/// A proposal that fits: the resource each of its requirements gets, and the advisory conflicts.
struct Accepted {
    booked: Vec<(ResourceId, u32)>,
    warnings: Vec<Conflict>,
}

impl SchedulingState {
    pub fn new(
        resources: impl IntoIterator<Item = Resource>,
        participants: impl IntoIterator<Item = Participant>,
        resource_pools: impl IntoIterator<Item = ResourcePool>,
    ) -> Self {
        Self {
            resources: resources
                .into_iter()
                .map(|resource| (resource.id(), resource))
                .collect(),
            participants: participants
                .into_iter()
                .map(|participant| (participant.id(), participant.without_minimum_load()))
                .collect(),
            resource_pools: resource_pools
                .into_iter()
                .map(|pool| (pool.id, pool))
                .collect(),
            committed: BTreeMap::new(),
            activities_by_resource: BTreeMap::new(),
            activities_by_participant: BTreeMap::new(),
            next_activity_id: 0,
        }
    }

    /// Evaluates one create or move operation without invoking a solver.
    ///
    /// A requirement naming a pool, a type or candidates fits if one of the matching resources is
    /// free; if none is, the conflicts of every candidate are reported. Committed activities keep
    /// the resources they were given.
    pub fn check_feasibility(&self, proposal: &ProposedActivity) -> Vec<Conflict> {
        match self.evaluate(proposal) {
            Ok(accepted) => accepted.warnings,
            Err(conflicts) => conflicts,
        }
    }

    fn evaluate(&self, proposal: &ProposedActivity) -> Result<Accepted, Vec<Conflict>> {
        let activity_id = proposal
            .excluded_activity()
            .unwrap_or(ActivityId(self.next_activity_id));
        if let Some(excluded) = proposal.excluded_activity()
            && !self.committed.contains_key(&excluded)
        {
            return Err(vec![model_conflict(format!(
                "Cannot exclude unknown activity {excluded}"
            ))]);
        }

        let Some(duration) = proposal.window().duration() else {
            return Err(vec![model_conflict("Activity time window is invalid")]);
        };
        let mut proposed_activity =
            Activity::new(activity_id, proposal.name(), proposal.window(), duration);
        for &participant in proposal.participants() {
            proposed_activity = proposed_activity.with_participant(participant);
        }
        for requirement in proposal.requirements() {
            proposed_activity = proposed_activity.with_requirement(requirement.clone());
        }
        for &participant in proposal.presence_of() {
            proposed_activity = proposed_activity.with_presence_of(participant);
        }

        let mut relevant = BTreeSet::new();
        for requirement in proposal.requirements() {
            for resource in self.matching_resources(requirement) {
                if let Some(activities) = self.activities_by_resource.get(&resource) {
                    relevant.extend(activities);
                }
            }
        }
        for participant in proposal.participants().iter().chain(proposal.presence_of()) {
            if let Some(activities) = self.activities_by_participant.get(participant) {
                relevant.extend(activities);
            }
        }
        // Moving somebody's activity can leave one behind that needs them to be occupied.
        relevant.extend(self.committed.iter().filter_map(|(id, held)| {
            held.activity
                .presence_of()
                .iter()
                .any(|needed| proposal.participants().contains(needed))
                .then_some(id)
        }));
        if let Some(excluded) = proposal.excluded_activity() {
            relevant.remove(&excluded);
        }
        let existing: Vec<&Committed> = relevant
            .iter()
            .filter_map(|activity| self.committed.get(activity))
            .collect();
        let mut activities: Vec<Activity> =
            existing.iter().map(|booked| as_booked(booked)).collect();
        activities.push(proposed_activity);

        let resources: Vec<Resource> = self.resources.values().cloned().collect();
        let participants: Vec<Participant> = self.participants.values().cloned().collect();
        let resource_pools: Vec<ResourcePool> = self.resource_pools.values().cloned().collect();
        let compiled = match build_internal(&resources, &participants, &activities, &resource_pools)
        {
            Ok(compiled) => compiled,
            Err(error) => {
                return Err(error
                    .messages()
                    .iter()
                    .cloned()
                    .map(model_conflict)
                    .collect());
            }
        };

        let mut committed = UnifierAssignment::new();
        for existing in existing {
            let (start, end) = compiled.variables_for(existing.activity.id());
            committed.insert(start, existing.assignment.window.start);
            committed.insert(end, existing.assignment.window.end);
        }
        // A moved activity keeps its resource where it can.
        let current: BTreeSet<ResourceId> = self
            .committed
            .get(&activity_id)
            .map(|committed| committed.assignment.resources.iter().copied().collect())
            .unwrap_or_default();
        let mut slots = compiled
            .selected_resources
            .get(&activity_id)
            .cloned()
            .unwrap_or_default();
        for slot in &mut slots {
            slot.sort_by_key(|(resource, _)| !current.contains(resource));
        }
        let (start, end) = compiled.variables_for(activity_id);
        let mut proposed = vec![
            (start, proposal.window().start),
            (end, proposal.window().end),
        ];
        let mut chosen = Vec::new();
        let warnings = choose_resources(&compiled, &committed, &slots, &mut proposed, &mut chosen)?;

        let mut chosen = chosen.into_iter();
        let booked = proposal
            .requirements()
            .iter()
            .map(|requirement| {
                let resource = requirement
                    .exact_resource()
                    .or_else(|| chosen.next())
                    .expect("every flexible requirement got a resource");
                (resource, requirement.parallel_units())
            })
            .collect();
        Ok(Accepted { booked, warnings })
    }

    /// Commits a proposal when it has no blocking conflicts. Advisory conflicts do not block.
    ///
    /// The activity's [`Assignment`] names the resource each requirement was given (see
    /// [`Self::assignment`]); it stays booked until the activity is moved or cancelled.
    pub fn commit(&mut self, proposal: ProposedActivity) -> Result<ActivityId, Vec<Conflict>> {
        let Accepted { booked, .. } = self.evaluate(&proposal)?;

        let activity_id = proposal
            .excluded_activity()
            .unwrap_or(ActivityId(self.next_activity_id));
        let duration = proposal
            .window()
            .duration()
            .expect("validated by check_feasibility");
        let mut activity = Activity::new(activity_id, proposal.name(), proposal.window(), duration);
        for &participant in proposal.participants() {
            activity = activity.with_participant(participant);
        }
        for requirement in proposal.requirements() {
            activity = activity.with_requirement(requirement.clone());
        }
        for &participant in proposal.presence_of() {
            activity = activity.with_presence_of(participant);
        }
        let mut assignment = Assignment::new(activity_id, proposal.window());
        assignment.resources = booked.iter().map(|&(resource, _)| resource).collect();
        assignment.resources.sort_unstable();
        assignment.resources.dedup();
        assignment.participants = proposal.participants().to_vec();
        assignment.participants.sort_unstable();
        assignment.participants.dedup();
        if let Some(previous) = self.committed.remove(&activity_id) {
            self.remove_from_indexes(&previous.assignment);
        }
        self.add_to_indexes(&assignment);
        self.committed.insert(
            activity_id,
            Committed {
                activity,
                assignment,
                booked,
            },
        );
        if proposal.excluded_activity().is_none() {
            self.next_activity_id = self.next_activity_id.saturating_add(1);
        }
        Ok(activity_id)
    }

    pub fn cancel(&mut self, activity: ActivityId) -> Option<(Activity, Assignment)> {
        let committed = self.committed.remove(&activity)?;
        self.remove_from_indexes(&committed.assignment);
        Some((committed.activity, committed.assignment))
    }

    pub fn activity(&self, activity: ActivityId) -> Option<&Activity> {
        self.committed
            .get(&activity)
            .map(|committed| &committed.activity)
    }

    pub fn assignment(&self, activity: ActivityId) -> Option<&Assignment> {
        self.committed
            .get(&activity)
            .map(|committed| &committed.assignment)
    }

    pub fn proposal_for(&self, activity: ActivityId) -> Option<ProposedActivity> {
        let Committed {
            activity,
            assignment,
            ..
        } = self.committed.get(&activity)?;
        let mut proposal =
            ProposedActivity::new(activity.name(), assignment.window).excluding(activity.id());
        for &participant in activity.participants() {
            proposal = proposal.with_participant(participant);
        }
        for requirement in activity.requirements() {
            proposal = proposal.with_requirement(requirement.clone());
        }
        for &participant in activity.presence_of() {
            proposal = proposal.with_presence_of(participant);
        }
        Some(proposal)
    }

    pub fn len(&self) -> usize {
        self.committed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.committed.is_empty()
    }

    fn add_to_indexes(&mut self, assignment: &Assignment) {
        for &resource in &assignment.resources {
            self.activities_by_resource
                .entry(resource)
                .or_default()
                .insert(assignment.activity);
        }
        for &participant in &assignment.participants {
            self.activities_by_participant
                .entry(participant)
                .or_default()
                .insert(assignment.activity);
        }
    }

    fn remove_from_indexes(&mut self, assignment: &Assignment) {
        for resource in &assignment.resources {
            if let Some(activities) = self.activities_by_resource.get_mut(resource) {
                activities.remove(&assignment.activity);
            }
        }
        for participant in &assignment.participants {
            if let Some(activities) = self.activities_by_participant.get_mut(participant) {
                activities.remove(&assignment.activity);
            }
        }
    }

    fn matching_resources(&self, requirement: &ResourceRequirement) -> Vec<ResourceId> {
        self.resources
            .values()
            .filter(|resource| {
                requirement
                    .exact_resource()
                    .is_none_or(|id| id == resource.id())
                    && requirement
                        .resource_type()
                        .is_none_or(|kind| kind == resource.resource_type())
                    && requirement.fits_capacity_of(resource)
                    && requirement
                        .required_features()
                        .is_subset(resource.features())
                    && (requirement.candidates().is_empty()
                        || requirement.candidates().contains(&resource.id()))
                    && requirement.pool().is_none_or(|pool| {
                        self.resource_pools
                            .get(&pool)
                            .is_some_and(|pool| pool.resources.contains(&resource.id()))
                    })
            })
            .map(Resource::id)
            .collect()
    }
}

/// Gives each of `slots` the first resource that adds no blocking conflict to `proposed`, and
/// returns the advisory conflicts left. If no choice fits, the conflicts of everything tried are
/// returned.
fn choose_resources(
    compiled: &InternalCompiled,
    committed: &UnifierAssignment,
    slots: &[Vec<(ResourceId, VariableId)>],
    proposed: &mut Vec<(VariableId, i64)>,
    chosen: &mut Vec<ResourceId>,
) -> Result<Vec<Conflict>, Vec<Conflict>> {
    let conflicts = compiled.check_incremental(committed, proposed);
    if conflicts
        .iter()
        .any(|conflict| conflict.severity == ConflictSeverity::Blocking)
    {
        return Err(conflicts);
    }
    let Some((slot, rest)) = slots.split_first() else {
        return Ok(conflicts);
    };
    let mut refused: Vec<Conflict> = Vec::new();
    for &(resource, presence) in slot {
        proposed.push((presence, 1));
        chosen.push(resource);
        match choose_resources(compiled, committed, rest, proposed, chosen) {
            Ok(warnings) => return Ok(warnings),
            Err(conflicts) => {
                for conflict in conflicts {
                    if !refused.contains(&conflict) {
                        refused.push(conflict);
                    }
                }
            }
        }
        proposed.pop();
        chosen.pop();
    }
    Err(refused)
}

/// The committed activity as it stands: in its window, requiring exactly the resources it was
/// given.
fn as_booked(committed: &Committed) -> Activity {
    let activity = &committed.activity;
    let mut copy = Activity::new(
        activity.id(),
        activity.name(),
        committed.assignment.window,
        activity.duration(),
    );
    for &participant in activity.participants() {
        copy = copy.with_participant(participant);
    }
    for &(resource, units) in &committed.booked {
        copy = copy.with_requirement(ResourceRequirement::new(resource, units));
    }
    for &participant in activity.presence_of() {
        copy = copy.with_presence_of(participant);
    }
    copy
}

fn model_conflict(message: impl Into<String>) -> Conflict {
    Conflict {
        severity: ConflictSeverity::Blocking,
        constraint_name: "Model".to_string(),
        involved: Vec::new(),
        entity: None::<EntityRef>,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_requirements_are_indexed_only_under_pool_members() {
        let member = Resource::new(ResourceId(1), "member", 1);
        let outside = Resource::new(ResourceId(2), "outside", 1);
        let pool = ResourcePool::new(ResourcePoolId(1), "rooms", [member.id()]);
        let mut state = SchedulingState::new([member, outside], [], [pool]);

        state
            .commit(
                ProposedActivity::new("pooled", crate::TimeWindow::new(0, 1))
                    .with_requirement(ResourceRequirement::from_pool(ResourcePoolId(1), 1)),
            )
            .unwrap();

        assert_eq!(
            state
                .activities_by_resource
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![ResourceId(1)]
        );
    }
}
