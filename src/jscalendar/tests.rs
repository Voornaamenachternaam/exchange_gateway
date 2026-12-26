use super::{
    Value, WriteVerificationFailure, ics_to_jscalendar_event, jscalendar_event_to_ics,
    jscalendar_write_payload, verify_write_round_trip,
};
use crate::ical_parser;
use serde_json::json;

fn to_ics(v: Value) -> String {
    jscalendar_event_to_ics(&v).expect("conversion")
}

#[test]
fn converts_string_ics_verbatim() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:u\r\nEND:VEVENT\r\nEND:VCALENDAR";
    assert_eq!(jscalendar_event_to_ics(&json!(ics)).as_deref(), Some(ics));
    assert!(jscalendar_event_to_ics(&json!("")).is_none());
}

#[test]
fn reconstructs_full_event_from_jscalendar_object() {
    // The exact shape Stalwart returns: standard properties plus the
    // `iCalendar` fragment that carries the converted-property mapping.
    let event = json!({
        "@type": "Event",
        "id": "evt1",
        "uid": "u-1",
        "title": "Team Sync",
        "start": "2026-01-05T09:00:00",
        "timeZone": "Europe/Berlin",
        "duration": "PT1H",
        "calendarIds": { "c": true },
        "isDraft": false,
        "utcStart": "2026-01-05T08:00:00Z",
        "iCalendar": {
            "convertedProperties": { "duration": { "name": "dtend" } },
            "name": "vevent"
        }
    });
    let ics = to_ics(event);
    assert!(ics.contains("BEGIN:VEVENT"));
    assert!(ics.contains("UID:u-1"));
    assert!(ics.contains("SUMMARY:Team Sync"));
    assert!(ics.contains("DTSTART;TZID=Europe/Berlin:20260105T090000"));
    assert!(ics.contains("DTEND;TZID=Europe/Berlin:20260105T100000"));
    // JMAP-only properties must not leak as non-standard lines.
    assert!(!ics.contains("JSPROP"));
    assert!(!ics.contains("calendarIds"));
}

#[test]
fn preserves_recurrence_rule_exdates_and_moved_override() {
    // Mirrors Stalwart's real output: the moved occurrence carries a
    // `locations` map (not a bare `location` string), and calcard folds
    // long lines at 75 octets.
    let event = json!({
        "@type": "Event",
        "uid": "rec-1",
        "title": "Weekly",
        "start": "2026-01-05T09:00:00",
        "timeZone": "Etc/UTC",
        "duration": "PT1H",
        "recurrenceRule": { "frequency": "weekly", "count": 5 },
        "recurrenceOverrides": {
            "2026-01-12T09:00:00": {
                "start": "2026-01-12T11:00:00",
                "title": "Moved",
                "locations": {
                    "l1": { "@type": "Location", "name": "NewRoom" }
                }
            }
        },
        "iCalendar": { "name": "vevent" }
    });
    let ics = to_ics(event);
    assert!(ics.contains("RRULE:FREQ=WEEKLY;COUNT=5"), "{ics}");
    assert!(ics.contains("RECURRENCE-ID:20260112T090000Z"), "{ics}");
    assert!(ics.contains("SUMMARY:Moved"), "{ics}");
    // Unfold before matching: calcard wraps at 75 octets.
    let unfolded = ical_parser::unfold_ical_content(&ics);
    assert!(unfolded.contains("LOCATION;JSID=l1:NewRoom"), "{ics}");
}

#[test]
fn preserves_all_day_dates() {
    let event = json!({
        "@type": "Event",
        "uid": "ad-1",
        "title": "Holiday",
        "start": "2026-05-01T00:00:00",
        "timeZone": "Etc/UTC",
        "duration": "P1D",
        "showWithoutTime": true,
        "iCalendar": {
            "convertedProperties": {
                "duration": { "name": "dtend", "parameters": { "value": "DATE" } },
                "start": { "parameters": { "value": "DATE" } }
            },
            "name": "vevent"
        }
    });
    let ics = to_ics(event);
    assert!(ics.contains("DTSTART;VALUE=DATE:20260501"), "{ics}");
    assert!(ics.contains("DTEND;VALUE=DATE:20260502"), "{ics}");
}

#[test]
fn preserves_valarm_and_x_properties_from_fragment() {
    let event = json!({
        "@type": "Event",
        "uid": "x-1",
        "title": "X",
        "start": "2026-01-05T09:00:00",
        "timeZone": "Etc/UTC",
        "duration": "PT1H",
        "alerts": {
            "a1": { "@type": "Alert", "action": "display", "trigger": { "@type": "OffsetTrigger", "offset": "-PT15M" } }
        },
        "iCalendar": {
            "convertedProperties": { "duration": { "name": "dtend" } },
            "name": "vevent",
            "properties": [["x-ms-meeting-status", {}, "unknown", "1"]]
        }
    });
    let ics = to_ics(event);
    assert!(ics.contains("BEGIN:VALARM"), "{ics}");
    assert!(ics.contains("X-MS-MEETING-STATUS:1"), "{ics}");
}

#[test]
fn preserves_addressless_participant_without_panicking() {
    // A participant with no `calendarAddress` trips calcard's exporter
    // assertion in debug builds; it must be preserved as a PARTICIPANT
    // component, not dropped and not panic.
    let event = json!({
        "@type": "Event",
        "uid": "p-1",
        "title": "P",
        "start": "2026-01-05T09:00:00",
        "timeZone": "Etc/UTC",
        "duration": "PT1H",
        "iCalendar": { "convertedProperties": { "duration": { "name": "dtend" } }, "name": "vevent" },
        "participants": {
            "ghost": { "@type": "Participant", "name": "No Address" },
            "real": {
                "@type": "Participant",
                "calendarAddress": "mailto:alice@example.com",
                "name": "Alice",
                "roles": { "required": true },
                "participationStatus": "accepted"
            }
        }
    });
    let ics = to_ics(event);
    let unfolded = ical_parser::unfold_ical_content(&ics);
    // The addressless participant's details survive as a component.
    assert!(unfolded.contains("BEGIN:PARTICIPANT"), "{ics}");
    assert!(unfolded.contains("SUMMARY:No Address"), "{ics}");
    // The addressed participant still becomes an ATTENDEE.
    assert!(unfolded.contains("mailto:alice@example.com"), "{ics}");
    // The nested PARTICIPANT block must not leak into the event's own
    // fields: its SUMMARY must not overwrite the event subject.
    let item = crate::calendar::parse_ics_event(&ics).expect("parsed event");
    assert_eq!(item.subject, "P", "participant SUMMARY leaked into subject");
    assert_eq!(item.attendees.len(), 1);
}

#[test]
fn strips_etag_from_reconstructed_ics() {
    // `@etag` is requested from Stalwart and kept on the event for
    // concurrency tracking; it must never leak into the ICS as a
    // `JSPROP;JSPTR=@etag` line.
    let event = json!({
        "@type": "Event",
        "uid": "e-1",
        "title": "E",
        "start": "2026-01-05T09:00:00",
        "timeZone": "Etc/UTC",
        "duration": "PT1H",
        "@etag": "W/\"abc123\"",
        "iCalendar": { "name": "vevent" }
    });
    let ics = to_ics(event);
    assert!(!ics.contains("@etag"), "{ics}");
    assert!(!ics.contains("JSPROP"), "{ics}");
    assert!(!ics.contains("abc123"), "{ics}");
}

#[test]
fn rejects_non_event_values() {
    assert!(jscalendar_event_to_ics(&json!(42)).is_none());
    assert!(jscalendar_event_to_ics(&json!({})).is_none());
    assert!(jscalendar_event_to_ics(&json!(null)).is_none());
}

#[test]
fn reconstructed_ics_parses_through_the_consumer_chain() {
    // End-to-end: a Stalwart-shaped CalendarEvent/get object must survive
    // `to_ics` → `parse_ics_event` (the exact path sync.rs/eas.rs/ews.rs
    // use) and yield the event data, not an empty item.
    let event = json!({
        "@type": "Event",
        "id": "e1",
        "uid": "chain-1",
        "title": "Budget Review",
        "description": "Q1 numbers",
        "start": "2026-03-02T14:00:00",
        "timeZone": "Europe/Berlin",
        "duration": "PT45M",
        "locations": { "l1": { "@type": "Location", "name": "Room 4" } },
        "recurrenceRule": { "frequency": "weekly", "count": 3 },
        "iCalendar": {
            "convertedProperties": { "duration": { "name": "dtend" } },
            "name": "vevent"
        }
    });
    let ics = jscalendar_event_to_ics(&event).expect("ics");
    let item = crate::calendar::parse_ics_event(&ics).expect("parsed event");
    assert_eq!(item.uid, "chain-1");
    assert_eq!(item.subject, "Budget Review");
    assert_eq!(item.description, "Q1 numbers");
    assert_eq!(item.location, "Room 4");
    assert!(item.rrule.is_some(), "RRULE must survive: {ics}");
    // 14:00 Europe/Berlin (CET, UTC+1) on 2026-03-02 == 13:00Z.
    assert_eq!(item.start.timestamp(), 1_772_456_400);
    assert_eq!(item.end.timestamp(), 1_772_456_400 + 45 * 60);
}

#[test]
fn ics_to_jscalendar_round_trips_event_content() {
    // The write half: ICS → JSCalendar Event object. This is what
    // `set_calendar_event` posts to Stalwart instead of a raw ICS string
    // (a raw `iCalendar` payload is silently discarded by Stalwart).
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//exchange_gateway//EN\r\n\
                   BEGIN:VEVENT\r\nUID:rt-1\r\nDTSTAMP:20260301T000000Z\r\n\
                   DTSTART;TZID=Europe/Berlin:20260302T090000\r\n\
                   DTEND;TZID=Europe/Berlin:20260302T100000\r\nSUMMARY:Round Trip\r\n\
                   DESCRIPTION:Body text\r\nLOCATION:Room A\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let entry = ics_to_jscalendar_event(ics).expect("converted");
    assert_eq!(
        entry.get("title").and_then(|v| v.as_str()),
        Some("Round Trip")
    );
    assert_eq!(
        entry.get("description").and_then(|v| v.as_str()),
        Some("Body text")
    );
    assert!(
        entry.get("start").is_some(),
        "start must be present: {entry}"
    );
    // Round-tripping back to ICS via the read half must preserve the data.
    let back = jscalendar_event_to_ics(&entry).expect("back to ics");
    assert!(back.contains("SUMMARY:Round Trip"), "{back}");
    assert!(
        back.contains("DTSTART;TZID=Europe/Berlin:20260302T090000"),
        "{back}"
    );
}

#[test]
fn write_payload_strips_server_managed_properties() {
    // The converted entry carries calcard bookkeeping (`method`) and, on
    // an update, server-owned fields; none may be sent to Stalwart.
    let entry = json!({
        "@type": "Event",
        "uid": "u",
        "title": "T",
        "start": "2026-03-02T09:00:00",
        "timeZone": "Etc/UTC",
        "duration": "PT1H",
        "method": "request",
        "id": "server-id",
        "calendarIds": { "c": true },
        "created": "2026-01-01T00:00:00Z",
        "updated": "2026-01-01T00:00:00Z",
        "sequence": 4,
        "@etag": "abc",
        "isDraft": false,
        "isOrigin": true,
        "baseEventId": "base"
    });
    let create = jscalendar_write_payload(&entry, false);
    for key in [
        "method",
        "id",
        "calendarIds",
        "created",
        "updated",
        "sequence",
        "@etag",
        "isDraft",
        "isOrigin",
        "baseEventId",
    ] {
        assert!(create.get(key).is_none(), "create payload leaked {key}");
    }
    assert_eq!(create.get("title").and_then(|v| v.as_str()), Some("T"));
    assert_eq!(create.get("@type").and_then(|v| v.as_str()), Some("Event"));
}

#[test]
fn update_payload_nulls_absent_optional_properties() {
    // Stalwart's CalendarEvent/set update is a partial patch: any optional
    // property the fresh event does not carry must be explicitly nulled so
    // stale content (a removed description, dropped attendees, a cancelled
    // RRULE) does not survive the update.
    let entry = json!({
        "@type": "Event",
        "uid": "u",
        "title": "Only title",
        "start": "2026-03-02T09:00:00",
        "timeZone": "Etc/UTC",
        "duration": "PT1H"
    });
    let update = jscalendar_write_payload(&entry, true);
    for key in [
        "description",
        "locations",
        "recurrenceRule",
        "participants",
        "status",
        "privacy",
        "useDefaultAlerts",
        "relatedTo",
    ] {
        assert_eq!(
            update.get(key),
            Some(&Value::Null),
            "update payload must null absent {key}"
        );
    }
    // A property the event DOES carry is not overwritten with null.
    assert_eq!(
        update.get("title").and_then(|v| v.as_str()),
        Some("Only title")
    );
    // Create payloads must NOT null anything (no prior state to clear).
    let create = jscalendar_write_payload(&entry, false);
    assert!(create.get("description").is_none());
}

#[test]
fn verify_write_round_trip_detects_discarded_payload() {
    let entry = json!({ "title": "Kept", "start": "2026-03-02T09:00:00" });
    // Content applied → Ok.
    assert!(
        verify_write_round_trip(
            &json!({ "title": "Kept", "start": "2026-03-02T09:00:00" }),
            &entry
        )
        .is_ok()
    );
    // Backend stored an empty event → Discarded.
    let err = verify_write_round_trip(&json!({ "id": "x" }), &entry).unwrap_err();
    assert!(err.is_discarded(), "{err:?}");
    assert_eq!(err.kind(), WriteVerificationFailure::Discarded);
    // Whitespace normalisation is tolerated (benign).
    assert!(
        verify_write_round_trip(
            &json!({ "title": "  Kept  ", "start": "2026-03-02T09:00:00" }),
            &entry
        )
        .is_ok()
    );
}

#[test]
fn verify_write_round_trip_without_title_checks_start() {
    let entry = json!({ "start": "2026-03-02T09:00:00" });
    assert!(verify_write_round_trip(&json!({ "start": "2026-03-02T09:00:00" }), &entry).is_ok());
    let err = verify_write_round_trip(&json!({ "id": "x" }), &entry).unwrap_err();
    assert!(err.is_discarded(), "{err:?}");
}

#[test]
fn verify_write_round_trip_classifies_title_mismatch_as_mismatch() {
    // A non-empty but different title is NOT proof of a discarded payload.
    let entry = json!({ "title": "Original" });
    let err = verify_write_round_trip(&json!({ "title": "Something else" }), &entry).unwrap_err();
    assert_eq!(err.kind(), WriteVerificationFailure::Mismatch);
    assert!(!err.is_discarded());
    // The error must not leak the event title into logs/reports.
    let text = err.to_string();
    assert!(!text.contains("Original"), "{text}");
    assert!(!text.contains("Something else"), "{text}");
    assert!(text.contains("title"), "{text}");
}

#[test]
fn verify_write_round_trip_checks_all_written_content_fields() {
    // Title survives but the description is dropped: a read-back that only
    // keeps the title must still fail.
    let entry = json!({
        "title": "Kept",
        "start": "2026-03-02T09:00:00",
        "description": "the body",
        "locations": { "l1": { "@type": "Location", "name": "Room One" } },
        "recurrenceRule": { "frequency": "weekly", "count": 3 },
    });
    let dropped = json!({ "title": "Kept", "start": "2026-03-02T09:00:00" });
    let err = verify_write_round_trip(&dropped, &entry).unwrap_err();
    assert_eq!(err.kind(), WriteVerificationFailure::Mismatch);
    assert!(!err.to_string().contains("the body"), "{err}");

    // A full, equivalent read-back passes — object key order, a nested
    // `@type` the server dropped, and whitespace are all tolerated.
    let applied = json!({
        "start": "2026-03-02T09:00:00",
        "title": "Kept",
        "description": "  the body  ",
        "locations": { "l1": { "name": "Room One" } },
        "recurrenceRule": { "count": 3, "frequency": "weekly" },
    });
    assert!(verify_write_round_trip(&applied, &entry).is_ok());
}

#[test]
fn verify_write_round_trip_tolerates_server_added_participant() {
    // Stalwart adds the calendar OWNER to `participants` on write. The written
    // attendee must survive, but an extra server-managed participant is not a
    // lost write.
    let entry = json!({
        "title": "Sync",
        "start": "2026-03-02T09:00:00",
        "participants": {
            "p1": {
                "@type": "Participant",
                "calendarAddress": "mailto:a@example.com",
                "name": "Alice",
                "participationStatus": "accepted",
            }
        },
    });
    let with_owner = json!({
        "title": "Sync",
        "start": "2026-03-02T09:00:00",
        "participants": {
            "p1": {
                "@type": "Participant",
                "calendarAddress": "mailto:a@example.com",
                "name": "Alice",
                "participationStatus": "accepted",
            },
            "owner": {
                "@type": "Participant",
                "calendarAddress": "mailto:me@example.com",
                "roles": { "owner": true },
            },
        },
    });
    assert!(verify_write_round_trip(&with_owner, &entry).is_ok());

    // A DROPPED written participant is still a mismatch.
    let dropped = json!({
        "title": "Sync",
        "start": "2026-03-02T09:00:00",
        "participants": {
            "owner": { "@type": "Participant", "calendarAddress": "mailto:me@example.com" }
        },
    });
    let err = verify_write_round_trip(&dropped, &entry).unwrap_err();
    assert_eq!(err.kind(), WriteVerificationFailure::Mismatch);
}

#[test]
fn verify_write_round_trip_reports_first_failing_property() {
    let entry = json!({
        "title": "T",
        "start": "2026-03-02T09:00:00",
        "description": "d",
        "color": "#FF0000",
    });
    // description present, color missing → the color property is named.
    let err = verify_write_round_trip(
        &json!({ "title": "T", "start": "2026-03-02T09:00:00", "description": "d" }),
        &entry,
    )
    .unwrap_err();
    assert!(err.to_string().contains("color"), "{err}");
}

#[test]
fn verify_write_round_trip_rejects_a_re_added_nested_entry() {
    // A nested client-controlled MAP keeps EXACT key matching: removing a
    // keyword/category must survive the round trip, so a backend that re-adds
    // the removed entry is a FAILED write, not a benign normalisation.
    // Mutation caught: the old recursive subset compare.
    let entry = json!({
        "title": "Kept",
        "start": "2026-03-02T09:00:00",
        "keywords": { "Red": true },
    });
    let re_added = json!({
        "title": "Kept",
        "start": "2026-03-02T09:00:00",
        "keywords": { "Red": true, "Blue": true },
    });
    let err = verify_write_round_trip(&re_added, &entry).unwrap_err();
    assert_eq!(err.kind(), WriteVerificationFailure::Mismatch);
    // The exact same map (and the benign top-level server fields) still pass.
    assert!(
        verify_write_round_trip(
            &json!({
                "id": "e1",
                "created": "2026-03-01T00:00:00Z",
                "title": "Kept",
                "start": "2026-03-02T09:00:00",
                "keywords": { "Red": true },
            }),
            &entry
        )
        .is_ok()
    );
}

#[test]
fn verify_write_round_trip_tolerates_a_server_added_participant() {
    // Stalwart adds the calendar owner to `participants`; that one map is the
    // ONLY place extra read-back keys are tolerated.
    let entry = json!({
        "title": "Kept",
        "start": "2026-03-02T09:00:00",
        "participants": { "p1": { "@type": "Participant", "name": "Ann" } },
    });
    let with_owner = json!({
        "title": "Kept",
        "start": "2026-03-02T09:00:00",
        "participants": {
            "p1": { "@type": "Participant", "name": "Ann", "roles": { "attendee": true } },
            "owner": { "@type": "Participant", "name": "Owner" }
        },
    });
    assert!(
        verify_write_round_trip(&with_owner, &entry).is_ok(),
        "a server-added participant must not fail the write"
    );
    // A REMOVED participant still fails.
    let missing = json!({
        "title": "Kept",
        "start": "2026-03-02T09:00:00",
        "participants": {},
    });
    let err = verify_write_round_trip(&missing, &entry).unwrap_err();
    assert_eq!(err.kind(), WriteVerificationFailure::Mismatch);
}

#[test]
fn link_attachments_round_trip_as_attach() {
    // Stalwart v1.3.2 stores calendar attachments as JSCalendar `links`
    // (rel=enclosure). The gateway converts both directions with calcard, so an
    // ATTACH the client sends must come back out as an ATTACH, and a `links`
    // entry must render as one.
    let event = json!({
        "@type": "Event",
        "uid": "att-1",
        "title": "with attachment",
        "start": "2026-01-05T09:00:00",
        "timeZone": "UTC",
        "duration": "PT1H",
        "links": {
            "l1": {
                "@type": "Link",
                "href": "https://files.example.com/report.pdf",
                "type": "application/pdf",
                "title": "report.pdf",
                "rel": "enclosure"
            }
        }
    });
    let ics = jscalendar_event_to_ics(&event).expect("ics");
    assert!(ics.contains("ATTACH"), "links must render as ATTACH: {ics}");
    assert!(ics.contains("files.example.com/report.pdf"), "{ics}");
    let back = ics_to_jscalendar_event(&ics).expect("jscalendar");
    let links = back.get("links").expect("links preserved");
    assert!(
        links.to_string().contains("files.example.com/report.pdf"),
        "ATTACH must convert back into links: {links}"
    );
}

#[test]
fn update_payload_does_not_clear_server_stored_links() {
    // A gateway-rendered update cannot express a blob-only attachment; nulling
    // `links` would destroy attachments Stalwart v1.3.2 stored on the event.
    let entry = json!({
        "@type": "Event",
        "uid": "att-2",
        "title": "no attachment in this render",
        "start": "2026-01-05T09:00:00",
        "timeZone": "UTC",
        "duration": "PT1H"
    });
    let payload = jscalendar_write_payload(&entry, true);
    assert!(
        payload.get("links").is_none(),
        "an update must leave links untouched: {payload}"
    );
}
