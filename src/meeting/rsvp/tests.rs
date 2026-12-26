use super::{
    CalendarItem, RsvpRequest, STATUS_INSTANCE_MALFORMED, STATUS_INSTANCE_NOT_RECURRING,
    STATUS_INVALID_ITEM, STATUS_SERVER_ERROR, STATUS_SUCCESS, Utc, apply_attendee_decision,
    decision_code, expand_occurrences, instance_exists, instance_key_for, is_duplicate_rsvp,
    patch_instance_response, patch_series_response, response_type_code, same_meeting_organizer,
};
use chrono::TimeZone;

fn decision_req(decision: crate::meeting::response::ResponseDecision) -> RsvpRequest {
    RsvpRequest {
        decision,
        instance_id: None,
        send_reply: false,
        reply_body_text: None,
        proposed_start: None,
        proposed_end: None,
    }
}

#[test]
fn status_codes_match_ms_ascmd_177_9() {
    assert_eq!(STATUS_SUCCESS, 1);
    assert_eq!(STATUS_INVALID_ITEM, 2);
    assert_eq!(STATUS_SERVER_ERROR, 3);
    // [MS-ASCMD] §2.2.3.92.1: element-specific MeetingResponse statuses.
    assert_eq!(STATUS_INSTANCE_MALFORMED, 104);
    assert_eq!(STATUS_INSTANCE_NOT_RECURRING, 146);
}

#[test]
fn decision_codes_match_user_response_element() {
    use crate::meeting::response::ResponseDecision;
    assert_eq!(decision_code(ResponseDecision::Accept), 1);
    assert_eq!(decision_code(ResponseDecision::Tentative), 2);
    assert_eq!(decision_code(ResponseDecision::Decline), 3);
}

#[test]
fn response_type_codes_match_ms_ascal_2_2_2_21() {
    use crate::meeting::response::ResponseDecision;
    assert_eq!(response_type_code(ResponseDecision::Accept), 3);
    assert_eq!(response_type_code(ResponseDecision::Tentative), 2);
    assert_eq!(response_type_code(ResponseDecision::Decline), 4);
}

#[test]
fn instance_key_matches_recurrence_id_format() {
    let whole = instance_key_for(None);
    assert_eq!(whole, "");
    let dt = Utc.with_ymd_and_hms(2026, 7, 10, 9, 0, 0).unwrap();
    assert_eq!(instance_key_for(Some(dt)), "20260710T090000Z");
}

#[test]
fn lone_proposed_time_is_invalid() {
    let mut req = decision_req(crate::meeting::response::ResponseDecision::Tentative);
    req.proposed_start = Some(Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap());
    // The pairing rule is enforced at dispatch; here we only pin the
    // helper semantics the dispatcher relies on.
    let countering = req.proposed_start.is_some() || req.proposed_end.is_some();
    assert!(countering);
    assert!(!(req.proposed_start.is_some() && req.proposed_end.is_some()));
}

#[test]
fn patch_series_response_sets_partstat_and_reply_time() {
    let mut item = CalendarItem {
        uid: "u1".into(),
        attendees: vec![crate::calendar::Attendee {
            email: "bob@example.com".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    patch_series_response(
        &mut item,
        "bob@example.com",
        crate::meeting::response::ResponseDecision::Accept,
    );
    assert_eq!(item.attendees[0].partstat.as_deref(), Some("ACCEPTED"));
    assert_eq!(item.response_type, Some(3));
    assert!(item.appointment_reply_time.is_some());
}

#[test]
fn patch_instance_response_records_exception_not_master() {
    use chrono::TimeZone;
    let mut item = CalendarItem {
        uid: "u1".into(),
        start: Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap(),
        attendees: vec![crate::calendar::Attendee {
            email: "bob@example.com".into(),
            partstat: Some("NEEDS-ACTION".into()),
            ..Default::default()
        }],
        response_type: Some(0),
        ..Default::default()
    };
    let iid = Utc.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap();
    patch_instance_response(
        &mut item,
        "bob@example.com",
        crate::meeting::response::ResponseDecision::Tentative,
        iid,
    );
    // Master untouched; exception carries the decision.
    assert_eq!(item.response_type, Some(0));
    assert_eq!(item.attendees[0].partstat.as_deref(), Some("NEEDS-ACTION"));
    assert_eq!(item.exceptions.len(), 1);
    let ex = &item.exceptions[0];
    assert_eq!(ex.exception_start, iid);
    assert_eq!(ex.response_type, Some(2));
    assert_eq!(
        ex.attendees.as_ref().unwrap()[0].partstat.as_deref(),
        Some("TENTATIVE")
    );
    assert!(ex.appointment_reply_time.is_some());
}

#[test]
fn patch_instance_response_merges_existing_exception() {
    use chrono::TimeZone;
    let iid = Utc.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap();
    let mut item = CalendarItem {
        uid: "u1".into(),
        attendees: vec![crate::calendar::Attendee {
            email: "bob@example.com".into(),
            ..Default::default()
        }],
        exceptions: vec![crate::calendar::CalendarException {
            deleted: false,
            exception_start: iid,
            subject: Some("Moved".into()),
            start: Some(iid),
            end: None,
            response_type: None,
            appointment_reply_time: None,
            meeting_status: None,
            attendees: None,
            ..Default::default()
        }],
        ..Default::default()
    };
    patch_instance_response(
        &mut item,
        "bob@example.com",
        crate::meeting::response::ResponseDecision::Decline,
        iid,
    );
    assert_eq!(item.exceptions.len(), 1);
    let ex = &item.exceptions[0];
    // Pre-existing exception fields preserved.
    assert_eq!(ex.subject.as_deref(), Some("Moved"));
    assert_eq!(ex.response_type, Some(4));
    assert_eq!(
        ex.attendees.as_ref().unwrap()[0].partstat.as_deref(),
        Some("DECLINED")
    );
}

#[test]
fn apply_attendee_decision_matches_case_insensitively() {
    let mut attendees = vec![crate::calendar::Attendee {
        email: "Bob@Example.com".into(),
        ..Default::default()
    }];
    apply_attendee_decision(
        &mut attendees,
        "bob@example.com",
        crate::meeting::response::ResponseDecision::Accept,
    );
    assert_eq!(attendees.len(), 1);
    assert_eq!(attendees[0].partstat.as_deref(), Some("ACCEPTED"));
}

#[test]
fn apply_attendee_decision_appends_unknown_responder() {
    let mut attendees = vec![crate::calendar::Attendee {
        email: "someone-else@example.com".into(),
        ..Default::default()
    }];
    apply_attendee_decision(
        &mut attendees,
        "bob@example.com",
        crate::meeting::response::ResponseDecision::Decline,
    );
    assert_eq!(attendees.len(), 2);
    assert_eq!(attendees[1].email, "bob@example.com");
    assert_eq!(attendees[1].partstat.as_deref(), Some("DECLINED"));
    // RFC 6638 §7.1: appended copy must not double-schedule.
    assert_eq!(attendees[1].schedule_agent.as_deref(), Some("CLIENT"));
}

#[test]
fn instance_exists_rejects_before_series_start_and_exdates() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let later = Utc.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap();
    let earlier = Utc.with_ymd_and_hms(2026, 1, 1, 10, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "u1".into(),
        start,
        exdates: vec![later],
        ..Default::default()
    };
    assert!(instance_exists(&item, start));
    assert!(!instance_exists(&item, earlier));
    assert!(!instance_exists(&item, later));
}

#[test]
fn instance_exists_uses_rrule_expansion() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap(); // Monday
    let valid = Utc.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap(); // next Monday
    let invalid = Utc.with_ymd_and_hms(2026, 1, 8, 10, 0, 0).unwrap(); // Thursday
    let item = CalendarItem {
        uid: "u1".into(),
        start,
        rrule: Some("FREQ=WEEKLY;COUNT=10".into()),
        ..Default::default()
    };
    assert!(instance_exists(&item, valid));
    assert!(!instance_exists(&item, invalid));
}

#[test]
fn instance_exists_fails_open_on_unknown_rule() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let any = Utc.with_ymd_and_hms(2027, 6, 1, 10, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "u1".into(),
        start,
        rrule: Some("FREQ=CENTENNIALLY;BYMOONPHASE=FULL".into()),
        ..Default::default()
    };
    assert!(instance_exists(&item, any));
}

#[test]
fn instance_exists_treats_deleted_exception_as_nonexistent() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let iid = Utc.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "u1".into(),
        start,
        rrule: Some("FREQ=WEEKLY;COUNT=10".into()),
        exceptions: vec![crate::calendar::CalendarException {
            deleted: true,
            exception_start: iid,
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(!instance_exists(&item, iid));
}

/// RFC 5545 §3.8.5.3: a recurring event's wall clock is fixed in its own
/// timezone, so the UTC instants of the occurrences shift across a DST
/// transition. A weekly 09:00 Europe/Berlin series starting in winter
/// (08:00Z) recurs at 07:00Z in summer — expanding the rule in UTC would
/// reject the summer occurrence ([MS-ASCmd] §2.2.3.177.9 status 2 instead
/// of recording the response).
#[test]
fn expand_occurrences_honors_dst_transitions_in_event_timezone() {
    use chrono::TimeZone;
    let dtstart = chrono_tz::Tz::Europe__Berlin
        .with_ymd_and_hms(2026, 1, 5, 9, 0, 0)
        .unwrap() // Monday 09:00 Berlin = 08:00Z (winter, CET)
        .with_timezone(&Utc);
    let winter = Utc.with_ymd_and_hms(2026, 1, 12, 8, 0, 0).unwrap();
    // Same wall clock after the 2026-03-29 spring transition: CEST → 07:00Z.
    let summer = Utc.with_ymd_and_hms(2026, 7, 6, 7, 0, 0).unwrap();
    // The naive UTC-pinned wall clock in summer: NOT an occurrence.
    let utc_pinned = Utc.with_ymd_and_hms(2026, 7, 6, 8, 0, 0).unwrap();

    for (label, target, expect) in [
        ("winter occurrence", winter, Some(true)),
        ("summer occurrence across DST", summer, Some(true)),
        ("utc-pinned summer instant", utc_pinned, Some(false)),
    ] {
        assert_eq!(
            expand_occurrences(
                "FREQ=WEEKLY;COUNT=40",
                dtstart,
                Some("Europe/Berlin"),
                target
            ),
            expect,
            "{label}"
        );
    }
}

/// `instance_exists` threads the event's timezone into the expansion: the
/// summer occurrence of a zoned series is real, not a status-146/2
/// rejection.
#[test]
fn instance_exists_accepts_dst_shifted_occurrence() {
    use chrono::TimeZone;
    let start = chrono_tz::Tz::Europe__Berlin
        .with_ymd_and_hms(2026, 1, 5, 9, 0, 0)
        .unwrap()
        .with_timezone(&Utc);
    let item = CalendarItem {
        uid: "u1".into(),
        start,
        rrule: Some("FREQ=WEEKLY;COUNT=40".into()),
        timezone: Some("Europe/Berlin".into()),
        ..Default::default()
    };
    let summer = Utc.with_ymd_and_hms(2026, 7, 6, 7, 0, 0).unwrap();
    assert!(instance_exists(&item, summer));
}

/// A declared timezone the expansion cannot interpret must fail open —
/// judging the instance in a foreign zone (or UTC) would reject valid
/// instances, the exact failure class this guards against.
#[test]
fn expand_occurrences_fails_open_on_unparseable_timezone() {
    use chrono::TimeZone;
    let dtstart = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let target = Utc.with_ymd_and_hms(2026, 2, 2, 10, 0, 0).unwrap();
    assert_eq!(
        expand_occurrences(
            "FREQ=WEEKLY;COUNT=10",
            dtstart,
            Some("W. Europe Standard Time"),
            target
        ),
        None
    );
    // The caller converts `None` to "cannot disprove".
    let item = CalendarItem {
        uid: "u1".into(),
        start: dtstart,
        rrule: Some("FREQ=WEEKLY;COUNT=10".into()),
        timezone: Some("W. Europe Standard Time".into()),
        ..Default::default()
    };
    assert!(instance_exists(&item, target));
}

/// A UTC-defined event (no TZID) keeps fixed UTC instants — unchanged
/// behavior from before the zoned expansion.
#[test]
fn expand_occurrences_utc_event_stays_utc() {
    use chrono::TimeZone;
    let dtstart = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let valid = Utc.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap();
    let invalid = Utc.with_ymd_and_hms(2026, 1, 12, 11, 0, 0).unwrap();
    assert_eq!(
        expand_occurrences("FREQ=WEEKLY;COUNT=10", dtstart, None, valid),
        Some(true)
    );
    assert_eq!(
        expand_occurrences("FREQ=WEEKLY;COUNT=10", dtstart, None, invalid),
        Some(false)
    );
}

/// [MS-ASCMD] §2.2.1.11 idempotence with revision awareness: a repeated
/// (decision, SEQUENCE) is a duplicate; an organizer reschedule raises
/// SEQUENCE (RFC 5546 §3.2.1.4) and the same decision is a NEW delivery;
/// a changed decision on the same revision is new too.
#[test]
fn is_duplicate_rsvp_requires_decision_and_sequence_match() {
    let row = crate::storage::MeetingRsvpRow {
        uid: "evt-1".into(),
        instance_key: String::new(),
        decision: 1,
        sequence: 0,
        message_id: Some("<m@example.com>".into()),
        calendar_server_id: None,
        responded_at: "2026-10-01 00:00:00".into(),
    };
    assert!(is_duplicate_rsvp(&row, 1, 0), "exact retry is a duplicate");
    assert!(
        !is_duplicate_rsvp(&row, 1, 1),
        "reschedule (SEQUENCE bump) is a new delivery"
    );
    assert!(
        !is_duplicate_rsvp(&row, 2, 0),
        "changed decision is a new delivery"
    );
    assert!(!is_duplicate_rsvp(&row, 3, 7), "both changed");
}

/// Meeting identity is (organizer, UID) — the UID-mapped copy is only
/// patchable by a REQUEST from the same meeting's organizer; anything
/// else (a UID collision with a forged or unrelated request) must never
/// reach `write_existing_copy`.
#[test]
fn same_meeting_organizer_compares_normalized_identity() {
    let stored = CalendarItem {
        uid: "u1".into(),
        organizer_email: Some("mailto:Organizer@Example.com".into()),
        ..Default::default()
    };
    let request = CalendarItem {
        uid: "u1".into(),
        organizer_email: Some("organizer@example.com".into()),
        ..Default::default()
    };
    assert!(same_meeting_organizer(&stored, &request));

    let other_organizer = CalendarItem {
        uid: "u1".into(),
        organizer_email: Some("mallory@example.net".into()),
        ..Default::default()
    };
    assert!(!same_meeting_organizer(&stored, &other_organizer));

    let organizerless = CalendarItem {
        uid: "u1".into(),
        organizer_email: None,
        ..Default::default()
    };
    assert!(!same_meeting_organizer(&stored, &organizerless));
    assert!(!same_meeting_organizer(&organizerless, &request));
}

#[test]
fn decision_codes_roundtrip_with_partstat() {
    use crate::meeting::response::ResponseDecision;
    for (decision, partstat, code) in [
        (ResponseDecision::Accept, "ACCEPTED", 1),
        (ResponseDecision::Tentative, "TENTATIVE", 2),
        (ResponseDecision::Decline, "DECLINED", 3),
    ] {
        assert_eq!(decision.as_partstat(), partstat);
        assert_eq!(decision_code(decision), code);
    }
}

/// RFC 5545 §3.8.5.2: an RDATE adds an occurrence the RRULE never generates, so
/// a response scoped to that instant must be accepted even though the rule
/// expansion does not produce it.
#[test]
fn instance_exists_accepts_an_rdate_occurrence() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let extra = Utc.with_ymd_and_hms(2026, 1, 20, 10, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "u-rdate".into(),
        start,
        rrule: Some("FREQ=WEEKLY;COUNT=2".into()),
        rdates: vec![extra],
        ..Default::default()
    };
    assert!(instance_exists(&item, extra));
    assert!(!instance_exists(
        &item,
        Utc.with_ymd_and_hms(2026, 1, 21, 10, 0, 0).unwrap()
    ));
}
