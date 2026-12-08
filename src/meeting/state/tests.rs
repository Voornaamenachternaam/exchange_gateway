use super::{
    MeetingContext, MeetingState, MeetingStateFlags, MeetingStateMachine, MeetingStatus, Utc,
};

#[test]
fn test_state_flags_from_byte() {
    let flags = MeetingStateFlags::from_byte(0x01);
    assert!(flags.is_meeting());
    assert!(!flags.is_received());
    assert!(!flags.is_canceled());

    let flags = MeetingStateFlags::from_byte(0x03);
    assert!(flags.is_meeting());
    assert!(flags.is_received());
    assert!(!flags.is_canceled());

    let flags = MeetingStateFlags::from_byte(0x07);
    assert!(flags.is_meeting());
    assert!(flags.is_received());
    assert!(flags.is_canceled());
}

#[test]
fn test_state_flags_to_byte() {
    let flags = MeetingStateFlags::IS_MEETING;
    assert_eq!(flags.to_byte(), 0x01);

    let flags = MeetingStateFlags::IS_MEETING | MeetingStateFlags::IS_RECEIVED;
    assert_eq!(flags.to_byte(), 0x03);

    let flags = MeetingStateFlags::IS_MEETING
        | MeetingStateFlags::IS_RECEIVED
        | MeetingStateFlags::IS_CANCELED;
    assert_eq!(flags.to_byte(), 0x07);
}

#[test]
fn test_meeting_state_machine_transitions() {
    let ctx = MeetingContext::new(
        "test-uid".to_string(),
        "organizer@example.com".to_string(),
        Utc::now(),
        Utc::now() + chrono::Duration::hours(1),
    );
    let mut machine = MeetingStateMachine::new(ctx);

    assert!(machine.can_send_request());
    assert!(!machine.can_cancel());

    machine.send_request().unwrap();
    assert_eq!(machine.current_state(), &MeetingState::RequestSent);
    assert!(machine.can_update());
    assert!(machine.can_cancel());
}

#[test]
fn test_sequence_increment() {
    let ctx = MeetingContext::new(
        "test-uid".to_string(),
        "organizer@example.com".to_string(),
        Utc::now(),
        Utc::now() + chrono::Duration::hours(1),
    );
    let mut machine = MeetingStateMachine::new(ctx);

    assert_eq!(machine.context().sequence, 0);

    machine.send_request().unwrap();
    assert_eq!(machine.context().sequence, 1);

    machine.update_meeting(true).unwrap();
    assert_eq!(machine.context().sequence, 2);
}

#[test]
fn test_meeting_status_conversion() {
    let flags = MeetingStateFlags::from_byte(0x01);
    let status = flags.to_meeting_status(true, None);
    assert_eq!(status, MeetingStatus::Organizer);

    let flags = MeetingStateFlags::from_byte(0x03);
    let status = flags.to_meeting_status(false, Some(3));
    assert_eq!(status, MeetingStatus::Accepted);

    let flags = MeetingStateFlags::from_byte(0x05);
    let status = flags.to_meeting_status(true, None);
    assert_eq!(status, MeetingStatus::OrganizerCanceled);
}
