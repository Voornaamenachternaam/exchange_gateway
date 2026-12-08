use super::{
    CalendarItem, EwsRequestZone, EwsUpdateError, apply_field_changes, parse_item_changes,
};

fn base_item() -> CalendarItem {
    CalendarItem {
        uid: "update-tz@example.com".to_string(),
        subject: "Before update".to_string(),
        start: crate::calendar::parse_datetime("2025-01-15T12:00:00Z").unwrap(),
        end: crate::calendar::parse_datetime("2025-01-15T13:00:00Z").unwrap(),
        ..Default::default()
    }
}

/// `calendar:start`/`calendar:end` values are offset-less xs:dateTime when
/// Outlook writes them with a request-wide `TimeZoneContext`; the update
/// must localize them in the request's zone, not read them as UTC (the
/// §14 offset-drift failure).
#[test]
fn apply_field_changes_localizes_naive_start_end_in_request_zone() {
    let body = concat!(
        r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
        r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
        r#"<m:ItemChanges><t:ItemChange><t:Updates>"#,
        r#"<t:SetItemField><t:FieldURI FieldURI="calendar:Start"/>"#,
        r#"<t:CalendarItem><t:Start>2025-01-15T09:00:00</t:Start></t:CalendarItem>"#,
        r#"</t:SetItemField>"#,
        r#"<t:SetItemField><t:FieldURI FieldURI="calendar:End"/>"#,
        r#"<t:CalendarItem><t:End>2025-01-15T10:00:00</t:End></t:CalendarItem>"#,
        r#"</t:SetItemField>"#,
        r#"</t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#
    );

    let changes = parse_item_changes(body);
    assert_eq!(changes.len(), 2, "both SetItemField changes parse");

    // 09:00/10:00 wall clock in Berlin (CET, +01:00 in January).
    let zone = EwsRequestZone::Resolved("Europe/Berlin".parse::<chrono_tz::Tz>().unwrap());
    let mut item = base_item();
    apply_field_changes(&mut item, &changes, zone).unwrap();
    assert_eq!(
        item.start,
        crate::calendar::parse_datetime("2025-01-15T08:00:00Z").unwrap(),
        "naive Start must localize in the request zone"
    );
    assert_eq!(
        item.end,
        crate::calendar::parse_datetime("2025-01-15T09:00:00Z").unwrap()
    );

    // No request zone at all: a naive value reads as UTC.
    let mut item = base_item();
    apply_field_changes(&mut item, &changes, EwsRequestZone::Absent).unwrap();
    assert_eq!(
        item.start,
        crate::calendar::parse_datetime("2025-01-15T09:00:00Z").unwrap()
    );
    assert_eq!(
        item.end,
        crate::calendar::parse_datetime("2025-01-15T10:00:00Z").unwrap()
    );

    // An explicit-`Z` value keeps its own instant regardless of the zone.
    let body_z = body
        .replace("09:00:00<", "09:00:00Z<")
        .replace("10:00:00<", "10:00:00Z<");
    let changes_z = parse_item_changes(&body_z);
    let mut item = base_item();
    apply_field_changes(&mut item, &changes_z, zone).unwrap();
    assert_eq!(
        item.start,
        crate::calendar::parse_datetime("2025-01-15T09:00:00Z").unwrap()
    );
}

/// A zone the request SUPPLIED but that resolves to nothing leaves a naive
/// `Start`/`End` with no honest instant: the change set must fail closed
/// (and leave the item untouched) instead of silently reading UTC.
#[test]
fn apply_field_changes_fails_closed_on_supplied_but_unresolved_zone() {
    let body = concat!(
        r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
        r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
        r#"<m:ItemChanges><t:ItemChange><t:Updates>"#,
        r#"<t:SetItemField><t:FieldURI FieldURI="calendar:Start"/>"#,
        r#"<t:CalendarItem><t:Start>2025-01-15T09:00:00</t:Start></t:CalendarItem>"#,
        r#"</t:SetItemField>"#,
        r#"</t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#
    );

    assert_eq!(
        crate::calendar::ews_update_request_zone(body),
        EwsRequestZone::Absent,
        "no zone in the request at all"
    );

    // Unresolvable zone id supplied via the SOAP TimeZoneContext header.
    let body_ctx = concat!(
        r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
        r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
        r#"<m:TimeZoneContext><t:TimeZoneDefinition Id="Mars/Standard Time"/></m:TimeZoneContext>"#,
        r#"<m:ItemChanges><t:ItemChange><t:Updates>"#,
        r#"<t:SetItemField><t:FieldURI FieldURI="calendar:Start"/>"#,
        r#"<t:CalendarItem><t:Start>2025-01-15T09:00:00</t:Start></t:CalendarItem>"#,
        r#"</t:SetItemField>"#,
        r#"</t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#
    );
    assert_eq!(
        crate::calendar::ews_update_request_zone(body_ctx),
        EwsRequestZone::Unresolved,
        "supplied-but-unknown zone id must surface as Unresolved"
    );

    let changes = parse_item_changes(body_ctx);
    assert_eq!(changes.len(), 1);
    let mut item = base_item();
    assert_eq!(
        apply_field_changes(&mut item, &changes, EwsRequestZone::Unresolved),
        Err(EwsUpdateError::TimezoneUnresolved),
        "a naive Start against a supplied-but-unresolved zone must fail closed"
    );
    assert_eq!(
        item.start,
        crate::calendar::parse_datetime("2025-01-15T12:00:00Z").unwrap(),
        "the rejected change must not have been applied"
    );

    // An explicit-offset value stays readable even with an unresolved zone.
    let body_z = body_ctx.replace("09:00:00<", "09:00:00Z<");
    let changes_z = parse_item_changes(&body_z);
    let mut item = base_item();
    apply_field_changes(&mut item, &changes_z, EwsRequestZone::Unresolved).unwrap();
    assert_eq!(
        item.start,
        crate::calendar::parse_datetime("2025-01-15T09:00:00Z").unwrap()
    );
}

/// Outlook sends timezone changes as `SetItemField`s in BOTH shapes: the
/// `t:StartTimeZoneId` element (id as text) and the `t:StartTimeZone`
/// element (id in the `Id` attribute). Both must land on `item.timezone`
/// (IANA-normalized, the same form `parse_ews_calendar_item` stores).
#[test]
fn apply_field_changes_sets_timezone_from_both_starttimezone_shapes() {
    let body_id_element = concat!(
        r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
        r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
        r#"<m:ItemChanges><t:ItemChange><t:Updates>"#,
        r#"<t:SetItemField><t:FieldURI FieldURI="calendar:StartTimeZoneId"/>"#,
        r#"<t:CalendarItem><t:StartTimeZoneId>W. Europe Standard Time</t:StartTimeZoneId></t:CalendarItem>"#,
        r#"</t:SetItemField>"#,
        r#"</t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#
    );
    let changes = parse_item_changes(body_id_element);
    assert_eq!(changes.len(), 1);
    let mut item = base_item();
    apply_field_changes(&mut item, &changes, EwsRequestZone::Absent).unwrap();
    assert_eq!(
        item.timezone.as_deref(),
        Some("Europe/Berlin"),
        "StartTimeZoneId element text must set the normalized IANA zone"
    );

    let body_id_attribute = concat!(
        r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
        r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
        r#"<m:ItemChanges><t:ItemChange><t:Updates>"#,
        r#"<t:SetItemField><t:FieldURI FieldURI="calendar:StartTimeZone"/>"#,
        r#"<t:CalendarItem><t:StartTimeZone Id="Pacific Standard Time" Name="(UTC-08:00) Pacific Time (US &amp; Canada)"/></t:CalendarItem>"#,
        r#"</t:SetItemField>"#,
        r#"</t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#
    );
    let changes = parse_item_changes(body_id_attribute);
    assert_eq!(changes.len(), 1);
    let mut item = base_item();
    apply_field_changes(&mut item, &changes, EwsRequestZone::Absent).unwrap();
    assert_eq!(
        item.timezone.as_deref(),
        Some("America/Los_Angeles"),
        "StartTimeZone Id attribute must set the normalized IANA zone"
    );
}

/// The legacy `t:MeetingTimeZone` shape carries the id in its
/// `TimeZoneName` attribute; it must reach BOTH the stored raw name
/// (`timezone_blob`, the legacy blob field) and the normalized
/// `timezone` — the same split `parse_ews_calendar_item` produces.
#[test]
fn apply_field_changes_sets_timezone_from_meetingtimezone_attribute() {
    let body = concat!(
        r#"<m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
        r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
        r#"<m:ItemChanges><t:ItemChange><t:Updates>"#,
        r#"<t:SetItemField><t:FieldURI FieldURI="calendar:MeetingTimeZone"/>"#,
        r#"<t:CalendarItem><t:MeetingTimeZone TimeZoneName="W. Europe Standard Time"/></t:CalendarItem>"#,
        r#"</t:SetItemField>"#,
        r#"</t:Updates></t:ItemChange></m:ItemChanges></m:UpdateItem>"#
    );
    let changes = parse_item_changes(body);
    assert_eq!(changes.len(), 1);
    let mut item = base_item();
    apply_field_changes(&mut item, &changes, EwsRequestZone::Absent).unwrap();
    assert_eq!(
        item.timezone_blob.as_deref(),
        Some("W. Europe Standard Time"),
        "MeetingTimeZone keeps the raw Windows name for the legacy blob"
    );
    assert_eq!(
        item.timezone.as_deref(),
        Some("Europe/Berlin"),
        "MeetingTimeZone also sets the normalized IANA zone"
    );
}
