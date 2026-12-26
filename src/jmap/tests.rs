use super::{
    AvailabilityForbidden, AvailabilityUnsupported, CalendarCapabilityReport, CalendarEventMissing,
    CannotCalculateChanges, ContactCardDestroyOutcome, CredentialCheck, DEFAULT_MAX_OBJECTS_IN_GET,
    Deserialize, HashMap, HeaderSectionTooLarge, JMAP_CAL_AVAILABILITY_CAPABILITY,
    JMAP_CAL_CAPABILITY, JMAP_CONTACTS_CAPABILITY, JMAP_CORE_CAPABILITY, JmapCalendar,
    JmapCalendarEvent, JmapClient, JmapEmail, JmapEmailAddress, JmapMethodCall, JmapRequest,
    JmapSession, MAX_EMAIL_HEADER_BYTES, MailboxDestroyOutcome, MailboxListResult,
    QueryCalendarEventsParams, QueryEmailsParams, Result, SENT_CANDIDATE_MAX_PAGES,
    SENT_CANDIDATE_PAGE, SecretString, SentCopyMatch, SetCalendarEventParams, SieveScriptRef,
    SubmissionAck, SubmitEmailParams, VacationResponse, Value, availability_method_error,
    calendar_event_etag, check_header_section, chunk_ids, header_section_len,
    is_permanent_submission_rejection, is_permission_submission_rejection, json,
    parse_calendar_event_list, rule_script, session_filter_using, session_max_objects_in_get,
    session_max_objects_in_set, set_error_in, validate_email_update_patch,
};
use base64::Engine;

#[test]
fn test_derive_from_caldav_basic() {
    let result = JmapClient::derive_from_caldav("http://stalwart:8080/dav");
    assert_eq!(result, "http://stalwart:8080/jmap");
}

#[test]
fn test_derive_from_caldav_with_trailing_slash() {
    let result = JmapClient::derive_from_caldav("http://stalwart:8080/dav/");
    assert_eq!(result, "http://stalwart:8080/jmap");
}

#[test]
fn test_derive_from_caldav_no_dav_suffix() {
    let result = JmapClient::derive_from_caldav("http://stalwart:8080/api");
    assert_eq!(result, "http://stalwart:8080/api/jmap");
}

#[test]
fn test_jmap_client_new_strips_trailing_slash() {
    let client = JmapClient::new("http://stalwart:8080/jmap/").unwrap();
    assert_eq!(client.base_url, "http://stalwart:8080/jmap");
}

#[test]
fn test_basic_auth_header_format() {
    let auth = JmapClient::basic_auth_header("user@example.com", &SecretString::from("pass123"));
    assert!(auth.starts_with("Basic "));
    // Base64 of "user@example.com:pass123"
    let expected_b64 = base64::engine::general_purpose::STANDARD.encode("user@example.com:pass123");
    assert_eq!(auth, format!("Basic {}", expected_b64));
}

#[test]
fn test_jmap_cal_capability_urn() {
    assert_eq!(JMAP_CAL_CAPABILITY, "urn:ietf:params:jmap:calendars");
}

#[test]
fn test_jmap_cal_availability_capability_urn() {
    assert_eq!(
        JMAP_CAL_AVAILABILITY_CAPABILITY,
        "urn:ietf:params:jmap:principals:availability"
    );
}

#[test]
fn availability_to_merged_freebusy_renders_busy_slots() {
    // AUDIT3 #14: a Principal/getAvailability payload must render the
    // same merged string the calendar-event path renders — worst-wins
    // per slot, with the busy block's type mapped onto the slot digit.
    use chrono::TimeZone as _;
    let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
    let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 11, 0, 0).unwrap();
    let data = json!({
        "availability": [{
            "id": "p1",
            "busy": [
                {"start": "2026-01-05T09:30:00", "end": "2026-01-05T10:30:00", "type": "busy"},
                {"start": "2026-01-05T10:00:00", "end": "2026-01-05T10:15:00", "type": "tentative"}
            ]
        }]
    });
    let (merged, events_xml) =
        JmapClient::availability_to_merged_freebusy(&data, start, end, 30).unwrap();
    // 4 slots (09:00, 09:30, 10:00, 10:30): 09:00 free, 09:30 busy,
    // 10:00 busy (busy beats tentative), 10:30 free (busy ends 10:30).
    assert_eq!(merged, "0220");
    assert!(events_xml.contains("<t:BusyType>Busy</t:BusyType>"));
    assert!(events_xml.contains("<t:BusyType>Tentative</t:BusyType>"));
    assert!(events_xml.contains("2026-01-05T09:30:00Z"));
}

#[test]
fn availability_to_merged_freebusy_empty_payload_is_none() {
    // No availability array (or an empty one) must yield None so the
    // caller falls back instead of publishing an all-free view.
    use chrono::TimeZone as _;
    let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
    let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    assert!(JmapClient::availability_to_merged_freebusy(&json!({}), start, end, 30).is_none());
    assert!(
        JmapClient::availability_to_merged_freebusy(&json!({"availability": []}), start, end, 30)
            .is_none()
    );
    assert!(
        JmapClient::availability_to_merged_freebusy(
            &json!({"availability": [{"id": "p1"}]}),
            start,
            end,
            30
        )
        .is_none()
    );
}

#[test]
fn availability_to_merged_freebusy_standard_list_payload() {
    // draft-ietf-jmap-calendars §2.2: `{"list": [...]}` of
    // `{utcStart, utcEnd, busyStatus, event?}` BusyPeriods is what a
    // conforming server returns, and showDetails periods must render
    // <t:CalendarEventDetails> for DetailedMerged views.
    use chrono::TimeZone as _;
    let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
    let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 11, 0, 0).unwrap();
    let data = json!({
        "list": [
            {
                "utcStart": "2026-01-05T09:30:00Z",
                "utcEnd": "2026-01-05T10:30:00Z",
                "busyStatus": "confirmed",
                "event": {
                    "@type": "Event",
                    "uid": "avail-1",
                    "title": "Focus Time",
                    "start": "2026-01-05T09:30:00",
                    "duration": "PT1H",
                    "locations": { "l1": { "@type": "Location", "name": "Room 9" } },
                    "iCalendar": {
                        "convertedProperties": { "duration": { "name": "dtend" } },
                        "name": "vevent"
                    }
                }
            },
            {
                "utcStart": "2026-01-05T10:00:00Z",
                "utcEnd": "2026-01-05T10:15:00Z",
                "busyStatus": "tentative"
            }
        ]
    });
    let (merged, events_xml) =
        JmapClient::availability_to_merged_freebusy(&data, start, end, 30).unwrap();
    assert_eq!(merged, "0220");
    assert!(events_xml.contains("<t:BusyType>Busy</t:BusyType>"));
    assert!(events_xml.contains("<t:BusyType>Tentative</t:BusyType>"));
    assert!(events_xml.contains("2026-01-05T09:30:00Z"));
    // The confirmed period carries an event: DetailedMerged keeps the
    // subject/location rendered through the JSCalendar→ICS chain.
    assert!(events_xml.contains("<t:Subject>Focus Time</t:Subject>"));
    assert!(events_xml.contains("<t:Location>Room 9</t:Location>"));
    // The tentative period carries none — no details element for it.
    assert_eq!(
        events_xml.matches("<t:CalendarEventDetails>").count(),
        1,
        "only the event-carrying period renders details: {events_xml}"
    );
}

#[test]
fn availability_to_merged_freebusy_unparseable_blocks_is_none() {
    // A payload whose only periods are unparseable (or end <= start)
    // must yield None so the caller falls back, never an all-free string.
    use chrono::TimeZone as _;
    let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
    let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    assert!(
            JmapClient::availability_to_merged_freebusy(
                &json!({"list": [{"utcStart": "bogus", "utcEnd": "2026-01-05T10:00:00Z", "busyStatus": "confirmed"}]}),
                start,
                end,
                30
            )
            .is_none()
        );
    assert!(
            JmapClient::availability_to_merged_freebusy(
                &json!({"list": [{"utcStart": "2026-01-05T10:00:00Z", "utcEnd": "2026-01-05T09:00:00Z", "busyStatus": "confirmed"}]}),
                start,
                end,
                30
            )
            .is_none()
        );
    assert!(
        JmapClient::availability_to_merged_freebusy(
            &json!({"availability": [{"busy": [{"start": "bogus", "end": "bogus"}]}]}),
            start,
            end,
            30
        )
        .is_none()
    );
}

#[test]
fn availability_to_merged_freebusy_rejects_nonpositive_interval() {
    use chrono::TimeZone as _;
    let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
    let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let data = json!({
        "list": [{"utcStart": "2026-01-05T09:00:00Z", "utcEnd": "2026-01-05T10:00:00Z", "busyStatus": "confirmed"}]
    });
    assert!(JmapClient::availability_to_merged_freebusy(&data, start, end, 0).is_none());
    assert!(JmapClient::availability_to_merged_freebusy(&data, start, end, -5).is_none());
}

#[test]
fn test_jmap_calendar_deserialization() {
    let cal_json = json!({
        "id": "cal-abc123",
        "name": "Personal",
        "color": "#FF0000",
        "description": "My calendar",
        "sortOrder": 1,
        "isSubscribed": true,
        "isVisible": true,
        "timeZone": "America/New_York"
    });
    let cal: JmapCalendar = serde_json::from_value(cal_json).unwrap();
    assert_eq!(cal.id.as_deref(), Some("cal-abc123"));
    assert_eq!(cal.name.as_deref(), Some("Personal"));
    assert_eq!(cal.color.as_deref(), Some("#FF0000"));
    assert!(cal.is_subscribed.unwrap());
    assert_eq!(cal.sort_order.unwrap(), 1);
}

#[test]
fn test_jmap_calendar_event_deserialization() {
    let event_json = json!({
        "id": "evt-xyz789",
        "uid": "19970901T130000Z-123401@example.com",
        "title": "Team Meeting",
        "iCalendar": "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:19970901T130000Z-123401@example.com\r\nSUMMARY:Team Meeting\r\nEND:VEVENT\r\nEND:VCALENDAR",
        "isAllDay": false,
        "calendarIds": {"cal-abc123": true}
    });
    let event: JmapCalendarEvent = serde_json::from_value(event_json).unwrap();
    assert_eq!(event.id.as_deref(), Some("evt-xyz789"));
    assert_eq!(
        event.uid.as_deref(),
        Some("19970901T130000Z-123401@example.com")
    );
    assert_eq!(event.title.as_deref(), Some("Team Meeting"));
    assert!(event.i_calendar.is_some());
    assert!(!event.is_all_day.unwrap());
}

#[test]
fn test_jmap_calendar_event_minimal() {
    // Minimal event with just id — all other fields should default to None
    let event_json = json!({"id": "evt-minimal"});
    let event: JmapCalendarEvent = serde_json::from_value(event_json).unwrap();
    assert_eq!(event.id.as_deref(), Some("evt-minimal"));
    assert!(event.uid.is_none());
    assert!(event.title.is_none());
    assert!(event.i_calendar.is_none());
    assert!(event.calendar_ids.is_none());
}

#[test]
fn test_parse_calendar_event_list_skips_unparseable_element() {
    // Stalwart returns `iCalendar` as a JSCalendar object. The old
    // whole-list `from_value` failed on the first such element and
    // yielded ZERO events; per-element parsing must keep the rest.
    let data = json!({
        "list": [
            {
                "id": "e1",
                "uid": "u1",
                "title": "Good",
                "start": "2026-01-05T09:00:00",
                "timeZone": "Etc/UTC",
                "duration": "PT1H",
                "iCalendar": {"convertedProperties": {}, "name": "vevent"}
            },
            {
                // Not an object: cannot deserialize into an event.
                "id": 12345
            },
            {
                "id": "e3",
                "uid": "u3",
                "title": "Also Good",
                "start": "2026-01-06T09:00:00",
                "timeZone": "Etc/UTC",
                "duration": "PT1H",
                "iCalendar": {"name": "vevent"}
            }
        ]
    });
    let (events, unparseable) = parse_calendar_event_list(&data);
    assert_eq!(events.len(), 2, "one bad element must not drop the list");
    assert_eq!(unparseable, 1, "the skipped element must be counted");
    assert_eq!(events[0].id.as_deref(), Some("e1"));
    assert_eq!(events[1].id.as_deref(), Some("e3"));
    // Each parsed event retains its raw object for iCalendar rebuild.
    assert!(events[0].raw.is_some());
    assert!(events[1].raw.is_some());
}

#[test]
fn test_calendar_event_to_ics_reconstructs_from_stalwart_object() {
    let event_json = json!({
        "id": "e1",
        "uid": "u-1",
        "title": "Team Sync",
        "start": "2026-01-05T09:00:00",
        "timeZone": "Europe/Berlin",
        "duration": "PT1H",
        "iCalendar": {
            "convertedProperties": { "duration": { "name": "dtend" } },
            "name": "vevent"
        }
    });
    let mut event: JmapCalendarEvent = serde_json::from_value(event_json.clone()).unwrap();
    // `raw` is populated by the client; mirror that here.
    event.raw = Some(event_json);
    let ics = event.to_ics().expect("reconstructed ICS");
    assert!(ics.contains("BEGIN:VEVENT"), "{ics}");
    assert!(ics.contains("UID:u-1"), "{ics}");
    assert!(ics.contains("SUMMARY:Team Sync"), "{ics}");
    assert!(
        ics.contains("DTSTART;TZID=Europe/Berlin:20260105T090000"),
        "{ics}"
    );
    assert!(
        ics.contains("DTEND;TZID=Europe/Berlin:20260105T100000"),
        "{ics}"
    );
    // The JSCalendar object must never leak through as an ICS string.
    assert!(!ics.contains("convertedProperties"), "{ics}");
}

#[test]
fn test_calendar_event_to_ics_none_without_raw() {
    let event = JmapCalendarEvent {
        id: Some("e1".to_string()),
        i_calendar: Some(json!({"name": "vevent"})),
        ..Default::default()
    };
    assert!(event.to_ics().is_none());
}

#[test]
fn test_jmap_session_calendar_capability_detection() {
    let session_json = json!({
        "username": "test@example.com",
        "apiUrl": "https://stalwart.example.com/jmap/api/",
        "downloadUrl": "https://stalwart.example.com/jmap/download/{blobId}",
        "uploadUrl": "https://stalwart.example.com/jmap/upload/{accountId}",
        "eventSourceUrl": "https://stalwart.example.com/jmap/eventsource",
        "state": "state-1",
        "primaryAccounts": {
            "urn:ietf:params:jmap:mail": "acct-mail-123",
            "urn:ietf:params:jmap:calendars": "acct-cal-456"
        },
        "capabilities": {
            "urn:ietf:params:jmap:core": {},
            "urn:ietf:params:jmap:mail": {},
            "urn:ietf:params:jmap:calendars": {},
            "urn:ietf:params:jmap:submission": {}
        },
        "accounts": {}
    });
    let session: JmapSession = serde_json::from_value(session_json).unwrap();
    assert!(session.capabilities.contains_key(JMAP_CAL_CAPABILITY));
    assert_eq!(
        session.primary_accounts.get(JMAP_CAL_CAPABILITY),
        Some(&"acct-cal-456".to_string())
    );
}

#[test]
fn test_jmap_session_no_calendar_capability() {
    let session_json = json!({
        "username": "test@example.com",
        "apiUrl": "https://stalwart.example.com/jmap/api/",
        "downloadUrl": "https://stalwart.example.com/jmap/download/{blobId}",
        "uploadUrl": "https://stalwart.example.com/jmap/upload/{accountId}",
        "eventSourceUrl": "https://stalwart.example.com/jmap/eventsource",
        "state": "state-1",
        "primaryAccounts": {
            "urn:ietf:params:jmap:mail": "acct-mail-123"
        },
        "capabilities": {
            "urn:ietf:params:jmap:core": {},
            "urn:ietf:params:jmap:mail": {}
        },
        "accounts": {}
    });
    let session: JmapSession = serde_json::from_value(session_json).unwrap();
    assert!(!session.capabilities.contains_key(JMAP_CAL_CAPABILITY));
    assert!(!session.primary_accounts.contains_key(JMAP_CAL_CAPABILITY));
}

#[test]
fn test_calendar_capability_report_full_stalwart_details() {
    // Stalwart v1.1.0 advertises the full draft-ietf-jmap-calendars
    // §1.5.1 capability object.
    let details = json!({
        "maxCalendarsPerEvent": 1,
        "minDateTime": "0000-01-01T00:00:00Z",
        "maxDateTime": "9999-12-31T23:59:59Z",
        "maxExpandedQueryDuration": "P36500D",
        "maxParticipantsPerEvent": 500,
        "mayCreateCalendar": true
    });
    let mut report = CalendarCapabilityReport {
        capability_present: true,
        calendar_get_ok: true,
        calendar_event_query_ok: true,
        structured_recurrence_ok: true,
        ics_round_trip_ok: true,
        ..Default::default()
    };
    report.extract_capability_details(&details);
    assert_eq!(report.max_calendars_per_event, Some(1));
    assert_eq!(
        report.min_date_time.as_deref(),
        Some("0000-01-01T00:00:00Z")
    );
    assert_eq!(
        report.max_date_time.as_deref(),
        Some("9999-12-31T23:59:59Z")
    );
    assert_eq!(
        report.max_expanded_query_duration.as_deref(),
        Some("P36500D")
    );
    assert_eq!(report.max_participants_per_event, Some(500));
    assert_eq!(report.may_create_calendar, Some(true));
    assert!(report.issues.is_empty());
    assert!(report.is_healthy());
}

#[test]
fn test_calendar_capability_report_flags_may_create_calendar_false() {
    let details = json!({"mayCreateCalendar": false});
    let mut report = CalendarCapabilityReport::default();
    report.extract_capability_details(&details);
    assert_eq!(report.may_create_calendar, Some(false));
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.contains("mayCreateCalendar"))
    );
}

#[test]
fn test_calendar_capability_report_flags_wrong_types() {
    let details = json!({
        "maxCalendarsPerEvent": "one",
        "minDateTime": 42,
        "mayCreateCalendar": "yes"
    });
    let mut report = CalendarCapabilityReport::default();
    report.extract_capability_details(&details);
    // Only the three wrong-TYPE fields are fatal issues; the absent
    // metadata fields are non-fatal warnings (Stalwart advertises `{}`).
    assert_eq!(report.issues.len(), 3);
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.contains("maxCalendarsPerEvent") && !i.contains("missing"))
    );
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.contains("minDateTime") && !i.contains("missing"))
    );
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.contains("mayCreateCalendar") && !i.contains("missing"))
    );
    // The three absent fields are warnings, not issues.
    assert_eq!(report.warnings.len(), 3);
    assert!(report.warnings.iter().any(|i| i.contains("maxDateTime")));
    assert!(
        report
            .warnings
            .iter()
            .any(|i| i.contains("maxExpandedQueryDuration"))
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|i| i.contains("maxParticipantsPerEvent"))
    );
}

#[test]
fn test_calendar_capability_report_empty_object_is_healthy_with_warnings() {
    // Stalwart v1.1.0 advertises `urn:ietf:params:jmap:calendars` as `{}`
    // and works correctly; an empty capability object must not fail the
    // functional health check — the gaps are surfaced as warnings.
    let mut report = CalendarCapabilityReport {
        capability_present: true,
        calendar_get_ok: true,
        calendar_event_query_ok: true,
        structured_recurrence_ok: true,
        ics_round_trip_ok: true,
        ..Default::default()
    };
    report.extract_capability_details(&json!({}));
    assert!(report.issues.is_empty(), "issues: {:?}", report.issues);
    assert_eq!(report.warnings.len(), 6);
    assert!(report.is_healthy());
}

#[test]
fn test_calendar_capability_report_accepts_null_max_limits() {
    // The §1.5.1 max*PerEvent limits may be explicit null ("no limit").
    let details = json!({
        "maxCalendarsPerEvent": null,
        "minDateTime": "0000-01-01T00:00:00Z",
        "maxDateTime": "9999-12-31T23:59:59Z",
        "maxExpandedQueryDuration": "P36500D",
        "maxParticipantsPerEvent": null,
        "mayCreateCalendar": true
    });
    let mut report = CalendarCapabilityReport {
        capability_present: true,
        calendar_get_ok: true,
        calendar_event_query_ok: true,
        structured_recurrence_ok: true,
        ics_round_trip_ok: true,
        ..Default::default()
    };
    report.extract_capability_details(&details);
    assert_eq!(report.max_calendars_per_event, None);
    assert_eq!(report.max_participants_per_event, None);
    assert!(report.issues.is_empty(), "issues: {:?}", report.issues);
    assert!(report.is_healthy());
}

#[test]
fn test_calendar_capability_report_non_object_details() {
    let mut report = CalendarCapabilityReport::default();
    report.extract_capability_details(&json!(null));
    assert_eq!(report.issues.len(), 1);
    assert!(report.issues[0].contains("not a JSON object"));
}

#[test]
fn test_calendar_capability_report_is_healthy() {
    let mut report = CalendarCapabilityReport::default();
    assert!(!report.is_healthy());
    report.capability_present = true;
    report.calendar_get_ok = true;
    report.calendar_event_query_ok = true;
    assert!(!report.is_healthy());
    report.structured_recurrence_ok = true;
    assert!(!report.is_healthy());
    report.ics_round_trip_ok = true;
    // The functional probes are what determine health: an empty capability
    // object (Stalwart v1.1.0) is healthy as long as the probes pass.
    assert!(report.is_healthy());
    report.extract_capability_details(&json!({
        "maxCalendarsPerEvent": 1,
        "minDateTime": "0000-01-01T00:00:00Z",
        "maxDateTime": "9999-12-31T23:59:59Z",
        "maxExpandedQueryDuration": "P36500D",
        "maxParticipantsPerEvent": 500,
        "mayCreateCalendar": true
    }));
    assert!(report.is_healthy());
    report.issues.push("any issue".to_string());
    assert!(!report.is_healthy());
}

#[test]
fn test_jmap_email_address_camel_case_serde() {
    // Verify that JmapEmailAddress uses camelCase serialization
    let addr = JmapEmailAddress {
        name: Some("John Doe".to_string()),
        email: Some("john@example.com".to_string()),
    };
    let json = serde_json::to_value(&addr).unwrap();
    assert_eq!(json["name"], "John Doe");
    assert_eq!(json["email"], "john@example.com");

    // Roundtrip: serialize then deserialize
    let roundtrip: JmapEmailAddress = serde_json::from_value(json).unwrap();
    assert_eq!(roundtrip.name, Some("John Doe".to_string()));
    assert_eq!(roundtrip.email, Some("john@example.com".to_string()));
}

#[test]
fn test_category_labels_excludes_all_system_keywords() {
    // Every reserved `$`-prefixed JMAP keyword is a system flag, not a user
    // category, and must never surface as an EWS Category — not just the
    // well-known four (`$draft`/`$seen`/`$important`/`$recent`).
    let mut keywords = HashMap::new();
    for k in [
        "$draft",
        "$seen",
        "$important",
        "$recent",
        "$flagged",
        "$answered",
        "$junk",
        "$notjunk",
        "$forwarded",
        "$phishing",
    ] {
        keywords.insert(k.to_string(), true);
    }
    // User labels pass through untouched.
    keywords.insert("Project X".to_string(), true);
    keywords.insert("urgent".to_string(), true);

    let email = JmapEmail {
        keywords: Some(keywords),
        ..Default::default()
    };
    let mut labels = email.category_labels();
    labels.sort();
    assert_eq!(labels, vec!["Project X".to_string(), "urgent".to_string()]);
}

#[test]
fn test_category_labels_none_returns_empty() {
    let email = JmapEmail {
        keywords: None,
        ..Default::default()
    };
    assert!(email.category_labels().is_empty());
}

#[test]
fn test_jmap_method_call_serializes_as_array_per_rfc8621() {
    // RFC 8621 §3.2: Each method invocation is a 3-element array
    // ["methodName", {arguments}, "id"], NOT an object.
    // Stalwart rejects object-form with 400 notRequest:
    // "invalid type: map, expected an array with 3 elements"
    let call = JmapMethodCall {
        name: "Email/query".to_string(),
        arguments: serde_json::json!({"accountId": "u123"}),
        id: "e0".to_string(),
    };
    let json = serde_json::to_value(&call).unwrap();
    assert!(
        json.is_array(),
        "JmapMethodCall must serialize as array, got: {json}"
    );
    let arr = json.as_array().unwrap();
    assert_eq!(arr.len(), 3, "JmapMethodCall array must have 3 elements");
    assert_eq!(arr[0], "Email/query");
    assert_eq!(arr[1]["accountId"], "u123");
    assert_eq!(arr[2], "e0");
}

#[test]
fn test_jmap_request_method_calls_serializes_as_array_of_arrays() {
    let request = JmapRequest {
        using: vec!["urn:ietf:params:jmap:core".to_string()],
        method_calls: vec![
            JmapMethodCall {
                name: "Email/query".to_string(),
                arguments: serde_json::json!({"accountId": "u1"}),
                id: "e0".to_string(),
            },
            JmapMethodCall {
                name: "Email/get".to_string(),
                arguments: serde_json::json!({"accountId": "u1", "#ids": {}}),
                id: "e1".to_string(),
            },
        ],
    };
    let json = serde_json::to_string(&request).unwrap();
    // Verify methodCalls contains arrays, not objects
    let parsed: Value = serde_json::from_str(&json).unwrap();
    let method_calls = &parsed["methodCalls"];
    assert!(method_calls.is_array());
    let calls = method_calls.as_array().unwrap();
    assert_eq!(calls.len(), 2);
    // Each call must be a 3-element array, not an object
    assert!(
        calls[0].is_array(),
        "First methodCall must be array, got: {}",
        calls[0]
    );
    assert!(
        calls[1].is_array(),
        "Second methodCall must be array, got: {}",
        calls[1]
    );
    assert_eq!(calls[0][0], "Email/query");
    assert_eq!(calls[0][2], "e0");
    assert_eq!(calls[1][0], "Email/get");
    assert_eq!(calls[1][2], "e1");
}

#[test]
fn test_one_or_array() {
    // Helper type for testing
    #[derive(Deserialize, PartialEq, Debug)]
    struct Wrapper {
        #[serde(default, deserialize_with = "super::one_or_array")]
        pub values: Option<Vec<String>>,
    }

    // Single object becomes Some(vec![value])
    let json_single = r#"{"values": "a"}"#;
    let w: Wrapper = serde_json::from_str(json_single).unwrap();
    assert_eq!(w.values, Some(vec!["a".to_string()]));

    // Array becomes Some(vec![...])
    let json_array = r#"{"values": ["a", "b"]}"#;
    let w: Wrapper = serde_json::from_str(json_array).unwrap();
    assert_eq!(w.values, Some(vec!["a".to_string(), "b".to_string()]));

    // null becomes None
    let json_null = r#"{"values": null}"#;
    let w: Wrapper = serde_json::from_str(json_null).unwrap();
    assert_eq!(w.values, None);

    // Missing field becomes None (due to #[serde(default)])
    let json_missing = r#"{}"#;
    let w: Wrapper = serde_json::from_str(json_missing).unwrap();
    assert_eq!(w.values, None);

    // Empty array becomes Some(empty vec)
    let json_empty = r#"{"values": []}"#;
    let w: Wrapper = serde_json::from_str(json_empty).unwrap();
    assert_eq!(w.values, Some(vec![] as Vec<String>));
}

/// Regression for PR #1825 review: `move_emails` must key the `Email/set`
/// update patch by email id — NOT zip `email_ids` with the `Email/get`
/// response list. When the response is partial (an id is missing) or
/// reordered, the old `zip` either swapped mailboxIds patches between
/// unrelated emails or silently dropped ids. The pure helper builds the
/// patch keyed-by-id and skips missing ids.
#[test]
fn build_move_update_patch_skips_missing_and_keys_by_id() {
    use std::collections::HashMap;
    // Client wants to move a, b, c.
    let email_ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    // Server's Email/get returned only a and c, AND in reversed order
    // (c before a). "b" is missing entirely.
    let mut current: HashMap<String, Vec<String>> = HashMap::new();
    current.insert("a".to_string(), vec!["inbox".to_string()]);
    current.insert("c".to_string(), vec!["drafts".to_string()]);
    // (no "b")

    let update = super::build_move_update_patch(&email_ids, &current, "archive");

    // Exactly the two present ids are patched; the missing id is skipped
    // (no silent drop of the others, no entry for "b").
    assert_eq!(update.len(), 2);
    assert!(update.contains_key("a"));
    assert!(update.contains_key("c"));
    assert!(!update.contains_key("b"));

    // And the patches are associated with the CORRECT current mailboxIds
    // — the zip bug would have applied c's "drafts" removal to a.
    let patch_a = update.get("a").and_then(|v| v.as_object()).unwrap();
    assert_eq!(patch_a.get("mailboxIds/inbox"), Some(&json!(null)));
    assert_eq!(patch_a.get("mailboxIds/archive"), Some(&json!(true)));
    assert!(
        patch_a.get("mailboxIds/drafts").is_none(),
        "a's patch must not pick up c's drafts id"
    );

    let patch_c = update.get("c").and_then(|v| v.as_object()).unwrap();
    assert_eq!(patch_c.get("mailboxIds/drafts"), Some(&json!(null)));
    assert_eq!(patch_c.get("mailboxIds/archive"), Some(&json!(true)));
    assert!(
        patch_c.get("mailboxIds/inbox").is_none(),
        "c's patch must not pick up a's inbox id"
    );
}

/// All requested ids absent → empty update (move_emails returns Ok(0),
/// dispatch encodes PartialCompletion rather than a hard error).
#[test]
fn build_move_update_patch_empty_when_no_ids_resolved() {
    use std::collections::HashMap;
    let email_ids = vec!["x".to_string(), "y".to_string()];
    let current: HashMap<String, Vec<String>> = HashMap::new();
    let update = super::build_move_update_patch(&email_ids, &current, "archive");
    assert!(update.is_empty());
}

/// A removed-from-everything move still adds the target, so the email is
/// only in the target mailbox afterwards.
#[test]
fn build_move_update_patch_multi_mailbox_source() {
    use std::collections::HashMap;
    let email_ids = vec!["m".to_string()];
    let mut current: HashMap<String, Vec<String>> = HashMap::new();
    current.insert("m".to_string(), vec!["i1".to_string(), "i2".to_string()]);
    let update = super::build_move_update_patch(&email_ids, &current, "t");
    assert_eq!(update.len(), 1);
    let patch = update.get("m").and_then(|v| v.as_object()).unwrap();
    assert_eq!(patch.get("mailboxIds/i1"), Some(&json!(null)));
    assert_eq!(patch.get("mailboxIds/i2"), Some(&json!(null)));
    assert_eq!(patch.get("mailboxIds/t"), Some(&json!(true)));
}

#[test]
fn parse_email_set_outcome_success_records_updated() {
    // A clean Email/set reply with `updated` => fully-applied success.
    // RFC 8621 §5.3 defines `updated` as a map of id -> null, which is what
    // Stalwart returns; the legacy array form is still tolerated.
    let resp = vec![(
        "Email/set".to_string(),
        json!({ "accountId": "a", "updated": { "M-1": null } }),
        "es0".to_string(),
    )];
    let o = super::parse_email_set_outcome(resp);
    assert_eq!(o.updated, vec!["M-1"]);
    assert!(o.not_updated.is_empty());
    assert!(o.method_error.is_none());

    let resp_arr = vec![(
        "Email/set".to_string(),
        json!({ "accountId": "a", "updated": ["M-1"] }),
        "es0".to_string(),
    )];
    assert_eq!(
        super::parse_email_set_outcome(resp_arr).updated,
        vec!["M-1"]
    );
}

#[test]
fn parse_email_set_outcome_records_per_id_rejection() {
    // `notUpdated` => the server refused an id; the MAPI property-write
    // handlers must NOT mask this as success.
    let resp = vec![(
        "Email/set".to_string(),
        json!({
            "accountId": "a",
            "updated": {},
            "notUpdated": {
                "M-2": { "type": "notFound", "description": "no such email" }
            }
        }),
        "es0".to_string(),
    )];
    let o = super::parse_email_set_outcome(resp);
    assert!(o.updated.is_empty());
    assert_eq!(o.not_updated.len(), 1);
    assert_eq!(o.not_updated[0].0, "M-2");
    assert_eq!(o.not_updated[0].1, "no such email");
    assert!(o.method_error.is_none());
}

#[test]
fn parse_email_set_outcome_records_method_error() {
    // A method-level `error` (rate limit / serverFail) => the whole
    // apply failed.
    let resp = vec![(
        "Email/set".to_string(),
        json!({ "accountId": "a", "error": { "type": "serverFail", "description": "boom" } }),
        "es0".to_string(),
    )];
    let o = super::parse_email_set_outcome(resp);
    assert!(o.updated.is_empty());
    assert!(o.not_updated.is_empty());
    assert_eq!(o.method_error.as_deref(), Some("boom"));
}

#[test]
fn parse_email_set_outcome_ignores_other_methods() {
    // A non-Email/set response must not pollute the outcome.
    let resp = vec![
        ("error".to_string(), json!(""), "es0".to_string()),
        (
            "Email/set".to_string(),
            json!({ "accountId": "a", "updated": { "M-9": null } }),
            "es0".to_string(),
        ),
    ];
    let o = super::parse_email_set_outcome(resp);
    assert_eq!(o.updated, vec!["M-9"]);
}

#[test]
fn build_submission_success_patch_moves_drafts_to_sent() {
    let patches = ["draft-1".to_string()];
    let sent = ["sent-1".to_string()];
    let value = super::build_submission_success_patch(&patches, &sent).unwrap();

    let obj = value.as_object().expect("patch must be an object");
    assert_eq!(obj["mailboxIds/draft-1"], json!(null));
    assert_eq!(obj["mailboxIds/sent-1"], json!(true));
    assert_eq!(obj["keywords/$draft"], json!(null));
}

#[test]
fn build_submission_success_patch_handles_multiple_mailboxes() {
    let patches = ["draft-1".to_string(), "draft-2".to_string()];
    let sent = ["sent-1".to_string(), "sent-2".to_string()];
    let value = super::build_submission_success_patch(&patches, &sent).unwrap();

    let obj = value.as_object().expect("patch must be an object");
    assert_eq!(obj["mailboxIds/draft-1"], json!(null));
    assert_eq!(obj["mailboxIds/draft-2"], json!(null));
    assert_eq!(obj["mailboxIds/sent-1"], json!(true));
    assert_eq!(obj["mailboxIds/sent-2"], json!(true));
}

#[test]
fn build_submission_success_patch_rejects_empty_drafts() {
    let patches: Vec<String> = Vec::new();
    let sent = vec!["sent-1".to_string()];
    let result = super::build_submission_success_patch(&patches, &sent);
    assert!(result.is_err(), "must reject when Drafts is empty");
}

#[test]
fn build_submission_success_patch_rejects_empty_sent() {
    let patches = vec!["draft-1".to_string()];
    let sent: Vec<String> = Vec::new();
    let result = super::build_submission_success_patch(&patches, &sent);
    assert!(result.is_err(), "must reject when Sent is empty");
}

#[test]
fn build_submission_success_patch_rejects_both_empty() {
    let patches: Vec<String> = Vec::new();
    let sent: Vec<String> = Vec::new();
    let result = super::build_submission_success_patch(&patches, &sent);
    assert!(result.is_err(), "must reject when both roles are empty");
}

fn session_json(base: &str) -> Value {
    json!({
        "apiUrl": base,
        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
        "uploadUrl": format!("{base}/upload/{{accountId}}"),
        "eventSourceUrl": format!("{base}/eventsource"),
        "state": "s",
        "username": "u",
        "accounts": {},
        "primaryAccounts": {},
        "capabilities": {}
    })
}

/// Spawn a stub JMAP server; blob sizes and Content-Length behaviour are
/// selected by the blobId path segment:
/// `exact-{n}` = n bytes, `chunked-{n}` = n bytes with no Content-Length,
/// `long-{n}` = n bytes with Content-Length, `missing` = 404, `denied` = 403.
async fn spawn_stub_jmap_server() -> String {
    use axum::extract::Path as AxumPath;
    use axum::response::Response;
    use axum::routing::get;

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(session_json(&base))
    }
    async fn download(AxumPath((_account, blob)): AxumPath<(String, String)>) -> Response {
        if blob == "missing" {
            return Response::builder()
                .status(axum::http::StatusCode::NOT_FOUND)
                .body(axum::body::Body::empty())
                .unwrap();
        }
        if blob == "denied" {
            return Response::builder()
                .status(axum::http::StatusCode::FORBIDDEN)
                .body(axum::body::Body::empty())
                .unwrap();
        }
        let (n, with_length) = if let Some(rest) = blob.strip_prefix("exact-") {
            (rest.parse::<usize>().unwrap(), true)
        } else if let Some(rest) = blob.strip_prefix("chunked-") {
            (rest.parse::<usize>().unwrap(), false)
        } else {
            (6_000_000, true)
        };
        let payload = vec![b'x'; n];
        let bytes = axum::body::Bytes::from(payload);
        if with_length {
            Response::builder()
                .header("content-length", n.to_string())
                .body(axum::body::Body::from(bytes))
                .unwrap()
        } else {
            // Wrap in a stream so no Content-Length is set and the body is
            // delivered in multiple chunks mid-transfer.
            let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = bytes
                .chunks(64 * 1024)
                .map(|c| Ok(axum::body::Bytes::copy_from_slice(c)))
                .collect();
            let stream = futures_util::stream::iter(chunks);
            Response::new(axum::body::Body::from_stream(stream))
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/download/{account}/{blob}", get(download))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

#[tokio::test]
async fn get_session_returns_cached_arc_without_recloning() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let first = client.get_session("u", &pw).await.unwrap();
    let second = client.get_session("u", &pw).await.unwrap();
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "cached session must be shared by handle, not deep-cloned"
    );
    assert_eq!(first.api_url, base);
}

/// Stalwart advertises its PUBLIC hostname in the session (`apiUrl`,
/// `downloadUrl`, `uploadUrl`, `eventSourceUrl`) while the gateway talks to an
/// internal base. Every URL the gateway attaches credentials to must be
/// rebased onto that base; in particular an un-rebased `uploadUrl` made
/// `upload_blob_bytes` refuse every upload (its same-origin guard), which broke
/// attachment/draft/raw-MIME submission in any deployment where the backend
/// advertises an external host.
#[tokio::test]
async fn get_session_internalizes_a_foreign_origin_upload_url_and_upload_succeeds() {
    use axum::routing::{get, post};

    async fn session() -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": "https://mail.example.com/jmap/",
            "downloadUrl": "https://mail.example.com/jmap/download/{accountId}/{blobId}",
            "uploadUrl": "https://mail.example.com/jmap/upload/{accountId}/",
            "eventSourceUrl": "https://mail.example.com/jmap/eventsource/?types=*",
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": {},
            "capabilities": {}
        }))
    }
    async fn upload() -> axum::Json<Value> {
        axum::Json(json!({
            "accountId": "a",
            "blobId": "uploaded-1",
            "type": "application/octet-stream",
            "size": 3
        }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // The default production base carries the `/jmap` path; the session
    // template path also starts with `/jmap`. The override must swap only the
    // origin, not prepend the whole base (which would double `/jmap`).
    let base = format!("http://127.0.0.1:{port}/jmap");
    let origin = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/jmap/session", get(session))
        .route("/jmap/upload/{account}", post(upload))
        .route("/jmap/upload/{account}/", post(upload));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let session = client.get_session("u", &pw).await.unwrap();
    assert_eq!(session.api_url, base);
    assert_eq!(
        session.download_url,
        format!("{origin}/jmap/download/{{accountId}}/{{blobId}}")
    );
    assert_eq!(
        session.upload_url,
        format!("{origin}/jmap/upload/{{accountId}}/")
    );
    assert_eq!(
        session.event_source_url,
        format!("{origin}/jmap/eventsource/?types=*")
    );

    // The same-origin guard must now pass (uploadUrl is on the base origin)
    // and the upload must reach the stub.
    let blob_id = client
        .upload_blob_bytes("a", bytes::Bytes::from_static(b"xyz"), "u", &pw)
        .await
        .expect("upload must be internalized, not refused");
    assert_eq!(blob_id, "uploaded-1");
}

/// The override must not prepend the base path a second time when the base is
/// the production `.../jmap` shape.
#[test]
fn internalize_template_swaps_only_the_origin_not_the_base_path() {
    assert_eq!(
        JmapClient::internalize_template(
            "https://mail.example.com/jmap/upload/{accountId}/",
            "http://stalwart:8080/jmap",
        )
        .as_deref(),
        Some("http://stalwart:8080/jmap/upload/{accountId}/")
    );
    assert_eq!(
        JmapClient::internalize_template(
            "https://mail.example.com/jmap/download/{accountId}/{blobId}",
            "http://127.0.0.1:8080/jmap",
        )
        .as_deref(),
        Some("http://127.0.0.1:8080/jmap/download/{accountId}/{blobId}")
    );
    // A query-only template keeps its query: the first '/' is INSIDE the
    // query, so a naive "path starts at the first slash" split would drop the
    // `?upload=` and post to `/raw/...`. Mutation caught: splitting on '/'
    // alone.
    assert_eq!(
        JmapClient::internalize_template(
            "https://mail.example.com?upload=/raw/{accountId}",
            "http://stalwart:8080/jmap",
        )
        .as_deref(),
        Some("http://stalwart:8080?upload=/raw/{accountId}")
    );
    // A fragment-only template is preserved the same way.
    assert_eq!(
        JmapClient::internalize_template("https://h#frag", "http://stalwart:8080/jmap").as_deref(),
        Some("http://stalwart:8080#frag")
    );
    // Non-http(s) bases are refused rather than producing a `null` origin.
    assert_eq!(
        JmapClient::internalize_template("https://h/x", "file:///tmp"),
        None
    );
}

#[tokio::test]
async fn download_blob_capped_succeeds_at_exact_cap() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let (out, _ct) = client
        .download_blob_capped("a", "exact-1024", "u", &pw, 1024)
        .await
        .expect("exact-cap download must succeed");
    assert_eq!(out.len(), 1024);
}

#[tokio::test]
async fn download_blob_capped_rejects_invalid_blob_id() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    for bad in ["../../session", "../x", "a?b=1", "a/b", "a%2f..", ""] {
        let err = client
            .download_blob_capped("a", bad, "u", &pw, 1024)
            .await
            .expect_err("must reject non-RFC-8620 blobId characters");
        assert!(err.to_string().contains("Invalid JMAP blobId"));
    }
}

#[tokio::test]
async fn download_blob_capped_bails_on_content_length() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_capped("a", "long-6000000", "u", &pw, 1024)
        .await
        .expect_err("must reject when Content-Length exceeds cap");
    assert!(super::is_blob_too_large(&err));
}

#[tokio::test]
async fn download_blob_capped_aborts_oversized_stream() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_capped("a", "chunked-6000000", "u", &pw, 272_144)
        .await
        .expect_err("must abort mid-stream once cap exceeded");
    assert!(super::is_blob_too_large(&err));
}

// --- download_blob_range ([MS-ASCMD] §2.2.3.143.2 byte ranges) ---

#[tokio::test]
async fn download_blob_range_serves_whole_item() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let fetch = client
        .download_blob_range("a", "exact-1000", "u", &pw, None, 1024)
        .await
        .expect("whole-item download must succeed");
    assert_eq!(fetch.data.len(), 1000);
    assert_eq!(fetch.total_size, Some(1000));
    assert_eq!(fetch.window, (0, 1000));
    assert!(fetch.complete);
}

#[tokio::test]
async fn download_blob_range_serves_window_with_content_length() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let fetch = client
        .download_blob_range("a", "exact-1000", "u", &pw, Some(100..300), 1024)
        .await
        .expect("windowed download must succeed");
    assert_eq!(fetch.data.len(), 200, "window 100-299 = 200 bytes");
    assert_eq!(fetch.window, (100, 300));
    assert_eq!(fetch.total_size, Some(1000));
    assert!(fetch.complete);
}

#[tokio::test]
async fn download_blob_range_clamps_window_at_eof() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    // No Content-Length: the true total is only learned at EOF, and EOF
    // cuts the requested window short — status 17 territory. The
    // window's *requested* span stays within the budget; what's
    // actually served is fewer bytes.
    let fetch = client
        .download_blob_range("a", "chunked-600", "u", &pw, Some(500..1500), 1024)
        .await
        .expect("clamped window must succeed");
    assert_eq!(fetch.data.len(), 100, "only bytes 500-599 exist");
    assert_eq!(fetch.window, (500, 600));
    assert_eq!(fetch.total_size, Some(600));
    assert!(
        !fetch.complete,
        "short window maps to ItemOperations status 17"
    );
}

#[tokio::test]
async fn download_blob_range_rejects_range_past_eof() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_range("a", "exact-100", "u", &pw, Some(100..200), 1024)
        .await
        .expect_err("a range starting at EOF has no bytes");
    assert!(matches!(
        err,
        super::BlobFetchError::RangeStartsPastEof { total: 100 }
    ));
}

#[tokio::test]
async fn download_blob_range_reports_total_for_multichunk_stream() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    // No Content-Length: the total is only known at EOF, and the 200 KiB
    // body arrives as four stream chunks. The reported Total must be the
    // whole item's size, not the first chunk's end — a client planning
    // follow-up windows from <Total> would otherwise under-fetch.
    let fetch = client
        .download_blob_range("a", "chunked-200000", "u", &pw, None, 262_144)
        .await
        .expect("multi-chunk whole-item download must succeed");
    assert_eq!(fetch.data.len(), 200_000);
    assert_eq!(fetch.total_size, Some(200_000));
    assert_eq!(fetch.window, (0, 200_000));
    assert!(fetch.complete);

    let fetch = client
        .download_blob_range(
            "a",
            "chunked-200000",
            "u",
            &pw,
            Some(150_000..150_100),
            262_144,
        )
        .await
        .expect("windowed multi-chunk download must succeed");
    assert_eq!(fetch.data.len(), 100);
    assert_eq!(fetch.window, (150_000, 150_100));
    assert_eq!(fetch.total_size, Some(200_000));
    assert!(fetch.complete);
}

#[tokio::test]
async fn download_blob_range_rejects_range_past_eof_without_content_length() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    // Streamed body, no Content-Length: EOF is the first moment the
    // range's invalidity is provable, and the error must carry the bytes
    // actually observed — not an inverted window that would render as a
    // nonsensical <Range> or underflow the inclusive-end conversion.
    let err = client
        .download_blob_range("a", "chunked-300", "u", &pw, Some(500..600), 1024)
        .await
        .expect_err("a streamed range starting past EOF has no bytes");
    assert!(matches!(
        err,
        super::BlobFetchError::RangeStartsPastEof { total: 300 }
    ));
}

#[tokio::test]
async fn download_blob_range_rejects_oversized_window() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_range("a", "exact-100000", "u", &pw, Some(0..2000), 1024)
        .await
        .expect_err("window over the per-request budget must fail");
    assert!(matches!(
        err,
        super::BlobFetchError::RangeTooLarge {
            requested: 2000,
            limit: 1024
        }
    ));
}

#[tokio::test]
async fn download_blob_range_rejects_whole_item_over_cap_via_content_length() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_range("a", "exact-6000000", "u", &pw, None, 1024)
        .await
        .expect_err("whole-item over the budget must fail");
    assert!(matches!(
        err,
        super::BlobFetchError::TooLarge {
            total: 6_000_000,
            limit: 1024,
            // Header-only rejection (Content-Length present): no body read.
            consumed: 0,
        }
    ));
}

#[tokio::test]
async fn download_blob_range_aborts_chunked_item_over_cap_mid_stream() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_range("a", "chunked-6000000", "u", &pw, None, 272_144)
        .await
        .expect_err("chunked oversized item must abort mid-stream");
    let consumed = match err {
        super::BlobFetchError::TooLarge { consumed, .. } => consumed,
        other => panic!("expected TooLarge, got {other:?}"),
    };
    assert!(
        consumed > 0,
        "a chunked rejection must report the bytes actually read so a caller can charge them"
    );
}

#[tokio::test]
async fn download_blob_range_rejects_invalid_blob_id() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    for bad in ["../../session", "a/b", "a?b", ""] {
        let err = client
            .download_blob_range("a", bad, "u", &pw, None, 1024)
            .await
            .expect_err("must reject non-RFC-8620 blobId characters");
        assert!(matches!(err, super::BlobFetchError::InvalidBlobId));
    }
}

#[tokio::test]
async fn download_blob_range_classifies_not_found_as_invalid_attachment() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_range("a", "missing", "u", &pw, None, 1024)
        .await
        .expect_err("404 must classify as NotFound (ItemOperations status 15)");
    assert!(matches!(err, super::BlobFetchError::NotFound(_)));
}

#[tokio::test]
async fn download_blob_range_classifies_forbidden_as_access_denied() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .download_blob_range("a", "denied", "u", &pw, None, 1024)
        .await
        .expect_err("403 must classify as AccessDenied (ItemOperations status 16)");
    assert!(matches!(err, super::BlobFetchError::AccessDenied(_)));
}

#[tokio::test]
async fn download_blob_range_single_byte_window() {
    let base = spawn_stub_jmap_server().await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    // "m-n" with m == n names exactly one byte.
    let fetch = client
        .download_blob_range("a", "exact-1000", "u", &pw, Some(7..8), 1024)
        .await
        .expect("single-byte window must succeed");
    assert_eq!(fetch.data.len(), 1);
    assert_eq!(fetch.window, (7, 8));
    assert!(fetch.complete);
}

/// Spawn a stub whose `/session` always returns `status` (200 serves a
/// valid session body). Used to exercise `check_credentials`' real
/// classification path.
async fn spawn_auth_stub_server(status: axum::http::StatusCode) -> String {
    use axum::response::Response;
    use axum::routing::get;

    let status_slot = status;
    let handler = move || {
        let status = status_slot;
        async move {
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&session_json("http://stub")).unwrap(),
                ))
                .unwrap()
        }
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().route("/session", get(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// A stub auth server with a mutable status, a request counter, and a
/// mutable "accepted password" for password-sensitive scenarios, used to
/// prove the session-auth cache collapses probes (AUDIT.md §18). When
/// `accept_password` is `Some`, the handler answers 200 only for that
/// Basic-auth password and 401 otherwise; when `None` it answers with the
/// configured `status` verbatim.
struct CountingStub {
    base: String,
    status: std::sync::Arc<std::sync::atomic::AtomicU16>,
    hits: std::sync::Arc<std::sync::atomic::AtomicU32>,
    accept_password: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl CountingStub {
    async fn spawn(initial: axum::http::StatusCode) -> Self {
        use axum::response::Response;
        use axum::routing::get;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};

        #[derive(Clone)]
        struct Ctl {
            status: Arc<AtomicU16>,
            hits: Arc<AtomicU32>,
            accept_password: Arc<std::sync::Mutex<Option<String>>>,
        }
        async fn handler(
            axum::Extension(ctl): axum::Extension<Ctl>,
            headers: axum::http::HeaderMap,
        ) -> Response {
            use axum::http::StatusCode;
            ctl.hits.fetch_add(1, Ordering::SeqCst);
            let accepted = ctl.accept_password.lock().unwrap().clone();
            let status = match accepted {
                Some(expected) => {
                    if basic_auth_password(&headers).as_deref() == Some(expected.as_str()) {
                        StatusCode::OK.as_u16()
                    } else {
                        StatusCode::UNAUTHORIZED.as_u16()
                    }
                }
                None => ctl.status.load(Ordering::SeqCst),
            };
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&session_json("http://stub")).unwrap(),
                ))
                .unwrap()
        }

        let status = Arc::new(AtomicU16::new(initial.as_u16()));
        let hits = Arc::new(AtomicU32::new(0));
        let accept_password = Arc::new(std::sync::Mutex::new(None));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new().route(
            "/session",
            get(handler).layer(axum::Extension(Ctl {
                status: status.clone(),
                hits: hits.clone(),
                accept_password: accept_password.clone(),
            })),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base,
            status,
            hits,
            accept_password,
        }
    }

    fn hits(&self) -> u32 {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Decode the password from a Basic `Authorization` header, if present.
fn basic_auth_password(headers: &axum::http::HeaderMap) -> Option<String> {
    use base64::Engine;
    let value = headers.get(axum::http::header::AUTHORIZATION)?;
    let encoded = value.to_str().ok()?.strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    text.split_once(':').map(|(_, pw)| pw.to_string())
}

#[tokio::test]
async fn probe_auth_caches_positive_until_ttl() {
    use axum::http::StatusCode;
    let stub = CountingStub::spawn(StatusCode::OK).await;
    // Short positive TTL so expiry is observable quickly.
    let client = JmapClient::with_session_auth(
        &stub.base,
        std::time::Duration::from_millis(150),
        std::time::Duration::from_secs(30),
        10_000,
    )
    .unwrap();
    let pw = SecretString::from("pw");

    // First probe hits the backend; the next two are cache hits.
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    assert_eq!(stub.hits(), 1, "positive result must be cached");

    // After the TTL the next probe re-hits the backend.
    tokio::time::sleep(std::time::Duration::from_millis(220)).await;
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    assert_eq!(stub.hits(), 2, "an expired positive entry must re-probe");
}

#[tokio::test]
async fn probe_auth_negative_is_cached_and_evicted_on_login() {
    use axum::http::StatusCode;
    let stub = CountingStub::spawn(StatusCode::UNAUTHORIZED).await;
    let client = JmapClient::with_session_auth(
        &stub.base,
        std::time::Duration::from_secs(300),
        std::time::Duration::from_millis(500),
        10_000,
    )
    .unwrap();
    let pw = SecretString::from("pw");

    // Two bad-password probes collapse onto one backend hit.
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Invalid);
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Invalid);
    assert_eq!(stub.hits(), 1, "negative result must be cached");

    // Only "new-pw" is accepted from here on. A successful login with it
    // must evict every other cached credential for the user, so the stale
    // bad-password negative stops short-circuiting the old password.
    *stub.accept_password.lock().unwrap() = Some("new-pw".to_string());
    assert_eq!(
        client.probe_auth("u", &SecretString::from("new-pw")).await,
        CredentialCheck::Valid
    );
    let before = stub.hits();
    assert_eq!(
        client.probe_auth("u", &pw).await,
        CredentialCheck::Invalid,
        "the stale bad-password negative must have been evicted"
    );
    assert!(
        stub.hits() > before,
        "eviction must force a fresh probe for the old password"
    );
}

#[tokio::test]
async fn probe_auth_cache_is_capacity_bounded() {
    use axum::http::StatusCode;
    // Tiny capacity so the bound is observable without a large loop.
    let stub = CountingStub::spawn(StatusCode::OK).await;
    let client = JmapClient::with_session_auth(
        &stub.base,
        std::time::Duration::from_secs(300),
        std::time::Duration::from_secs(30),
        8,
    )
    .unwrap();

    // Probe more distinct credentials than the cache can hold; each is a
    // valid login with its own password (the stub accepts any password).
    for i in 0..40 {
        let pw = SecretString::from(format!("pw-{i}"));
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    }
    // moka evicts lazily; force pending maintenance before counting.
    client.session_auth.run_pending_tasks();
    assert!(
        client.session_auth.entry_count() <= 8,
        "cache must stay within its configured capacity, got {}",
        client.session_auth.entry_count()
    );
}

#[tokio::test]
async fn session_auth_positive_ttl_is_injected_not_hardcoded() {
    use axum::http::StatusCode;
    // A very short injected positive TTL must actually govern the entry, so
    // the client cache cannot silently extend the verifier's configured
    // `GATEWAY_AUTH_CACHE_TTL_SECS` contract.
    let stub = CountingStub::spawn(StatusCode::OK).await;
    let client = JmapClient::with_session_auth(
        &stub.base,
        std::time::Duration::from_millis(80),
        std::time::Duration::from_secs(30),
        10_000,
    )
    .unwrap();
    let pw = SecretString::from("pw");
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    // Within the injected TTL: served from cache.
    assert_eq!(stub.hits(), 1);
    // Past the injected TTL: re-probe (proving 300s was NOT hardcoded).
    tokio::time::sleep(std::time::Duration::from_millis(140)).await;
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    assert_eq!(
        stub.hits(),
        2,
        "the injected positive TTL must govern expiry, not a hardcoded 300s"
    );
}

#[tokio::test]
async fn probe_auth_backend_error_is_never_cached() {
    use axum::http::StatusCode;
    let stub = CountingStub::spawn(StatusCode::SERVICE_UNAVAILABLE).await;
    let client = JmapClient::new(&stub.base).unwrap();
    let pw = SecretString::from("pw");

    assert!(matches!(
        client.probe_auth("u", &pw).await,
        CredentialCheck::BackendError(_)
    ));
    // Recovery must be observed by the very next request: no caching of the
    // outage means the next probe tries again and succeeds.
    stub.status
        .store(StatusCode::OK.as_u16(), std::sync::atomic::Ordering::SeqCst);
    assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
    assert_eq!(
        stub.hits(),
        2,
        "an outage must never be cached; the next probe must hit the backend"
    );
}

#[tokio::test]
async fn check_credentials_classification_matrix() {
    use axum::http::StatusCode;
    let pw = SecretString::from("pw");

    let valid = JmapClient::new(&spawn_auth_stub_server(StatusCode::OK).await).unwrap();
    assert_eq!(
        valid.check_credentials("u", &pw).await,
        CredentialCheck::Valid
    );

    for rejected in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let client = JmapClient::new(&spawn_auth_stub_server(rejected).await).unwrap();
        assert_eq!(
            client.check_credentials("u", &pw).await,
            CredentialCheck::Invalid,
            "{rejected} must classify as Invalid"
        );
    }

    for backend_error in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let client = JmapClient::new(&spawn_auth_stub_server(backend_error).await).unwrap();
        assert!(
            matches!(
                client.check_credentials("u", &pw).await,
                CredentialCheck::BackendError(_)
            ),
            "{backend_error} must classify as BackendError (not cached, no password prompt)"
        );
    }
}

#[tokio::test]
async fn check_credentials_rejects_non_session_2xx_body() {
    use axum::response::Response;
    use axum::routing::get;

    // Any 2xx that is not a JMAP session object (here an HTML 200, as a
    // proxy or login portal might return) must not authenticate anyone.
    let handler = || async {
        Response::builder()
            .status(200)
            .header("content-type", "text/html")
            .body(axum::body::Body::from("<html>sign in</html>"))
            .unwrap()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().route("/session", get(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    assert!(
        matches!(
            client.check_credentials("u", &pw).await,
            CredentialCheck::BackendError(_)
        ),
        "a non-session 2xx body must be a BackendError, not Valid"
    );
}

#[tokio::test]
async fn check_credentials_rejects_empty_204() {
    use axum::response::Response;
    use axum::routing::get;

    let handler = || async {
        Response::builder()
            .status(204)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().route("/session", get(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    assert!(
        matches!(
            client.check_credentials("u", &pw).await,
            CredentialCheck::BackendError(_)
        ),
        "a 204 with no session body must be a BackendError, not Valid"
    );
}

#[tokio::test]
async fn check_credentials_maps_transport_failure_to_backend_error() {
    // Port 1 is never listening: the connection is refused.
    let client = JmapClient::new("http://127.0.0.1:1").unwrap();
    let pw = SecretString::from("pw");
    let check = client.check_credentials("u", &pw).await;
    assert!(
        matches!(check, CredentialCheck::BackendError(_)),
        "transport failure must be BackendError, got {:?}",
        check
    );
}

#[test]
fn public_deserialize_retains_raw_so_to_ics_works() {
    // The public serde path must retain the whole object in `raw`, or a
    // directly deserialized event loses the JSCalendar data `to_ics` needs.
    let event_json = json!({
        "id": "e1",
        "uid": "u-1",
        "title": "Team Sync",
        "start": "2026-01-05T09:00:00",
        "timeZone": "Europe/Berlin",
        "duration": "PT1H",
        "iCalendar": { "convertedProperties": { "duration": { "name": "dtend" } }, "name": "vevent" }
    });
    let event: JmapCalendarEvent = serde_json::from_value(event_json).unwrap();
    assert!(event.raw.is_some(), "raw must be captured on deserialize");
    let ics = event.to_ics().expect("ICS from deserialized event");
    assert!(ics.contains("SUMMARY:Team Sync"), "{ics}");
    assert!(ics.contains("UID:u-1"), "{ics}");
}

/// Spawn a stub JMAP server that serves `/session` and answers every API
/// call (`POST /`) with `api_response`.
async fn spawn_stub_jmap_api_server(api_response: Value) -> String {
    use axum::routing::{get, post};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(session_json(&base))
    }
    async fn api(axum::Extension(response): axum::Extension<Value>) -> axum::Json<Value> {
        axum::Json(response)
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(api_response))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// Like [`spawn_stub_jmap_api_server`] but the session advertises the
/// calendar capability with a primary calendar account, so calls that read
/// `primaryAccounts[urn:ietf:params:jmap:calendars]` (e.g.
/// `query_calendars`) work.
async fn spawn_stub_calendar_jmap_server(api_response: Value) -> String {
    use axum::routing::{get, post};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": { JMAP_CAL_CAPABILITY: "acct-cal" },
            "capabilities": {
                "urn:ietf:params:jmap:core": {},
                JMAP_CAL_CAPABILITY: {}
            }
        }))
    }
    async fn api(axum::Extension(response): axum::Extension<Value>) -> axum::Json<Value> {
        axum::Json(response)
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(api_response))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

#[tokio::test]
async fn query_calendar_events_counts_unparseable_objects() {
    let response = json!({
        "methodResponses": [
            ["CalendarEvent/query", { "ids": ["e1", "e2"], "total": 2, "queryState": "s1" }, "eq0"],
            ["CalendarEvent/get", { "list": [
                { "id": "e1", "uid": "u1", "title": "Good", "start": "2026-01-05T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H", "iCalendar": {"name":"vevent"} },
                { "id": 12345 }
            ] }, "eg0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_calendar_events(QueryCalendarEventsParams {
            account_id: "acct",
            calendar_id: None,
            start: "2026-01-01T00:00:00Z",
            end: "2026-12-31T00:00:00Z",
            position: 0,
            limit: 100,
            username: "u",
            password: &pw,
        })
        .await
        .expect("query result");
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.unparseable, 1, "skip count must reach the caller");
}

#[tokio::test]
async fn resolve_calendar_id_for_href_matches_by_path_suffix() {
    // A user-created calendar folder's CollectionId is the stored CalDAV
    // collection href; Stalwart reports the same collection to JMAP with a
    // path-suffixed `href`. Resolution must map the href to the calendar id
    // (scoping the Sync query) and must NOT resolve an unknown href to an
    // arbitrary calendar.
    let response = json!({
        "methodResponses": [
            ["Calendar/get", { "list": [
                { "id": "cal-default", "name": "Default", "href": "/dav/cal/u%40example.com/default/" },
                { "id": "cal-projects", "name": "Projects", "href": "/dav/cal/u%40example.com/Projects/" }
            ] }, "cg0"]
        ]
    });
    let base = spawn_stub_calendar_jmap_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let hit = client
        .resolve_calendar_id_for_href("u", &pw, "/dav/cal/u%40example.com/Projects/")
        .await
        .expect("query ok");
    assert_eq!(hit.as_deref(), Some("cal-projects"));
    let miss = client
        .resolve_calendar_id_for_href("u", &pw, "/dav/cal/u%40example.com/Ghost/")
        .await
        .expect("query ok");
    assert_eq!(miss, None, "an unknown href must not resolve to a calendar");
}

#[tokio::test]
async fn get_calendar_event_errors_when_conversion_fails() {
    // An event the server returns with no event data at all cannot be
    // converted; the single-event getter must surface that as an error so
    // callers activate their CalDAV fallback, not an empty success.
    let response = json!({
        "methodResponses": [
            ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client.get_calendar_event("acct", "e1", "u", &pw).await;
    assert!(result.is_err(), "unconvertible event must be Err");
}

#[tokio::test]
async fn get_calendar_events_errors_when_conversion_fails() {
    let response = json!({
        "methodResponses": [
            ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let ids = vec!["e1".to_string()];
    let result = client
        .get_calendar_events("acct", &ids, None, "u", &pw)
        .await;
    assert!(result.is_err(), "unconvertible batch event must be Err");
}

#[tokio::test]
async fn get_calendar_event_missing_requires_the_requested_id_in_not_found() {
    // RFC 8620 §5.3: only a `notFound` entry naming THIS id is authoritative.
    // A malformed `notFound` (a string) and one naming another id must stay a
    // retryable read error, never a false "the event is gone" (EWS would turn
    // it into ErrorItemNotFound and the client would drop its local copy).
    for not_found in [json!("e1"), json!(["other"])] {
        let response = json!({
            "methodResponses": [
                ["CalendarEvent/get", { "list": [], "notFound": not_found }, "eg0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .get_calendar_event("acct", "e1", "u", &pw)
            .await
            .expect_err("an unrelated notFound must be a read error");
        assert!(
            err.downcast_ref::<CalendarEventMissing>().is_none(),
            "an unrelated/malformed notFound must not be CalendarEventMissing"
        );
    }
}

#[tokio::test]
async fn get_calendar_event_missing_matches_an_explicit_not_found_entry() {
    let response = json!({
        "methodResponses": [
            ["CalendarEvent/get", { "list": [], "notFound": ["e1"] }, "eg0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .get_calendar_event("acct", "e1", "u", &pw)
        .await
        .expect_err("an explicit notFound entry must be Missing");
    assert!(
        err.downcast_ref::<CalendarEventMissing>().is_some(),
        "got {err}"
    );
}

#[tokio::test]
async fn get_calendar_event_reconstructs_ics_from_stalwart_object() {
    // End-to-end over the wire: Stalwart's object form must produce ICS.
    let response = json!({
        "methodResponses": [
            ["CalendarEvent/get", { "list": [ {
                "id": "e1",
                "uid": "u-1",
                "title": "Team Sync",
                "start": "2026-01-05T09:00:00",
                "timeZone": "Etc/UTC",
                "duration": "PT1H",
                "iCalendar": { "convertedProperties": { "duration": { "name": "dtend" } }, "name": "vevent" }
            } ] }, "eg0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let (ics, id, _etag) = client
        .get_calendar_event("acct", "e1", "u", &pw)
        .await
        .expect("ICS reconstructed");
    assert_eq!(id, "e1");
    assert!(ics.contains("SUMMARY:Team Sync"), "{ics}");
    assert!(ics.contains("BEGIN:VEVENT"), "{ics}");
}

/// Spawn a stub JMAP server that returns `responses[i]` for the i-th
/// `POST /` call and records every request body, so a test can assert the
/// exact sequence of `CalendarEvent/set` calls the write path made.
type RecordingState = (
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
);

async fn spawn_recording_stub(
    responses: Vec<Value>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::routing::{get, post};
    use std::sync::{Arc, Mutex};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(session_json(&base))
    }
    async fn api(
        axum::Extension(state): axum::Extension<RecordingState>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        let (responses, recorded) = &state;
        let idx = {
            let mut rec = recorded.lock().unwrap();
            let i = rec.len();
            rec.push(body);
            i
        };
        let responses = responses.lock().unwrap();
        axum::Json(
            responses
                .get(idx)
                .or_else(|| responses.last())
                .cloned()
                .unwrap_or_else(|| json!({ "methodResponses": [] })),
        )
    }

    let responses = Arc::new(Mutex::new(responses));
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension((responses, recorded.clone())))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, recorded)
}

fn ics_with_description() -> String {
    "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VEVENT\r\nUID:u1\r\n\
         DTSTAMP:20260301T000000Z\r\nDTSTART:20260401T090000Z\r\nDTEND:20260401T100000Z\r\n\
         SUMMARY:Kept\r\nDESCRIPTION:body\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        .to_string()
}

/// RFC 8621 §8.1: an OMITTED property is left UNCHANGED. The caller passes
/// the COMPLETE desired state, so an absent optional field must travel as
/// an explicit null — dropping the key (the previous behaviour) kept a
/// stale reply or schedule alive after the client cleared it. `subject` is
/// the exception: no EAS/EWS front door can express it, so an absent
/// subject is omitted (unchanged) and a supplied one is written.
#[tokio::test]
async fn set_vacation_response_clears_omitted_fields_with_explicit_null() {
    let ok = json!({ "methodResponses": [
        ["VacationResponse/set", { "accountId": "acct", "updated": { "singleton": null } }, "s0"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![ok.clone(), ok]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let vr = VacationResponse {
        is_enabled: false,
        from_date: None,
        to_date: None,
        subject: None,
        text_body: None,
        html_body: None,
    };
    client
        .set_vacation_response("acct", &vr, "u", &pw)
        .await
        .expect("set");
    let rec = recorded.lock().unwrap().clone();
    assert_eq!(rec[0]["methodCalls"][0][0], json!("VacationResponse/set"));
    let args = &rec[0]["methodCalls"][0][1]["update"]["singleton"];
    for key in ["fromDate", "toDate", "textBody", "htmlBody"] {
        assert!(
            args.get(key).is_some_and(serde_json::Value::is_null),
            "{key} must be an explicit null to clear it: {args}"
        );
    }
    assert!(
        args.get("subject").is_none(),
        "an absent subject must stay omitted so a custom one survives: {args}"
    );
    assert_eq!(args["isEnabled"], json!(false));

    // A subject the caller DOES supply replaces the stored one.
    let with_subject = VacationResponse {
        subject: Some("Out of office".to_string()),
        ..vr
    };
    client
        .set_vacation_response("acct", &with_subject, "u", &pw)
        .await
        .expect("set");
    let rec = recorded.lock().unwrap().clone();
    assert_eq!(
        rec[1]["methodCalls"][0][1]["update"]["singleton"]["subject"],
        json!("Out of office")
    );
}

/// A method-level `error` response (`["error", {...}, "s0"]`) carries NO
/// `updated`/`notUpdated` payload, and a bare `VacationResponse/set` with
/// neither is not proof of success: both must be reported as failures so
/// the OOF manager never claims the settings were saved.
#[tokio::test]
async fn set_vacation_response_rejects_method_error_and_unacknowledged_success() {
    let vr = VacationResponse {
        is_enabled: true,
        from_date: None,
        to_date: None,
        subject: None,
        text_body: Some("away".into()),
        html_body: None,
    };
    let pw = SecretString::from("pw");

    let method_error = json!({ "methodResponses": [
        ["error", { "type": "serverFail", "description": "boom" }, "s0"]
    ]});
    let (base, _) = spawn_recording_stub(vec![method_error]).await;
    let client = JmapClient::new(&base).unwrap();
    assert!(
        client
            .set_vacation_response("acct", &vr, "u", &pw)
            .await
            .is_err(),
        "a method-level error must fail the set"
    );

    let unacknowledged = json!({ "methodResponses": [
        ["VacationResponse/set", { "accountId": "acct" }, "s0"]
    ]});
    let (base, _) = spawn_recording_stub(vec![unacknowledged]).await;
    let client = JmapClient::new(&base).unwrap();
    assert!(
        client
            .set_vacation_response("acct", &vr, "u", &pw)
            .await
            .is_err(),
        "a set that acknowledges no singleton update must fail"
    );
}

/// Spawn a stub JMAP server whose session advertises a contacts account and
/// whose only method response is the given `ContactCard/get` payload.
async fn spawn_contacts_card_get_stub(payload: Value) -> String {
    use axum::routing::{get, post};
    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
            "capabilities": { crate::jmap::JMAP_CONTACTS_CAPABILITY: {} }
        }))
    }
    async fn api(axum::Extension(payload): axum::Extension<Value>) -> axum::Json<Value> {
        axum::Json(json!({
            "methodResponses": [["ContactCard/get", payload, "cg0"]],
            "sessionState": "s"
        }))
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(payload))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// `get_contact_card` must prove what happened to the REQUESTED id: an
/// explicit `notFound` is an authoritative absence, the requested card is a
/// hit, but a `list` holding only a DIFFERENT card (or no `list` at all) is
/// indeterminate and must be an error — never a silent wrong-card answer
/// that a create verifier would read as "the created card vanished".
#[tokio::test]
async fn get_contact_card_requires_the_requested_card_or_explicit_notfound() {
    let pw = SecretString::from("pw");

    let base = spawn_contacts_card_get_stub(json!({
        "accountId": "acct", "list": [], "notFound": ["c1"]
    }))
    .await;
    let client = JmapClient::new(&base).unwrap();
    assert!(
        client
            .get_contact_card("u", &pw, "c1")
            .await
            .unwrap()
            .is_none(),
        "an explicit notFound is an authoritative absence"
    );

    let base = spawn_contacts_card_get_stub(json!({
        "accountId": "acct", "list": [{"id": "c2"}], "notFound": []
    }))
    .await;
    let client = JmapClient::new(&base).unwrap();
    assert!(
        client.get_contact_card("u", &pw, "c1").await.is_err(),
        "a list with only a different card is indeterminate"
    );

    let base = spawn_contacts_card_get_stub(json!({ "accountId": "acct", "notFound": [] })).await;
    let client = JmapClient::new(&base).unwrap();
    assert!(
        client.get_contact_card("u", &pw, "c1").await.is_err(),
        "a response without a list does not establish absence"
    );

    let base = spawn_contacts_card_get_stub(json!({
        "accountId": "acct",
        "list": [{"id": "c2"}, {"id": "c1", "fullName": "X"}],
        "notFound": []
    }))
    .await;
    let client = JmapClient::new(&base).unwrap();
    let got = client
        .get_contact_card("u", &pw, "c1")
        .await
        .unwrap()
        .expect("the requested card is present");
    assert_eq!(got["fullName"], json!("X"));
}

/// A value the caller DOES provide must survive as-is, and only the absent
/// optional fields become nulls.
#[tokio::test]
async fn set_vacation_response_keeps_provided_values() {
    let ok = json!({ "methodResponses": [
        ["VacationResponse/set", { "accountId": "acct", "updated": { "singleton": null } }, "s0"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![ok]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let vr = VacationResponse {
        is_enabled: true,
        from_date: Some("2026-01-01T00:00:00Z".to_string()),
        to_date: Some("2026-01-05T00:00:00Z".to_string()),
        subject: None,
        text_body: Some("away".to_string()),
        html_body: None,
    };
    client
        .set_vacation_response("acct", &vr, "u", &pw)
        .await
        .expect("set");
    let rec = recorded.lock().unwrap().clone();
    let args = &rec[0]["methodCalls"][0][1]["update"]["singleton"];
    assert_eq!(args["isEnabled"], json!(true));
    assert_eq!(args["fromDate"], json!("2026-01-01T00:00:00Z"));
    assert_eq!(args["toDate"], json!("2026-01-05T00:00:00Z"));
    assert_eq!(args["textBody"], json!("away"));
    // An OOF edit cannot express a subject, so it must be OMITTED (leave
    // any custom subject unchanged), not nulled.
    assert!(
        args.get("subject").is_none(),
        "subject must be omitted to preserve a custom one: {args}"
    );
    assert!(args.get("htmlBody").is_some_and(serde_json::Value::is_null));
}

/// A create whose read-back is missing AND whose orphan cannot be removed
/// is an UNKNOWN outcome: the event may exist, so the caller must refuse
/// the CalDAV fallback (a second create would duplicate it) rather than
/// treat the failure as "not committed".
#[tokio::test]
async fn set_calendar_event_unverifiable_and_unremovable_is_ambiguous() {
    let set_without_read_back = json!({ "methodResponses": [
        ["CalendarEvent/set", { "created": { "e0": { "id": "e1" } } }, "es0"]
    ]});
    let destroy_fails = json!({ "methodResponses": [
        ["error", { "type": "serverFail" }, "es1"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![set_without_read_back, destroy_fails]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .set_calendar_event(SetCalendarEventParams {
            account_id: "acct",
            calendar_id: Some("cal"),
            event_id: None,
            ics: &ics_with_description(),
            username: "u",
            password: &pw,
        })
        .await
        .expect_err("an unremovable orphan must not read as 'not committed'");
    assert!(err.may_be_committed(), "{err:?}");
    assert!(!err.is_payload_discarded(), "{err:?}");
    // The compensation WAS attempted (a second CalendarEvent/set).
    assert_eq!(recorded.lock().unwrap().len(), 2);
}

/// A read-back whose title is empty proves the backend discarded the
/// payload: the error must be `PayloadDiscarded` and the orphaned create
/// must be destroyed (a second `CalendarEvent/set` carrying `destroy`).
#[tokio::test]
async fn set_calendar_event_create_discarded_payload_disables_and_destroys() {
    let set_and_get = json!({ "methodResponses": [
        ["CalendarEvent/set", { "created": { "e0": { "id": "e1" } } }, "es0"],
        ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
    ]});
    let destroy = json!({ "methodResponses": [
        ["CalendarEvent/set", { "destroyed": ["e1"] }, "es1"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![set_and_get, destroy]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .set_calendar_event(SetCalendarEventParams {
            account_id: "acct",
            calendar_id: Some("cal"),
            event_id: None,
            ics: &ics_with_description(),
            username: "u",
            password: &pw,
        })
        .await
        .unwrap_err();
    assert!(err.is_payload_discarded(), "{err:?}");
    let rec = recorded.lock().unwrap();
    assert_eq!(rec.len(), 2, "discarded create must issue a cleanup call");
    assert!(
        rec[1].to_string().contains("destroy"),
        "cleanup must destroy the orphan: {}",
        rec[1]
    );
}

/// A read-back that keeps the title but drops the description is a content
/// MISMATCH, not a discarded payload: the error must NOT be
/// `PayloadDiscarded` (so JMAP writes stay enabled), but the orphaned
/// create must still be destroyed so the CalDAV fallback cannot duplicate
/// it.
#[tokio::test]
async fn set_calendar_event_create_mismatch_is_not_payload_discarded() {
    let set_and_get = json!({ "methodResponses": [
        ["CalendarEvent/set", { "created": { "e0": { "id": "e1" } } }, "es0"],
        ["CalendarEvent/get", { "list": [ {
            "id": "e1",
            "uid": "u1",
            "title": "Kept",
            "start": "2026-04-01T09:00:00",
            "timeZone": "Etc/UTC",
            "duration": "PT1H"
        } ] }, "eg0"]
    ]});
    let destroy = json!({ "methodResponses": [
        ["CalendarEvent/set", { "destroyed": ["e1"] }, "es1"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![set_and_get, destroy]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .set_calendar_event(SetCalendarEventParams {
            account_id: "acct",
            calendar_id: Some("cal"),
            event_id: None,
            ics: &ics_with_description(),
            username: "u",
            password: &pw,
        })
        .await
        .unwrap_err();
    assert!(
        !err.is_payload_discarded(),
        "a content mismatch must not disable the JMAP write path: {err:?}"
    );
    let rec = recorded.lock().unwrap();
    assert_eq!(
        rec.len(),
        2,
        "a mismatch must still destroy the orphan to avoid a duplicate"
    );
    assert!(rec[1].to_string().contains("destroy"), "{}", rec[1]);
}

/// The same distinction on the update path: an empty read-back is
/// `PayloadDiscarded`, a partial read-back is not.
#[tokio::test]
async fn set_calendar_event_update_classifies_discard_vs_mismatch() {
    let discarded = json!({ "methodResponses": [
        ["CalendarEvent/set", { "updated": { "e1": {} } }, "es0"],
        ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![discarded]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .set_calendar_event(SetCalendarEventParams {
            account_id: "acct",
            calendar_id: None,
            event_id: Some("e1"),
            ics: &ics_with_description(),
            username: "u",
            password: &pw,
        })
        .await
        .unwrap_err();
    assert!(err.is_payload_discarded(), "{err:?}");

    let partial = json!({ "methodResponses": [
        ["CalendarEvent/set", { "updated": { "e1": {} } }, "es0"],
        ["CalendarEvent/get", { "list": [ {
            "id": "e1", "uid": "u1", "title": "Kept",
            "start": "2026-04-01T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H"
        } ] }, "eg0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![partial]).await;
    let client = JmapClient::new(&base).unwrap();
    let err = client
        .set_calendar_event(SetCalendarEventParams {
            account_id: "acct",
            calendar_id: None,
            event_id: Some("e1"),
            ics: &ics_with_description(),
            username: "u",
            password: &pw,
        })
        .await
        .unwrap_err();
    assert!(!err.is_payload_discarded(), "{err:?}");
}

/// A JMAP method-level `error` response to CalendarEvent/set (RFC 8620
/// §3.3) must be rejected, not treated as a successful destroy — the
/// caller (EWS DeleteItem) relies on the Err to fall back to CalDAV.
#[tokio::test]
async fn destroy_calendar_events_rejects_method_error() {
    let resp = json!({ "methodResponses": [
        ["error", { "type": "forbidden", "description": "denied" }, "es0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![resp]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .destroy_calendar_events("acct", &["e1".to_string()], "u", &pw)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("method error"), "{err:?}");
}

/// A `CalendarEvent/set` response whose `destroyed` array omits the
/// requested id (silently did nothing) must also fail — only a fully
/// confirmed destroy is success.
#[tokio::test]
async fn destroy_calendar_events_rejects_missing_destroyed() {
    let empty = json!({ "methodResponses": [
        ["CalendarEvent/set", { "destroyed": [] }, "es0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![empty]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .destroy_calendar_events("acct", &["e1".to_string()], "u", &pw)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("absent from `destroyed`"),
        "{err:?}"
    );
}

/// A response with no `CalendarEvent/set` method answer at all is an
/// error, not success.
#[tokio::test]
async fn destroy_calendar_events_rejects_no_method_response() {
    let resp = json!({ "methodResponses": [
        ["CalendarEvent/query", { "ids": [] }, "q0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![resp]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .destroy_calendar_events("acct", &["e1".to_string()], "u", &pw)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no method response"), "{err:?}");
}

/// A `CalendarEvent/set` response that confirms every requested id in
/// `destroyed` is the one success shape.
#[tokio::test]
async fn destroy_calendar_events_succeeds_only_when_confirmed() {
    let resp = json!({ "methodResponses": [
        ["CalendarEvent/set", { "destroyed": ["e1", "e2"] }, "es0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![resp]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    client
        .destroy_calendar_events("acct", &["e1".to_string(), "e2".to_string()], "u", &pw)
        .await
        .unwrap();
}

#[test]
fn chunk_ids_splits_into_conforming_batches() {
    let ids: Vec<String> = (0..5).map(|i| format!("id{i}")).collect();
    let chunks = chunk_ids(&ids, 2);
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0], &ids[0..2]);
    assert_eq!(chunks[1], &ids[2..4]);
    assert_eq!(chunks[2], &ids[4..5]);
}

#[test]
fn chunk_ids_exact_multiple_has_no_empty_tail() {
    let ids: Vec<String> = (0..4).map(|i| format!("id{i}")).collect();
    let chunks = chunk_ids(&ids, 2);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].len(), 2);
    assert_eq!(chunks[1].len(), 2);
}

#[test]
fn chunk_ids_cap_at_or_above_len_is_one_chunk() {
    let ids: Vec<String> = (0..3).map(|i| format!("id{i}")).collect();
    assert_eq!(chunk_ids(&ids, 3).len(), 1);
    assert_eq!(chunk_ids(&ids, 500).len(), 1);
    // An empty id list yields no chunk at all (callers short-circuit, but
    // the helper must not fabricate a request for zero ids).
    assert!(chunk_ids(&[], 500).is_empty());
}

#[test]
fn chunk_ids_zero_cap_is_clamped_to_one() {
    // A server advertising `0` must not make the helper spin: clamp to 1.
    let ids: Vec<String> = (0..3).map(|i| format!("id{i}")).collect();
    let chunks = chunk_ids(&ids, 0);
    assert_eq!(chunks.len(), 3);
    assert!(chunks.iter().all(|c| c.len() == 1));
}

#[test]
fn session_max_objects_in_get_reads_advertised_cap() {
    let mut session: JmapSession =
        serde_json::from_value(session_json("http://x")).expect("session");
    assert_eq!(
        session_max_objects_in_get(&session),
        DEFAULT_MAX_OBJECTS_IN_GET,
        "absent core capability falls back to the default"
    );
    session.capabilities.insert(
        JMAP_CORE_CAPABILITY.to_string(),
        json!({ "maxObjectsInGet": 250 }),
    );
    assert_eq!(session_max_objects_in_get(&session), 250);
    session.capabilities.insert(
        JMAP_CORE_CAPABILITY.to_string(),
        json!({ "maxObjectsInGet": 0 }),
    );
    assert_eq!(
        session_max_objects_in_get(&session),
        1,
        "an advertised zero is treated as one"
    );
    session.capabilities.insert(
        JMAP_CORE_CAPABILITY.to_string(),
        json!({ "maxSizeRequest": 1000 }),
    );
    assert_eq!(
        session_max_objects_in_get(&session),
        DEFAULT_MAX_OBJECTS_IN_GET,
        "a core capability without the value falls back to the default"
    );
}

/// State shared with the capped stub server: the session base URL, the
/// advertised `maxObjectsInGet`, the recorded request bodies, and any ids
/// whose containing chunk must be answered with a method-level error.
#[derive(Clone)]
struct CappedStubState {
    base: String,
    max: usize,
    recorded: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    error_ids: Vec<String>,
}

/// Stub JMAP server that enforces `maxObjectsInGet` on the explicit-`ids`
/// `.../get` methods exactly as Stalwart does: an over-cap id array is
/// answered with the RFC 8620 §3.6.2 `requestTooLarge` error and no data.
/// A client that does not chunk therefore cannot retrieve the objects.
/// Records every request body so the test can assert batch sizes.
async fn spawn_capped_get_stub(
    max_objects_in_get: usize,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    spawn_capped_get_stub_with_errors(max_objects_in_get, Vec::new()).await
}

/// As [`spawn_capped_get_stub`], but any request whose `ids` array contains
/// one of `error_ids` is answered with a method-level `serverFail` error
/// (RFC 8620 §3.6.2) instead of a `list`. Used to prove that a *later*
/// chunk failing after earlier chunks succeeded surfaces as `Err`.
async fn spawn_capped_get_stub_with_errors(
    max_objects_in_get: usize,
    error_ids: Vec<String>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::routing::{get, post};
    use std::sync::{Arc, Mutex};

    async fn session(
        axum::Extension(state): axum::Extension<CappedStubState>,
    ) -> axum::Json<Value> {
        let mut s = session_json(&state.base);
        s["capabilities"] = json!({
            JMAP_CORE_CAPABILITY: { "maxObjectsInGet": state.max },
        });
        axum::Json(s)
    }
    async fn api(
        axum::Extension(state): axum::Extension<CappedStubState>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        let max = state.max;
        state.recorded.lock().unwrap().push(body.clone());
        let calls = body
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
            let ids: Vec<&str> = args
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            if ids.iter().any(|i| state.error_ids.iter().any(|e| e == i)) {
                responses.push(json!([
                    "error",
                    { "type": "serverFail", "description": "injected failure" },
                    id
                ]));
                continue;
            }
            if ids.len() > max {
                responses.push(json!([
                    "error",
                    { "type": "requestTooLarge", "description": "too many ids" },
                    id
                ]));
                continue;
            }
            let list: Vec<Value> = ids
                .iter()
                .map(|id| match name {
                    "CalendarEvent/get" => json!({
                        "id": id,
                        "uid": format!("uid-{id}"),
                        "title": "Event",
                        "start": "2026-01-05T09:00:00",
                        "timeZone": "Etc/UTC",
                        "duration": "PT1H",
                        "iCalendar": { "name": "vevent" }
                    }),
                    _ => json!({ "id": id, "mailboxIds": { "inbox": true } }),
                })
                .collect();
            if name == "Email/set" {
                let updated: serde_json::Map<String, Value> = args
                    .get("update")
                    .and_then(|v| v.as_object())
                    .map(|o| o.keys().map(|k| (k.clone(), Value::Null)).collect())
                    .unwrap_or_default();
                responses.push(json!([name, { "accountId": "acct", "updated": updated }, id]));
            } else {
                responses.push(json!([
                    name,
                    { "accountId": "acct", "state": "s", "list": list, "notFound": [] },
                    id
                ]));
            }
        }
        axum::Json(json!({ "methodResponses": responses }))
    }

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(CappedStubState {
            base: base.clone(),
            max: max_objects_in_get,
            recorded: recorded.clone(),
            error_ids,
        }))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, recorded)
}

/// Every `ids` array in a recorded request for `method` must respect the
/// cap, and the number of such requests must equal `expected_requests`.
fn assert_ids_batches(
    recorded: &[Value],
    method: &str,
    cap: usize,
    expected_requests: usize,
) -> usize {
    let mut seen = 0;
    for body in recorded {
        let calls = body
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        for call in calls {
            if call.get(0).and_then(|v| v.as_str()) != Some(method) {
                continue;
            }
            let n = call
                .get(1)
                .and_then(|a| a.get("ids"))
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            assert!(
                n <= cap,
                "request for {method} sent {n} ids, over the {cap} cap"
            );
            seen += 1;
        }
    }
    assert_eq!(
        seen, expected_requests,
        "{method} must be issued once per conforming batch"
    );
    seen
}

#[tokio::test]
async fn get_emails_chunks_over_max_objects_in_get() {
    // Cap of 2 with 5 ids: an unchunked request would be rejected whole.
    let (base, recorded) = spawn_capped_get_stub(2).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    let emails = client
        .get_emails("acct", &ids, None, "u", &pw, false)
        .await
        .expect("chunked get must succeed");
    assert_eq!(emails.len(), 5, "every id must be delivered");
    let rec = recorded.lock().unwrap().clone();
    assert_ids_batches(&rec, "Email/get", 2, 3);
}

#[tokio::test]
async fn get_emails_single_request_when_under_cap() {
    let (base, recorded) = spawn_capped_get_stub(500).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    let emails = client
        .get_emails("acct", &ids, None, "u", &pw, false)
        .await
        .expect("under-cap get must succeed");
    assert_eq!(emails.len(), 5);
    let rec = recorded.lock().unwrap().clone();
    assert_ids_batches(&rec, "Email/get", 500, 1);
}

#[tokio::test]
async fn get_emails_empty_ids_makes_no_request() {
    let (base, recorded) = spawn_capped_get_stub(2).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let emails = client
        .get_emails("acct", &[], None, "u", &pw, false)
        .await
        .expect("empty id list is a no-op");
    assert!(emails.is_empty());
    assert!(
        recorded.lock().unwrap().is_empty(),
        "an empty id list must not issue a JMAP request"
    );
}

#[tokio::test]
async fn get_calendar_events_chunks_over_max_objects_in_get() {
    let (base, recorded) = spawn_capped_get_stub(2).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let ids: Vec<String> = (0..5).map(|i| format!("e{i}")).collect();
    let map = client
        .get_calendar_events("acct", &ids, None, "u", &pw)
        .await
        .expect("chunked calendar get must succeed");
    assert_eq!(map.len(), 5, "every event must be delivered");
    for id in &ids {
        assert!(map.contains_key(id), "missing event {id}");
    }
    let rec = recorded.lock().unwrap().clone();
    assert_ids_batches(&rec, "CalendarEvent/get", 2, 3);
}

#[tokio::test]
async fn get_calendar_events_errors_on_method_error_chunk() {
    // A chunk answered with a method-level error must fail the whole call,
    // not silently drop those events into an incomplete `Ok` map (which
    // would make the EWS/sync callers skip events instead of falling back
    // to CalDAV). Cap 2 with 5 ids → 3 chunks; the 3rd chunk carries `e4`.
    let (base, _recorded) = spawn_capped_get_stub_with_errors(2, vec!["e4".to_string()]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let ids: Vec<String> = (0..5).map(|i| format!("e{i}")).collect();
    let result = client
        .get_calendar_events("acct", &ids, None, "u", &pw)
        .await;
    assert!(
        result.is_err(),
        "a method-level error on any chunk must surface as Err"
    );
}

#[tokio::test]
async fn get_emails_errors_on_method_error_chunk() {
    // The push monitor relies on this: a later failing chunk must be an
    // error (so it does not advance the change state), never an empty Ok.
    let (base, _recorded) = spawn_capped_get_stub_with_errors(2, vec!["m4".to_string()]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    let result = client.get_emails("acct", &ids, None, "u", &pw, false).await;
    assert!(
        result.is_err(),
        "a method-level error on any chunk must surface as Err"
    );
}

#[tokio::test]
async fn move_emails_chunks_over_max_objects_in_get() {
    // move_emails reads current mailboxIds with an explicit id list, so it
    // is subject to the same cap as any other Email/get.
    let (base, recorded) = spawn_capped_get_stub(2).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    let moved = client
        .move_emails("acct", &ids, "archive", "u", &pw)
        .await
        .expect("chunked move must succeed");
    assert_eq!(moved, 5, "every email must be moved");
    let rec = recorded.lock().unwrap().clone();
    assert_ids_batches(&rec, "Email/get", 2, 3);
}

/// `calendar_event_etag` is content-addressed: identical content yields the
/// same token regardless of key order, a content change yields a new one,
/// and a server-provided `@etag` wins over the hash (finding #6).
#[test]
fn calendar_event_etag_is_stable_and_content_addressed() {
    let a = json!({ "title": "X", "start": "2026-01-05T09:00:00", "duration": "PT1H" });
    // Same content, different key insertion order: serde_json::Value::Object
    // is BTreeMap-backed, so the canonical form (and thus the hash) matches.
    let b = json!({ "duration": "PT1H", "start": "2026-01-05T09:00:00", "title": "X" });
    let ea = calendar_event_etag(&a, None);
    assert_eq!(ea, calendar_event_etag(&b, None), "order-insensitive");
    assert_eq!(ea.len(), 32, "first 16 bytes as hex");

    let changed = json!({ "title": "Y", "start": "2026-01-05T09:00:00", "duration": "PT1H" });
    assert_ne!(ea, calendar_event_etag(&changed, None), "content change");

    // A server-provided etag wins, with surrounding quotes trimmed.
    assert_eq!(calendar_event_etag(&a, Some("\"abc\"")), "abc");
    // An empty/whitespace server etag falls back to the hash.
    assert_eq!(calendar_event_etag(&a, Some("  ")), ea);
}

/// Draining `CalendarEvent/changes` follows `hasMoreChanges` until the
/// final page and returns the FINAL `newState` (finding #5). Storing an
/// intermediate state would make the next delta skip the undrained pages.
#[tokio::test]
async fn accumulate_calendar_changes_drains_has_more_changes() {
    let page1 = json!({ "methodResponses": [
        ["CalendarEvent/changes", {
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": true,
            "created": ["a", "b"], "updated": [], "destroyed": []
        }, "cc0"]
    ]});
    let page2 = json!({ "methodResponses": [
        ["CalendarEvent/changes", {
            "accountId": "acct", "oldState": "s1", "newState": "s2",
            "hasMoreChanges": false,
            "created": ["c"], "updated": ["d"], "destroyed": ["e"]
        }, "cc0"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![page1, page2]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let changes = client
        .accumulate_calendar_changes("acct", "s0", "u", &pw)
        .await
        .expect("drain must succeed");
    assert_eq!(changes.created, vec!["a", "b", "c"]);
    assert_eq!(changes.updated, vec!["d"]);
    assert_eq!(changes.destroyed, vec!["e"]);
    assert_eq!(
        changes.new_state, "s2",
        "final state, never an intermediate"
    );
    assert!(!changes.has_more_changes);
    let rec = recorded.lock().unwrap().clone();
    assert_eq!(rec.len(), 2, "both pages drained");
    assert!(
        rec[0].to_string().contains("\"maxChanges\":500"),
        "pages are bounded by maxChanges: {}",
        rec[0]
    );
}

/// An id created on one page and destroyed on a later one nets to a
/// deletion, and duplicate ids collapse to a single occurrence.
#[tokio::test]
async fn accumulate_calendar_changes_destroyed_wins_and_dedupes() {
    let page1 = json!({ "methodResponses": [
        ["CalendarEvent/changes", {
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": true,
            "created": ["a", "a", "b"], "updated": [], "destroyed": []
        }, "cc0"]
    ]});
    let page2 = json!({ "methodResponses": [
        ["CalendarEvent/changes", {
            "accountId": "acct", "oldState": "s1", "newState": "s2",
            "hasMoreChanges": false,
            "created": [], "updated": ["b"], "destroyed": ["b"]
        }, "cc0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![page1, page2]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let changes = client
        .accumulate_calendar_changes("acct", "s0", "u", &pw)
        .await
        .expect("drain must succeed");
    // `a` was created twice → one occurrence. `b` was created then updated
    // then destroyed → it is a deletion only.
    assert_eq!(changes.created, vec!["a"]);
    assert!(changes.updated.is_empty(), "b is a deletion, not an update");
    assert_eq!(changes.destroyed, vec!["b"]);
    assert_eq!(changes.new_state, "s2");
}

/// A `cannotCalculateChanges` method error surfaces as a typed error so the
/// sync path can re-prime from a full query instead of falling back to
/// CalDAV (finding #7).
#[tokio::test]
async fn accumulate_calendar_changes_surfaces_cannot_calculate_changes() {
    let err_page = json!({ "methodResponses": [
        ["error", { "type": "cannotCalculateChanges", "description": "too old" }, "cc0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![err_page]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .accumulate_calendar_changes("acct", "stale", "u", &pw)
        .await
        .expect_err("cannotCalculateChanges must surface as Err");
    assert!(
        err.downcast_ref::<CannotCalculateChanges>().is_some(),
        "must be typed CannotCalculateChanges: {err:?}"
    );
}

/// A `CalendarEvent/changes` response with no `newState` is unusable: the
/// token the caller would store is empty, so it is treated as
/// `cannotCalculateChanges` to force a re-prime rather than persisting a
/// token that skips changes (finding #7).
#[tokio::test]
async fn accumulate_calendar_changes_missing_new_state_is_cannot_calculate() {
    let no_state = json!({ "methodResponses": [
        ["CalendarEvent/changes", {
            "accountId": "acct", "oldState": "s0",
            "created": ["a"], "updated": [], "destroyed": []
        }, "cc0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![no_state]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .accumulate_calendar_changes("acct", "s0", "u", &pw)
        .await
        .expect_err("missing newState must surface as Err");
    assert!(
        err.downcast_ref::<CannotCalculateChanges>().is_some(),
        "must be typed CannotCalculateChanges: {err:?}"
    );
}

/// A Stalwart `Email/queryChanges` method error is a SEPARATE `error`
/// response (RFC 8620 §3.6.2), not a field on the method's own response.
/// An unresumable `sinceQueryState` comes back as `invalidArguments`; it
/// must downcast to `CannotCalculateChanges` so the EAS/EWS delta re-primes
/// from a full snapshot instead of freezing the feed.
#[tokio::test]
async fn query_email_changes_invalid_arguments_surfaces_cannot_calculate() {
    let err_page = json!({ "methodResponses": [
        ["error", { "type": "invalidArguments", "description": "invalid JMAP State" }, "qc0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![err_page]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .query_email_changes("acct", "mbx", "stale", "u", &pw, None)
        .await
        .expect_err("invalidArguments must surface as Err");
    assert!(
        err.downcast_ref::<CannotCalculateChanges>().is_some(),
        "must be typed CannotCalculateChanges: {err:?}"
    );
}

/// A `cannotCalculateChanges` method error maps the same way.
#[tokio::test]
async fn query_email_changes_cannot_calculate_surfaces_typed_error() {
    let err_page = json!({ "methodResponses": [
        ["error", { "type": "cannotCalculateChanges", "description": "too old" }, "qc0"]
    ]});
    let (base, _rec) = spawn_recording_stub(vec![err_page]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .query_email_changes("acct", "mbx", "stale", "u", &pw, None)
        .await
        .expect_err("cannotCalculateChanges must surface as Err");
    assert!(
        err.downcast_ref::<CannotCalculateChanges>().is_some(),
        "must be typed CannotCalculateChanges: {err:?}"
    );
}

/// A successful mailbox-scoped page: `added` → created, `removed` →
/// destroyed, and the wire call carries the `inMailbox` filter and the
/// caller's `maxChanges`.
#[tokio::test]
async fn query_email_changes_scopes_to_mailbox_and_classifies() {
    let page = json!({ "methodResponses": [
        ["Email/queryChanges", {
            "accountId": "acct", "oldQueryState": "s0", "newQueryState": "s1",
            "added": [{"id": "m1", "index": 0}], "removed": ["m2"]
        }, "qc0"]
    ]});
    let (base, rec) = spawn_recording_stub(vec![page]).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_email_changes("acct", "mbx-inbox", "s0", "u", &pw, Some(25))
        .await
        .expect("queryChanges must succeed");
    assert_eq!(result.created, vec!["m1"]);
    assert_eq!(result.destroyed, vec!["m2"]);
    assert_eq!(result.new_state, "s1");
    let sent = rec.lock().unwrap();
    let args = &sent[0]["methodCalls"][0][1];
    assert_eq!(args["filter"]["inMailbox"], "mbx-inbox");
    assert_eq!(args["sinceQueryState"], "s0");
    assert_eq!(args["maxChanges"], 25);
}

/// The initial prime captures the `CalendarEvent/get` data-type `state` —
/// the token `CalendarEvent/changes` accepts — rather than the query's
/// `queryState` (finding #7).
#[tokio::test]
async fn query_calendar_events_captures_get_state() {
    let response = json!({
        "methodResponses": [
            ["CalendarEvent/query", { "ids": ["e1"], "total": 1, "queryState": "query-7" }, "eq0"],
            ["CalendarEvent/get", { "state": "get-9", "list": [
                { "id": "e1", "uid": "u1", "title": "Good", "start": "2026-01-05T09:00:00",
                  "timeZone": "Etc/UTC", "duration": "PT1H", "iCalendar": {"name":"vevent"} }
            ] }, "eg0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_calendar_events(QueryCalendarEventsParams {
            account_id: "acct",
            calendar_id: None,
            start: "2026-01-01T00:00:00Z",
            end: "2027-01-01T00:00:00Z",
            position: 0,
            limit: 100,
            username: "u",
            password: &pw,
        })
        .await
        .expect("query must succeed");
    assert_eq!(result.state, "get-9", "the data-type state, not queryState");
    assert_eq!(result.query_state, "query-7");
}

/// A query that returned ids whose messages ALL vanished before the
/// back-referenced `Email/get` (an empty `list`) is NOT an empty mailbox:
/// returning an empty success would let an initial sync store the
/// pre-removal query state as the delta base and permanently skip the
/// undelivered tail behind it. The call must FAIL so the caller retries.
#[tokio::test]
async fn query_emails_fails_when_query_ids_vanish_before_get() {
    let response = json!({
        "methodResponses": [
            ["Email/query", { "ids": ["m1", "m2"], "total": 3, "queryState": "q-1", "position": 0 }, "q0"],
            ["Email/get", { "state": "s1", "list": [] }, "g0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .query_emails(QueryEmailsParams {
            account_id: "a",
            filter: Some(json!({"inMailbox": "mbx-inbox"})),
            sort: None,
            position: 0,
            limit: 100,
            anchor: None,
            anchor_offset: 0,
            username: "u",
            password: &pw,
        })
        .await
        .expect_err("a query whose ids all vanished before Email/get must fail, not answer empty");
    assert!(
        err.to_string().contains("did not account for queried id"),
        "{err}"
    );
}

/// A query that genuinely returns NO ids (an empty mailbox) is a legitimate
/// empty result and must NOT be treated as the vanished-ids failure.
#[tokio::test]
async fn query_emails_allows_genuinely_empty_query() {
    let response = json!({
        "methodResponses": [
            ["Email/query", { "ids": [], "total": 0, "queryState": "q-0", "position": 0 }, "q0"],
            ["Email/get", { "state": "s0", "list": [] }, "g0"]
        ]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_emails(QueryEmailsParams {
            account_id: "a",
            filter: Some(json!({"inMailbox": "mbx-inbox"})),
            sort: None,
            position: 0,
            limit: 100,
            anchor: None,
            anchor_offset: 0,
            username: "u",
            password: &pw,
        })
        .await
        .expect("an empty query is a legitimate empty result");
    assert!(result.emails.is_empty());
}

/// Spawn a stub JMAP server whose `Mailbox/set` `destroy` reply is the
/// supplied scripted `methodResponses` entry, so the `destroy_mailbox`
/// outcome mapping can be driven directly.
async fn spawn_mailbox_set_stub(api_response: Value) -> String {
    spawn_stub_jmap_api_server(api_response).await
}

#[tokio::test]
async fn destroy_mailbox_reports_destroyed() {
    let response = json!({
        "methodResponses": [
            ["Mailbox/set", { "accountId": "a", "destroyed": ["mb-1"] }, "ms2"]
        ]
    });
    let base = spawn_mailbox_set_stub(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let outcome = client
        .destroy_mailbox("a", "mb-1", true, "u", &pw)
        .await
        .unwrap();
    assert_eq!(outcome, MailboxDestroyOutcome::Destroyed);
}

#[tokio::test]
async fn destroy_mailbox_maps_notfound_to_already_gone() {
    // RFC 8620 §5.3: a destroy of an id that cannot be found is rejected
    // with the `notFound` SetError. That is the desired end state, so the
    // outcome is `AlreadyGone`, not an error and not a refusal.
    let response = json!({
        "methodResponses": [
            ["Mailbox/set", {
                "accountId": "a",
                "notDestroyed": { "mb-1": { "type": "notFound" } }
            }, "ms2"]
        ]
    });
    let base = spawn_mailbox_set_stub(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let outcome = client
        .destroy_mailbox("a", "mb-1", true, "u", &pw)
        .await
        .unwrap();
    assert_eq!(outcome, MailboxDestroyOutcome::AlreadyGone);
}

#[tokio::test]
async fn destroy_mailbox_maps_mailbox_has_email_to_refused() {
    // RFC 8621 §2.5: a non-empty mailbox without `onDestroyRemoveEmails`
    // is rejected with `mailboxHasEmail`. That is a refusal — the mailbox
    // still exists — and must not be mistaken for a completed delete.
    let response = json!({
        "methodResponses": [
            ["Mailbox/set", {
                "accountId": "a",
                "notDestroyed": { "mb-1": { "type": "mailboxHasEmail" } }
            }, "ms2"]
        ]
    });
    let base = spawn_mailbox_set_stub(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let outcome = client
        .destroy_mailbox("a", "mb-1", false, "u", &pw)
        .await
        .unwrap();
    assert_eq!(outcome, MailboxDestroyOutcome::Refused);
}

#[tokio::test]
async fn destroy_mailbox_errors_on_method_error() {
    // RFC 8620 §3.6.2: a method-level error is a separate `error` response.
    // It must be a hard error, never `Ok(false)`.
    let response = json!({
        "methodResponses": [
            ["error", { "type": "serverFail", "description": "boom" }, "ms2"]
        ]
    });
    let base = spawn_mailbox_set_stub(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .destroy_mailbox("a", "mb-1", true, "u", &pw)
        .await
        .expect_err("a method-level error must be a hard error");
    assert!(err.to_string().contains("method error"), "{err}");
}

#[tokio::test]
async fn destroy_mailbox_errors_when_destroyed_missing() {
    // A `Mailbox/set` result without a `destroyed` array is malformed and
    // must be a hard error rather than silently reported as not-destroyed.
    let response = json!({
        "methodResponses": [
            ["Mailbox/set", { "accountId": "a" }, "ms2"]
        ]
    });
    let base = spawn_mailbox_set_stub(response).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .destroy_mailbox("a", "mb-1", true, "u", &pw)
        .await
        .expect_err("a missing `destroyed` must be a hard error");
    assert!(err.to_string().contains("missing `destroyed`"), "{err}");
}

/// Spawn a stub JMAP server whose `Mailbox/query` honours `position`/`limit`
/// over a fixed id list (clamped to `page_cap`) so `query_all_mailboxes`
/// pagination can be exercised, and whose `Mailbox/get` echoes the queried
/// ids with a `parentId` derived from the id suffix. `get_cap` advertises
/// the session's `maxObjectsInGet`; the stub REJECTS a `Mailbox/get` whose
/// id list exceeds it (RFC 8620 §5.3 `requestTooLarge`), so a page bounded
/// only by the query cap would fail the walk.
async fn spawn_paged_mailbox_stub(
    total: usize,
    page_cap: usize,
) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>) {
    spawn_paged_mailbox_stub_with_get_cap(total, page_cap, DEFAULT_MAX_OBJECTS_IN_GET).await
}

async fn spawn_paged_mailbox_stub_with_get_cap(
    total: usize,
    page_cap: usize,
    get_cap: usize,
) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>) {
    use axum::routing::{get, post};

    #[derive(Clone)]
    struct PagedCtl {
        base: String,
        total: usize,
        page_cap: usize,
        get_cap: usize,
        queries: std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>,
    }

    async fn session(axum::Extension(ctl): axum::Extension<PagedCtl>) -> axum::Json<Value> {
        let mut s = session_json(&ctl.base);
        s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
        s["capabilities"] = json!({
            JMAP_CORE_CAPABILITY: { "maxObjectsInGet": ctl.get_cap }
        });
        axum::Json(s)
    }

    async fn api(
        axum::Extension(ctl): axum::Extension<PagedCtl>,
        body: String,
    ) -> axum::Json<Value> {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        let mut last_query_ids: Vec<String> = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "Mailbox/query" => {
                    let position =
                        args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    ctl.queries.lock().await.push(position as u64);
                    // The server clamps the requested limit to its own cap.
                    let eff = limit.min(ctl.page_cap).max(1);
                    let end = (position + eff).min(ctl.total);
                    last_query_ids = (position..end).map(|i| format!("mb-{i}")).collect();
                    json!({
                        "accountId": "a",
                        "ids": last_query_ids,
                        "total": ctl.total,
                        "position": position,
                    })
                }
                "Mailbox/get" => {
                    // RFC 8620 §5.3: the back-referenced id list is an
                    // ordinary argument, so a page larger than
                    // `maxObjectsInGet` is rejected whole with a method-level
                    // error.
                    if last_query_ids.len() > ctl.get_cap {
                        responses.push(json!([
                            "error",
                            {"type": "requestTooLarge"},
                            cid
                        ]));
                        continue;
                    }
                    let list: Vec<Value> = last_query_ids
                        .iter()
                        .map(|id| json!({ "id": id, "name": id, "parentId": Value::Null }))
                        .collect();
                    json!({ "accountId": "a", "list": list })
                }
                _ => json!({ "accountId": "a" }),
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({ "methodResponses": responses, "sessionState": "s" }))
    }

    let queries = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = PagedCtl {
        base: base.clone(),
        total,
        page_cap,
        get_cap,
        queries: queries.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, queries)
}

/// A response body past the ceiling is refused BEFORE it is buffered whole
/// (and before any decode), so a hostile backend cannot drive an unbounded
/// allocation. Removing the ceiling makes this test fail on the decode instead.
#[tokio::test]
async fn api_call_refuses_a_response_body_over_the_ceiling() {
    use axum::routing::{get, post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let session_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            get(move || {
                let b = session_base.clone();
                async move {
                    let mut s = session_json(&b);
                    s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
                    axum::Json(s)
                }
            }),
        )
        .route(
            "/",
            post(|| async {
                // 64 KiB of padding in a well-formed response.
                let pad = "x".repeat(64 * 1024);
                axum::Json(json!({
                    "methodResponses": [["Mailbox/query", {"accountId": "a", "ids": [], "padding": pad}, "c0"]],
                    "sessionState": "s"
                }))
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = JmapClient::new(&base)
        .unwrap()
        .with_max_response_bytes(1024);
    let pw = SecretString::from("pw");
    let err = client
        .query_mailboxes("u", &pw)
        .await
        .expect_err("an oversized response must be refused");
    assert!(
        err.downcast_ref::<super::ApiResponseTooLarge>().is_some(),
        "the typed ceiling error surfaces, got: {err}"
    );
}

/// A server that ignores `position` (same page forever) must be refused
/// instead of growing the walk without bound.
#[tokio::test]
async fn query_all_mailboxes_rejects_a_non_progressing_walk() {
    use axum::routing::{get, post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let session_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            get(move || {
                let b = session_base.clone();
                async move {
                    let mut s = session_json(&b);
                    s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
                    axum::Json(s)
                }
            }),
        )
        .route(
            "/",
            post(|| async {
                // Always the same single id, with a total that is never reached.
                axum::Json(json!({
                    "methodResponses": [
                        ["Mailbox/query", {"accountId": "a", "ids": ["mb-0"], "total": 100_000, "position": 0}, "c0"],
                        ["Mailbox/get", {"accountId": "a", "list": [{"id": "mb-0", "name": "mb-0", "parentId": null}]}, "c1"],
                    ],
                    "sessionState": "s"
                }))
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .query_all_mailboxes("u", &pw)
        .await
        .expect_err("a non-progressing walk must be refused");
    assert!(err.to_string().contains("same page twice"), "{err}");
}

#[tokio::test]
async fn query_all_mailboxes_pages_until_exhausted() {
    // 1200 mailboxes with a server page cap of 500: the walk must issue
    // three pages (0, 500, 1000) and return every mailbox.
    let (base, queries) = spawn_paged_mailbox_stub(1200, 500).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_all_mailboxes("u", &pw)
        .await
        .expect("paged walk must succeed");
    assert_eq!(result.mailboxes.len(), 1200);
    assert_eq!(result.total, 1200);
    assert_eq!(
        *queries.lock().await,
        vec![0, 500, 1000],
        "the walk must page at the server's effective limit"
    );
}

#[tokio::test]
async fn query_all_mailboxes_single_page_when_under_cap() {
    let (base, queries) = spawn_paged_mailbox_stub(10, 500).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_all_mailboxes("u", &pw)
        .await
        .expect("single-page walk must succeed");
    assert_eq!(result.mailboxes.len(), 10);
    assert_eq!(*queries.lock().await, vec![0], "one page suffices");
}

#[tokio::test]
async fn query_all_mailboxes_pages_when_server_clamps_limit() {
    // The server clamps every page to 200 (< the requested 500). A "short
    // page means done" heuristic would stop after one page; the walk must
    // instead use the requested `total` and page until it is reached.
    let (base, queries) = spawn_paged_mailbox_stub(1200, 200).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_all_mailboxes("u", &pw)
        .await
        .expect("clamped walk must succeed");
    assert_eq!(result.mailboxes.len(), 1200);
    assert_eq!(
        *queries.lock().await,
        vec![0, 200, 400, 600, 800, 1000],
        "the walk must not stop at the first short page"
    );
}

/// RFC 8620 §5.3/§5.5: a page bounded only by the query page size would
/// exceed a smaller advertised `maxObjectsInGet` on the back-referenced
/// `Mailbox/get`, which the server rejects whole (`requestTooLarge`),
/// failing the walk. The page must be the SMALLER of the two limits.
#[tokio::test]
async fn query_all_mailboxes_bounds_page_by_max_objects_in_get() {
    // Query cap 500 but a get cap of 256: each page must be <= 256, else the
    // stub rejects the get and the walk errors.
    let (base, queries) = spawn_paged_mailbox_stub_with_get_cap(600, 500, 256).await;
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let result = client
        .query_all_mailboxes("u", &pw)
        .await
        .expect("the walk must page within maxObjectsInGet");
    assert_eq!(result.mailboxes.len(), 600);
    assert_eq!(
        *queries.lock().await,
        vec![0, 256, 512],
        "each page must be bounded by the advertised get limit"
    );
}

/// RFC 8620 §5.5: a `Mailbox/query` whose `queryState` changes between
/// pages is NOT a single consistent result set — the walk must fail rather
/// than return a partial inventory a caller could mistake for complete
/// (which would prune a live folder's mapping in
/// `reconcile_deferred_folder_prunes`).
#[tokio::test]
async fn query_all_mailboxes_rejects_query_state_change_mid_walk() {
    use axum::routing::{get, post};

    #[derive(Clone)]
    struct Ctl {
        base: String,
    }
    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        let mut s = session_json(&ctl.base);
        s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
        axum::Json(s)
    }
    async fn api(body: String) -> axum::Json<Value> {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        let mut last_ids: Vec<String> = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "Mailbox/query" => {
                    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                    // A DIFFERENT queryState per page — the walk must abort.
                    let state = format!("state-{position}");
                    let end = position + 2;
                    last_ids = (position..end).map(|i| format!("mb-{i}")).collect();
                    json!({
                        "accountId": "a",
                        "ids": last_ids,
                        "total": 6,
                        "position": position,
                        "queryState": state,
                    })
                }
                "Mailbox/get" => {
                    let list: Vec<Value> = last_ids
                        .iter()
                        .map(|id| json!({ "id": id, "name": id, "parentId": Value::Null }))
                        .collect();
                    json!({ "accountId": "a", "list": list })
                }
                _ => json!({ "accountId": "a" }),
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({ "methodResponses": responses, "sessionState": "s" }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .query_all_mailboxes("u", &pw)
        .await
        .expect_err("a mid-walk queryState change must fail the walk");
    assert!(err.to_string().contains("state changed"), "{err}");
}

/// A `Mailbox/get` whose `list` cannot be deserialized must FAIL the walk
/// rather than contribute an empty page: `reconcile_deferred_folder_prunes`
/// treats the returned set as the authoritative live hierarchy, so a
/// silently-dropped page would prune (and journal a false deletion for) a
/// live mailbox it actually contained.
#[tokio::test]
async fn query_all_mailboxes_rejects_undecodable_list() {
    let err = query_all_mailboxes_with_get(json!({
        "accountId": "a",
        "list": [{ "id": 5, "name": "bad" }],
    }))
    .await
    .expect_err("an undecodable mailbox list must fail the walk");
    assert!(
        err.to_string().contains("undecodable mailbox list"),
        "{err}"
    );
}

/// A `Mailbox/get` with no `list` array at all must FAIL the walk, not be
/// read as an empty page.
#[tokio::test]
async fn query_all_mailboxes_rejects_missing_list() {
    let err = query_all_mailboxes_with_get(json!({ "accountId": "a" }))
        .await
        .expect_err("a missing mailbox list must fail the walk");
    assert!(err.to_string().contains("missing its `list`"), "{err}");
}

/// A `Mailbox/get` entry without a usable id cannot be matched against a
/// pending prune, so a live mailbox would look absent and be pruned. Reject
/// the whole walk.
#[tokio::test]
async fn query_all_mailboxes_rejects_mailbox_without_id() {
    let err = query_all_mailboxes_with_get(json!({
        "accountId": "a",
        "list": [{ "name": "no-id" }],
    }))
    .await
    .expect_err("an id-less mailbox must fail the walk");
    assert!(err.to_string().contains("without a usable id"), "{err}");
}

/// Drive `query_all_mailboxes` against a stub whose `Mailbox/get` returns
/// exactly `get_result`, so the inventory-validation branches can be pinned.
async fn query_all_mailboxes_with_get(get_result: Value) -> anyhow::Result<MailboxListResult> {
    use axum::routing::{get, post};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        get_result: Value,
    }
    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        let mut s = session_json(&ctl.base);
        s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
        axum::Json(s)
    }
    async fn api(axum::Extension(ctl): axum::Extension<Ctl>, body: String) -> axum::Json<Value> {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                // One live mailbox A, so the walk issues a `Mailbox/get`.
                "Mailbox/query" => json!({
                    "accountId": "a",
                    "ids": ["mb-a"],
                    "total": 1,
                    "position": 0,
                    "queryState": "q",
                }),
                "Mailbox/get" => ctl.get_result.clone(),
                _ => json!({ "accountId": "a" }),
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({ "methodResponses": responses, "sessionState": "s" }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = Ctl {
        base: base.clone(),
        get_result,
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    client.query_all_mailboxes("u", &pw).await
}

// --- submit_email: a send is confirmed only by `created.s0` ---
//
// RFC 8621 §7.5: `EmailSubmission/set` reports acceptance through
// `created`. SendItem deletes the source draft on success, so an
// UNCONFIRMED submission reported as success loses the message outright.

/// Spawn a JMAP stub answering the submission batch. `mode` selects the
/// `EmailSubmission/set` outcome: "confirmed" (`created.s0`), "empty"
/// (`created: {}`), or "absent" (no `EmailSubmission/set` response at all).
async fn spawn_submit_stub(mode: &'static str) -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
        }))
    }

    async fn api(mode: &'static str, body: String) -> axum::response::Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "Mailbox/query" => {
                    let role = args
                        .get("filter")
                        .and_then(|f| f.get("role"))
                        .and_then(|r| r.as_str())
                        .unwrap_or("");
                    let ids = match role {
                        "drafts" => json!(["mb-drafts"]),
                        "sent" => json!(["mb-sent"]),
                        _ => json!([]),
                    };
                    json!({"accountId": "a", "ids": ids})
                }
                "Identity/get" => json!({
                    "accountId": "a",
                    "list": [{"id": "i1", "name": "U", "email": "u@example.com"}],
                }),
                "Email/set" => json!({
                    "accountId": "a",
                    "created": {"e0": {"id": "email-1"}},
                }),
                "EmailSubmission/set" => {
                    if mode == "absent" {
                        continue;
                    }
                    let created = if mode.starts_with("confirmed") {
                        json!({"s0": {"id": "sub-1"}})
                    } else {
                        json!({})
                    };
                    json!({"accountId": "a", "created": created})
                }
                _ => json!({"accountId": "a"}),
            };
            responses.push(json!([name, result, cid]));
        }
        // RFC 8620 §3.6.2 / RFC 8621 §7.5: the implicit `Email/set` that
        // files the submitted message into Sent reports under the SAME call
        // id, and its failure arrives as a method-level `error` entry. The
        // gateway must not treat that as "the send failed".
        if mode == "confirmed_implicit_error" {
            responses.push(json!([
                "error",
                {"type": "serverFail", "description": "Sent copy failed"},
                "ess0"
            ]));
        } else if mode == "rejected_error" {
            responses.retain(|r| r.get(0).and_then(|v| v.as_str()) != Some("EmailSubmission/set"));
            responses.push(json!([
                "error",
                {"type": "forbiddenToSend", "description": "no sending rights"},
                "ess0"
            ]));
        }
        let resp = json!({"methodResponses": responses, "sessionState": "s"});
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(move |body: String| api(mode, body)))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// A method-level error arriving AFTER the submission was accepted (the
/// implicit Sent-filing `Email/set`) must NOT fail the send: `send_email`
/// would fall back to SMTP and deliver the message twice. An error with no
/// confirmed submission is still a failure.
#[tokio::test]
async fn submit_email_confirmed_submission_survives_later_method_error() {
    let pw = SecretString::from("pw");
    let to = vec!["to@example.com".to_string()];
    let run = |base: String, pw: &'static SecretString, to: &'static [String]| async move {
        let client = JmapClient::new(&base).unwrap();
        client
            .submit_email(SubmitEmailParams {
                account_id: "a",
                from: "u@example.com",
                to,
                cc: &[],
                bcc: &[],
                subject: "s",
                text_body: "t",
                html_body: None,
                in_reply_to: None,
                references: None,
                username: "u",
                password: pw,
            })
            .await
    };
    let to: &'static [String] = Box::leak(to.into_boxed_slice());
    let pw: &'static SecretString = Box::leak(Box::new(pw));

    let base = spawn_submit_stub("confirmed_implicit_error").await;
    let id = run(base, pw, to)
        .await
        .expect("an accepted submission must not be re-sent");
    assert_eq!(id, "email-1");

    // No `created.s0` and an error entry: nothing was sent, so the caller
    // must fail (and may safely retry).
    let base = spawn_submit_stub("rejected_error").await;
    let err = run(base, pw, to)
        .await
        .expect_err("rejected send must fail");
    assert!(
        err.to_string().contains("forbiddenToSend"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn submit_email_requires_created_submission() {
    let pw = SecretString::from("pw");
    let to = vec!["to@example.com".to_string()];
    async fn run(base: String, pw: &SecretString, to: &[String]) -> anyhow::Result<String> {
        let client = JmapClient::new(&base).unwrap();
        client
            .submit_email(SubmitEmailParams {
                account_id: "a",
                from: "u@example.com",
                to,
                cc: &[],
                bcc: &[],
                subject: "s",
                text_body: "t",
                html_body: None,
                in_reply_to: None,
                references: None,
                username: "u",
                password: pw,
            })
            .await
    }

    let base = spawn_submit_stub("confirmed").await;
    let id = run(base, &pw, &to).await.expect("confirmed send");
    assert_eq!(id, "email-1");

    // `created: {}` — nothing was accepted, so nothing may be reported as
    // sent (SendItem would delete the draft and lose the message).
    let base = spawn_submit_stub("empty").await;
    let err = run(base, &pw, &to)
        .await
        .expect_err("empty created must fail");
    assert!(
        err.to_string().contains("did not confirm the submission"),
        "unexpected error: {err}"
    );

    // No `EmailSubmission/set` response at all is a malformed batch, not a
    // send (RFC 8620 §3.6.2).
    let base = spawn_submit_stub("absent").await;
    let err = run(base, &pw, &to)
        .await
        .expect_err("missing response must fail");
    assert!(
        err.to_string().contains("no method response"),
        "unexpected error: {err}"
    );
}

// ---- submit_existing_email: fail-closed send acknowledgment ----------

fn is_submission_unconfirmed(e: &anyhow::Error) -> bool {
    e.downcast_ref::<super::SubmissionUnconfirmed>().is_some()
}

/// Spawn a JMAP stub for the submit-an-existing-draft batch. `mode` selects
/// the `EmailSubmission/set` outcome; the returned counter counts the
/// submission POSTs, so a test can assert the gateway never resubmitted.
async fn spawn_submit_existing_stub(
    mode: &'static str,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use axum::body::Body;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
        }))
    }

    async fn api(
        mode: &'static str,
        counter: std::sync::Arc<AtomicUsize>,
        body: String,
    ) -> axum::response::Response {
        use axum::response::Response;
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let calls = req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let has_submission = calls
            .iter()
            .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("EmailSubmission/set"));
        if has_submission {
            counter.fetch_add(1, Ordering::SeqCst);
            if mode == "timeout" {
                // Stall past the test client's short timeout: the request
                // was written, so the outcome is UNKNOWN.
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
            // Whole-response failures: the submission may have been
            // applied, so the classification must be UNCONFIRMED.
            match mode {
                "status500" => {
                    return Response::builder()
                        .status(500)
                        .body(Body::from("backend down"))
                        .unwrap();
                }
                "malformed" => {
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from("{\"methodResponses\":"))
                        .unwrap();
                }
                "disconnect" => {
                    // Headers sent, then the body stream fails: a
                    // transport error AFTER the request was written.
                    let stream = futures_util::stream::once(async {
                        Err::<bytes::Bytes, std::io::Error>(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            "reset after write",
                        ))
                    });
                    return Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(Body::from_stream(stream))
                        .unwrap();
                }
                _ => {}
            }
        }
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            if name == "EmailSubmission/set" {
                match mode {
                        "absent" => {}
                        "not_created" => responses.push(json!([
                            "EmailSubmission/set",
                            {"accountId": "a", "notCreated": {"s0": {"type": "invalidProperties", "description": "bad"}}},
                            cid
                        ])),
                        "empty_created" => responses.push(json!([
                            "EmailSubmission/set",
                            {"accountId": "a", "created": {}},
                            cid
                        ])),
                        "method_error" => responses.push(json!([
                            "error",
                            {"type": "forbiddenToSend", "description": "no sending rights"},
                            cid
                        ])),
                        "partial" => responses.push(json!([
                            "error",
                            {"type": "serverPartialFail", "description": "partial"},
                            cid
                        ])),
                        _ => responses.push(json!([
                            "EmailSubmission/set",
                            {"accountId": "a", "created": {"s0": {"id": "sub-1"}}},
                            cid
                        ])),
                    }
                continue;
            }
            let result = match name {
                "Mailbox/query" => {
                    let role = args
                        .get("filter")
                        .and_then(|f| f.get("role"))
                        .and_then(|r| r.as_str())
                        .unwrap_or("");
                    let ids = match role {
                        "drafts" => json!(["mb-drafts"]),
                        "sent" => json!(["mb-sent"]),
                        _ => json!([]),
                    };
                    json!({"accountId": "a", "ids": ids})
                }
                "Identity/get" => json!({
                    "accountId": "a",
                    "list": [{"id": "i1", "name": "U", "email": "u@example.com"}],
                }),
                "Email/get" => json!({
                    "accountId": "a",
                    "list": [{
                        "id": "email-1",
                        "mailboxIds": {"mb-drafts": true},
                        "from": [{"email": "u@example.com"}],
                        "to": [{"email": "to@example.com"}],
                    }],
                }),
                _ => json!({"accountId": "a"}),
            };
            responses.push(json!([name, result, cid]));
        }
        let resp = json!({"methodResponses": responses, "sessionState": "s"});
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&resp).unwrap()))
            .unwrap()
    }

    let counter = std::sync::Arc::new(AtomicUsize::new(0));
    let handler_counter = counter.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route("/session", get(session))
        .route(
            "/",
            post(move |body: String| api(mode, handler_counter.clone(), body)),
        )
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, counter)
}

async fn submit_existing(base: &str, pw: &SecretString) -> anyhow::Result<()> {
    let client = JmapClient::new(base).unwrap();
    client
        .submit_existing_email(
            "a",
            "email-1",
            "u@example.com",
            &["to@example.com".to_string()],
            "u",
            pw,
        )
        .await
}

#[tokio::test]
async fn submit_existing_email_requires_created_s0() {
    let pw = SecretString::from("pw");

    let (base, calls) = spawn_submit_existing_stub("confirmed").await;
    submit_existing(&base, &pw).await.expect("confirmed send");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // A definite `notCreated` is a rejection, not an unknown outcome: the
    // caller may safely retry.
    let (base, calls) = spawn_submit_existing_stub("not_created").await;
    let err = submit_existing(&base, &pw)
        .await
        .expect_err("notCreated must fail");
    assert!(!is_submission_unconfirmed(&err), "unexpected: {err}");
    // A5: a definite `notCreated` surfaces as a typed permanent rejection.
    assert!(err.to_string().contains("notCreated"), "unexpected: {err}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

    // A method-level rejection (nothing was created) is definite too.
    let (base, _calls) = spawn_submit_existing_stub("method_error").await;
    let err = submit_existing(&base, &pw)
        .await
        .expect_err("method error must fail");
    assert!(!is_submission_unconfirmed(&err), "unexpected: {err}");
    assert!(
        err.to_string().contains("forbiddenToSend"),
        "unexpected: {err}"
    );

    // Every remaining outcome is UNKNOWN: reporting success would lose the
    // message, and a plain error would let a caller resubmit it twice.
    for mode in [
        "absent",
        "empty_created",
        "partial",
        "malformed",
        "status500",
        "disconnect",
    ] {
        let (base, _calls) = spawn_submit_existing_stub(mode).await;
        let err = submit_existing(&base, &pw).await.unwrap_err();
        assert!(
            is_submission_unconfirmed(&err),
            "mode {mode} must be unconfirmed, got: {err}"
        );
    }
}

#[tokio::test]
async fn submit_existing_email_timeout_is_unconfirmed() {
    let pw = SecretString::from("pw");
    let (base, _calls) = spawn_submit_existing_stub("timeout").await;
    // A short HTTP timeout so the stalled submission does not wait the
    // production 30 s. A timeout is a transport failure AFTER the request
    // was written, so the outcome is UNKNOWN, never "not sent".
    let client =
        JmapClient::with_http_timeout(&base, std::time::Duration::from_millis(100)).unwrap();
    let err = client
        .submit_existing_email(
            "a",
            "email-1",
            "u@example.com",
            &["to@example.com".to_string()],
            "u",
            &pw,
        )
        .await
        .unwrap_err();
    assert!(is_submission_unconfirmed(&err), "unexpected: {err}");
}

/// The implicit Sent-filing `Email/set` shares the submission's call id
/// and reports `updated` (often with `"created": null`). It must not blank
/// the id the real create already captured, or the caller receives an
/// empty server id for a sent message.
#[test]
fn submission_ack_implicit_update_does_not_blank_the_created_id() {
    let responses = vec![
        (
            "Email/set".to_string(),
            serde_json::json!({"accountId": "a", "created": {"e0": {"id": "e1"}}}),
            "es0".to_string(),
        ),
        (
            "EmailSubmission/set".to_string(),
            serde_json::json!({"accountId": "a", "created": {"s0": {"id": "sub-1"}}}),
            "ess0".to_string(),
        ),
        (
            "Email/set".to_string(),
            serde_json::json!({"accountId": "a", "created": null, "updated": {"e1": null}}),
            "ess0".to_string(),
        ),
    ];
    let ack = SubmissionAck::from_responses(&responses);
    assert_eq!(ack.confirm().unwrap(), "e1");
}

/// A confirmed submission is authoritative: a same-batch `Email/set`
/// rejection (the implicit Sent filing) must not fail a send that already
/// happened — `send_email` would then fall back to SMTP and deliver twice.
#[test]
fn submission_ack_confirmed_submission_beats_email_set_rejection() {
    let responses = vec![
        (
            "Email/set".to_string(),
            serde_json::json!({"accountId": "a", "notCreated": {"e0": {"type": "invalidProperties"}}}),
            "es0".to_string(),
        ),
        (
            "EmailSubmission/set".to_string(),
            serde_json::json!({"accountId": "a", "created": {"s0": {"id": "sub-1"}}}),
            "ess0".to_string(),
        ),
    ];
    assert!(SubmissionAck::from_responses(&responses).confirm().is_ok());
}

/// Without `created.s0` a `notCreated` is a definite rejection, and an
/// empty `created` is UNKNOWN — never success.
#[test]
fn submission_ack_rejection_and_unknown_are_not_success() {
    let rejected = vec![(
        "EmailSubmission/set".to_string(),
        serde_json::json!({"accountId": "a", "notCreated": {"s0": {"type": "invalidProperties"}}}),
        "ess0".to_string(),
    )];
    let err = SubmissionAck::from_responses(&rejected)
        .confirm()
        .unwrap_err();
    assert!(
        !is_submission_unconfirmed(&err),
        "definite rejection expected"
    );

    let unknown = vec![(
        "EmailSubmission/set".to_string(),
        serde_json::json!({"accountId": "a", "created": {}}),
        "ess0".to_string(),
    )];
    let err = SubmissionAck::from_responses(&unknown)
        .confirm()
        .unwrap_err();
    assert!(is_submission_unconfirmed(&err), "unknown outcome expected");
}

// ---- email_submission_reconcile ---------------------------------------

/// Spawn a stub answering `EmailSubmission/query` and the Sent-membership
/// fallback. `mode` selects: `query_hit`, `query_miss`,
/// `query_error_sent`, `query_error_draft`, `query_error_vanished`,
/// `query_transport_error`.
async fn spawn_reconcile_stub(mode: &'static str) -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
        }))
    }

    async fn api(mode: &'static str, body: String) -> axum::response::Response {
        use axum::response::Response;
        if mode == "query_transport_error" {
            return Response::builder()
                .status(500)
                .body(axum::body::Body::from("down"))
                .unwrap();
        }
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "EmailSubmission/query" => {
                    if mode.starts_with("query_error") {
                        responses.push(json!([
                            "error",
                            {"type": "unknownMethod", "description": "no query"},
                            cid
                        ]));
                        continue;
                    }
                    let ids = if matches!(
                        mode,
                        "query_hit" | "query_hit_wrong_email" | "query_hit_wrong_email_sent"
                    ) {
                        json!(["sub-1"])
                    } else {
                        json!([])
                    };
                    let total = ids.as_array().map(Vec::len).unwrap_or(0);
                    json!({"accountId": "a", "ids": ids, "total": total})
                }
                "EmailSubmission/get" => {
                    let list = match mode {
                        "query_hit" => json!([{"id": "sub-1", "emailId": "email-1"}]),
                        "query_hit_wrong_email" | "query_hit_wrong_email_sent" => {
                            json!([{"id": "sub-1", "emailId": "other@example.com"}])
                        }
                        _ => json!([]),
                    };
                    json!({"accountId": "a", "list": list})
                }
                "Mailbox/query" => {
                    let role = args
                        .get("filter")
                        .and_then(|f| f.get("role"))
                        .and_then(|r| r.as_str())
                        .unwrap_or("");
                    let ids = match role {
                        "drafts" => json!(["mb-drafts"]),
                        "sent" => json!(["mb-sent"]),
                        _ => json!([]),
                    };
                    json!({"accountId": "a", "ids": ids})
                }
                "Email/get" => {
                    let list = match mode {
                        "query_error_sent" | "query_hit_wrong_email_sent" => {
                            json!([{"id": "email-1", "mailboxIds": {"mb-sent": true}}])
                        }
                        "query_error_draft" => {
                            json!([{"id": "email-1", "mailboxIds": {"mb-drafts": true}}])
                        }
                        _ => json!([]),
                    };
                    json!({"accountId": "a", "list": list})
                }
                _ => json!({"accountId": "a"}),
            };
            responses.push(json!([name, result, cid]));
        }
        let resp = json!({"methodResponses": responses, "sessionState": "s"});
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(move |body: String| api(mode, body)))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

#[tokio::test]
async fn email_submission_reconcile_matrix() {
    let pw = SecretString::from("pw");
    async fn reconcile(base: &str, pw: &SecretString) -> anyhow::Result<Option<bool>> {
        JmapClient::new(base)
            .unwrap()
            .email_submission_reconcile("a", "email-1", "u", pw)
            .await
    }

    let base = spawn_reconcile_stub("query_hit").await;
    assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(true));

    // A backend that ignores the `emailIds` filter returns some OTHER
    // submission. That page cannot prove non-delivery, so the answer is
    // AMBIGUOUS (None), never a false "not sent" that would release a
    // resend.
    let base = spawn_reconcile_stub("query_hit_wrong_email").await;
    assert_eq!(reconcile(&base, &pw).await.unwrap(), None);

    // Same ignored-filter page, but the message is in Sent: the
    // membership fallback must prove delivery and block the resend.
    let base = spawn_reconcile_stub("query_hit_wrong_email_sent").await;
    assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(true));

    let base = spawn_reconcile_stub("query_miss").await;
    assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(false));

    // A backend without `EmailSubmission/query` falls back to the effect
    // of a confirmed submission (the draft was filed into Sent).
    let base = spawn_reconcile_stub("query_error_sent").await;
    assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(true));

    let base = spawn_reconcile_stub("query_error_draft").await;
    assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(false));

    // A vanished draft cannot prove either way.
    let base = spawn_reconcile_stub("query_error_vanished").await;
    assert_eq!(reconcile(&base, &pw).await.unwrap(), None);

    // A transport failure is an ERROR, never "not sent".
    let base = spawn_reconcile_stub("query_transport_error").await;
    assert!(reconcile(&base, &pw).await.is_err());
}

// --- copy_import_entry: RFC 8621 §4.8 EmailImport payload ---

#[test]
fn copy_import_entry_requires_blob_id() {
    use serde_json::json;
    // A source row without a usable `blobId` cannot be imported: falling
    // back to the source id (the old membership-edit behavior) would report
    // a copy the client never received.
    for source in [json!({"id": "e1"}), json!({"id": "e1", "blobId": ""})] {
        let err = super::copy_import_entry(&source, json!({"mb": true}))
            .expect_err("a source without blobId must not import");
        assert!(err.to_string().contains("no blobId"), "got: {err}");
    }
}

#[test]
fn copy_import_entry_carries_keywords_and_received_at() {
    use serde_json::json;
    let source = json!({
        "id": "e1",
        "blobId": "b1",
        "keywords": {"$seen": true},
        "receivedAt": "2026-02-03T04:05:06Z",
        "threadId": "t1",
    });
    let entry = super::copy_import_entry(&source, json!({"mb": true}))
        .expect("a well-formed source imports");
    assert_eq!(entry["blobId"], json!("b1"));
    assert_eq!(entry["mailboxIds"], json!({"mb": true}));
    assert_eq!(entry["keywords"], json!({"$seen": true}));
    assert_eq!(entry["receivedAt"], json!("2026-02-03T04:05:06Z"));
    // JMAP-only properties are not EmailImport arguments.
    assert!(entry.get("id").is_none());
    assert!(entry.get("threadId").is_none());

    // Absent keywords/receivedAt are omitted rather than sent as null.
    let bare = super::copy_import_entry(&json!({"blobId": "b2"}), json!({"mb": true}))
        .expect("minimal source imports");
    assert!(bare.get("keywords").is_none());
    assert!(bare.get("receivedAt").is_none());
}

/// RFC 8621 §4.1.3 types `messageId` as `String[]|null`. A server that
/// follows the contract (Stalwart does) must not make the whole `Email/get`
/// page unparseable — which the previous `Option<String>` did, silently
/// yielding an empty email list.
#[test]
fn email_message_id_accepts_the_rfc_array_form_and_a_scalar() {
    let arr: JmapEmail = serde_json::from_value(json!({
        "id": "m1",
        "messageId": ["<abc@example.com>"],
    }))
    .expect("an RFC 8621 messageId array parses");
    assert_eq!(arr.message_id.as_deref(), Some("<abc@example.com>"));

    let scalar: JmapEmail = serde_json::from_value(json!({
        "id": "m1",
        "messageId": "<abc@example.com>",
    }))
    .expect("a scalar messageId still parses");
    assert_eq!(scalar.message_id.as_deref(), Some("<abc@example.com>"));

    let empty: JmapEmail = serde_json::from_value(json!({
        "id": "m1",
        "messageId": [],
    }))
    .expect("an empty array parses");
    assert_eq!(empty.message_id, None);

    let null: JmapEmail = serde_json::from_value(json!({
        "id": "m1",
        "messageId": null,
    }))
    .expect("null parses");
    assert_eq!(null.message_id, None);

    let absent: JmapEmail =
        serde_json::from_value(json!({"id": "m1"})).expect("an absent messageId parses");
    assert_eq!(absent.message_id, None);

    // A page mixing both wire forms must decode as a whole: one message
    // with an array messageId may not empty the batch.
    let page: Vec<JmapEmail> = serde_json::from_value(json!([
        {"id": "m1", "messageId": ["<a@example.com>"]},
        {"id": "m2", "messageId": "<b@example.com>"},
        {"id": "m3"}
    ]))
    .expect("a mixed page parses");
    assert_eq!(page.len(), 3);
    assert_eq!(page[0].message_id.as_deref(), Some("<a@example.com>"));
    assert_eq!(page[1].message_id.as_deref(), Some("<b@example.com>"));

    // A structurally wrong value is an ERROR, never a silently emptied page.
    assert!(
        serde_json::from_value::<JmapEmail>(json!({"id": "m1", "messageId": 7})).is_err(),
        "a non-string messageId must fail loudly"
    );
}

/// The JMAP `header` filter is a case-insensitive SUBSTRING match, so a
/// Sent-copy reconciliation must read each candidate's `Message-ID` back
/// and compare it exactly; a server that hides `messageId` stays
/// conservative (a duplicate Sent copy is worse than none).
#[tokio::test]
async fn sent_copy_by_message_id_requires_an_exact_match() {
    let pw = SecretString::from("pw");
    let cases = [
        (
            json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": ["e1"] }, "q0"],
                ["Email/get", { "list": [ { "id": "e1", "messageId": ["<abc@example.com>"] } ] }, "g0"]
            ]}),
            SentCopyMatch::Exact("e1".into()),
        ),
        (
            // Filter hit, but a DIFFERENT message id (case differs).
            json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": ["e2"] }, "q0"],
                ["Email/get", { "list": [ { "id": "e2", "messageId": ["<ABC@example.com>"] } ] }, "g0"]
            ]}),
            SentCopyMatch::None,
        ),
        (
            // A bare (bracket-less) id still matches exactly.
            json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": ["e4"] }, "q0"],
                ["Email/get", { "list": [ { "id": "e4", "messageId": "abc@example.com" } ] }, "g0"]
            ]}),
            SentCopyMatch::Exact("e4".into()),
        ),
        (
            // The server exposes no messageId: cannot confirm, so keep the
            // duplicate-avoiding answer.
            json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": ["e3"] }, "q0"],
                ["Email/get", { "list": [ { "id": "e3" } ] }, "g0"]
            ]}),
            SentCopyMatch::Unconfirmed,
        ),
        (
            // An EMPTY `messageId` array is not a differing id: the
            // candidate cannot be ruled out, so the answer stays
            // conservative.
            json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": ["e5"] }, "q0"],
                ["Email/get", { "list": [ { "id": "e5", "messageId": [] } ] }, "g0"]
            ]}),
            SentCopyMatch::Unconfirmed,
        ),
        (
            // A FOREIGN row the get includes (e2, not returned by the
            // query) must NOT raise `unconfirmed`: only a queried
            // candidate can prove anything about the copy, else an
            // unrelated unreadable email would read as a delivered copy.
            json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": ["e1"] }, "q0"],
                ["Email/get", { "list": [
                    { "id": "e1", "messageId": ["<other@example.com>"] },
                    { "id": "e2", "messageId": [] }
                ] }, "g0"]
            ]}),
            SentCopyMatch::None,
        ),
        (
            json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": [] }, "q0"],
                ["Email/get", { "list": [] }, "g0"]
            ]}),
            SentCopyMatch::None,
        ),
    ];
    for (response, want) in cases {
        let (base, recorded) = spawn_recording_stub(vec![response]).await;
        let client = JmapClient::new(&base).unwrap();
        let got = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect("probe");
        assert_eq!(got, want);
        // The probe asks for `messageId` through an `#ids` back-reference
        // so it never downloads a message body.
        let body = recorded.lock().unwrap()[0].clone();
        let calls = body["methodCalls"].as_array().expect("methodCalls");
        let get = &calls[1];
        assert_eq!(get[0], "Email/get");
        assert_eq!(get[1]["#ids"]["resultOf"], "q0");
        assert_eq!(get[1]["properties"], json!(["messageId"]));
    }
}

/// The `header` filter is a SUBSTRING match, so a page full of
/// non-matching candidates must not end the scan: the exact candidate can
/// sit behind it. The scan walks pages (RFC 8620 §5.5 `position`) until the
/// result set is exhausted.
#[tokio::test]
async fn sent_copy_by_message_id_pages_past_substring_false_positives() {
    let pw = SecretString::from("pw");
    let page = SENT_CANDIDATE_PAGE;
    let filler_ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
    let filler_list: Vec<Value> = (0..page)
        .map(|i| json!({ "id": format!("f{i}"), "messageId": "<abc@example.com>.extra" }))
        .collect();
    let first_page = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": filler_ids }, "q0"],
        ["Email/get", { "list": filler_list }, "g0"]
    ]});
    let second_page = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": ["m2"] }, "q0"],
        ["Email/get", { "list": [ { "id": "m2", "messageId": "abc@example.com" } ] }, "g0"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![first_page, second_page]).await;
    let client = JmapClient::new(&base).unwrap();
    let got = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect("probe");
    assert_eq!(got, SentCopyMatch::Exact("m2".into()));

    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.len(), 2, "the scan must page, not stop at page 1");
    let calls = recorded[1]["methodCalls"].as_array().expect("methodCalls");
    assert_eq!(calls[0][0], "Email/query");
    assert_eq!(calls[0][1]["position"], json!(page));
}

/// Exhausting the page cap without an exact match is NOT "no copy": the
/// scan never read the rest of the result set, so the answer is `Capped`
/// and a retrying SendMail must not treat it as either "delivered" or
/// "absent".
#[tokio::test]
async fn sent_copy_by_message_id_reports_capped_after_max_pages() {
    let pw = SecretString::from("pw");
    let page = SENT_CANDIDATE_PAGE;
    let ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
    let list: Vec<Value> = (0..page)
        .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
        .collect();
    let full_page = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": ids }, "q0"],
        ["Email/get", { "list": list }, "g0"]
    ]});
    // The stub repeats its last response, so every page is full.
    let (base, recorded) = spawn_recording_stub(vec![full_page]).await;
    let client = JmapClient::new(&base).unwrap();
    let got = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect("probe");
    assert_eq!(got, SentCopyMatch::Capped);
    assert_eq!(
        recorded.lock().unwrap().len(),
        SENT_CANDIDATE_MAX_PAGES,
        "the walk must stop at the page cap"
    );
}

/// RFC 8620 §5.5: `position` is an offset, so a mailbox that changes
/// between pages shifts the remaining candidates. A short page then means
/// "the set moved", not "the set ended": reporting `None` would let a
/// delivered message be resent. A changed `queryState` must be an error.
#[tokio::test]
async fn sent_copy_by_message_id_rejects_a_result_set_that_changes_between_pages() {
    let pw = SecretString::from("pw");
    let page = SENT_CANDIDATE_PAGE;
    let ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
    let list: Vec<Value> = (0..page)
        .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
        .collect();
    let page_one = json!({ "methodResponses": [
        ["Email/query", { "ids": ids, "queryState": "s1" }, "q0"],
        ["Email/get", { "list": list }, "g0"]
    ]});
    let page_two = json!({ "methodResponses": [
        ["Email/query", { "ids": ids, "queryState": "s2" }, "q0"],
        ["Email/get", { "list": list }, "g0"]
    ]});
    let (base, _recorded) = spawn_recording_stub(vec![page_one, page_two]).await;
    let client = JmapClient::new(&base).unwrap();
    let err = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect_err("a shifting result set must not be reported as absent");
    assert!(format!("{err}").contains("queryState"), "{err}");
}

/// RFC 8620 §5.5 makes `queryState` a REQUIRED `Email/query` response
/// argument. A page without it cannot be pinned to a snapshot, so a short
/// page could be the tail of a set that shifted under the cursor. The scan
/// must reject such a page rather than conclude absence (which would let a
/// delivered message be resent).
#[tokio::test]
async fn sent_copy_by_message_id_rejects_a_page_without_query_state() {
    let pw = SecretString::from("pw");
    let response = json!({ "methodResponses": [
        ["Email/query", { "ids": [] }, "q0"],
        ["Email/get", { "list": [] }, "g0"]
    ]});
    let (base, _recorded) = spawn_recording_stub(vec![response]).await;
    let client = JmapClient::new(&base).unwrap();
    let err = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect_err("a page without queryState must not be reported as absent");
    assert!(format!("{err}").contains("queryState"), "{err}");
}

/// A candidate whose `messageId` the server never exposed is still
/// UNEXPLAINED when the page cap is reached: the answer must be the
/// duplicate-avoiding `Unconfirmed`, not `Capped` ("no evidence of a copy").
#[tokio::test]
async fn sent_copy_by_message_id_reports_unconfirmed_when_capped_with_unreadable_candidate() {
    let pw = SecretString::from("pw");
    let page = SENT_CANDIDATE_PAGE;
    let ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
    let mut list: Vec<Value> = (0..page)
        .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
        .collect();
    // One candidate exposes no Message-ID at all.
    list[0] = json!({ "id": "f0" });
    let full_page = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": ids }, "q0"],
        ["Email/get", { "list": list }, "g0"]
    ]});
    let (base, _recorded) = spawn_recording_stub(vec![full_page]).await;
    let client = JmapClient::new(&base).unwrap();
    let got = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect("probe");
    assert_eq!(got, SentCopyMatch::Unconfirmed);
}

/// RFC 8620 §5.5: a server reports the limit it ACTUALLY applied. A page
/// shorter than the REQUESTED limit can therefore be a clamped page, not
/// the end of the result set — stopping there would miss an exact match
/// sitting on the next page and let a delivered message be resent.
#[tokio::test]
async fn sent_copy_by_message_id_honours_the_effective_limit() {
    let pw = SecretString::from("pw");
    let clamped: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
    let clamped_list: Vec<Value> = (0..10)
        .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
        .collect();
    let first = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": clamped, "limit": 10 }, "q0"],
        ["Email/get", { "list": clamped_list }, "g0"]
    ]});
    let second = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": ["m9"] }, "q0"],
        ["Email/get", { "list": [ { "id": "m9", "messageId": "<abc@example.com>" } ] }, "g0"]
    ]});
    let (base, recorded) = spawn_recording_stub(vec![first, second]).await;
    let client = JmapClient::new(&base).unwrap();
    let got = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect("probe");
    assert_eq!(got, SentCopyMatch::Exact("m9".into()));
    let rec = recorded.lock().unwrap();
    assert_eq!(rec.len(), 2, "a clamped page is not the last page");
    assert_eq!(rec[1]["methodCalls"][0][1]["position"], json!(10));
}

/// A queried id that the `Email/get` response neither hydrated nor listed
/// in `notFound` is UNKNOWN, not absent: reporting `None` would let a
/// retrying SendMail resend an already-delivered message.
#[tokio::test]
async fn sent_copy_by_message_id_fails_when_a_queried_id_is_unaccounted() {
    let pw = SecretString::from("pw");
    let response = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": ["e1", "e2"] }, "q0"],
        ["Email/get", { "list": [ { "id": "e1", "messageId": "<other@example.com>" } ] }, "g0"]
    ]});
    let (base, _recorded) = spawn_recording_stub(vec![response]).await;
    let client = JmapClient::new(&base).unwrap();
    let err = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect_err("an unaccounted queried id must fail the probe");
    assert!(err.to_string().contains("did not account"), "{err}");
}

/// A missing `Email/get` response leaves every candidate unknown; guessing
/// "absent" would report a false absence.
#[tokio::test]
async fn sent_copy_by_message_id_fails_without_a_get_response() {
    let pw = SecretString::from("pw");
    let response = json!({ "methodResponses": [
        ["Email/query", { "queryState": "s1", "ids": ["e1"] }, "q0"]
    ]});
    let (base, _recorded) = spawn_recording_stub(vec![response]).await;
    let client = JmapClient::new(&base).unwrap();
    let err = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect_err("a missing get response must fail the probe");
    assert!(err.to_string().contains("no Email/get response"), "{err}");
}

/// The `Email/get` back-reference resolves every queried id, so the page
/// must respect the server's advertised `maxObjectsInGet` — an over-cap
/// batch is answered with `requestTooLarge` and would block a pending
/// SendMail on every retry.
#[tokio::test]
async fn sent_copy_by_message_id_bounds_the_page_by_max_objects_in_get() {
    use axum::routing::{get, post};

    #[derive(Clone)]
    struct CapStub {
        recorded: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    }

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        let mut s = session_json(&base);
        s["capabilities"] = json!({ JMAP_CORE_CAPABILITY: { "maxObjectsInGet": 3 } });
        axum::Json(s)
    }

    async fn api(
        axum::Extension(ctl): axum::Extension<CapStub>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        ctl.recorded.lock().unwrap().push(body.clone());
        let query = &body["methodCalls"][0];
        let limit = query[1]["limit"].as_u64().unwrap_or(0) as usize;
        let position = query[1]["position"].as_u64().unwrap_or(0) as usize;
        let ids: Vec<Value> = (0..limit)
            .map(|i| json!(format!("p{position}-{i}")))
            .collect();
        let list: Vec<Value> = (0..limit)
            .map(|i| {
                json!({
                    "id": format!("p{position}-{i}"),
                    "messageId": format!("<other{position}-{i}@example.com>")
                })
            })
            .collect();
        axum::Json(json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": ids, "limit": limit }, "q0"],
            ["Email/get", { "list": list }, "g0"]
        ]}))
    }

    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(CapStub {
            recorded: recorded.clone(),
        }))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let got = client
        .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
        .await
        .expect("probe");
    assert_eq!(got, SentCopyMatch::Capped);
    let rec = recorded.lock().unwrap();
    assert_eq!(rec.len(), SENT_CANDIDATE_MAX_PAGES);
    for body in rec.iter() {
        assert_eq!(
            body["methodCalls"][0][1]["limit"],
            json!(3),
            "the query page must not exceed maxObjectsInGet"
        );
    }
}

/// A `ContactCard/set` destroy must classify an already-absent card
/// (RFC 8620 §5.3 `notFound`) as the desired end state, and only a real
/// refusal as a failure.
#[tokio::test]
async fn destroy_contact_card_outcome_classifies_not_found_as_already_gone() {
    /// Stub JMAP server whose session advertises the RFC 9610 contacts
    /// capability (the destroy resolves its account from that map) and
    /// whose `/` answers the canned `ContactCard/set` response.
    async fn spawn(api_response: Value) -> String {
        use axum::routing::{get, post};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {},
                "primaryAccounts": { JMAP_CONTACTS_CAPABILITY: "acct" },
                "capabilities": { JMAP_CONTACTS_CAPABILITY: {} }
            }))
        }
        async fn api(axum::Extension(response): axum::Extension<Value>) -> axum::Json<Value> {
            axum::Json(response)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(api_response))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    let pw = SecretString::from("pw");

    let not_found = json!({ "methodResponses": [
        ["ContactCard/set", { "notDestroyed": { "c9": { "type": "notFound" } } }, "s"]
    ]});
    let base = spawn(not_found).await;
    let client = JmapClient::new(&base).unwrap();
    assert_eq!(
        client
            .destroy_contact_card_outcome("u", &pw, "c9", None)
            .await
            .expect("probe"),
        ContactCardDestroyOutcome::AlreadyGone
    );
    // The thin wrapper treats "already gone" as success.
    client
        .destroy_contact_card("u", &pw, "c9")
        .await
        .expect("already-gone destroy is a success");

    let refused = json!({ "methodResponses": [
        ["ContactCard/set", { "notDestroyed": { "c9": { "type": "forbidden" } } }, "s"]
    ]});
    let base = spawn(refused).await;
    let client = JmapClient::new(&base).unwrap();
    assert_eq!(
        client
            .destroy_contact_card_outcome("u", &pw, "c9", None)
            .await
            .expect("probe"),
        ContactCardDestroyOutcome::Refused
    );
    assert!(
        client.destroy_contact_card("u", &pw, "c9").await.is_err(),
        "a refused destroy must not be reported as success"
    );

    // Neither array: ambiguous, so the card may still exist.
    let ambiguous = json!({ "methodResponses": [["ContactCard/set", {}, "s"]] });
    let base = spawn(ambiguous).await;
    let client = JmapClient::new(&base).unwrap();
    assert_eq!(
        client
            .destroy_contact_card_outcome("u", &pw, "c9", None)
            .await
            .expect("probe"),
        ContactCardDestroyOutcome::Refused
    );
}

/// RFC 8620 §5.3: an `ifInState` that no longer matches answers
/// `stateMismatch` and applies NOTHING. The caller must see `Changed` (the
/// card was kept), never `Refused`/`Destroyed`.
#[tokio::test]
async fn destroy_contact_card_outcome_reports_state_mismatch_as_changed() {
    use axum::routing::{get, post};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": { JMAP_CONTACTS_CAPABILITY: "acct" },
            "capabilities": { JMAP_CONTACTS_CAPABILITY: {} }
        }))
    }
    async fn api(
        axum::Extension(recorded): axum::Extension<std::sync::Arc<std::sync::Mutex<Vec<Value>>>>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        recorded.lock().unwrap().push(body);
        axum::Json(json!({ "methodResponses": [
            ["error", { "type": "stateMismatch" }, "cs0"]
        ]}))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let recorded: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(recorded.clone()))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    assert_eq!(
        client
            .destroy_contact_card_outcome("u", &pw, "c9", Some("st-1"))
            .await
            .expect("probe"),
        ContactCardDestroyOutcome::Changed
    );
    let sent = recorded.lock().unwrap();
    assert_eq!(
        sent[0]["methodCalls"][0][1]["ifInState"],
        json!("st-1"),
        "the guard must travel as ifInState: {sent:?}"
    );
}

/// A batch that respects `maxObjectsInGet` can still exceed the gateway's
/// response-body ceiling when the bodies are large. `get_emails` must split
/// that batch in half and retry rather than fail the whole delta.
#[tokio::test]
async fn get_emails_splits_a_batch_whose_response_exceeds_the_ceiling() {
    use axum::routing::{get, post};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct St {
        base: String,
        calls: Arc<Mutex<Vec<usize>>>,
    }

    async fn session(axum::Extension(st): axum::Extension<St>) -> axum::Json<Value> {
        axum::Json(session_json(&st.base))
    }
    async fn api(
        axum::Extension(st): axum::Extension<St>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        let calls = body
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
            let ids: Vec<String> = args
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            st.calls.lock().unwrap().push(ids.len());
            // A multi-id response is padded past the 2 KiB test ceiling; a
            // single-id response stays under it.
            let pad = if ids.len() > 1 {
                "P".repeat(4096)
            } else {
                String::new()
            };
            let list: Vec<Value> = ids
                .iter()
                .map(|id| json!({ "id": id, "pad": pad }))
                .collect();
            responses.push(json!([
                name,
                { "accountId": "acct", "state": "s", "list": list, "notFound": [] },
                id
            ]));
        }
        axum::Json(json!({ "methodResponses": responses }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let st = St {
        base: base.clone(),
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(st.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base)
        .unwrap()
        .with_max_response_bytes(2048);
    let pw = SecretString::from("pw");
    let ids: Vec<String> = (0..4).map(|i| format!("m{i}")).collect();
    let emails = client
        .get_emails("acct", &ids, None, "u", &pw, false)
        .await
        .expect("an oversized batch must be split and retried");
    assert_eq!(
        emails.len(),
        4,
        "every id delivered across the split batches"
    );
    let calls = st.calls.lock().unwrap().clone();
    assert!(
        calls.contains(&4),
        "the initial 4-id batch was attempted: {calls:?}"
    );
    assert!(
        calls.iter().filter(|n| **n == 1).count() >= 4,
        "the oversize batch was split down to single ids: {calls:?}"
    );
}

/// A split `Email/get` retry that returns a malformed or missing `list` must
/// be an error, never an empty batch (which would silently drop the ids).
#[test]
fn email_get_list_decode_fails_closed() {
    assert!(
        super::decode_email_get_list(&json!({})).is_err(),
        "a missing `list` is an error"
    );
    assert!(
        super::decode_email_get_list(&json!({"list": [{"id": 123}]})).is_err(),
        "a malformed element is an error, not an empty list"
    );
    assert_eq!(
        super::decode_email_get_list(&json!({"list": []}))
            .expect("a valid empty list is Ok")
            .len(),
        0
    );
}

#[tokio::test]
async fn get_email_strict_selects_the_requested_row_not_the_last() {
    use axum::routing::{get, post};

    #[derive(Clone)]
    struct Ctl {
        base: String,
    }
    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": ctl.base,
            "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
            "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
            "eventSourceUrl": format!("{}/eventsource", ctl.base),
            "state": "s",
            "username": "u",
            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
        }))
    }
    async fn api(body: String) -> axum::response::Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = if name == "Email/get" {
                // Hostile backend: the OTHER row first, the requested row LAST.
                json!({"accountId": "a", "state": "S", "list": [
                    {"id": "B", "threadId": "t", "mailboxIds": {"mbx": true}, "keywords": {}, "subject": "b", "receivedAt": "2026-11-10T12:00:00Z", "preview": "p", "hasAttachment": false},
                    {"id": "A", "threadId": "t", "mailboxIds": {"mbx": true}, "keywords": {}, "subject": "a", "receivedAt": "2026-11-10T12:00:00Z", "preview": "p", "hasAttachment": false}
                ]})
            } else {
                json!({"accountId": "a"})
            };
            responses.push(json!([name, result, cid]));
        }
        let resp = json!({"methodResponses": responses, "sessionState": "s"});
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(Ctl { base: base.clone() }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let email = client
        .get_email_strict("a", "A", "u", &pw, false)
        .await
        .expect("ok")
        .expect("some");
    assert_eq!(
        email.id.as_deref(),
        Some("A"),
        "must return the REQUESTED row, not the last row in `list`"
    );
}

#[tokio::test]
async fn query_all_mailboxes_rejects_a_get_that_drops_an_id() {
    // A `Mailbox/get` that returns FEWER mailboxes than the query page named
    // would silently omit a live mailbox from the "authoritative" inventory
    // (which `reconcile_deferred_folder_prunes` would then prune). The walk must
    // fail instead of returning an incomplete set.
    use axum::routing::{get, post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let session_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            get(move || {
                let b = session_base.clone();
                async move {
                    let mut s = session_json(&b);
                    s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
                    axum::Json(s)
                }
            }),
        )
        .route(
            "/",
            post(|| async {
                axum::Json(json!({
                    "methodResponses": [
                        ["Mailbox/query", {"accountId":"a","ids":["mb-0","mb-1"],"total":2,"position":0}, "mq0"],
                        ["Mailbox/get", {"accountId":"a","list":[{"id":"mb-0","name":"x","parentId":Value::Null}]}, "mg0"],
                    ],
                    "sessionState": "s"
                }))
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = JmapClient::new(&base).unwrap();
    let pw = SecretString::from("pw");
    let err = client
        .query_all_mailboxes("u", &pw)
        .await
        .expect_err("a Mailbox/get that drops an id must fail the walk");
    assert!(
        err.to_string().contains("Mailbox/get returned"),
        "the dropped-id mismatch surfaces as a typed walk error, got: {err}"
    );
}

/// `Email/query`'s `ids` is a REQUIRED String[] (RFC 8621 §5.5). A result that
/// omits it, or carries a non-string element, is malformed — answering `Ok([])`
/// would turn a backend bug into a successful "nothing matches" (the EWS
/// category collector would report an empty category set). Mutation caught:
/// `.and_then(|v| v.as_array()).unwrap_or_default()`.
#[tokio::test]
async fn query_email_ids_fails_closed_on_a_malformed_result() {
    let pw = SecretString::from("pw");
    for (name, result) in [
        ("missing ids", json!({ "queryState": "q" })),
        ("non-array ids", json!({ "ids": "m1" })),
        ("non-string element", json!({ "ids": ["m1", 7] })),
    ] {
        let response = json!({
            "methodResponses": [["Email/query", result, "q0"]]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let err = client
            .query_email_ids(QueryEmailsParams {
                account_id: "a",
                filter: None,
                sort: None,
                position: 0,
                limit: 100,
                anchor: None,
                anchor_offset: 0,
                username: "u",
                password: &pw,
            })
            .await
            .err()
            .unwrap_or_else(|| panic!("{name}: a malformed result must be a typed error"));
        assert!(err.to_string().contains("Email/query"), "{name}: {err}");
    }

    // A genuine empty list is still a valid result.
    let response = json!({
        "methodResponses": [["Email/query", { "ids": [], "queryState": "q" }, "q0"]]
    });
    let base = spawn_stub_jmap_api_server(response).await;
    let client = JmapClient::new(&base).unwrap();
    let ids = client
        .query_email_ids(QueryEmailsParams {
            account_id: "a",
            filter: None,
            sort: None,
            position: 0,
            limit: 100,
            anchor: None,
            anchor_offset: 0,
            username: "u",
            password: &pw,
        })
        .await
        .expect("an empty list is a legitimate result");
    assert!(ids.is_empty());
}

/// `read_error_preview` retains EXACTLY `limit` input bytes: a body at the
/// limit is kept whole, one byte past it is clipped to the limit (the tail is
/// absent). A `>`/`>=` change to the slice, or an off-by-one in the chunk
/// accounting, moves the boundary and is caught here.
///
/// The worst-case OUTPUT is also asserted: `from_utf8_lossy` expands each
/// invalid byte to a 3-byte U+FFFD, so a body of invalid UTF-8 at the limit
/// produces `3 * limit` bytes — never the body's own size.
#[tokio::test]
async fn error_preview_is_exact_at_the_limit_and_bounded_for_invalid_utf8() {
    use axum::routing::get;

    const LIMIT: usize = 4096;
    async fn preview_of(body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = move || {
            let body = body.clone();
            async move { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, body) }
        };
        let app = axum::Router::new().route("/x", get(handler));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/x"))
            .send()
            .await
            .expect("stub responds");
        super::read_error_preview(resp, LIMIT).await
    }

    // Exactly at the limit: the whole body is retained.
    let at = preview_of(vec![b'a'; LIMIT]).await;
    assert_eq!(
        at.len(),
        LIMIT,
        "a body exactly at the preview limit must be retained in full"
    );

    // One byte past: the prefix is retained, the last byte is dropped.
    let mut past = vec![b'a'; LIMIT];
    past.push(b'Z');
    let clipped = preview_of(past).await;
    assert_eq!(
        clipped.len(),
        LIMIT,
        "a body one byte past the limit must be clipped to exactly the limit"
    );
    assert!(
        !clipped.contains('Z'),
        "the byte past the limit must not be retained"
    );

    // Invalid UTF-8 at the limit: 3 output bytes per retained byte, bounded.
    let lossy = preview_of(vec![0xFF; LIMIT]).await;
    assert_eq!(
        lossy.len(),
        3 * LIMIT,
        "the documented worst case is 3 bytes of U+FFFD per retained input byte"
    );
}

/// A non-success session response goes through `read_error_preview`, which
/// must RETAIN a prefix of the body and stay BOUNDED. Driving `get_session`
/// (not the reader) is what proves the preview is wired into the real error
/// path: replacing it with an unbounded `Response::text()` would put the whole
/// 1 MiB body into the error message and fail the bound below.
#[tokio::test]
async fn get_session_error_preview_is_bounded_but_keeps_the_prefix() {
    use axum::routing::get;

    let body = format!("PREFIX-MARKER{}TAIL-MARKER", "x".repeat(1024 * 1024));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handler = move || {
        let body = body.clone();
        async move {
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                [(axum::http::header::CONTENT_TYPE, "text/plain")],
                body,
            )
        }
    };
    let app = axum::Router::new().route("/session", get(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = JmapClient::new(&format!("http://127.0.0.1:{port}")).unwrap();
    let err = client
        .get_session("u", &SecretString::from("pw"))
        .await
        .expect_err("a 500 session response must be an error");
    let text = err.to_string();
    assert!(
        text.contains("PREFIX-MARKER"),
        "the preview keeps the prefix: {text}"
    );
    assert!(
        !text.contains("TAIL-MARKER"),
        "the preview must be bounded, not the whole body"
    );
    assert!(
        text.len() < 8 * 1024,
        "the error message must stay small, got {} bytes",
        text.len()
    );
}

#[test]
fn session_max_objects_in_set_reads_advertised_cap() {
    let mut session: JmapSession =
        serde_json::from_value(session_json("http://x")).expect("session");
    assert_eq!(
        session_max_objects_in_set(&session),
        DEFAULT_MAX_OBJECTS_IN_GET,
        "absent core capability falls back to the default"
    );
    session.capabilities.insert(
        JMAP_CORE_CAPABILITY.to_string(),
        json!({ "maxObjectsInSet": 100 }),
    );
    assert_eq!(session_max_objects_in_set(&session), 100);
    session.capabilities.insert(
        JMAP_CORE_CAPABILITY.to_string(),
        json!({ "maxObjectsInSet": 0 }),
    );
    assert_eq!(session_max_objects_in_set(&session), 1);
}

#[test]
fn set_batch_limit_is_capped_by_the_advertised_set_cap() {
    let client = JmapClient::new("http://x").expect("client");
    let mut session: JmapSession =
        serde_json::from_value(session_json("http://x")).expect("session");
    session.capabilities.insert(
        JMAP_CORE_CAPABILITY.to_string(),
        json!({ "maxObjectsInSet": 100 }),
    );
    assert_eq!(client.set_batch_limit(&session), 100);
    session.capabilities.insert(
        JMAP_CORE_CAPABILITY.to_string(),
        json!({ "maxObjectsInSet": 100_000 }),
    );
    assert_eq!(
        client.set_batch_limit(&session),
        JmapClient::COPY_BATCH,
        "the hard cap wins over a larger advertised value"
    );
}

#[test]
fn header_section_len_stops_at_the_first_blank_line() {
    assert_eq!(header_section_len(b"a: b\r\n\r\nbody"), 8);
    assert_eq!(header_section_len(b"a: b\n\nbody"), 6);
    assert_eq!(
        header_section_len(b"a: b\nbody"),
        9,
        "no blank line: the whole input is the header section"
    );
}

#[test]
fn check_header_section_refuses_only_an_oversized_header() {
    let small = b"From: a@b\r\nTo: c@d\r\n\r\nbody";
    assert!(check_header_section(small, 64).is_ok());
    let mut huge = Vec::new();
    huge.extend_from_slice(b"X-Pad: ");
    huge.extend(std::iter::repeat_n(b'a', 128));
    huge.extend_from_slice(b"\r\n\r\nbody");
    let err = check_header_section(&huge, 64).expect_err("must refuse");
    let typed = err
        .downcast_ref::<HeaderSectionTooLarge>()
        .expect("typed error");
    assert_eq!(typed.limit, 64);
    assert!(typed.size > 64);
    // The documented backend cap is 1 MiB; a normal message fits.
    assert!(check_header_section(b"From: a@b\r\n\r\nbody", MAX_EMAIL_HEADER_BYTES).is_ok());
}

#[test]
fn availability_method_error_classifies_backend_conditions() {
    let unsupported = availability_method_error(&json!({"type": "unknownMethod"}));
    assert!(
        unsupported
            .downcast_ref::<AvailabilityUnsupported>()
            .is_some()
    );
    let not_found = availability_method_error(&json!({"type": "notFound"}));
    assert!(
        not_found
            .downcast_ref::<AvailabilityUnsupported>()
            .is_some()
    );
    let forbidden =
        availability_method_error(&json!({"type": "forbidden", "description": "denied"}));
    let forbidden = forbidden
        .downcast_ref::<AvailabilityForbidden>()
        .expect("forbidden is typed so a refusal never becomes an all-free view");
    assert!(forbidden.0.contains("denied"));
    let other = availability_method_error(&json!({"type": "serverFail"}));
    assert!(other.downcast_ref::<AvailabilityForbidden>().is_none());
    assert!(other.downcast_ref::<AvailabilityUnsupported>().is_none());
    assert!(other.to_string().contains("serverFail"));
}

#[test]
fn header_section_bound_is_exact_at_the_ceiling() {
    // The guard is `>`, so a header section of exactly `limit` bytes is
    // ACCEPTED and one byte more is refused; a `>=` mutation must fail this.
    // 60 bytes of header + the 4-byte blank line = 64.
    let mut at = b"X-Pad: ".to_vec();
    at.extend(std::iter::repeat_n(b'a', 60 - at.len()));
    at.extend_from_slice(b"\r\n\r\nbody");
    assert_eq!(header_section_len(&at), 64);
    assert!(check_header_section(&at, 64).is_ok(), "exactly at the cap");

    let mut past = b"X-Pad: ".to_vec();
    past.extend(std::iter::repeat_n(b'a', 61 - past.len()));
    past.extend_from_slice(b"\r\n\r\nbody");
    assert_eq!(header_section_len(&past), 65);
    assert!(check_header_section(&past, 64).is_err(), "one byte past");
}

#[test]
fn header_section_bound_measures_the_header_only() {
    // A huge BODY is not the header section: only the bytes up to the first
    // blank line count, so a 1 MiB body never trips the header cap.
    let mut raw = b"From: a@b\r\nTo: c@d\r\n\r\n".to_vec();
    raw.extend(std::iter::repeat_n(b'x', 2 * 1024 * 1024));
    assert_eq!(header_section_len(&raw), 22);
    assert!(check_header_section(&raw, 22).is_ok());
    assert!(check_header_section(&raw, 21).is_err());
}

// ---------------------------------------------------------------- A1 rules
fn sieve_ref(id: &str, name: Option<&str>, active: bool) -> SieveScriptRef {
    SieveScriptRef {
        id: id.to_string(),
        name: name.map(str::to_string),
        blob_id: None,
        is_active: active,
    }
}

#[test]
fn rule_script_prefers_the_gateway_script() {
    let scripts = vec![
        // v1.3.2 answers with the server-owned script first.
        sieve_ref("managed", Some("managed"), true),
        sieve_ref("s1", Some(JmapClient::SIEVE_SCRIPT_NAME), false),
        sieve_ref("s2", Some("other"), true),
    ];
    let picked = rule_script(&scripts).expect("the gateway script must be selected");
    assert_eq!(picked.id, "s1");
    assert!(picked.is_gateway_script());
}

#[test]
fn rule_script_never_selects_the_managed_script() {
    // Only the server-managed script exists: there is nothing the gateway may
    // write, so the caller must report RulesManagedByServer instead of
    // adopting it.
    let scripts = vec![sieve_ref("managed", Some("managed"), true)];
    assert!(
        rule_script(&scripts).is_none(),
        "the read-only `managed` script must never be the rule script"
    );
    // An id-only match is also the server's document.
    let by_id = vec![sieve_ref("managed", None, true)];
    assert!(rule_script(&by_id).is_none());
}

#[test]
fn rule_script_adopts_a_pre_existing_active_script() {
    // The v1.1.0 path: no gateway-named script, one active user script.
    let scripts = vec![
        sieve_ref("a", Some("vacation"), false),
        sieve_ref("b", Some("mine"), true),
    ];
    let picked = rule_script(&scripts).expect("an active user script is adopted");
    assert_eq!(picked.id, "b");
    assert!(!picked.is_server_managed());
}

// ---------------------------------------------------------- A2 using filter
#[test]
fn session_filter_using_intersects_and_preserves_order() {
    let mut session: JmapSession =
        serde_json::from_value(session_json("http://x")).expect("session");
    session
        .capabilities
        .insert("urn:ietf:params:jmap:mail".to_string(), json!({}));
    session
        .capabilities
        .insert("urn:ietf:params:jmap:submission".to_string(), json!({}));
    let requested = [
        "urn:ietf:params:jmap:mail",
        "urn:ietf:params:jmap:submission",
        "urn:ietf:params:jmap:vacationresponse",
    ];
    let filtered = session_filter_using(&session, &requested);
    assert_eq!(
        filtered,
        vec![
            JMAP_CORE_CAPABILITY,
            "urn:ietf:params:jmap:mail",
            "urn:ietf:params:jmap:submission"
        ],
        "advertised capabilities are kept in the requested order, the unadvertised one is dropped, \
         and the core capability is always first"
    );
    assert!(
        !filtered.contains(&"urn:ietf:params:jmap:vacationresponse"),
        "a capability the session does not advertise must not be requested"
    );
    assert_eq!(
        session_filter_using(&session, &[]),
        vec![JMAP_CORE_CAPABILITY],
        "core is mandatory even with an empty request"
    );
}

// ------------------------------------------------- A3 patch-shape validation
#[test]
fn validate_email_update_patch_accepts_a_single_level_pointer() {
    let ok = json!({ "e1": { "keywords/$seen": true, "mailboxIds/mb2": true } });
    assert!(validate_email_update_patch(&ok).is_ok());
    let whole = json!({ "e1": { "keywords": { "seen": true } } });
    assert!(validate_email_update_patch(&whole).is_ok());
}

#[test]
fn validate_email_update_patch_refuses_a_whole_and_pointer_mix() {
    let mixed = json!({ "e1": { "keywords": {}, "keywords/$seen": true } });
    let err = validate_email_update_patch(&mixed).expect_err("a mixed patch is invalidPatch");
    assert!(err.to_string().contains("mixes"), "{err}");
}

#[test]
fn validate_email_update_patch_refuses_a_deep_or_empty_pointer() {
    let deep = json!({ "e1": { "keywords/$seen/x": true } });
    assert!(validate_email_update_patch(&deep).is_err());
    let empty = json!({ "e1": { "mailboxIds/": true } });
    assert!(validate_email_update_patch(&empty).is_err());
    let not_object = json!({ "e1": 7 });
    assert!(validate_email_update_patch(&not_object).is_err());
    assert!(validate_email_update_patch(&json!([])).is_err());
}

// ------------------------------------------- A5 permanent vs permission send
fn set_error(err_type: &str) -> anyhow::Error {
    let data = json!({
        "notCreated": { "s0": { "type": err_type, "description": "d" } }
    });
    let err = set_error_in(&data, "notCreated").expect("a per-object error");
    anyhow::Error::new(err)
}

#[test]
fn permission_submission_rejection_is_permanent() {
    for err_type in ["forbidden", "accountReadOnly"] {
        let err = set_error(err_type);
        assert!(
            is_permission_submission_rejection(&err),
            "{err_type} is a permission refusal"
        );
        assert!(
            is_permanent_submission_rejection(&err),
            "{err_type} must never fall back to SMTP"
        );
    }
}

#[test]
fn not_found_submission_rejection_is_permanent_but_not_permission() {
    let err = set_error("notFound");
    assert!(is_permanent_submission_rejection(&err));
    assert!(!is_permission_submission_rejection(&err));
}

#[test]
fn cannot_unsend_is_permanent_and_server_fail_is_retryable() {
    assert!(is_permanent_submission_rejection(&set_error(
        "cannotUnsend"
    )));
    let transient = set_error("serverFail");
    assert!(!is_permanent_submission_rejection(&transient));
    assert!(!is_permission_submission_rejection(&transient));
}

// ---------------------------------------------- A4 control-character policy
#[test]
fn strip_control_chars_keeps_tab_cr_lf_and_borrows_clean_text() {
    let clean = "plain text\twith\r\nwhitespace";
    assert!(
        matches!(
            crate::util::strip_control_chars(clean),
            std::borrow::Cow::Borrowed(_)
        ),
        "clean text must not be reallocated"
    );
    assert_eq!(
        crate::util::strip_control_chars("a\u{0}b\u{1}c\u{7f}d"),
        "abcd"
    );
    assert_eq!(
        crate::util::strip_control_chars("keep\tcr\rlf\n"),
        "keep\tcr\rlf\n",
        "TAB/CR/LF are legitimate in a text value"
    );
}

#[test]
fn strip_control_chars_json_walks_nested_documents() {
    let mut doc = json!({
        "title": "ok\u{1}",
        "nested": { "note": ["a\u{2}b", 3, null] },
    });
    crate::util::strip_control_chars_json(&mut doc);
    assert_eq!(doc["title"], "ok");
    assert_eq!(doc["nested"]["note"][0], "ab");
    assert_eq!(doc["nested"]["note"][1], 3);
    assert!(doc["nested"]["note"][2].is_null());
}

// ----------------------------------- A8 chunked destroy/update wiring (wire)
/// A JMAP stub that refuses an over-cap `Email/set` whole with
/// `requestTooLarge` (RFC 8620 §5.3), so a caller that does not chunk fails.
async fn spawn_set_cap_stub(
    max_objects_in_set: usize,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use axum::routing::{get, post};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct SetCapState {
        base: String,
        max: usize,
        recorded: Arc<Mutex<Vec<Value>>>,
    }

    async fn session(axum::Extension(state): axum::Extension<SetCapState>) -> axum::Json<Value> {
        let mut s = session_json(&state.base);
        s["capabilities"] = json!({
            JMAP_CORE_CAPABILITY: { "maxObjectsInSet": state.max },
            "urn:ietf:params:jmap:mail": {},
        });
        axum::Json(s)
    }

    async fn api(
        axum::Extension(state): axum::Extension<SetCapState>,
        axum::Json(body): axum::Json<Value>,
    ) -> axum::Json<Value> {
        state.recorded.lock().unwrap().push(body.clone());
        let calls = body
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default();
        let mut responses = Vec::new();
        for call in calls {
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
            let destroy: Vec<String> = args
                .get("destroy")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let update = args
                .get("update")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let size = destroy.len().max(update.len());
            if size > state.max {
                responses.push(json!([
                    "error",
                    { "type": "requestTooLarge", "description": "over maxObjectsInSet" },
                    id
                ]));
                continue;
            }
            if !destroy.is_empty() {
                responses.push(json!([
                    "Email/set",
                    { "accountId": "acct", "destroyed": destroy, "notDestroyed": {} },
                    id
                ]));
            } else {
                let updated: serde_json::Map<String, Value> =
                    update.keys().map(|k| (k.clone(), Value::Null)).collect();
                responses.push(json!([
                    "Email/set",
                    { "accountId": "acct", "updated": updated, "notUpdated": {} },
                    id
                ]));
            }
        }
        axum::Json(json!({ "methodResponses": responses }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let state = SetCapState {
        base: base.clone(),
        max: max_objects_in_set,
        recorded: Arc::new(Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(state.clone()));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, state.recorded)
}

fn destroy_ids(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("m{i}")).collect()
}

#[tokio::test]
async fn destroy_emails_chunks_over_the_advertised_set_cap() {
    let (base, recorded) = spawn_set_cap_stub(2).await;
    let client = JmapClient::new(&base).expect("client");
    let pw = SecretString::from("pw");
    let total = client
        .destroy_emails("acct", &destroy_ids(5), "u", &pw)
        .await
        .expect("a chunked destroy must succeed where one request would be refused");
    assert_eq!(total, 5, "every id must be reported destroyed");
    let rec = recorded.lock().unwrap().clone();
    let destroys: Vec<usize> = rec
        .iter()
        .filter_map(|b| b.get("methodCalls"))
        .filter_map(|c| c.as_array())
        .flatten()
        .filter_map(|c| c.get(1))
        .filter_map(|args| args.get("destroy"))
        .filter_map(|d| d.as_array())
        .map(|d| d.len())
        .collect();
    assert_eq!(
        destroys,
        vec![2, 2, 1],
        "the batch must respect maxObjectsInSet (2) and keep the tail"
    );
}

#[tokio::test]
async fn destroy_emails_checked_merges_chunk_outcomes() {
    let (base, recorded) = spawn_set_cap_stub(2).await;
    let client = JmapClient::new(&base).expect("client");
    let pw = SecretString::from("pw");
    let outcome = client
        .destroy_emails_checked("acct", &destroy_ids(5), "u", &pw)
        .await
        .expect("chunked checked destroy");
    assert_eq!(outcome.destroyed.len(), 5, "outcomes are merged");
    assert!(outcome.not_destroyed.is_empty());
    assert!(outcome.method_error.is_none());
    assert_eq!(
        recorded.lock().unwrap().len(),
        3,
        "3 chunks for 5 ids at cap 2"
    );
}

#[tokio::test]
async fn update_email_chunks_over_the_advertised_set_cap() {
    let (base, recorded) = spawn_set_cap_stub(2).await;
    let client = JmapClient::new(&base).expect("client");
    let pw = SecretString::from("pw");
    let mut update = serde_json::Map::new();
    for id in destroy_ids(5) {
        update.insert(id, json!({ "keywords/$seen": true }));
    }
    let value = Value::Object(update);
    let outcome = client
        .update_email_checked("acct", &value, "u", &pw)
        .await
        .expect("a chunked update must succeed");
    assert_eq!(outcome.updated.len(), 5, "every id must be updated");
    assert_eq!(
        recorded.lock().unwrap().len(),
        3,
        "3 chunks for 5 ids at cap 2"
    );
}
