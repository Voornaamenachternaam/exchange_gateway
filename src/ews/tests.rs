use super::{
    Arc, AuthContext, Contact, DetectedSubscriptionRequest, Digest, DistinguishedFolder, Engine,
    EwsAction, EwsItemRow, HashSet, HeaderMap, IntoResponse, IpAddr, ItemShape, NotificationEvent,
    PushDelivery, ReminderAction, Response, STANDARD, SecretString, Sha256, State, StatusCode, Utc,
    changekey_for_item, const_hex, decode_contact_sync_state, decode_delta_sync_state,
    decode_prime_continuation_token, decode_watermark, detect_action,
    detect_subscription_request_kind, encode_contact_sync_state, encode_prime_continuation_token,
    encode_sync_state_cursor, encode_watermark, ews_email_set_error, extract_conflict_resolution,
    extract_first_attr, extract_first_attrs, extract_first_tag_block, extract_first_tag_text,
    folder_id_for, folder_id_for_owner, get_server_time_zones_wants_names_only, handle,
    handle_create_item, handle_delete_item, handle_find_item, handle_get_folder, handle_get_item,
    handle_get_server_time_zones, handle_get_user_configuration, handle_get_user_photo,
    handle_mark_as_junk, handle_meeting_response_object, handle_resolve_names,
    handle_set_user_oof_settings, handle_set_user_photo, handle_sync_folder_hierarchy,
    handle_sync_folder_items, handle_update_item, include_mime_content_requested, is_internal_ip,
    next_occurrence_start, operation_error_response, owner_from_username,
    parse_push_subscription_request, parse_reminder_actions, parse_reminder_window,
    parse_subscription_request, persona_fields_from_contact, photo_etag,
    reminder_occurrence_in_window, reminder_occurrence_key, reminder_show_instant,
    render_ews_calendar_item_xml_with_shape, render_ews_contact, render_notification,
    render_notification_event, render_send_notification, requested_contact_photo,
    requested_field_uri, requested_find_folder_parent_from_ids, requested_folder_from_ids,
    soap_fault, streaming_footer, streaming_fragment, streaming_header, user_photo_http_response,
    validate_push_callback_url, xml_escape,
};

fn make_row(server_id: &str, etag: Option<&str>, updated_at: Option<&str>) -> EwsItemRow {
    EwsItemRow {
        server_id: server_id.to_string(),
        caldav_href: None,
        resource_href: format!("/dav/cal/test/default/{}.ics", server_id),
        uid: Some("test-uid".to_string()),
        etag: etag.map(|s| s.to_string()),
        updated_at: updated_at.map(|s| s.to_string()),
    }
}

#[test]
fn test_changekey_stability_without_updated_at() {
    // Same server_id + etag must produce the same ChangeKey regardless of updated_at.
    // This is the core fix: updated_at is a DB admin timestamp, not a content version.
    let row_a = make_row("ABC123", Some("etag-v1"), Some("2026-01-01T00:00:00Z"));
    let row_b = make_row("ABC123", Some("etag-v1"), Some("2026-06-15T12:00:00Z"));
    let row_c = make_row("ABC123", Some("etag-v1"), None);
    assert_eq!(
        changekey_for_item(&row_a),
        changekey_for_item(&row_b),
        "changekey should not depend on updated_at"
    );
    assert_eq!(
        changekey_for_item(&row_a),
        changekey_for_item(&row_c),
        "changekey should not differ when updated_at is None"
    );
}

#[test]
fn test_xml_escape_escapes_special_characters() {
    // xml_escape escapes &, <, >, ", and ' for safe inclusion in XML.
    // This matches quick_xml::escape::escape behavior.
    assert_eq!(
        xml_escape("a<b>c&d\"e'f").as_ref(),
        "a&lt;b&gt;c&amp;d&quot;e&apos;f"
    );
    assert_eq!(xml_escape("'").as_ref(), "&apos;");
    assert_eq!(xml_escape("\"").as_ref(), "&quot;");
    assert_eq!(xml_escape("&<>'").as_ref(), "&amp;&lt;&gt;&apos;");
}

#[test]
fn test_synthetic_id_is_deterministic() {
    let username = "user@example.com";
    let config_name = "Aliases";

    let mut h1 = Sha256::new();
    h1.update(username.as_bytes());
    h1.update(config_name.as_bytes());
    let digest1 = h1.finalize();
    let id1 = format!("uc-{}", const_hex::encode(&digest1[..12]));

    let mut h2 = Sha256::new();
    h2.update(username.as_bytes());
    h2.update(config_name.as_bytes());
    let digest2 = h2.finalize();
    let id2 = format!("uc-{}", const_hex::encode(&digest2[..12]));

    assert_eq!(id1, id2, "synthetic ID should be deterministic");
}

#[test]
fn test_extract_first_attrs_collects_all_in_order() {
    let xml = r#"<m:GetConversationItems>
            <m:Conversations>
                <t:Conversation><t:ConversationId Id="t1" ChangeKey="ck1"/></t:Conversation>
                <t:Conversation><t:ConversationId Id="t2" ChangeKey="ck2"/></t:Conversation>
            </m:Conversations>
        </m:GetConversationItems>"#;
    assert_eq!(
        extract_first_attrs(xml, b"ConversationId", b"Id"),
        vec!["t1".to_string(), "t2".to_string()]
    );
}

#[test]
fn test_extract_first_attrs_missing_tag_returns_empty() {
    let xml = r#"<m:SomethingElse><t:Other Id="x"/></m:SomethingElse>"#;
    assert!(extract_first_attrs(xml, b"ConversationId", b"Id").is_empty());
}

#[test]
fn test_next_occurrence_start_non_recurring_returns_start() {
    let now = chrono::Utc::now();
    let start = now + chrono::Duration::hours(1);
    let item = crate::calendar::CalendarItem {
        start,
        uid: "uid-1".to_string(),
        ..Default::default()
    };
    // No rrule → the base start is the next (only) occurrence.
    assert_eq!(next_occurrence_start(&item, now), Some(start));
}

#[test]
fn test_next_occurrence_start_recurring_advances_past_now() {
    // A daily recurrence starting long ago must advance to today/forward.
    let now = chrono::Utc::now();
    let start = now - chrono::Duration::days(30);
    let item = crate::calendar::CalendarItem {
        start,
        uid: "uid-daily".to_string(),
        rrule: Some("FREQ=DAILY".to_string()),
        ..Default::default()
    };
    let next = next_occurrence_start(&item, now).expect("an occurrence must be found");
    assert!(
        next >= now,
        "next occurrence must be at/after now: {next:?}"
    );
    // It must be the base start advanced by whole days (ignoring sub-day drift).
    let days = (next - start).num_days();
    assert!(
        days >= 30,
        "daily recurrence should have advanced ~30 days: {days}"
    );
}

/// `t:ReminderItemAction` parsing: ActionType/ItemId/NewReminderTime, the
/// two legal actions only, and one block per action.
/// A malformed reminder batch is REJECTED rather than applied as its parsed
/// prefix, and a well-formed one still parses.
#[test]
fn parse_reminder_actions_rejects_a_malformed_batch() {
    // The first action is complete; the document breaks afterwards. The
    // parsed prefix must NOT be applied.
    let broken = r#"<PerformReminderAction><ReminderItemActions>
            <t:ReminderItemAction><t:ActionType>Dismiss</t:ActionType>
            <t:ItemId Id="i1"/></t:ReminderItemAction></WrongName>"#;
    assert!(
        parse_reminder_actions(broken).is_err(),
        "a malformed tail must not yield a partially applied batch"
    );
    let ok = r#"<PerformReminderAction><ReminderItemActions>
            <t:ReminderItemAction><t:ActionType>Dismiss</t:ActionType>
            <t:ItemId Id="i1"/></t:ReminderItemAction></ReminderItemActions></PerformReminderAction>"#;
    let actions = parse_reminder_actions(ok).expect("well-formed");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].item_id, "i1");
}

#[test]
fn test_parse_reminder_actions_matrix() {
    let body = r#"<t:PerformReminderAction>
            <t:ReminderItemActions>
              <t:ReminderItemAction>
                <t:ActionType>Dismiss</t:ActionType>
                <t:ItemId Id="cal-1" ChangeKey="ck" />
              </t:ReminderItemAction>
              <t:ReminderItemAction>
                <t:ActionType>Snooze</t:ActionType>
                <t:ItemId Id="cal-2" />
                <t:NewReminderTime>2026-03-01T10:30:00Z</t:NewReminderTime>
              </t:ReminderItemAction>
            </t:ReminderItemActions>
        </t:PerformReminderAction>"#;
    let actions = parse_reminder_actions(body).expect("well-formed batch");
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].item_id, "cal-1");
    assert_eq!(actions[0].dismissal(), Some(true));
    assert_eq!(actions[1].item_id, "cal-2");
    assert_eq!(actions[1].dismissal(), Some(false));
    let now = crate::calendar::parse_datetime("2026-03-01T10:00:00Z").unwrap();
    assert_eq!(
        actions[1].snooze_until(now),
        crate::calendar::parse_datetime("2026-03-01T10:30:00Z").unwrap()
    );
    // An absent or unreadable NewReminderTime falls back to 5 minutes.
    let no_time = ReminderAction {
        action_type: "snooze".to_string(),
        item_id: "cal-3".to_string(),
        change_key: String::new(),
        new_reminder_time: None,
    };
    assert_eq!(
        no_time.snooze_until(now),
        now + chrono::Duration::minutes(5)
    );
    // An unknown action is rejected by `dismissal()` (the handler answers
    // ErrorInvalidRequest instead of acknowledging it).
    let bogus = ReminderAction {
        action_type: "Explode".to_string(),
        item_id: "cal-4".to_string(),
        change_key: String::new(),
        new_reminder_time: None,
    };
    assert_eq!(bogus.dismissal(), None);
}

/// A high-frequency series must still surface its IN-WINDOW occurrence:
/// walking from a fixed lookback would spend the whole occurrence budget
/// before the window opened (an hourly series over 30 days is 720
/// occurrences against a 512 budget), which is why the walk starts at the
/// window and only recorded snoozes are consulted for earlier occurrences.
#[test]
fn test_reminder_occurrence_walk_reaches_the_window() {
    let base = crate::calendar::parse_datetime("2026-03-01T00:00:00Z").unwrap();
    let item = crate::calendar::CalendarItem {
        uid: "uid-hourly".to_string(),
        start: base,
        end: base + chrono::Duration::hours(1),
        rrule: Some("FREQ=HOURLY".to_string()),
        reminder: Some(15),
        ..Default::default()
    };
    // The window opens at 08:30 so the 09:00 occurrence's 08:45 reminder is
    // inside it; a 30-day lookback would have consumed the entire 512
    // occurrence budget before ever reaching 20 March.
    let window_start = crate::calendar::parse_datetime("2026-03-20T08:30:00Z").unwrap();
    let window_end = crate::calendar::parse_datetime("2026-03-20T12:00:00Z").unwrap();
    let now = window_start;
    let occurrence = reminder_occurrence_in_window(
        &item,
        "cal-hourly",
        &Default::default(),
        window_start,
        window_end,
        now,
    )
    .expect("the 09:00 occurrence's 08:45 reminder must be in the window");
    assert_eq!(
        occurrence.occurrence_start,
        crate::calendar::parse_datetime("2026-03-20T09:00:00Z").unwrap(),
        "the walk must land on the first in-window occurrence"
    );

    // A SNOOZE from an occurrence BEFORE the window is still surfaced: it is
    // read from the recorded state rather than found by walking.
    let earlier_due = window_start - chrono::Duration::hours(5);
    let mut state = std::collections::HashMap::new();
    state.insert(
        (
            "cal-hourly".to_string(),
            reminder_occurrence_key(earlier_due),
        ),
        Some((window_start + chrono::Duration::minutes(10)).to_rfc3339()),
    );
    let snoozed =
        reminder_occurrence_in_window(&item, "cal-hourly", &state, window_start, window_end, now)
            .expect("a snoozed earlier occurrence must surface inside the window");
    assert_eq!(
        snoozed.show_at,
        window_start + chrono::Duration::minutes(10)
    );

    // A DISMISSED occurrence stays hidden even when its (would-be) reminder
    // instant falls inside a window that holds no other reminder.
    let tick = |s: &str| crate::calendar::parse_datetime(s).unwrap();
    let (quiet_start, quiet_end) = (tick("2026-03-20T00:05:00Z"), tick("2026-03-20T00:40:00Z"));
    let mut dismissed: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    // The 00:35 occurrence's reminder (due 00:20) would be shown; the
    // dismissal must hide it, and the forward walk finds nothing else.
    dismissed.insert(
        (
            "cal-hourly".to_string(),
            reminder_occurrence_key(tick("2026-03-20T00:20:00Z")),
        ),
        None,
    );
    let hidden = reminder_occurrence_in_window(
        &item,
        "cal-hourly",
        &dismissed,
        quiet_start,
        quiet_end,
        quiet_start,
    );
    assert!(hidden.is_none(), "a dismissed reminder must not resurface");
}

/// A recorded action decides whether a computed reminder is shown, and at
/// which instant.
#[test]
fn test_reminder_show_instant_honours_recorded_action() {
    let due = crate::calendar::parse_datetime("2026-03-01T08:45:00Z").unwrap();
    let now = crate::calendar::parse_datetime("2026-03-01T08:50:00Z").unwrap();
    let window_end = crate::calendar::parse_datetime("2026-03-15T00:00:00Z").unwrap();
    // No action recorded: shown at its due time.
    assert_eq!(reminder_show_instant(None, due, now, window_end), Some(due));
    // Dismissed: hidden.
    assert_eq!(
        reminder_show_instant(Some(&None), due, now, window_end),
        None
    );
    // Snoozed into the future (inside the window): shown at the snooze time.
    let snooze = "2026-03-01T09:10:00Z".to_string();
    assert_eq!(
        reminder_show_instant(Some(&Some(snooze.clone())), due, now, window_end),
        Some(crate::calendar::parse_datetime(&snooze).unwrap())
    );
    // Snoozed past the requested window: not shown yet.
    assert_eq!(
        reminder_show_instant(
            Some(&Some("2026-03-20T09:00:00Z".to_string())),
            due,
            now,
            window_end
        ),
        None
    );
    // A snooze instant that already passed re-surfaces the reminder so the
    // client can dismiss it again.
    assert_eq!(
        reminder_show_instant(
            Some(&Some("2026-03-01T08:46:00Z".to_string())),
            due,
            now,
            window_end
        ),
        Some(crate::calendar::parse_datetime("2026-03-01T08:46:00Z").unwrap())
    );
    // An unreadable snooze instant fails open to the original due time.
    assert_eq!(
        reminder_show_instant(Some(&Some("not-a-date".to_string())), due, now, window_end),
        Some(due)
    );
}

#[test]
fn test_parse_reminder_window_defaults_when_absent() {
    let now = chrono::Utc::now();
    let body = r#"<m:GetReminders/>"#;
    let (start, end) = parse_reminder_window(body, now);
    assert!(start < now, "default start should be in the past");
    assert!(end > now, "default end should be in the future");
}

#[test]
fn test_parse_reminder_window_honours_bounds() {
    let now = chrono::Utc::now();
    // Truncate to whole seconds: GetReminders bounds are UTC second-precision
    // date-times, and `format_ews_datetime` drops sub-second components.
    let begin =
        chrono::DateTime::<Utc>::from_timestamp((now - chrono::Duration::days(2)).timestamp(), 0)
            .unwrap();
    let end =
        chrono::DateTime::<Utc>::from_timestamp((now + chrono::Duration::days(3)).timestamp(), 0)
            .unwrap();
    let body = format!(
        r#"<m:GetReminders><m:BeginTime>{}</m:BeginTime><m:EndTime>{}</m:EndTime></m:GetReminders>"#,
        crate::util::format_ews_datetime(&begin),
        crate::util::format_ews_datetime(&end),
    );
    let (parsed_start, parsed_end) = parse_reminder_window(&body, now);
    assert_eq!(parsed_start, begin);
    assert_eq!(parsed_end, end);
}

#[test]
fn test_parse_reminder_window_accepts_offsetless_datetime() {
    // EWS xs:dateTime permits an offsetless value; the shared parser must
    // accept it (not silently fall back to the default window).
    let now = chrono::Utc::now();
    let begin =
        chrono::DateTime::<Utc>::from_timestamp((now - chrono::Duration::hours(2)).timestamp(), 0)
            .unwrap();
    let end =
        chrono::DateTime::<Utc>::from_timestamp((now + chrono::Duration::hours(2)).timestamp(), 0)
            .unwrap();
    let fmt = |d: &chrono::DateTime<Utc>| d.format("%Y-%m-%dT%H:%M:%S").to_string();
    let body = format!(
        r#"<m:GetReminders><m:BeginTime>{}</m:BeginTime><m:EndTime>{}</m:EndTime></m:GetReminders>"#,
        fmt(&begin),
        fmt(&end),
    );
    let (parsed_start, parsed_end) = parse_reminder_window(&body, now);
    assert_eq!(parsed_start, begin);
    assert_eq!(parsed_end, end);
}

#[test]
fn test_changekey_changes_with_etag() {
    // Different etag → different ChangeKey (content version changed)
    let row_v1 = make_row("ABC123", Some("etag-v1"), None);
    let row_v2 = make_row("ABC123", Some("etag-v2"), None);
    assert_ne!(
        changekey_for_item(&row_v1),
        changekey_for_item(&row_v2),
        "ChangeKey must differ when etag differs"
    );
}

#[test]
fn test_changekey_changes_with_server_id() {
    // Different server_id → different ChangeKey (different items)
    let row_a = make_row("ID_AAA", Some("etag-v1"), None);
    let row_b = make_row("ID_BBB", Some("etag-v1"), None);
    assert_ne!(
        changekey_for_item(&row_a),
        changekey_for_item(&row_b),
        "ChangeKey must differ when server_id differs"
    );
}

#[test]
fn test_changekey_none_etag() {
    // No etag should still produce a deterministic ChangeKey
    let row = make_row("ABC123", None, None);
    let ck = changekey_for_item(&row);
    assert!(!ck.is_empty(), "ChangeKey must not be empty");
    // Must be 24 hex chars (12 bytes → 24 hex digits)
    assert_eq!(ck.len(), 24, "ChangeKey must be 24 hex characters");
}

#[test]
fn test_changekey_format() {
    let row = make_row("ABC123", Some("etag-v1"), Some("2026-01-01T00:00:00Z"));
    let ck = changekey_for_item(&row);
    assert_eq!(ck.len(), 24, "ChangeKey must be 24 hex characters");
    assert!(
        ck.chars().all(|c| c.is_ascii_hexdigit()),
        "ChangeKey must be hex"
    );
}

#[test]
fn test_find_folder_uses_folder_id_inside_parent_folder_ids() {
    let owner = "user@example.com";
    let calendar_id = folder_id_for(owner, DistinguishedFolder::Calendar);
    let inbox_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    let body = format!(
        r#"<m:FindFolder>
                <m:Restriction>
                    <t:IsEqualTo>
                        <t:FieldURI FieldURI="folder:FolderId" />
                        <t:FieldURIOrConstant>
                            <t:Constant Value="{inbox_id}" />
                        </t:FieldURIOrConstant>
                    </t:IsEqualTo>
                    <t:FolderId Id="{inbox_id}" />
                </m:Restriction>
                <m:ParentFolderIds>
                    <t:FolderId Id="{calendar_id}" />
                </m:ParentFolderIds>
            </m:FindFolder>"#
    );

    assert_eq!(
        requested_find_folder_parent_from_ids(&body, owner),
        DistinguishedFolder::Calendar
    );
    assert_eq!(
        requested_folder_from_ids(&body, owner),
        DistinguishedFolder::Inbox
    );
}

#[test]
fn test_find_folder_uses_distinguished_folder_id_inside_parent_folder_ids() {
    let owner = "user@example.com";
    let inbox_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    let body = format!(
        r#"<m:FindFolder>
                <m:FolderShape>
                    <t:AdditionalProperties>
                        <t:FolderId Id="{inbox_id}" />
                    </t:AdditionalProperties>
                </m:FolderShape>
                <m:ParentFolderIds>
                    <t:DistinguishedFolderId Id="msgfolderroot" />
                </m:ParentFolderIds>
            </m:FindFolder>"#
    );

    assert_eq!(
        requested_find_folder_parent_from_ids(&body, owner),
        DistinguishedFolder::MsgFolderRoot
    );
}

#[test]
fn test_get_user_configuration_uses_distinguished_folder() {
    // Test DistinguishedFolderId path
    let body = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/">
            <s:Body>
                <m:GetUserConfiguration xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">
                    <m:UserConfigurationName Name="TestConfig">
                        <t:DistinguishedFolderId Id="inbox" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types" />
                    </m:UserConfigurationName>
                </m:GetUserConfiguration>
            </s:Body>
        </s:Envelope>"#;

    let distinguished = extract_first_attr(body, b"DistinguishedFolderId", b"Id");
    assert_eq!(distinguished, Some("inbox".to_string()));
    let folder_id = extract_first_attr(body, b"FolderId", b"Id");
    assert!(folder_id.is_none());
}

#[test]
fn test_distinguished_folder_ids_are_case_insensitive() {
    let owner = "user@example.com";
    let inbox_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    let body = format!(
        r#"<m:FindFolder>
                <m:FolderShape>
                    <t:AdditionalProperties>
                        <t:FolderId Id="{inbox_id}" />
                    </t:AdditionalProperties>
                </m:FolderShape>
                <m:ParentFolderIds>
                    <t:DistinguishedFolderId Id="msgfolderroot" />
                </m:ParentFolderIds>
            </m:FindFolder>"#
    );

    assert_eq!(
        requested_find_folder_parent_from_ids(&body, owner),
        DistinguishedFolder::MsgFolderRoot
    );
}

#[test]
fn test_folder_id_literal_distinguished_name_is_not_resolved_as_distinguished_folder() {
    let owner = "user@example.com";
    let body = r#"<m:GetFolder>
            <m:FolderIds>
                <t:FolderId Id="inbox" />
            </m:FolderIds>
        </m:GetFolder>"#;

    assert_eq!(
        requested_folder_from_ids(body, owner),
        DistinguishedFolder::Calendar
    );
}

#[test]
fn test_find_folder_parent_folder_id_literal_distinguished_name_is_not_resolved() {
    let owner = "user@example.com";
    let body = r#"<m:FindFolder>
            <m:ParentFolderIds>
                <t:FolderId Id="inbox" />
            </m:ParentFolderIds>
        </m:FindFolder>"#;

    assert_eq!(
        requested_find_folder_parent_from_ids(body, owner),
        DistinguishedFolder::Calendar
    );
}

#[test]
fn test_extract_conflict_resolution_always_overwrite() {
    let xml = r#"<UpdateItemType ConflictResolution="AlwaysOverwrite" MessageDisposition="SendOnly"><ItemChanges></ItemChanges></UpdateItemType>"#;
    assert_eq!(
        extract_conflict_resolution(xml).as_deref(),
        Some("alwaysoverwrite")
    );
}

#[test]
fn test_extract_conflict_resolution_never_overwrite() {
    let xml = r#"<UpdateItemType ConflictResolution="NeverOverwrite" MessageDisposition="SendOnly"><ItemChanges></ItemChanges></UpdateItemType>"#;
    assert_eq!(
        extract_conflict_resolution(xml).as_deref(),
        Some("neveroverwrite")
    );
}

#[test]
fn test_extract_conflict_resolution_auto_resolve() {
    let xml = r#"<UpdateItemType ConflictResolution="AutoResolve"><ItemChanges></ItemChanges></UpdateItemType>"#;
    assert_eq!(
        extract_conflict_resolution(xml).as_deref(),
        Some("autoresolve")
    );
}

#[test]
fn test_extract_conflict_resolution_missing() {
    let xml = r#"<UpdateItemType MessageDisposition="SendOnly"><ItemChanges></ItemChanges></UpdateItemType>"#;
    assert_eq!(extract_conflict_resolution(xml), None);
}

#[test]
fn test_extract_conflict_resolution_soap_envelope() {
    // Full SOAP envelope with namespace prefix on UpdateItem
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  ConflictResolution="AlwaysOverwrite"
                  MessageDisposition="SendOnly"
                  SendMeetingInvitationsOrCancellations="SendToNone">
      <m:ItemChanges>
        <t:ItemChange xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
          <t:ItemId Id="ABC" ChangeKey="123" />
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#;
    assert_eq!(
        extract_conflict_resolution(xml).as_deref(),
        Some("alwaysoverwrite")
    );
}

// --- EWS notifications (MS-OXWSNTIF) wire-format tests ---

/// A self-closing operation element (`<m:GetServerTimeZones .../>`, the shape
/// .NET's XmlWriter emits for an empty element) must be detected like its
/// expanded form. A Start-only scan rejected it with `ErrorInvalidRequest`
/// before the handler ever ran — a live Classic Outlook defect the A5 load
/// harness surfaced.
#[test]
fn detect_action_accepts_a_self_closing_operation_element() {
    assert_eq!(
        detect_action(r#"<m:GetServerTimeZones ReturnFullTimeZoneData="false"/>"#),
        Some(EwsAction::GetServerTimeZones)
    );
    assert_eq!(
        detect_action(
            r#"<GetFolderInfo xmlns="http://schemas.microsoft.com/exchange/services/2006/messages"/>"#
        ),
        Some(EwsAction::GetFolderInfo)
    );
    // A self-closing element that is NOT an operation still falls through to
    // the real operation that follows it.
    assert_eq!(
        detect_action(
            r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Header><t:RequestServerVersion xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types" Version="Exchange2013"/></soap:Header><soap:Body><m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"/></soap:Body></soap:Envelope>"#
        ),
        Some(EwsAction::GetServerTimeZones)
    );
}

#[test]
fn test_detect_action_recognizes_notification_operations() {
    // Each of the four notification operations must be detected from a SOAP
    // envelope body, with both the `m:` and bare-tag conventions.
    let subscribe = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest/></m:Subscribe>"#;
    assert_eq!(detect_action(subscribe), Some(EwsAction::Subscribe));

    let unsubscribe = r#"<m:Unsubscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:SubscriptionId>abc</m:SubscriptionId></m:Unsubscribe>"#;
    assert_eq!(detect_action(unsubscribe), Some(EwsAction::Unsubscribe));

    let get_events = r#"<m:GetEvents xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:SubscriptionId>abc</m:SubscriptionId></m:GetEvents>"#;
    assert_eq!(detect_action(get_events), Some(EwsAction::GetEvents));

    let streaming = r#"<m:GetStreamingEvents xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:SubscriptionIds/></m:GetStreamingEvents>"#;
    assert_eq!(
        detect_action(streaming),
        Some(EwsAction::GetStreamingEvents)
    );
}

#[test]
fn test_response_message_names_for_notifications() {
    assert_eq!(
        EwsAction::Subscribe.response_message_name(),
        "SubscribeResponseMessage"
    );
    assert_eq!(
        EwsAction::Unsubscribe.response_message_name(),
        "UnsubscribeResponseMessage"
    );
    assert_eq!(
        EwsAction::GetEvents.response_message_name(),
        "GetEventsResponseMessage"
    );
    assert_eq!(
        EwsAction::GetStreamingEvents.response_message_name(),
        "GetStreamingEventsResponseMessage"
    );
}

#[test]
fn test_watermark_round_trip() {
    // encode/decode is a bijection over u64 (server-opaque to the client).
    for seq in [0u64, 1, 42, u64::MAX / 2, u64::MAX] {
        let wm = encode_watermark(seq);
        assert_eq!(decode_watermark(&wm), seq, "round-trip failed for {seq}");
    }
    // Unknown / malformed watermarks degrade gracefully to 0 (treated as
    // "before any event"), never panic.
    assert_eq!(decode_watermark("not-base64!!"), 0);
    assert_eq!(decode_watermark(""), 0);
    assert_eq!(decode_watermark("AAAA"), 0); // wrong length
}

#[test]
fn test_parse_subscription_request_all_folders() {
    let body = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest SubscribeToAllFolders="true"><m:FolderIds/><m:EventTypes><t:EventType>CopiedEvent</t:EventType></m:EventTypes></m:PullSubscriptionRequest></m:Subscribe>"#;
    let parsed = parse_subscription_request(body);
    assert!(parsed.folders.is_none(), "SubscribeToAllFolders=>None");
    let types = parsed.event_types.expect("event types");
    assert_eq!(types, HashSet::from(["CopiedEvent".to_string()]));
}

#[test]
fn test_parse_subscription_request_explicit_folders() {
    let body = r#"<m:PullSubscriptionRequest xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">
            <m:FolderIds>
                <t:FolderId Id="inbox-1" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"/>
                <t:DistinguishedFolderId Id="calendar" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"/>
            </m:FolderIds>
            <m:EventTypes>
                <t:EventType>NewMailEvent</t:EventType>
                <t:EventType>CreatedEvent</t:EventType>
            </m:EventTypes>
        </m:PullSubscriptionRequest>"#;
    let parsed = parse_subscription_request(body);
    let folders = parsed.folders.expect("explicit folders");
    assert!(folders.contains("inbox-1"));
    assert!(folders.contains("calendar"));
    let types = parsed.event_types.expect("event types");
    assert!(types.contains("NewMailEvent"));
    assert!(types.contains("CreatedEvent"));
}

#[test]
fn test_render_notification_event_created() {
    let event = NotificationEvent::ItemCreated {
        owner: "alice".to_string(),
        folder_id: "inbox-1".to_string(),
        item_id: "item-1".to_string(),
        change_key: "ck-1".to_string(),
    };
    let xml = render_notification_event(&event, "AAAAAA==", "2026-01-01T00:00:00Z");
    assert!(xml.contains("<t:CreatedEvent>"));
    assert!(xml.contains("<t:Watermark>AAAAAA==</t:Watermark>"));
    assert!(xml.contains("Id=\"item-1\""));
    assert!(xml.contains("ChangeKey=\"ck-1\""));
    assert!(xml.contains("Id=\"inbox-1\""));
}

#[test]
fn test_render_notification_event_deleted_omits_changekey() {
    // DeletedEvent carries no ChangeKey per MS-OXWSNTIF.
    let event = NotificationEvent::ItemDeleted {
        owner: "alice".to_string(),
        folder_id: "inbox-1".to_string(),
        item_id: "item-1".to_string(),
    };
    let xml = render_notification_event(&event, "Wm=", "2026-01-01T00:00:00Z");
    assert!(xml.contains("<t:DeletedEvent>"));
    assert!(!xml.contains("ChangeKey"));
}

#[test]
fn test_render_notification_includes_subscription_id_and_more_events() {
    let events_xml = "<t:CreatedEvent/>";
    let n = render_notification("sub-1", Some("PREV"), true, events_xml);
    assert!(n.contains("<t:SubscriptionId>sub-1</t:SubscriptionId>"));
    assert!(n.contains("<t:PreviousWatermark>PREV</t:PreviousWatermark>"));
    assert!(n.contains("<t:MoreEvents>true</t:MoreEvents>"));
    assert!(n.contains("<t:CreatedEvent/>"));

    let n2 = render_notification("sub-1", None, false, "");
    assert!(!n2.contains("PreviousWatermark"));
    assert!(n2.contains("<t:MoreEvents>false</t:MoreEvents>"));
}

// --- subscription-kind detection from XML structure (item 1) ---

#[test]
fn test_detect_subscription_request_kind_from_structure() {
    // The default `m:`-prefixed bodies.
    let pull = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest><m:Timeout>30</m:Timeout></m:PullSubscriptionRequest></m:Subscribe>"#;
    assert_eq!(
        detect_subscription_request_kind(pull),
        Some(DetectedSubscriptionRequest::Pull)
    );
    let streaming = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:StreamingSubscriptionRequest/></m:Subscribe>"#;
    assert_eq!(
        detect_subscription_request_kind(streaming),
        Some(DetectedSubscriptionRequest::Streaming)
    );
    let push = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PushSubscriptionRequest><m:URL>http://example/cb</m:URL></m:PushSubscriptionRequest></m:Subscribe>"#;
    assert_eq!(
        detect_subscription_request_kind(push),
        Some(DetectedSubscriptionRequest::Push)
    );

    // Self-closing (empty-element) form: <PullSubscriptionRequest/>.
    let pull_empty = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest/></m:Subscribe>"#;
    assert_eq!(
        detect_subscription_request_kind(pull_empty),
        Some(DetectedSubscriptionRequest::Pull)
    );

    // No request element -> None.
    let bare = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"></m:Subscribe>"#;
    assert_eq!(detect_subscription_request_kind(bare), None);

    // The element name appearing *outside* a Subscribe ancestor must not
    // be mis-detected (structure-based gating).
    let outside = r#"<m:SomethingElse xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><m:PullSubscriptionRequest/></m:SomethingElse>"#;
    assert_eq!(detect_subscription_request_kind(outside), None);
}

#[test]
fn test_detect_subscription_request_kind_is_namespace_insensitive() {
    // A different/absent namespace prefix must still be detected because
    // matching is on the local element name, not the raw substring. This is
    // the exact brittleness the review flagged for `body.contains(…)`.
    let pull_alt = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><tns:Subscribe xmlns:tns="urn:something"><tns:PullSubscriptionRequest>
  <tns:Timeout>10</tns:Timeout>
</tns:PullSubscriptionRequest></tns:Subscribe></soap:Body></soap:Envelope>"#;
    assert_eq!(
        detect_subscription_request_kind(pull_alt),
        Some(DetectedSubscriptionRequest::Pull)
    );
    // Whitespace/formatting noise must not misroute detection (would defeat
    // a naïve `body.contains("PullSubscriptionRequest")` that could also
    // accidentally match a stray occurrence in a comment).
    let with_comment = r#"<m:Subscribe xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"><!-- not a PullSubscriptionRequest --><m:StreamingSubscriptionRequest/></m:Subscribe>"#;
    assert_eq!(
        detect_subscription_request_kind(with_comment),
        Some(DetectedSubscriptionRequest::Streaming)
    );
}

// --- streaming SOAP envelope is well-formed (item 7) ---

#[test]
fn test_streaming_header_and_footer_balance_envelope() {
    let header = streaming_header();
    assert!(header.contains("<s:Envelope"));
    assert!(header.contains("<s:Body>"));
    assert!(
        !header.contains("</s:Body>"),
        "header must not pre-close the body"
    );

    let footer = streaming_footer();
    assert!(footer.contains("</s:Body>"));
    assert!(footer.contains("</s:Envelope>"));
    assert!(
        !footer.contains("<s:Envelope"),
        "footer must not reopen an envelope"
    );

    let fragment = streaming_fragment("<t:Notification/>", "", "OK");
    // A non-terminal fragment must not itself open or close the envelope
    // (envelope open/close is owned solely by header/footer).
    assert!(!fragment.contains("<s:Envelope"));
    assert!(!fragment.contains("</s:Envelope>"));
    assert!(
        fragment.contains("<m:GetStreamingEventsResponse"),
        "fragment carries the response element"
    );
    assert!(fragment.contains("ConnectionStatus>OK<"));

    let closed = streaming_fragment("", "", "Closed");
    assert!(closed.contains("ConnectionStatus>Closed<"));

    // header + a fragment + footer must form balanced envelope tags.
    let full = format!("{header}{fragment}{footer}");
    assert_eq!(
        full.matches("<s:Envelope").count(),
        full.matches("</s:Envelope>").count(),
        "envelope open/close balanced"
    );
    assert_eq!(
        full.matches("<s:Body").count(),
        full.matches("</s:Body>").count(),
        "body open/close balanced"
    );
}

#[test]
fn test_persona_fields_use_email_as_deterministic_persona_id() {
    // PersonaId must be the SMTP address (not a random UUID) so GetPersona
    // can round-trip a PersonaId from FindPeople back to the directory entry.
    let contact = Contact {
        display_name: "Alice Example".to_string(),
        email: "alice@example.com".to_string(),
        title: Some("Engineer".to_string()),
        office: None,
        phone: None,
        department: None,
        company: None,
        last_modified: None,
    };
    let xml = persona_fields_from_contact(&contact);
    assert!(
        xml.contains(r#"<t:PersonaId Id="alice@example.com" ChangeKey="01"/>"#),
        "PersonaId should carry the SMTP address: {xml}"
    );
    assert!(xml.contains("<t:DisplayName>Alice Example</t:DisplayName>"));
    assert!(xml.contains("<t:EmailAddress>alice@example.com</t:EmailAddress>"));
    assert!(xml.contains("<t:RoutingType>SMTP</t:RoutingType>"));
    assert!(xml.contains("<t:MailboxType>Mailbox</t:MailboxType>"));
    assert!(xml.contains("<t:PersonaType>Person</t:PersonaType>"));
    // The helper renders fields only; it must not emit a wrapping <t:Persona>.
    assert!(!xml.contains("<t:Persona>"));
}

#[test]
fn test_persona_fields_escape_display_name() {
    let contact = Contact {
        display_name: "A & B <C> \"x\" 'y'".to_string(),
        email: "a@example.com".to_string(),
        title: None,
        office: None,
        phone: None,
        department: None,
        company: None,
        last_modified: None,
    };
    let xml = persona_fields_from_contact(&contact);
    assert!(!xml.contains("<t:DisplayName>A & B <C>"));
    assert!(xml.contains(
        "<t:DisplayName>A &amp; B &lt;C&gt; &quot;x&quot; &apos;y&apos;</t:DisplayName>"
    ));
}

#[test]
fn test_parse_push_subscription_request_extracts_fields() {
    let body = r#"<PushSubscriptionRequest>
            <FolderIds><DistinguishedFolderId Id="inbox"/></FolderIds>
            <EventTypes><EventType>CreatedEvent</EventType></EventTypes>
            <URL>https://client.example.com/callback</URL>
            <StatusFrequency>15</StatusFrequency>
            <CallerData>opaque-token</CallerData>
        </PushSubscriptionRequest>"#;
    let cfg = parse_push_subscription_request(body);
    assert_eq!(cfg.url, "https://client.example.com/callback");
    assert_eq!(cfg.status_frequency_minutes, 15);
    assert_eq!(cfg.caller_data.as_deref(), Some("opaque-token"));
}

#[test]
fn test_parse_push_subscription_request_status_frequency_boundaries() {
    // Missing StatusFrequency falls back to the default of 6 minutes.
    let no_freq = parse_push_subscription_request(
        r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL></PushSubscriptionRequest>"#,
    );
    assert_eq!(no_freq.status_frequency_minutes, 6);

    // Below the lower bound clamps up to 1.
    let below = parse_push_subscription_request(
        r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL><StatusFrequency>0</StatusFrequency></PushSubscriptionRequest>"#,
    );
    assert_eq!(below.status_frequency_minutes, 1);

    // Above the upper bound clamps down to 1440.
    let above = parse_push_subscription_request(
        r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL><StatusFrequency>99999</StatusFrequency></PushSubscriptionRequest>"#,
    );
    assert_eq!(above.status_frequency_minutes, 1440);

    // Non-numeric StatusFrequency falls back to the default.
    let non_numeric = parse_push_subscription_request(
        r#"<PushSubscriptionRequest><URL>https://c.example/cb</URL><StatusFrequency>abc</StatusFrequency></PushSubscriptionRequest>"#,
    );
    assert_eq!(non_numeric.status_frequency_minutes, 6);
}

#[test]
fn test_render_send_notification_status_event_keepalive() {
    let delivery = PushDelivery {
        subscription_id: "sub-id-1".to_string(),
        url: "https://client.example.com/callback".to_string(),
        caller_data: None,
        watermark: 7,
        events: Vec::new(),
    };
    let xml = render_send_notification(&delivery);
    assert!(xml.contains("<m:SendNotification"));
    assert!(xml.contains("<m:SendNotificationResponseMessage"));
    assert!(xml.contains("<t:SubscriptionId>sub-id-1</t:SubscriptionId>"));
    assert!(xml.contains("<t:StatusEvent>"));
    assert!(!xml.contains("<t:CreatedEvent>"));
}

#[test]
fn test_render_send_notification_created_event() {
    let delivery = PushDelivery {
        subscription_id: "sub-id-2".to_string(),
        url: "https://client.example.com/callback".to_string(),
        caller_data: None,
        watermark: 0,
        events: vec![(
            crate::notifications::NotificationEvent::ItemCreated {
                owner: "alice".to_string(),
                folder_id: "inbox".to_string(),
                item_id: "item-123".to_string(),
                change_key: "ck-1".to_string(),
            },
            1,
        )],
    };
    let xml = render_send_notification(&delivery);
    assert!(xml.contains("<t:CreatedEvent>"));
    assert!(xml.contains("<t:SubscriptionId>sub-id-2</t:SubscriptionId>"));
    assert!(xml.contains("Id=\"item-123\""));
    assert!(!xml.contains("<t:StatusEvent>"));
}

#[test]
fn test_is_internal_ip_classifies_ranges() {
    use std::net::{Ipv4Addr, Ipv6Addr};

    // Internal IPv4 addresses must be blocked.
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::LOCALHOST))); // 127.0.0.1
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(
        169, 254, 169, 254
    )))); // link-local metadata
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)))); // CGNAT
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
    assert!(is_internal_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)))); // documentation

    // Public IPv4 addresses must be allowed.
    assert!(!is_internal_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
    assert!(!is_internal_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));

    // Internal IPv6 ranges must be blocked.
    assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::LOCALHOST))); // ::1
    assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED))); // ::
    assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::new(
        0xfc00, 0, 0, 0, 0, 0, 0, 1
    )))); // unique-local
    assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::new(
        0xfe80, 0, 0, 0, 0, 0, 0, 1
    )))); // link-local
    assert!(is_internal_ip(IpAddr::V6(Ipv6Addr::new(
        0x2001, 0x0db8, 0, 0, 0, 0, 0, 1
    )))); // documentation

    // IPv4-mapped loopback (::ffff:127.0.0.1) must be blocked.
    let mapped = Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001);
    assert!(is_internal_ip(IpAddr::V6(mapped)));

    // A public IPv6 address must be allowed.
    assert!(!is_internal_ip(IpAddr::V6(Ipv6Addr::new(
        0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111
    ))));
}

#[tokio::test]
async fn test_validate_push_callback_url_ssrf() {
    // Loopback must be rejected.
    assert!(
        validate_push_callback_url("http://127.0.0.1:8080/cb")
            .await
            .is_err()
    );
    assert!(
        validate_push_callback_url("http://localhost/cb")
            .await
            .is_err()
    );
    // Link-local metadata endpoint must be rejected.
    assert!(
        validate_push_callback_url("http://169.254.169.254/latest/meta-data/")
            .await
            .is_err()
    );
    // Embedded credentials must be rejected.
    assert!(
        validate_push_callback_url("http://user:pass@example.com/cb")
            .await
            .is_err()
    );
    // Unsupported scheme must be rejected.
    assert!(
        validate_push_callback_url("ftp://example.com/cb")
            .await
            .is_err()
    );
    // A hostless URL must be rejected.
    assert!(validate_push_callback_url("http://").await.is_err());

    // A public IP literal with http(s) must be accepted (unless the test
    // environment cannot reach/resolve it, which IP literals avoid).
    assert!(
        validate_push_callback_url("https://8.8.8.8/cb")
            .await
            .is_ok(),
        "a public address should be accepted"
    );
}

/// In-memory AppState with email enabled and JMAP pointed at an
/// unroutable loopback endpoint — enough to pass the meeting-response
/// gates and drive the RSVP pipeline deterministically into a backend
/// failure.
async fn meeting_test_state() -> Arc<crate::models::AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
}

fn meeting_auth() -> AuthContext {
    AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    }
}

/// `MarkAsJunk`'s `MoveItem` attribute is `use="required"`
/// ([MS-OXWSCORE] §3.1.4.1.3.2): an absent attribute is a malformed
/// request and must not move (or even look up) anything, while an explicit
/// `false` is the unsupported classify-only mode.
#[tokio::test]
async fn mark_as_junk_rejects_missing_or_false_move_item() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let body = |attrs: &str| {
        format!(
            r#"<m:MarkAsJunk {attrs}><m:ItemIds><t:ItemId Id="em-1"/></m:ItemIds></m:MarkAsJunk>"#
        )
    };

    let resp = handle_mark_as_junk(&state, &auth, &body(r#"IsJunk="true""#)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    assert!(
        text.contains("MarkAsJunk requires the MoveItem attribute"),
        "{text}"
    );

    let resp = handle_mark_as_junk(&state, &auth, &body(r#"IsJunk="true" MoveItem="false""#)).await;
    let text = response_body(resp).await;
    assert!(
        text.contains("MarkAsJunk without MoveItem=true is not supported"),
        "{text}"
    );
}

async fn response_body(resp: Response) -> String {
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("response body");
    String::from_utf8_lossy(&body).into_owned()
}

/// §16: an EWS SyncState cursor below the pruned journal floor has had
/// part of its window deleted and must be rejected with
/// ErrorInvalidSyncStateData so the client re-primes, rather than resume
/// across a re-keyed gap.
#[tokio::test]
async fn sync_folder_items_rejects_pruned_sync_state() {
    let state = meeting_test_state().await;
    let owner = owner_from_username("user@example.com");

    // Journal a couple of rows so pruning has something to floor on.
    for i in 0..3 {
        state
            .storage
            .upsert_item_map(
                owner,
                &format!("http://cal/{i}"),
                "calendar/",
                &format!("cal-{i}"),
                &format!("uid-{i}"),
                "e",
            )
            .await
            .expect("journal upsert");
    }
    // A device watermark lets the pruner remove everything up to id 3.
    state
        .storage
        .set_sync_key(owner, "1::dev", "k", Some("seq:3"))
        .await
        .expect("watermark");
    assert_eq!(state.storage.prune_change_journal(owner).await.unwrap(), 3);

    // A cursor from below the floor is stale.
    let stale_state = encode_sync_state_cursor(1, 1);
    let body = format!(
        r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:SyncState>{}</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#,
        stale_state
    );
    let resp = handle_sync_folder_items(&state, &meeting_auth(), &body).await;
    let text = response_body(resp).await;
    assert!(
        text.contains("ErrorInvalidSyncStateData"),
        "a pruned SyncState must force a re-prime: {text}"
    );

    // A null SyncState (fresh prime) is not rejected as stale — it is
    // allowed to proceed to the backend read (which fails only because the
    // test's JMAP/CalDAV endpoint is unreachable, not because of pruning).
    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:SyncState></m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let text = response_body(resp).await;
    assert!(
        !text.contains("ErrorInvalidSyncStateData"),
        "a null SyncState must not be rejected as stale: {text}"
    );

    // A STALE GATEWAY-PERSISTED cursor (below the pruned floor) with a null
    // request must likewise not be rejected: `ews_sync_state` is outside the
    // pruning floor scan, so rejecting it would spin an unrecoverable
    // re-prime loop. The handler must instead take the snapshot-prime path.
    let folder_id = folder_id_for_owner(owner);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, &encode_sync_state_cursor(1, 1))
        .await
        .expect("persist stale cursor");
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let text = response_body(resp).await;
    assert!(
        !text.contains("ErrorInvalidSyncStateData"),
        "a stale persisted cursor must re-prime, not be rejected as stale: {text}"
    );
}
// ---- EWS calendar item timezone render↔parse round-trip (§14) ----

/// §14 both-directions proof at the EWS wire level: rendering a stored
/// IANA zone emits `<t:StartTimeZone Id="…" Name="…"/>` where Id is the
/// Windows registry id, Name is the SAME variant's display description
/// (Exchange's own attribute form — Id and Name are always a matched
/// pair, never two independently-resolved zones), and parsing that
/// fragment back resolves to the SAME IANA id with the instant preserved.
/// Berlin/Amsterdam relative-DST zones are §14's named breakage point and
/// are covered explicitly.
#[test]
fn ews_calendar_item_timezone_renders_and_parses_back_to_same_iana() {
    use chrono::TimeZone as _;

    let amp = "\u{26}";
    for zone in ["America/Los_Angeles", "Europe/Berlin", "Europe/Amsterdam"] {
        let item = crate::calendar::CalendarItem {
            uid: format!("ews-tz-{zone}"),
            subject: "TZ round trip".to_string(),
            start: chrono::Utc.with_ymd_and_hms(2025, 7, 1, 16, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2025, 7, 1, 17, 0, 0).unwrap(),
            all_day: false,
            timezone: Some(zone.to_string()),
            ..Default::default()
        };
        let xml = render_ews_calendar_item_xml_with_shape(
            &format!("id-{zone}"),
            "ck",
            &item,
            ItemShape::AllProperties,
            false,
            None,
        );

        let (win, display) = crate::timezone::iana_to_windows_timezone_pair(zone)
            .unwrap_or_else(|| panic!("{zone}: no Windows Id/Name pair"));
        let id_attr = format!(
            r#"<t:StartTimeZone Id="{}" Name="{}"/>"#,
            xml_escape(&win),
            xml_escape(&display)
        );
        assert!(
            xml.contains(&id_attr),
            "{zone}: StartTimeZone must pair Id with the same variant's description:\n{xml}"
        );
        assert!(
            xml.contains(&format!(r#"<t:MeetingTimeZone TimeZoneName="{win}"/>"#)),
            "{zone}: MeetingTimeZone carries the Windows registry id:\n{xml}"
        );

        // Name escaping: the US/Canada description's ampersand must be
        // XML-escaped on the wire.
        if display.contains(amp) {
            let esc = format!(r#"Name="{}""#, display.replace(amp, "\u{26}amp;"));
            assert!(
                xml.contains(&esc),
                "{zone}: description ampersand must be escaped:\n{xml}"
            );
            assert!(
                !xml.contains(&format!(r#"Name="{display}""#)),
                "{zone}: raw ampersand leaked into an attribute:\n{xml}"
            );
        }

        // Parse the rendered fragment back: same zone, same instant. The
        // fragment travels inside the EWS envelope (whose root declares
        // xmlns:t), so declare it for the standalone parse.
        let wrapped = format!(
            "<m:Items xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\">{xml}</m:Items>"
        );
        let round = crate::calendar::parse_ews_calendar_item(&wrapped)
            .unwrap_or_else(|e| panic!("{zone}: re-parse failed: {e}"));
        // Windows zones are coarser than IANA ids (Amsterdam and Berlin
        // share "W. Europe Standard Time"), so the reverse resolution is
        // the canonical representative of the Windows zone — assert the
        // round-trip lands exactly there.
        let expected = crate::timezone::windows_timezone_name_to_iana(&win)
            .unwrap_or_else(|| panic!("{zone}: Windows id {win} resolves to no IANA id"));
        assert_eq!(
            round.timezone.as_deref(),
            Some(expected.as_str()),
            "{zone}: StartTimeZone round-trip mismatch:\n{xml}"
        );
        assert_eq!(round.start, item.start, "{zone}: start instant drifted");
        assert_eq!(round.end, item.end, "{zone}: end instant drifted");
        // §14 no-offset-drift guarantee: the original zone and the
        // round-tripped zone must prescribe identical offsets across the
        // year (DST windows included), so recurring-expansion and naive
        // re-localization are indistinguishable between the two.
        let orig_tz: chrono_tz::Tz = zone.parse().expect("valid IANA");
        let round_tz: chrono_tz::Tz = expected.parse().expect("valid IANA");
        for m in [1u32, 4, 7, 10] {
            let ndt = chrono::NaiveDate::from_ymd_opt(2025, m, 15)
                .and_then(|d| d.and_hms_opt(12, 0, 0))
                .expect("sample date");
            use chrono::Offset as _;
            let o = |tz: chrono_tz::Tz| {
                ndt.and_local_timezone(tz)
                    .earliest()
                    .map(|dt| dt.offset().fix().local_minus_utc())
            };
            assert_eq!(
                o(orig_tz),
                o(round_tz),
                "{zone} vs {expected}: offset drift in month {m}"
            );
        }
    }
}

/// Pins the exact human-readable display description for one zone so a
/// `windows-timezones` description change (or a ladder regression that
/// resolves a different variant) is caught: Outlook renders this string
/// in its timezone picker.
#[test]
fn ews_calendar_item_starttimezone_name_is_windows_display_description() {
    use chrono::TimeZone as _;

    let item = crate::calendar::CalendarItem {
        uid: "ews-tz-pacific".to_string(),
        subject: "Pacific".to_string(),
        start: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap(),
        end: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap(),
        timezone: Some("America/Los_Angeles".to_string()),
        ..Default::default()
    };
    let xml = render_ews_calendar_item_xml_with_shape(
        "id",
        "ck",
        &item,
        ItemShape::AllProperties,
        false,
        None,
    );
    assert!(
            xml.contains(
                "<t:StartTimeZone Id=\"Pacific Standard Time\" Name=\"(UTC-08:00) Pacific Time (US \u{26}amp; Canada)\"/>"
            ),
            "StartTimeZone must carry Exchange's own Id+description pair:\n{xml}"
        );
    assert!(
            xml.contains(
                "<t:EndTimeZone Id=\"Pacific Standard Time\" Name=\"(UTC-08:00) Pacific Time (US \u{26}amp; Canada)\"/>"
            ),
            "EndTimeZone must carry the same pair:\n{xml}"
        );
}

// ---- GetServerTimeZones ([MS-OXWSGTZ] §3.1.4.1.3.3) ----

#[tokio::test]
async fn get_server_time_zones_full_includes_pacific_definition_with_dst() {
    let resp = handle_get_server_time_zones("<m:GetServerTimeZones/>").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    assert!(text.contains("<m:GetServerTimeZonesResponseMessage ResponseClass=\"Success\">"));
    assert!(text.contains("<m:ResponseCode>NoError</m:ResponseCode>"));
    assert!(text.contains("<m:TimeZoneDefinitions>"));
    let pacific = text
        .split("<t:TimeZoneDefinition ")
        .find(|chunk| chunk.starts_with("Id=\"Pacific Standard Time\""))
        .expect("Pacific Standard Time definition present");
    // Standard period bias is PT8H ([MS-OXWSGTZ] §4 sign convention:
    // UTC-9 Alaska is PT9H, so UTC-8 Pacific is PT8H).
    assert!(
        pacific.contains(r#"<t:Period Bias="PT8H" Name="Standard""#),
        "Pacific standard period must be PT8H:\n{pacific}"
    );
    assert!(
        pacific.contains(r#"<t:Period Bias="PT7H" Name="Daylight""#),
        "Pacific daylight period must be PT7H:\n{pacific}"
    );
    assert!(
        pacific.contains(
            "<t:Month>3</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek><t:Occurrence>2</t:Occurrence>"
        ),
        "US DST starts the 2nd Sunday of March:\n{pacific}"
    );
    assert!(
        pacific.contains(
            "<t:Month>11</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek><t:Occurrence>1</t:Occurrence>"
        ),
        "US DST ends the 1st Sunday of November:\n{pacific}"
    );
    assert!(
        pacific.contains(r#"<t:TransitionsGroup Id="0">"#),
        "definition must carry a transitions group"
    );
    assert!(
        pacific.contains("<t:Transition><t:To Kind=\"Group\">0</t:To></t:Transition>"),
        "the group must be referenced from the transitions list"
    );
}

#[tokio::test]
async fn get_server_time_zones_names_only_omits_periods() {
    let resp =
        handle_get_server_time_zones(r#"<m:GetServerTimeZones ReturnFullTimeZoneData="false"/>"#)
            .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    assert!(
        !text.contains("<t:Periods>"),
        "names-only responses must not carry Periods:\n{text}"
    );
    assert!(
        !text.contains("<t:TransitionsGroups>"),
        "names-only responses must not carry TransitionsGroups:\n{text}"
    );
    assert!(
            text.contains(r#"<t:TimeZoneDefinition Id="Pacific Standard Time" Name="(UTC-08:00) Pacific Time (US &amp; Canada)"></t:TimeZoneDefinition>"#),
            "names-only entries are attribute-only elements:\n{text}"
        );
}

#[tokio::test]
async fn get_server_time_zones_names_only_accepts_every_xs_boolean_false_form() {
    // `ReturnFullTimeZoneData` is an xs:boolean ([MS-OXWSGTZ]
    // §3.1.4.1.3.3), whose lexical false forms are `false` and `0`. The
    // attribute is parsed as a real XML attribute (Outlook always sends
    // namespace-declared SOAP), so whitespace-padded values, single
    // quotes, and either lexical form all select the names-only shape;
    // a request with no attribute (or a value that is not a valid false
    // spelling, like `FALSE` or `no`) serves FULL data, the spec's
    // default.
    for body in [
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="false"/>"#,
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData='false'/>"#,
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="0"/>"#,
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="  false  "/>"#,
        concat!(
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages""#,
            r#" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types" ReturnFullTimeZoneData="false">"#,
            r#"<m:Ids><t:Id>Alaskan Standard Time</t:Id></m:Ids>"#,
            r#"</m:GetServerTimeZones>"#
        ),
    ] {
        assert!(
            get_server_time_zones_wants_names_only(body),
            "{body}: helper must see names-only"
        );
        let resp = handle_get_server_time_zones(body).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = response_body(resp).await;
        assert!(
            !text.contains("<t:Periods>"),
            "{body}: every xs:boolean false spelling must select names-only:\n{text}"
        );
    }

    for body in [
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="true"/>"#,
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="1"/>"#,
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="FALSE"/>"#,
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" ReturnFullTimeZoneData="no"/>"#,
        r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"/>"#,
    ] {
        let resp = handle_get_server_time_zones(body).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let text = response_body(resp).await;
        assert!(
            text.contains("<t:Periods>"),
            "{body}: only valid false spellings select names-only; everything else is full data:\n{text}"
        );
    }
}

#[tokio::test]
async fn get_server_time_zones_requested_ids_filter_in_order() {
    let resp = handle_get_server_time_zones(
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:Ids>
                 <t:Id>W. Europe Standard Time</t:Id>
                 <t:Id>Pacific Standard Time</t:Id>
               </m:Ids></m:GetServerTimeZones>"#,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    let west = text.find(r#"Id="W. Europe Standard Time""#);
    let pacific = text.find(r#"Id="Pacific Standard Time""#);
    assert!(west.is_some(), "W. Europe definition missing:\n{text}");
    assert!(pacific.is_some(), "Pacific definition missing:\n{text}");
    assert!(
        west.unwrap() < pacific.unwrap(),
        "definitions must follow request order"
    );
    // Exactly the two requested ids.
    let count = text.matches("<t:TimeZoneDefinition ").count();
    assert_eq!(count, 2, "only the requested ids may appear:\n{text}");
}

#[tokio::test]
async fn get_server_time_zones_unknown_id_is_silently_dropped() {
    let resp = handle_get_server_time_zones(
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:Ids>
                 <t:Id>No Such Time Zone</t:Id>
                 <t:Id>Pacific Standard Time</t:Id>
               </m:Ids></m:GetServerTimeZones>"#,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    assert!(
        text.contains(r#"<m:ResponseCode>NoError</m:ResponseCode>"#),
        "unrecognized ids are skipped, not errors:\n{text}"
    );
    let count = text.matches("<t:TimeZoneDefinition ").count();
    assert_eq!(count, 1, "only the recognized id appears:\n{text}");
}

#[tokio::test]
async fn get_server_time_zones_serves_every_windows_zone() {
    use strum::IntoEnumIterator;
    use windows_timezones::WindowsTimezone;

    let resp = handle_get_server_time_zones("<m:GetServerTimeZones/>").await;
    let text = response_body(resp).await;
    let served = text.matches("<t:TimeZoneDefinition ").count();
    let total = WindowsTimezone::iter().count();
    assert_eq!(
        served, total,
        "every Windows zone must be served (expected {total}, served {served})"
    );
    // Every served definition is well-formed: the names-only set must
    // still render one element per zone with an Id and a Name.
    for variant in WindowsTimezone::iter() {
        assert!(
            text.contains(&format!(r#"Id="{}""#, variant.name())),
            "missing definition for {}",
            variant.name()
        );
    }
}

#[tokio::test]
async fn get_server_time_zones_definition_matches_eas_blob_for_same_zone() {
    // Cross-transport §14 proof: the EWS TimeZoneDefinition's periods
    // and the EAS TZI blob describe the SAME zone boundaries — Pacific
    // standard PT8H / daylight PT7H, DST 2nd-Sunday March 02:00,
    // standard 1st-Sunday November 02:00.
    let blob =
        crate::timezone::iana_to_eas_timezone_blob("America/Los_Angeles").expect("Pacific blob");
    let decoded = crate::timezone::decode_eas_timezone_blob(&blob).expect("decodes");
    assert_eq!(decoded.bias, 480);
    assert_eq!(decoded.daylight_bias, -60);
    let resp = handle_get_server_time_zones(
            r#"<m:GetServerTimeZones xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:Ids><t:Id>Pacific Standard Time</t:Id></m:Ids></m:GetServerTimeZones>"#,
        )
        .await;
    let text = response_body(resp).await;
    assert!(text.contains(r#"<t:Period Bias="PT8H" Name="Standard""#));
    assert!(text.contains(r#"<t:Period Bias="PT7H" Name="Daylight""#));
    assert!(text.contains("<t:TimeOffset>PT2H</t:TimeOffset>"));
}

/// A CreateItem whose Items carry an object that is none of the three
/// meeting-response types is rejected up front with 400.
#[tokio::test]
async fn meeting_response_object_unrecognized_is_rejected() {
    let state = meeting_test_state().await;
    let body = r#"<m:CreateItem><m:Items><t:FooItem/></t:Items></m:CreateItem>"#;
    let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let text = response_body(resp).await;
    assert!(text.contains("ErrorInvalidRequest"), "{text}");
}

/// [MS-OXWSMTGS]: the response object must reference the meeting-request
/// message; a missing ReferenceItemId is a schema violation.
#[tokio::test]
async fn meeting_response_object_requires_reference_item_id() {
    let state = meeting_test_state().await;
    let body = r#"<m:CreateItem><m:Items><t:AcceptItem/></t:Items></m:CreateItem>"#;
    let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let text = response_body(resp).await;
    assert!(text.contains("ErrorSchemaValidation"), "{text}");
}

/// The full pipeline must be wired: AcceptItem with a reference id
/// resolves through JMAP, fails against the unroutable backend, and maps
/// ResolveFailure::ServerError to ErrorInternalServerError — not a panic,
/// a bare 500 body, or a success response.
#[tokio::test]
async fn meeting_response_object_backend_failure_maps_to_internal_error() {
    let state = meeting_test_state().await;
    let body = r#"<m:CreateItem><m:Items><t:AcceptItem><t:ReferenceItemId Id="em-anything" ChangeKey="ck"/></t:AcceptItem></t:Items></m:CreateItem>"#;
    let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let text = response_body(resp).await;
    assert!(text.contains("ErrorInternalServerError"), "{text}");
    // EWS error semantics: a ResponseClass="Error" ResponseMessage in a
    // well-formed SOAP envelope (not a bare text body).
    assert!(text.contains(r#"ResponseClass="Error""#), "{text}");
}

/// With email disabled the meeting-response objects fail fast with a
/// Forbidden gate — no pipeline access at all.
#[tokio::test]
async fn meeting_response_object_requires_email_enabled() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        email_enabled: false,
        jmap_base: "http://127.0.0.1:1".to_string(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    let body = r#"<m:CreateItem><m:Items><t:AcceptItem><t:ReferenceItemId Id="em-anything" ChangeKey="ck"/></t:AcceptItem></t:Items></m:CreateItem>"#;
    let resp = handle_meeting_response_object(&state, &meeting_auth(), body).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let text = response_body(resp).await;
    assert!(text.contains("Email operations are not enabled"), "{text}");
}

/// The reply Body of a meeting response object is read from the response
/// object's own XML block. In a full SOAP request the envelope's
/// `<s:Body>` shares the `Body` local name, so the unscoped text scan
/// swallows the envelope: when the object carries no `t:Body`, every
/// stray text node in the envelope becomes the "reply body" of the email.
#[test]
fn meeting_reply_body_is_scoped_to_the_response_object() {
    // The attendee typed a reply — scoped extraction finds it.
    let soap_with_reply = concat!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">"#,
        r#"<s:Header><t:RequestServerVersion Version="Exchange2013"/></s:Header>"#,
        r#"<s:Body><m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages">"#,
        r#"<m:Items><t:AcceptItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">"#,
        r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
        r#"<t:Body BodyType="Text">Will be there!</t:Body>"#,
        r#"</t:AcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
    );
    let block = extract_first_tag_block(soap_with_reply, b"AcceptItem").expect("block");
    assert!(block.starts_with("<t:AcceptItem"));
    assert!(block.ends_with("</t:AcceptItem>"));
    assert_eq!(
        extract_first_tag_text(&block, b"Body").as_deref(),
        Some("Will be there!")
    );

    // No reply Body typed: the unscoped scan still "finds" a Body — the
    // envelope's s:Body, aggregating its textual content (here the
    // proposal timestamps) into a bogus reply text. The scoped scan
    // correctly yields None, so the pipeline renders its default text.
    let soap_without_reply = concat!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope">"#,
        r#"<s:Body><m:CreateItem>"#,
        r#"<m:Items><t:TentativelyAcceptItem>"#,
        r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
        r#"<t:ProposedStart>2026-07-10T12:00:00Z</t:ProposedStart>"#,
        r#"<t:ProposedEnd>2026-07-10T13:00:00Z</t:ProposedEnd>"#,
        r#"</t:TentativelyAcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
    );
    let leaked =
        extract_first_tag_text(soap_without_reply, b"Body").expect("unscoped matches s:Body");
    assert!(
        leaked.contains("2026-07-10T12:00:00Z"),
        "unscoped scan leaks envelope text: {leaked}"
    );
    let block = extract_first_tag_block(soap_without_reply, b"TentativelyAcceptItem")
        .expect("tentative block");
    assert_eq!(
        extract_first_tag_text(&block, b"Body").filter(|t| !t.trim().is_empty()),
        None,
        "scoped scan must not treat the envelope as the reply Body"
    );
}

/// Without a reply Body (or with a whitespace-only one) the handler passes
/// `None` and the RSVP pipeline renders its default reply text — a blank
/// `t:Body` element must never surface as an empty email body.
#[test]
fn meeting_reply_body_absent_or_blank_yields_none() {
    let soap_without_body = concat!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>"#,
        r#"<m:CreateItem><m:Items><t:AcceptItem>"#,
        r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
        r#"</t:AcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
    );
    let none_block = extract_first_tag_block(soap_without_body, b"AcceptItem").expect("block");
    assert_eq!(
        extract_first_tag_text(&none_block, b"Body").filter(|t| !t.trim().is_empty()),
        None
    );

    let soap_blank_body = concat!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>"#,
        r#"<m:CreateItem><m:Items><t:AcceptItem>"#,
        r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
        r#"<t:Body BodyType="Text">   </t:Body>"#,
        r#"</t:AcceptItem></m:Items></m:CreateItem></s:Body></s:Envelope>"#,
    );
    let blank_block = extract_first_tag_block(soap_blank_body, b"AcceptItem").expect("block");
    assert_eq!(
        extract_first_tag_text(&blank_block, b"Body").filter(|t| !t.trim().is_empty()),
        None
    );
}

/// The response-object block extraction is nesting-aware: a same-name
/// descendant is content, not a terminator, and the TentativelyAcceptItem
/// decision picks its own tag — the `AcceptItem` local name must not
/// match it.
#[test]
fn extract_first_tag_block_matches_local_names_nesting_aware() {
    let xml = concat!(
        r#"<m:CreateItem><m:Items><t:TentativelyAcceptItem>"#,
        r#"<t:ReferenceItemId Id="em-1" ChangeKey="ck"/>"#,
        r#"<t:Body BodyType="Text">Maybe</t:Body>"#,
        r#"</t:TentativelyAcceptItem></m:Items></m:CreateItem>"#,
    );
    let block = extract_first_tag_block(xml, b"TentativelyAcceptItem").expect("tentative block");
    assert_eq!(
        extract_first_tag_text(&block, b"Body").as_deref(),
        Some("Maybe")
    );
    // The shorter response-object name must not match the longer one.
    assert!(extract_first_tag_block(xml, b"AcceptItem").is_none());

    // Nesting: an element with a same-named child spans both.
    let nested = "<a:Body>outer <a:Body>inner</a:Body> tail</a:Body>";
    let block = extract_first_tag_block(nested, b"Body").expect("nested block");
    assert_eq!(block, nested);
    assert!(extract_first_tag_block(nested, b"Nothing").is_none());

    // Self-closing match: the block is the empty element itself.
    let self_closed = "<m:Items><t:AcceptItem/></m:Items>";
    assert_eq!(
        extract_first_tag_block(self_closed, b"AcceptItem").as_deref(),
        Some("<t:AcceptItem/>")
    );

    // Unterminated document: no block, not a panic.
    let unterminated = "<m:Items><t:AcceptItem><t:Body>x</t:Body>";
    assert!(extract_first_tag_block(unterminated, b"AcceptItem").is_none());
}

/// The SOAP faultcode is derived from the HTTP status: server-side for a
/// 5xx, client-side for a 4xx error.
#[tokio::test]
async fn soap_fault_derives_faultcode_from_status() {
    // 5xx is server-side; everything else is the client's request.
    let server = soap_fault(
        "ErrorInternalServerError",
        "boom",
        StatusCode::INTERNAL_SERVER_ERROR,
    );
    let body = axum::body::to_bytes(server.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&body).contains("<faultcode>s:Server</faultcode>"),
        "a 5xx fault must be s:Server"
    );

    let client = soap_fault("ErrorInvalidRequest", "bad", StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(client.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&body).contains("<faultcode>s:Client</faultcode>"),
        "a 4xx fault must remain s:Client"
    );
}

#[tokio::test]
async fn handle_returns_retryable_fault_when_auth_backend_is_down() {
    let state = meeting_test_state().await;
    let mut headers = HeaderMap::new();
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode("user@example.com:pw");
    headers.insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
    );
    headers.insert(
        "x-forwarded-proto",
        axum::http::HeaderValue::from_static("https"),
    );
    let body = r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><GetFolder xmlns="http://schemas.microsoft.com/exchange/services/2006/messages"><FolderShape/></GetFolder></soap:Body></soap:Envelope>"#.to_string();

    let resp = handle(State(state), headers, body).await;
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a backend outage must be retryable, not 401"
    );
    assert!(
        !resp
            .headers()
            .contains_key(axum::http::header::WWW_AUTHENTICATE),
        "a backend outage must not challenge for credentials"
    );
    assert_eq!(
        resp.headers()
            .get(axum::http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("12"),
        "a backend outage must advertise Retry-After so the client backs off"
    );
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("fault body");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("ErrorServerBusy"),
        "the fault must be a retryable EWS code, got: {text}"
    );
    assert!(
        text.contains("<faultcode>s:Server</faultcode>"),
        "a backend outage is server-side and must not be an s:Client fault, got: {text}"
    );
}

/// A wrong password still yields 401, distinct from a backend outage.
#[tokio::test]
async fn handle_wrong_password_is_401() {
    // Point the JMAP backend at a stub that rejects with 401.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/session",
        axum::routing::get(|| async { (StatusCode::UNAUTHORIZED, "nope").into_response() }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut cfg = crate::config::Config {
        jmap_base: format!("http://127.0.0.1:{port}"),
        caldav_base: String::new(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    cfg.auth_cache_negative_ttl_secs = 0;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

    let mut headers = HeaderMap::new();
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode("user@example.com:pw");
    headers.insert(
        axum::http::header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Basic {encoded}")).unwrap(),
    );
    headers.insert(
        "x-forwarded-proto",
        axum::http::HeaderValue::from_static("https"),
    );
    let body = r#"<?xml version="1.0" encoding="utf-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><GetFolder xmlns="http://schemas.microsoft.com/exchange/services/2006/messages"><FolderShape/></GetFolder></soap:Body></soap:Envelope>"#.to_string();
    let resp = handle(State(state), headers, body).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

/// §13: EWS ResolveNames must NOT expand distribution lists. A DL address
/// resolves as-is if it matches a contact; its members are never inlined.
#[tokio::test]
async fn resolve_names_does_not_expand_distribution_lists() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        caldav_base: String::new(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let mut state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    // Wire a NullDirectory so the directory lookup returns no matches at
    // all — any DL expansion would inject extra Resolution entries that
    // the test can detect.
    Arc::get_mut(&mut state).unwrap().directory = Some(
        Arc::new(crate::directory::NullDirectory) as Arc<dyn crate::directory::DirectoryLookup>
    );

    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    // Query for a DL address — call handle_resolve_names directly (not via
    // `handle`) so auth verification does not block the test.
    let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:ResolveNames xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                    xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:UnresolvedEntry>dl@example.com</m:UnresolvedEntry>
      <m:SearchScope>ActiveDirectory</m:SearchScope>
    </m:ResolveNames>
  </soap:Body>
</soap:Envelope>"#
        .to_string();
    let resp = handle_resolve_names(&state, &auth, &body).await;
    let text = response_body(resp).await;
    // The resolution set must be empty (no matches, no DL expansion).
    assert!(
        text.contains("<m:ResolutionSet TotalItemsInView=\"0\""),
        "ResolveNames must not expand DLs, got: {text}"
    );
    assert!(
        !text.contains("dl-member"),
        "No DL member entries may appear, got: {text}"
    );
}

/// §13: EWS ResolveNames returns only matching contacts, never DL members.
#[tokio::test]
async fn resolve_names_returns_contacts_only_no_dl_expansion() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        caldav_base: String::new(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let mut state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

    // A directory whose search returns one contact whose address happens
    // to also be a DL address — ResolveNames must return only that contact,
    // never expand its (nonexistent) members.
    struct OneContactDir;
    impl crate::directory::DirectoryLookup for OneContactDir {
        fn search_blocking(
            &self,
            _query: &str,
            _limit: Option<usize>,
        ) -> Result<crate::directory::SearchResult, crate::directory::DirectoryError> {
            Ok(crate::directory::SearchResult {
                contacts: vec![crate::directory::Contact {
                    display_name: "DL List".to_string(),
                    email: "dl@example.com".to_string(),
                    title: None,
                    office: None,
                    phone: None,
                    department: None,
                    company: None,
                    last_modified: None,
                }],
                distribution_lists: Vec::new(),
                is_truncated: false,
                total_estimate: 1,
            })
        }
        fn resolve_email_blocking(
            &self,
            _email: &str,
        ) -> Result<Option<crate::directory::Contact>, crate::directory::DirectoryError> {
            Ok(None)
        }
        fn expand_dl_blocking(
            &self,
            _email: &str,
        ) -> Result<Vec<crate::directory::Contact>, crate::directory::DirectoryError> {
            // This MUST NOT be called by ResolveNames. If it is, the test
            // will still pass on content (we assert no extra entries), but
            // the directory is set up to return members so we can detect
            // the failure.
            Ok(vec![crate::directory::Contact {
                display_name: "Member One".to_string(),
                email: "member-one@example.com".to_string(),
                title: None,
                office: None,
                phone: None,
                department: None,
                company: None,
                last_modified: None,
            }])
        }
        fn is_available(&self) -> bool {
            true
        }
    }
    Arc::get_mut(&mut state).unwrap().directory =
        Some(Arc::new(OneContactDir) as Arc<dyn crate::directory::DirectoryLookup>);

    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:ResolveNames xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                    xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:UnresolvedEntry>dl@example.com</m:UnresolvedEntry>
      <m:SearchScope>ActiveDirectory</m:SearchScope>
    </m:ResolveNames>
  </soap:Body>
</soap:Envelope>"#
        .to_string();
    let resp = handle_resolve_names(&state, &auth, &body).await;
    let text = response_body(resp).await;
    // Exactly one Resolution (the contact itself), no DL member expansion.
    assert!(
        text.contains("<m:ResolutionSet TotalItemsInView=\"1\""),
        "ResolveNames must return exactly one contact, got: {text}"
    );
    assert!(
        text.contains("dl@example.com"),
        "The DL address itself must appear as a mailbox, got: {text}"
    );
    assert!(
        !text.contains("member-one@example.com"),
        "DL members must not be expanded into Resolutions, got: {text}"
    );
}

/// §13: EWS ResolveNames returns a distribution list itself as a single,
/// non-expanding resolution when no contact matches. `ExpandDL` is the
/// separate operation for retrieving members.
#[tokio::test]
async fn resolve_names_returns_distribution_list_as_single_resolution() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        caldav_base: String::new(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let mut state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

    // A directory whose search returns NO contacts but whose
    // `resolve_distribution_list_blocking` returns the DL itself —
    // ResolveNames must return exactly one Resolution for the DL with
    // `MailboxType=DistributionList` and no member expansion.
    struct DlOnlyDir;
    impl crate::directory::DirectoryLookup for DlOnlyDir {
        fn search_blocking(
            &self,
            _query: &str,
            _limit: Option<usize>,
        ) -> Result<crate::directory::SearchResult, crate::directory::DirectoryError> {
            Ok(crate::directory::SearchResult {
                contacts: Vec::new(),
                distribution_lists: Vec::new(),
                is_truncated: false,
                total_estimate: 0,
            })
        }
        fn resolve_email_blocking(
            &self,
            _email: &str,
        ) -> Result<Option<crate::directory::Contact>, crate::directory::DirectoryError> {
            Ok(None)
        }
        fn resolve_distribution_list_blocking(
            &self,
            email: &str,
        ) -> Result<Option<crate::directory::Contact>, crate::directory::DirectoryError> {
            if email == "dl@example.com" {
                Ok(Some(crate::directory::Contact {
                    display_name: "DL List".to_string(),
                    email: "dl@example.com".to_string(),
                    title: None,
                    office: None,
                    phone: None,
                    department: None,
                    company: None,
                    last_modified: None,
                }))
            } else {
                Ok(None)
            }
        }
        fn expand_dl_blocking(
            &self,
            _email: &str,
        ) -> Result<Vec<crate::directory::Contact>, crate::directory::DirectoryError> {
            // This MUST NOT be called by ResolveNames. If it were, members
            // would be injected as extra Resolutions.
            Ok(vec![crate::directory::Contact {
                display_name: "Member One".to_string(),
                email: "member-one@example.com".to_string(),
                title: None,
                office: None,
                phone: None,
                department: None,
                company: None,
                last_modified: None,
            }])
        }
        fn is_available(&self) -> bool {
            true
        }
    }
    Arc::get_mut(&mut state).unwrap().directory =
        Some(Arc::new(DlOnlyDir) as Arc<dyn crate::directory::DirectoryLookup>);

    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:ResolveNames xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                    xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:UnresolvedEntry>dl@example.com</m:UnresolvedEntry>
      <m:SearchScope>ActiveDirectory</m:SearchScope>
    </m:ResolveNames>
  </soap:Body>
</soap:Envelope>"#
        .to_string();
    let resp = handle_resolve_names(&state, &auth, &body).await;
    let text = response_body(resp).await;
    // Exactly one Resolution — the DL itself.
    assert!(
        text.contains("<m:ResolutionSet TotalItemsInView=\"1\""),
        "ResolveNames must return exactly one DL resolution, got: {text}"
    );
    assert!(
        text.contains("dl@example.com"),
        "The DL address must appear as a mailbox, got: {text}"
    );
    assert!(
        text.contains("<t:MailboxType>DistributionList</t:MailboxType>"),
        "The DL must be typed DistributionList, got: {text}"
    );
    assert!(
        !text.contains("member-one@example.com"),
        "DL members must not be expanded into Resolutions, got: {text}"
    );
}

// ---- AUDIT3.MD #3: EWS contact surface over JMAP Contacts ---------------

/// Drive `handle_find_item` for the Contacts folder against the JMAP
/// Contacts stub, then feed the returned ItemId into `handle_get_item`.
#[tokio::test]
async fn find_and_get_contacts_via_jmap() {
    let (base, _store) = crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
        crate::contacts::contact_test_support::seed_card(),
    ])
    .await;
    let state = crate::contacts::contact_test_support::state_for(&base).await;
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    let find_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:FindItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ParentFolderIds>
        <t:DistinguishedFolderId Id="contacts"/>
      </m:ParentFolderIds>
    </m:FindItem>
  </soap:Body>
</soap:Envelope>"#
        .to_string();
    let find_text = response_body(handle_find_item(&state, &auth, &find_body).await).await;
    assert!(
        find_text.contains("<t:DisplayName>Jane Doe</t:DisplayName>"),
        "FindItem must surface the JMAP contact, got: {find_text}"
    );
    let item_id = find_text
        .split("<t:ItemId Id=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("FindItem returned a contact ItemId")
        .to_string();
    assert!(
        item_id.starts_with("contact-"),
        "contact ItemId must carry the contact- prefix, got {item_id}"
    );

    // The contact must now resolve through the GetItem dispatch — a contact
    // id is absent from the calendar map, so a misordered handler would
    // misroute this to JMAP email and fail.
    let get_body = format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:GetItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
               xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:GetItem>
  </soap:Body>
</soap:Envelope>"#
    );
    let get_text = response_body(handle_get_item(&state, &auth, &get_body).await).await;
    assert!(
        get_text.contains("<t:Contact>") && get_text.contains("Jane Doe"),
        "GetItem must return the contact, got: {get_text}"
    );
    assert!(
        get_text.contains("jane@example.com"),
        "GetItem must return the contact email, got: {get_text}"
    );
}

/// A full contact lifecycle through the real EWS dispatch handlers:
/// CreateItem → GetItem → UpdateItem → DeleteItem.
#[tokio::test]
async fn contact_lifecycle_via_jmap_ews_handlers() {
    let (base, _store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(Vec::new()).await;
    let state = crate::contacts::contact_test_support::state_for(&base).await;
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    let create_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:SavedItemFolderId><t:DistinguishedFolderId Id="contacts"/></m:SavedItemFolderId>
      <m:Items>
        <t:Contact>
          <t:DisplayName>John Smith</t:DisplayName>
          <t:EmailAddresses><t:Entry Key="EmailAddress1">john@example.com</t:Entry></t:EmailAddresses>
        </t:Contact>
      </m:Items>
    </m:CreateItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
    let create_text = response_body(handle_create_item(&state, &auth, &create_body).await).await;
    let item_id = create_text
        .split("<t:ItemId Id=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap_or_else(|| panic!("CreateItem returned no ItemId, got: {create_text}"))
        .to_string();
    assert!(
        item_id.starts_with("contact-"),
        "created contact must get a contact- ServerId, got {item_id}"
    );

    // The row must be mapped to a JMAP href so subsequent ops target JMAP.
    let row = state
        .storage
        .get_contact("user@example.com", &item_id)
        .await
        .expect("db")
        .expect("contact row");
    assert!(
        row.carddav_href.starts_with("jmap://contacts/"),
        "contact must be mapped to the JMAP backend, got {}",
        row.carddav_href
    );

    // Update via the real dispatch: a changed DisplayName must round-trip.
    let update_body = format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemChanges>
        <t:ItemChange>
          <t:ItemId Id="{item_id}"/>
          <t:Updates>
            <t:SetItemField>
              <t:Contact><t:DisplayName>Johnny Smith</t:DisplayName></t:Contact>
            </t:SetItemField>
          </t:Updates>
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#
    );
    let update_text = response_body(handle_update_item(&state, &auth, &update_body).await).await;
    assert!(
        !update_text.contains("ResponseClass=\"Error\""),
        "UpdateItem must succeed, got: {update_text}"
    );

    let get_body = format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:GetItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
               xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:GetItem>
  </soap:Body>
</soap:Envelope>"#
    );
    let get_text = response_body(handle_get_item(&state, &auth, &get_body).await).await;
    assert!(
        get_text.contains("Johnny Smith"),
        "UpdateItem change must be readable, got: {get_text}"
    );

    // Delete via the real dispatch.
    let delete_body = format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:DeleteItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:DeleteItem>
  </soap:Body>
</soap:Envelope>"#
    );
    let delete_text = response_body(handle_delete_item(&state, &auth, &delete_body).await).await;
    assert!(
        !delete_text.contains("ResponseClass=\"Error\""),
        "DeleteItem must succeed, got: {delete_text}"
    );
    assert!(
        state
            .storage
            .get_contact("user@example.com", &item_id)
            .await
            .expect("db")
            .is_none(),
        "the contact mapping row must be removed"
    );
}

/// A CreateItem response's ChangeKey must equal the ChangeKey FindItem and
/// GetItem report for the same unchanged contact, and the created ServerId
/// must survive re-listing (href-derived, not a create-time uuid).
#[tokio::test]
async fn create_contact_change_key_matches_read_paths() {
    let (base, _store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(Vec::new()).await;
    let state = crate::contacts::contact_test_support::state_for(&base).await;
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    let create_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:CreateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:SavedItemFolderId><t:DistinguishedFolderId Id="contacts"/></m:SavedItemFolderId>
      <m:Items>
        <t:Contact>
          <t:DisplayName>Pat Doe</t:DisplayName>
          <t:EmailAddresses><t:Entry Key="EmailAddress1">pat@example.com</t:Entry></t:EmailAddresses>
        </t:Contact>
      </m:Items>
    </m:CreateItem>
  </soap:Body>
</soap:Envelope>"#
            .to_string();
    let create_text = response_body(handle_create_item(&state, &auth, &create_body).await).await;
    let item_id = create_text
        .split("<t:ItemId Id=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("CreateItem ItemId")
        .to_string();
    let create_key = create_text
        .split("ChangeKey=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("CreateItem ChangeKey")
        .to_string();

    // FindItem over the same folder must report the same id + change key.
    let find_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:FindItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ParentFolderIds>
        <t:DistinguishedFolderId Id="contacts"/>
      </m:ParentFolderIds>
    </m:FindItem>
  </soap:Body>
</soap:Envelope>"#
        .to_string();
    let find_text = response_body(handle_find_item(&state, &auth, &find_body).await).await;
    assert!(
        find_text.contains(&format!("<t:ItemId Id=\"{item_id}\"")),
        "FindItem must re-list the created id {item_id}, got: {find_text}"
    );
    let find_key = find_text
        .split("<t:ItemId Id=\"")
        .nth(1)
        .and_then(|s| s.split("ChangeKey=\"").nth(1))
        .and_then(|s| s.split('"').next())
        .expect("FindItem ChangeKey")
        .to_string();
    assert_eq!(
        create_key, find_key,
        "CreateItem ChangeKey must match FindItem for an unchanged contact"
    );

    // GetItem must agree too.
    let get_body = format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:GetItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
               xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ItemIds><t:ItemId Id="{item_id}"/></m:ItemIds>
    </m:GetItem>
  </soap:Body>
</soap:Envelope>"#
    );
    let get_text = response_body(handle_get_item(&state, &auth, &get_body).await).await;
    let get_key = get_text
        .split("ChangeKey=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("GetItem ChangeKey")
        .to_string();
    assert_eq!(
        create_key, get_key,
        "CreateItem ChangeKey must match GetItem for an unchanged contact"
    );
}

/// When JMAP Contacts is preferred and advertised but unreachable, the
/// contacts read paths must fail retryably rather than fall back to
/// CardDAV (which would change the client-visible contact identity).
#[tokio::test]
async fn contacts_find_item_fails_retryably_on_jmap_outage() {
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        prefer_jmap_contacts: true,
        ..Default::default()
    };
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema");
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    let find_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:FindItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ParentFolderIds>
        <t:DistinguishedFolderId Id="contacts"/>
      </m:ParentFolderIds>
    </m:FindItem>
  </soap:Body>
</soap:Envelope>"#
        .to_string();
    let find_text = response_body(handle_find_item(&state, &auth, &find_body).await).await;
    assert!(
        find_text.contains("ErrorServerBusy"),
        "a JMAP outage must be a retryable error, got: {find_text}"
    );
}

/// A GetItem whose JMAP backend is unreachable must fail retryably, not as
/// `ErrorItemNotFound`: a false "gone" makes the client drop a message that
/// still exists on the server.
#[tokio::test]
async fn get_item_backend_outage_is_server_busy_not_item_not_found() {
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema");
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:GetItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
               xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemShape><t:BaseShape>Default</t:BaseShape></m:ItemShape>
      <m:ItemIds><t:ItemId Id="em-does-not-matter"/></m:ItemIds>
    </m:GetItem>
  </soap:Body>
</soap:Envelope>"#;
    let text = response_body(handle_get_item(&state, &auth, body).await).await;
    assert!(
        text.contains("ErrorServerBusy"),
        "a JMAP outage must be retryable, got: {text}"
    );
    assert!(
        !text.contains("ErrorItemNotFound"),
        "a backend outage must not masquerade as a missing item, got: {text}"
    );
}

// ---- AUDIT3.MD #3: EWS contacts SyncFolderItems -------------------------

fn sync_contacts_request(sync_state: Option<&str>) -> String {
    let state_xml = match sync_state {
        Some(s) => format!("<m:SyncState>{s}</m:SyncState>"),
        None => String::new(),
    };
    format!(
        r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:SyncFolderItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                       xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:SyncFolderId><t:DistinguishedFolderId Id="contacts"/></m:SyncFolderId>
      {state_xml}
      <m:MaxChangesReturned>512</m:MaxChangesReturned>
    </m:SyncFolderItems>
  </soap:Body>
</soap:Envelope>"#
    )
}

fn extract_contact_sync_state(text: &str) -> String {
    text.split("<m:SyncState>")
        .nth(1)
        .and_then(|s| s.split("</m:SyncState>").next())
        .expect("SyncState present")
        .to_string()
}

/// The Contacts folder must be served by the contact backend, not fall
/// through to the calendar path, and a re-sync of an unchanged set must
/// report no changes.
#[tokio::test]
async fn sync_contacts_folder_primes_then_reports_delta() {
    let (base, store) = crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
        crate::contacts::contact_test_support::seed_card(),
    ])
    .await;
    let state = crate::contacts::contact_test_support::state_for(&base).await;
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    // Prime: one contact, delivered as Create.
    let prime =
        response_body(handle_sync_folder_items(&state, &auth, &sync_contacts_request(None)).await)
            .await;
    assert!(
        prime.contains("<t:Create>") && prime.contains("Jane Doe"),
        "prime must Create the contact, got: {prime}"
    );
    assert!(
        !prime.contains("<t:CalendarItem>") && !prime.contains("<t:Update>"),
        "a contacts sync must not emit calendar items, got: {prime}"
    );
    assert!(prime.contains("<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"));
    let state_token = extract_contact_sync_state(&prime);

    // Re-sync the unchanged set: no changes.
    let resync = response_body(
        handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token))).await,
    )
    .await;
    assert!(
        !resync.contains("<t:Create>")
            && !resync.contains("<t:Update>")
            && !resync.contains("<t:Delete>"),
        "an unchanged contact set must yield no changes, got: {resync}"
    );
    assert!(resync.contains("<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"));

    // Add a second contact: only the new one is delivered.
    store.lock().unwrap().insert(
        "c2".to_string(),
        serde_json::json!({
            "id": "c2",
            "uid": "uid-2",
            "name": { "@type": "Name", "full": "John Smith" },
            "emails": { "e1": { "address": "john@example.com" } }
        }),
    );
    let delta = response_body(
        handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token))).await,
    )
    .await;
    assert!(
        delta.contains("<t:Create>") && delta.contains("John Smith"),
        "the added contact must be Created, got: {delta}"
    );
    assert!(
        !delta.contains("Jane Doe"),
        "an unchanged contact must not be re-sent, got: {delta}"
    );
    let state_token = extract_contact_sync_state(&delta);

    // Remove the first contact: it is delivered as Delete.
    store.lock().unwrap().remove("c1");
    let deleted = response_body(
        handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token))).await,
    )
    .await;
    assert!(
        deleted.contains("<t:Delete>") && !deleted.contains("Jane Doe"),
        "the removed contact must be Deleted, got: {deleted}"
    );
    assert!(
        !deleted.contains("John Smith"),
        "the unchanged contact must not be re-sent, got: {deleted}"
    );
}

/// A contact edit changes its ChangeKey, so a re-sync delivers an Update
/// for the changed contact only.
#[tokio::test]
async fn sync_contacts_folder_detects_edit() {
    let (base, store) = crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
        crate::contacts::contact_test_support::seed_card(),
    ])
    .await;
    let state = crate::contacts::contact_test_support::state_for(&base).await;
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    let prime =
        response_body(handle_sync_folder_items(&state, &auth, &sync_contacts_request(None)).await)
            .await;
    let state_token = extract_contact_sync_state(&prime);

    // Edit the contact's full name in the backend store.
    {
        let mut guard = store.lock().unwrap();
        let card = guard.get_mut("c1").unwrap();
        card["name"] = serde_json::json!({ "@type": "Name", "full": "Jane R. Doe" });
    }
    let delta = response_body(
        handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&state_token))).await,
    )
    .await;
    assert!(
        delta.contains("<t:Update>") && delta.contains("Jane R. Doe"),
        "the edited contact must be Updated, got: {delta}"
    );
}

/// The contacts SyncState round-trips through encode/decode and a foreign
/// cursor is treated as a fresh prime rather than an error.
#[test]
fn contact_sync_state_roundtrips_and_rejects_foreign() {
    let entries = vec![
        ("contact-a".to_string(), "ck-1".to_string()),
        ("contact-b".to_string(), "ck-2".to_string()),
    ];
    let encoded = encode_contact_sync_state(&entries);
    let decoded = decode_contact_sync_state(&encoded).expect("decodes");
    assert_eq!(decoded.len(), 2);
    assert!(decoded.contains(&("contact-a".to_string(), "ck-1".to_string())));
    assert!(decoded.contains(&("contact-b".to_string(), "ck-2".to_string())));

    // A calendar/email cursor or garbage is not a contact cursor.
    assert!(decode_contact_sync_state("not-base64!!!").is_none());
    let calendar = encode_sync_state_cursor(5, 5);
    assert!(decode_contact_sync_state(&calendar).is_none());
}

/// A contact delete must not be misrouted to JMAP email: the delete
/// dispatch computes `is_email` from a missing calendar row, so the contact
/// check has to run first.
#[tokio::test]
async fn contact_delete_is_not_misrouted_to_email() {
    let (base, _store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(Vec::new()).await;
    let state = crate::contacts::contact_test_support::state_for(&base).await;
    state
        .storage
        .upsert_contact(
            "user@example.com",
            "jmap://contacts/c9",
            "contact-deadbeef",
            Some("e"),
            Some("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Zed\r\nEND:VCARD\r\n"),
        )
        .await
        .expect("seed contact");

    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let delete_body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:DeleteItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
      <m:ItemIds><t:ItemId Id="contact-deadbeef"/></m:ItemIds>
    </m:DeleteItem>
  </soap:Body>
</soap:Envelope>"#
        .to_string();
    let text = response_body(handle_delete_item(&state, &auth, &delete_body).await).await;
    assert!(
        !text.contains("ErrorItemNotFound") && !text.contains("ResponseClass=\"Error\""),
        "a contact delete must be handled by the contact path, got: {text}"
    );
    assert!(
        state
            .storage
            .get_contact("user@example.com", "contact-deadbeef")
            .await
            .expect("db")
            .is_none()
    );
}

/// A transient `Email/get` failure while rendering an EWS email delta
/// `Create` must FAIL CLOSED: storing the advanced `SyncState` would make
/// `Email/queryChanges` never offer the id again, so the message would be
/// lost forever. A genuinely vanished id (`Ok(None)`) is still skipped.
#[tokio::test]
async fn sync_email_folder_items_fails_closed_on_transient_get_error() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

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

    async fn api(
        axum::Extension(_ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let calls = req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let has_get = calls
            .iter()
            .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/get"));
        if has_get {
            // Transient backend failure fetching the changed message.
            return axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("backend down"))
                .unwrap();
        }
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId":"a",
                    "oldQueryState":"S0",
                    "newQueryState":"S1",
                    "added":[{"id":"m2","index":0}],
                    "removed":[],
                }),
                _ => json!({"accountId":"a"}),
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
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    // A persisted delta state: the request is a follow-up, not a prime.
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let text = response_body(resp).await;
    assert!(
        text.contains("ErrorInternalServerError"),
        "a transient Email/get failure must fail the delta closed: {text}"
    );
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap()
            .as_deref(),
        Some("S0"),
        "the stored SyncState must be untouched so the id is re-offered"
    );
}

/// A fresh EWS email prime must SEED the flag baseline for every message it
/// delivers as a `<t:Create>`: a message that arrived during pagination is
/// absent from the baseline captured at the start of the prime, and the
/// bounded rotating scan records a first observation WITHOUT a change, so a
/// flag edit made before the scan reaches the message would be silently
/// dropped. The delivered keywords must therefore be recorded.
#[tokio::test]
async fn sync_email_folder_items_prime_seeds_keyword_baseline() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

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
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                }
                "Email/get" => {
                    // The baseline CAPTURE requests only `["keywords"]` and
                    // sees a STALE flag set; the prime's delivery fetch
                    // requests the full property set and sees the CURRENT
                    // set. Only the delivered-message seed can make the
                    // final baseline match the current set.
                    let only_keywords = args
                        .get("properties")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len() == 1 && a[0].as_str() == Some("keywords"))
                        .unwrap_or(false);
                    if only_keywords {
                        json!({"accountId":"a","state":"D0","list":[
                            {"id":"m1","keywords":{"$seen":true}}
                        ]})
                    } else {
                        json!({"accountId":"a","state":"D0","list":[
                            {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{"$seen":true,"$flagged":true},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"}
                        ]})
                    }
                }
                _ => json!({"accountId":"a"}),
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
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);

    // A fresh prime: no SyncState element.
    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let text = response_body(resp).await;
    assert!(
        text.contains("<t:Create>"),
        "the prime must deliver the message as a Create: {text}"
    );

    let seeded = state
        .storage
        .get_email_keyword(owner, &folder_id, "m1")
        .await
        .unwrap();
    let mut expected = vec!["$flagged".to_string(), "$seen".to_string()];
    expected.sort();
    assert_eq!(
        seeded,
        Some(expected),
        "the delivered Create's keywords must be seeded into the flag baseline"
    );
}

/// A page the router's response ceiling would refuse must NOT be committed or
/// cached: the handler builds the response, measures it, and answers a
/// retryable `ErrorServerBusy` with the sync state untouched. A retry with a
/// smaller `MaxChangesReturned` then recomputes a fitting page — the old order
/// committed the state and cached the oversized page, so reducing
/// `MaxChangesReturned` could never make progress and a later prime would
/// resume from an undelivered state.
#[tokio::test]
async fn sync_email_folder_items_refuses_an_oversized_page_without_committing_state() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        n: usize,
        subject: String,
        // The page the most recent `Email/query` returned; `Email/get` reaches
        // its ids by BACK-REFERENCE (`#ids`), so the stub must remember them.
        last_page: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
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

    async fn api(
        axum::Extension(ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let all_ids: Vec<String> = (0..ctl.n).map(|i| format!("m{i}")).collect();
        let mut responses = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => {
                    let added: Vec<Value> = all_ids
                        .iter()
                        .enumerate()
                        .map(|(i, id)| json!({"id": id, "index": i}))
                        .collect();
                    json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": added,
                        "removed": [],
                        "updated": [],
                    })
                }
                "Email/query" => {
                    let position =
                        args.get("position").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map_or(ctl.n, |l| l as usize);
                    let page: Vec<String> =
                        all_ids.iter().skip(position).take(limit).cloned().collect();
                    *ctl.last_page.lock().unwrap() = page.clone();
                    json!({"accountId":"a","queryState":"QS0","ids":page,"total":ctl.n,"position":position})
                }
                "Email/get" => {
                    // `Email/get` reaches the query's ids by BACK-REFERENCE
                    // (`#ids`), not an explicit `ids` array; fall back to the
                    // page the preceding `Email/query` stored.
                    let requested = args
                        .get("ids")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_else(|| {
                            ctl.last_page
                                .lock()
                                .unwrap()
                                .iter()
                                .cloned()
                                .map(Value::String)
                                .collect()
                        });
                    let only_keywords = args
                        .get("properties")
                        .and_then(Value::as_array)
                        .map(|a| a.len() == 1 && a[0].as_str() == Some("keywords"))
                        .unwrap_or(false);
                    let list: Vec<Value> = requested
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|id| {
                            if only_keywords {
                                json!({"id": id, "keywords": {"$seen": true}})
                            } else {
                                json!({"id": id, "mailboxIds": {"mbx-inbox": true}, "keywords": {"$seen": true}, "subject": ctl.subject, "receivedAt": "2026-01-01T00:00:00Z"})
                            }
                        })
                        .collect();
                    json!({"accountId":"a","state":"D0","list":list})
                }
                _ => json!({"accountId":"a"}),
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
    let ctl = Ctl {
        base: base.clone(),
        n: 20,
        subject: "s".repeat(400),
        last_page: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        max_response_bytes: 4096,
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    // Seed the delta state the request echoes, so this exercises the DELTA path
    // (the one that commits delivery state and caches the page) rather than the
    // prime path.
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");

    let big = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), big).await;
    let status = resp.status();
    let text = response_body(resp).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "an over-ceiling delta page must be a retryable error, not a 500 from the router; body: {text}"
    );
    assert!(text.contains("ErrorServerBusy"), "{text}");
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap()
            .as_deref(),
        Some("S0"),
        "a refused delta page must NOT advance the sync state (the old order committed it and \
         cached the oversized page, so a retry could never make progress and a later prime would \
         resume from an undelivered state)"
    );
}

/// A message that leaves the mailbox between `Email/query` and `Email/get`
/// is a GHOST: it sits inside the prime's query state, so no later delta
/// ever reports its departure and the client would keep an item it cannot
/// open or change. The prime delivers only messages the mailbox still
/// holds.
#[tokio::test]
async fn sync_email_folder_items_prime_skips_message_that_left_the_mailbox() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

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
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/query" => json!({
                    "accountId":"a","queryState":"QS0","ids":["m1","m2"],"total":2,"position":0
                }),
                "Email/get" => {
                    // The capture only asks for keywords (no membership);
                    // the delivery fetch reports current membership, where
                    // `m2` has already moved to another mailbox.
                    let only_keywords = args
                        .get("properties")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len() == 1 && a[0].as_str() == Some("keywords"))
                        .unwrap_or(false);
                    if only_keywords {
                        json!({"accountId":"a","state":"D0","list":[
                            {"id":"m1","keywords":{}},
                            {"id":"m2","keywords":{}}
                        ]})
                    } else {
                        json!({"accountId":"a","state":"D0","list":[
                            {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"kept","receivedAt":"2026-01-01T00:00:00Z"},
                            {"id":"m2","mailboxIds":{"mbx-other":true},"keywords":{},"subject":"ghost","receivedAt":"2026-01-02T00:00:00Z"}
                        ]})
                    }
                }
                _ => json!({"accountId":"a"}),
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
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert!(
        text.contains("kept") && !text.contains("ghost"),
        "only messages still in the mailbox may be delivered: {text}"
    );
    // The ghost must not enter the delivered-membership ledger either, or a
    // later re-arrival of the same id would be classified as a held Update.
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    assert!(
        !state
            .storage
            .has_email_delivered_membership(owner, &folder_id, "m2")
            .await
            .unwrap(),
        "a skipped ghost must not be recorded as delivered"
    );
}

/// An EWS email delta must surface a flag (`keywords`) change that
/// `Email/queryChanges` cannot report — it tracks only query-set membership
/// — by diffing the live mailbox against the stored keyword baseline, the
/// same recovery the EAS `Sync` delta uses. Without this, a flag edit made
/// by another client on the same mailbox would never reach an EWS client.
#[tokio::test]
async fn sync_email_folder_items_reports_keyword_change_from_baseline() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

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

    async fn api(
        axum::Extension(_ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
            let email = json!({
                "id": "m1",
                "blobId": "b1",
                "threadId": "t1",
                "mailboxIds": {"mbx-inbox": true},
                "keywords": {"$seen": true},
                "subject": "hello",
                "from": [{"name": "S", "email": "s@example.com"}],
                "to": [{"name": "R", "email": "r@example.com"}],
                "receivedAt": "2026-11-10T12:00:00Z",
                "sentAt": "2026-11-10T12:00:00Z",
                "size": 10,
                "preview": "hi",
                "hasAttachment": false
            });
            let result = match name {
                // The membership feed is QUIET: the flag edit did not
                // change the query set.
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [],
                    "removed": [],
                }),
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": ["m1"],
                    "total": 1,
                    "position": 0,
                }),
                "Email/get" => json!({
                    "accountId": "a",
                    "state": "S1",
                    "list": [email],
                }),
                _ => json!({"accountId": "a"}),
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
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");
    // Baseline: m1 was UNREAD. The live mailbox now reports `$seen`, so the
    // delta must emit an Update even though the query feed is silent.
    state
        .storage
        .upsert_email_keyword(owner, &folder_id, "m1", &[])
        .await
        .expect("seed baseline");

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let text = response_body(resp).await;
    assert!(
        text.contains("<t:Update>"),
        "a flag change invisible to Email/queryChanges must render an Update: {text}"
    );
    assert!(
        !text.contains("<t:Create>"),
        "the message did not enter the mailbox, so it must not be a Create: {text}"
    );
    // The baseline advanced to the observed keywords.
    let baseline = state
        .storage
        .get_email_keyword(owner, &folder_id, "m1")
        .await
        .unwrap()
        .expect("baseline persisted after a delivered change");
    assert!(
        baseline.contains(&"$seen".to_string()),
        "baseline must record the new keyword set: {baseline:?}"
    );
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap()
            .as_deref(),
        Some("S1"),
        "the delivered delta must advance the stored SyncState"
    );
}

/// Spawn a JMAP stub for the EWS email delta with a QUIET membership feed
/// (`Email/queryChanges` reports no added/removed) but `count` messages whose
/// live `$seen` keyword differs from an empty baseline. The caller seeds the
/// baselines.
async fn spawn_flag_delta_stub(count: usize) -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        count: usize,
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

    async fn api(
        axum::Extension(ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        let ids: Vec<String> = (0..ctl.count).map(|i| format!("m{i}")).collect();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [],
                    "removed": [],
                }),
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": ids,
                    "total": ids.len(),
                    "position": 0,
                }),
                "Email/get" => {
                    let list: Vec<Value> = ids
                        .iter()
                        .map(|id| {
                            json!({
                                "id": id,
                                "blobId": "b1",
                                "threadId": "t1",
                                "mailboxIds": {"mbx-inbox": true},
                                "keywords": {"$seen": true},
                                "subject": "hello",
                                "from": [{"name": "S", "email": "s@example.com"}],
                                "to": [{"name": "R", "email": "r@example.com"}],
                                "receivedAt": "2026-11-10T12:00:00Z",
                                "sentAt": "2026-11-10T12:00:00Z",
                                "size": 10,
                                "preview": "hi",
                                "hasAttachment": false
                            })
                        })
                        .collect();
                    json!({"accountId": "a", "state": "S1", "list": list})
                }
                _ => json!({"accountId": "a"}),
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
    let ctl = Ctl {
        base: base.clone(),
        count,
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

async fn flag_delta_state(
    base: String,
    count: usize,
) -> (
    std::sync::Arc<crate::models::AppState>,
    &'static str,
    String,
) {
    use std::sync::Arc as StdArc;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");
    for i in 0..count {
        state
            .storage
            .upsert_email_keyword(owner, &folder_id, &format!("m{i}"), &[])
            .await
            .expect("seed baseline");
    }
    (state, owner, folder_id)
}

/// An id in BOTH `Email/queryChanges` `added` and `removed` is ambiguous.
/// When the folder has NEVER delivered it (no flag baseline row), it is a
/// NEW arrival (its `inMailbox` membership flipped), so it must be rendered
/// as exactly one `<t:Create>` — never a `<t:Delete>` (which would tell the
/// client to drop a message it just received) and never a silent skip.
#[tokio::test]
async fn sync_email_folder_items_overlap_new_arrival_is_created_not_deleted() {
    let base = spawn_overlap_delta_stub().await;
    let (state, owner, folder_id) = overlap_delta_state(base, /*held=*/ false).await;
    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert_eq!(
        text.matches("<t:Create>").count(),
        1,
        "a new arrival present in both lists must be Created: {text}"
    );
    assert_eq!(
        text.matches("<t:Delete>").count(),
        0,
        "a new arrival must never be Deleted: {text}"
    );
    assert_eq!(
        text.matches("<t:Update>").count(),
        0,
        "a new arrival must not be rendered as an Update: {text}"
    );
    let _ = (owner, folder_id);
}

/// The held-in-folder case of the same overlap: the folder HAS delivered the
/// id (a flag baseline row exists), so the membership flip is a re-sort of a
/// message the client already holds — an in-place `<t:Update>`, never a
/// `<t:Create>` (which would duplicate it) or a `<t:Delete>`.
#[tokio::test]
async fn sync_email_folder_items_overlap_held_reorder_is_updated() {
    let base = spawn_overlap_delta_stub().await;
    let (state, _owner, _folder_id) = overlap_delta_state(base, /*held=*/ true).await;
    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert_eq!(
        text.matches("<t:Update>").count(),
        1,
        "a held reorder must be Updated in place: {text}"
    );
    assert_eq!(
        text.matches("<t:Create>").count(),
        0,
        "a held reorder must not be re-Created: {text}"
    );
    assert_eq!(
        text.matches("<t:Delete>").count(),
        0,
        "a held reorder must not be Deleted: {text}"
    );
}

/// A stub whose `Email/queryChanges` reports a single id `m1` as BOTH added
/// and removed (the RFC 8620 §5.6 shape for a mutable-filter-property change)
/// and whose `Email/get` serves `m1`.
async fn spawn_overlap_delta_stub() -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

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

    async fn api(
        axum::Extension(_ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m1", "index": 0}],
                    "removed": ["m1"],
                }),
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": ["m1"],
                    "total": 1,
                    "position": 0,
                }),
                "Email/get" => json!({
                    "accountId": "a",
                    "state": "S1",
                    "list": [{
                        "id": "m1",
                        "blobId": "b1",
                        "threadId": "t1",
                        "mailboxIds": {"mbx-inbox": true},
                        "keywords": {"$seen": true},
                        "subject": "hello",
                        "from": [{"name": "S", "email": "s@example.com"}],
                        "to": [{"name": "R", "email": "r@example.com"}],
                        "receivedAt": "2026-11-10T12:00:00Z",
                        "sentAt": "2026-11-10T12:00:00Z",
                        "size": 10,
                        "preview": "hi",
                        "hasAttachment": false
                    }]
                }),
                _ => json!({"accountId": "a"}),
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
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// A stub whose `Email/queryChanges` reports a single id `m1` as REMOVED only
/// (a genuine departure from the mailbox) and whose `Email/query`/`Email/get`
/// serve an empty mailbox (the scan sees nothing).
async fn spawn_departure_delta_stub() -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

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

    async fn api(
        axum::Extension(_ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [],
                    "removed": ["m1"],
                }),
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": [],
                    "total": 0,
                    "position": 0,
                }),
                "Email/get" => json!({"accountId": "a", "state": "S1", "list": []}),
                _ => json!({"accountId": "a"}),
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
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// A departure delta (a pure `removed` id) must render `<t:Delete>` AND prune
/// the departed id's delivered-membership row in the same commit as the new
/// `SyncState` — a retained row would make a later re-arrival of that id look
/// like an in-place `Update` instead of the `Create` it is.
#[tokio::test]
async fn sync_email_folder_items_departure_prunes_delivered_membership() {
    let base = spawn_departure_delta_stub().await;
    // The folder previously delivered `m1` (a recorded membership row).
    let (state, owner, folder_id) = overlap_delta_state(base, /*held=*/ true).await;
    assert!(
        state
            .storage
            .has_email_delivered_membership(owner, &folder_id, "m1")
            .await
            .unwrap(),
        "precondition: the folder delivered m1"
    );

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert_eq!(
        text.matches("<t:Delete>").count(),
        1,
        "a departure must be rendered as a Delete: {text}"
    );
    assert!(
        !state
            .storage
            .has_email_delivered_membership(owner, &folder_id, "m1")
            .await
            .unwrap(),
        "a delivered Delete must prune the departed id's membership row: {text}"
    );
}

/// A FRESH prime (null SyncState) clears the folder's delivered-membership
/// ledger before re-recording its delivered set: a stale row from a prior
/// stream for an id no longer in the mailbox must not survive to make a later
/// re-arrival of that id look like an in-place `Update`.
#[tokio::test]
async fn sync_email_prime_clears_stale_delivered_membership() {
    let base = spawn_paged_email_stub(vec!["m0"]).await;
    let (state, owner, folder_id) = paged_email_state(base).await;
    // A stale row from a prior stream for an id the prime will NOT deliver.
    state
        .storage
        .record_email_delivered_membership(owner, &folder_id, "stale")
        .await
        .unwrap();

    let text = response_body(
        handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 10)).await,
    )
    .await;
    assert!(
        text.contains("m0"),
        "the prime must deliver the live message: {text}"
    );
    assert!(
        !state
            .storage
            .has_email_delivered_membership(owner, &folder_id, "stale")
            .await
            .unwrap(),
        "a fresh prime must clear the stale delivered-membership row"
    );
    assert!(
        state
            .storage
            .has_email_delivered_membership(owner, &folder_id, "m0")
            .await
            .unwrap(),
        "the prime must record its own delivered message"
    );
}

/// State for the overlap tests: a persisted `S0` delta state and, when
/// `held`, a flag baseline row for `m1` (the folder already delivered it).
async fn overlap_delta_state(
    base: String,
    held: bool,
) -> (
    std::sync::Arc<crate::models::AppState>,
    &'static str,
    String,
) {
    use std::sync::Arc as StdArc;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");
    if held {
        // "Held" is DELIVERED membership (the client received a Create for
        // this id), NOT a keyword-baseline row: the baseline is written for
        // merely-observed messages too, so it is not proof of delivery.
        state
            .storage
            .record_email_delivered_membership(owner, &folder_id, "m1")
            .await
            .expect("seed delivered membership");
    }
    (state, owner, folder_id)
}

/// A retry that echoes the SAME incoming `SyncState` must replay the exact
/// response: the flag-scan baseline advanced when the first response was
/// built, so recomputing would find the feed quiet and the scan clean and
/// emit an empty delta — silently dropping the flag `<t:Update>` the client
/// never received (the HTTP response was lost). The replay cache makes the
/// retry deliver the identical `<Changes>`.
#[tokio::test]
async fn sync_email_folder_items_replays_cached_response_for_same_cursor() {
    let base = spawn_flag_delta_stub(1).await;
    let (state, owner, folder_id) = flag_delta_state(base, 1).await;
    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;

    let first = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert_eq!(
        first.matches("<t:Update>").count(),
        1,
        "the first delta must report the flag change: {first}"
    );

    // The retry echoes S0 again (the client never advanced). The baseline has
    // moved, so a recompute would be empty; the cache must replay the Update.
    let second = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert_eq!(
        second.matches("<t:Update>").count(),
        1,
        "a retry from the same cursor must replay the flag Update: {second}"
    );
    // The replay is byte-identical, so the retry carries the SAME wrapped
    // outgoing token the first response did, and that token decodes to the
    // backend query state S1.
    let first_state = extract_email_sync_state(&first);
    let second_state = extract_email_sync_state(&second);
    assert_eq!(
        first_state, second_state,
        "the replay must carry the same outgoing SyncState: {second}"
    );
    assert_eq!(
        decode_delta_sync_state(&first_state).map(|(base, _)| base),
        Some("S1".to_string()),
        "the outgoing token must wrap the backend query state S1: {first_state}"
    );

    // A client that has MOVED ON (a different cursor) must not see a stale
    // replay: the cache is keyed on the incoming cursor.
    assert!(
        state
            .storage
            .get_ews_delta_replay(owner, &folder_id, "S1")
            .await
            .unwrap()
            .is_none(),
        "the replay cache must not match a cursor the client never sent"
    );
}

/// A replay cached under an EARLIER (larger) ceiling cannot be served after the
/// operator lowers `GATEWAY_MAX_RESPONSE_BYTES`: the router would refuse the
/// body with a bare 500, and the client's retry carries the same cursor, so it
/// would select the same oversized replay forever.
///
/// The replay is the ONLY exact copy of that page: its flag-only `<t:Update>`s
/// came from a rotating keyword scan whose baseline already advanced, so a
/// recompute from the same cursor cannot reproduce them (the membership-only
/// `Email/queryChanges` feed is quiet). Dropping the replay and recomputing
/// would therefore silently lose those updates, and would also destroy the page
/// a restored ceiling could still serve. The handler forces a full resync
/// (`ErrorInvalidSyncStateData`) and leaves the replay in place.
///
/// Mutation caught: dropping the replay and answering a successful recomputed
/// page that omits undelivered flag changes.
#[tokio::test]
async fn sync_email_folder_items_forces_a_resync_for_an_oversized_replay() {
    let base = spawn_flag_delta_stub(1).await;
    let (mut state, owner, folder_id) = flag_delta_state(base, 1).await;
    std::sync::Arc::get_mut(&mut state)
        .expect("sole owner")
        .cfg
        .max_response_bytes = 2048;

    // A replay written when the ceiling was larger: one giant marker Update.
    let oversized = format!(
        "<t:Update><t:ItemId Id=\"stale-marker\"/><t:Subject>{}</t:Subject></t:Update>",
        "x".repeat(8192)
    );
    state
        .storage
        .set_ews_delta_replay(owner, &folder_id, "S0", "S1", &oversized, true)
        .await
        .expect("seed replay");

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert!(
        resp.len() <= 2048,
        "the refusal must fit the ceiling: {} bytes",
        resp.len()
    );
    assert!(
        !resp.contains("stale-marker"),
        "the oversized replay must not be served: {resp}"
    );
    assert!(
        resp.contains("<m:ResponseCode>ErrorInvalidSyncStateData</m:ResponseCode>"),
        "an undeliverable replay must force a full resync, not a success that omits it: {resp}"
    );
    // The only exact copy of the page is retained: a restored ceiling can still
    // serve it verbatim.
    let stored = state
        .storage
        .get_ews_delta_replay(owner, &folder_id, "S0")
        .await
        .unwrap();
    assert!(
        stored
            .as_ref()
            .is_some_and(|(_, changes, _)| changes.contains("stale-marker")),
        "the oversized replay must be retained for a restored ceiling"
    );
    std::sync::Arc::get_mut(&mut state)
        .expect("sole owner")
        .cfg
        .max_response_bytes = 64 * 1024;
    let restored =
        response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert!(
        restored.contains("stale-marker")
            && restored.contains("<m:ResponseCode>NoError</m:ResponseCode>"),
        "restoring the previous ceiling must serve the retained page exactly: {restored}"
    );
}

/// Two CONCURRENT deltas carrying the SAME incoming cursor must not race the
/// replay cache: without the per-(owner, folder) lock, both could miss the
/// cache, run the keyword scan, and the second's replay write could replace
/// the first's — dropping the flag `<t:Update>` if the first response was
/// lost. The lock serializes the lookup-through-write, so the loser replays
/// the winner's cached response (both responses carry the Update).
#[tokio::test]
async fn sync_email_folder_items_serializes_concurrent_same_cursor_requests() {
    let base = spawn_flag_delta_stub(1).await;
    let (state, _owner, _folder_id) = flag_delta_state(base, 1).await;
    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;

    let first_state = state.clone();
    let second_state = state.clone();
    let (first, second) = tokio::join!(
        async move {
            response_body(handle_sync_folder_items(&first_state, &meeting_auth(), body).await).await
        },
        async move {
            response_body(handle_sync_folder_items(&second_state, &meeting_auth(), body).await)
                .await
        },
    );

    // Exactly one response runs the scan and the other replays it; BOTH must
    // carry the flag Update — the loser must never produce an empty delta
    // that overwrites the winner's replay entry.
    assert_eq!(
        first.matches("<t:Update>").count(),
        1,
        "one of two concurrent same-cursor deltas must carry the flag Update: {first}"
    );
    assert_eq!(
        second.matches("<t:Update>").count(),
        1,
        "both concurrent same-cursor deltas must carry the flag Update: {second}"
    );
}

/// A QUIET delta (the backend reports no membership change, so its
/// `newQueryState` equals the client's cursor) must NOT pin the client to
/// the cached response: the outgoing `SyncState` is wrapped with a fresh
/// nonce, so the client's next request carries a token that never matches
/// the replay entry cached under its previous token, and the backend is
/// consulted again. Regression for the unchanged-token replay bug: without
/// the nonce, the first (empty) delta would be replayed forever and a later
/// arrival would never be delivered.
#[tokio::test]
async fn sync_email_folder_items_unchanged_state_is_not_replayed_for_next_request() {
    let base = spawn_quiet_then_arrival_delta_stub().await;
    let (state, _owner, _folder_id) = quiet_then_arrival_state(base).await;

    // First delta: the feed is quiet, so it reports no changes and the
    // backend echoes the cursor S0 as `newQueryState`.
    let first = response_body(
        handle_sync_folder_items(&state, &meeting_auth(), &email_delta_request(Some("S0"))).await,
    )
    .await;
    assert_eq!(
        first.matches("<t:Create>").count(),
        0,
        "a quiet delta must report no Create: {first}"
    );
    let first_state = extract_email_sync_state(&first);
    assert_ne!(
        first_state, "S0",
        "the outgoing SyncState must differ from the incoming cursor: {first}"
    );

    // The client's NEXT request carries the token the quiet delta returned.
    // The backend now reports a new arrival; it MUST be delivered (the bug
    // replayed the empty cached response instead).
    let second = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_delta_request(Some(&first_state)),
        )
        .await,
    )
    .await;
    assert_eq!(
        second.matches("<t:Create>").count(),
        1,
        "a later arrival must be delivered after a quiet delta: {second}"
    );
}

/// A message the prime already delivered must NOT be re-sent as a Create
/// when the first delta's `Email/queryChanges` lists it as added: the prime
/// returns the query state captured BEFORE the message arrived, so an
/// in-prime arrival is reported again by the first delta. The
/// delivered-membership ledger proves the client already holds it.
#[tokio::test]
async fn sync_email_folder_items_delivered_prime_arrival_is_not_recreated() {
    let base = spawn_quiet_then_arrival_delta_stub().await;
    let (state, owner, folder_id) = quiet_then_arrival_state(base).await;
    // The prime delivered `m1` (a recorded membership row), so the first
    // delta must not send a second Create for it.
    state
        .storage
        .record_email_delivered_membership(owner, &folder_id, "m1")
        .await
        .unwrap();

    let first = response_body(
        handle_sync_folder_items(&state, &meeting_auth(), &email_delta_request(Some("S0"))).await,
    )
    .await;
    let first_state = extract_email_sync_state(&first);

    // The backend now reports `m1` in `added` only (not removed); it was
    // delivered by the prime, so this delta must NOT emit a Create.
    let second = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_delta_request(Some(&first_state)),
        )
        .await,
    )
    .await;
    assert_eq!(
        second.matches("<t:Create>").count(),
        0,
        "a prime-delivered arrival must not be re-created: {second}"
    );
}

/// The same nonce guarantee for a FLAG-only change: after a quiet delta, a
/// later delta whose membership feed is still quiet but whose keyword scan
/// observes a flag edit must deliver the `<t:Update>` (the bug replayed the
/// empty cached response and swallowed it).
#[tokio::test]
async fn sync_email_folder_items_flag_change_after_quiet_delta_is_delivered() {
    let base = spawn_stateful_delta_stub(StatefulDeltaMode::QuietAlways).await;
    let (state, owner, folder_id) = quiet_then_arrival_state(base).await;
    // The client's last-known flags for m1 MATCH the stub's live flags
    // (`$seen`), so the first delta has no flag difference to report.
    state
        .storage
        .upsert_email_keyword(owner, &folder_id, "m1", &["$seen".to_string()])
        .await
        .expect("seed matching baseline");

    let first = response_body(
        handle_sync_folder_items(&state, &meeting_auth(), &email_delta_request(Some("S0"))).await,
    )
    .await;
    assert_eq!(
        first.matches("<t:Update>").count(),
        0,
        "the quiet delta must report no flag Update: {first}"
    );
    let first_state = extract_email_sync_state(&first);

    // Between syncs m1's flags changed relative to what the client last saw
    // (the baseline is reset to "unseen"), while the membership feed stays
    // quiet. The client's next request carries the quiet delta's token.
    state
        .storage
        .upsert_email_keyword(owner, &folder_id, "m1", &[])
        .await
        .expect("reset baseline to simulate a flag edit");

    let second = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_delta_request(Some(&first_state)),
        )
        .await,
    )
    .await;
    assert_eq!(
        second.matches("<t:Update>").count(),
        1,
        "a flag edit after a quiet delta must be delivered: {second}"
    );
}

/// A stateful stub whose FIRST `Email/queryChanges` is quiet (echoing the
/// cursor) and whose SECOND reports `m1` as a new arrival. `Email/get`
/// serves `m1` with `$seen`.
async fn spawn_quiet_then_arrival_delta_stub() -> String {
    spawn_stateful_delta_stub(StatefulDeltaMode::QuietThenArrival).await
}

/// Which scripted `Email/queryChanges` behaviour [`spawn_stateful_delta_stub`]
/// serves.
#[derive(Clone, Copy)]
enum StatefulDeltaMode {
    /// Quiet on the first call, a single new arrival on the second.
    QuietThenArrival,
    /// Quiet on every call.
    QuietAlways,
}

/// A stub whose `Email/queryChanges` follows [`StatefulDeltaMode`] and whose
/// `Email/query`/`Email/get` serve the mailbox and its messages (so the
/// keyword scan observes `m1`).
async fn spawn_stateful_delta_stub(mode: StatefulDeltaMode) -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        mode: StatefulDeltaMode,
        query_calls: std::sync::Arc<AtomicUsize>,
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

    async fn api(
        axum::Extension(ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        let email = json!({
            "id": "m1",
            "blobId": "b1",
            "threadId": "t1",
            "mailboxIds": {"mbx-inbox": true},
            "keywords": {"$seen": true},
            "subject": "hello",
            "from": [{"name": "S", "email": "s@example.com"}],
            "to": [{"name": "R", "email": "r@example.com"}],
            "receivedAt": "2026-11-10T12:00:00Z",
            "sentAt": "2026-11-10T12:00:00Z",
            "size": 10,
            "preview": "hi",
            "hasAttachment": false
        });
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => {
                    let call_no = ctl.query_calls.fetch_add(1, Ordering::SeqCst);
                    let arrival =
                        matches!(ctl.mode, StatefulDeltaMode::QuietThenArrival) && call_no >= 1;
                    if arrival {
                        json!({
                            "accountId": "a",
                            "oldQueryState": "S0",
                            "newQueryState": "S1",
                            "added": [{"id": "m1", "index": 0}],
                            "removed": [],
                        })
                    } else {
                        json!({
                            "accountId": "a",
                            "oldQueryState": "S0",
                            "newQueryState": "S0",
                            "added": [],
                            "removed": [],
                        })
                    }
                }
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": ["m1"],
                    "total": 1,
                    "position": 0,
                }),
                "Email/get" => json!({
                    "accountId": "a",
                    "state": "S1",
                    "list": [email],
                }),
                _ => json!({"accountId": "a"}),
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
    let ctl = Ctl {
        base: base.clone(),
        mode,
        query_calls: std::sync::Arc::new(AtomicUsize::new(0)),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// Build an in-memory state whose stored EWS email delta cursor is `S0`.
async fn quiet_then_arrival_state(
    base: String,
) -> (
    std::sync::Arc<crate::models::AppState>,
    &'static str,
    String,
) {
    use std::sync::Arc as StdArc;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");
    (state, owner, folder_id)
}

/// An EWS email `SyncFolderItems` request body for the Inbox with an
/// optional `SyncState`.
fn email_delta_request(sync_state: Option<&str>) -> String {
    let state_xml = match sync_state {
        Some(s) => format!("<m:SyncState>{s}</m:SyncState>"),
        None => String::new(),
    };
    format!(
        r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId>{state_xml}<m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#
    )
}

/// `MaxChangesReturned` bounds the WHOLE `<Changes>` list, not just the
/// membership feed. With a quiet `Email/queryChanges` and three changed flags,
/// a `MaxChangesReturned` of 1 must deliver exactly one flag `<t:Update>` and
/// report `IncludesLastItemInRange=false` (the rest are deferred and
/// discoverable from the held scan position), while still advancing the stored
/// SyncState because the membership set itself is complete.
#[tokio::test]
async fn sync_email_folder_items_defers_flag_changes_beyond_max_changes() {
    let base = spawn_flag_delta_stub(3).await;
    let (state, owner, folder_id) = flag_delta_state(base, 3).await;

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>1</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert_eq!(
        text.matches("<t:Update>").count(),
        1,
        "the flag budget must cap the Updates at MaxChangesReturned: {text}"
    );
    assert!(
        text.contains("<m:IncludesLastItemInRange>false</m:IncludesLastItemInRange>"),
        "a deferred flag change must mark the range incomplete: {text}"
    );
    // The membership set is complete, so the state advances; the deferred edits
    // stay discoverable from the held scan position (their baselines did NOT
    // advance).
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap()
            .as_deref(),
        Some("S1"),
        "a complete membership set must advance the stored SyncState"
    );
    let advanced = state
        .storage
        .get_email_keyword(owner, &folder_id, "m0")
        .await
        .unwrap()
        .expect("baseline row");
    assert!(
        advanced.contains(&"$seen".to_string()),
        "the delivered id's baseline must advance: {advanced:?}"
    );
    for deferred in ["m1", "m2"] {
        let row = state
            .storage
            .get_email_keyword(owner, &folder_id, deferred)
            .await
            .unwrap()
            .expect("baseline row");
        assert!(
            row.is_empty(),
            "a deferred id's baseline must stay stale so its change re-emits: {deferred} = {row:?}"
        );
    }
}

/// The flag scan is bounded to `KEYWORD_SCAN_MAX_PAGES` pages per delta.
/// When it stops at that PAGE CAP with entries still remaining — the change
/// budget NOT spent — the range is still incomplete and the caller must
/// report `IncludesLastItemInRange=false` so the client syncs again to drain
/// the unvisited tail. This pins the page-cap exit specifically; a spent
/// change budget is covered by the `defers_flag_changes_beyond_max_changes`
/// test.
#[tokio::test]
async fn sync_email_folder_items_reports_page_cap_exit_as_incomplete() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    const PAGE: u64 = 500;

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
        let mut page_ids: Vec<String> = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [],
                    "removed": [],
                }),
                "Email/query" => {
                    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                    page_ids = (0..PAGE).map(|i| format!("m{}", position + i)).collect();
                    json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": page_ids,
                        "total": 100_000,
                        "position": position,
                    })
                }
                "Email/get" => {
                    // The SCAN issues `Email/get` with a `#ids` back-reference
                    // to its preceding `Email/query`; the flag-op RENDER issues
                    // `Email/get` with an explicit `ids` list. Honour both, or
                    // the render would fetch an empty list and skip the op.
                    let want: Vec<String> =
                        if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
                            arr.iter()
                                .filter_map(|v| v.as_str())
                                .map(String::from)
                                .collect()
                        } else {
                            page_ids.clone()
                        };
                    // Only two messages (on the LAST page the cap reaches)
                    // carry a flag the baseline lacks, so the scan finds a
                    // couple of changes and stops at the page cap with the
                    // change budget to spare.
                    let list: Vec<Value> = want
                            .iter()
                            .map(|id| {
                                let flagged = id == "m3500" || id == "m3501";
                                json!({
                                    "id": id,
                                    "blobId": "b1",
                                    "threadId": "t1",
                                    "mailboxIds": {"mbx-inbox": true},
                                    "keywords": if flagged { json!({"$seen": true}) } else { json!({}) },
                                    "subject": "hello",
                                    "from": [{"name": "S", "email": "s@example.com"}],
                                    "to": [{"name": "R", "email": "r@example.com"}],
                                    "receivedAt": "2026-11-10T12:00:00Z",
                                    "sentAt": "2026-11-10T12:00:00Z",
                                    "size": 10,
                                    "preview": "hi",
                                    "hasAttachment": false
                                })
                            })
                            .collect();
                    json!({"accountId": "a", "state": "S1", "list": list})
                }
                _ => json!({"accountId": "a"}),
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
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");
    // Seed an EMPTY baseline for the two changed ids so the scan sees a
    // difference (a flag change) at the last page it visits. Every other id
    // has no baseline row, so it is a first observation (no change).
    for id in ["m3500", "m3501"] {
        state
            .storage
            .upsert_email_keyword(owner, &folder_id, id, &[])
            .await
            .expect("seed baseline");
    }

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>512</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert_eq!(
        text.matches("<t:Update>").count(),
        2,
        "the two changed flags must be delivered as Updates: {text}"
    );
    assert!(
        text.contains("<m:IncludesLastItemInRange>false</m:IncludesLastItemInRange>"),
        "a scan that stopped at the page cap with entries remaining must mark the range \
             incomplete even though the change budget was not spent: {text}"
    );
}

/// A failed `set_ews_sync_state` must FAIL the delta CLOSED (retryable), and the
/// flag-scan baseline/position must NOT advance: a membership-only
/// `Email/queryChanges` cannot rediscover a flag-only `<t:Update>`, so
/// advancing the baseline without the token would lose that edit forever.
#[tokio::test]
async fn sync_email_folder_items_fails_closed_when_state_write_fails() {
    let base = spawn_flag_delta_stub(1).await;
    let (state, owner, folder_id) = flag_delta_state(base, 1).await;
    // Make `set_ews_sync_state` fail by removing its table.
    sqlx::query("DROP TABLE ews_sync_state")
        .execute(state.storage.pool())
        .await
        .expect("drop sync state table");

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert!(
        text.contains("ErrorServerBusy"),
        "a failed SyncState write must fail the delta closed: {text}"
    );
    let row = state
        .storage
        .get_email_keyword(owner, &folder_id, "m0")
        .await
        .unwrap()
        .expect("baseline row");
    assert!(
        row.is_empty(),
        "the flag baseline must NOT advance when the token write failed: {row:?}"
    );
}

/// Stub a JMAP mailbox of `messages` that pages `Email/query` by
/// `position`/`limit` (and honours `anchor`/`anchorOffset`, answering
/// `anchorNotFound` for an unknown anchor). The `Email/get` that follows
/// returns the ids of the window the last `Email/query` selected. Returns
/// the base URL.
async fn spawn_paged_email_stub(messages: Vec<&'static str>) -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;
    use std::sync::Mutex;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        messages: StdArc<Vec<String>>,
        window: StdArc<Mutex<Vec<String>>>,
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

    async fn api(
        axum::Extension(ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
            match name {
                "Mailbox/query" => {
                    responses.push(json!([
                        "Mailbox/query",
                        {"accountId":"a","ids":["mbx-inbox"],"total":1},
                        cid
                    ]));
                }
                "Email/query" => {
                    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10);
                    let anchor = args.get("anchor").and_then(|v| v.as_str());
                    let start = if let Some(a) = anchor {
                        match ctl.messages.iter().position(|m| m == a) {
                            Some(i) => {
                                let off = args
                                    .get("anchorOffset")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                (i as i64 + off).max(0) as usize
                            }
                            None => {
                                responses.push(json!([
                                    "error",
                                    {"type":"anchorNotFound"},
                                    cid
                                ]));
                                ctl.window.lock().unwrap().clear();
                                continue;
                            }
                        }
                    } else {
                        args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize
                    };
                    let end = (start + limit as usize).min(ctl.messages.len());
                    let window: Vec<String> =
                        ctl.messages[start.min(ctl.messages.len())..end].to_vec();
                    *ctl.window.lock().unwrap() = window.clone();
                    responses.push(json!([
                        "Email/query",
                        {
                            "accountId":"a",
                            "queryState":"QS1",
                            "ids": window,
                            "total": ctl.messages.len(),
                            "position": start,
                            "canCalculateChanges": true
                        },
                        cid
                    ]));
                }
                "Email/get" => {
                    let list: Vec<Value> = ctl
                        .window
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|id| {
                            json!({
                                "id": id,
                                "blobId": "b1",
                                "threadId": "t1",
                                "mailboxIds": {"mbx-inbox": true},
                                "keywords": {"$seen": true},
                                "subject": format!("msg {id}"),
                                "from": [{"name": "S", "email": "s@example.com"}],
                                "to": [{"name": "R", "email": "r@example.com"}],
                                "receivedAt": "2026-11-10T12:00:00Z",
                                "sentAt": "2026-11-10T12:00:00Z",
                                "size": 10,
                                "preview": "hi",
                                "hasAttachment": false
                            })
                        })
                        .collect();
                    responses.push(json!([
                        "Email/get",
                        {"accountId": "a", "state": "S1", "list": list},
                        cid
                    ]));
                }
                _ => responses.push(json!([name, {"accountId":"a"}, cid])),
            }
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
    let ctl = Ctl {
        base: base.clone(),
        messages: StdArc::new(messages.into_iter().map(|s| s.to_string()).collect()),
        window: StdArc::new(Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

async fn paged_email_state(
    base: String,
) -> (
    std::sync::Arc<crate::models::AppState>,
    &'static str,
    String,
) {
    use std::sync::Arc as StdArc;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    (state, owner, folder_id)
}

fn email_prime_request(sync_state: Option<&str>, max_changes: u32) -> String {
    let state_xml = match sync_state {
        Some(s) => format!("<m:SyncState>{s}</m:SyncState>"),
        None => String::new(),
    };
    format!(
        r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId>{state_xml}<m:MaxChangesReturned>{max_changes}</m:MaxChangesReturned></m:SyncFolderItems>"#
    )
}

fn extract_email_sync_state(text: &str) -> String {
    text.split("<m:SyncState>")
        .nth(1)
        .and_then(|s| s.split("</m:SyncState>").next())
        .expect("SyncState present")
        .to_string()
}

/// A clipped email prime (`MaxChangesReturned` smaller than the mailbox)
/// must report `IncludesLastItemInRange=false` and hand back a
/// SELF-DESCRIBING continuation token. Echoing that token resumes the
/// snapshot (delivering the remaining messages) and reports the drained
/// query state; echoing it AGAIN re-delivers the SAME page, so a lost
/// response is retried identically instead of skipping a window.
#[tokio::test]
async fn sync_email_prime_continuation_token_resumes_and_replays() {
    let base = spawn_paged_email_stub(vec!["m0", "m1", "m2"]).await;
    let (state, _owner, _folder_id) = paged_email_state(base).await;

    let first = response_body(
        handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 2)).await,
    )
    .await;
    assert_eq!(
        first.matches("<t:Create>").count(),
        2,
        "the first window must deliver exactly MaxChangesReturned messages: {first}"
    );
    assert!(
        first.contains("<t:Create>") && first.contains("m0") && first.contains("m1"),
        "the first window must deliver the head of the mailbox: {first}"
    );
    assert!(
        first.contains("<m:IncludesLastItemInRange>false</m:IncludesLastItemInRange>"),
        "a clipped prime must report IncludesLastItemInRange=false: {first}"
    );
    let token = extract_email_sync_state(&first);
    let decoded =
        decode_prime_continuation_token(&token).expect("the SyncState is a continuation token");
    assert_eq!(
        decoded.0, 2,
        "the token names the index past the delivered page"
    );
    assert_eq!(
        decoded.1.as_deref(),
        Some("m1"),
        "the token pins the last delivered id as the anchor"
    );
    assert_eq!(
        decoded.2, "QS1",
        "the token carries the prime's query state"
    );

    // The continuation delivers the remaining message and hands back the
    // drained query state as the delta base.
    let second = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_prime_request(Some(&token), 2),
        )
        .await,
    )
    .await;
    assert_eq!(
        second.matches("<t:Create>").count(),
        1,
        "the continuation must deliver only the remaining message: {second}"
    );
    assert!(
        second.contains("m2") && !second.contains("m0") && !second.contains("m1"),
        "the continuation must not re-deliver the first window: {second}"
    );
    assert!(
        second.contains("<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"),
        "the drained continuation must report IncludesLastItemInRange=true: {second}"
    );
    assert_eq!(
        extract_email_sync_state(&second),
        "QS1",
        "the drained prime must hand back the query state for the delta feed"
    );

    // Replayability: retrying the SAME continuation token (a lost response)
    // re-derives the SAME page instead of skipping it.
    let retry = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_prime_request(Some(&token), 2),
        )
        .await,
    )
    .await;
    assert!(
        retry.contains("m2") && !retry.contains("m0") && !retry.contains("m1"),
        "a retried continuation token must re-deliver the same page: {retry}"
    );
}

/// Two clients priming the same folder each carry their own progress in the
/// token they were handed: a continuation from one client must not advance
/// (or consume) the other's. The token is self-describing, so the second
/// client's continuation re-delivers the SAME page the first client got,
/// rather than resuming after it and skipping a window.
#[tokio::test]
async fn sync_email_prime_continuations_are_independent_per_client() {
    let base = spawn_paged_email_stub(vec!["m0", "m1", "m2", "m3"]).await;
    let (state, _owner, _folder_id) = paged_email_state(base).await;

    // Both clients start with a null SyncState and receive the head page.
    let client_a_head = response_body(
        handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 2)).await,
    )
    .await;
    let client_b_head = response_body(
        handle_sync_folder_items(&state, &meeting_auth(), &email_prime_request(None, 2)).await,
    )
    .await;
    let token_a = extract_email_sync_state(&client_a_head);
    let token_b = extract_email_sync_state(&client_b_head);

    // Client A continues: m2/m3.
    let a = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_prime_request(Some(&token_a), 2),
        )
        .await,
    )
    .await;
    assert!(
        a.contains("m2") && a.contains("m3"),
        "client A's continuation must deliver its own next window: {a}"
    );

    // Client B continues with ITS token: it must see the SAME next window,
    // not a page advanced past it by client A.
    let b = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_prime_request(Some(&token_b), 2),
        )
        .await,
    )
    .await;
    assert!(
        b.contains("m2") && b.contains("m3") && !b.contains("m0") && !b.contains("m1"),
        "client B's continuation must not be advanced by client A: {b}"
    );
}

/// When the continuation's anchor was destroyed mid-prime, the JMAP query
/// answers `anchorNotFound`; the prime must NOT resume from a numeric
/// `position` (more than the anchor may have been deleted above the stored
/// offset, so a numeric resume can skip an undelivered message that is
/// already inside the prime's query state). It restarts the page from the
/// HEAD and re-delivers the prefix, which the client deduplicates by ItemId.
#[tokio::test]
async fn sync_email_prime_continuation_restarts_from_head_when_anchor_gone() {
    let base = spawn_paged_email_stub(vec!["m0", "m1", "m2"]).await;
    let (state, _owner, _folder_id) = paged_email_state(base).await;
    let token = encode_prime_continuation_token(2, Some("m1-gone"), "QS1");

    let text = response_body(
        handle_sync_folder_items(
            &state,
            &meeting_auth(),
            &email_prime_request(Some(&token), 2),
        )
        .await,
    )
    .await;
    assert_eq!(
        text.matches("<t:Create>").count(),
        2,
        "the head restart must re-deliver the prefix window (m0, m1): {text}"
    );
    assert!(
        text.contains("m0") && text.contains("m1") && !text.contains("m2"),
        "the restart must deliver the head, not the recorded position: {text}"
    );
}

/// A SyncState this gateway cannot decode is answered with
/// `ErrorInvalidSyncStateData` ([MS-OXWSSYNC] §2.2.4.1: the server must
/// reject a sync state it did not issue) instead of silently re-sending the
/// whole hierarchy, which would look like a successful delta.
#[tokio::test]
async fn sync_folder_hierarchy_rejects_an_undecodable_sync_state() {
    let state = meeting_test_state().await;
    let body = response_body(
            handle_sync_folder_hierarchy(
                &state,
                &meeting_auth(),
                r#"<SyncFolderHierarchy><FolderShape/><SyncState>not-a-gateway-token</SyncState></SyncFolderHierarchy>"#,
            )
            .await,
        )
        .await;
    assert!(
        body.contains("ErrorInvalidSyncStateData"),
        "an undecodable SyncState must be rejected: {body}"
    );
    // An EMPTY SyncState is the documented prime and still succeeds.
    let prime = response_body(
        handle_sync_folder_hierarchy(
            &state,
            &meeting_auth(),
            r#"<SyncFolderHierarchy><FolderShape/><SyncState/></SyncFolderHierarchy>"#,
        )
        .await,
    )
    .await;
    assert!(
        prime.contains("NoError") && prime.contains("<m:Changes>") && prime.contains("Inbox"),
        "an empty SyncState still primes: {prime}"
    );
}

/// `GetFolder` on a user-created (JMAP) mail folder must resolve it instead
/// of failing validation: the FolderId the hierarchy hands the client is the
/// mailbox id, so a client that reads the folder it just created otherwise
/// gets `ErrorFolderNotFound`. An id that matches no mailbox stays rejected.
#[tokio::test]
async fn get_folder_resolves_a_custom_mailbox_and_rejects_unknown_ids() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", base),
            "uploadUrl": format!("{}/upload/{{accountId}}", base),
            "eventSourceUrl": format!("{}/eventsource", base),
            "state": "s",
            "username": "u",
            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
        }))
    }

    async fn api(body: String) -> axum::Json<Value> {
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
            match name {
                    "Mailbox/query" => responses.push(json!([
                        "Mailbox/query",
                        {"accountId":"a","ids":["mbx-inbox","mbx-proj"],"total":2},
                        cid
                    ])),
                    "Mailbox/get" => responses.push(json!([
                        "Mailbox/get",
                        {"accountId":"a","state":"ms","list":[
                            {"id":"mbx-inbox","name":"Inbox","role":"inbox","totalEmails":4,"unreadEmails":2},
                            {"id":"mbx-proj","name":"Projects","parentId":"mbx-inbox","totalEmails":7,"unreadEmails":1}
                        ],"notFound":[]},
                        cid
                    ])),
                    _ => {}
                }
        }
        axum::Json(json!({"methodResponses": responses}))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

    let body = response_body(
            handle_get_folder(
                &state,
                &meeting_auth(),
                r#"<GetFolder><FolderShape/><FolderIds><t:FolderId Id="mbx-proj"/></FolderIds></GetFolder>"#,
            )
            .await,
        )
        .await;
    assert!(
        body.contains(r#"Id="mbx-proj""#) && body.contains("Projects"),
        "the custom folder must be rendered: {body}"
    );
    assert!(
        body.contains(r#"Id="mbx-inbox""#),
        "the parent is the real mailbox parent: {body}"
    );
    assert!(
        body.contains("<t:DisplayName>Projects</t:DisplayName>"),
        "{body}"
    );

    let unknown = response_body(
            handle_get_folder(
                &state,
                &meeting_auth(),
                r#"<GetFolder><FolderShape/><FolderIds><t:FolderId Id="mbx-gone"/></FolderIds></GetFolder>"#,
            )
            .await,
        )
        .await;
    assert!(
        unknown.contains("ErrorFolderNotFound"),
        "an unknown folder id stays rejected: {unknown}"
    );
}

/// §2: a user-created (EAS `FolderCreate`) mail folder must appear in the
/// EWS folder hierarchy and its later deletion must reach an already-primed
/// client as a `<t:Delete>` — the hierarchy previously reported only the
/// built-in folders and answered every follow-up with no changes.
#[tokio::test]
async fn sync_folder_hierarchy_includes_custom_folders_and_journaled_deletes() {
    let state = meeting_test_state().await;
    let owner = "user@example.com";
    let seed = |server_id: &'static str, name: &'static str| crate::storage::FolderUpsertParams {
        owner,
        server_id,
        parent_id: "0",
        display_name: name,
        folder_type: 12,
        backend_kind: "jmap",
        backend_id: server_id,
    };
    state
        .storage
        .upsert_folder_journaled(seed("mb-projects", "Projects"), "folder-add")
        .await
        .expect("seed custom folder");
    // A Type 13 (calendar collection) folder is NOT an EWS folder.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                folder_type: 13,
                backend_kind: "caldav",
                ..seed("https://dav.example/cal/u/Team/", "Team")
            },
            "folder-add",
        )
        .await
        .expect("seed calendar folder");

    let prime = response_body(
        handle_sync_folder_hierarchy(
            &state,
            &meeting_auth(),
            r#"<SyncFolderHierarchy><FolderShape/><SyncState/></SyncFolderHierarchy>"#,
        )
        .await,
    )
    .await;
    assert!(
        prime.contains(r#"<t:FolderId Id="mb-projects""#),
        "the prime must list the custom mail folder: {prime}"
    );
    assert!(prime.contains("Projects"), "{prime}");
    assert!(
        !prime.contains("Team"),
        "a calendar collection must not be advertised as a mail folder: {prime}"
    );
    assert!(
        prime.contains("Top of Information Store") && prime.contains("<t:CalendarFolder>"),
        "the built-in hierarchy is still rendered: {prime}"
    );
    let token = extract_first_tag_text(&prime, b"SyncState").expect("SyncState");

    // A journaled delete must reach the already-primed client.
    state
        .storage
        .delete_folders_journaled(owner, &["mb-projects".to_string()])
        .await
        .expect("delete custom folder");
    let delta = response_body(
            handle_sync_folder_hierarchy(
                &state,
                &meeting_auth(),
                &format!(
                    "<SyncFolderHierarchy><FolderShape/><SyncState>{}</SyncState></SyncFolderHierarchy>",
                    xml_escape(&token)
                ),
            )
            .await,
        )
        .await;
    assert!(
        delta.contains(r#"<t:Delete><t:FolderId Id="mb-projects""#),
        "the journaled delete must be reported: {delta}"
    );
    assert!(
        !delta.contains("Top of Information Store") && !delta.contains("Projects"),
        "a delta must not re-send the whole hierarchy: {delta}"
    );
}

/// A folder created AND deleted between two polls was never on the client:
/// the delta must report neither a `<t:Create>` nor a `<t:Delete>` for it. A
/// folder the client already had still gets exactly ONE `<t:Delete>` even
/// when an update precedes the delete in the same window.
#[tokio::test]
async fn sync_folder_hierarchy_coalesces_within_one_window() {
    let state = meeting_test_state().await;
    let owner = "user@example.com";
    let seed = |server_id: &'static str, name: &'static str| crate::storage::FolderUpsertParams {
        owner,
        server_id,
        parent_id: "0",
        display_name: name,
        folder_type: 12,
        backend_kind: "jmap",
        backend_id: server_id,
    };
    let empty_prime = r#"<SyncFolderHierarchy><FolderShape/><SyncState/></SyncFolderHierarchy>"#;
    let prime =
        response_body(handle_sync_folder_hierarchy(&state, &meeting_auth(), empty_prime).await)
            .await;
    let token0 = extract_first_tag_text(&prime, b"SyncState").expect("SyncState");
    let delta = |token: &str| {
        format!(
            "<SyncFolderHierarchy><FolderShape/><SyncState>{}</SyncState></SyncFolderHierarchy>",
            xml_escape(token)
        )
    };

    // Created and deleted inside ONE window: net no-op for this client.
    state
        .storage
        .upsert_folder_journaled(seed("mb-temp", "Temp"), "folder-add")
        .await
        .expect("create");
    state
        .storage
        .delete_folders_journaled(owner, &["mb-temp".to_string()])
        .await
        .expect("delete");
    let text =
        response_body(handle_sync_folder_hierarchy(&state, &meeting_auth(), &delta(&token0)).await)
            .await;
    assert!(
        !text.contains("mb-temp"),
        "a folder created and deleted in one window must not be reported at all: {text}"
    );
    assert!(
        text.contains("<m:Changes></m:Changes>"),
        "no changes: {text}"
    );
    let token1 = extract_first_tag_text(&text, b"SyncState").expect("SyncState");

    // A folder the client HAS (create delivered by the previous delta) that
    // is updated and then deleted in the next window: one Delete, no Update.
    state
        .storage
        .upsert_folder_journaled(seed("mb-keep", "Keep"), "folder-add")
        .await
        .expect("create keep");
    let created =
        response_body(handle_sync_folder_hierarchy(&state, &meeting_auth(), &delta(&token1)).await)
            .await;
    assert!(
        created.contains(r#"<t:Create>"#) && created.contains("Keep"),
        "{created}"
    );
    let token2 = extract_first_tag_text(&created, b"SyncState").expect("SyncState");

    state
        .storage
        .update_folder_journaled(owner, "mb-keep", None, Some("Renamed"))
        .await
        .expect("rename");
    state
        .storage
        .delete_folders_journaled(owner, &["mb-keep".to_string()])
        .await
        .expect("delete keep");
    let removed =
        response_body(handle_sync_folder_hierarchy(&state, &meeting_auth(), &delta(&token2)).await)
            .await;
    assert_eq!(
        removed
            .matches(r#"<t:Delete><t:FolderId Id="mb-keep""#)
            .count(),
        1,
        "exactly one Delete for the known folder: {removed}"
    );
    assert!(
        !removed.contains("<t:Update>"),
        "the pending update must be superseded by the delete: {removed}"
    );
}

/// A prime must FAIL CLOSED when the journal head/prune-floor pair cannot be
/// read: citing a guessed baseline would either be below the prune floor
/// (every later delta rejected as stale, so the client re-primes forever) or
/// ahead of the journal (dropping the changes in between).
#[tokio::test]
async fn calendar_prime_fails_closed_when_prune_floor_is_unavailable() {
    let state = meeting_test_state().await;
    sqlx::query("DROP TABLE journal_prune_state")
        .execute(state.storage.pool())
        .await
        .expect("drop prune state table");

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let text = response_body(handle_sync_folder_items(&state, &meeting_auth(), body).await).await;
    assert!(
        text.contains("ErrorServerBusy"),
        "an unreadable prune floor must fail the prime retryably: {text}"
    );
}
/// C1: the delta fetches a phase's messages in ONE batched `Email/get`
/// instead of one per message, indexes the response by `Email.id` (never by
/// position) and still renders in the ORIGINAL id order.
///
/// The stub deliberately returns the list REVERSED, so a positional
/// implementation would emit the Creates backwards.
#[tokio::test]
async fn sync_email_folder_items_batches_one_get_per_phase() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        reverse: bool,
        calls: StdArc<std::sync::Mutex<Vec<Vec<String>>>>,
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

    async fn api(
        axum::Extension(ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [
                        {"id": "m0", "index": 0},
                        {"id": "m1", "index": 1},
                        {"id": "m2", "index": 2},
                    ],
                    "removed": [],
                }),
                // The bounded flag scan sees an empty mailbox, so the only
                // `Email/get` calls in this test are the phase fetches.
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": [],
                    "total": 0,
                    "position": 0,
                }),
                "Email/get" => {
                    let mut ids: Vec<String> = args
                        .get("ids")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    ctl.calls.lock().unwrap().push(ids.clone());
                    if ctl.reverse {
                        ids.reverse();
                    }
                    let list: Vec<Value> = ids
                        .iter()
                        .map(|id| {
                            json!({
                                "id": id,
                                "blobId": "b1",
                                "threadId": "t1",
                                "mailboxIds": {"mbx-inbox": true},
                                "keywords": {},
                                "subject": format!("s-{id}"),
                                "from": [{"name": "S", "email": "s@example.com"}],
                                "to": [{"name": "R", "email": "r@example.com"}],
                                "receivedAt": "2026-11-10T12:00:00Z",
                                "sentAt": "2026-11-10T12:00:00Z",
                                "size": 10,
                                "preview": "hi",
                                "hasAttachment": false
                            })
                        })
                        .collect();
                    json!({"accountId": "a", "state": "S1", "list": list})
                }
                _ => json!({"accountId": "a"}),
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

    let calls = StdArc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let ctl = Ctl {
        base: base.clone(),
        reverse: true,
        calls: calls.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let text = response_body(resp).await;

    let calls = calls.lock().unwrap().clone();
    assert_eq!(
        calls.iter().filter(|ids| ids.len() == 1).count(),
        0,
        "no per-message Email/get may remain: {calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|ids| ids.len() == 3).count(),
        1,
        "the three changed ids must arrive in ONE batched Email/get: {calls:?}"
    );
    assert_eq!(
        text.matches("<t:Create>").count(),
        3,
        "every added id must render a Create: {text}"
    );
    let p0 = text.find("s-m0").expect("m0 rendered");
    let p1 = text.find("s-m1").expect("m1 rendered");
    let p2 = text.find("s-m2").expect("m2 rendered");
    assert!(
        p0 < p1 && p1 < p2,
        "Creates must follow the ORIGINAL id order even though the backend \
             returned the list reversed: {text}"
    );
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap()
            .as_deref(),
        Some("S1"),
        "the delivered delta must advance the stored SyncState"
    );
}

/// C1: an id missing from a batched `Email/get` response is treated exactly
/// as the per-id `Ok(None)` branch did — no command for it, no flag-baseline
/// row (the client never received it) — while the ids the batch DID return
/// render normally and seed their baselines.
#[tokio::test]
async fn sync_email_folder_items_batch_partial_absence_is_undelivered() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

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

    async fn api(
        axum::Extension(_ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [
                        {"id": "m0", "index": 0},
                        {"id": "m1", "index": 1},
                    ],
                    "removed": [],
                }),
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": [],
                    "total": 0,
                    "position": 0,
                }),
                // m1 vanished between the membership feed and the fetch.
                "Email/get" => json!({
                    "accountId": "a",
                    "state": "S1",
                    "list": [{
                        "id": "m0",
                        "blobId": "b1",
                        "threadId": "t1",
                        "mailboxIds": {"mbx-inbox": true},
                        "keywords": {"$seen": true},
                        "subject": "s-m0",
                        "from": [{"name": "S", "email": "s@example.com"}],
                        "to": [{"name": "R", "email": "r@example.com"}],
                        "receivedAt": "2026-11-10T12:00:00Z",
                        "sentAt": "2026-11-10T12:00:00Z",
                        "size": 10,
                        "preview": "hi",
                        "hasAttachment": false
                    }],
                    "notFound": ["m1"]
                }),
                _ => json!({"accountId": "a"}),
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
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Inbox);
    state
        .storage
        .set_ews_sync_state(owner, &folder_id, "S0")
        .await
        .expect("persist delta state");

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="inbox"/></m:SyncFolderId><m:SyncState>S0</m:SyncState><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let text = response_body(resp).await;

    assert!(
        text.contains("ResponseClass=\"Success\""),
        "a vanished id is not an error: {text}"
    );
    assert_eq!(
        text.matches("<t:Create>").count(),
        1,
        "only the id the batch returned may render: {text}"
    );
    assert!(text.contains("s-m0"), "the returned message must render");
    assert!(
        !text.contains("s-m1"),
        "an id absent from the batch must not render: {text}"
    );
    assert!(
        state
            .storage
            .get_email_keyword(owner, &folder_id, "m0")
            .await
            .unwrap()
            .is_some(),
        "a delivered Create must seed its flag baseline"
    );
    assert!(
        state
            .storage
            .get_email_keyword(owner, &folder_id, "m1")
            .await
            .unwrap()
            .is_none(),
        "an id the client never received must not get a baseline row"
    );
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap()
            .as_deref(),
        Some("S1"),
        "the window is still acknowledged"
    );
}

#[test]
fn include_mime_content_shape_parsing_is_xs_boolean() {
    assert!(include_mime_content_requested(
        "<m:GetItem><m:ItemShape><t:IncludeMimeContent>true</t:IncludeMimeContent></m:ItemShape></m:GetItem>"
    ));
    assert!(include_mime_content_requested(
        "<m:GetItem><m:ItemShape><t:IncludeMimeContent>1</t:IncludeMimeContent></m:ItemShape></m:GetItem>"
    ));
    assert!(!include_mime_content_requested(
        "<m:GetItem><m:ItemShape><t:IncludeMimeContent>false</t:IncludeMimeContent></m:ItemShape></m:GetItem>"
    ));
    assert!(!include_mime_content_requested(
        "<m:GetItem><m:ItemShape/></m:GetItem>"
    ));
}

fn contact_with_photo() -> crate::vcard::Vcard {
    let vcard_text = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Jane Doe\r\nORG:Acme;Engineering\r\nTITLE:Engineer\r\nTEL:+15550100\r\nEMAIL:jane@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgo=\r\nEND:VCARD\r\n";
    crate::vcard::parse_vcard_from_data(vcard_text).expect("vcard parses")
}

#[test]
fn render_ews_contact_exposes_picture_for_all_properties_only() {
    let v = contact_with_photo();
    let default = render_ews_contact("contact-1", "ck", &v, ItemShape::Default, false, false);
    assert!(
        default.contains("<t:HasPicture>true</t:HasPicture>"),
        "{default}"
    );
    assert!(!default.contains("<t:Photo>"), "{default}");

    let all = render_ews_contact(
        "contact-1",
        "ck",
        &v,
        ItemShape::AllProperties,
        false,
        false,
    );
    assert!(all.contains("<t:HasPicture>true</t:HasPicture>"), "{all}");
    assert!(all.contains("<t:Photo>iVBORw0KGgo=</t:Photo>"), "{all}");

    // [MS-OXWSCONT] §3.1.4.1.3.1 `ContactItemType` is an `xs:sequence`:
    // DisplayName, CompanyName, EmailAddresses, PhoneNumbers, JobTitle,
    // HasPicture, Notes, Photo. Emitting them in any other order is
    // schema-invalid, so pin the order rather than just the presence.
    let order = [
        "<t:DisplayName>",
        "<t:CompanyName>",
        "<t:EmailAddresses>",
        "<t:PhoneNumbers>",
        "<t:JobTitle>",
        "<t:HasPicture>",
        "<t:Photo>",
    ];
    let mut last = 0;
    for element in order {
        let at = all
            .find(element)
            .unwrap_or_else(|| panic!("{element} missing from {all}"));
        assert!(
            at >= last,
            "{element} is out of the ContactItemType sequence order: {all}"
        );
        last = at;
    }

    let id_only = render_ews_contact("contact-1", "ck", &v, ItemShape::IdOnly, false, false);
    assert!(!id_only.contains("HasPicture"), "{id_only}");

    // An explicit `contacts:HasPicture` under IdOnly selects the
    // INDICATOR alone — never the photo bytes.
    let indicator = render_ews_contact("contact-1", "ck", &v, ItemShape::IdOnly, false, true);
    assert!(
        indicator.contains("<t:HasPicture>true</t:HasPicture>"),
        "{indicator}"
    );
    assert!(!indicator.contains("<t:Photo>"), "{indicator}");

    // [MS-OXWSXPROP]: an explicit `contacts:Photo` FieldURI wins over the
    // base shape, so an IdOnly/Default request still receives the photo.
    for shape in [ItemShape::IdOnly, ItemShape::Default] {
        let explicit = render_ews_contact("contact-1", "ck", &v, shape, true, false);
        assert!(
            explicit.contains("<t:Photo>iVBORw0KGgo=</t:Photo>"),
            "{explicit}"
        );
        assert!(
            explicit.contains("<t:HasPicture>true</t:HasPicture>"),
            "{explicit}"
        );
    }
}

/// The explicit-field probe must match only a `contacts:Photo` FieldURI.
#[test]
fn requested_contact_photo_matches_the_field_uri() {
    let body = r#"<t:AdditionalProperties><t:FieldURI FieldURI="contacts:Photo"/></t:AdditionalProperties>"#;
    assert!(requested_contact_photo(body));
    let other = r#"<t:AdditionalProperties><t:FieldURI FieldURI="contacts:DisplayName"/></t:AdditionalProperties>"#;
    assert!(!requested_contact_photo(other));
    assert!(!requested_contact_photo(
        "<t:BaseShape>Default</t:BaseShape>"
    ));
    // A COMMENT mentioning the field must not select it...
    assert!(!requested_contact_photo(
        r#"<t:AdditionalProperties><!-- contacts:Photo --></t:AdditionalProperties>"#
    ));
    // ...and the entity-encoded attribute value names the same property.
    assert!(requested_contact_photo(
        r#"<t:FieldURI FieldURI="contacts:Ph&#111;to"/>"#
    ));
    // A prefix on the element/attribute is irrelevant (local names).
    assert!(requested_contact_photo(
        r#"<a:FieldURI FieldURI="contacts:Photo"/>"#
    ));
    assert!(!requested_contact_photo(
        r#"<t:FieldURI FieldURI="contacts:PhotoAlbum"/>"#
    ));
    // HasPicture is its own selectable field, tracked separately.
    assert!(requested_field_uri(
        r#"<t:FieldURI FieldURI="contacts:HasPicture"/>"#,
        "contacts:HasPicture"
    ));
    assert!(!requested_contact_photo(
        r#"<t:FieldURI FieldURI="contacts:HasPicture"/>"#
    ));
}

/// [MS-OXWOOF] §3.1.4.2.3: a request missing `InternalReply` or
/// `ExternalReply` MUST answer `ErrorInvalidUserOofSettings`; an EMPTY reply
/// element is a legitimate cleared reply and must not be rejected.
#[tokio::test]
async fn set_user_oof_settings_requires_both_reply_elements() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let missing_external = concat!(
        "<m:SetUserOofSettingsRequest><t:UserOofSettings>",
        "<t:OofState>Enabled</t:OofState><t:ExternalAudience>None</t:ExternalAudience>",
        "<t:InternalReply><t:Message>Away</t:Message></t:InternalReply>",
        "</t:UserOofSettings></m:SetUserOofSettingsRequest>"
    );
    let resp = handle_set_user_oof_settings(&state, &auth, missing_external).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("ErrorInvalidUserOofSettings"),
        "a missing ExternalReply must be rejected: {text}"
    );

    // Presence is what counts: an empty (or self-closing) reply element is
    // a valid cleared body and reaches the backend path.
    let empty_replies = concat!(
        "<m:SetUserOofSettingsRequest><t:UserOofSettings>",
        "<t:OofState>Disabled</t:OofState><t:ExternalAudience>None</t:ExternalAudience>",
        "<t:InternalReply/><t:ExternalReply><t:Message></t:Message></t:ExternalReply>",
        "</t:UserOofSettings></m:SetUserOofSettingsRequest>"
    );
    let resp = handle_set_user_oof_settings(&state, &auth, empty_replies).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains("ErrorInvalidUserOofSettings"),
        "empty reply elements are present, not missing: {text}"
    );
}

/// The pre-dispatch error paths (`validate_schema`, …) route through the
/// generic renderer, but these two operations' response element IS the
/// response message type, so the error must not gain a
/// `<ResponseMessages>` wrapper either.
#[tokio::test]
async fn photo_operation_errors_use_the_direct_response_shape() {
    for action in [EwsAction::GetUserPhoto, EwsAction::SetUserPhoto] {
        let resp = operation_error_response(
            &action,
            "ErrorSchemaValidation",
            "boom",
            axum::http::StatusCode::BAD_REQUEST,
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        let name = if matches!(action, EwsAction::GetUserPhoto) {
            "GetUserPhoto"
        } else {
            "SetUserPhoto"
        };
        assert!(
            text.contains(&format!("<m:{name}Response ")),
            "{name} error must use the direct shape: {text}"
        );
        assert!(
            !text.contains("<m:ResponseMessages>"),
            "{name} has no ResponseMessages wrapper: {text}"
        );
        assert!(
            text.contains(r#"ResponseClass="Error""#)
                && text.contains("<m:ResponseCode>ErrorSchemaValidation</m:ResponseCode>"),
            "{name} error code missing: {text}"
        );
        let text_at = text.find("<m:MessageText>").expect("MessageText");
        let code_at = text.find("<m:ResponseCode>").expect("ResponseCode");
        assert!(
            text_at < code_at,
            "ResponseMessageType orders MessageText before ResponseCode: {text}"
        );
    }
}

#[tokio::test]
async fn set_user_photo_round_trips_through_get_user_photo() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let set_body = format!(
        "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{png}</m:Content></m:SetUserPhoto>"
    );
    let resp = handle_set_user_photo(&state, &auth, &set_body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("<m:SetUserPhotoResponse xmlns:m=")
            && text.contains(r#"ResponseClass="Success""#),
        "the response element IS the response message type (no wrapper): {text}"
    );

    let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>";
    let resp = handle_get_user_photo(&state, &auth, get_body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("<m:GetUserPhotoResponse xmlns:m=")
            && text.contains(r#"ResponseClass="Success""#),
        "the response element IS the response message type (no wrapper): {text}"
    );
    // [MS-OXWSCONT] §3.1.4.7.3.2: the sequence is HasChanged, PictureData,
    // ContentType — a schema-validating client rejects any other order.
    let changed_at = text
        .find("<m:HasChanged>true</m:HasChanged>")
        .expect("HasChanged");
    let data_at = text
        .find(&format!("<m:PictureData>{png}</m:PictureData>"))
        .expect("PictureData");
    let ctype_at = text.find("<m:ContentType>").expect("ContentType");
    assert!(
        changed_at < data_at && data_at < ctype_at,
        "GetUserPhotoResponse children are out of schema order: {text}"
    );
    assert!(
        text.contains("<m:ContentType>image/png</m:ContentType>"),
        "the stored MIME type is reported so the client can render it: {text}"
    );
}

/// [MS-OXWSPHOTO] §3.1.5.1.1 — the REST form of `GetUserPhoto`, the target
/// of Autodiscover's `InternalPhotosUrl`/`ExternalPhotosUrl`. The
/// status/header contract is the §3.1.5 table: 200 + image + `ETag`, 304 on
/// a matching `If-None-Match`, 400 for malformed syntax, 404 when no image
/// is available.
#[tokio::test]
async fn rest_get_user_photo_serves_image_with_etag_and_revalidates() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let png = STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
            .unwrap();
    state
        .storage
        .set_user_photo("user@example.com", &png, "image/png")
        .await
        .unwrap();

    let resp = user_photo_http_response(&state, &auth, "user@example.com", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = resp
        .headers()
        .get("etag")
        .expect("an ETag is always sent with the image")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        etag.starts_with('"') && etag.ends_with('"'),
        "RFC 7232 §2.3 requires a quoted strong validator: {etag}"
    );
    assert_eq!(resp.headers().get("content-type").unwrap(), "image/png");
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(body.as_ref(), png.as_slice(), "the image is the payload");

    // A revalidation with the same validator is a 304 carrying the ETag.
    let resp = user_photo_http_response(&state, &auth, "user@example.com", Some(&etag)).await;
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(resp.headers().get("etag").unwrap().to_str().unwrap(), etag);

    // A weak validator matches (RFC 7232 §3.2 weak comparison), a list is
    // scanned, `*` matches any representation, and an unrelated validator
    // revalidates to a full 200.
    let weak = format!("W/{etag}");
    let resp = user_photo_http_response(&state, &auth, "user@example.com", Some(&weak)).await;
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    let resp =
        user_photo_http_response(&state, &auth, "user@example.com", Some("\"other\", *")).await;
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    let resp = user_photo_http_response(&state, &auth, "user@example.com", Some("\"other\"")).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// §3.1.5: 404 when no image is available (also the answer for an address
/// with no mailbox, so the resource cannot enumerate accounts) and 400 for
/// a malformed address.
#[tokio::test]
async fn rest_get_user_photo_absent_and_malformed() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    // A tombstone row is an explicit clear, so the answer is 404 and the
    // lazy contact-photo seed does not resurrect it.
    state
        .storage
        .set_user_photo("cleared@example.com", &[], "image/png")
        .await
        .unwrap();
    let resp = user_photo_http_response(&state, &auth, "cleared@example.com", None).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    let resp = user_photo_http_response(&state, &auth, "not-an-address", None).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn photo_etag_changes_only_with_the_bytes() {
    assert_eq!(photo_etag(b"abc"), photo_etag(b"abc"));
    assert_ne!(photo_etag(b"abc"), photo_etag(b"abd"));
}

/// AUDIT.MD §28: a photo resolved from the REQUESTER's address book is
/// private contact data. Serving it to the requester is fine, but it must
/// NOT be persisted under the target address — that would publish one
/// user's contact photo to everyone (and bypass `SetUserPhoto`'s
/// owner-only rule). Only the owner seeds the shared store.
#[tokio::test]
async fn get_user_photo_does_not_publish_another_users_contact_photo() {
    use axum::routing::any;

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let vcard = format!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b1\r\nFN:Bob\r\nEMAIL:bob@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:{png}\r\nEND:VCARD\r\n"
    );
    let multistatus = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav">
  <d:response>
    <d:href>/dav/card/alice/contacts/bob.vcf</d:href>
    <d:propstat><d:prop>
      <d:getetag>"e1"</d:getetag>
      <card:address-data>{}</card:address-data>
    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#,
        vcard
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = multistatus.clone();
    let app = axum::Router::new().route(
        "/{*path}",
        any(move || {
            let body = body.clone();
            async move { body }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

    let get_body = "<m:GetUserPhoto><m:Email>bob@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>";

    // Alice (the requester) sees her own contact photo of Bob...
    let alice = AuthContext {
        username: "alice@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let resp = handle_get_user_photo(&state, &alice, get_body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");
    assert!(
        text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
        "{text}"
    );
    // ...but it is NOT published under Bob's address.
    assert!(
        state
            .storage
            .get_user_photo("bob@example.com")
            .await
            .unwrap()
            .is_none(),
        "another user's contact photo must never be persisted as Bob's photo"
    );

    // Bob asking for his own photo may seed the shared store.
    let bob = AuthContext {
        username: "bob@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let resp = handle_get_user_photo(&state, &bob, get_body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");
    assert!(
        state
            .storage
            .get_user_photo("bob@example.com")
            .await
            .unwrap()
            .is_some(),
        "the owner may seed the shared photo store"
    );
}

/// `SetUserPhoto` with an EXPLICIT empty `Content` clears the stored photo
/// (the only avatar the gateway has); a MISSING element stays a malformed
/// request. `GetUserPhoto` then reports `HasChanged=false`.
#[tokio::test]
async fn set_user_photo_clears_on_empty_content() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let body = |content: &str| {
        format!("<m:SetUserPhoto><m:Email>user@example.com</m:Email>{content}</m:SetUserPhoto>")
    };
    let text_of = |resp: Response| async move {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    };

    let text = text_of(
        handle_set_user_photo(
            &state,
            &auth,
            &body(&format!("<m:Content>{png}</m:Content>")),
        )
        .await,
    )
    .await;
    assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

    // A missing Content element is malformed, not a removal.
    let text = text_of(handle_set_user_photo(&state, &auth, &body("")).await).await;
    assert!(text.contains("ErrorInvalidRequest"), "{text}");

    let text =
        text_of(handle_set_user_photo(&state, &auth, &body("<m:Content></m:Content>")).await).await;
    assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

    let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>";
    let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
    assert!(
        text.contains("<m:HasChanged>false</m:HasChanged>"),
        "{text}"
    );
    assert!(
        !text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
        "{text}"
    );
}

#[tokio::test]
async fn set_user_photo_rejects_malformed_input() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();

    let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>not-an-email</m:Email><m:Content>iVBORw0KGgo=</m:Content></m:SetUserPhoto>",
        )
        .await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("ErrorInvalidSmtpAddress"), "{text}");

    let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>!!!not-base64!!!</m:Content></m:SetUserPhoto>",
        )
        .await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("ErrorInvalidRequest"), "{text}");
}

/// A payload that is not an image must be rejected, not stored: sniffing
/// would label arbitrary bytes `image/jpeg` and replace a usable photo
/// with data the client cannot render.
#[tokio::test]
async fn set_user_photo_rejects_non_image_content() {
    use base64::Engine as _;
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let set = |content: &str| {
        format!(
            "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{content}</m:Content></m:SetUserPhoto>"
        )
    };
    let resp = handle_set_user_photo(&state, &auth, &set(png)).await;
    let text = String::from_utf8_lossy(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

    let garbage = base64::engine::general_purpose::STANDARD.encode(b"hello");
    let resp = handle_set_user_photo(&state, &auth, &set(&garbage)).await;
    let text = String::from_utf8_lossy(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(
        text.contains("ErrorInvalidRequest"),
        "a non-image payload must be rejected: {text}"
    );

    // The previously stored photo survives the rejected write.
    let resp = handle_get_user_photo(
            &state,
            &auth,
            "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:SizeRequested></m:GetUserPhoto>",
        )
        .await;
    let text = String::from_utf8_lossy(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(
        text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
        "the rejected write must not replace the stored photo: {text}"
    );
}

/// `[MS-OXWSCONT]` types `SetUserPhotoResponse`/`GetUserPhotoResponse` as
/// response message types directly: `ResponseClass` on the ROOT element and
/// `ResponseCode` beneath it, with no `ResponseMessages` wrapper.
#[tokio::test]
async fn photo_responses_use_the_direct_schema_shape() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    let resp = handle_set_user_photo(
            &state,
            &auth,
            &format!(
                "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{png}</m:Content></m:SetUserPhoto>"
            ),
        )
        .await;
    let ok = String::from_utf8_lossy(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(
        ok.contains("<m:SetUserPhotoResponse")
            && ok.contains(r#"ResponseClass="Success""#)
            && !ok.contains("ResponseMessages"),
        "{ok}"
    );

    // The error path uses the same direct shape.
    let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>!!!not-base64!!!</m:Content></m:SetUserPhoto>",
        )
        .await;
    let err = String::from_utf8_lossy(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .to_string();
    assert!(
        err.contains(r#"<m:SetUserPhotoResponse"#)
            && err.contains(r#"ResponseClass="Error""#)
            && err.contains("<m:ResponseCode>ErrorInvalidRequest</m:ResponseCode>")
            && !err.contains("ResponseMessages"),
        "{err}"
    );
}

#[tokio::test]
async fn set_user_photo_rejects_another_users_address() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let resp = handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>someone-else@example.com</m:Email><m:Content>iVBORw0KGgo=</m:Content></m:SetUserPhoto>",
        )
        .await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("ErrorAccessDenied"), "{text}");
}

/// `<m:Content/>` is the SELF-CLOSING spelling of the empty element the
/// client uses to remove its photo. It must clear (not read as a missing
/// element), and the clear must be a TOMBSTONE: a later `GetUserPhoto`
/// must not re-seed the removed photo from the owner's contact.
#[tokio::test]
async fn set_user_photo_self_closing_content_clears_and_suppresses_contact_seed() {
    use axum::routing::any;

    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let vcard = format!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b1\r\nFN:Bob\r\nEMAIL:user@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:{png}\r\nEND:VCARD\r\n"
    );
    let multistatus = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:multistatus xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav">
  <d:response>
    <d:href>/dav/card/user/contacts/self.vcf</d:href>
    <d:propstat><d:prop>
      <d:getetag>"e1"</d:getetag>
      <card:address-data>{}</card:address-data>
    </d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  </d:response>
</d:multistatus>"#,
        vcard
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/{*path}",
        any(move || {
            let body = multistatus.clone();
            async move { body }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let text_of = |resp: Response| async move {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:GetUserPhoto>";

    // The contact photo resolves lazily (and seeds the store, owner path).
    let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
    assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");

    // A self-closing Content element clears the photo.
    let text = text_of(
        handle_set_user_photo(
            &state,
            &auth,
            "<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content/></m:SetUserPhoto>",
        )
        .await,
    )
    .await;
    assert!(text.contains(r#"ResponseClass="Success""#), "{text}");

    // The clear SURVIVES: the lazy contact seed must not resurrect it.
    let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
    assert!(
        text.contains("<m:HasChanged>false</m:HasChanged>"),
        "a cleared photo must stay cleared, got: {text}"
    );
    assert!(
        !text.contains(&format!("<m:PictureData>{png}</m:PictureData>")),
        "{text}"
    );

    // An explicit upload replaces the tombstone.
    let text = text_of(
            handle_set_user_photo(
                &state,
                &auth,
                &format!("<m:SetUserPhoto><m:Email>user@example.com</m:Email><m:Content>{png}</m:Content></m:SetUserPhoto>"),
            )
            .await,
        )
        .await;
    assert!(text.contains(r#"ResponseClass="Success""#), "{text}");
    let text = text_of(handle_get_user_photo(&state, &auth, get_body).await).await;
    assert!(text.contains("<m:HasChanged>true</m:HasChanged>"), "{text}");
}

/// A backend OUTAGE during the lazy contact-photo lookup must not be
/// reported as "this address has no photo": the client caches that answer.
/// The response is the retryable `ErrorServerBusy` operation error.
#[tokio::test]
async fn get_user_photo_contact_lookup_failure_is_retryable() {
    use axum::routing::any;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().route(
        "/{*path}",
        any(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let get_body = "<m:GetUserPhoto><m:Email>user@example.com</m:Email><m:SizeRequested>HR48x48</m:GetUserPhoto>";
    let resp = handle_get_user_photo(&state, &auth, get_body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("ErrorServerBusy"), "{text}");
    assert!(text.contains(r#"ResponseClass="Error""#), "{text}");
    assert!(
        !text.contains("<m:HasChanged>false</m:HasChanged>"),
        "{text}"
    );
}

#[tokio::test]
async fn install_and_uninstall_app_report_truthful_unsupported() {
    // No add-in store is configured: reporting Success would falsely claim a
    // state change. Both operations must answer a typed error instead. Per
    // [MS-OXWSCEXT] §3.1.4.5.1.2 / §3.1.4.6.1.2 the ResponseClass and a direct
    // <ResponseCode> child live on the operation response element ITSELF — there
    // is no <ResponseMessages> wrapper and no `*ResponseMessage` type.
    let install = response_body(super::handle_install_app().await).await;
    assert!(
        install.contains("ResponseClass=\"Error\"") && install.contains("ErrorNotSupported"),
        "InstallApp must not report success, got: {install}"
    );
    assert!(
        install.contains(r#"<m:InstallAppResponse "#) && install.contains("<m:ResponseCode>"),
        "InstallAppResponse must carry ResponseClass + a direct ResponseCode: {install}"
    );
    assert!(
        !install.contains("<m:ResponseMessages>") && !install.contains("InstallAppResponseMessage"),
        "InstallApp has no ResponseMessages wrapper / *ResponseMessage type: {install}"
    );
    let uninstall = response_body(super::handle_uninstall_app().await).await;
    assert!(
        uninstall.contains("ResponseClass=\"Error\"") && uninstall.contains("ErrorNotSupported"),
        "UninstallApp must not report success, got: {uninstall}"
    );
    assert!(
        uninstall.contains(r#"<m:UninstallAppResponse "#) && uninstall.contains("<m:ResponseCode>"),
        "UninstallAppResponse must carry ResponseClass + a direct ResponseCode: {uninstall}"
    );
    assert!(
        !uninstall.contains("<m:ResponseMessages>")
            && !uninstall.contains("UninstallAppResponseMessage"),
        "UninstallApp has no ResponseMessages wrapper / *ResponseMessage type: {uninstall}"
    );
    insta::assert_snapshot!("install_app_unsupported", install);
    insta::assert_snapshot!("uninstall_app_unsupported", uninstall);
}

#[tokio::test]
async fn upload_items_reports_truthful_unsupported() {
    let auth = meeting_auth();
    let text = response_body(crate::ews_folder_ops::handle_upload_items(&auth).await).await;
    assert!(
        text.contains("ResponseClass=\"Error\"") && text.contains("ErrorNotSupported"),
        "UploadItems must not report success, got: {text}"
    );
}

#[tokio::test]
async fn export_items_without_ids_is_invalid_request() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let body = r#"<m:ExportItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ItemIds/></m:ExportItems>"#;
    let text =
        response_body(crate::ews_folder_ops::handle_export_items(&state, &auth, body).await).await;
    assert!(
        text.contains("ErrorInvalidRequest"),
        "an empty ItemIds must be a request error, got: {text}"
    );
}

#[tokio::test]
async fn export_items_fails_closed_when_backend_is_unreachable() {
    // The backend is unreachable (127.0.0.1:1). ExportItems must not fabricate
    // an empty/successful export — a migration that silently drops items is
    // worse than a retryable error.
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let body = r#"<m:ExportItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ItemIds><t:ItemId Id="em-abc"/></m:ItemIds></m:ExportItems>"#;
    let text =
        response_body(crate::ews_folder_ops::handle_export_items(&state, &auth, body).await).await;
    assert!(
        text.contains("ErrorServerBusy"),
        "a backend outage must be retryable, got: {text}"
    );
    assert!(
        !text.contains("ResponseClass=\"Success\""),
        "a failed export must not report success, got: {text}"
    );
}

#[test]
fn export_budget_boundaries() {
    use crate::ews_folder_ops::{
        ExportBudget, MAX_EXPORT_ITEM_BYTES, MAX_EXPORT_TOTAL_ENCODED_BYTES, export_budget,
    };
    assert_eq!(export_budget(0, 0), ExportBudget::Fits);
    // Per-item ceiling: exactly at the cap fits, one byte past is too large.
    assert_eq!(export_budget(MAX_EXPORT_ITEM_BYTES, 0), ExportBudget::Fits);
    assert_eq!(
        export_budget(MAX_EXPORT_ITEM_BYTES + 1, 0),
        ExportBudget::ItemTooLarge
    );
    // Total ceiling: 3 bytes encode to 4 base64 bytes.
    let four = 4;
    assert_eq!(
        export_budget(3, MAX_EXPORT_TOTAL_ENCODED_BYTES - four),
        ExportBudget::Fits
    );
    assert_eq!(
        export_budget(3, MAX_EXPORT_TOTAL_ENCODED_BYTES - four + 1),
        ExportBudget::TotalExceeded
    );
}

#[tokio::test]
async fn export_items_rejects_more_than_the_item_cap() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let mut ids = String::new();
    for n in 0..=crate::ews_folder_ops::MAX_EXPORT_ITEMS {
        let _ = std::fmt::Write::write_fmt(&mut ids, format_args!("<t:ItemId Id=\"em-{n}\"/>"));
    }
    let body = format!(
        r#"<m:ExportItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ItemIds>{ids}</m:ItemIds></m:ExportItems>"#
    );
    let text =
        response_body(crate::ews_folder_ops::handle_export_items(&state, &auth, &body).await).await;
    assert!(
        text.contains("ErrorInvalidRequest"),
        "a request above the item cap must be rejected, got: {text}"
    );
    insta::assert_snapshot!("export_items_over_cap_error", text);
}

/// A successful ExportItems must carry the raw RFC 5322 message (including
/// attachment bytes) in the item XML's `<t:MimeContent>`, and use the messages
/// namespace `m:ItemId` (not the types namespace `t:ItemId`). Without the MIME
/// the export is metadata-only and a later UploadItems loses attachments.
#[tokio::test]
async fn export_items_carries_the_raw_mime_and_uses_the_messages_item_id() {
    use axum::routing::{get, post};
    use base64::Engine;
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    const MIME: &[u8] = b"Subject: hello\r\nFrom: s@example.com\r\n\r\nBody\r\n";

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
            let result = match name {
                "Email/get" => {
                    // Echo the REQUESTED ids (a faithful Email/get); a fixed id
                    // would make `get_email_strict`'s requested-id selection
                    // report every other id as absent.
                    let requested: Vec<String> = call
                        .get(1)
                        .and_then(|a| a.get("ids"))
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_else(|| vec!["m1".to_string()]);
                    let list: Vec<Value> = requested
                        .iter()
                        .map(|id| {
                            json!({
                                "id": id,
                                "blobId": "b1",
                                "threadId": "t1",
                                "mailboxIds": {"mbx-inbox": true},
                                "keywords": {},
                                "subject": "hello",
                                "from": [{"name": "S", "email": "s@example.com"}],
                                "to": [{"name": "R", "email": "r@example.com"}],
                                "receivedAt": "2026-11-10T12:00:00Z",
                                "sentAt": "2026-11-10T12:00:00Z",
                                "size": 10,
                                "preview": "hi",
                                "hasAttachment": false
                            })
                        })
                        .collect();
                    json!({"accountId": "a", "state": "S1", "list": list})
                }
                _ => json!({"accountId": "a"}),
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

    async fn download() -> axum::response::Response {
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "message/rfc822")
            .body(axum::body::Body::from(MIME))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .route("/download/{account}/{blob}", get(download))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let body = r#"<m:ExportItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ItemIds><t:ItemId Id="em-m1"/></m:ItemIds></m:ExportItems>"#;
    let text = response_body(
        crate::ews_folder_ops::handle_export_items(&state, &meeting_auth(), body).await,
    )
    .await;
    assert!(
        text.contains("ResponseClass=\"Success\""),
        "a served item must export successfully, got: {text}"
    );
    assert!(
        text.contains("<m:ItemId Id=\"em-m1\""),
        "the ItemId must be in the messages namespace (m:), got: {text}"
    );
    assert!(
        !text.contains("<t:ItemId Id=\"em-m1\""),
        "the ItemId must NOT be in the types namespace, got: {text}"
    );

    // Decode the outer base64 (<m:Data> = base64(item XML)) and assert the raw
    // MIME is carried (base64) in <t:MimeContent>.
    let data_start = text.find("<m:Data>").expect("Data element") + "<m:Data>".len();
    let data_end = text[data_start..]
        .find("</m:Data>")
        .map(|i| data_start + i)
        .expect("Data close");
    let item_xml = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(&text[data_start..data_end])
            .expect("outer base64 decodes"),
    )
    .expect("item XML utf8");
    let mime_b64 = base64::engine::general_purpose::STANDARD.encode(MIME);
    assert!(
        item_xml.contains(&mime_b64),
        "the export must carry the raw MIME bytes (base64) in MimeContent; item XML: {item_xml}"
    );
    insta::assert_snapshot!("export_items_success", text);

    // At the cap (MAX_EXPORT_ITEMS = 100) every item exports successfully; the
    // 101-item rejection is covered by export_items_rejects_more_than_the_item_cap.
    let mut ids = String::new();
    for n in 0..crate::ews_folder_ops::MAX_EXPORT_ITEMS {
        let _ = std::fmt::Write::write_fmt(&mut ids, format_args!("<t:ItemId Id=\"em-m{n}\"/>"));
    }
    let body = format!(
        r#"<m:ExportItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ItemIds>{ids}</m:ItemIds></m:ExportItems>"#
    );
    let text = response_body(
        crate::ews_folder_ops::handle_export_items(&state, &meeting_auth(), &body).await,
    )
    .await;
    assert_eq!(
        text.matches("ResponseClass=\"Success\"").count(),
        crate::ews_folder_ops::MAX_EXPORT_ITEMS,
        "all items must export successfully at the cap"
    );
    assert!(
        !text.contains("ResponseClass=\"Error\""),
        "a full at-cap export must not contain per-item errors"
    );
}

/// ExportItems must distinguish an EXPLICIT `notFound` (the item is gone →
/// per-item `ErrorItemNotFound`) from a response that does not account for the
/// id (a live item could still exist → retryable `ErrorServerBusy`). The old
/// `get_email` collapsed both to `Ok(None)` and reported the latter as missing,
/// which makes an export client skip a live item.
#[tokio::test]
async fn export_items_distinguishes_explicit_not_found_from_unaccounted() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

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
            let id = call
                .get(1)
                .and_then(|a| a.get("ids"))
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let result = match name {
                "Email/get" => match id {
                    // Explicit absence: listed in notFound.
                    "m-missing" => {
                        json!({"accountId": "a", "state": "S1", "list": [], "notFound": ["m-missing"]})
                    }
                    // Unaccounted: empty list AND no notFound.
                    "m-ghost" => json!({"accountId": "a", "state": "S1", "list": []}),
                    // A live, decodable row.
                    _ => json!({"accountId": "a", "state": "S1", "list": [{
                        "id": "m1", "blobId": "b1", "threadId": "t1",
                        "mailboxIds": {"mbx-inbox": true}, "keywords": {},
                        "subject": "hello", "from": [{"name": "S", "email": "s@example.com"}],
                        "to": [{"name": "R", "email": "r@example.com"}],
                        "receivedAt": "2026-11-10T12:00:00Z", "sentAt": "2026-11-10T12:00:00Z",
                        "size": 10, "preview": "hi", "hasAttachment": false
                    }]}),
                },
                _ => json!({"accountId": "a"}),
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

    async fn download() -> axum::response::Response {
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "message/rfc822")
            .body(axum::body::Body::from(
                b"Subject: hi\r\n\r\nBody\r\n".as_slice(),
            ))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let ctl = Ctl { base: base.clone() };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .route("/download/{account}/{blob}", get(download))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let export = |id: &str| {
        format!(
            r#"<m:ExportItems xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:ItemIds><t:ItemId Id="{id}"/></m:ItemIds></m:ExportItems>"#
        )
    };

    // Explicit notFound → per-item ErrorItemNotFound.
    let text = response_body(
        crate::ews_folder_ops::handle_export_items(
            &state,
            &meeting_auth(),
            &export("em-m-missing"),
        )
        .await,
    )
    .await;
    assert!(
        text.contains("ErrorItemNotFound"),
        "an explicit notFound must be a per-item missing result, got: {text}"
    );

    // Unaccounted id (no list row, no notFound) → retryable server error.
    let text = response_body(
        crate::ews_folder_ops::handle_export_items(&state, &meeting_auth(), &export("em-m-ghost"))
            .await,
    )
    .await;
    assert!(
        text.contains("ErrorServerBusy"),
        "an unaccounted id must fail closed retryable, got: {text}"
    );
    assert!(
        !text.contains("ErrorItemNotFound"),
        "an unaccounted id must NOT be reported as missing, got: {text}"
    );

    // Control: a live row still exports successfully.
    let text = response_body(
        crate::ews_folder_ops::handle_export_items(&state, &meeting_auth(), &export("em-m1")).await,
    )
    .await;
    assert!(
        text.contains("ResponseClass=\"Success\""),
        "a live row must export, got: {text}"
    );
}

/// The aggregate export budget caps the MIME download BEFORE it happens: when
/// the budget is exhausted the cap is `None`, so the handler reports a per-item
/// size error without fetching a blob it would only discard.
#[test]
fn export_fetch_cap_stops_before_downloading_when_budget_is_exhausted() {
    use crate::ews_folder_ops::{MAX_EXPORT_TOTAL_ENCODED_BYTES, export_fetch_cap};
    const MAX_MIME: usize = 34 * 1024 * 1024;
    // Fresh budget: the cap is the per-message MIME max.
    assert_eq!(export_fetch_cap(0, MAX_MIME), Some(MAX_MIME));
    // Partly used: the cap is the REMAINING budget when it is smaller.
    assert_eq!(
        export_fetch_cap(MAX_EXPORT_TOTAL_ENCODED_BYTES - 10, MAX_MIME),
        Some(10)
    );
    // Exhausted (or over): None → do not download.
    assert_eq!(
        export_fetch_cap(MAX_EXPORT_TOTAL_ENCODED_BYTES, MAX_MIME),
        None
    );
    assert_eq!(
        export_fetch_cap(MAX_EXPORT_TOTAL_ENCODED_BYTES + 1, MAX_MIME),
        None
    );
}

/// `ews_message_xml_upper_bound` must bound the ACTUAL render (the guard is only
/// valid if it is never below the true size), including when a value expands
/// under XML escaping.
#[test]
fn ews_message_xml_upper_bound_covers_the_render() {
    use crate::email::{ews_message_xml_upper_bound, render_jmap_email_as_ews_message_with_mime};
    use crate::jmap::{JmapEmail, JmapEmailAddress};

    let email = JmapEmail {
        id: Some("m1".to_string()),
        blob_id: Some("b1".to_string()),
        thread_id: Some("t1".to_string()),
        mailbox_ids: None,
        keywords: None,
        subject: Some("<&>\"'".repeat(50)),
        from: Some(vec![JmapEmailAddress {
            name: Some("<&>".to_string()),
            email: Some("s@example.com".to_string()),
        }]),
        to: None,
        cc: None,
        bcc: None,
        received_at: Some("2026-11-10T12:00:00Z".to_string()),
        sent_at: Some("2026-11-10T12:00:00Z".to_string()),
        size: Some(10),
        preview: Some("<&>".repeat(100)),
        has_attachment: Some(false),
        body_values: None,
        text_body: None,
        html_body: None,
        attachments: None,
        message_id: None,
        in_reply_to: None,
        references: None,
        header_raw: Some("<&>".repeat(100)),
        ..Default::default()
    };
    let mime = vec![b'x'; 4096];
    let rendered = render_jmap_email_as_ews_message_with_mime(&email, "em-m1", "ck", Some(&mime));
    let bound = ews_message_xml_upper_bound(&email, "em-m1", "ck", mime.len());
    assert!(
        bound >= rendered.len(),
        "the bound ({bound}) must cover the render ({}); otherwise the pre-render guard is unsound",
        rendered.len()
    );
}

// --- ADDITIONAL_TESTS.md B3: GetUserConfiguration (WorkHours + CategoryList) ---

/// Spawn a JMAP stub serving `Email/query` + `Email/get` for the category-list
/// derivation. `keywords_by_id` maps an email id to its keyword set; the stub
/// answers exactly the requested ids, so a batch of 500 is exercised for real.
async fn spawn_category_stub(
    ids: Vec<String>,
    keywords_by_id: std::collections::HashMap<String, Vec<&'static str>>,
    fail_query: bool,
    ignore_limit: bool,
) -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        ids: Vec<String>,
        keywords: std::collections::HashMap<String, Vec<&'static str>>,
        fail_query: bool,
        ignore_limit: bool,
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

    async fn api(
        axum::Extension(ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
                "Email/query" => {
                    if ctl.fail_query {
                        responses.push(json!([
                            "error",
                            {"type": "serverFail", "description": "backend down"},
                            cid
                        ]));
                        continue;
                    }
                    // Honour `position`/`limit` like a real backend: a caller
                    // that shrinks its scan window must actually see fewer
                    // messages, or a limit regression goes unnoticed.
                    let args = call.get(1).cloned().unwrap_or(Value::Null);
                    let position =
                        args.get("position").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let limit = if ctl.ignore_limit {
                        ctl.ids.len()
                    } else {
                        args.get("limit")
                            .and_then(Value::as_u64)
                            .map_or(ctl.ids.len(), |l| l as usize)
                    };
                    let page: Vec<Value> = ctl
                        .ids
                        .iter()
                        .skip(position)
                        .take(limit)
                        .cloned()
                        .map(Value::String)
                        .collect();
                    json!({"accountId": "a", "ids": page, "total": ctl.ids.len()})
                }
                "Email/get" => {
                    let requested = call
                        .get(1)
                        .and_then(|v| v.get("ids"))
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let list: Vec<Value> = requested
                        .iter()
                        .filter_map(|id| id.as_str())
                        .map(|id| {
                            let mut keywords = serde_json::Map::new();
                            for kw in ctl.keywords.get(id).cloned().unwrap_or_default() {
                                keywords.insert(kw.to_string(), json!(true));
                            }
                            json!({"id": id, "keywords": keywords})
                        })
                        .collect();
                    json!({"accountId": "a", "list": list, "notFound": []})
                }
                other => {
                    responses.push(json!([
                        "error",
                        {"type": "unknownMethod", "description": other},
                        cid
                    ]));
                    continue;
                }
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({"methodResponses": responses, "sessionState": "s"})).into_response()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(Ctl {
            base: base.clone(),
            ids,
            keywords: keywords_by_id,
            fail_query,
            ignore_limit,
        }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    base
}

/// B3: a `Email/get` that returns FEWER rows than it was asked for must be a
/// typed error, never a partial master list (the client treats the served list
/// as authoritative and can drop the missing categories).
#[tokio::test]
async fn category_list_fails_closed_when_email_get_drops_a_row() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let base_for_session = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            get(move || {
                let base = base_for_session.clone();
                async move {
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
            }),
        )
        .route(
            "/",
            post(|body: String| async move {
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
                        "Email/query" => json!({
                            "accountId": "a",
                            "ids": ["m0", "m1"],
                            "total": 2
                        }),
                        // Drops m1: an incomplete batch.
                        "Email/get" => json!({
                            "accountId": "a",
                            "list": [{"id": "m0", "keywords": {"Red": true}}],
                            "notFound": []
                        }),
                        _ => json!({"type": "unknownMethod"}),
                    };
                    responses.push(json!([name, result, cid]));
                }
                axum::Json(json!({"methodResponses": responses, "sessionState": "s"}))
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let state = category_test_state(&base).await;
    let auth = meeting_auth();
    let err = super::collect_jmap_category_labels(&state, &auth)
        .await
        .expect_err("a dropped Email/get row must fail the scan");
    assert!(
        err.to_string().contains("returned 1 of 2"),
        "the error must name the shortfall: {err}"
    );
}

/// A backend that IGNORES `Email/query.limit` must not be able to grow the
/// scan: `ids.len() > CATEGORY_SCAN_MAX_EMAILS` is a typed error BEFORE any
/// `Email/get`, so the documented "one query + two get batches" bound holds
/// even against a hostile/misbehaving backend. Mutation caught: dropping the
/// guard fetches every returned id (and publishes a sample the code never
/// promised).
#[tokio::test]
async fn category_list_refuses_a_backend_that_ignores_the_scan_limit() {
    let ids: Vec<String> = (0..1001).map(|i| format!("m{i}")).collect();
    let mut keywords = std::collections::HashMap::new();
    keywords.insert("m0".to_string(), vec!["Label"]);
    let base = spawn_category_stub(ids, keywords, false, true).await;
    let state = category_test_state(&base).await;
    let auth = meeting_auth();

    let err = super::collect_jmap_category_labels(&state, &auth)
        .await
        .expect_err("an oversized Email/query page must fail closed");
    assert!(
        err.to_string().contains("returned 1001 ids"),
        "the error must name the oversized page: {err}"
    );
}

/// B3: the scan window is exactly `CATEGORY_SCAN_MAX_EMAILS`. The stub now
/// honours `Email/query.limit`, so this pins the boundary: the 1,000th message
/// is scanned and the 1,001st is not. Mutation caught: shrinking the limit, or
/// a stub that ignores it.
#[tokio::test]
async fn category_list_stops_at_the_scan_limit() {
    let ids: Vec<String> = (0..1001).map(|i| format!("m{i}")).collect();
    let mut keywords = std::collections::HashMap::new();
    keywords.insert("m999".to_string(), vec!["AtLimit"]);
    keywords.insert("m1000".to_string(), vec!["BeyondLimit"]);
    let base = spawn_category_stub(ids, keywords, false, false).await;
    let state = category_test_state(&base).await;
    let auth = meeting_auth();

    let resp = handle_get_user_configuration(
        &state,
        &auth,
        &user_config_body("CategoryList", "msgfolderroot"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    assert!(
        text.contains("AtLimit"),
        "the last message INSIDE the window must be scanned: {text}"
    );
    assert!(
        !text.contains("BeyondLimit"),
        "a message past the scan window must not be read: {text}"
    );
}

async fn category_test_state(jmap_base: &str) -> Arc<crate::models::AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: jmap_base.to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
}

fn user_config_body(name: &str, distinguished: &str) -> String {
    format!(
        r#"<m:GetUserConfiguration><m:UserConfigurationName Name="{name}"><t:DistinguishedFolderId Id="{distinguished}" /></m:UserConfigurationName></m:GetUserConfiguration>"#
    )
}

/// Decode the `WorkHours` `ByteArray` value out of the response dictionary.
fn work_hours_xml(response: &str) -> String {
    // The ByteArray TYPE marker precedes the encoded value; the DictionaryKey
    // also carries a `<t:Value>WorkHours</t:Value>`, so start after the marker.
    let type_at = response
        .find("<t:Type>ByteArray</t:Type>")
        .unwrap_or_else(|| panic!("WorkHours is stored as a ByteArray: {response}"));
    let rest = &response[type_at..];
    let marker = "<t:Value>";
    let value_at = rest
        .find(marker)
        .unwrap_or_else(|| panic!("no value in {rest}"));
    let start = value_at + marker.len();
    let end = rest[start..]
        .find("</t:Value>")
        .unwrap_or_else(|| panic!("unterminated value in {rest}"));
    let encoded = &rest[start..start + end];
    let bytes = STANDARD
        .decode(encoded.trim())
        .unwrap_or_else(|e| panic!("WorkHours is base64: {e}"));
    String::from_utf8(bytes).expect("WorkHours XML is UTF-8")
}

/// B3: the reported working hours are a REAL `WorkingHours` block in the
/// Exchange `ByteArray` form, and the window does not drift: the time-zone
/// bias and the daylight bias are both zero, so 08:00–17:00 means the same
/// instant all year (a non-zero daylight bias would shift the window by ±60m
/// for part of the year without any DST rule to say when).
#[tokio::test]
async fn work_hours_block_is_a_timezone_stable_window() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let resp =
        handle_get_user_configuration(&state, &auth, &user_config_body("WorkHours", "calendar"))
            .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    assert!(text.contains("ResponseClass=\"Success\""), "{text}");

    let xml = work_hours_xml(&text);
    assert!(
        xml.contains("<t:WorkingHours"),
        "not a WorkingHours block: {xml}"
    );
    assert!(
        xml.contains("<t:StartTimeInMinutes>480</t:StartTimeInMinutes>"),
        "08:00 is minute 480: {xml}"
    );
    assert!(
        xml.contains("<t:EndTimeInMinutes>1020</t:EndTimeInMinutes>"),
        "17:00 is minute 1020: {xml}"
    );
    assert!(
        xml.contains("<t:DayOfWeek>Monday Tuesday Wednesday Thursday Friday</t:DayOfWeek>"),
        "the work week is Mon–Fri: {xml}"
    );
    // Bias 0 for the zone AND for both seasonal rules: no drift.
    let zero_biases = xml.matches("<t:Bias>0</t:Bias>").count();
    assert_eq!(
        zero_biases, 3,
        "the zone and both seasonal rules must carry bias 0: {xml}"
    );
    assert!(
        !xml.contains("<t:Bias>-60</t:Bias>") && !xml.contains("<t:Bias>60</t:Bias>"),
        "no daylight offset may shift the reported window: {xml}"
    );
}

/// B3: the master category list is the account's real labels, derived across
/// the WHOLE bounded scan window — a label that only appears on the 550th
/// newest message is still reported (the pre-B3 sample read only the first
/// 200 messages, so it was silently dropped). Mutation caught: restoring the
/// single 200-message `query_emails` page.
#[tokio::test]
async fn category_list_covers_the_bounded_scan_window() {
    let ids: Vec<String> = (0..600).map(|i| format!("m{i}")).collect();
    let mut keywords = std::collections::HashMap::new();
    keywords.insert("m0".to_string(), vec!["$seen", "Red"]);
    keywords.insert("m550".to_string(), vec!["Blue"]);
    let base = spawn_category_stub(ids, keywords, false, false).await;
    let state = category_test_state(&base).await;
    let auth = meeting_auth();

    let resp = handle_get_user_configuration(
        &state,
        &auth,
        &user_config_body("CategoryList", "msgfolderroot"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let text = response_body(resp).await;
    assert!(text.contains("<t:Type>StringArray</t:Type>"), "{text}");
    assert!(
        text.contains("<t:Value>Blue,Red</t:Value>"),
        "both labels, sorted and comma-joined, and no $-system keyword: {text}"
    );
}

/// A retained-label set EXACTLY at `CATEGORY_SCAN_MAX_LABEL_BYTES` is served:
/// the ceiling is `>`, so the maximum legitimate set must survive. A `>`→`>=`
/// mutation silently refuses it (the client would then be told its categories
/// are gone), which the one-past refusal test alone cannot see.
#[tokio::test]
async fn category_list_retained_bytes_are_exact_at_the_ceiling() {
    let at_limit: &'static str = Box::leak(
        "x".repeat(super::CATEGORY_SCAN_MAX_LABEL_BYTES)
            .into_boxed_str(),
    );
    let ids = vec!["m0".to_string()];
    let mut keywords = std::collections::HashMap::new();
    keywords.insert("m0".to_string(), vec![at_limit]);
    let base = spawn_category_stub(ids, keywords, false, false).await;
    let state = category_test_state(&base).await;
    let auth = meeting_auth();

    let resp = handle_get_user_configuration(
        &state,
        &auth,
        &user_config_body("CategoryList", "msgfolderroot"),
    )
    .await;
    let text = response_body(resp).await;
    assert!(
        text.contains("ResponseClass=\"Success\""),
        "an at-ceiling label set is legitimate and must be served: {text}"
    );
    assert!(
        text.contains(&format!("<t:Value>{at_limit}</t:Value>")),
        "the at-ceiling label must be returned intact"
    );
}

/// A single attacker-authored keyword longer than the retained-label ceiling
/// must fail the read closed: a bounded email COUNT does not bound the labels,
/// so the union is bounded as it is built. Mutation caught: retaining every
/// label without a byte budget (the accumulated set grows with the sender's
/// keyword data, not with the sample size).
#[tokio::test]
async fn category_list_retained_bytes_are_bounded() {
    let huge: &'static str = Box::leak(
        "x".repeat(super::CATEGORY_SCAN_MAX_LABEL_BYTES + 1)
            .into_boxed_str(),
    );
    let ids = vec!["m0".to_string()];
    let mut keywords = std::collections::HashMap::new();
    keywords.insert("m0".to_string(), vec![huge]);
    let base = spawn_category_stub(ids, keywords, false, false).await;
    let state = category_test_state(&base).await;
    let auth = meeting_auth();

    let resp = handle_get_user_configuration(
        &state,
        &auth,
        &user_config_body("CategoryList", "msgfolderroot"),
    )
    .await;
    let text = response_body(resp).await;
    assert!(
        text.contains("ResponseClass=\"Error\""),
        "an over-budget label set must fail closed, got: {text}"
    );
    assert!(
        !text.contains(&"x".repeat(1024)),
        "no over-budget label may be served: {text}"
    );
}

/// B3: a backend FAILURE while deriving the category list is a typed error,
/// never an empty list. An empty `StringArray` (or no entry at all) under
/// `NoError` tells the client its categories are gone.
#[tokio::test]
async fn category_list_backend_error_is_never_an_empty_list() {
    let base = spawn_category_stub(Vec::new(), std::collections::HashMap::new(), true, false).await;
    let state = category_test_state(&base).await;
    let auth = meeting_auth();

    let resp = handle_get_user_configuration(
        &state,
        &auth,
        &user_config_body("CategoryList", "msgfolderroot"),
    )
    .await;
    let text = response_body(resp).await;
    assert!(
        text.contains("ResponseClass=\"Error\"") && text.contains("ErrorInternalServerError"),
        "a backend failure must be an error response, got: {text}"
    );
    assert!(
        !text.contains("ResponseClass=\"Success\""),
        "a failed derivation must not be reported as success: {text}"
    );
}

/// B3: an account with no labels genuinely answers an EMPTY dictionary (the
/// spec's "no object stored" shape) under `NoError` — the empty answer must
/// stay distinguishable from the failure above.
#[tokio::test]
async fn category_list_with_no_labels_is_an_empty_dictionary() {
    let ids: Vec<String> = (0..3).map(|i| format!("m{i}")).collect();
    let mut keywords = std::collections::HashMap::new();
    keywords.insert("m0".to_string(), vec!["$seen"]);
    let base = spawn_category_stub(ids, keywords, false, false).await;
    let state = category_test_state(&base).await;
    let auth = meeting_auth();

    let resp = handle_get_user_configuration(
        &state,
        &auth,
        &user_config_body("CategoryList", "msgfolderroot"),
    )
    .await;
    let text = response_body(resp).await;
    assert!(text.contains("ResponseClass=\"Success\""), "{text}");
    assert!(
        !text.contains("StringArray"),
        "system keywords are not user categories: {text}"
    );
    assert!(text.contains("<t:Dictionary></t:Dictionary>"), "{text}");
}

/// B3: a stored configuration object wins over the derived default and its
/// ChangeKey is reported, so a value written by one client is read back by the
/// next (cross-client persistence) instead of being replaced by the default.
#[tokio::test]
async fn stored_user_configuration_is_returned_verbatim_with_its_change_key() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let stored = "<t:DictionaryEntry><t:DictionaryKey><t:Type>String</t:Type><t:Value>WorkHours</t:Value></t:DictionaryKey><t:DictionaryValue><t:Type>ByteArray</t:Type><t:Value>STOREJPMC</t:Value></t:DictionaryValue></t:DictionaryEntry>";
    // Written twice so the reported ChangeKey is the ROW version (2), which
    // the static synthetic default (1) cannot masquerade as.
    state
        .storage
        .put_user_config(
            "user@example.com",
            "calendar",
            "WorkHours",
            Some(stored),
            None,
            None,
        )
        .await
        .expect("store configuration");
    let version = state
        .storage
        .put_user_config(
            "user@example.com",
            "calendar",
            "WorkHours",
            Some(stored),
            None,
            None,
        )
        .await
        .expect("rewrite configuration");
    assert_eq!(version, 2, "the row version must bump on a rewrite");

    let resp =
        handle_get_user_configuration(&state, &auth, &user_config_body("WorkHours", "calendar"))
            .await;
    let text = response_body(resp).await;
    assert!(
        text.contains("STOREJPMC"),
        "the stored object must be served, not the derived default: {text}"
    );
    assert!(
        !text.contains("Monday Tuesday"),
        "the derived default must not override a stored object: {text}"
    );
    assert!(
        text.contains("ChangeKey=\"2\""),
        "a stored object's ChangeKey is its row version, not the static default: {text}"
    );
}

/// B3: a NON-UTC / DST working-hours block written through the real
/// SetUserConfiguration handler is persisted and read back verbatim by
/// GetUserConfiguration, so a calendar client configured for a non-UTC zone
/// keeps its hours across clients instead of being reset to the gateway's
/// documented UTC default. (The object lives in the mailbox store; the RESTART
/// half of that claim is covered by
/// `tests/persistence_durability.rs::restart_preserves_ews_user_configuration`,
/// not by this in-memory round trip.)
#[tokio::test]
async fn set_user_configuration_round_trips_a_non_utc_work_hours_block() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();

    // Central-European style window: a -60 minute zone bias with a -60 minute
    // daylight bias (i.e. UTC+1 in winter, UTC+2 in summer), 09:00-18:00 local.
    let non_utc_xml = r#"<t:WorkingHours xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><t:TimeZone><t:Bias>-60</t:Bias><t:StandardTime><t:Bias>0</t:Bias><t:Time>03:00:00</t:Time><t:DayOrder>5</t:DayOrder><t:Month>10</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:StandardTime><t:DaylightTime><t:Bias>-60</t:Bias><t:Time>02:00:00</t:Time><t:DayOrder>5</t:DayOrder><t:Month>3</t:Month><t:DayOfWeek>Sunday</t:DayOfWeek></t:DaylightTime></t:TimeZone><t:WorkingPeriodArray><t:WorkingPeriod><t:DayOfWeek>Monday Tuesday Wednesday Thursday Friday</t:DayOfWeek><t:StartTimeInMinutes>540</t:StartTimeInMinutes><t:EndTimeInMinutes>1080</t:EndTimeInMinutes></t:WorkingPeriod></t:WorkingPeriodArray></t:WorkingHours>"#;
    let encoded = STANDARD.encode(non_utc_xml.as_bytes());
    let dictionary = format!(
        r#"<t:DictionaryEntry><t:DictionaryKey><t:Type>String</t:Type><t:Value>WorkHours</t:Value></t:DictionaryKey><t:DictionaryValue><t:Type>ByteArray</t:Type><t:Value>{encoded}</t:Value></t:DictionaryValue></t:DictionaryEntry>"#
    );
    let set_body = format!(
        r#"<m:SetUserConfiguration xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"><m:UserConfiguration><t:UserConfigurationName Name="WorkHours"><t:DistinguishedFolderId Id="calendar" /></t:UserConfigurationName><t:Dictionary>{dictionary}</t:Dictionary></m:UserConfiguration></m:SetUserConfiguration>"#
    );

    let set_resp = crate::ews_folder_ops::handle_set_user_configuration(
        &state,
        &auth,
        &set_body,
        EwsAction::SetUserConfiguration,
    )
    .await;
    assert_eq!(set_resp.status(), StatusCode::OK);
    let set_text = response_body(set_resp).await;
    assert!(
        set_text.contains("ResponseClass=\"Success\""),
        "the write must succeed: {set_text}"
    );

    let get_resp =
        handle_get_user_configuration(&state, &auth, &user_config_body("WorkHours", "calendar"))
            .await;
    let get_text = response_body(get_resp).await;
    let stored = work_hours_xml(&get_text);
    assert_eq!(
        stored, non_utc_xml,
        "the stored non-UTC block must be served verbatim: {get_text}"
    );
    assert!(
        stored.contains("<t:Bias>-60</t:Bias>"),
        "the non-UTC zone bias must survive: {stored}"
    );
    assert!(
        stored.contains("<t:StartTimeInMinutes>540</t:StartTimeInMinutes>"),
        "the local 09:00 window must survive: {stored}"
    );
    assert!(
        !get_text.contains("<t:StartTimeInMinutes>480</t:StartTimeInMinutes>"),
        "the UTC default must not replace a stored object: {get_text}"
    );
}

/// B3: a name the gateway cannot derive is answered as an empty dictionary
/// under `NoError` (the documented "no object stored" shape), NOT as a
/// fabricated value and NOT as an error.
#[tokio::test]
async fn unknown_configuration_name_is_an_empty_dictionary() {
    let state = meeting_test_state().await;
    let auth = meeting_auth();
    let resp = handle_get_user_configuration(
        &state,
        &auth,
        &user_config_body("SomeClientAddIn", "msgfolderroot"),
    )
    .await;
    let text = response_body(resp).await;
    assert!(text.contains("ResponseClass=\"Success\""), "{text}");
    assert!(text.contains("<t:Dictionary></t:Dictionary>"), "{text}");
}

/// B6: a partial EWS `UpdateItem` must NEVER write a blank template over an
/// event it could not read. Mutation caught: the old `None` fallback built a
/// mostly-default item (start = now, empty subject/description) and persisted
/// it, erasing every field the update did not name.
///
/// `Unavailable` (a backend error) is a retryable `ErrorServerBusy` with NO
/// write; `Gone` (an authoritative `notFound`) is `ErrorItemNotFound`, also
/// with no write.
#[tokio::test]
async fn update_item_fails_closed_when_the_stored_event_cannot_be_loaded() {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GetMode {
        BackendError,
        NotFound,
    }

    #[derive(Clone)]
    struct Ctl {
        base: String,
        mode: GetMode,
        set_calls: StdArc<AtomicUsize>,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({
            "apiUrl": ctl.base,
            "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
            "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
            "eventSourceUrl": format!("{}/eventsource", ctl.base),
            "state": "s",
            "username": "user@example.com",
            "accounts": { "a": { "name": "user@example.com", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {} } },
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "a",
                "urn:ietf:params:jmap:calendars": "a"
            },
            "capabilities": { "urn:ietf:params:jmap:calendars": {} }
        }))
    }

    /// One JMAP method response for the stub, with the declared return type
    /// making the pushed value's type explicit.
    fn method_response(name: &str, mode: GetMode, id: &str) -> serde_json::Value {
        match (name, mode) {
            ("CalendarEvent/get", GetMode::BackendError) => {
                serde_json::json!(["error", { "type": "serverFail" }, id])
            }
            ("CalendarEvent/get", _) => serde_json::json!([
                "CalendarEvent/get",
                { "accountId": "a", "list": [], "notFound": ["e1"] },
                id
            ]),
            _ => serde_json::json!([
                name,
                { "accountId": "a", "created": {}, "updated": {}, "destroyed": [] },
                id
            ]),
        }
    }

    async fn api(
        axum::Extension(ctl): axum::Extension<Ctl>,
        axum::Json(req): axum::Json<serde_json::Value>,
    ) -> Response {
        let mut responses = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|c| c.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
            if name == "CalendarEvent/set" {
                ctl.set_calls.fetch_add(1, Ordering::SeqCst);
            }
            responses.push(method_response(name, ctl.mode, id));
        }
        axum::Json(serde_json::json!({ "methodResponses": responses, "sessionState": "s" }))
            .into_response()
    }

    async fn run(mode: GetMode) -> (String, StatusCode, usize) {
        let set_calls = StdArc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = axum::Router::new()
            .route("/session", axum::routing::get(session))
            .route("/", axum::routing::post(api))
            .layer(axum::Extension(Ctl {
                base: base.clone(),
                mode,
                set_calls: set_calls.clone(),
            }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = Arc::new(
            crate::storage::Storage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.init_schema().await.unwrap();
        storage
            .upsert_item_map(
                "user@example.com",
                "/dav/cal/user@example.com/cal/e1.ics",
                "jmap://calendar/a/e1",
                "sid-1",
                "uid-1",
                "etag-1",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            auth_probe_min_interval_ms: 0,
            ..crate::config::Config::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, storage));
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"
                  ConflictResolution="AlwaysOverwrite">
      <m:ItemChanges>
        <t:ItemChange>
          <t:ItemId Id="sid-1"/>
          <t:Updates>
            <t:SetItemField>
              <t:CalendarItem><t:Subject>New subject</t:Subject></t:CalendarItem>
            </t:SetItemField>
          </t:Updates>
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#;
        let response = handle_update_item(&state, &auth, body).await;
        let status = response.status();
        let text = response_body(response).await;
        (text, status, set_calls.load(Ordering::SeqCst))
    }

    let (text, status, writes) = run(GetMode::BackendError).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a backend read failure is retryable, not a partial write: {text}"
    );
    assert!(text.contains("ErrorServerBusy"), "{text}");
    assert_eq!(writes, 0, "no write may be attempted: {text}");

    let (text, status, writes) = run(GetMode::NotFound).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("ErrorItemNotFound"), "{text}");
    assert_eq!(writes, 0, "a vanished event must not be recreated: {text}");
}

/// B6 (CalDAV half): a stored event that the CalDAV backend authoritatively
/// reports gone (404/410) must answer `ErrorItemNotFound` with NO write, not a
/// retryable error and never a re-created blank event. Mutation caught: the old
/// `Option` fallback rendered a blank template and PUT it back.
#[tokio::test]
async fn update_item_treats_a_vanished_caldav_event_as_not_found() {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // BOTH statuses the guard accepts: removing `StatusCode::GONE` must fail.
    for gone in [StatusCode::NOT_FOUND, StatusCode::GONE] {
        let puts = StdArc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let puts_route = puts.clone();
        let app = axum::Router::new().route(
            "/{*path}",
            axum::routing::get(move || async move { gone })
                .put(move || {
                    let puts = puts_route.clone();
                    async move {
                        puts.fetch_add(1, Ordering::SeqCst);
                        StatusCode::CREATED
                    }
                })
                .delete(|| async { StatusCode::NO_CONTENT }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = Arc::new(
            crate::storage::Storage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.init_schema().await.unwrap();
        let href = "/dav/cal/user@example.com/cal/e2.ics";
        storage
            .upsert_item_map("user@example.com", href, href, "sid-2", "uid-2", "etag-2")
            .await
            .unwrap();
        let cfg = crate::config::Config {
            caldav_base: base,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            auth_probe_min_interval_ms: 0,
            ..crate::config::Config::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, storage));
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"
                  ConflictResolution="AlwaysOverwrite">
      <m:ItemChanges>
        <t:ItemChange>
          <t:ItemId Id="sid-2"/>
          <t:Updates>
            <t:SetItemField>
              <t:CalendarItem><t:Subject>New subject</t:Subject></t:CalendarItem>
            </t:SetItemField>
          </t:Updates>
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#;
        let response = handle_update_item(&state, &auth, body).await;
        let status = response.status();
        let text: String = response_body(response).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("ErrorItemNotFound"), "{text}");
        assert_eq!(
            puts.load(Ordering::SeqCst),
            0,
            "a vanished event must not be recreated: {text}"
        );
    }
}

/// B6 (positive control for the vanished-event case above): when the stored
/// event IS readable, the `UpdateItem` PUT must be a PATCH of the real object —
/// the fields the request does not name (UID, DTSTART/DTEND, LOCATION,
/// DESCRIPTION) survive and only the subject changes. Mutation caught: any
/// path that renders a blank template and PUTs it, which the not-found test
/// cannot see because it asserts only that no write happens.
#[tokio::test]
async fn update_item_preserves_fields_the_request_does_not_name() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc as StdArc, Mutex};

    const STORED_ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//gateway test//EN\r\nBEGIN:VEVENT\r\nUID:uid-2\r\nDTSTAMP:20250101T000000Z\r\nDTSTART:20250701T090000Z\r\nDTEND:20250701T100000Z\r\nSUMMARY:Old subject\r\nLOCATION:Room 1\r\nDESCRIPTION:Keep me\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    let puts = StdArc::new(AtomicUsize::new(0));
    let put_bodies = StdArc::new(Mutex::new(Vec::<String>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let puts_route = puts.clone();
    let bodies_route = put_bodies.clone();
    let app = axum::Router::new().route(
        "/{*path}",
        axum::routing::get(|| async move {
            (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "text/calendar")],
                STORED_ICS,
            )
        })
        .put(move |body: String| {
            let puts = puts_route.clone();
            let bodies = bodies_route.clone();
            async move {
                puts.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut guard) = bodies.lock() {
                    guard.push(body);
                }
                StatusCode::CREATED
            }
        })
        .delete(|| async { StatusCode::NO_CONTENT }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    storage.init_schema().await.unwrap();
    let href = "/dav/cal/user@example.com/cal/e2.ics";
    storage
        .upsert_item_map("user@example.com", href, href, "sid-2", "uid-2", "etag-2")
        .await
        .unwrap();
    let cfg = crate::config::Config {
        caldav_base: base,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        auth_probe_min_interval_ms: 0,
        ..crate::config::Config::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, storage));
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"
                  ConflictResolution="AlwaysOverwrite">
      <m:ItemChanges>
        <t:ItemChange>
          <t:ItemId Id="sid-2"/>
          <t:Updates>
            <t:SetItemField>
              <t:CalendarItem><t:Subject>New subject</t:Subject></t:CalendarItem>
            </t:SetItemField>
          </t:Updates>
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#;
    let response = handle_update_item(&state, &auth, body).await;
    let status = response.status();
    let text: String = response_body(response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("ResponseClass=\"Success\""), "{text}");
    assert_eq!(puts.load(Ordering::SeqCst), 1, "exactly one PUT: {text}");

    let sent = put_bodies
        .lock()
        .map(|b| b.first().cloned().unwrap_or_default())
        .unwrap_or_default();
    assert!(
        sent.contains("SUMMARY:New subject"),
        "the subject changes: {sent}"
    );
    assert!(
        !sent.contains("Old subject"),
        "the old subject is gone: {sent}"
    );
    for kept in [
        "UID:uid-2",
        "DTSTART:20250701T090000Z",
        "DTEND:20250701T100000Z",
        "LOCATION:Room 1",
        "DESCRIPTION:Keep me",
    ] {
        assert!(
            sent.contains(kept),
            "{kept} must survive the partial update: {sent}"
        );
    }
}

/// B6 (defensive shapes): every OTHER way the stored-event read can fail must
/// answer the retryable `ErrorServerBusy` and write nothing. Mutation caught:
/// any of these returning `Loaded`/an empty template would PUT a
/// mostly-default event over the real one.
///
/// Shapes: a `jmap://` href with no JMAP client, a malformed `jmap://` href, a
/// CalDAV href with no CalDAV backend, a CalDAV 500, and a CalDAV 200 whose
/// body is not iCalendar.
#[tokio::test]
async fn update_item_fails_closed_on_every_unreadable_stored_event_shape() {
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn run(
        href: &str,
        jmap_configured: bool,
        caldav: Option<(StatusCode, &'static str)>,
    ) -> (StatusCode, String, usize) {
        let set_calls = StdArc::new(AtomicUsize::new(0));
        let writes = StdArc::new(AtomicUsize::new(0));

        let jlistener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jbase = format!(
            "http://127.0.0.1:{}",
            jlistener.local_addr().unwrap().port()
        );
        let session_base = jbase.clone();
        let sets = set_calls.clone();
        let japp = axum::Router::new()
            .route(
                "/session",
                axum::routing::get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "user@example.com",
                            "accounts": { "a": { "name": "user@example.com", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {} } },
                            "primaryAccounts": {
                                "urn:ietf:params:jmap:mail": "a",
                                "urn:ietf:params:jmap:calendars": "a"
                            },
                            "capabilities": { "urn:ietf:params:jmap:calendars": {} }
                        }))
                    }
                }),
            )
            .route(
                "/",
                axum::routing::post(
                    move |axum::Json(req): axum::Json<serde_json::Value>| {
                        let sets = sets.clone();
                        async move {
                            let mut responses = Vec::new();
                            for call in req
                                .get("methodCalls")
                                .and_then(|c| c.as_array())
                                .cloned()
                                .unwrap_or_default()
                            {
                                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                                let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
                                if name == "CalendarEvent/set" {
                                    sets.fetch_add(1, Ordering::SeqCst);
                                }
                                responses.push(serde_json::json!([
                                    name,
                                    { "accountId": "a", "created": {}, "updated": {}, "destroyed": [] },
                                    id
                                ]));
                            }
                            axum::Json(serde_json::json!({
                                "methodResponses": responses,
                                "sessionState": "s"
                            }))
                        }
                    },
                ),
            );
        tokio::spawn(async move {
            axum::serve(jlistener, japp).await.unwrap();
        });

        let caldav_base = match caldav {
            Some((status, body)) => {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
                let put_w = writes.clone();
                let del_w = writes.clone();
                let app = axum::Router::new().route(
                    "/{*path}",
                    axum::routing::get(move || async move { (status, body) })
                        .put(move || {
                            let w = put_w.clone();
                            async move {
                                w.fetch_add(1, Ordering::SeqCst);
                                StatusCode::CREATED
                            }
                        })
                        .delete(move || {
                            let w = del_w.clone();
                            async move {
                                w.fetch_add(1, Ordering::SeqCst);
                                StatusCode::NO_CONTENT
                            }
                        }),
                );
                tokio::spawn(async move {
                    axum::serve(listener, app).await.unwrap();
                });
                base
            }
            None => String::default(),
        };

        let storage = Arc::new(
            crate::storage::Storage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.init_schema().await.unwrap();
        storage
            .upsert_item_map("user@example.com", href, href, "sid-x", "uid-x", "etag-x")
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: if jmap_configured {
                jbase
            } else {
                String::default()
            },
            caldav_base,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            auth_probe_min_interval_ms: 0,
            ..crate::config::Config::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, storage));
        let auth = AuthContext {
            username: "user@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/">
  <soap:Body>
    <m:UpdateItem xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                  xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"
                  ConflictResolution="AlwaysOverwrite">
      <m:ItemChanges>
        <t:ItemChange>
          <t:ItemId Id="sid-x"/>
          <t:Updates>
            <t:SetItemField>
              <t:CalendarItem><t:Subject>New subject</t:Subject></t:CalendarItem>
            </t:SetItemField>
          </t:Updates>
        </t:ItemChange>
      </m:ItemChanges>
    </m:UpdateItem>
  </soap:Body>
</soap:Envelope>"#;
        let response = handle_update_item(&state, &auth, body).await;
        let status = response.status();
        let text = response_body(response).await;
        (
            status,
            text,
            set_calls.load(Ordering::SeqCst) + writes.load(Ordering::SeqCst),
        )
    }

    type Case = (
        &'static str,
        bool,
        Option<(StatusCode, &'static str)>,
        &'static str,
    );
    let cases: [Case; 5] = [
        ("jmap://calendar/a/e1", false, None, "no JMAP client"),
        (
            "jmap://calendar/a-only-account",
            true,
            None,
            "malformed JMAP href",
        ),
        (
            "/dav/cal/user@example.com/cal/e.ics",
            false,
            None,
            "no CalDAV backend",
        ),
        (
            "/dav/cal/user@example.com/cal/e.ics",
            false,
            Some((StatusCode::INTERNAL_SERVER_ERROR, "")),
            "CalDAV 500",
        ),
        (
            "/dav/cal/user@example.com/cal/e.ics",
            false,
            Some((StatusCode::OK, "not an iCalendar document")),
            "unparseable CalDAV body",
        ),
    ];
    for (href, jmap, caldav, label) in cases {
        let (status, text, writes) = run(href, jmap, caldav).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{label}: a retryable server error is required: {text}"
        );
        assert!(text.contains("ErrorServerBusy"), "{label}: {text}");
        assert_eq!(writes, 0, "{label}: nothing may be written: {text}");
    }

    // Control: the same CalDAV shape with a READABLE event must NOT take the
    // fail-closed path, so the 503s above are the load guard and not an earlier
    // refusal.
    let (status, text, writes) = run(
        "/dav/cal/user@example.com/cal/e.ics",
        false,
        Some((
            StatusCode::OK,
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\nUID:uid-x\r\nSUMMARY:Old\r\nDTSTART:20260101T090000Z\r\nDTEND:20260101T100000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        text.contains("ResponseClass=\"Success\""),
        "a readable event must be updated, not refused: {text}"
    );
    assert!(writes > 0, "the update must reach the backend: {text}");
}

/// A single CardDAV vCard resource is read under the contact-photo-derived
/// ceiling: a body AT the cap is served, one byte past it is refused (the
/// caller falls back to the stored copy). Without the bound the oversized body
/// would be buffered whole.
#[tokio::test]
async fn carddav_vcard_read_is_capped_at_the_contact_derived_ceiling() {
    // A small configured attachment cap keeps the test bodies ~1 MiB; the
    // derivation under test is the same at the production default.
    let cfg = crate::config::Config {
        max_attachment_bytes: 3 * 1024,
        ..crate::config::Config::default()
    };
    let cap = crate::contacts::contact_vcard_body_cap(&cfg);
    for (size, served) in [(cap, true), (cap + 1, false)] {
        let body = "x".repeat(size);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        let app = axum::Router::new().fallback(axum::routing::get(move || {
            let body = body.clone();
            async move { body }
        }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve stub");
        });
        let client = crate::carddav::CarddavClient {
            base: format!("http://127.0.0.1:{port}/dav/card"),
            client: reqwest::Client::new(),
            vcard_body_cap: cap,
            listing_body_cap: crate::carddav::MAX_CARDDAV_BODY_BYTES,
        };
        let got = super::fetch_carddav_vcard(&client, "u@example.com", "p", "/c1.vcard").await;
        if served {
            assert_eq!(
                got.as_deref().map(str::len),
                Some(cap),
                "a vCard at the ceiling must be served"
            );
        } else {
            assert!(
                got.is_none(),
                "a vCard past the ceiling must be refused, not buffered"
            );
        }
    }
}

/// The push acknowledgement is read under a ceiling WITHOUT waiting for EOF: a
/// callback that streams past the ceiling and then never ends its body must not
/// hold the delivery task open. Mutation caught: an unbounded
/// `Response::bytes()` (which awaits the whole body).
#[tokio::test]
async fn push_callback_ack_is_aborted_before_eof() {
    use crate::notifications::{PushDeliveryStatus, PushNotifier};
    use futures_util::{StreamExt, stream};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("addr").port();
    let app = axum::Router::new().fallback(axum::routing::any(|| async {
        let first = Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![
            b'x';
            super::MAX_PUSH_RESPONSE_BYTES
                + 1
        ]));
        axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .body(axum::body::Body::from_stream(
                stream::iter(vec![first]).chain(stream::pending()),
            ))
            .expect("stub response")
    }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });

    let notifier = super::EwsPushNotifier::new(reqwest::Client::new());
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        notifier.deliver(PushDelivery {
            subscription_id: "s1".into(),
            url: format!("http://127.0.0.1:{port}/push"),
            caller_data: None,
            watermark: 0,
            events: Vec::new(),
        }),
    )
    .await
    .expect("the acknowledgement must be bounded before EOF, not awaited forever");
    assert_eq!(
        outcome,
        Ok(PushDeliveryStatus::Delivered),
        "the 2xx accepted the notification even though its acknowledgement was unreadable"
    );
}

/// The push callback's acknowledgement is CLIENT-authored: a body past the
/// 64 KiB ceiling is bounded and logged, never an unbounded buffer, but the
/// 2xx still counts as DELIVERED (the callback accepted the notification and
/// the batch watermark advanced, so replaying it would be wrong); a small body
/// is still parsed for `SubscriptionStatus=Unsubscribe`.
#[tokio::test]
async fn push_callback_response_body_is_bounded() {
    use crate::notifications::{PushDeliveryStatus, PushNotifier};

    async fn deliver_against(status: u16, body: String) -> Result<PushDeliveryStatus, ()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let body = body.clone();
            async move {
                (
                    axum::http::StatusCode::from_u16(status).expect("status"),
                    body,
                )
            }
        }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve stub");
        });
        let notifier = super::EwsPushNotifier::new(reqwest::Client::new());
        notifier
            .deliver(PushDelivery {
                subscription_id: "s1".into(),
                url: format!("http://127.0.0.1:{port}/push"),
                caller_data: None,
                watermark: 0,
                events: Vec::new(),
            })
            .await
    }

    let at_cap = deliver_against(200, "x".repeat(super::MAX_PUSH_RESPONSE_BYTES)).await;
    assert_eq!(
        at_cap,
        Ok(PushDeliveryStatus::Delivered),
        "a body at the ceiling is a delivered push"
    );
    // One byte past the ceiling is STILL delivered: a 2xx means the callback
    // accepted the notification, and the body only carries the optional
    // `Unsubscribe`. Counting an unreadable acknowledgement as a failure would
    // drop a healthy subscription after PUSH_MAX_CONSECUTIVE_FAILURES even
    // though the client processed every notification.
    let past_cap = deliver_against(200, "x".repeat(super::MAX_PUSH_RESPONSE_BYTES + 1)).await;
    assert_eq!(
        past_cap,
        Ok(PushDeliveryStatus::Delivered),
        "an oversized acknowledgement is bounded, and the 2xx still counts as delivered"
    );
    let unsub = deliver_against(
        200,
        "<Envelope><Body><SendNotificationResponse><SubscriptionStatus>Unsubscribe</SubscriptionStatus></SendNotificationResponse></Body></Envelope>".to_string(),
    )
    .await;
    assert_eq!(
        unsub,
        Ok(PushDeliveryStatus::Unsubscribed),
        "a small acknowledgement is still parsed"
    );

    // The AT-ceiling case must be an `Unsubscribe` so the assertion
    // distinguishes ACCEPTANCE from REFUSAL: a `>`->`>=` mutation would
    // refuse the at-ceiling body and answer `Delivered`, failing this. The
    // over-ceiling case stays `Delivered` (a 2xx is delivered regardless).
    fn padded_unsubscribe(total: usize) -> String {
        let head = "<Envelope><Body><SendNotificationResponse><SubscriptionStatus>Unsubscribe</SubscriptionStatus>";
        let tail = "</SendNotificationResponse></Body></Envelope>";
        let pad = total - head.len() - tail.len();
        format!("{head}{}{tail}", " ".repeat(pad))
    }
    let at_cap_unsub =
        deliver_against(200, padded_unsubscribe(super::MAX_PUSH_RESPONSE_BYTES)).await;
    assert_eq!(
        at_cap_unsub,
        Ok(PushDeliveryStatus::Unsubscribed),
        "an Unsubscribe body AT the ceiling must be read and honoured (guards are `>`, not `>=`)"
    );
    let past_cap_unsub =
        deliver_against(200, padded_unsubscribe(super::MAX_PUSH_RESPONSE_BYTES + 1)).await;
    assert_eq!(
        past_cap_unsub,
        Ok(PushDeliveryStatus::Delivered),
        "an Unsubscribe one byte past the ceiling is bounded (Delivered), not honoured"
    );
}

/// The same at/one-past boundary on the NO-`Content-Length` (chunked) path,
/// where only the streaming accumulator bounds the body. Mutation caught:
/// removing the in-loop running-total check (the declared-length tests above
/// cannot see it).
#[tokio::test]
async fn push_callback_chunked_ack_is_bounded_at_the_ceiling() {
    use crate::notifications::{PushDeliveryStatus, PushNotifier};
    use futures_util::stream;

    async fn deliver_chunked(total: usize) -> Result<PushDeliveryStatus, ()> {
        let head = "<Envelope><Body><SendNotificationResponse><SubscriptionStatus>Unsubscribe</SubscriptionStatus>";
        let tail = "</SendNotificationResponse></Body></Envelope>";
        let pad = total - head.len() - tail.len();
        let body = format!("{head}{}{tail}", " ".repeat(pad)).into_bytes();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let body = body.clone();
            async move {
                let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = body
                    .chunks(16 * 1024)
                    .map(|c| Ok(axum::body::Bytes::copy_from_slice(c)))
                    .collect();
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::OK)
                    .body(axum::body::Body::from_stream(stream::iter(chunks)))
                    .expect("chunked response")
            }
        }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve stub");
        });
        let notifier = super::EwsPushNotifier::new(reqwest::Client::new());
        notifier
            .deliver(PushDelivery {
                subscription_id: "s1".into(),
                url: format!("http://127.0.0.1:{port}/push"),
                caller_data: None,
                watermark: 0,
                events: Vec::new(),
            })
            .await
    }

    assert_eq!(
        deliver_chunked(super::MAX_PUSH_RESPONSE_BYTES).await,
        Ok(PushDeliveryStatus::Unsubscribed),
        "a chunked Unsubscribe AT the ceiling must be read and honoured"
    );
    assert_eq!(
        deliver_chunked(super::MAX_PUSH_RESPONSE_BYTES + 1).await,
        Ok(PushDeliveryStatus::Delivered),
        "a chunked Unsubscribe one byte past the ceiling is bounded (Delivered), not honoured"
    );
}

/// A stored draft past the message-size ceiling can never be sent: the same
/// download fails identically on every retry, so answering the retryable
/// `ErrorServerBusy` would loop the client forever. Mutation caught: mapping
/// every `download_blob_capped` failure to `ErrorServerBusy`.
#[tokio::test]
async fn send_item_reports_an_oversized_draft_as_a_permanent_size_error() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    async fn api() -> axum::Json<Value> {
        axum::Json(json!({
            "methodResponses": [["Email/get", {
                "accountId": "acct",
                "state": "s",
                "list": [{"id": "m1", "blobId": "blob-big", "mailboxIds": {"drafts": true}}],
                "notFound": []
            }, "g0"]],
            "sessionState": "s"
        }))
    }

    async fn blob() -> Vec<u8> {
        vec![b'x'; 4096]
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("addr").port();
    let base = format!("http://127.0.0.1:{port}");
    // The session body is rendered per request; the base is passed through a
    // header-free route so the same stub serves both shapes.
    let session_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            get(move || {
                let base = session_base.clone();
                async move {
                    axum::Json(json!({
                        "apiUrl": base,
                        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{base}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{base}/eventsource"),
                        "state": "s",
                        "username": "u@example.com",
                        "accounts": {"acct": {"name": "u@example.com", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                        "primaryAccounts": {"urn:ietf:params:jmap:mail": "acct"},
                        "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
                    }))
                }
            }),
        )
        .route("/", post(api))
        .route("/download/{account}/{blob}", get(blob));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });

    // The ceiling is BELOW the stored blob, so the download is refused before
    // the bytes are retained.
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        max_body_bytes: 512,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));
    let jmap = state.jmap_client.as_ref().expect("jmap client").clone();
    let password = SecretString::from("pw");
    let err = super::send_draft_item(
        &state,
        &jmap,
        "acct",
        "u@example.com",
        &password,
        "m1",
        Some("drafts"),
        false,
    )
    .await
    .expect("an oversized draft must be reported, not sent");
    assert_eq!(
        err.0, "ErrorMessageSizeExceeded",
        "a permanent size failure must not be reported as a retryable backend outage"
    );
}

/// The full `CreateItem`/`UpdateItem` acknowledgement echoes the item, and that
/// render can exceed the response ceiling on its own. The write has already
/// committed by then, and a CalDAV `CreateItem` mints a fresh href on every
/// attempt, so letting the router answer 500 would lose the only
/// acknowledgement of a durable write and a retry would create a SECOND item.
/// Mutation caught: returning the full acknowledgement unconditionally.
#[tokio::test]
async fn item_ack_falls_back_to_the_minimal_item_over_the_ceiling() {
    const CEILING: usize = 2048;
    let full = format!(
        "<t:CalendarItem><t:ItemId Id=\"sid-1\" ChangeKey=\"ck-1\"/><t:Subject>{}</t:Subject></t:CalendarItem>",
        "s".repeat(4000)
    );
    let resp = super::item_mutation_ack(
        &EwsAction::CreateItem,
        "CalendarItem",
        "sid-1",
        "ck-1",
        &full,
        CEILING,
    );
    let body = super::response_body_len(&resp).expect("in-memory body");
    assert!(
        body <= CEILING,
        "the fallback acknowledgement ({body} bytes) must fit the ceiling"
    );
    let text = response_body(resp).await;
    assert!(
        text.contains("<m:CreateItemResponseMessage ResponseClass=\"Success\">"),
        "the write is still acknowledged as a success: {text}"
    );
    assert!(
        text.contains(
            r#"<t:CalendarItem><t:ItemId Id="sid-1" ChangeKey="ck-1"/></t:CalendarItem>"#
        ),
        "the minimal schema-valid item carries the ItemId the client needs: {text}"
    );
    assert!(
        !text.contains("ssss"),
        "the over-ceiling render must not be echoed: {text}"
    );
}

/// Control: a full acknowledgement that FITS is returned verbatim, so the
/// fallback is not a blanket minimal reply.
#[tokio::test]
async fn item_ack_returns_the_full_item_when_it_fits() {
    let full = r#"<t:CalendarItem><t:ItemId Id="sid-1" ChangeKey="ck-1"/><t:Subject>Hi</t:Subject></t:CalendarItem>"#;
    let resp = super::item_mutation_ack(
        &EwsAction::UpdateItem,
        "CalendarItem",
        "sid-1",
        "ck-1",
        full,
        64 * 1024,
    );
    let text = response_body(resp).await;
    assert!(
        text.contains("<m:UpdateItemResponseMessage ResponseClass=\"Success\">"),
        "{text}"
    );
    assert!(text.contains("<t:Subject>Hi</t:Subject>"), "{text}");
}

/// When even the minimal item cannot fit (an id longer than the whole ceiling),
/// the acknowledgement is impossible: a PERMANENT `ErrorMessageSizeExceeded` is
/// the honest answer, never a router 500 that a retry would turn into a second
/// item.
#[tokio::test]
async fn item_ack_reports_a_permanent_size_error_when_even_the_minimal_item_overflows() {
    let id = "i".repeat(4096);
    let full = format!(
        "<t:CalendarItem><t:Subject>{}</t:Subject></t:CalendarItem>",
        "s".repeat(4000)
    );
    let resp = super::item_mutation_ack(
        &EwsAction::CreateItem,
        "CalendarItem",
        &id,
        &id,
        &full,
        1024,
    );
    let status = resp.status();
    let text = response_body(resp).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        text.contains("ErrorMessageSizeExceeded"),
        "an unacknowledgeable write must be a permanent size error: {text}"
    );
}

/// A calendar sync page the router would refuse must NOT commit its delivery
/// ledger or its cursor: a refused page whose ledger advanced would make the
/// client's retry report `<t:Update>` for events it never received, and a
/// refused PRIME continuation would resume past a page the client never got.
/// Mutation caught: committing `commit_ews_calendar_sync` before measuring.
#[tokio::test]
async fn sync_calendar_folder_items_refuses_an_oversized_page_without_committing_state() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "user@example.com",
            "accounts": {"a": {"name": "user@example.com", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "a",
                "urn:ietf:params:jmap:calendars": "a"
            },
            "capabilities": {
                "urn:ietf:params:jmap:core": {"maxObjectsInGet": 500},
                "urn:ietf:params:jmap:calendars": {}
            }
        }))
    }

    async fn api(body: String) -> axum::response::Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let event = json!({
            "@type": "Event",
            "id": "e1",
            "uid": "uid-1",
            "title": "Big",
            "description": "d".repeat(4000),
            "start": "2026-01-05T09:00:00",
            "timeZone": "Etc/UTC",
            "duration": "PT1H",
            "calendarIds": {"c": true},
            "iCalendar": {"convertedProperties": {"duration": {"name": "dtend"}}, "name": "vevent"}
        });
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
                "CalendarEvent/query" => json!({
                    "accountId": "a",
                    "queryState": "QS0",
                    "ids": ["e1"],
                    "total": 1,
                    "position": 0
                }),
                "CalendarEvent/get" => json!({
                    "accountId": "a",
                    "state": "S0",
                    "list": [event],
                    "notFound": []
                }),
                _ => json!({"accountId": "a"}),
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
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        max_response_bytes: 4096,
        auth_probe_min_interval_ms: 0,
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));

    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Calendar);

    // A fresh prime: no SyncState element.
    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:MaxChangesReturned>100</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let status = resp.status();
    let text = response_body(resp).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "an over-ceiling calendar page must be a retryable error, not a router 500; body: {text}"
    );
    assert!(
        text.contains("<m:ResponseCode>ErrorServerBusy</m:ResponseCode>"),
        "the refusal must come from the size guard, not an unrelated failure: {text}"
    );
    assert!(
        text.len() <= 1024,
        "the refusal itself must fit the 1024-byte response floor, or the router replaces it with a \
         bare 500 and the client sees a non-diagnosable failure: {} bytes",
        text.len()
    );
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap(),
        None,
        "a refused calendar page must NOT persist a cursor (the delivery ledger advanced with it \
         would report the event as an <t:Update> the client never received)"
    );
}

/// Every size-limit refusal must FIT the 1024-byte response floor on its own.
/// `validation::guard_response_size` replaces an over-ceiling body with a bare
/// HTTP 500 — and these errors exist precisely on paths whose write already
/// committed, where a 500 is both non-diagnosable and indistinguishable from a
/// crash. The envelope (SOAP wrapper + version header + `DescriptiveLinkKey`)
/// is ~962 bytes, so `MessageText` must stay short.
///
/// Mutation caught: lengthening `SIZE_LIMIT_MESSAGE` (or any per-site text)
/// past the floor.
#[tokio::test]
async fn size_error_responses_fit_the_response_floor() {
    // The router's floor is 1024 bytes; `Config::default().max_response_bytes()`
    // is 256 MiB, so deriving the floor from the default would let a 2 KiB
    // error pass a test that claims to pin the floor.
    let floor = 1024usize;
    for action in [EwsAction::SyncFolderItems, EwsAction::CreateItem] {
        for code in ["ErrorMessageSizeExceeded", "ErrorServerBusy"] {
            let resp = super::operation_error_response(
                &action,
                code,
                super::SIZE_LIMIT_MESSAGE,
                StatusCode::OK,
            );
            let text = response_body(resp).await;
            assert!(
                text.len() <= floor,
                "a {code} reply for {action:?} is {} bytes, over the {floor}-byte floor: {text}",
                text.len()
            );
        }
    }
}

/// A Contacts page that is merely TOO BIG must be shrunk, not refused: the
/// `MaxChangesReturned` value is an upper bound, so the gateway delivers a
/// prefix and reports `IncludesLastItemInRange=false`. Only a CURSOR that
/// cannot fit on its own is the permanent `ErrorMessageSizeExceeded`
/// (`sync_contacts_folder_items_refuses_an_oversized_cursor_without_persisting`).
///
/// Mutation caught: treating every over-ceiling page as a permanent cursor
/// error (the pre-fix behavior), which stalls a client whose address book is
/// fine but whose page is large.
#[tokio::test]
async fn sync_contacts_folder_items_shrinks_an_oversized_page_instead_of_failing() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use serde_json::json;
    use std::sync::Arc as StdArc;

    let seed: Vec<serde_json::Value> = (0..20)
        .map(|i| {
            json!({
                "id": format!("c{i:02}"),
                "uid": format!("uid-{i}"),
                "name": { "@type": "Name", "full": format!("Contact {i}") },
                "emails": { "e1": { "address": format!("c{i}@example.com") } },
                "note": "n".repeat(400),
            })
        })
        .collect();
    let (base, _store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(seed).await;
    let storage = Storage::new("sqlite::memory:").await.expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        prefer_jmap_contacts: true,
        // Big enough for the cursor plus a few contacts, not for all twenty.
        max_response_bytes: 4096,
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    let prime =
        response_body(handle_sync_folder_items(&state, &auth, &sync_contacts_request(None)).await)
            .await;
    assert!(
        prime.contains("<m:ResponseCode>NoError</m:ResponseCode>"),
        "an oversized page must be shrunk, not refused: {prime}"
    );
    assert!(
        prime.len() <= 4096,
        "the shrunk page must fit the ceiling: {} bytes",
        prime.len()
    );
    assert!(
        prime.contains("<m:IncludesLastItemInRange>false</m:IncludesLastItemInRange>"),
        "a clipped page must tell the client to sync again: {prime}"
    );
    let created = prime.matches("<t:Create>").count();
    assert!(
        created > 0 && created < 20,
        "the page must deliver a PREFIX of the address book: {created} creates"
    );

    // The returned cursor covers exactly what was delivered, so the next Sync
    // delivers the remainder instead of repeating the prefix.
    let token = extract_contact_sync_state(&prime);
    let next = response_body(
        handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&token))).await,
    )
    .await;
    assert!(
        next.contains("<m:ResponseCode>NoError</m:ResponseCode>"),
        "the continuation must succeed: {next}"
    );
    let more = next.matches("<t:Create>").count();
    assert!(
        more > 0 && more + created <= 20,
        "the continuation delivers only the remainder: {more} after {created}"
    );
    let first_body = prime.contains("Contact 0");
    assert!(
        !(first_body && next.contains("Contact 0")),
        "an already-delivered contact must not be re-sent"
    );
}

/// The permanent `ErrorMessageSizeExceeded` must be measured against the cursor
/// a page actually SENDS, not the union of the live set and every contact
/// awaiting deletion. A page that delivers pending deletions drops those entries
/// from its `next_state`, so a cursor that is only too large BEFORE the
/// deletions are applied must not refuse the page — otherwise the client can
/// never drain the deletion that would shrink its cursor.
///
/// Mutation caught: prechecking the cursor with `previous` (the pre-fix
/// `full_cursor`), which answers `ErrorMessageSizeExceeded` for a deliverable
/// delete page.
#[tokio::test]
async fn sync_contacts_folder_items_delivers_a_pending_deletion_at_the_ceiling() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use std::sync::Arc as StdArc;

    const CEILING: usize = 4096;
    const DEPARTED: usize = 30;
    let (base, _store) = crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
        crate::contacts::contact_test_support::seed_card(),
    ])
    .await;
    let storage = Storage::new("sqlite::memory:").await.expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        prefer_jmap_contacts: true,
        max_response_bytes: CEILING,
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: "user@example.com".to_string(),
        password: SecretString::from("pw"),
    };

    // Prime to learn the live contact's exact (server_id, change_key) pair.
    let prime =
        response_body(handle_sync_folder_items(&state, &auth, &sync_contacts_request(None)).await)
            .await;
    let live = super::decode_contact_sync_state(&extract_contact_sync_state(&prime))
        .expect("prime cursor decodes");
    assert_eq!(live.len(), 1, "the prime cursor carries the live contact");

    // A previous snapshot with the live contact plus 30 departed contacts: the
    // union cursor exceeds the ceiling, but a page that deletes them keeps only
    // the live pair and fits.
    let mut previous = live;
    for i in 0..DEPARTED {
        previous.push((format!("contact-{i:048}"), "c".repeat(64)));
    }
    let token = super::encode_contact_sync_state(&previous);
    let resp = response_body(
        handle_sync_folder_items(&state, &auth, &sync_contacts_request(Some(&token))).await,
    )
    .await;
    assert!(
        resp.len() <= CEILING,
        "the delete page ({} bytes) must fit the {CEILING}-byte ceiling: {resp}",
        resp.len()
    );
    assert!(
        !resp.contains("ErrorMessageSizeExceeded"),
        "a page that drains the deletions must not be refused as an oversized cursor: {resp}"
    );
    assert!(
        resp.contains("<m:ResponseCode>NoError</m:ResponseCode>"),
        "the delete page must succeed: {resp}"
    );
    assert_eq!(
        resp.matches("<t:Delete>").count(),
        DEPARTED,
        "every pending deletion must be delivered: {resp}"
    );
}

/// The EWS contacts `SyncState` carries every contact's `(server_id,
/// change_key)` pair, so a large address book can exceed the response ceiling on
/// its own — reducing `MaxChangesReturned` does not shrink it. The reply must be
/// measured BEFORE the cursor is persisted: the old order stored an advanced
/// state and then let the router refuse the body (a 500), reporting progress the
/// client never received, and every retry recomputed the same cursor. The
/// failure is PERMANENT, so it is answered as `ErrorMessageSizeExceeded` rather
/// than a retryable `ErrorServerBusy` the client would spin on.
/// Mutation caught: `set_ews_sync_state` before measuring the reply.
#[tokio::test]
async fn sync_contacts_folder_items_refuses_an_oversized_cursor_without_persisting() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use serde_json::json;
    use std::sync::Arc as StdArc;

    let seed: Vec<serde_json::Value> = (0..40)
        .map(|i| {
            json!({
                "id": format!("c{i}"),
                "uid": format!("uid-{i}"),
                "name": {"@type": "Name", "full": format!("Contact {i}")},
                "emails": {"e1": {"address": format!("c{i}@example.com")}},
            })
        })
        .collect();
    let (base, _store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(seed).await;
    let storage = Storage::new("sqlite::memory:").await.expect("storage");
    storage.init_schema().await.expect("schema");
    let cfg = Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        prefer_jmap_contacts: true,
        max_response_bytes: 1024,
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    let owner = owner_from_username("user@example.com");
    let folder_id = folder_id_for(owner, DistinguishedFolder::Contacts);

    let body = r#"<m:SyncFolderItems><m:ItemShape/><m:SyncFolderId><t:DistinguishedFolderId Id="contacts"/></m:SyncFolderId><m:MaxChangesReturned>512</m:MaxChangesReturned></m:SyncFolderItems>"#;
    let resp = handle_sync_folder_items(&state, &meeting_auth(), body).await;
    let status = resp.status();
    let text = response_body(resp).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an oversized cursor is a permanent per-operation error, not a transport failure: {text}"
    );
    assert!(
        text.contains("ErrorMessageSizeExceeded"),
        "the refusal must be the permanent size error: {text}"
    );
    assert_eq!(
        state
            .storage
            .get_ews_sync_state(owner, &folder_id)
            .await
            .unwrap(),
        None,
        "a refused contacts page must NOT persist a cursor the client never received"
    );
}

// ---- A5/A3: EWS Email/set error mapping ------------------------------

fn ews_set_error(err_type: &str) -> anyhow::Error {
    let data = serde_json::json!({
        "notUpdated": { "e1": { "type": err_type, "description": "d" } }
    });
    let err = crate::jmap::set_error_in(&data, "notUpdated").expect("per-object error");
    anyhow::Error::new(err)
}

#[test]
fn ews_email_set_error_maps_a_permission_refusal_to_access_denied() {
    for err_type in ["forbidden", "accountReadOnly"] {
        let (code, _) = ews_email_set_error(&ews_set_error(err_type));
        assert_eq!(code, "ErrorAccessDenied", "{err_type}");
    }
}

#[test]
fn ews_email_set_error_maps_object_faults_and_keeps_others_retryable() {
    assert_eq!(
        ews_email_set_error(&ews_set_error("notFound")).0,
        "ErrorItemNotFound"
    );
    assert_eq!(
        ews_email_set_error(&ews_set_error("invalidProperties")).0,
        "ErrorInvalidUpdate"
    );
    assert_eq!(
        ews_email_set_error(&ews_set_error("serverFail")).0,
        "ErrorInternalServerError"
    );
    // A transport failure (no JMAP SetError in the chain) stays retryable.
    let transport = anyhow::anyhow!("connection reset");
    assert_eq!(ews_email_set_error(&transport).0, "ErrorServerBusy");
}
