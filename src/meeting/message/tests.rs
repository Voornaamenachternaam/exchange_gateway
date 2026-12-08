use super::{
    Attendee, AttendeeStatus, CalendarItem, CounterParams, MeetingMessage, MeetingMessageGenerator,
    MeetingMessageType, MeetingResponseResult, ResponseParams, Utc,
};
use chrono::{Duration, TimeZone};

fn make_test_item() -> CalendarItem {
    CalendarItem {
        uid: "test-uid-123".to_string(),
        subject: "Test Meeting".to_string(),
        description: "Test Description".to_string(),
        location: "Test Location".to_string(),
        start: Utc::now(),
        end: Utc::now() + Duration::hours(1),
        organizer_email: Some("organizer@example.com".to_string()),
        organizer_name: Some("Organizer Name".to_string()),
        attendees: vec![Attendee {
            email: "attendee1@example.com".to_string(),
            name: Some("Attendee One".to_string()),
            attendee_type: Some(1),
            attendee_status: Some(0),
            partstat: None,
            schedule_agent: None,
        }],
        ..Default::default()
    }
}

#[test]
fn test_generate_ical_request() {
    let generator = MeetingMessageGenerator::new();
    let item = make_test_item();
    let msg = MeetingMessage::new_request(&item);

    let ics = generator.generate_ical(&msg);

    assert!(ics.contains("BEGIN:VCALENDAR"));
    assert!(ics.contains("METHOD:REQUEST"));
    assert!(ics.contains("BEGIN:VEVENT"));
    assert!(ics.contains("test-uid-123"));
    assert!(ics.contains("SUMMARY:Test Meeting"));
    assert!(ics.contains("ORGANIZER"));
    assert!(ics.contains("ATTENDEE"));
    assert!(ics.contains("END:VEVENT"));
    assert!(ics.contains("END:VCALENDAR"));
}

#[test]
fn test_generate_ical_response() {
    let generator = MeetingMessageGenerator::new();
    let msg = MeetingMessage::new_response(&ResponseParams {
        uid: "test-uid",
        organizer_email: "organizer@example.com",
        subject: "Test Meeting",
        start: Utc::now(),
        end: Utc::now() + Duration::hours(1),
        status: AttendeeStatus::Accepted,
        sequence: 1,
        responder_email: "attendee@example.com",
        responder_name: Some("Attendee Name"),
        recurrence_id: None,
    });

    let ics = generator.generate_ical(&msg);

    assert!(ics.contains("METHOD:REPLY"));
    assert!(ics.contains("PARTSTAT=ACCEPTED"));
    // iTIP REPLY: ATTENDEE must be the responder, not the organizer.
    assert!(ics.contains("mailto:attendee@example.com"), "{ics}");
    // RFC 5546 §3.6.2: the REPLY echoes the triggering REQUEST's SEQUENCE.
    assert!(ics.contains("SEQUENCE:1"), "{ics}");
    // A whole-series reply must not carry RECURRENCE-ID.
    assert!(!ics.contains("RECURRENCE-ID"), "{ics}");
}

#[test]
fn test_generate_ical_response_for_recurrence_instance() {
    let generator = MeetingMessageGenerator::new();
    let recurrence_id = Utc.with_ymd_and_hms(2026, 7, 10, 9, 0, 0).unwrap();
    let msg = MeetingMessage::new_response(&ResponseParams {
        uid: "test-uid",
        organizer_email: "organizer@example.com",
        subject: "Test Meeting",
        start: Utc.with_ymd_and_hms(2026, 7, 10, 10, 0, 0).unwrap(),
        end: Utc.with_ymd_and_hms(2026, 7, 10, 11, 0, 0).unwrap(),
        status: AttendeeStatus::Declined,
        sequence: 3,
        responder_email: "attendee@example.com",
        responder_name: None,
        recurrence_id: Some(recurrence_id),
    });

    let ics = generator.generate_ical(&msg);

    assert!(ics.contains("METHOD:REPLY"));
    // RFC 5546 §3.6.2: an instance-scoped REPLY carries the instance's
    // original start as RECURRENCE-ID, in UTC to match the UTC DTSTART.
    assert!(ics.contains("RECURRENCE-ID:20260710T090000Z"), "{ics}");
    assert!(ics.contains("PARTSTAT=DECLINED"), "{ics}");
    assert!(ics.contains("SEQUENCE:3"), "{ics}");
}

#[test]
fn test_generate_ical_counter_carries_organizer_and_responder() {
    let generator = MeetingMessageGenerator::new();
    let msg = MeetingMessage::new_counter(&CounterParams {
        uid: "test-uid".to_string(),
        organizer_email: "organizer@example.com".to_string(),
        subject: "Test Meeting".to_string(),
        original_start: Utc.with_ymd_and_hms(2026, 7, 10, 10, 0, 0).unwrap(),
        original_end: Utc.with_ymd_and_hms(2026, 7, 10, 11, 0, 0).unwrap(),
        proposed_start: Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap(),
        proposed_end: Utc.with_ymd_and_hms(2026, 7, 10, 13, 0, 0).unwrap(),
        sequence: 2,
        recurrence_id: None,
        responder_email: "attendee@example.com".to_string(),
        responder_name: None,
    });

    let ics = generator.generate_ical(&msg);

    // RFC 5546 §3.6.7: COUNTER carries METHOD:COUNTER, the original
    // organizer, and the attendee proposing the new time.
    assert!(ics.contains("METHOD:COUNTER"), "{ics}");
    assert!(ics.contains("mailto:organizer@example.com"), "{ics}");
    assert!(ics.contains("mailto:attendee@example.com"), "{ics}");
    // The proposed time is the counter's DTSTART/DTEND.
    assert!(
        ics.contains("DTSTART;X-MS-OLK-ORIGINAL=20260710T100000Z:20260710T120000Z") || {
            let flat = ics.replace("\r\n ", "").replace("\r\n", "\n");
            flat.contains("DTSTART;X-MS-OLK-ORIGINAL=20260710T100000Z:20260710T120000Z")
        },
        "{ics}"
    );
    assert!(ics.contains("SEQUENCE:2"), "{ics}");
}

#[test]
fn test_generate_ical_counter_for_recurrence_instance() {
    let generator = MeetingMessageGenerator::new();
    let msg = MeetingMessage::new_counter(&CounterParams {
        uid: "test-uid".to_string(),
        organizer_email: "organizer@example.com".to_string(),
        subject: "Test Meeting".to_string(),
        original_start: Utc.with_ymd_and_hms(2026, 7, 10, 10, 0, 0).unwrap(),
        original_end: Utc.with_ymd_and_hms(2026, 7, 10, 11, 0, 0).unwrap(),
        proposed_start: Utc.with_ymd_and_hms(2026, 7, 10, 12, 0, 0).unwrap(),
        proposed_end: Utc.with_ymd_and_hms(2026, 7, 10, 13, 0, 0).unwrap(),
        sequence: 2,
        recurrence_id: Some(Utc.with_ymd_and_hms(2026, 7, 10, 10, 0, 0).unwrap()),
        responder_email: "attendee@example.com".to_string(),
        responder_name: None,
    });

    let ics = generator.generate_ical(&msg);
    assert!(ics.contains("RECURRENCE-ID:20260710T100000Z"), "{ics}");
}

#[test]
fn test_generate_eas_meeting_response_shape() {
    let generator = MeetingMessageGenerator::new();
    let xml = generator.generate_eas_meeting_response(&[
        MeetingResponseResult {
            request_id: Some("em-1:42".to_string()),
            status: 1,
            calendar_id: Some("cal-abc".to_string()),
            instance_id: None,
        },
        MeetingResponseResult {
            // [MS-ASCMD] §2.2.3.151 / §6.26: a LongId-addressed request
            // produces a Result with no id echo at all.
            request_id: None,
            status: 2,
            calendar_id: None,
            instance_id: None,
        },
        MeetingResponseResult {
            request_id: Some("em-1:43".to_string()),
            status: 1,
            calendar_id: Some("cal-abc".to_string()),
            instance_id: Some("2026-07-10T09:00:00.000Z".to_string()),
        },
    ]);

    assert!(
        xml.contains("<MeetingResponse xmlns=\"MeetingResponse:\""),
        "{xml}"
    );
    assert!(!xml.contains("xmlns:Search"), "{xml}");
    assert_eq!(xml.matches("<Result>").count(), 3, "{xml}");
    // [MS-ASCMD] §6.26 child order: RequestId?, Status, CalendarId?, InstanceId?.
    let first = xml
        .split("<Result>")
        .nth(1)
        .unwrap()
        .split("</Result>")
        .next()
        .unwrap();
    assert!(
        first.starts_with(
            "<RequestId>em-1:42</RequestId><Status>1</Status><CalendarId>cal-abc</CalendarId>"
        ),
        "{first}"
    );
    let second = xml
        .split("<Result>")
        .nth(2)
        .unwrap()
        .split("</Result>")
        .next()
        .unwrap();
    assert!(second.starts_with("<Status>2</Status>"), "{second}");
    assert!(!second.contains("<RequestId>"), "{second}");
    assert!(!second.contains("<CalendarId>"), "{second}");
    let third = xml
        .split("<Result>")
        .nth(3)
        .unwrap()
        .split("</Result>")
        .next()
        .unwrap();
    assert!(
        third.ends_with("<InstanceId>2026-07-10T09:00:00.000Z</InstanceId>"),
        "{third}"
    );
}

/// [MS-ASWBXML] §2.1.2.1.9 code page 8: the MeetingResponse response
/// must encode with a code-page-8 root (`MeetingResponse` = 0x07) and
/// every emitted tag must have a token on that page. A response template
/// that fails to encode turns every client RSVP into an HTTP 500.
#[test]
fn test_eas_meeting_response_encodes_as_wbxml_page8() {
    let generator = MeetingMessageGenerator::new();
    let xml = generator.generate_eas_meeting_response(&[
        MeetingResponseResult {
            request_id: Some("em-1:42".to_string()),
            status: 1,
            calendar_id: Some("cal-abc".to_string()),
            instance_id: None,
        },
        MeetingResponseResult {
            request_id: None,
            status: 2,
            calendar_id: None,
            instance_id: None,
        },
        MeetingResponseResult {
            request_id: Some("em-1:43".to_string()),
            status: 146,
            calendar_id: None,
            instance_id: Some("2026-07-10T09:00:00.000Z".to_string()),
        },
    ]);

    let bytes = crate::wbxml::Wbxml::new()
        .encode(&xml)
        .expect("MeetingResponse payload must WBXML-encode");
    // The 4-byte WBXML header (version 3, publicid 1, charset 106=utf-8,
    // empty string table) is followed by SWITCH_PAGE (0x00) to code page
    // 8, then the root tag: `MeetingResponse` = 0x07 with the content bit
    // set (0x40) because it has children.
    assert_eq!(bytes[4], 0x00, "bytes: {bytes:?}");
    assert_eq!(bytes[5], 0x08, "bytes: {bytes:?}");
    assert_eq!(bytes[6], 0x47, "bytes: {bytes:?}");

    // Decoding back must reproduce the same document shape: the
    // round-trip proves every tag carries a page-8 token and every text
    // value survives.
    let decoded = crate::wbxml::Wbxml::new()
        .decode(&bytes)
        .expect("MeetingResponse WBXML must decode");
    assert!(decoded.contains("<MeetingResponse"), "{decoded}");
    assert_eq!(decoded.matches("<Result>").count(), 3, "{decoded}");
    assert!(
        decoded.contains("<RequestId>em-1:42</RequestId>"),
        "{decoded}"
    );
    assert!(decoded.contains("<Status>1</Status>"), "{decoded}");
    assert!(
        decoded.contains("<CalendarId>cal-abc</CalendarId>"),
        "{decoded}"
    );
    assert!(decoded.contains("<Status>146</Status>"), "{decoded}");
    assert!(
        decoded.contains("<InstanceId>2026-07-10T09:00:00.000Z</InstanceId>"),
        "{decoded}"
    );
}

#[test]
fn test_generate_ical_cancellation() {
    let generator = MeetingMessageGenerator::new();
    let item = make_test_item();
    let msg = MeetingMessage::new_cancellation(&item, 1);

    let ics = generator.generate_ical(&msg);

    assert!(ics.contains("METHOD:CANCEL"));
    assert!(ics.contains("STATUS:CANCELLED"));
}

#[test]
fn test_escape_ical_text() {
    assert_eq!(crate::util::escape_ical_text("a,b;c\\d"), "a\\,b\\;c\\\\d");
    assert_eq!(
        crate::util::escape_ical_text("line1\nline2"),
        "line1\\nline2"
    );
}

#[test]
fn test_message_type_conversion() {
    assert_eq!(MeetingMessageType::Request.to_ical_method(), "REQUEST");
    assert_eq!(MeetingMessageType::Response.to_ical_method(), "REPLY");
    assert_eq!(MeetingMessageType::Cancellation.to_ical_method(), "CANCEL");
}
