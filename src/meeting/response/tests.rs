use super::{
    ResponseDecision, build_reply_ics, build_reply_text, parse_meeting_request,
    parse_sequence_from_ics,
};
use chrono::TimeZone;

fn sample_request() -> String {
    [
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "PRODID:-//Test//EN",
        "METHOD:REQUEST",
        "BEGIN:VEVENT",
        "UID:event-123@example.com",
        "SEQUENCE:2",
        "DTSTAMP:20260701T120000Z",
        "DTSTART:20260710T100000Z",
        "DTEND:20260710T110000Z",
        "SUMMARY:Quarterly review",
        "ORGANIZER;CN=Ada Lovelace:mailto:ada@example.com",
        "ATTENDEE;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:bob@example.com",
        "END:VEVENT",
        "END:VCALENDAR",
        "",
    ]
    .join("\r\n")
}

#[test]
fn parse_request_extracts_organizer_and_uid() {
    let inv = parse_meeting_request(&sample_request()).expect("parse");
    assert_eq!(inv.uid, "event-123@example.com");
    assert_eq!(inv.organizer_email, "ada@example.com");
    assert_eq!(inv.organizer_name.as_deref(), Some("Ada Lovelace"));
    assert_eq!(inv.subject, "Quarterly review");
}

#[test]
fn parse_request_without_organizer_returns_none() {
    let bad = [
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "METHOD:REQUEST",
        "BEGIN:VEVENT",
        "UID:x@example.com",
        "SUMMARY:n",
        "DTSTART:20260710T100000Z",
        "DTEND:20260710T110000Z",
        "END:VEVENT",
        "END:VCALENDAR",
        "",
    ]
    .join("\r\n");
    assert!(parse_meeting_request(&bad).is_none());
}

#[test]
fn reply_ics_has_method_reply_and_attendee_is_responder() {
    let inv = parse_meeting_request(&sample_request()).unwrap();
    let ics = build_reply_ics(
        &inv,
        ResponseDecision::Accept,
        "bob@example.com",
        Some("Bob"),
        None,
        None,
    );
    assert!(ics.contains("METHOD:REPLY"), "missing METHOD:REPLY: {ics}");
    assert!(ics.contains("UID:event-123@example.com"), "{}", ics);
    // ORGANIZER points at the meeting organizer; ATTENDEE points at the responder.
    assert!(ics.contains("ORGANIZER"), "{ics}");
    assert!(ics.contains("mailto:bob@example.com"), "{ics}");
    assert!(ics.contains("PARTSTAT=ACCEPTED"), "{ics}");
    // RFC 5546 §3.6.2: the REPLY echoes the REQUEST's SEQUENCE.
    assert!(ics.contains("SEQUENCE:2"), "{ics}");
    // Whole-series reply: no RECURRENCE-ID.
    assert!(!ics.contains("RECURRENCE-ID"), "{ics}");
    // Must NOT include the organizer as the attendee (the original bug).
    let responder_block = ics
        .split("ATTENDEE")
        .nth(1)
        .unwrap_or("")
        .split(char::is_whitespace)
        .next()
        .unwrap_or("");
    assert!(responder_block.contains("bob@example.com"), "{ics}");
}

#[test]
fn reply_ics_for_instance_carries_recurrence_id() {
    let inv = parse_meeting_request(&sample_request()).unwrap();
    let recurrence_id = chrono::Utc.with_ymd_and_hms(2026, 7, 10, 9, 0, 0).unwrap();
    let ics = build_reply_ics(
        &inv,
        ResponseDecision::Tentative,
        "bob@example.com",
        None,
        Some(recurrence_id),
        None,
    );
    assert!(ics.contains("METHOD:REPLY"), "{ics}");
    // RFC 5546 §3.6.2: instance-scoped REPLY names the original instance
    // start as RECURRENCE-ID, in the UTC form matching the UTC DTSTART.
    assert!(ics.contains("RECURRENCE-ID:20260710T090000Z"), "{ics}");
    assert!(ics.contains("PARTSTAT=TENTATIVE"), "{ics}");
}

#[test]
fn reply_ics_carries_the_client_comment_as_comment_property() {
    let inv = parse_meeting_request(&sample_request()).unwrap();
    // RFC 5546 §3.6.2: a REPLY may carry COMMENT; RFC 5545 §3.1 escapes the
    // TEXT separators, so a comma/semicolon/newline in the note stays inside
    // one property value.
    let note = "Running late; see you, then\nthanks";
    let ics = build_reply_ics(
        &inv,
        ResponseDecision::Tentative,
        "bob@example.com",
        None,
        None,
        Some(note),
    );
    assert!(
        ics.contains("COMMENT:Running late\\; see you\\, then\\nthanks"),
        "the note must be an escaped COMMENT: {ics}"
    );
    assert_eq!(
        ics.matches("COMMENT").count(),
        1,
        "exactly one COMMENT line: {ics}"
    );
    assert_eq!(
        ics.matches("BEGIN:VEVENT").count(),
        1,
        "the COMMENT is spliced into the single VEVENT: {ics}"
    );
    assert!(ics.ends_with("END:VCALENDAR\r\n"), "{ics}");
}

#[test]
fn reply_ics_omits_comment_for_a_blank_note() {
    let inv = parse_meeting_request(&sample_request()).unwrap();
    for note in [None, Some(""), Some("   ")] {
        let ics = build_reply_ics(
            &inv,
            ResponseDecision::Accept,
            "bob@example.com",
            None,
            None,
            note,
        );
        assert!(
            !ics.contains("COMMENT"),
            "a blank note must not emit COMMENT: {ics}"
        );
    }
}

#[test]
fn reply_ics_decline_uses_declined_partstat() {
    let inv = parse_meeting_request(&sample_request()).unwrap();
    let ics = build_reply_ics(
        &inv,
        ResponseDecision::Decline,
        "bob@example.com",
        None,
        None,
        None,
    );
    assert!(ics.contains("METHOD:REPLY"));
    assert!(ics.contains("PARTSTAT=DECLINED"), "{ics}");
}

#[test]
fn reply_text_mentions_decision_and_subject() {
    let inv = parse_meeting_request(&sample_request()).unwrap();
    let txt = build_reply_text(&inv, ResponseDecision::Tentative, Some("Bob"));
    assert!(txt.contains("Tentatively"));
    assert!(txt.contains("Quarterly review"));
    assert!(txt.contains("Ada Lovelace") || txt.contains("ada@example.com"));
}

#[test]
fn sequence_extractor_reads_numeric_sequence() {
    assert_eq!(parse_sequence_from_ics(&sample_request()), 2);
    let no_seq = ["BEGIN:VEVENT", "UID:x@y", "END:VEVENT", ""].join("\r\n");
    assert_eq!(parse_sequence_from_ics(&no_seq), 0);
}
