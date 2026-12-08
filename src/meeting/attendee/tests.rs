use super::{AttendeeRole, AttendeeStatus, AttendeeTracker};

#[test]
fn test_attendee_status_conversion() {
    assert_eq!(
        AttendeeStatus::from_partstat("ACCEPTED"),
        AttendeeStatus::Accepted
    );
    assert_eq!(
        AttendeeStatus::from_partstat("DECLINED"),
        AttendeeStatus::Declined
    );
    assert_eq!(
        AttendeeStatus::from_partstat("TENTATIVE"),
        AttendeeStatus::Tentative
    );
    assert_eq!(
        AttendeeStatus::from_partstat("NEEDS-ACTION"),
        AttendeeStatus::NeedsAction
    );
}

#[test]
fn test_attendee_role_conversion() {
    assert_eq!(
        AttendeeRole::from_ical_role("REQ-PARTICIPANT"),
        AttendeeRole::Required
    );
    assert_eq!(
        AttendeeRole::from_ical_role("OPT-PARTICIPANT"),
        AttendeeRole::Optional
    );
    assert_eq!(
        AttendeeRole::from_ical_role("NON-PARTICIPANT"),
        AttendeeRole::Resource
    );
}

#[test]
fn test_attendee_tracker() {
    let mut tracker = AttendeeTracker::new("test-uid".to_string());
    tracker.add_attendee(
        "user1@example.com".to_string(),
        Some("User One".to_string()),
        AttendeeRole::Required,
    );
    tracker.add_attendee(
        "user2@example.com".to_string(),
        Some("User Two".to_string()),
        AttendeeRole::Optional,
    );

    assert_eq!(tracker.attendees().len(), 2);
    assert!(tracker.required_attendees().len() == 1);
    assert!(tracker.optional_attendees().len() == 1);

    tracker
        .record_response("user1@example.com", AttendeeStatus::Accepted)
        .unwrap();
    assert_eq!(
        tracker.get_attendee("user1@example.com").unwrap().status,
        AttendeeStatus::Accepted
    );
}

#[test]
fn test_response_summary() {
    let mut tracker = AttendeeTracker::new("test-uid".to_string());
    tracker.add_attendee(
        "user1@example.com".to_string(),
        None,
        AttendeeRole::Required,
    );
    tracker.add_attendee(
        "user2@example.com".to_string(),
        None,
        AttendeeRole::Required,
    );
    tracker.add_attendee(
        "user3@example.com".to_string(),
        None,
        AttendeeRole::Optional,
    );

    tracker
        .record_response("user1@example.com", AttendeeStatus::Accepted)
        .unwrap();
    tracker
        .record_response("user2@example.com", AttendeeStatus::Declined)
        .unwrap();

    let summary = tracker.response_summary();
    assert_eq!(summary.total, 3);
    assert_eq!(summary.accepted, 1);
    assert_eq!(summary.declined, 1);
    assert_eq!(summary.pending, 1);
}
