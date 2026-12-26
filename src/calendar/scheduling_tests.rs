use super::{
    Attendee, CalendarException, CalendarItem, Document, EasRecurrence, EwsRequestZone,
    NaiveDateTime, ScheduleDisposition, TimeZone, Tz, ensure_organizer_for_scheduling,
    ews_update_request_zone, extract_ews_field, extract_ews_field_doc, extract_ews_fields,
    extract_ews_item_field, localize_gap_tolerant, mark_scheduling_client_side, parse_datetime,
    parse_ews_calendar_item, parse_ews_recurrence, parse_ics_event, render_ics, resolve_ical_tzid,
    scheduling_needed,
};
use chrono::Utc;

#[test]
fn parse_ics_event_ignores_nested_component_properties() {
    // A PARTICIPANT (or any nested sub-component) must not contribute its
    // SUMMARY/DESCRIPTION/etc. to the event's own fields.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:u\r\nDTSTART:20260105T090000Z\r\nDTEND:20260105T100000Z\r\nSUMMARY:Real Subject\r\nDESCRIPTION:real desc\r\nBEGIN:PARTICIPANT\r\nSUMMARY:Ghost Name\r\nDESCRIPTION:ghost desc\r\nEND:PARTICIPANT\r\nATTENDEE;CN=Alice:mailto:alice@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let item = parse_ics_event(ics).expect("parsed event");
    assert_eq!(item.subject, "Real Subject");
    assert_eq!(item.description, "real desc");
    assert_eq!(item.attendees.len(), 1);
    assert_eq!(item.attendees[0].email, "alice@example.com");
}

#[test]
fn resolve_ical_tzid_iana_id_passes_through() {
    assert_eq!(
        resolve_ical_tzid("Europe/Berlin", None).as_deref(),
        Some("Europe/Berlin")
    );
}

#[test]
fn resolve_ical_tzid_windows_registry_name_resolves() {
    // Exchange-authored iCalendar TZIDs are Windows registry ids.
    assert_eq!(
        resolve_ical_tzid("W. Europe Standard Time", None).as_deref(),
        Some("Europe/Berlin")
    );
    assert_eq!(
        resolve_ical_tzid("Pacific Standard Time", None).as_deref(),
        Some("America/Los_Angeles")
    );
}

#[test]
fn resolve_ical_tzid_windows_display_name_resolves() {
    // The "(UTC+01:00) Amsterdam, Berlin, Bern, Rome, Stockholm, Vienna"
    // display-name TZID form Exchange 2007-era iCalendar carries.
    assert_eq!(
        resolve_ical_tzid(
            "(UTC+01:00) Amsterdam, Berlin, Bern, Rome, Stockholm, Vienna",
            None
        )
        .as_deref(),
        Some("Europe/Berlin")
    );
    assert_eq!(
        resolve_ical_tzid("(UTC-08:00) Pacific Time (US & Canada)", None).as_deref(),
        Some("America/Los_Angeles")
    );
}

#[test]
fn resolve_ical_tzid_custom_tzid_resolves_via_vtimezone_structure() {
    // The [MS-ASCMD]-documented custom TZID with an authoritative
    // VTIMEZONE: only the component's rules identify the zone.
    let vtimezone = "BEGIN:VTIMEZONE\r\n\
             TZID:(GMT-08.00) Pacific Time (US & Canada)/Tijuana\r\n\
             BEGIN:STANDARD\r\n\
             DTSTART:16010101T020000\r\n\
             TZOFFSETFROM:-0700\r\n\
             TZOFFSETTO:-0800\r\n\
             RRULE:FREQ=YEARLY;BYDAY=1SU;BYMONTH=11\r\n\
             END:STANDARD\r\n\
             BEGIN:DAYLIGHT\r\n\
             DTSTART:16010101T020000\r\n\
             TZOFFSETFROM:-0800\r\n\
             TZOFFSETTO:-0700\r\n\
             RRULE:FREQ=YEARLY;BYDAY=2SU;BYMONTH=3\r\n\
             END:DAYLIGHT\r\n\
             END:VTIMEZONE\r\n";
    assert_eq!(
        resolve_ical_tzid(
            "(GMT-08.00) Pacific Time (US & Canada)/Tijuana",
            Some(vtimezone)
        )
        .as_deref(),
        Some("America/Los_Angeles")
    );
}

#[test]
fn parse_ics_resolves_windows_tzid_and_keeps_local_time() {
    // §14 wire proof: an Exchange-authored VEVENT whose TZID is a Windows
    // registry id and whose DTSTART is wall-clock must land on the exact
    // UTC instant — 09:00 Berlin summer time == 07:00 UTC (CEST +02:00),
    // not 09:00 UTC (the old naive fallback).
    let ics = "BEGIN:VCALENDAR\r\n\
             PRODID:-//Exchange//EN\r\n\
             BEGIN:VEVENT\r\n\
             UID:tzid-test@example.com\r\n\
             DTSTART;TZID=W. Europe Standard Time:20250701T090000\r\n\
             DTEND;TZID=W. Europe Standard Time:20250701T100000\r\n\
             SUMMARY:TZID resolution test\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("parses");
    assert_eq!(ev.start, parse_datetime("20250701T070000Z").unwrap());
    assert_eq!(ev.end, parse_datetime("20250701T080000Z").unwrap());
    assert_eq!(
        ev.timezone.as_deref(),
        Some("Europe/Berlin"),
        "the item must carry the RESOLVED IANA id, not the raw TZID"
    );
}

#[test]
fn parse_ics_resolves_custom_tzid_via_vtimezone() {
    // Same instant-keeping guarantee for a fully custom TZID that only
    // its VTIMEZONE block identifies.
    let ics = "BEGIN:VCALENDAR\r\n\
             PRODID:-//Exchange//EN\r\n\
             BEGIN:VTIMEZONE\r\n\
             TZID:(GMT-08.00) Pacific Time (US & Canada)/Tijuana\r\n\
             BEGIN:STANDARD\r\n\
             DTSTART:16010101T020000\r\n\
             TZOFFSETFROM:-0700\r\n\
             TZOFFSETTO:-0800\r\n\
             RRULE:FREQ=YEARLY;BYDAY=1SU;BYMONTH=11\r\n\
             END:STANDARD\r\n\
             BEGIN:DAYLIGHT\r\n\
             DTSTART:16010101T020000\r\n\
             TZOFFSETFROM:-0800\r\n\
             TZOFFSETTO:-0700\r\n\
             RRULE:FREQ=YEARLY;BYDAY=2SU;BYMONTH=3\r\n\
             END:DAYLIGHT\r\n\
             END:VTIMEZONE\r\n\
             BEGIN:VEVENT\r\n\
             UID:tzid-vtimezone-test@example.com\r\n\
             DTSTART;TZID=(GMT-08.00) Pacific Time (US & Canada)/Tijuana:20250701T090000\r\n\
             DTEND;TZID=(GMT-08.00) Pacific Time (US & Canada)/Tijuana:20250701T100000\r\n\
             SUMMARY:VTIMEZONE resolution test\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("parses");
    assert_eq!(ev.start, parse_datetime("20250701T160000Z").unwrap());
    assert_eq!(ev.end, parse_datetime("20250701T170000Z").unwrap());
}

#[test]
fn parse_ics_event_localizes_each_property_in_its_own_tzid() {
    // RFC 5545 §3.8.2.2/§3.8.5.3: every date-time property carries its
    // own TZID — a `DTSTART;TZID=A` may pair with `DTEND;TZID=B`. The
    // parser must resolve EACH property's zone independently, never
    // reuse the first property's zone for the rest (the latch bug this
    // regression pins: DTEND used to inherit DTSTART's zone).
    let ics = "BEGIN:VCALENDAR\r\n\
             PRODID:-//Exchange//EN\r\n\
             BEGIN:VEVENT\r\n\
             UID:per-property-tzid@example.com\r\n\
             DTSTART;TZID=America/Los_Angeles:20250701T090000\r\n\
             DTEND;TZID=Europe/Berlin:20250701T180000\r\n\
             SUMMARY:Per-property TZID\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("parses");
    assert_eq!(
        ev.start,
        parse_datetime("20250701T160000Z").unwrap(),
        "DTSTART must localize in America/Los_Angeles"
    );
    assert_eq!(
        ev.end,
        parse_datetime("20250701T160000Z").unwrap(),
        "DTEND must localize in Europe/Berlin (18:00 CEST), not LA"
    );
}

#[test]
fn item_field_extraction_never_matches_the_soap_envelope_body() {
    // A legacy UpdateItem without a real `t:Body` used to read the SOAP
    // envelope's own `<s:Body>` indentation as the message body and store it
    // as the event description, erasing the stored one.
    let envelope_without_body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <s:Body>
    <m:UpdateItem><m:ItemChanges><t:ItemChange><t:ItemId Id="cal-1"/></t:ItemChange></m:ItemChanges></m:UpdateItem>
  </s:Body>
</s:Envelope>"#;
    assert_eq!(
        extract_ews_item_field(envelope_without_body, b"Body"),
        None,
        "the SOAP envelope's own Body is not the item body"
    );

    let envelope_with_body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <s:Body>
    <t:CalendarItem><t:Body BodyType="Text">Agenda text</t:Body></t:CalendarItem>
  </s:Body>
</s:Envelope>"#;
    assert_eq!(
        extract_ews_item_field(envelope_with_body, b"Body").as_deref(),
        Some("Agenda text"),
        "a real item Body is still extracted from inside the envelope"
    );

    let text_body = r#"<t:CalendarItem><t:TextBody>Plain</t:TextBody></t:CalendarItem>"#;
    assert_eq!(
        extract_ews_item_field(text_body, b"TextBody").as_deref(),
        Some("Plain")
    );
}

#[test]
fn parse_ews_calendar_item_ignores_the_envelope_body() {
    let xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <s:Body>
    <t:CalendarItem>
      <t:Subject>Envelope body must not leak</t:Subject>
      <t:Start>2025-07-01T09:00:00Z</t:Start>
      <t:End>2025-07-01T10:00:00Z</t:End>
    </t:CalendarItem>
  </s:Body>
</s:Envelope>"#;
    let item = parse_ews_calendar_item(xml).expect("parses");
    assert_eq!(
        item.description, "",
        "the envelope Body is not a description"
    );
    assert_eq!(item.subject, "Envelope body must not leak");
}

#[test]
fn sub_minute_duration_keeps_second_precision() {
    // RFC 5545 §3.3.6 allows a second-level DURATION; truncating it to
    // whole minutes made `PT30S` a zero-length event.
    let ics = "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VEVENT\r\n\
             UID:seconds@example.com\r\n\
             DTSTART:20260115T090000Z\r\n\
             DURATION:PT30S\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("a PT30S event must parse");
    assert_eq!(
        ev.end.timestamp() - ev.start.timestamp(),
        30,
        "DURATION:PT30S is a 30-second event"
    );
}

#[test]
fn nominal_day_duration_keeps_wall_clock_across_dst() {
    // RFC 5545 §3.3.6: whole days are NOMINAL. A `P1D` event starting at
    // 09:00 America/New_York the day before the spring-forward transition
    // ends at 09:00 local the next day (23 elapsed hours), while `PT24H`
    // stays exactly 24 elapsed hours.
    let daily = "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VEVENT\r\n\
             UID:nominal-day@example.com\r\n\
             DTSTART;TZID=America/New_York:20250308T090000\r\n\
             DURATION:P1D\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(daily).expect("a P1D event parses");
    let expected_local = chrono::NaiveDate::from_ymd_opt(2025, 3, 9)
        .unwrap()
        .and_hms_opt(9, 0, 0)
        .unwrap();
    let tz: Tz = "America/New_York".parse().unwrap();
    let expected = expected_local
        .and_local_timezone(tz)
        .earliest()
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(ev.end, expected, "P1D must keep 09:00 local across DST");
    assert_eq!(ev.end.timestamp() - ev.start.timestamp(), 23 * 3600);

    let elapsed = daily.replace("DURATION:P1D", "DURATION:PT24H");
    let ev = parse_ics_event(&elapsed).expect("a PT24H event parses");
    assert_eq!(
        ev.end.timestamp() - ev.start.timestamp(),
        24 * 3600,
        "PT24H is elapsed time, not a nominal day"
    );
}

#[test]
fn unreadable_duration_fails_closed() {
    // An explicit but unreadable DURATION that would supply the end must
    // not become a zero-length event that is then written back.
    let ics = "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VEVENT\r\n\
             UID:bad-duration@example.com\r\n\
             DTSTART:20260115T090000Z\r\n\
             DURATION:not-a-duration\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    assert!(
        parse_ics_event(ics).is_none(),
        "an explicit unreadable DURATION must be rejected"
    );
}

#[test]
fn non_positive_vevent_duration_is_rejected() {
    // RFC 5545 §3.8.5.3: a VEVENT DURATION MUST be positive. A negative (or
    // zero) value would put the end at/before the start and collapse the
    // event to zero length on write-back.
    for bad in ["-PT1H", "PT0S", "P0D"] {
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
                 UID:non-positive@example.com\r\nDTSTART:20260115T090000Z\r\n\
                 DURATION:{bad}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        assert!(
            parse_ics_event(&ics).is_none(),
            "a non-positive VEVENT DURATION ({bad}) must be rejected"
        );
    }
    // A signed ALARM trigger keeps its signed semantics (the VEVENT
    // restriction does not apply to VALARM).
    let alarm = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:alarm@example.com\r\nDTSTART:20260115T090000Z\r\n\
             DTEND:20260115T100000Z\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\n\
             TRIGGER:-PT15M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    assert_eq!(parse_ics_event(alarm).expect("parses").reminder, Some(-15));
}

#[test]
fn duration_property_name_is_case_insensitive() {
    // RFC 5545 §3.1: property names are case-insensitive, and parameters
    // may follow the name.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:lower-duration@example.com\r\nDTSTART:20260115T090000Z\r\n\
             Duration:PT30M\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("a lowercase DURATION parses");
    assert_eq!(ev.end.timestamp() - ev.start.timestamp(), 30 * 60);
}

#[test]
fn dtend_property_name_is_case_insensitive() {
    // RFC 5545 §3.1: property names are case-insensitive. A `dtend:` that
    // was not recognised would leave `dtend_present` false and turn a
    // supplied one-hour event into a zero-length one.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:lower-dtend@example.com\r\nDTSTART:20260115T090000Z\r\n\
             dtend:20260115T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("a lowercase DTEND parses");
    assert_eq!(ev.end.timestamp() - ev.start.timestamp(), 3_600);
}

#[test]
fn all_day_event_with_sub_day_duration_fails_closed() {
    // RFC 5545 §3.3.6: a DATE-valued DTSTART may only carry a whole-day
    // (or week) DURATION. `PT12H` is malformed; reinterpreting it would
    // produce an all-day item with a noon end, which the date-only writer
    // then silently widens back to a full day.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:allday-subday@example.com\r\nDTSTART;VALUE=DATE:20260115\r\n\
             DURATION:PT12H\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("the event itself still parses");
    assert_eq!(
        ev.end.signed_duration_since(ev.start),
        chrono::Duration::days(1),
        "a malformed sub-day DURATION falls back to the one-day default"
    );
    // A whole-day DURATION for the same start stays authoritative.
    let ok = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:allday-days@example.com\r\nDTSTART;VALUE=DATE:20260115\r\n\
             DURATION:P3D\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(ok).expect("parses");
    assert_eq!(
        ev.end.signed_duration_since(ev.start),
        chrono::Duration::days(3)
    );
}

#[test]
fn moved_exception_without_end_keeps_the_master_length() {
    // An override that carries only a moved start (no DTEND, no DURATION)
    // is the master component with changed fields, so its length comes from
    // the series. It must not be turned into a zero-length instance.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:moved-no-end@example.com\r\nDTSTART:20260115T090000Z\r\n\
             DTEND:20260115T100000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\n\
             END:VEVENT\r\nBEGIN:VEVENT\r\nUID:moved-no-end@example.com\r\n\
             RECURRENCE-ID:20260116T090000Z\r\nDTSTART:20260116T140000Z\r\n\
             END:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("the master parses");
    assert_eq!(ev.exceptions.len(), 1);
    assert_eq!(
        ev.exceptions[0].end, None,
        "an unset exception end must stay unset so render inherits"
    );
    assert_eq!(
        ev.exceptions[0].start,
        Some(parse_datetime("20260116T140000Z").unwrap())
    );
}

#[test]
fn duration_arithmetic_uses_dtstart_zone_not_display_zone() {
    // RFC 5545 §3.3.6: nominal days are applied in DTSTART's OWN zone. A UTC
    // DTSTART must stay UTC even when the item carries a display zone.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:utc-nominal@example.com\r\nDTSTART:20250308T140000Z\r\n\
             DURATION:P1D\r\nX-EAS-TIMEZONE:America/New_York\r\n\
             END:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("parses");
    assert_eq!(
        ev.end.timestamp() - ev.start.timestamp(),
        24 * 3600,
        "a UTC DTSTART keeps 24 elapsed hours for P1D"
    );
    assert_eq!(
        ev.end.format("%Y%m%dT%H%M%SZ").to_string(),
        "20250309T140000Z"
    );
}

#[test]
fn exception_with_unreadable_dtend_inherits_master_duration() {
    // An explicit but unreadable exception DTEND must not publish a
    // ZERO-LENGTH override: the moved instance keeps its new start and
    // inherits the master's one-hour span.
    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
             UID:moved-instance@example.com\r\nDTSTART:20260115T090000Z\r\n\
             DTEND:20260115T100000Z\r\nRRULE:FREQ=DAILY;COUNT=3\r\n\
             END:VEVENT\r\nBEGIN:VEVENT\r\nUID:moved-instance@example.com\r\n\
             RECURRENCE-ID:20260116T090000Z\r\nDTSTART:20260116T140000Z\r\n\
             DTEND;TZID=Not/AZone:20260116T150000\r\nEND:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("the master still parses");
    assert_eq!(ev.exceptions.len(), 1);
    let exception = &ev.exceptions[0];
    assert_eq!(
        exception.end, None,
        "no zero-length override may be published"
    );
    assert!(exception.start.is_some(), "the moved start is preserved");
    let rendered = render_ics(&ev);
    // The instance inherits the master's one-hour duration, not a zero span.
    assert!(
        rendered.matches("DTEND").count() >= 1,
        "the rendered instance must carry an end: {rendered}"
    );
}

#[test]
fn positive_duration_sign_parses() {
    // RFC 5545 §3.3.6 dur-value allows an optional leading "+".
    assert_eq!(
        crate::ical_parser::parse_ical_duration_seconds("+PT30S").unwrap(),
        30
    );
    assert_eq!(
        crate::ical_parser::parse_ical_duration_seconds("PT30S").unwrap(),
        30
    );
    assert!(
        crate::ical_parser::parse_ical_duration_seconds("P99999999999Y").is_err(),
        "an absurd duration is a parse error, never a panicking cast"
    );
}

#[test]
fn render_ics_preserves_nominal_duration_for_recurring_master() {
    // RFC 5545 §3.8.5.3: a DURATION-based master keeps its nominal length on
    // write-back instead of being pinned to one exact DTEND span.
    let ics = "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VEVENT\r\n\
             UID:dur-master@example.com\r\n\
             DTSTART;TZID=America/New_York:20250308T090000\r\n\
             DURATION:P1D\r\n\
             RRULE:FREQ=DAILY;COUNT=5\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("parses");
    let rendered = render_ics(&ev);
    assert!(
        rendered.contains("DURATION:P1D"),
        "a preserved nominal duration must be re-emitted: {rendered}"
    );
    assert!(
        !rendered.contains("DTEND"),
        "no exact DTEND may replace a DURATION-based master: {rendered}"
    );

    // A client edit that moves the end invalidates the preserved text, so
    // the exact DTEND is emitted instead of a stale span.
    let mut edited = ev.clone();
    edited.end += chrono::Duration::hours(1);
    let rendered = render_ics(&edited);
    assert!(
        rendered.contains("DTEND") && !rendered.contains("DURATION:P1D"),
        "a moved end must fall back to DTEND: {rendered}"
    );
}

#[test]
fn explicit_unreadable_dtend_fails_closed() {
    // A DTEND that is PRESENT but unreadable (a naive value under an
    // unresolvable TZID) must not degrade into a zero-length event that is
    // then written back as the event's own end.
    let ics = "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VEVENT\r\n\
             UID:bad-dtend@example.com\r\n\
             DTSTART:20260115T090000Z\r\n\
             DTEND;TZID=Not/AZone:20260115T100000\r\n\
             SUMMARY:Unreadable end\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    assert!(
        parse_ics_event(ics).is_none(),
        "an explicit but unreadable DTEND must be rejected, not defaulted"
    );

    // An OMITTED DTEND keeps the documented fallback (DURATION here).
    let no_dtend = "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VEVENT\r\n\
             UID:no-dtend@example.com\r\n\
             DTSTART:20260115T090000Z\r\n\
             DURATION:PT1H\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(no_dtend).expect("an omitted DTEND still parses");
    assert_eq!(ev.end.timestamp() - ev.start.timestamp(), 3600);
}

#[test]
fn zero_length_timed_event_renders_without_dtend() {
    // RFC 5545 §3.8.2.2: DTEND MUST be later than DTSTART, so a zero-length
    // timed event is written with DTSTART alone (§3.6.1).
    let start = parse_datetime("20260115T090000Z").unwrap();
    for tz in [None, Some("Europe/Berlin".to_string())] {
        let item = CalendarItem {
            uid: "zero@example.com".to_string(),
            subject: "Zero".to_string(),
            start,
            end: start,
            timezone: tz.clone(),
            ..Default::default()
        };
        let ics = render_ics(&item);
        assert!(
            !ics.contains("DTEND"),
            "a zero-length timed event must not carry DTEND (tz={tz:?}): {ics}"
        );
        assert!(
            ics.contains("DTSTART"),
            "DTSTART must still be written: {ics}"
        );
    }
}

#[test]
fn item_field_lenient_extraction_skips_an_undeclared_prefix_envelope_body() {
    // An undeclared prefix forces the quick-xml fallback; it must apply the
    // same envelope exclusion as the strict path.
    let xml = r#"<s:Envelope>
  <s:Body>
    <m:UpdateItem><m:ItemChanges/></m:UpdateItem>
  </s:Body>
</s:Envelope>"#;
    assert_eq!(
        extract_ews_item_field(xml, b"Body"),
        None,
        "the envelope's own Body must never be read as the item body"
    );

    let with_body = r#"<s:Envelope>
  <s:Body>
    <t:CalendarItem><t:Body>Agenda</t:Body></t:CalendarItem>
  </s:Body>
</s:Envelope>"#;
    assert_eq!(
        extract_ews_item_field(with_body, b"Body").as_deref(),
        Some("Agenda")
    );
}

#[test]
fn duration_only_event_derives_its_end() {
    // Stalwart's JSCalendar events carry `duration` (never `end`), and the
    // calcard exporter renders it as `DURATION`. A reader that only honours
    // `DTEND` cannot read the gateway's own JMAP-derived events at all.
    let ics = "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VEVENT\r\n\
             UID:duration-only@example.com\r\n\
             DTSTART:20260115T090000Z\r\n\
             DURATION:PT30M\r\n\
             SUMMARY:Half hour\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    let ev = parse_ics_event(ics).expect("a DURATION-only event must parse");
    assert_eq!(ev.start, parse_datetime("20260115T090000Z").unwrap());
    assert_eq!(
        ev.end,
        parse_datetime("20260115T093000Z").unwrap(),
        "DTSTART + DURATION is the end instant (RFC 5545 §3.6.1)"
    );
    assert_eq!(ev.subject, "Half hour");
}

#[test]
fn missing_dtend_and_duration_yields_zero_length_or_all_day_span() {
    let timed = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:t@example.com\r\n\
             DTSTART:20260115T090000Z\r\nSUMMARY:Point\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(timed).expect("a timed event needs no DTEND");
    assert_eq!(
        ev.end, ev.start,
        "a timed event without DTEND is zero-length"
    );

    let all_day = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a@example.com\r\n\
             DTSTART;VALUE=DATE:20260115\r\nSUMMARY:Day\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let ev = parse_ics_event(all_day).expect("a DATE event needs no DTEND");
    assert_eq!(
        ev.end.signed_duration_since(ev.start),
        chrono::Duration::days(1),
        "a DATE-valued DTSTART spans one day (RFC 5545 §3.6.1)"
    );
}

#[test]
fn parse_ics_event_unknown_tzid_naive_value_has_no_instant() {
    // A TZID the resolver cannot identify leaves a NAIVE value with no
    // honest instant: fail closed (no event) rather than silently reading
    // it as UTC, which would drift the meeting by the unknown zone's
    // offset. A UTC-qualified value still parses — it needs no zone.
    let ics = "BEGIN:VCALENDAR\r\n\
             PRODID:-//Exchange//EN\r\n\
             BEGIN:VEVENT\r\n\
             UID:unknown-tzid@example.com\r\n\
             DTSTART;TZID=Custom/Unknown_Zone:20250701T090000\r\n\
             DTEND;TZID=Custom/Unknown_Zone:20250701T100000\r\n\
             SUMMARY:Unresolvable zone\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n";
    assert!(
        parse_ics_event(ics).is_none(),
        "naive value with a supplied-but-unresolved TZID must fail closed"
    );

    let ics_utc = ics.replace("20250701T090000", "20250701T090000Z");
    let ics_utc = ics_utc.replace("20250701T100000", "20250701T100000Z");
    let ev = parse_ics_event(&ics_utc).expect("explicit Z needs no resolvable zone");
    assert_eq!(ev.start, parse_datetime("20250701T090000Z").unwrap());
}

#[test]
fn parse_ews_calendar_item_localises_naive_datetime_via_starttimezone() {
    // Outlook's EWS CreateItem/UpdateItem carries offset-less
    // xs:dateTime values plus the Windows zone on the item
    // ([MS-OXWSMTGS] `StartTimeZone`). Without localisation every such
    // event drifts by the zone offset; with it, 09:00 Pacific Daylight
    // Time is exactly 16:00 UTC.
    let xml = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <t:Subject>Naive Pacific event</t:Subject>
  <t:Start>2025-07-01T09:00:00</t:Start>
  <t:End>2025-07-01T10:00:00</t:End>
  <t:StartTimeZone Id="Pacific Standard Time" Name="(UTC-08:00) Pacific Time (US &amp; Canada)"/>
</t:CalendarItem>"#;
    let item = parse_ews_calendar_item(xml).expect("parses");
    assert_eq!(
        item.start,
        parse_datetime("2025-07-01T16:00:00Z").unwrap_or_else(Utc::now)
    );
    assert_eq!(
        item.timezone.as_deref(),
        Some("America/Los_Angeles"),
        "item timezone must be the RESOLVED IANA id"
    );
}

#[test]
fn extract_ews_field_reads_fragments_with_ancestor_declared_prefixes() {
    // `parse_item_changes` collects `SetItemField` payload fragments whose
    // `t:` prefixes are declared on the SOAP envelope, NOT inside the
    // fragment. `roxmltree::Document::parse` rejects undeclared prefixes,
    // so the strict walk returned nothing for exactly these fragments —
    // and every UpdateItem field change was silently dropped. The
    // prefix-agnostic fallback must read them, including entity-encoded
    // text, while declared documents keep the exact doc-walk behavior.
    let fragment = r#"<t:CalendarItem><t:Subject>Lunch &amp; learn</t:Subject><t:Start>2025-01-15T09:00:00</t:Start></t:CalendarItem>"#;
    assert_eq!(
        extract_ews_field(fragment, b"Start"),
        Some("2025-01-15T09:00:00".to_string()),
        "prefixed fragment with ancestor-declared namespace must extract"
    );
    assert_eq!(
        extract_ews_field(fragment, b"Subject"),
        Some("Lunch & learn".to_string()),
        "entity references must resolve to text"
    );
    assert_eq!(extract_ews_field(fragment, b"Missing"), None);

    // A nested same-name child IS the first document-order match, so the
    // lenient path must agree with the strict walk (which also finds it).
    let nested = r#"<t:CalendarItem><t:Body><t:Start>x</t:Start></t:Body><t:Start>real</t:Start></t:CalendarItem>"#;
    let declared_nested = Document::parse(
            r#"<r xmlns:t="urn:x"><t:CalendarItem><t:Body><t:Start>x</t:Start></t:Body><t:Start>real</t:Start></t:CalendarItem></r>"#,
        )
        .unwrap();
    assert_eq!(
        extract_ews_field(nested, b"Start"),
        extract_ews_field_doc(&declared_nested, b"Start"),
        "lenient fragment extraction must agree with the strict doc walk"
    );
    assert_eq!(extract_ews_field(nested, b"Start"), Some("x".to_string()));

    let declared = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><t:Categories><t:String>Work</t:String><t:String>Focus</t:String></t:Categories></t:CalendarItem>"#;
    assert_eq!(
        extract_ews_fields(declared, b"String"),
        vec!["Work".to_string(), "Focus".to_string()]
    );
    assert_eq!(
        extract_ews_fields(fragment, b"String"),
        Vec::<String>::new(),
        "no matches yields an empty vec, not an error"
    );
}

#[test]
fn parse_ews_calendar_item_supplied_but_unresolved_zone_rejects_naive_values() {
    // A zone the request SUPPLIED but that fails to resolve leaves a
    // naive (offset-less) Start/End with no honest instant: error rather
    // than silently reading them as UTC, which drifts the meeting by the
    // zone's offset (§14 offset-drift failure). Explicit-`Z` values and
    // requests with NO zone at all keep parsing.
    let xml = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <t:Subject>Bogus zone</t:Subject>
  <t:Start>2025-07-01T09:00:00</t:Start>
  <t:End>2025-07-01T10:00:00</t:End>
  <t:StartTimeZone Id="Bogus/No_Such_Zone" Name="(UTC) Nowhere"/>
</t:CalendarItem>"#;
    let err = parse_ews_calendar_item(xml).expect_err("must fail closed");
    assert!(
        err.to_string().contains("Start/StartTime"),
        "error must point at the uninterpretable value: {err}"
    );

    let utc_xml = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <t:Subject>Bogus zone, explicit Z</t:Subject>
  <t:Start>2025-07-01T09:00:00Z</t:Start>
  <t:End>2025-07-01T10:00:00Z</t:End>
  <t:StartTimeZone Id="Bogus/No_Such_Zone" Name="(UTC) Nowhere"/>
</t:CalendarItem>"#;
    let item = parse_ews_calendar_item(utc_xml).expect("explicit Z carries its own instant");
    assert_eq!(item.start, parse_datetime("2025-07-01T09:00:00Z").unwrap());

    let no_zone_xml = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <t:Subject>No zone at all</t:Subject>
  <t:Start>2025-07-01T09:00:00</t:Start>
  <t:End>2025-07-01T10:00:00</t:End>
</t:CalendarItem>"#;
    let item = parse_ews_calendar_item(no_zone_xml).expect("no zone supplied → UTC");
    assert_eq!(item.start, parse_datetime("2025-07-01T09:00:00Z").unwrap());
}

#[test]
fn localize_gap_tolerant_maps_gap_with_pre_transition_offset() {
    // A normal 1h spring-forward gap: Europe/Berlin 2025-03-30 02:30
    // does not exist; the pre-transition offset (+01:00) maps it to
    // 01:30 UTC (RFC 5545/7265 gap policy).
    let naive =
        NaiveDateTime::parse_from_str("2025-03-30T02:30:00", "%Y-%m-%dT%H:%M:%S").expect("naive");
    let dt = localize_gap_tolerant(naive, "Europe/Berlin".parse().expect("tz"))
        .expect("gap is tolerated");
    assert_eq!(dt, parse_datetime("2025-03-30T01:30:00Z").unwrap());

    // An ambiguous fall-back time takes the earlier mapping.
    let fold =
        NaiveDateTime::parse_from_str("2025-10-26T02:30:00", "%Y-%m-%dT%H:%M:%S").expect("naive");
    let dt = localize_gap_tolerant(fold, "Europe/Berlin".parse().expect("tz"))
        .expect("fold is tolerated");
    assert_eq!(dt, parse_datetime("2025-10-26T00:30:00Z").unwrap());
}

#[test]
fn localize_gap_tolerant_survives_date_line_day_skip() {
    // Pacific/Apia skipped all of 2011-12-30 when it jumped UTC-10 →
    // UTC+14: a 24h gap, so a single 12h backward probe still lands
    // inside the gap. The ladder must keep probing until it leaves the
    // transition window and recover the pre-transition offset (-10:00):
    // naive 12:00 wall clock → 22:00 UTC that day.
    let naive =
        NaiveDateTime::parse_from_str("2011-12-30T12:00:00", "%Y-%m-%dT%H:%M:%S").expect("naive");
    let dt = localize_gap_tolerant(naive, "Pacific/Apia".parse().expect("tz"))
        .expect(">12h gap must resolve via the probe ladder");
    assert_eq!(dt, parse_datetime("2011-12-30T22:00:00Z").unwrap());
}

#[test]
fn ews_update_request_zone_resolves_header_and_item_zones() {
    // UpdateItem requests carry the zone either as the SOAP
    // `t:TimeZoneContext` header ([MS-OXWSCORE] §2.2.1.12) or as zone
    // elements inside the SetItemField payloads; element-level zones
    // win over the request-wide header, mirroring
    // `parse_ews_calendar_item`.
    let header_only = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"
  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"
  xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">
  <soap:Header>
    <t:TimeZoneContext><t:TimeZoneDefinition Id="Pacific Standard Time"/></t:TimeZoneContext>
  </soap:Header>
  <soap:Body>
    <m:UpdateItem><m:ItemChanges><t:ItemChange/></m:ItemChanges></m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#;
    let tz = match ews_update_request_zone(header_only) {
        EwsRequestZone::Resolved(tz) => tz,
        other => panic!("header zone must resolve, got {other:?}"),
    };
    assert_eq!(tz, "America/Los_Angeles".parse::<Tz>().unwrap());

    let item_level = r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <m:ItemChanges>
    <t:ItemChange>
      <t:Updates>
        <t:SetItemField><t:FieldURI FieldURI="calendar:StartTimeZone"/>
          <t:CalendarItem><t:StartTimeZone Id="W. Europe Standard Time"/></t:CalendarItem>
        </t:SetItemField>
      </t:Updates>
    </t:ItemChange>
  </m:ItemChanges>
</m:UpdateItem>"#;
    let tz = match ews_update_request_zone(item_level) {
        EwsRequestZone::Resolved(tz) => tz,
        other => panic!("payload zone must resolve, got {other:?}"),
    };
    assert_eq!(tz, "Europe/Berlin".parse::<Tz>().unwrap());

    let bare = r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"></m:UpdateItem>"#;
    assert_eq!(
        ews_update_request_zone(bare),
        EwsRequestZone::Absent,
        "no zone supplied → Absent (naive values read as UTC)"
    );

    // A zone the request SUPPLIED but that maps to no known zone must
    // surface as `Unresolved` — the caller then fails a naive Start/End
    // closed instead of silently reading UTC.
    let unknown = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"
  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <soap:Header>
    <t:TimeZoneContext><t:TimeZoneDefinition Id="Mars/Standard Time"/></t:TimeZoneContext>
  </soap:Header>
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"/>
  </soap:Body>
</soap:Envelope>"#;
    assert_eq!(
        ews_update_request_zone(unknown),
        EwsRequestZone::Unresolved,
        "supplied-but-unknown zone id → Unresolved"
    );
}

#[test]
fn parse_ews_calendar_item_localises_naive_datetime_via_time_zone_context() {
    // The SOAP `TimeZoneContext` header ([MS-OXWSCORE] §2.2.1.12) rides
    // in the envelope; the item itself carries only naive datetimes.
    let xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>
    <t:TimeZoneContext xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <t:TimeZoneDefinition Id="W. Europe Standard Time" Name="(UTC+01:00) Amsterdam, Berlin, Bern, Rome, Stockholm, Vienna"/>
    </t:TimeZoneContext>
  </s:Header>
  <s:Body>
    <m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">
      <m:Items>
        <t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
          <t:Subject>Naive Berlin event</t:Subject>
          <t:Start>2025-07-01T09:00:00</t:Start>
          <t:End>2025-07-01T10:00:00</t:End>
        </t:CalendarItem>
      </m:Items>
    </m:CreateItem>
  </s:Body>
</s:Envelope>"#;
    let item = parse_ews_calendar_item(xml).expect("parses");
    // 09:00 CEST (UTC+2) == 07:00 UTC.
    assert_eq!(item.start, parse_datetime("2025-07-01T07:00:00Z").unwrap());
    assert_eq!(item.end, parse_datetime("2025-07-01T08:00:00Z").unwrap());
    assert_eq!(item.timezone.as_deref(), Some("Europe/Berlin"));
}

#[test]
fn parse_ews_calendar_item_starttimezoneid_element_form() {
    // The `t:StartTimeZoneId`/`t:EndTimeZoneId` element form carries the
    // zone id as element text ([MS-OXWSMTGS] §2.2.2.41).
    let xml = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <t:Subject>Element-form zone</t:Subject>
  <t:Start>2025-01-15T09:00:00</t:Start>
  <t:End>2025-01-15T10:00:00</t:End>
  <t:StartTimeZoneId>Eastern Standard Time</t:StartTimeZoneId>
</t:CalendarItem>"#;
    let item = parse_ews_calendar_item(xml).expect("parses");
    // 09:00 EST (UTC-5) == 14:00 UTC — the January instant proves the
    // STANDARD offset applies, not a DST one.
    assert_eq!(item.start, parse_datetime("2025-01-15T14:00:00Z").unwrap());
    assert_eq!(item.timezone.as_deref(), Some("America/New_York"));
}

#[test]
fn parse_ews_calendar_item_explicit_utc_value_ignores_zone() {
    // A value that already carries `Z` (or an explicit offset) must be
    // read as-is; the request zone never shifts an explicit instant.
    let xml = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <t:Subject>Explicit UTC</t:Subject>
  <t:Start>2025-07-01T09:00:00Z</t:Start>
  <t:End>2025-07-01T10:00:00Z</t:End>
  <t:StartTimeZoneId>Pacific Standard Time</t:StartTimeZoneId>
</t:CalendarItem>"#;
    let item = parse_ews_calendar_item(xml).expect("parses");
    assert_eq!(item.start, parse_datetime("2025-07-01T09:00:00Z").unwrap());
}

#[test]
fn parse_ews_calendar_item_element_zone_overrides_header_context() {
    // Element-level zones beat the request-wide TimeZoneContext header.
    let xml = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
  <s:Header>
    <t:TimeZoneContext xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <t:TimeZoneDefinition Id="W. Europe Standard Time"/>
    </t:TimeZoneContext>
  </s:Header>
  <s:Body>
    <m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">
      <m:Items>
        <t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
          <t:Subject>Zone override</t:Subject>
          <t:Start>2025-07-01T09:00:00</t:Start>
          <t:End>2025-07-01T10:00:00</t:End>
          <t:StartTimeZoneId>Pacific Standard Time</t:StartTimeZoneId>
        </t:CalendarItem>
      </m:Items>
    </m:CreateItem>
  </s:Body>
</s:Envelope>"#;
    let item = parse_ews_calendar_item(xml).expect("parses");
    // 09:00 PDT (UTC-7) == 16:00 UTC — Pacific wins over Berlin context.
    assert_eq!(item.start, parse_datetime("2025-07-01T16:00:00Z").unwrap());
    assert_eq!(item.timezone.as_deref(), Some("America/Los_Angeles"));
}

#[test]
fn parse_ews_calendar_item_dst_gap_instant_is_earliest_mapping() {
    // 02:30 on the US spring-forward gap does not exist; the parser must
    // take the earliest valid mapping (03:30 EDT => 07:30 UTC), the same
    // gap-tolerant policy the iCalendar path uses — never fail the item.
    let xml = r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <t:Subject>Gap event</t:Subject>
  <t:Start>2025-03-09T02:30:00</t:Start>
  <t:End>2025-03-09T03:30:00</t:End>
  <t:StartTimeZoneId>Eastern Standard Time</t:StartTimeZoneId>
</t:CalendarItem>"#;
    let item = parse_ews_calendar_item(xml).expect("parses");
    assert_eq!(item.start, parse_datetime("2025-03-09T07:30:00Z").unwrap());
}

fn sample_event_with_attendee() -> CalendarItem {
    CalendarItem {
        uid: "test-uid".to_string(),
        subject: "Quarterly Review".to_string(),
        start: Utc::now(),
        end: Utc::now() + chrono::Duration::hours(1),
        organizer_email: Some("boss@example.com".to_string()),
        organizer_name: Some("The Boss".to_string()),
        attendees: vec![Attendee {
            email: "alice@example.com".to_string(),
            name: Some("Alice".to_string()),
            attendee_type: Some(1),
            attendee_status: Some(0),
            partstat: Some("NEEDS-ACTION".to_string()),
            schedule_agent: None,
        }],
        ..Default::default()
    }
}

#[test]
fn render_ics_emits_schedule_agent_client() {
    let mut item = sample_event_with_attendee();
    mark_scheduling_client_side(&mut item);
    let ics = render_ics(&item);
    // RFC 5545 line-folds long property lines (75 chars) so the literal
    // "SCHEDULE-AGENT=CLIENT" string may be split across a fold. Unfold
    // (remove CRLF + leading whitespace on continuation lines) before
    // asserting on the logical content.
    let unfolded: String = ics
        .lines()
        .map(|l| l.trim_start().to_string())
        .collect::<Vec<_>>()
        .join("");
    assert!(
        unfolded.contains("SCHEDULE-AGENT=CLIENT:mailto:alice@example.com"),
        "expected ATTENDEE with SCHEDULE-AGENT=CLIENT parameter, got:\n{ics}\nunfolded:\n{unfolded}"
    );
    assert!(
        ics.contains("ATTENDEE"),
        "attendee should be preserved, got:\n{ics}"
    );
}

#[test]
fn render_ics_omits_schedule_agent_when_none() {
    let item = sample_event_with_attendee();
    let ics = render_ics(&item);
    assert!(
        !ics.contains("SCHEDULE-AGENT"),
        "no SCHEDULE-AGENT should be emitted when schedule_agent is None, got:\n{ics}"
    );
}

#[test]
fn mark_scheduling_client_side_preserves_attendee_count() {
    let mut item = sample_event_with_attendee();
    let before = item.attendees.len();
    mark_scheduling_client_side(&mut item);
    let after = item.attendees.len();
    assert_eq!(before, after, "attendee count must not change");
    assert_eq!(item.attendees[0].schedule_agent.as_deref(), Some("CLIENT"));
}

#[test]
fn schedule_disposition_wants_scheduling() {
    assert!(!ScheduleDisposition::SendToNone.wants_scheduling());
    assert!(ScheduleDisposition::SendOnlyToAll.wants_scheduling());
    assert!(ScheduleDisposition::SendToAllAndSaveCopy.wants_scheduling());
    assert!(ScheduleDisposition::SendToChangedOnly.wants_scheduling());
    assert!(ScheduleDisposition::SendToAllAndSaveCopyInclDeleted.wants_scheduling());
    assert!(ScheduleDisposition::SendToChangedAndSaveCopy.wants_scheduling());
}

#[test]
fn scheduling_needed_requires_attendees_and_disposition() {
    let item = sample_event_with_attendee();
    let mut empty = item.clone();
    empty.attendees = vec![];
    assert!(!scheduling_needed(
        &empty,
        ScheduleDisposition::SendToAllAndSaveCopy
    ));
    assert!(scheduling_needed(
        &item,
        ScheduleDisposition::SendToAllAndSaveCopy
    ));
    assert!(!scheduling_needed(&item, ScheduleDisposition::SendToNone));
}

#[test]
fn schedule_disposition_parse_known_values() {
    assert_eq!(
        ScheduleDisposition::parse(Some("SendToNone")),
        Some(ScheduleDisposition::SendToNone)
    );
    assert_eq!(
        ScheduleDisposition::parse(Some("SendToAllAndSaveCopy")),
        Some(ScheduleDisposition::SendToAllAndSaveCopy)
    );
    assert_eq!(
        ScheduleDisposition::parse(Some("  SendOnlyToAll  ")),
        Some(ScheduleDisposition::SendOnlyToAll)
    );
    assert_eq!(ScheduleDisposition::parse(Some("nonsense")), None);
    assert_eq!(ScheduleDisposition::parse(None), None);
}

#[test]
fn ensure_organizer_for_scheduling_adds_when_attendees_present() {
    let mut item = sample_event_with_attendee();
    item.organizer_email = None;
    item.organizer_name = None;
    ensure_organizer_for_scheduling(&mut item, Some("boss@example.com"));
    assert_eq!(item.organizer_email.as_deref(), Some("boss@example.com"));
}

#[test]
fn ensure_organizer_is_noop_without_attendees() {
    let mut item = sample_event_with_attendee();
    item.attendees = vec![];
    item.organizer_email = None;
    ensure_organizer_for_scheduling(&mut item, Some("boss@example.com"));
    assert!(
        item.organizer_email.is_none(),
        "no organizer should be synthesised when there are no attendees"
    );
}

/// DST-crossover recurrence round-trip (audit gap #1). A weekly recurring
/// series anchored in `America/New_York` at 09:00 local, whose window
/// straddles the 2025 spring-forward (March 9), must round-trip through
/// `render_ics` and back through `parse_ics_event` with the original UTC
/// start instant preserved byte-for-byte AND a synthesised VTIMEZONE whose
/// STANDARD/DAYLIGHT offsets (-05:00 / -04:00) and TZID match the
/// authoritative IANA zone (so recurrence exception wall-clock times land
/// on the correct side of the DST boundary on both Outlook clients).
#[test]
fn render_ics_round_trips_dst_crossover_recurrence_with_synthesized_vtimezone() {
    use chrono::{Duration, TimeZone};
    // 09:00 EST = 14:00 UTC on 2025-03-02 (Sunday), well before the
    // March 9 spring-forward. UNTIL is a month later (April 6, after the
    // transition) so the series spans the crossover.
    let start = chrono::Utc.from_utc_datetime(
        &chrono::NaiveDateTime::parse_from_str("2025-03-02T14:00:00", "%Y-%m-%dT%H:%M:%S").unwrap(),
    );
    let item = CalendarItem {
        uid: "dst-crossover-001".to_string(),
        subject: "Weekly Standup".to_string(),
        start,
        end: start + Duration::hours(1),
        all_day: false,
        dtstamp: Some(start),
        timezone: Some("America/New_York".to_string()),
        // No authoritative VTIMEZONE blob (EWS/gateway origin): the gateway
        // must SYNTHESISE one from the IANA id so the edited event round-trips.
        timezone_blob: None,
        rrule: Some("FREQ=WEEKLY;UNTIL=20250406T150000Z".to_string()),
        ..Default::default()
    };

    let ics = render_ics(&item);
    // 1) A VTIMEZONE was synthesised and carries the canonical IANA TZID.
    assert!(
        ics.contains("BEGIN:VTIMEZONE"),
        "synthesised VTIMEZONE missing:\n{ics}"
    );
    assert!(
        ics.contains("TZID:America/New_York"),
        "non-canonical/missing TZID:\n{ics}"
    );
    // 2) The STANDARD/DAYLIGHT offsets are EDT (+1h) -> EST (UTC-5/-4).
    assert!(ics.contains("TZOFFSETTO:-0500"), "missing STD offset -0500");
    assert!(ics.contains("TZOFFSETTO:-0400"), "missing DST offset -0400");
    assert!(
        ics.contains("TZOFFSETFROM:-0500") && ics.contains("TZOFFSETFROM:-0400"),
        "missing TZOFFSETFROM boundaries"
    );
    // 3) The recurrence RRULE was preserved verbatim (authoritative UNTIL).
    assert!(ics.contains("RRULE:FREQ=WEEKLY;UNTIL=20250406T150000Z"));
    // 4) DTSTART carries the IANA TZID (not a bare UTC instant), so the
    //    recurrence engine honours the zone.
    assert!(ics.contains("DTSTART;TZID=America/New_York:20250302T090000"));

    // 5) Round-trip through the parser: the master event must survive with
    //    the same UTC start instant + preserved RRULE + canonical TZID.
    let parsed = parse_ics_event(&ics).expect("round-trip parse");
    assert_eq!(parsed.uid, "dst-crossover-001");
    assert_eq!(
        parsed.start, start,
        "UTC start instant drifted across round-trip"
    );
    assert_eq!(parsed.end, start + Duration::hours(1));
    assert_eq!(parsed.timezone.as_deref(), Some("America/New_York"));
    assert_eq!(
        parsed.rrule.as_deref(),
        Some("FREQ=WEEKLY;UNTIL=20250406T150000Z")
    );
    assert!(
        parsed
            .timezone_blob
            .is_some_and(|b| b.contains("VTIMEZONE")),
        "parser did not capture the round-tripped VTIMEZONE block"
    );
}

/// RFC 5545 §3.6.5: a `DTSTART` inside a `STANDARD`/`DAYLIGHT` subcomponent
/// of a `VTIMEZONE` MUST be a local (date-time) value — a UTC-suffixed
/// `DTSTART` (with trailing `Z`) is explicitly forbidden here, and the EWS
/// rendering of `CalendarItem.Start/End` `StartTimeZone`/`EndTimeZone`
/// relied on the synthesised blob to be a valid `VTIMEZONE` (CJK/`Z`
/// suffixes would make stricter iCalendar parsers reject the whole
/// calendar). Regression guard for the C13 fix.
#[test]
fn render_ics_synthesized_vtimezone_dtstart_is_local_no_trailing_z() {
    use chrono::TimeZone;
    let start = chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "dtstart-no-z-001".to_string(),
        subject: "Weekly Standup".to_string(),
        start,
        end: start + chrono::Duration::hours(1),
        all_day: false,
        dtstamp: Some(start),
        timezone: Some("America/New_York".to_string()),
        timezone_blob: None,
        rrule: Some("FREQ=WEEKLY;UNTIL=20250406T150000Z".to_string()),
        ..Default::default()
    };

    let ics = render_ics(&item);
    // isolate the VTIMEZONE block and audit every DTSTART inside it.
    let tz_start = ics.find("BEGIN:VTIMEZONE").expect("VTIMEZONE present");
    let tz_end = ics[tz_start..]
        .find("END:VTIMEZONE")
        .expect("END:VTIMEZONE present")
        + tz_start
        + "END:VTIMEZONE".len();
    let vtz = &ics[tz_start..tz_end];
    let mut saw_dtstart = false;
    for line in vtz.lines() {
        if let Some(rest) = line.strip_prefix("DTSTART:") {
            saw_dtstart = true;
            assert!(
                !rest.ends_with('Z'),
                "VTIMEZONE DTSTART must be local (no Z): {line}"
            );
        }
    }
    assert!(saw_dtstart, "VTIMEZONE carried no DTSTART:\n{vtz}");
    // The master-event DTSTART (outside the VTIMEZONE) is local+TZID and is
    // itself not UTC-suffixed; ensure the audit didn't mis-flag it by
    // confirming at least one TZID-bearing DTSTART exists outside the block.
    assert!(ics.contains("DTSTART;TZID=America/New_York:20250302T090000"));
}

/// When the authoritative `timezone_blob` is a bare Windows time-zone name
/// (captured from an inbound EWS `MeetingTimeZone` that failed to normalise),
/// it has no `BEGIN:VTIMEZONE` framing and the `icalendar` parser yields
/// `Err` (a property-line with no `:`name-value separator). The gateway must
/// then synthesise the canonical VTIMEZONE from the IANA id — and when even
/// that fails (e.g. the IANA id is unresolvable), it must NOT emit an orphan
/// `DTSTART;TZID=...` referencing a missing VTIMEZONE (RFC 5545 invariant).
/// Regression guard for the C2 + C11 restructure of `render_ics`.
#[test]
fn render_ics_synthesizes_vtimezone_when_blob_is_unparseable_windows_name() {
    use chrono::TimeZone;
    let start = chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "malformed-blob-001".to_string(),
        subject: "Weekly Standup".to_string(),
        start,
        end: start + chrono::Duration::hours(1),
        all_day: false,
        dtstamp: Some(start),
        timezone: Some("America/New_York".to_string()),
        // A bare Windows name (no name-value separator) fails to parse as a
        // VTIMEZONE — exercises the `Err` branch CodeRabbit flagged (C2).
        timezone_blob: Some("Eastern Standard Time".to_string()),
        rrule: Some("FREQ=WEEKLY;UNTIL=20250406T150000Z".to_string()),
        ..Default::default()
    };

    let ics = render_ics(&item);
    // The fallback synthesis must yield a real VTIMEZONE for the IANA id...
    assert!(
        ics.contains("BEGIN:VTIMEZONE"),
        "synthesised VTIMEZONE missing for malformed blob:\n{ics}"
    );
    assert!(
        ics.contains("TZID:America/New_York"),
        "canonical TZID missing:\n{ics}"
    );
    // ...and the master DTSTART must carry the matching TZID (never an orphan
    // — the VTIMEZONE was synthesised).
    assert!(
        ics.contains("DTSTART;TZID=America/New_York:20250302T090000"),
        "master DTSTART missing/Orphaned:\n{ics}"
    );
    // Round-trips through the parser cleanly.
    let parsed = parse_ics_event(&ics).expect("round-trip parse");
    assert_eq!(parsed.start, start);
}

/// A CalDAV-origin event whose authoritative `timezone_blob` is a real
/// iCalendar VTIMEZONE block must be re-emitted byte-for-byte — the
/// synthesised-VTIMEZONE fallback must NOT override the authoritative blob
/// (audit gap #1: "honoured byte-for-byte and re-emitted on edit").
#[test]
fn render_ics_preserves_authoritative_caldav_vtimezone_byte_for_byte() {
    let authoritative = "\
BEGIN:VTIMEZONE\r
TZID:America/New_York\r
BEGIN:DAYLIGHT\r
TZOFFSETFROM:-0500\r
TZOFFSETTO:-0400\r
DTSTART:19700308T020000\r
RRULE:FREQ=YEARLY;BYDAY=2SU;BYMONTH=3\r
END:DAYLIGHT\r
BEGIN:STANDARD\r
TZOFFSETFROM:-0400\r
TZOFFSETTO:-0500\r
DTSTART:19701101T020000\r
RRULE:FREQ=YEARLY;BYDAY=1SU;BYMONTH=11\r
END:STANDARD\r
END:VTIMEZONE";
    let item = CalendarItem {
        uid: "caldav-origin-001".to_string(),
        subject: "Authoritative".to_string(),
        start: chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap(),
        end: chrono::Utc.with_ymd_and_hms(2025, 3, 2, 15, 0, 0).unwrap(),
        all_day: false,
        dtstamp: Some(chrono::Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap()),
        timezone: Some("America/New_York".to_string()),
        timezone_blob: Some(authoritative.to_string()),
        ..Default::default()
    };

    let ics = render_ics(&item);
    // The authoritative RRULE (2SU / 1SU) MUST be present verbatim — the
    // synthesised fallback would instead emit the chronos-derived nth-week
    // rule, breaking the round-trip contract.
    assert!(
        ics.contains("BYDAY=2SU;BYMONTH=3"),
        "authoritative daylight RRULE lost:\n{ics}"
    );
    assert!(
        ics.contains("BYDAY=1SU;BYMONTH=11"),
        "authoritative standard RRULE lost:\n{ics}"
    );
    assert!(ics.contains("DTSTART:19700308T020000"));
}

/// Extract the text of the first `<...:Tag>` (or `<Tag>`) element from an
/// EAS `Calendar` fragment. `map_rrule_to_recurrence_xml` emits a bare
/// `<Calendar:Recurrence>` fragment *without* declaring the `Calendar`
/// namespace prefix, so a strict XML parser (roxmltree) rejects it; this
/// helper instead matches the local element name directly on the raw text,
/// which is sufficient for round-trip field assertions.
fn eas_field(xml: &str, tag: &str) -> Option<String> {
    let start = seek_tag(xml, 0, tag)?;
    let close = xml[start..].find('>')? + start;
    let value_end = xml[close + 1..].find('<')? + close + 1;
    let raw = xml[close + 1..value_end].trim();
    (!raw.is_empty()).then(|| raw.to_string())
}

/// Locate the `>`-terminated local-name match for `tag` starting at `from`,
/// tolerating an optional namespace prefix (`Calendar:`).
fn seek_tag(xml: &str, mut from: usize, tag: &str) -> Option<usize> {
    while let Some(rel) = xml[from..].find('<') {
        let abs = from + rel;
        if xml.get(abs + 1..)?.starts_with('/') {
            from = abs + 1;
            continue;
        }
        let name_start = abs + 1;
        let name_end = xml[name_start..].find(['>', ' ', '\t', '\n'])? + name_start;
        let raw_name = &xml[name_start..name_end];
        let local = raw_name.rsplit(':').next().unwrap_or(raw_name);
        if local == tag {
            return Some(abs);
        }
        from = name_end + 1;
    }
    None
}

/// RRULE → EAS `<Calendar:Recurrence>` → RRULE round-trip (audit gap #5).
///
/// `map_rrule_to_recurrence_xml` (sync.rs) renders the gateway's canonical
/// RRULE into the EAS recurrence fields, and `EasRecurrence::to_rrule`
/// renders the other direction. A recurrence whose `FREQ`/`INTERVAL`/`BYDAY`
/// survive both hops unchanged is exactly what Outlook Android needs to
/// display the series identically to Outlook for Windows (which reads the
/// EWS rendering). This guards the hand-rolled `RRULE <-> EAS` translation
/// against silent drift (ordinal `n`→`WeekOfMonth=5` for "Last", mask
/// bit→`DayOfWeek`, and the kind-normalisation freq 2↔3 / 5↔6).
#[test]
fn rrule_round_trips_through_eas_recurrence_xml() {
    // (rrule, expected_freq_str, expected_type, expected_week_of_month)
    let cases: Vec<(&str, &str, u8, Option<u32>)> = vec![
        ("FREQ=DAILY;INTERVAL=2", "DAILY", 0, None),
        ("FREQ=WEEKLY;BYDAY=MO,WE,FR", "WEEKLY", 1, None),
        // Relative monthly (2nd Monday) → type 3, week-of-month 2.
        ("FREQ=MONTHLY;BYDAY=2MO", "MONTHLY", 3, Some(2)),
        // Relative yearly (last Friday) → type 6, week-of-month 5 (Last).
        ("FREQ=YEARLY;BYDAY=-1FR;BYMONTH=3", "YEARLY", 6, Some(5)),
        // Absolute monthly (day 15) → type 2, no week-of-month.
        ("FREQ=MONTHLY;BYMONTHDAY=15", "MONTHLY", 2, None),
    ];

    for (input, expected_freq, expected_type, expected_week) in cases {
        let xml = crate::sync::map_rrule_to_recurrence_xml(input)
            .unwrap_or_else(|| panic!("no EAS recurrence XML for {input}"));

        let kind: u8 = eas_field(&xml, "Type")
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("missing Type for {input}"));
        assert_eq!(kind, expected_type, "EAS Type mismatch for {input}");

        let interval: u32 = eas_field(&xml, "Interval")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);

        // Reconstruct `EasRecurrence` from the rendered fields and render it
        // back to an RRULE, then confirm FREQ/INTERVAL survived verbatim.
        let recon = EasRecurrence {
            kind: Some(kind),
            interval: Some(interval),
            day_of_week: eas_field(&xml, "DayOfWeek"),
            day_of_month: eas_field(&xml, "DayOfMonth").and_then(|v| v.parse().ok()),
            week_of_month: eas_field(&xml, "WeekOfMonth").and_then(|v| v.parse().ok()),
            month_of_year: eas_field(&xml, "MonthOfYear").and_then(|v| v.parse().ok()),
            first_day_of_week: eas_field(&xml, "FirstDayOfWeek").and_then(|v| v.parse().ok()),
            until: None,
            occurrences: eas_field(&xml, "Occurrences").and_then(|v| v.parse().ok()),
            calendar_type: None,
            is_empty: false,
        };
        let round_tripped = recon
            .to_rrule()
            .unwrap_or_else(|| panic!("to_rrule failed for {input}"));
        let rrule_has = |token: &str| round_tripped.contains(token);

        assert!(
            rrule_has(&format!("FREQ={expected_freq}")),
            "FREQ drift for {input}: round-tripped {round_tripped}"
        );
        if interval > 1 {
            assert!(
                rrule_has(&format!("INTERVAL={interval}")),
                "INTERVAL drift for {input}: round-tripped {round_tripped}"
            );
        }
        // Assert the day/week/month/ordinal pattern too, not just FREQ, so a
        // silent drift in BYDAY/BYMONTHDAY/BYMONTH cannot pass unnoticed.
        match input {
            "FREQ=WEEKLY;BYDAY=MO,WE,FR" => assert!(
                rrule_has("BYDAY=MO,WE,FR"),
                "weekly BYDAY drift for {input}: {round_tripped}"
            ),
            "FREQ=MONTHLY;BYDAY=2MO" => assert!(
                rrule_has("BYDAY=2MO"),
                "relative-monthly BYDAY drift for {input}: {round_tripped}"
            ),
            "FREQ=YEARLY;BYDAY=-1FR;BYMONTH=3" => {
                assert!(
                    rrule_has("BYDAY=-1FR"),
                    "yearly BYDAY drift for {input}: {round_tripped}"
                );
                assert!(
                    rrule_has("BYMONTH=3"),
                    "yearly BYMONTH drift for {input}: {round_tripped}"
                );
            }
            "FREQ=MONTHLY;BYMONTHDAY=15" => assert!(
                rrule_has("BYMONTHDAY=15"),
                "absolute-monthly BYMONTHDAY drift for {input}: {round_tripped}"
            ),
            _ => {}
        }
        if let Some(w) = expected_week {
            assert_eq!(
                eas_field(&xml, "WeekOfMonth").and_then(|v| v.parse::<u32>().ok()),
                Some(w),
                "WeekOfMonth mismatch for {input}"
            );
        }
    }
}

/// RRULE → EWS `<t:Recurrence>` → RRULE round-trip (audit gap #5).
///
/// `render_ews_recurrence_xml` (ews.rs) and `parse_ews_recurrence` (here)
/// are the two halves of the Outlook-for-Windows recurrence path. A series
/// whose `FREQ`/`INTERVAL`/`BYDAY`/`COUNT` survive this hop unchanged is the
/// fidelity contract Classic Outlook relies on when it re-reads a series it just
/// created. UNTIL is excluded from the strict set because the two renderers
/// normalise the UTC instant to a date differently (byte drift only); the
/// recurrence *pattern* is what must not drift.
#[test]
fn rrule_round_trips_through_ews_recurrence_xml() {
    use chrono::TimeZone;
    let start = chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap();

    // (rrule, expected FREQ prefix of the round-tripped RRULE)
    let cases: Vec<(&str, &str)> = vec![
        ("FREQ=DAILY;INTERVAL=3", "FREQ=DAILY"),
        ("FREQ=WEEKLY;INTERVAL=1;BYDAY=TU,TH", "FREQ=WEEKLY"),
        ("FREQ=MONTHLY;INTERVAL=1;BYDAY=2MO", "FREQ=MONTHLY"),
        ("FREQ=YEARLY;INTERVAL=1;BYDAY=-1FR;BYMONTH=3", "FREQ=YEARLY"),
        (
            "FREQ=MONTHLY;INTERVAL=1;BYMONTHDAY=15;COUNT=10",
            "FREQ=MONTHLY",
        ),
    ];

    for (input, expected_freq) in cases {
        let xml = crate::ews::render_ews_recurrence_xml(input, start);
        assert!(
            xml.contains("<t:Recurrence>"),
            "no EWS recurrence for {input}"
        );
        // The renderer emits a bare `<t:Recurrence>` fragment (the enclosing
        // EWS response declares `xmlns:t`); wrap it so the strict XML parser
        // sees a well-formed document with the `t` namespace bound.
        const T_NS: &str = "http://schemas.microsoft.com/exchange/services/2006/types";
        let wrapped = format!(r#"<root xmlns:t="{T_NS}">{xml}</root>"#);
        let round_tripped = parse_ews_recurrence(&wrapped)
            .unwrap_or_else(|| panic!("parse_ews_recurrence failed for {input}"));
        let has = |token: &str| round_tripped.contains(token);

        assert!(
            round_tripped.starts_with(expected_freq) || round_tripped.contains(expected_freq),
            "FREQ drift for {input}: round-tripped {round_tripped}"
        );
        // Assert the full pattern (interval, weekday/ordinal, month/day,
        // count), not just FREQ, so a drift in any field cannot pass.
        match input {
            "FREQ=DAILY;INTERVAL=3" => assert!(
                has("INTERVAL=3"),
                "DAILY INTERVAL drift for {input}: {round_tripped}"
            ),
            "FREQ=WEEKLY;INTERVAL=1;BYDAY=TU,TH" => assert!(
                has("BYDAY=TU,TH"),
                "WEEKLY BYDAY drift for {input}: {round_tripped}"
            ),
            "FREQ=MONTHLY;INTERVAL=1;BYDAY=2MO" => assert!(
                has("BYDAY=2MO"),
                "MONTHLY ordinal drift for {input}: {round_tripped}"
            ),
            "FREQ=YEARLY;INTERVAL=1;BYDAY=-1FR;BYMONTH=3" => {
                assert!(
                    has("BYDAY=-1FR"),
                    "YEARLY ordinal drift for {input}: {round_tripped}"
                );
                assert!(
                    has("BYMONTH=3"),
                    "YEARLY BYMONTH drift for {input}: {round_tripped}"
                );
            }
            "FREQ=MONTHLY;INTERVAL=1;BYMONTHDAY=15;COUNT=10" => {
                assert!(
                    has("BYMONTHDAY=15"),
                    "MONTHLY BYMONTHDAY drift for {input}: {round_tripped}"
                );
                assert!(
                    has("COUNT=10"),
                    "MONTHLY COUNT drift for {input}: {round_tripped}"
                );
            }
            _ => {}
        }
    }
}

/// Stalwart v1.3.2 keeps a cancelled occurrence's duration/participants on the
/// attendee copy. The gateway's own renderer must not drop the override: a
/// cancelled instance is written as `STATUS:CANCELLED` with its window, which
/// is what survives the JSCalendar round-trip.
#[test]
fn deleted_exception_renders_as_cancelled_override() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let iid = Utc.with_ymd_and_hms(2026, 1, 12, 10, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "cancel-1".into(),
        subject: "Weekly".into(),
        start,
        end: start + chrono::Duration::hours(1),
        rrule: Some("FREQ=WEEKLY;COUNT=5".into()),
        attendees: vec![Attendee {
            name: None,
            email: "bob@example.com".into(),
            attendee_type: Some(1),
            attendee_status: Some(4),
            partstat: Some("DECLINED".into()),
            schedule_agent: Some("CLIENT".into()),
        }],
        exceptions: vec![CalendarException {
            deleted: true,
            exception_start: iid,
            start: Some(iid),
            end: Some(iid + chrono::Duration::hours(1)),
            attendees: Some(vec![Attendee {
                name: None,
                email: "bob@example.com".into(),
                attendee_type: Some(1),
                attendee_status: Some(4),
                partstat: Some("DECLINED".into()),
                schedule_agent: Some("CLIENT".into()),
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let ics = render_ics(&item);
    assert!(ics.contains("STATUS:CANCELLED"), "{ics}");
    assert!(ics.contains("RECURRENCE-ID:20260112T100000Z"), "{ics}");
    assert!(ics.contains("bob@example.com"), "{ics}");
    // The window is kept (not a zero-length override).
    assert!(ics.contains("DTSTART:20260112T100000Z"), "{ics}");
    assert!(ics.contains("DTEND:20260112T110000Z"), "{ics}");

    // Round-trip: the cancellation is still a deleted exception after parsing.
    let reparsed = parse_ics_event(&ics).expect("reparse");
    assert!(
        reparsed
            .exceptions
            .iter()
            .any(|e| e.deleted && e.exception_start == iid),
        "cancellation must survive the round-trip: {:?}",
        reparsed.exceptions
    );
}

/// RDATE (RFC 5545 §3.8.5.2) must be parsed, kept and re-emitted: Stalwart
/// v1.3.2 stores RDATE occurrences and a write that dropped them would delete
/// occurrences the user can see.
#[test]
fn rdate_round_trips_through_parse_and_render() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
    let extra = Utc.with_ymd_and_hms(2026, 1, 15, 10, 0, 0).unwrap();
    let ics = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:rdate-1\r\n",
        "DTSTAMP:20260101T000000Z\r\n",
        "DTSTART:20260105T100000Z\r\n",
        "DTEND:20260105T110000Z\r\n",
        "RRULE:FREQ=WEEKLY;COUNT=3\r\n",
        "RDATE:20260115T100000Z\r\n",
        "SUMMARY:Series\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n"
    );
    let item = parse_ics_event(ics).expect("parse");
    assert_eq!(item.start, start);
    assert_eq!(item.rdates, vec![extra]);

    let rendered = render_ics(&item);
    assert!(rendered.contains("RDATE:20260115T100000Z"), "{rendered}");
}

/// A `VALUE=DATE` RDATE must render in the DATE form alongside an all-day
/// series.
#[test]
fn all_day_rdate_renders_value_date() {
    use chrono::TimeZone;
    let start = Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap();
    let item = CalendarItem {
        uid: "rdate-2".into(),
        subject: "All day".into(),
        start,
        end: start + chrono::Duration::days(1),
        all_day: true,
        rrule: Some("FREQ=WEEKLY;COUNT=3".into()),
        rdates: vec![start + chrono::Duration::days(10)],
        ..Default::default()
    };
    let ics = render_ics(&item);
    assert!(ics.contains("RDATE;VALUE=DATE:"), "{ics}");
    let reparsed = parse_ics_event(&ics).expect("reparse");
    assert_eq!(reparsed.rdates.len(), 1);
}
