use schedulr::{
    ConflictSeverity, Participant, ParticipantId, ProposedActivity, Resource, ResourceId,
    ResourcePool, ResourcePoolId, ResourceRequirement, SchedulingState, TimeWindow,
};

fn state() -> SchedulingState {
    SchedulingState::new(
        [Resource::new(ResourceId(1), "room", 1)],
        [
            Participant::new(ParticipantId(1), "Alex"),
            Participant::new(ParticipantId(2), "Blair"),
        ],
        [],
    )
}

fn appointment(start: i64, end: i64) -> ProposedActivity {
    ProposedActivity::new("appointment", TimeWindow::new(start, end))
        .with_requirement(ResourceRequirement::new(ResourceId(1), 1))
        .with_participant(ParticipantId(1))
}

#[test]
fn create_checks_and_commits_one_activity() {
    let mut state = state();
    let first = state.commit(appointment(10, 20)).expect("first slot fits");
    assert_eq!(state.len(), 1);

    let conflicts = state.check_feasibility(&appointment(15, 25));
    assert!(conflicts.iter().any(|conflict| {
        conflict.severity == ConflictSeverity::Blocking && conflict.involved.contains(&first)
    }));
}

#[test]
fn move_excludes_the_activity_old_assignment() {
    let mut state = state();
    let activity = state.commit(appointment(10, 20)).expect("first slot fits");
    let moved = appointment(15, 25).excluding(activity);
    assert!(state.check_feasibility(&moved).is_empty());
    assert_eq!(state.commit(moved).expect("move fits"), activity);
    assert_eq!(
        state.assignment(activity).unwrap().window,
        TimeWindow::new(15, 25)
    );
}

#[test]
fn cancel_removes_the_activity_without_solving() {
    let mut state = state();
    let activity = state.commit(appointment(10, 20)).expect("first slot fits");
    assert!(state.cancel(activity).is_some());
    assert!(state.is_empty());
    assert!(state.check_feasibility(&appointment(10, 20)).is_empty());
}

#[test]
fn adding_participant_reports_an_advisory_overlap() {
    let mut state = state();
    state
        .commit(
            ProposedActivity::new("other", TimeWindow::new(10, 20))
                .with_participant(ParticipantId(2)),
        )
        .expect("first participant is free");
    let activity = state
        .commit(appointment(10, 20).with_participant(ParticipantId(1)))
        .expect("different participant and unused room fit");

    let mut changed = state.proposal_for(activity).unwrap();
    changed.add_participant(ParticipantId(2));
    let conflicts = state.check_feasibility(&changed);
    assert!(conflicts.iter().any(|conflict| {
        conflict.severity == ConflictSeverity::Advisory && conflict.message.contains("Blair")
    }));
    assert_eq!(
        state.commit(changed).expect("advisories do not block"),
        activity
    );
}

/// Rooms 1..=`rooms`, all of type "room" and all in pool 1.
fn rooms(rooms: u64) -> SchedulingState {
    let rooms: Vec<Resource> = (1..=rooms)
        .map(|id| Resource::new(ResourceId(id), format!("room {id}"), 1).with_type("room"))
        .collect();
    let pool = ResourcePool::new(ResourcePoolId(1), "rooms", rooms.iter().map(Resource::id));
    SchedulingState::new(rooms, [], [pool])
}

fn booking(start: i64, requirement: ResourceRequirement) -> ProposedActivity {
    ProposedActivity::new("booking", TimeWindow::new(start, start + 10))
        .with_requirement(requirement)
}

fn from_pool() -> ResourceRequirement {
    ResourceRequirement::from_pool(ResourcePoolId(1), 1)
}

/// However a booking asks for the only room, it gets it once.
#[test]
fn a_room_from_a_pool_is_booked_once() {
    let ways = [
        from_pool(),
        ResourceRequirement::matching("room", 1),
        ResourceRequirement::new(ResourceId(1), 1),
    ];
    for first in &ways {
        for second in &ways {
            let mut state = rooms(1);
            state
                .commit(booking(0, first.clone()))
                .expect("room is free");
            let conflicts = state
                .commit(booking(5, second.clone()))
                .expect_err("the only room is taken");
            assert!(conflicts.iter().any(|conflict| {
                conflict.severity == ConflictSeverity::Blocking
                    && conflict.message.starts_with("room 1")
            }));
            state
                .commit(booking(10, second.clone()))
                .expect("the room is free again afterwards");
        }
    }
}

#[test]
fn a_pool_booking_reports_the_room_it_got() {
    let mut state = rooms(2);
    let first = state.commit(booking(0, from_pool())).unwrap();
    let second = state.commit(booking(0, from_pool())).unwrap();
    assert_eq!(
        state.assignment(first).unwrap().resources,
        vec![ResourceId(1)]
    );
    assert_eq!(
        state.assignment(second).unwrap().resources,
        vec![ResourceId(2)]
    );

    let conflicts = state.check_feasibility(&booking(0, from_pool()));
    for room in ["room 1", "room 2"] {
        assert!(
            conflicts
                .iter()
                .any(|conflict| conflict.message.starts_with(room)),
            "every candidate says why it is taken: {conflicts:?}"
        );
    }

    // Moving the second booking keeps its room although the first one is free there, too.
    let mut moved = state.proposal_for(second).unwrap();
    moved = ProposedActivity::new("moved", TimeWindow::new(20, 30))
        .with_requirement(moved.requirements()[0].clone())
        .excluding(second);
    state.commit(moved).unwrap();
    assert_eq!(
        state.assignment(second).unwrap().resources,
        vec![ResourceId(2)]
    );

    state.cancel(first).unwrap();
    assert!(
        state
            .check_feasibility(&booking(0, ResourceRequirement::new(ResourceId(1), 1)))
            .is_empty()
    );
}

/// Two requirements over one pool take two rooms, and an unavailable room is passed over.
#[test]
fn a_pool_booking_takes_as_many_free_rooms_as_it_needs() {
    let closed = Resource::new(ResourceId(1), "closed", 1).with_unavailable_range(0, 100);
    let open = [2, 3].map(|id| Resource::new(ResourceId(id), format!("room {id}"), 1));
    let pool = ResourcePool::new(ResourcePoolId(1), "rooms", [1, 2, 3].map(ResourceId));
    let mut state = SchedulingState::new([closed].into_iter().chain(open), [], [pool]);

    let both = state
        .commit(booking(0, from_pool()).with_requirement(from_pool()))
        .expect("two rooms are open");
    assert_eq!(
        state.assignment(both).unwrap().resources,
        vec![ResourceId(2), ResourceId(3)]
    );
    assert!(state.commit(booking(5, from_pool())).is_err());
}

#[test]
fn an_assignment_names_the_participants() {
    let mut state = state();
    let id = state.commit(appointment(10, 20)).unwrap();
    let assignment = state.assignment(id).unwrap();
    assert_eq!(assignment.participants, vec![ParticipantId(1)]);
    assert_eq!(assignment.resources, vec![ResourceId(1)]);
}
