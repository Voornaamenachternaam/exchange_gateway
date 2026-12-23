/// `matcher_cells` must materialise over the UNION column set (the table's
/// columns plus every tag the restriction references), not over the row's
/// cached cells: zipping the larger tag list against the shorter cached
/// vector mislabels cells and drops the restriction's own column, so a
/// photo-only filter would exclude the photo.
/// A tagged value the server cannot return (a streamed attachment
/// payload) must carry `PtypErrorCode`, not the requested type
/// ([MS-OXCPRPT] §2.2.3.2); otherwise the 4-byte code reads as a binary
/// length.
#[test]
fn tagged_property_error_is_retyped_to_ptyp_error_code() {
    use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
    let tag = PropertyTag::new(
        PropertyType::PTYP_BINARY,
        crate::mapi::store::PR_ATTACH_DATA_BIN,
    );
    let row = crate::mapi::session::TableRow {
        row_id: 0,
        cells: Vec::new(),
        source: None,
    };
    let mut out = Vec::new();
    encode_tagged_property_value_row(&mut out, &tag, PropertyValue::ErrorCode(0x8007_000E), &row);
    let written = u16::from_le_bytes([out[0], out[1]]);
    assert_eq!(
        PropertyType::from_u16(written),
        PropertyType::PTYP_ERROR_CODE,
        "the emitted tag must be retyped"
    );
    assert_eq!(
        u16::from_le_bytes([out[2], out[3]]),
        crate::mapi::store::PR_ATTACH_DATA_BIN,
        "the property id is preserved"
    );
    assert_eq!(
        u32::from_le_bytes([out[4], out[5], out[6], out[7]]),
        0x8007_000E,
        "the error code follows the tag"
    );
}

/// A tagged STRING in `RopGetPropertiesAll` must be the §2.11.2.1
/// `PropertyValue` form (NUL-terminated, NO character count): a count
/// prefix is read as an extra leading character and shifts every following
/// tag. Decode the filename AND the next tag, not just the byte count.
#[test]
fn tagged_string_values_are_nul_terminated_without_a_count() {
    use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
    use crate::mapi::store::{PR_ATTACH_LONG_FILENAME, PR_ATTACH_NUM};
    let row = crate::mapi::session::TableRow {
        row_id: 0,
        cells: Vec::new(),
        source: None,
    };
    let mut out = Vec::new();
    encode_tagged_property_value_row(
        &mut out,
        &PropertyTag::new(PropertyType::PTYP_STRING, PR_ATTACH_LONG_FILENAME),
        PropertyValue::String("ContactPicture.jpg".to_string()),
        &row,
    );
    encode_tagged_property_value_row(
        &mut out,
        &PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_ATTACH_NUM),
        PropertyValue::Integer32(0),
        &row,
    );

    let mut cur = crate::mapi::rops::Buf::new(&out);
    let tag = PropertyTag::decode(&mut cur).expect("first tag");
    assert_eq!(tag.property_id, PR_ATTACH_LONG_FILENAME);
    match PropertyValue::decode_row(&mut cur, &tag).expect("filename value") {
        PropertyValue::String(name) => assert_eq!(name, "ContactPicture.jpg"),
        other => panic!("expected the filename string, got {other:?}"),
    }
    // The cursor must land EXACTLY on the next tag.
    let next = PropertyTag::decode(&mut cur).expect("the following tag");
    assert_eq!(next.property_id, PR_ATTACH_NUM, "the next tag must decode");
    assert_eq!(next.property_type, PropertyType::PTYP_INTEGER32);
    match PropertyValue::decode_row(&mut cur, &next).expect("attach num value") {
        PropertyValue::Integer32(n) => assert_eq!(n, 0),
        other => panic!("expected the attachment number, got {other:?}"),
    }
    assert_eq!(cur.remaining(), 0, "no bytes may be left over");
}

/// A `PtypUnspecified` column must select the `FlaggedPropertyRow`
/// variant: only that form prefixes the value with its real type
/// ([MS-OXCDATA] §2.8.1.2), which a `StandardPropertyRow` cannot carry.
#[test]
fn unspecified_columns_force_a_flagged_row_with_the_type_prefix() {
    use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
    let tag = PropertyTag::new(
        PropertyType::PTYP_UNSPECIFIED,
        crate::mapi::store::PR_HAS_ATTACHMENTS,
    );
    let cells = vec![PropertyValue::Boolean(true)];
    assert!(
        row_needs_flagged(&cells, &[tag]),
        "an unspecified column needs the type prefix"
    );
    let row = crate::mapi::session::TableRow {
        row_id: 0,
        cells: Vec::new(),
        source: None,
    };
    let mut out = Vec::new();
    encode_flagged_cell(&mut out, &tag, &cells[0], &row);
    assert_eq!(
        &out[0..2],
        &PropertyType::PTYP_BOOLEAN.to_u16().to_le_bytes(),
        "the value must be prefixed with its actual type"
    );
    assert_eq!(out[2], 0x00, "a present value uses flag 0x00");
    let typed = PropertyTag::new(
        PropertyType::PTYP_BOOLEAN,
        crate::mapi::store::PR_HAS_ATTACHMENTS,
    );
    assert!(
        !row_needs_flagged(&cells, &[typed]),
        "a fully typed request keeps the standard row"
    );
}

#[test]
fn matcher_cells_materialises_union_column_set_not_cached_cells() {
    use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
    let mailbox = crate::jmap::JmapMailbox {
        id: Some("mb1".to_string()),
        name: Some("Inbox".to_string()),
        parent_id: None,
        role: None,
        sort_order: None,
        total_emails: Some(3),
        unread_emails: None,
        total_threads: None,
        unread_threads: None,
        is_subscribed: None,
        share_with: None,
    };
    let name_tag = PropertyTag::new(
        PropertyType::PTYP_STRING,
        crate::mapi::store::PR_DISPLAY_NAME,
    );
    let count_tag = PropertyTag::new(
        PropertyType::PTYP_INTEGER32,
        crate::mapi::store::PR_CONTENT_COUNT,
    );
    // The cache was built for the table's single column.
    let cached = crate::mapi::store::mailbox_to_cells(&mailbox, &[name_tag]);
    let row = crate::mapi::session::TableRow {
        row_id: 7,
        cells: cached,
        source: Some(std::sync::Arc::new(mailbox)),
    };
    let cells = matcher_cells(&row, &[name_tag, count_tag], FolderKind::Mail, "");
    assert_eq!(cells.len(), 2);
    assert_eq!(cells[0].tag, name_tag);
    assert_eq!(cells[1].tag, count_tag);
    assert!(
        matches!(cells[1].value, PropertyValue::Integer32(_)),
        "the restriction column must be materialised, got {:?}",
        cells[1].value
    );
}

/// `Exist(PR_ATTACH_DATA_BIN)` must match an attachment/photo row even
/// though the converter never materialises the data (the bytes are read
/// with `OpenStream`); the cell carries the "stream it" property error.
#[test]
fn exist_matches_attachment_data_bin_for_a_photo_row() {
    use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
    use crate::mapi::restrict::SRestriction;
    let photo = crate::mapi::session::ContactPhotoAttachment {
        bytes: std::sync::Arc::new(vec![0xFF, 0xD8, 0xFF, 0x00]),
        mime: "image/jpeg".to_string(),
        name: "ContactPicture.jpg".to_string(),
    };
    let data_tag = PropertyTag::new(
        PropertyType::PTYP_BINARY,
        crate::mapi::store::PR_ATTACH_DATA_BIN,
    );
    let row = crate::mapi::session::TableRow {
        row_id: 0,
        cells: Vec::new(),
        source: Some(std::sync::Arc::new(photo)),
    };
    let cells = matcher_cells(&row, &[data_tag], FolderKind::Mail, "");
    assert!(
        matches!(cells[0].value, PropertyValue::ErrorCode(0x8007_000E)),
        "the data-bin cell is stream-only, got {:?}",
        cells[0].value
    );
    assert!(
        cells[0].present,
        "the stream-only cell means PRESENT, stream it"
    );
    let exist = SRestriction::Exist { tag: data_tag };
    assert!(exist.matches(&cells));

    // A message row that simply cannot answer the tag stays ABSENT.
    let mailbox = crate::jmap::JmapMailbox {
        id: Some("mb1".to_string()),
        name: Some("Inbox".to_string()),
        parent_id: None,
        role: None,
        sort_order: None,
        total_emails: None,
        unread_emails: None,
        total_threads: None,
        unread_threads: None,
        is_subscribed: None,
        share_with: None,
    };
    let msg_row = crate::mapi::session::TableRow {
        row_id: 7,
        cells: Vec::new(),
        source: Some(std::sync::Arc::new(mailbox)),
    };
    let msg_cells = matcher_cells(&msg_row, &[data_tag], FolderKind::Mail, "");
    assert!(!msg_cells[0].present);
    assert!(!exist.matches(&msg_cells));
}

/// `RopCopyFolder` recreates a source subtree, so the copies must be written
/// PARENT-first (a child cannot be created under a parent that does not exist
/// yet) — the exact reverse of the deepest-first walk the delete ROPs use.
#[test]
fn mailbox_subtree_parent_first_orders_parents_before_children() {
    let mbx = |id: &str, parent: &str, name: &str| crate::jmap::JmapMailbox {
        id: Some(id.to_string()),
        name: Some(name.to_string()),
        parent_id: Some(parent.to_string()),
        role: None,
        sort_order: None,
        total_emails: None,
        unread_emails: None,
        total_threads: None,
        unread_threads: None,
        is_subscribed: None,
        share_with: None,
    };
    let mailboxes = vec![
        mbx("root", "0", "Root"),
        mbx("a", "root", "A"),
        mbx("a1", "a", "A1"),
        mbx("a1x", "a1", "A1X"),
        mbx("b", "root", "B"),
        mbx("other", "0", "Other"),
    ];
    let ordered = mailbox_subtree_parent_first(&mailboxes, "root");
    let ids: Vec<&str> = ordered.iter().map(|(id, _, _)| id.as_str()).collect();
    assert_eq!(
        ids.len(),
        5,
        "the whole subtree of `root` is copied: {ids:?}"
    );
    assert!(
        !ids.contains(&"other"),
        "a sibling subtree is excluded: {ids:?}"
    );
    let position = |id: &str| ids.iter().position(|x| *x == id).expect(id);
    assert_eq!(position("root"), 0, "the source root is first: {ids:?}");
    for (parent, child) in [("root", "a"), ("a", "a1"), ("a1", "a1x"), ("root", "b")] {
        assert!(
            position(parent) < position(child),
            "{parent} must precede {child}: {ids:?}"
        );
    }
    // The rendered names (and the parent ids) ride along for the copy.
    assert_eq!(ordered[0].2, "Root");
    assert_eq!(ordered[0].1.as_deref(), Some("0"));
}

use super::{
    AuthVerifier, Buf, Config, DEL_FOLDERS, DEL_MESSAGES, DELETE_HARD_DELETE, FolderKind, Handle,
    MAX_SYNC_STATE_BYTES, MapiRequest, MapiRequestType, MapiState, ResponseCode, RopContext,
    RopErrorCode, RopId, RpcKind, SEARCH_FLAG_STOP, build_transfer_state_stream,
    contact_photo_by_backend_id, contact_table_row, decode_long_term_id,
    delete_folder_partial_completion, encode_flagged_cell, encode_long_term_id,
    encode_tagged_property_value_row, execute_one_rop, handle, handle_execute,
    mailbox_subtree_parent_first, mapi_send_ledger_key, matcher_cells, outcome_to_code,
    parse_calendar_multistatus, publish_item_modified, row_needs_flagged, run_search_folder, store,
    submit_saved_draft, synth_folder_row, try_fetch_contact_rows, valid_message_class,
};
// The full transportŌåÆlogon plumbing is exercised in the integration
// test target against the real AuthVerifier; the unit tests below cover
// the dispatcher's co-validation failures.
#[tokio::test]
async fn endpoint_disabled_returns_16() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = false;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Connect),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: Vec::new(),
        body: Vec::new().into(),
    };
    // The handler short-circuits before parsing because mapi_enabled is
    // false; the transport layer normally rejects at parse_request first.
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::EndpointDisabled);
}

#[tokio::test]
async fn ping_returns_success() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Ping),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: Vec::new(),
        body: Vec::new().into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
}

#[tokio::test]
async fn connect_with_empty_body_is_invalid() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Connect),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: Vec::new(),
        body: Vec::new().into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::InvalidRequestBody);
}

#[tokio::test]
async fn execute_without_client_info_rejected() {
    // The transport requires X-ClientInfo (carrying a session id) once
    // Execute-ROP dispatch is live; absent client_info maps to a
    // transport-level InvalidRequestBody.
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: Vec::new(),
        body: vec![0xFF, 7].into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::InvalidRequestBody);
}

#[tokio::test]
async fn execute_unknown_session_emits_rop_not_found() {
    // An Execute RPC whose X-ClientInfo references a session that is no
    // longer live yields a transport success wrapping a single ROP-level
    // NotFound so the client re-Connects. This models the MAPI/HTTP wire
    // correctly: transport success, ROP failure.
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let stray = uuid::Uuid::new_v4();
    let body: Vec<u8> = vec![0xFF, 7]; // RopId(0xFF) + handle index
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", stray.as_hyphenated())),
        username: None,
        password: None,
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0xFF); // echoed RopId
    assert_eq!(payload[1], 7); // echoed handle index
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotFound);
}

/// The `tests/outlook_cloudflare_smoke.sh` Execute probe sends exactly
/// these 7 bytes (RopRegisterNotification, whole store, on the LOGON
/// handle) before it starts the NotificationWait streaming check. Pin the
/// wire so the smoke probe cannot silently regress into a ROP error — a
/// failed registration would leave no sink and make the NotificationWait
/// check pass on a buffered response.
#[tokio::test]
async fn execute_register_notification_on_logon_handle_succeeds() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    // Production always wires the shared SubscriptionManager (models.rs);
    // a sink can only be installed when one exists.
    let state = MapiState::with_subscription_manager(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        std::sync::Arc::new(crate::notifications::SubscriptionManager::new()),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    // Exactly the bytes the smoke script sends: RopId(0x29) · LogonId(0) ·
    // InputHandle(0 = logon) · OutputHandle(1) · NotificationTypes(2 LE = 0)
    // · WantWholeStore(1 = 1).
    let body: Vec<u8> = vec![0x29, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: None,
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x29);
    assert_eq!(payload[1], 1, "the output handle index is echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    assert!(
        state.sessions.notifications().session_has_sinks(&sid),
        "the registration must leave a sink for NotificationWait to poll"
    );
}

#[tokio::test]
async fn execute_rop_release_round_trips() {
    // A live session + a RopRelease chain. We expect ONE transport success
    // whose body begins with the RopRelease response (RopId 0x01 +
    // InputHandleIndex + Success return value).
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: "I".into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });
    // RopRelease wire: RopId(0x01) ┬Ę LogonId(0) ┬Ę InputHandleIndex(3)
    let body: Vec<u8> = vec![0x01, 0, 3];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: None,
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x01); // RopId echoed
    assert_eq!(payload[1], 3); // InputHandleIndex echoed
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    // The handle was freed by the dispatcher.
    let snap = state.sessions.get(&sid).expect("session");
    assert!(!snap.handles.contains_key(&3));
}

/// End-to-end MAPI notification flow (audit §2e):
/// 1. `NotificationWait` with a pending event returns `EventPending=1`.
/// 2. A subsequent (empty-body) `Execute` drains the queued event into a
///    `RopNotify` (RopId 0x2A) carrying the 4-byte NotificationHandle.
#[tokio::test]
async fn notification_wait_reports_pending_and_execute_drains_rop_notify() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
    let state = MapiState::with_subscription_manager(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        mgr.clone(),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });

    // Install a notification sink directly via the registry (mirrors what
    // `RopRegisterNotification` does): whole-store, NewMail only, handle
    // index 4, logon id 2.
    state.sessions.notifications().register(
        sid,
        4,
        crate::mapi::session::MapiNotificationSink::new(
            "u@example.com".into(),
            crate::mapi::session::NT_NEW_MAIL,
            crate::mapi::session::NotificationScope::WholeStore,
            2,
            mgr.subscribe_raw(),
        ),
    );

    // Publish a matching NewMail event BEFORE the wait so the
    // `notification_wait_poll`'s initial pump returns EventPending=1
    // immediately (no long-poll wait in the test).
    mgr.publish(crate::notifications::NotificationEvent::NewMail {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-42".into(),
        change_key: String::new(),
    });

    // NotificationWait request: Flags(4)=0 · AuxBufSize(4)=0, cookie-bound.
    let wait_req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: vec![("MapiContext".into(), sid.to_string())],
        body: {
            let mut b = Vec::new();
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
            b.into()
        },
    };
    let wait_resp = handle(wait_req, &state).await;
    assert_eq!(wait_resp.code, ResponseCode::Success);
    // Body layout: StatusCode(4)=0 · ErrorCode(4)=0 · EventPending(4)=1 ·
    // AuxBufSize(4)=0.
    let (_s, _h, _ct, wait_body) = wait_resp.render();
    let payload = &wait_body[4..];
    assert_eq!(payload.len(), 16);
    let event_pending = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
    assert_eq!(
        event_pending, 1,
        "EventPending must be 1 for a queued event"
    );

    // Post-wait Execute (empty body) drains the queued event into a
    // RopNotify. The payload begins with RopId 0x2A, 4-byte
    // NotificationHandle = the subscription's handle index (4),
    // ReturnValue=Success(4), LogonId=2, then NotificationData.
    let exec_req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:2".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: vec![("MapiContext".into(), sid.to_string())],
        body: Vec::new().into(),
    };
    let exec_resp = handle(exec_req, &state).await;
    assert_eq!(exec_resp.code, ResponseCode::Success);
    let (_s, _h, _ct, exec_body) = exec_resp.render();
    let epayload = &exec_body[4..];
    assert_eq!(
        epayload[0], 0x2A,
        "first response byte is RopNotify (ROP_NOTIFY)"
    );
    let notif_handle = u32::from_le_bytes([epayload[1], epayload[2], epayload[3], epayload[4]]);
    assert_eq!(
        notif_handle, 4,
        "NotificationHandle echoes the subscription index"
    );
    let rv = u32::from_le_bytes([epayload[5], epayload[6], epayload[7], epayload[8]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    assert_eq!(epayload[9], 2, "LogonId echoed");
    // NotificationData: Flags(2 LE)=0x8002 (NewMail + message bit).
    let flags = u16::from_le_bytes([epayload[10], epayload[11]]);
    assert_eq!(flags, 0x8002);

    // A SECOND Execute drains nothing (no RopPending, no RopNotify).
    let exec_req2 = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:3".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: vec![("MapiContext".into(), sid.to_string())],
        body: Vec::new().into(),
    };
    let exec_resp2 = handle(exec_req2, &state).await;
    assert_eq!(exec_resp2.code, ResponseCode::Success);
    let (_s, _h, _ct, exec_body2) = exec_resp2.render();
    let epayload2 = &exec_body2[4..];
    assert!(
        epayload2.is_empty(),
        "no notifications queued after drain -> empty Execute body"
    );
}

/// End-to-end regression (PR #1847 review): an ObjectMoved `RopNotify` MUST
/// carry the MANDATORY OldFolderId + OldMessageId bytes on the wire. The
/// previous `build_notification_data` left both `None`, and the encoder
/// omitted them, truncating the notification and desyncing downstream ROP
/// parsing. This test drives the full NotificationWait->Execute path with an
/// `ItemMoved` event and asserts the Old* fields are present.
#[tokio::test]
async fn execute_drains_moved_rop_notify_with_mandatory_old_fields() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
    let state = MapiState::with_subscription_manager(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        mgr.clone(),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    // Whole-store, ObjectMoved subscription at handle index 7, logon id 1.
    state.sessions.notifications().register(
        sid,
        7,
        crate::mapi::session::MapiNotificationSink::new(
            "u@example.com".into(),
            crate::mapi::session::NT_OBJECT_MOVED,
            crate::mapi::session::NotificationScope::WholeStore,
            1,
            mgr.subscribe_raw(),
        ),
    );
    mgr.publish(crate::notifications::NotificationEvent::ItemMoved {
        owner: "u@example.com".into(),
        new_folder_id: "inbox".into(),
        new_item_id: "M-9".into(),
        old_folder_id: "trash".into(),
        old_item_id: "M-9".into(),
        change_key: String::new(),
    });

    // NotificationWait so the event is pumped into the sink's pending queue.
    let wait_req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: vec![("MapiContext".into(), sid.to_string())],
        body: {
            let mut b = Vec::new();
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes());
            b.into()
        },
    };
    let wait_resp = handle(wait_req, &state).await;
    let (_s, _h, _ct, wait_body) = wait_resp.render();
    let event_pending = u32::from_le_bytes([
        wait_body[4 + 8],
        wait_body[4 + 9],
        wait_body[4 + 10],
        wait_body[4 + 11],
    ]);
    assert_eq!(event_pending, 1, "moved event must pump to pending");

    // Execute drains the ObjectMoved RopNotify.
    let exec_req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:2".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: vec![("MapiContext".into(), sid.to_string())],
        body: Vec::new().into(),
    };
    let exec_resp = handle(exec_req, &state).await;
    let (_s, _h, _ct, exec_body) = exec_resp.render();
    let p = &exec_body[4..];
    assert_eq!(p[0], 0x2A, "RopNotify");
    assert_eq!(p[9], 1, "LogonId echoed");
    // NotificationData: Flags(2 LE)=0x8020 (ObjectMoved + 0x8000 message).
    let flags = u16::from_le_bytes([p[10], p[11]]);
    assert_eq!(flags, 0x8020, "ObjectMoved message-event flags");
    // Layout of `p`: RopNotify header (RopId(1)+NotificationHandle(4)+
    // ReturnValue(4)+LogonId(1)=10) + NotificationData (Flags(2)+
    // FolderId(8)+MessageId(8)+OldFolderId(8)+OldMessageId(8)=34) = 44.
    // (No ParentFolderId: 0x4000 clear and 0x8000 set excludes it.)
    assert_eq!(
        p.len(),
        10 + 2 + 8 + 8 + 8 + 8,
        "header + Flags + Ids + Old* fully present"
    );
    let folder_id = u64::from_le_bytes(p[12..20].try_into().unwrap());
    let message_id = u64::from_le_bytes(p[20..28].try_into().unwrap());
    let old_folder_id = u64::from_le_bytes(p[28..36].try_into().unwrap());
    let old_message_id = u64::from_le_bytes(p[36..44].try_into().unwrap());
    assert_eq!(
        folder_id,
        crate::mapi::store::folder_id_from_backend("inbox"),
        "FolderId = destination"
    );
    assert_eq!(
        message_id,
        crate::mapi::store::message_id_from_jmap("M-9"),
        "MessageId = destination item"
    );
    assert_eq!(
        old_folder_id,
        crate::mapi::store::folder_id_from_backend("trash"),
        "OldFolderId = source (mandatory, not omitted)"
    );
    assert_eq!(
        old_message_id,
        crate::mapi::store::message_id_from_jmap("M-9"),
        "OldMessageId = source item (mandatory, not omitted)"
    );
}

/// A `NotificationWait` for an UNKNOWN session returns the failure body
/// (`StatusCode != 0`) so the client re-Connects. This is the no-session
/// path (distinct from a live session with no sinks, covered below).
#[tokio::test]
async fn notification_wait_unknown_session_returns_failure_body() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let wait_req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: Vec::new(), // no session cookie
        body: Vec::new().into(),
    };
    let resp = handle(wait_req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_s, _h, _ct, body) = resp.render();
    let payload = &body[4..];
    // Failure body: StatusCode(4) != 0 · AuxBufSize(4)=0.
    assert_eq!(payload.len(), 8);
    let status = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    assert_ne!(status, 0, "unknown session -> StatusCode != 0");
}

/// A live session with NO registered sinks long-polls for the bounded
/// `NOTIFICATION_WAIT_MAX` budget and then returns `EventPending=0`. With
/// no `subscription_manager` the poll returns `false` immediately (nothing
/// can ever fire); the test is run under `start_paused = true` so the
/// bounded wait completes without wall-clock delay. A session WITH a
/// manager but no sinks short-circuits to `false` immediately via the
/// per-session `session_has_sinks` guard (also covered here when a manager
/// is wired).
#[tokio::test(start_paused = true)]
async fn notification_wait_live_session_no_sinks_returns_event_pending_zero() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    // Wire a real SubscriptionManager so the code path reaches the
    // per-session no-sinks short-circuit (the manager-present branch). A
    // session with NO registered sinks must return EventPending=0 right away
    // rather than blocking for NOTIFICATION_WAIT_MAX.
    let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
    let state = MapiState::with_subscription_manager(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        mgr,
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let wait_req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: vec![("MapiContext".into(), sid.to_string())],
        body: Vec::new().into(),
    };
    let started = std::time::Instant::now();
    let resp = handle(wait_req, &state).await;
    // With no sinks the per-session guard short-circuits to false
    // immediately — the call must NOT run the full NOTIFICATION_WAIT_MAX.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "no-sinks NotificationWait must short-circuit, not block"
    );
    assert_eq!(resp.code, ResponseCode::Success);
    let (_s, _h, _ct, body) = resp.render();
    let payload = &body[4..];
    // Success body: StatusCode(4)=0 · ErrorCode(4)=0 · EventPending(4)=0 ·
    // AuxBufSize(4)=0.
    assert_eq!(payload.len(), 16);
    let status = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    assert_eq!(status, 0, "known session -> StatusCode == 0");
    let event_pending = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
    assert_eq!(event_pending, 0, "no sinks -> EventPending == 0");
}

/// A backend OUTAGE while materialising a contact-photo attachment's cells
/// must be a retryable ROP error, not `Success` with typed NULLs: a client
/// reads NULL as "this contact has no photo/size" and caches that.
#[tokio::test]
async fn get_properties_specific_propagates_contact_photo_lookup_failure() {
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

    let cfg = Config {
        mapi_enabled: true,
        carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
        prefer_jmap_contacts: false,
        ..Config::test_with_mail_domain("example.com")
    };
    let carddav = crate::carddav::CarddavClient::new(&cfg).expect("carddav client");
    let state = MapiState::new(
        cfg.clone(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Attachment {
                email_id: "contact-x".into(),
                mailbox_id: String::new(),
                kind: crate::mapi::session::FolderKind::Contacts,
                attach_num: 0,
                blob_id: String::new(),
                name: "ContactPicture.jpg".into(),
                content_type: "image/jpeg".into(),
                size: None,
                is_new: false,
                owner_handle: 0,
            },
        );
    });

    // RopGetPropertiesSpecific: RopId(0x07) · LogonId(0) · InputHandle(3) ·
    // PropertySizeLimit(2 LE) · WantUnicode(2 LE) · TagCount(2 LE) · tags.
    // One tag: PR_ATTACH_SIZE (0x0E20) as PTYP_INTEGER32 (0x0003).
    let mut body = vec![0x07u8, 0, 3];
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&0x0003u16.to_le_bytes());
    body.extend_from_slice(&0x0E20u16.to_le_bytes());
    let mut cur = crate::mapi::rops::Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    let pw = secrecy::SecretString::from("pw");
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_GET_PROPERTIES_SPECIFIC,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: Some(&carddav),
            cfg: &cfg,
            username: "u@example.com",
            password: Some(&pw),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch");

    // RopErrorResponse: RopId · OutputHandleIndex · ReturnValue(4 LE).
    assert_eq!(out[0], 0x07);
    assert_eq!(out[1], 3);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(
        crate::mapi::rops::RopErrorCode::from_u32(rv),
        crate::mapi::rops::RopErrorCode::NetworkError,
        "a photo-lookup outage must be retryable, not Success+NULLs"
    );
}

/// A single property ROP whose encoded response would exceed the remaining
/// Execute budget is refused with a typed error BEFORE allocating, so one ROP
/// cannot overshoot the aggregate bound ([MS-OXCROPS] §2.2.15.1). The same
/// request succeeds once the budget is large enough, so removing the guard
/// makes this test fail.
#[tokio::test]
async fn get_properties_specific_refuses_a_response_past_the_execute_budget() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Message {
                backend_id: String::new(),
                mailbox_id: String::new(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: false,
            },
        );
    });
    // Three PT_STRING tags that materialise as typed NULLs (no backend), so
    // the encoded response is 3 x (2-byte type prefix) = 6 bytes.
    let mut body = vec![0x07u8, 0, 3];
    body.extend_from_slice(&0u16.to_le_bytes()); // PropertySizeLimit
    body.extend_from_slice(&0u16.to_le_bytes()); // WantUnicode
    body.extend_from_slice(&3u16.to_le_bytes()); // TagCount
    for _ in 0..3 {
        body.extend_from_slice(&0x001Fu16.to_le_bytes()); // PR_DISPLAY_NAME
        body.extend_from_slice(&0x001Au16.to_le_bytes()); // PT_STRING
    }
    let mut cur = crate::mapi::rops::Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    let pw = secrecy::SecretString::from("pw");
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_GET_PROPERTIES_SPECIFIC,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::test_with_mail_domain("example.com"),
            username: "u@example.com",
            password: Some(&pw),
            logon_id: 0,
            budget: 5,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch");
    assert_eq!(
        crate::mapi::rops::RopErrorCode::from_u32(u32::from_le_bytes([
            out[2], out[3], out[4], out[5]
        ])),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory,
        "a response past the budget is a typed error, not an oversized allocation"
    );

    // The SAME request fits once the budget covers it.
    let mut cur = crate::mapi::rops::Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let cfg = Config::test_with_mail_domain("example.com");
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_GET_PROPERTIES_SPECIFIC,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &cfg,
            username: "u@example.com",
            password: Some(&pw),
            logon_id: 0,
            budget: 64,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch");
    assert_eq!(out[0], 0x07);
    assert_eq!(
        crate::mapi::rops::RopErrorCode::from_u32(u32::from_le_bytes([
            out[2], out[3], out[4], out[5]
        ])),
        crate::mapi::rops::RopErrorCode::Success,
        "the guard must not reject a response that fits"
    );
}

/// Regression: the Execute-budget preflight charges EVERY requested
/// occurrence of a repeated tag, even though the value is materialised once
/// and encoded by reference. A guard that charged only the distinct values
/// would accept a response that is far past the budget.
#[tokio::test]
async fn get_properties_specific_charges_every_repeated_tag_occurrence() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Message {
                backend_id: String::new(),
                mailbox_id: String::new(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: false,
            },
        );
    });
    const REPEATS: usize = 100;
    // One PtypString tag repeated REPEATS times. Each occurrence materialises
    // a typed NULL (2 bytes) behind a 2-byte standard-row prefix, so the
    // response needs REPEATS * 4 bytes; the value itself is materialised once.
    let mut body = vec![0x07u8, 0, 3];
    body.extend_from_slice(&0u16.to_le_bytes()); // PropertySizeLimit
    body.extend_from_slice(&0u16.to_le_bytes()); // WantUnicode
    body.extend_from_slice(&u16::try_from(REPEATS).expect("count").to_le_bytes());
    for _ in 0..REPEATS {
        body.extend_from_slice(&0x001Fu16.to_le_bytes()); // PR_DISPLAY_NAME
        body.extend_from_slice(&0x001Au16.to_le_bytes()); // PT_STRING
    }
    let required = REPEATS * 4;

    let run = |budget: usize| {
        let state = &state;
        let sid = &sid;
        let body = body.clone();
        async move {
            let mut cur = crate::mapi::rops::Buf::new(&body);
            cur.take_u8().ok();
            let mut out = Vec::new();
            let snap = state.sessions.get(sid).expect("session");
            let pw = secrecy::SecretString::from("pw");
            execute_one_rop(
                crate::mapi::rops::RopId::ROP_GET_PROPERTIES_SPECIFIC,
                &mut cur,
                &mut out,
                &RopContext {
                    session_id: sid,
                    sessions: &state.sessions,
                    snap: &snap,
                    jmap: None,
                    caldav: None,
                    carddav: None,
                    cfg: &Config::test_with_mail_domain("example.com"),
                    username: "u@example.com",
                    password: Some(&pw),
                    logon_id: 0,
                    budget,
                    subscription_manager: None,
                    push_registry: &std::sync::Arc::new(
                        crate::jmap_push::PushMonitorRegistry::new(),
                    ),
                    storage: None,
                },
            )
            .await
            .expect("dispatch");
            out
        }
    };

    // One byte short of the required wire size is refused.
    let out = run(required - 1).await;
    assert_eq!(
        crate::mapi::rops::RopErrorCode::from_u32(u32::from_le_bytes([
            out[2], out[3], out[4], out[5]
        ])),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory,
        "a response one byte past the budget is refused"
    );
    // Exactly at the required size it succeeds and encodes every occurrence.
    let out = run(required).await;
    assert_eq!(
        crate::mapi::rops::RopErrorCode::from_u32(u32::from_le_bytes([
            out[2], out[3], out[4], out[5]
        ])),
        crate::mapi::rops::RopErrorCode::Success,
        "the guard must accept a response that exactly fits"
    );
    // 6-byte ROP header + 1 row-flag byte + REPEATS * 2-byte typed NULLs.
    assert_eq!(out.len(), 6 + 1 + REPEATS * 2);
}

/// Regression: a SECOND `SetColumns` on the same table must still
/// materialise real cells. The handler used to CONSUME the row's backend
/// `source` on the first QueryRows, so after a column-set change every row
/// fell back to typed NULLs (a table serving no property values).
#[tokio::test]
async fn set_columns_after_query_rows_rematerialises_from_retained_source() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let email = crate::jmap::JmapEmail {
        id: Some("M1".into()),
        subject: Some("Hello MAPI".into()),
        ..crate::jmap::JmapEmail::default()
    };
    let expected_mid = crate::mapi::store::message_id_from_jmap("M1");
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            5,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: crate::mapi::session::FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: Vec::new(),
                rows: vec![crate::mapi::session::TableRow {
                    row_id: expected_mid,
                    cells: Vec::new(),
                    source: Some(std::sync::Arc::new(email)
                        as std::sync::Arc<dyn std::any::Any + Send + Sync>),
                }],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 1,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });

    let set_columns = |tag_type: u16, tag_id: u16| {
        let mut b = vec![0x06u8, 0, 5, 0, 1, 0];
        b.extend_from_slice(&tag_type.to_le_bytes());
        b.extend_from_slice(&tag_id.to_le_bytes());
        b
    };
    let run = |body: Vec<u8>, rop: crate::mapi::rops::RopId| {
        let state = &state;
        let sid = &sid;
        async move {
            let mut cur = crate::mapi::rops::Buf::new(&body);
            cur.take_u8().ok();
            let mut out = Vec::new();
            let snap = state.sessions.get(sid).expect("session");
            execute_one_rop(
                rop,
                &mut cur,
                &mut out,
                &RopContext {
                    session_id: sid,
                    sessions: &state.sessions,
                    snap: &snap,
                    jmap: None,
                    caldav: None,
                    carddav: None,
                    cfg: &Config::default(),
                    username: "u@example.com",
                    password: None,
                    logon_id: 0,
                    budget: super::MAX_EXECUTE_RESPONSE_BYTES,
                    subscription_manager: None,
                    push_registry: &std::sync::Arc::new(
                        crate::jmap_push::PushMonitorRegistry::new(),
                    ),
                    storage: None,
                },
            )
            .await
            .expect("dispatch");
            out
        }
    };

    // First column set: PR_SUBJECT.
    run(
        set_columns(
            crate::mapi::data::PropertyType::PTYP_STRING.to_u16(),
            0x0037,
        ),
        crate::mapi::rops::RopId::ROP_SET_COLUMNS,
    )
    .await;
    // QueryRows: RopId(0x15) · LogonId(0) · InputHandle(5) · flags(0) ·
    // ForwardRead(0) · RowCount(1).
    let out = run(
        vec![0x15, 0, 5, 0, 0, 1, 0],
        crate::mapi::rops::RopId::ROP_QUERY_ROWS,
    )
    .await;
    assert_eq!(out[0], 0x15);
    assert_eq!(u16::from_le_bytes([out[7], out[8]]), 1, "one row served");
    let subj: Vec<u16> = (0..10)
        .map(|i| u16::from_le_bytes([out[10 + 2 * i], out[11 + 2 * i]]))
        .collect();
    assert_eq!(String::from_utf16_lossy(&subj), "Hello MAPI");

    // Second column set: PR_MID only. The retained source must serve it.
    // The client resets the table position between column sets (Outlook
    // does the same), so emulate that with RopResetTable.
    run(
        set_columns(
            crate::mapi::data::PropertyType::PTYP_INTEGER64.to_u16(),
            store::PR_MID,
        ),
        crate::mapi::rops::RopId::ROP_SET_COLUMNS,
    )
    .await;
    // RopResetTable: RopId(0x81) · LogonId(0) · InputHandle(5).
    run(vec![0x81, 0, 5], crate::mapi::rops::RopId::ROP_RESET_TABLE).await;
    let out = run(
        vec![0x15, 0, 5, 0, 0, 1, 0],
        crate::mapi::rops::RopId::ROP_QUERY_ROWS,
    )
    .await;
    assert_eq!(u16::from_le_bytes([out[7], out[8]]), 1, "one row served");
    let mid = i64::from_le_bytes([
        out[10], out[11], out[12], out[13], out[14], out[15], out[16], out[17],
    ]);
    assert_eq!(
        mid as u64, expected_mid,
        "PR_MID must be materialised after a column-set change"
    );
}

/// A `RopQueryRows` against a contents-table whose rows carry a cached
/// `JmapEmail` source must materialise real `PR_SUBJECT` and `PR_MID`
/// cells (not typed NULLs). This is the core Phase-2 wiring: the
/// dispatcher's earlier stages produce bare row ids; the QueryRows arm
/// consults the row's `source` to drive `store::email_to_cells`.
/// `PropertyValue::encoded_size` must be the exact length `encode` writes,
/// because `PropertySizeLimit` decisions are made from it without building the
/// bytes.
#[test]
fn property_value_encoded_size_matches_the_encoder() {
    use crate::mapi::data::PropertyValue;
    let values = vec![
        PropertyValue::Null,
        PropertyValue::Boolean(true),
        PropertyValue::Integer16(-2),
        PropertyValue::Integer32(9),
        PropertyValue::Integer64(1 << 40),
        PropertyValue::Floating32(1.5),
        PropertyValue::Floating64(2.5),
        PropertyValue::Currency(3),
        PropertyValue::Time(4),
        PropertyValue::Guid([7u8; 16]),
        PropertyValue::ErrorCode(0x8007_000E),
        PropertyValue::String("héllo".into()),
        PropertyValue::String8("hello".into()),
        PropertyValue::Binary(vec![0u8; 300]),
        PropertyValue::Opaque {
            property_type: crate::mapi::data::PropertyType::PTYP_INTEGER32,
            bytes: vec![1, 2, 3],
        },
    ];
    for v in values {
        let mut buf = Vec::new();
        v.encode(&mut buf);
        assert_eq!(v.encoded_size(), buf.len(), "size for {v:?}");
    }
}

/// Every encoder cap is pinned AT the cap and ONE PAST it: `encoded_size` must
/// equal the bytes `encode` writes in both cases (a `>`/`>=` slip in either
/// half would admit an oversize value into a response sized from the other).
#[test]
fn property_value_encoded_size_matches_the_encoder_at_every_cap() {
    use crate::mapi::data::PropertyValue;
    // PtypString caps at u16::MAX/2 code units (the terminating NUL must fit).
    let string_cap = u16::MAX as usize / 2;
    // PtypString8 / PtypBinary cap at u16::MAX bytes.
    let byte_cap = u16::MAX as usize;
    let values = vec![
        PropertyValue::String("x".repeat(string_cap)),
        PropertyValue::String("x".repeat(string_cap + 1)),
        PropertyValue::String8("x".repeat(byte_cap)),
        PropertyValue::String8("x".repeat(byte_cap + 1)),
        PropertyValue::Binary(vec![0u8; byte_cap]),
        PropertyValue::Binary(vec![0u8; byte_cap + 1]),
    ];
    for v in values {
        let mut buf = Vec::new();
        v.encode(&mut buf);
        assert_eq!(v.encoded_size(), buf.len(), "cap parity for {v:?}");
    }
    // The declared sizes are the CAPS, not the input lengths: one past the cap
    // encodes exactly as the cap does (never larger).
    let at = PropertyValue::Binary(vec![0u8; byte_cap]);
    let past = PropertyValue::Binary(vec![0u8; byte_cap + 1]);
    assert_eq!(at.encoded_size(), past.encoded_size());
    assert_eq!(past.encoded_size(), 2 + byte_cap);
}

/// `PropertySizeLimit` is inclusive: a value whose encoded size EQUALS the
/// limit is served, one byte over is replaced by the typed error
/// ([MS-OXCPRPT] §2.2.2.2). A `>=` slip in `apply_property_size_limit` would
/// drop a value that fits.
#[test]
fn property_size_limit_is_inclusive_at_the_boundary() {
    use crate::mapi::data::PropertyValue;
    // "x"*49 encodes to 49*2 + 2 = 100 bytes (UTF-16LE + NUL).
    let exact = PropertyValue::String("x".repeat(49));
    assert_eq!(exact.encoded_size(), 100);
    let mut at = vec![exact.clone()];
    super::apply_property_size_limit(&mut at, &[], 100);
    assert!(
        matches!(at[0], PropertyValue::String(_)),
        "at the limit: kept"
    );
    let mut over = vec![exact];
    super::apply_property_size_limit(&mut over, &[], 99);
    assert!(
        matches!(over[0], PropertyValue::ErrorCode(_)),
        "one byte over: replaced"
    );
}

/// [MS-OXCPRPT] §2.2.2.2: a value larger than `PropertySizeLimit` is returned
/// as `PtypErrorCode`/`NotEnoughMemory`, never as the oversized bytes. A zero
/// limit is unbounded.
#[test]
fn property_size_limit_substitutes_oversized_values_with_error_codes() {
    use crate::mapi::data::PropertyValue;
    let mut cells = vec![
        PropertyValue::String("x".repeat(100)),
        PropertyValue::Integer32(7),
        PropertyValue::Binary(vec![0u8; 40]),
    ];
    super::apply_property_size_limit(&mut cells, &[], 16);
    assert!(matches!(cells[0], PropertyValue::ErrorCode(0x8007_000E)));
    assert!(matches!(cells[1], PropertyValue::Integer32(7)));
    assert!(matches!(cells[2], PropertyValue::ErrorCode(0x8007_000E)));
    let mut unbounded = vec![PropertyValue::String("x".repeat(100))];
    super::apply_property_size_limit(&mut unbounded, &[], 0);
    assert!(matches!(unbounded[0], PropertyValue::String(_)));
}

/// [MS-OXCPRPT] §2.2.2.2: a typed default the encoder emits must also respect
/// `PropertySizeLimit`. A `Null` GUID cell encodes as a 16-byte zero GUID, so
/// a limit of 8 must substitute it, while 16 keeps it.
#[test]
fn property_size_limit_charges_the_typed_default_of_a_null_cell() {
    use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
    let tag = PropertyTag::new(PropertyType::PTYP_GUID, 0x1234);
    let mut at = vec![PropertyValue::Null];
    super::apply_property_size_limit(&mut at, &[tag], 16);
    assert!(
        matches!(at[0], PropertyValue::Null),
        "a 16-byte GUID fits a limit of 16"
    );
    let mut over = vec![PropertyValue::Null];
    super::apply_property_size_limit(&mut over, &[tag], 8);
    assert!(
        matches!(over[0], PropertyValue::ErrorCode(0x8007_000E)),
        "an 8-byte limit must substitute the 16-byte typed default"
    );
}

/// A single `RopQueryRows` must not blow the aggregate Execute budget: it
/// stops encoding rows once the remaining budget is spent. `RowCount` is a
/// MAXIMUM ([MS-OXCTABL] §2.2.5.4.1), so serving fewer rows is legal and the
/// client asks for the next page.
#[tokio::test]
async fn query_rows_clamps_its_rows_to_the_execute_budget() {
    let (state, sid) = state_with_session();
    let subject = "x".repeat(100);
    let rows: Vec<crate::mapi::session::TableRow> = (0..10)
        .map(|i| crate::mapi::session::TableRow {
            row_id: i,
            cells: vec![crate::mapi::data::PropertyValue::String(subject.clone())],
            source: None,
        })
        .collect();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            5,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: crate::mapi::session::FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: vec![crate::mapi::data::PropertyTag::new(
                    crate::mapi::data::PropertyType::PTYP_STRING,
                    crate::mapi::store::PR_SUBJECT,
                )],
                rows,
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 10,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });
    // RopQueryRows (0x15) · LogonId(0) · handle(5) · Flags(0) · ForwardRead(0)
    // · RowCount(10 LE).
    let body = [0x15u8, 0, 5, 0, 0, 10, 0];
    // A generous budget serves every requested row.
    let out = dispatch_budgeted(&state, &sid, &body, 1 << 20).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(u16::from_le_bytes(out[7..9].try_into().expect("count")), 10);
    // Rewind the table cursor for the second page.
    state.sessions.with_session_mut(&sid, |s| {
        if let Some(crate::mapi::session::Handle::Table {
            is_hierarchy: false,
            is_contents: true,
            cursor,
            ..
        }) = s.handle_mut(5)
        {
            *cursor = 0;
        }
    });
    // A small budget truncates the page well before all ten rows, but still
    // serves at least one (progress) and stays near the budget.
    let out = dispatch_budgeted(&state, &sid, &body, 300).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let served = u16::from_le_bytes(out[7..9].try_into().expect("count"));
    assert!(
        (1..10).contains(&served),
        "a 300-byte budget serves some, not all, rows: {served}"
    );
    // A row is appended only when it FITS the remaining budget, so the
    // response never overshoots the budget (the old append-then-check served
    // a row that spilled past it). The first row is the only permitted
    // overshoot, and here it fits comfortably.
    assert!(
        out.len() <= 300,
        "the response must not exceed the budget, got {}",
        out.len()
    );
}

#[tokio::test]
async fn query_rows_materialises_email_subject_and_mid() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });

    // Build a JmapEmail with a known subject + JMAP id, then install a
    // Table handle (index 5) whose single row carries it as the source.
    let email = crate::jmap::JmapEmail {
        id: Some("M1".into()),
        subject: Some("Hello MAPI".into()),
        ..crate::jmap::JmapEmail::default()
    };
    let expected_mid = crate::mapi::store::message_id_from_jmap("M1");
    state.sessions.with_session_mut(&sid, |s| {
        let row = crate::mapi::session::TableRow {
            row_id: expected_mid,
            cells: Vec::new(),
            source: Some(
                std::sync::Arc::new(email) as std::sync::Arc<dyn std::any::Any + Send + Sync>
            ),
        };
        s.set_handle(
            5,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: crate::mapi::session::FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: Vec::new(),
                rows: vec![row],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 1,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });

    // Column set: PR_SUBJECT (PtypString=0x001F + id 0x0037) + PR_MID
    // (PtypInteger64=0x0014 + id 0x674A).
    // MS-OXCDATA ┬¦2.9 PropertyTag wire order is PropertyType(2 LE) THEN PropertyId(2 LE).
    let set_columns_body: Vec<u8> = {
        let mut b = Vec::new();
        // RopId(0x06) ┬Ę LogonId(0) ┬Ę InputHandleIndex(5) ┬Ę SetColumnFlags(0)
        // ┬Ę PropertyTagCount(2 LE = 2) ┬Ę [tag1][tag2]
        b.extend_from_slice(&[0x06, 0, 5, 0, 2, 0]);
        b.extend_from_slice(
            &crate::mapi::data::PropertyType::PTYP_STRING
                .to_u16()
                .to_le_bytes(),
        );
        b.extend_from_slice(&0x0037u16.to_le_bytes()); // PR_SUBJECT id
        b.extend_from_slice(
            &crate::mapi::data::PropertyType::PTYP_INTEGER64
                .to_u16()
                .to_le_bytes(),
        );
        b.extend_from_slice(&store::PR_MID.to_le_bytes());
        b
    };
    let mut cur = crate::mapi::rops::Buf::new(&set_columns_body);
    cur.take_u8().ok(); // consume RopId
    let mut out_sc = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    let ctx = RopContext {
        session_id: &sid,
        sessions: &state.sessions,
        snap: &snap,
        jmap: None,
        caldav: None,
        carddav: None,
        cfg: &Config::default(),
        username: "u@example.com",
        password: None,
        logon_id: 0,
        budget: super::MAX_EXECUTE_RESPONSE_BYTES,
        subscription_manager: None,
        push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
        storage: None,
    };
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_SET_COLUMNS,
        &mut cur,
        &mut out_sc,
        &ctx,
    )
    .await
    .expect("set_columns dispatch");

    // QueryRows: RopId(0x15) ┬Ę LogonId(0) ┬Ę InputHandleIndex(5) ┬Ę
    // QueryRowsFlags(0) ┬Ę ForwardRead(0) ┬Ę RowCount(2 LE = 1)
    let qr_body: Vec<u8> = vec![0x15, 0, 5, 0, 0, 1, 0];
    let mut cur2 = crate::mapi::rops::Buf::new(&qr_body);
    cur2.take_u8().ok(); // consume RopId
    let mut out_qr = Vec::new();
    let snap2 = state.sessions.get(&sid).expect("session");
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_QUERY_ROWS,
        &mut cur2,
        &mut out_qr,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap2,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("query_rows dispatch");

    // Response: RopId(0x15) ┬Ę InputHandleIndex(5) ┬Ę ReturnValue(4 LE=0)
    // ┬Ę Origin(1) ┬Ę RowCount(2 LE=1) ┬Ę flag(1)=0 ┬Ę <subject cell> ┬Ę <mid cell>
    assert_eq!(out_qr[0], 0x15);
    assert_eq!(out_qr[1], 5);
    let rv = u32::from_le_bytes([out_qr[2], out_qr[3], out_qr[4], out_qr[5]]);
    assert_eq!(
        crate::mapi::rops::RopErrorCode::from_u32(rv),
        crate::mapi::rops::RopErrorCode::Success
    );
    // off 6 = Origin; off 7..9 = RowCount.
    let row_count = u16::from_le_bytes([out_qr[7], out_qr[8]]);
    assert_eq!(row_count, 1, "row_count");
    // First byte of row data is the StandardPropertyRow flag (0).
    assert_eq!(out_qr[9], 0u8, "row flag");
    // PR_SUBJECT cell per MS-OXCDATA ┬¦2.11.2.1: UTF-16LE code units
    // INCLUDING the 0x0000 terminator, with NO length prefix.
    // "Hello MAPI" is 10 code units ŌåÆ 22 bytes (no length word).
    let subj_u16: Vec<u16> = (0..10)
        .map(|i| u16::from_le_bytes([out_qr[10 + 2 * i], out_qr[11 + 2 * i]]))
        .collect();
    let subj = String::from_utf16_lossy(&subj_u16);
    assert_eq!(subj, "Hello MAPI");
    // Terminating NUL (0x0000) at out_qr[30..32].
    assert_eq!(
        u16::from_le_bytes([out_qr[30], out_qr[31]]),
        0,
        "subject NUL"
    );
    // PR_MID cell: 8-byte LE Integer64 == expected_mid immediately after.
    let mid_off = 10 + 10 * 2 + 2; // skip body(20) + NUL(2)
    let packed = i64::from_le_bytes([
        out_qr[mid_off],
        out_qr[mid_off + 1],
        out_qr[mid_off + 2],
        out_qr[mid_off + 3],
        out_qr[mid_off + 4],
        out_qr[mid_off + 5],
        out_qr[mid_off + 6],
        out_qr[mid_off + 7],
    ]);
    assert_eq!(packed as u64, expected_mid, "PR_MID matches row id");
}

/// Regression: `RopOpenFolder` wire (`RopId(0x02)┬ĘLogonId┬ĘInputHandle┬ĘOutputHandle
/// ┬ĘFolderId(8 LE)┬ĘOpenModeFlags(1)`) must reach the dispatcher's
/// folder-open path with the **real** input/output-handle indices and not
/// bytes shifted by one. A previous implementation called
/// `RopHeader4::decode` after the dispatcher had already consumed the
/// leading `RopId` byte, so `RopHeader4` re-read the LogonId as the RopId,
/// the InputHandle as the LogonId, the OutputHandle as the InputHandle,
/// and the high byte of FolderId as the OutputHandle ŌĆö corrupting both
/// the output-handle index the response echoes and the folder resolution.
#[tokio::test]
async fn execute_rop_open_folder_handles_header_after_ropid() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 7;
    const OUTPUT_HANDLE: u8 = 11;
    const FOLDER_ID: u64 = 0x0123_4567_89AB_CDEF;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: "I".into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });

    // Wire: RopId┬ĘLogonId┬ĘInput┬ĘOutput┬ĘFolderId(8 LE)┬ĘOpenModeFlags(1) = 13 bytes.
    let mut body = vec![0x02u8, /*LogonId*/ 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
    body.extend_from_slice(&FOLDER_ID.to_le_bytes());
    body.push(0); // OpenModeFlags (Open mode = 0).

    let mut cur = crate::mapi::rops::Buf::new(&body);
    cur.take_u8().ok(); // consume RopId ŌĆö matches the runtime dispatcher.
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_OPEN_FOLDER,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("open folder dispatch");

    // RopOpenFolderSuccess: RopId(0x02) ┬Ę OutputHandleIndex ┬Ę ReturnValue(4 LE)
    // ┬Ę HasRules(1) ┬Ę IsGhosted(1).
    assert_eq!(out.len(), 8, "open_folder response length");
    assert_eq!(out[0], 0x02, "echoed RopId");
    assert_eq!(out[1], OUTPUT_HANDLE, "output handle index (NOT shifted)");
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::Success,
        "open_folder return value"
    );
    assert_eq!(out[6], 0, "has_rules");
    assert_eq!(out[7], 0, "is_ghosted");

    // The output handle must now point at the same folder the input
    // handle resolved to ("I"); a header-skew bug would have resolved it
    // from handle index == high byte of FolderId (i.e. index 0xEF), and
    // that handle doesn't exist on the session.
    let snap2 = state.sessions.get(&sid).expect("session2");
    match snap2.handles.get(&OUTPUT_HANDLE) {
        Some(crate::mapi::session::Handle::Folder { backend_id, .. }) => {
            assert_eq!(backend_id, "I", "open_folder installed output handle");
        }
        other => panic!("output handle not a Folder: {other:?}"),
    }
}

/// `RopOpenFolder` must open the folder named by `FolderId` ([MS-OXCFOLD]
/// §2.2.1.1.1), NOT the folder the input handle points at: a Root handle
/// carrying a child's FID must resolve to the child. With the live
/// hierarchy enumerable, the FID is inverted against the projection and the
/// output handle carries the TARGET's backend id, not the handle's.
#[tokio::test]
async fn execute_rop_open_folder_resolves_folder_id_not_input_handle() {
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-target"],"total":1}),
                "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                    {"id":"mbx-target","name":"Target","parentId":null}
                ]}),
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

    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.clone();
    cfg.email_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 3;
    const OUTPUT_HANDLE: u8 = 9;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: "mbx-other".into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });

    let target_fid = crate::mapi::store::folder_id_from_backend("mbx-target");
    let mut body = vec![0x02u8, 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
    body.extend_from_slice(&target_fid.to_le_bytes());
    body.push(0);
    let mut cur = crate::mapi::rops::Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    let password = secrecy::SecretString::from("pw");
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_OPEN_FOLDER,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: Some(&jmap),
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: Some(&password),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("open folder dispatch");

    assert_eq!(out[0], 0x02, "echoed RopId");
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::Success,
        "open_folder return value"
    );
    let snap2 = state.sessions.get(&sid).expect("session2");
    match snap2.handles.get(&OUTPUT_HANDLE) {
        Some(crate::mapi::session::Handle::Folder { backend_id, .. }) => {
            assert_eq!(
                backend_id, "mbx-target",
                "the output handle must carry the FOLDER ID's backend, not the input handle's"
            );
        }
        other => panic!("output handle not a Folder: {other:?}"),
    }

    // An UNKNOWN FolderId with an enumerable hierarchy must fail (the input
    // handle is not the requested folder), never silently open the handle.
    let unknown_fid = crate::mapi::store::folder_id_from_backend("mbx-does-not-exist");
    let mut body2 = vec![0x02u8, 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
    body2.extend_from_slice(&unknown_fid.to_le_bytes());
    body2.push(0);
    let mut cur2 = crate::mapi::rops::Buf::new(&body2);
    cur2.take_u8().ok();
    let mut out2 = Vec::new();
    let snap3 = state.sessions.get(&sid).expect("session3");
    execute_one_rop(
        crate::mapi::rops::RopId::ROP_OPEN_FOLDER,
        &mut cur2,
        &mut out2,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap3,
            jmap: Some(&jmap),
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: Some(&password),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("open folder dispatch (unknown fid)");
    // Failure response is the 6-byte envelope (RopId ┬Ę OutputHandleIndex ┬Ę
    // ReturnValue).
    assert_eq!(out2.len(), 6, "open_folder failure response length");
    let rv2 = u32::from_le_bytes([out2[2], out2[3], out2[4], out2[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv2),
        RopErrorCode::NotFound,
        "an unknown FolderId must not open the input handle's folder"
    );
}

/// `RopCreateMessage` must install a `Message { is_new: true }` handle at the
/// client's OutputHandleIndex and echo `RopId(0x06) ┬Ę OutputHandleIndex
/// ┬Ę Success ┬Ę HasMessageId=1 ┬Ę MessageId(8 LE=0 placeholder)`, even with
/// no JMAP backend configured ŌĆö the draft is not persisted until the
/// subsequent `RopSaveChangesMessage`.
#[tokio::test]
async fn execute_rop_create_message_installs_new_message_handle() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 3;
    const OUTPUT_HANDLE: u8 = 9;
    const FOLDER_ID: u64 = 0x0123_4567_89AB_CDEF;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: "drafts-mbox".into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });
    // Wire: RopId(0x06) ┬Ę LogonId(0) ┬Ę InputHandle(3) ┬Ę OutputHandle(9)
    // ┬Ę CodePageId(2 LE=0) ┬Ę FolderId(8 LE) ┬Ę AssociatedFlag(1=0) = 13 bytes.
    let mut body = vec![0x06u8, 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
    body.extend_from_slice(&0u16.to_le_bytes()); // CodePageId
    body.extend_from_slice(&FOLDER_ID.to_le_bytes());
    body.push(0); // AssociatedFlag
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: None,
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    // RopCreateMessageSuccess: RopId ┬Ę OutputHandleIndex ┬Ę RV(4) ┬Ę
    // HasMessageId(1) ┬Ę MessageId(8 LE placeholder).
    assert_eq!(payload[0], 0x06, "echoed RopId");
    assert_eq!(payload[1], OUTPUT_HANDLE, "output handle (NOT shifted)");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    assert_eq!(payload[6], 1, "HasMessageId present");
    let mid = u64::from_le_bytes(payload[7..15].try_into().unwrap());
    assert_eq!(mid, 0, "placeholder MessageId until SaveChanges");
    // The OUTPUT handle is a new Message bound to the drafts mailbox.
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&OUTPUT_HANDLE) {
        Some(crate::mapi::session::Handle::Message {
            backend_id,
            mailbox_id,
            is_new,
            ..
        }) => {
            assert!(backend_id.is_empty(), "no backend id until save");
            assert_eq!(mailbox_id, "drafts-mbox");
            assert!(*is_new, "is_new until SaveChanges");
        }
        other => panic!("output handle not a new Message: {other:?}"),
    }
}

/// `RopSaveChangesMessage` without a JMAP backend must emit
/// `RopNotFound` instead of a silent Success, and must NOT corrupt the
/// session. This guards against the regression where the write path
/// reported `Success` with no work done.
#[tokio::test]
async fn execute_rop_save_changes_message_without_backend_emits_not_found() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    // No jmap_base ŌåÆ jmap backend is None at dispatch time.
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const RESPONSE_HANDLE: u8 = 2;
    const INPUT_HANDLE: u8 = 4;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Message {
                backend_id: String::new(),
                mailbox_id: "drafts-mbox".into(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: true,
            },
        );
    });
    // Wire: RopId(0x0C) ┬Ę LogonId(0) ┬Ę ResponseHandleIndex(2)
    // ┬Ę InputHandleIndex(4) ┬Ę SaveFlags(0).
    let body: Vec<u8> = vec![0x0C, 0, RESPONSE_HANDLE, INPUT_HANDLE, 0];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x0C, "echoed RopId");
    // RopSaveChangesMessageSuccess: RopId ┬Ę ResponseHandleIndex ┬Ę RV(4) ┬Ę
    // InputHandleIndex ┬Ę MessageId(8).
    assert_eq!(payload[1], RESPONSE_HANDLE, "response handle echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::NotFound,
        "no JMAP backend ŌćÆ NotFound, not silent Success"
    );
    assert_eq!(
        payload.len(),
        6,
        "a failure response carries no InputHandleIndex/MessageId (MS-OXCROPS §2.2.6.3.2)"
    );
}

/// `RopSetProperties` on a Contacts/Calendar message handle must answer
/// `MAPI_E_NO_SUPPORT` ([MS-OXCROPS] §2.2.8.6.1): those messages mirror a
/// CardDAV/CalDAV/JMAP object, and the scalar patch this ROP applies is
/// `Email/set`-only, so applying it would address a foreign (row-id)
/// backend id on the wrong endpoint and surface a bogus `DiskError`.
#[tokio::test]
async fn execute_rop_set_properties_rejects_contact_and_calendar_messages() {
    for kind in [
        crate::mapi::session::FolderKind::Contacts,
        crate::mapi::session::FolderKind::Calendar,
    ] {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 3;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Message {
                    // A Contacts/Calendar message handle carries the HEX
                    // row id, not a JMAP email id.
                    backend_id: "0000000000000007".into(),
                    mailbox_id: "contacts-mbox".into(),
                    kind,
                    is_new: false,
                },
            );
        });
        // Wire: RopId(0x0A) · LogonId(0) · InputHandleIndex(3)
        // · PropertyValueSize(2 LE = 2) · PropertyValueCount(2 LE = 0).
        let body: Vec<u8> = vec![0x0A, 0, INPUT_HANDLE, 2, 0, 0, 0];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x0A, "echoed RopId ({kind:?})");
        assert_eq!(payload[1], INPUT_HANDLE, "handle index ({kind:?})");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::NoSupport,
            "{kind:?} message must answer NO_SUPPORT, not attempt Email/set"
        );
        // The failure envelope is exactly 6 bytes: no problem array.
        assert_eq!(payload.len(), 6, "{kind:?}");
    }
}

/// `RopSaveChangesMessage` with a dirty body stream commits the staged bytes
/// as an RFC 5322 `Email/import`; with no JMAP backend configured the save
/// answers the retryable `NotFound` (never a silent Success) and the body
/// stays staged on the message for the retry.
#[tokio::test]
async fn execute_rop_save_changes_message_dirty_body_stream_is_staged() {
    let (state, sid) = state_with_session();
    const RESPONSE_HANDLE: u8 = 2;
    const INPUT_HANDLE: u8 = 4;
    const STREAM_HANDLE: u8 = 5;
    // A draft mail message the body-stream is owned by.
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Message {
                backend_id: "m1".into(),
                mailbox_id: "drafts-mbox".into(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: true,
            },
        );
    });
    // A dirty body stream owned by the message handle (PR_BODY, wrote some
    // bytes, not read-only).
    let body_tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING8,
        crate::mapi::store::PR_BODY,
    );
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            STREAM_HANDLE,
            crate::mapi::session::Handle::Stream {
                source_handle_index: INPUT_HANDLE,
                kind: crate::mapi::session::FolderKind::Mail,
                backend_id: "m1".into(),
                mailbox_id: "drafts-mbox".into(),
                property_tag: body_tag,
                data: Some(std::sync::Arc::new(parking_lot::RwLock::new(
                    b"new body".to_vec(),
                ))),
                known_len: None,
                cursor: 8,
                is_dirty: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                read_only: false,
            },
        );
    });
    // Wire: RopId(0x0C) - LogonId(0) - ResponseHandleIndex(2)
    // - InputHandleIndex(4) - SaveFlags(0).
    let body: Vec<u8> = vec![0x0C, 0, RESPONSE_HANDLE, INPUT_HANDLE, 0];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x0C, "echoed RopId");
    assert_eq!(payload[1], RESPONSE_HANDLE, "response handle echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::NotFound,
        "no backend -> retryable NotFound, not silent Success"
    );
    assert_eq!(
        payload.len(),
        6,
        "a failure response carries no InputHandleIndex/MessageId (MS-OXCROPS §2.2.6.3.2)"
    );
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(INPUT_HANDLE).cloned())
        .flatten()
        .expect("the staged composition");
    assert_eq!(
        staged.body_text.as_deref(),
        Some("new body"),
        "the dirty stream bytes survive a failed save"
    );
}

/// `RopSaveChangesMessage` with NO dirty body stream still proceeds to the
/// backend create path (and, with no JMAP backend configured, emits
/// `NotFound` rather than `NoSupport`), proving the dirty-body guard does
/// not over-trigger.
#[tokio::test]
async fn execute_rop_save_changes_message_clean_message_falls_through_to_backend() {
    let (state, sid) = state_with_session();
    const RESPONSE_HANDLE: u8 = 2;
    const INPUT_HANDLE: u8 = 4;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Message {
                backend_id: "m1".into(),
                mailbox_id: "drafts-mbox".into(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: true,
            },
        );
    });
    let body: Vec<u8> = vec![0x0C, 0, RESPONSE_HANDLE, INPUT_HANDLE, 0];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    // No backend -> NotFound (not NoSupport): the dirty-body guard gated out.
    assert_ne!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::NoSupport,
        "clean message must not trigger the dirty-body NoSupport path"
    );
}

/// `RopDeleteMessages` against a non-mail folder (e.g. a root handle)
/// must yield `RopNoSupport` so the client reacts instead of a silent
/// success, and the cursor must be advanced exactly past the message-id
/// array so a chained ROP can resume.
#[tokio::test]
async fn execute_rop_delete_messages_non_mail_folder_emits_no_support() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 1;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: "ROOT".into(),
                kind: crate::mapi::session::FolderKind::Root,
            },
        );
    });
    // Wire: RopId(0x1E) ┬Ę LogonId(0) ┬Ę InputHandle(1) ┬Ę WantAsynchronous(0)
    // ┬Ę NotifyNonRead(0) ┬Ę MessageIdCount(2 LE=1) ┬Ę MessageId(8 LE=42).
    let mut body = vec![0x1Eu8, 0, INPUT_HANDLE, 0, 0];
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&42u64.to_le_bytes());
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x1E, "echoed RopId");
    assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::NoSupport,
        "non-mail folder ŌćÆ NoSupport"
    );
    assert_eq!(payload[6], 0, "PartialCompletion=0");
}

/// `RopSubmitMessage` against an unsaved (`is_new`) draft persists the
/// composition first (so the send has a backend message), and with no JMAP
/// backend configured answers the retryable `NotFound` rather than a fake
/// success.
#[tokio::test]
async fn execute_rop_submit_message_unsaved_draft_saves_first() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 7;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Message {
                backend_id: String::new(),
                mailbox_id: "drafts-mbox".into(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: true,
            },
        );
    });
    // Wire: RopId(0x32) ┬Ę LogonId(0) ┬Ę InputHandle(7) ┬Ę SubmitFlags(0).
    let body: Vec<u8> = vec![0x32, 0, INPUT_HANDLE, 0];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x32, "echoed RopId");
    assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::NotFound,
        "no backend -> retryable NotFound"
    );
    assert!(
        state
            .sessions
            .with_session_mut(&sid, |s| s.compose(INPUT_HANDLE).is_some())
            .unwrap_or(false),
        "the composition was staged before the submit attempt"
    );
}

/// `RopTransportSend` failure (no JMAP backend) must emit the FAILURE
/// response shape `RopId ┬Ę InputHandleIndex ┬Ę ReturnValue(4)` ŌĆö NOT the
/// success shape that adds `NoPropertiesReturned ┬Ę PropertyValueCount`.
/// A regression earlier emitted the success envelope with a non-Success
/// return value, which Outlook misparsed.
#[tokio::test]
async fn execute_rop_transport_send_failure_emits_failure_envelope() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 5;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Message {
                backend_id: "MABC".into(),
                mailbox_id: "sent-mbox".into(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: false,
            },
        );
    });
    // Wire: RopId(0x4A) ┬Ę LogonId(0) ┬Ę InputHandle(5).
    let body: Vec<u8> = vec![0x4A, 0, INPUT_HANDLE];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    // Failure envelope is exactly 6 bytes: RopId ┬Ę InputHandleIndex ┬Ę RV(4).
    assert_eq!(payload.len(), 6, "transport-send failure envelope length");
    assert_eq!(payload[0], 0x4A, "echoed RopId");
    assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(
        RopErrorCode::from_u32(rv),
        RopErrorCode::NotFound,
        "no JMAP backend ŌćÆ NotFound"
    );
}

/// `email_recipients` dedupes across to/cc/bcc and skips empty addresses.
#[test]
fn email_recipients_dedupes_and_skips_empty() {
    use crate::jmap::{JmapEmail, JmapEmailAddress};
    let e = JmapEmail {
        to: Some(vec![
            JmapEmailAddress {
                name: None,
                email: Some("a@x.com".into()),
            },
            JmapEmailAddress {
                name: None,
                email: Some("b@x.com".into()),
            },
        ]),
        cc: Some(vec![
            JmapEmailAddress {
                name: None,
                email: Some("a@x.com".into()),
            }, // dup of to
            JmapEmailAddress {
                name: None,
                email: Some("".into()),
            }, // empty, skipped
        ]),
        bcc: Some(vec![JmapEmailAddress {
            name: None,
            email: Some("c@x.com".into()),
        }]),
        ..Default::default()
    };
    let rcpts = super::email_recipients(&e);
    assert_eq!(rcpts, vec!["a@x.com", "b@x.com", "c@x.com"]);
}

/// A `RopMoveCopyMessages` request against two non-mail handles must
/// emit `NoSupport` and echo the SOURCE handle index (per ┬¦2.2.4.6.2 the
/// response's first byte after RopId is the SourceHandleIndex, NOT the
/// dest).
#[tokio::test]
async fn execute_rop_move_copy_messages_non_mail_emits_no_support() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const SRC_HANDLE: u8 = 2;
    const DEST_HANDLE: u8 = 8;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            SRC_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: "ROOT".into(),
                kind: crate::mapi::session::FolderKind::Root,
            },
        );
        s.set_handle(
            DEST_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: "ROOT".into(),
                kind: crate::mapi::session::FolderKind::Root,
            },
        );
    });
    // Wire: RopId(0x33) ┬Ę LogonId(0) ┬Ę SourceHandle(2) ┬Ę DestHandle(8)
    // ┬Ę MessageIdCount(2 LE=1) ┬Ę MessageId(8 LE=7) ┬Ę WantAsync(0) ┬Ę WantCopy(0).
    let mut body = vec![0x33u8, 0, SRC_HANDLE, DEST_HANDLE];
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&7u64.to_le_bytes());
    body.push(0); // WantAsynchronous
    body.push(0); // WantCopy (move)
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x33, "echoed RopId");
    assert_eq!(payload[1], SRC_HANDLE, "SOURCE handle echoed (not dest)");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NoSupport);
    assert_eq!(payload[6], 0, "PartialCompletion=0");
}

#[test]
fn outcome_to_code_maps_success_to_success() {
    let o = crate::jmap::EmailSetOutcome {
        updated: vec!["M-1".to_string()],
        not_updated: Vec::new(),
        not_updated_types: Vec::new(),
        method_error: None,
        method_error_type: None,
    };
    assert_eq!(outcome_to_code(o, "M-1", "test"), RopErrorCode::Success);
}

#[test]
fn outcome_to_code_rejects_unconfirmed_update() {
    // RFC 8621 §5.3 lists every applied object in `updated`. A response
    // with neither an `updated` nor a `notUpdated` entry for the id has
    // not confirmed the write; treating it as success acknowledged a
    // change the backend never applied (Roadmap §5 gap 2).
    for updated in [Vec::new(), vec!["other".to_string()]] {
        let o = crate::jmap::EmailSetOutcome {
            updated,
            not_updated: Vec::new(),
            not_updated_types: Vec::new(),
            method_error: None,
            method_error_type: None,
        };
        assert_eq!(
            outcome_to_code(o, "M-1", "test"),
            RopErrorCode::DiskError,
            "an unconfirmed update must not be success"
        );
    }
}

#[test]
fn outcome_to_code_maps_per_id_rejection_to_disk_error() {
    // A `notUpdated` entry used to be masked as Success because the prior
    // handler called `update_email` (which returned `Ok(())`) and mapped
    // every `Ok` to `Success`. The new `update_email_checked` path
    // surfaces the rejection and `outcome_to_code` MUST turn it into a
    // MAPI DiskError so Outlook surfaces it (qodo #3/#5, cubic #23).
    let o = crate::jmap::EmailSetOutcome {
        updated: Vec::new(),
        not_updated: vec![("M-2".to_string(), "notFound".to_string())],
        not_updated_types: vec![("M-2".to_string(), Some("notFound".to_string()))],
        method_error: None,
        method_error_type: None,
    };
    assert_eq!(outcome_to_code(o, "M-2", "test"), RopErrorCode::DiskError);
}

#[test]
fn outcome_to_code_maps_method_error_to_disk_error() {
    let o = crate::jmap::EmailSetOutcome {
        updated: Vec::new(),
        not_updated: Vec::new(),
        not_updated_types: Vec::new(),
        method_error: Some("serverFail".to_string()),
        method_error_type: None,
    };
    assert_eq!(outcome_to_code(o, "M-1", "test"), RopErrorCode::DiskError);
}

#[test]
fn publish_item_modified_noop_without_manager() {
    // Without a wired SubscriptionManager (the unit-test fixture path),
    // publishing MUST be a safe no-op ŌĆö verifies the `Option` plumbing
    // doesn't unwrap-and-panic and that the helper short-circuits cleanly
    // (qodo #9, cubic #30). (A live-manager variant needs a Tokio
    // runtime to construct the broadcast channel and so is covered by
    // the integration test target instead.)
    publish_item_modified(None, "u@example.com", "f", "M-1");
}

// ---- Stream ROP dispatcher coverage ------------------------------------
//
// The OpenStream arm resolves a body/attachment against JMAP; with no
// JMAP client wired it returns `NotFound`/`NoSupport`. The remaining six
// stream arms operate purely on a pre-installed `Handle::Stream` buffer,
// so they are exercised here without any backend round-trip.

fn state_with_session() -> (MapiState, uuid::Uuid) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    (state, sid)
}

/// Install a Stream handle at `idx` seeded with `bytes` and the cursor at
/// `cursor`. `read_only=true` models an attachment blob stream.
fn install_stream(
    state: &MapiState,
    sid: &uuid::Uuid,
    idx: u8,
    bytes: Vec<u8>,
    cursor: u64,
    read_only: bool,
) {
    let property_tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING8,
        crate::mapi::store::PR_BODY,
    );
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Stream {
                source_handle_index: 0,
                kind: FolderKind::Mail,
                backend_id: String::new(),
                mailbox_id: String::new(),
                property_tag,
                data: Some(std::sync::Arc::new(parking_lot::RwLock::new(bytes))),
                known_len: None,
                cursor,
                is_dirty: crate::mapi::session::new_dirty_flag(),
                read_only,
            },
        );
    });
}

/// Install a read-only attachment Stream whose blob has NOT been fetched yet
/// (`data = None`, packed `<emailId>\x1F<blobId>` backend id) — the first
/// `RopReadStream` triggers the lazy download.
fn install_unfetched_attachment_stream(
    state: &MapiState,
    sid: &uuid::Uuid,
    idx: u8,
    backend_id: &str,
    cursor: u64,
) {
    let property_tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_BINARY,
        crate::mapi::store::PR_ATTACH_DATA_BIN,
    );
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Stream {
                source_handle_index: 0,
                kind: FolderKind::Mail,
                backend_id: backend_id.to_string(),
                mailbox_id: String::default(),
                property_tag,
                data: None,
                known_len: None,
                cursor,
                is_dirty: crate::mapi::session::new_dirty_flag(),
                read_only: true,
            },
        );
    });
}

/// Drive one ROP through `execute_one_rop`, returning its response bytes.
async fn dispatch(state: &MapiState, sid: &uuid::Uuid, body: &[u8]) -> Vec<u8> {
    dispatch_budgeted(state, sid, body, super::MAX_EXECUTE_RESPONSE_BYTES).await
}

/// Like [`dispatch`] but with an explicit remaining Execute budget, so the
/// aggregate-response clamp can be driven without allocating 8 MiB.
async fn dispatch_budgeted(
    state: &MapiState,
    sid: &uuid::Uuid,
    body: &[u8],
    budget: usize,
) -> Vec<u8> {
    let mut cur = Buf::new(body);
    cur.take_u8().ok(); // consume RopId (dispatcher convention)
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    execute_one_rop(
        RopId::from_u8(body[0]),
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            budget,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch ok");
    out
}

/// Recognised ROPs that cannot apply to the handle under test must answer a
/// typed error, never a silent success or the generic unknown-ROP path. The
/// two "no replicate" property variants now DELEGATE to their replicating
/// twins (§2.2.8.7.1/§2.2.8.9.1 are byte-identical grammars), so on a folder
/// handle they answer `NotFound` like `RopSetProperties` itself; the
/// public-folder replica midset has no meaning on a single-server store and
/// answers `NoSupport`.
///
/// Each probe is chained before a `RopRelease` sentinel in a single
/// `Execute` buffer and driven through the real `handle_execute` chain
/// loop. The sentinel's `Success` response appearing immediately after the
/// probe's `NoSupport` response proves the probe consumed exactly its own
/// header + body bytes (an over- or under-read would misalign the sentinel
/// and corrupt or drop its response).
#[tokio::test]
async fn undispatched_rops_return_typed_no_support_and_stay_aligned() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    // A live folder handle so the RopRelease sentinel can succeed.
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: "I".into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });

    // The sentinel: RopRelease (0x01) ┬Ę LogonId(0) ┬Ę InputHandleIndex(3).
    const SENTINEL: &[u8] = &[0x01, 0x00, 0x03];

    // Each `(rop_id, body_after_ropid, expected)` triple drives one ROP.
    // `body` is the LogonId + handle(s) + payload (the RopId byte is
    // prepended when building the full buffer below).
    let cases: Vec<(u8, Vec<u8>, RopErrorCode)> = vec![
        // RopSetPropertiesNoReplicate (0x79): LogonId · InputHandleIndex ·
        // PropertyValueSize(2) · PropertyValueCount(2)+values (empty here).
        // Delegates to RopSetProperties; handle 3 is a folder, not a
        // message, so the write cannot address an object.
        (
            0x79,
            vec![0x00, 0x03, 0x02, 0x00, 0x00, 0x00],
            RopErrorCode::NotFound,
        ),
        // RopDeletePropertiesNoReplicate (0x7A): LogonId · InputHandleIndex ·
        // PropertyTagCount(2)=0 — same delegation, same folder-handle answer.
        (0x7A, vec![0x00, 0x03, 0x00, 0x00], RopErrorCode::NotFound),
        // RopSetLocalReplicaMidsetDeleted (0x93): LogonId · InputHandleIndex ·
        // DataSize(2)=0. The server MUST record the ranges in its deleted-item
        // list (§3.2.5.9.4.8); the gateway has no such list, so it answers the
        // typed unsupported result instead of a false success.
        (0x93, vec![0x00, 0x03, 0x00, 0x00], RopErrorCode::NoSupport),
    ];

    for (rop_id, body, expected) in cases {
        // Re-install the folder handle the sentinel releases at the end of
        // the previous iteration.
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                3,
                crate::mapi::session::Handle::Folder {
                    backend_id: "I".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });

        let mut full = Vec::with_capacity(1 + body.len() + SENTINEL.len());
        full.push(rop_id);
        full.extend_from_slice(&body);
        full.extend_from_slice(SENTINEL);

        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: None,
            cookies: Vec::new(),
            body: full.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(
            resp.code,
            ResponseCode::Success,
            "rop 0x{rop_id:02X} framed"
        );
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];

        // Probe response (6 bytes): RopId + input handle + typed error.
        assert!(
            payload.len() >= 6,
            "rop 0x{rop_id:02X}: probe response missing (got {} bytes)",
            payload.len()
        );
        assert_eq!(payload[0], rop_id, "rop 0x{rop_id:02X} echoes RopId");
        assert_eq!(payload[1], 3, "rop 0x{rop_id:02X} echoes the handle");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            expected,
            "rop 0x{rop_id:02X} must return {expected:?}"
        );

        // Sentinel response (6 bytes) immediately follows: RopRelease echoes
        // 0x01 + handle 3 + Success, proving the probe consumed exactly its
        // own bytes.
        assert_eq!(
            payload.len(),
            12,
            "rop 0x{rop_id:02X}: sentinel misaligned (got {} total bytes)",
            payload.len()
        );
        let sentinel = &payload[6..12];
        assert_eq!(sentinel[0], 0x01, "rop 0x{rop_id:02X}: sentinel RopId");
        assert_eq!(sentinel[1], 3, "rop 0x{rop_id:02X}: sentinel handle");
        let srv = u32::from_le_bytes([sentinel[2], sentinel[3], sentinel[4], sentinel[5]]);
        assert_eq!(
            RopErrorCode::from_u32(srv),
            RopErrorCode::Success,
            "rop 0x{rop_id:02X}: sentinel must succeed — probe over/under-read"
        );
    }
}

/// Drive a ROP body (RopId prepended) followed by a `RopRelease` sentinel in
/// ONE `Execute` buffer. Returns `(probe_response, sentinel_response)`; the
/// sentinel succeeding proves the probe consumed exactly its own bytes.
async fn chained_rop_and_sentinel(
    state: &MapiState,
    sid: &uuid::Uuid,
    rop_id: u8,
    body: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: "I".into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });
    let mut full = Vec::with_capacity(1 + body.len() + 3);
    full.push(rop_id);
    full.extend_from_slice(body);
    full.extend_from_slice(&[0x01, 0x00, 0x03]);
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: None,
        cookies: Vec::new(),
        body: full.into(),
    };
    let resp = handle(req, state).await;
    assert_eq!(
        resp.code,
        ResponseCode::Success,
        "rop 0x{rop_id:02X} framed"
    );
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    // The sentinel response is the LAST 6 bytes; everything before is the
    // probe response.
    assert!(payload.len() >= 12, "rop 0x{rop_id:02X}: short chain");
    let split = payload.len() - 6;
    let (probe, sentinel) = payload.split_at(split);
    assert_eq!(probe[0], rop_id, "rop 0x{rop_id:02X} echoes RopId");
    assert_eq!(sentinel[0], 0x01, "rop 0x{rop_id:02X}: sentinel RopId");
    assert_eq!(sentinel[1], 3, "rop 0x{rop_id:02X}: sentinel handle");
    assert_eq!(
        rop_rv(sentinel),
        RopErrorCode::Success,
        "rop 0x{rop_id:02X}: probe over/under-read and misaligned the sentinel"
    );
    (probe.to_vec(), sentinel.to_vec())
}

#[tokio::test]
async fn metadata_rops_answer_truthfully_and_stay_aligned() {
    let (state, sid) = state_with_session();
    // Handle 1: a mail folder (object handle for property/address ROPs).
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            1,
            Handle::Folder {
                backend_id: "I".into(),
                kind: FolderKind::Mail,
            },
        );
        // Handle 2: a table with a two-tag column set.
        s.set_handle(
            2,
            Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: 1,
                parent_backend_id: "I".into(),
                column_set: vec![
                    crate::mapi::data::PropertyTag::new(
                        crate::mapi::data::PropertyType::PTYP_INTEGER64,
                        crate::mapi::store::PR_FOLDER_ID,
                    ),
                    crate::mapi::data::PropertyTag::new(
                        crate::mapi::data::PropertyType::PTYP_STRING,
                        crate::mapi::store::PR_SUBJECT,
                    ),
                ],
                rows: Vec::new(),
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 0,
                restriction: Default::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
        // A registered receive folder so GetReceiveFolderTable has a row.
        s.set_receive_folder("IPM.Note", 0x1122_3344_5566_7788, 1_300_000_000_000_000_000);
    });

    // RopGetPropertiesList (0x09): LogonId · handle 1.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x09, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    // RopQueryColumnsAll (0x37): the table's two columns are echoed.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x37, &[0x00, 0x02]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(
        u16::from_le_bytes(probe[6..8].try_into().expect("tag count")),
        2
    );
    assert_eq!(probe.len(), 6 + 2 + 2 * 4);
    // RopAbort (0x38) on a synchronously built table: there is never an
    // asynchronous operation to abort, so claiming success would be a lie.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x38, &[0x00, 0x02]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::UnableToAbort);
    assert_eq!(probe.len(), 6, "a failure carries the bare envelope");
    // RopGetAddressTypes (0x49): one type, "SMTP" (count + size prefix).
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x49, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(
        u16::from_le_bytes(probe[6..8].try_into().expect("count")),
        1
    );
    assert_eq!(
        u16::from_le_bytes(probe[8..10].try_into().expect("size")),
        5
    );
    assert_eq!(&probe[10..], b"SMTP\0");
    // RopGetStoreState (0x7B): Success + StoreState(4) = 0.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x7B, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(probe.len(), 10);
    assert_eq!(
        u32::from_le_bytes(probe[6..10].try_into().expect("state")),
        0
    );
    // RopGetReceiveFolderTable (0x68): the table MUST carry the §3.2.3
    // default set, whose Inbox-backed rows need the `inbox` role. With no
    // resolvable backend the read fails closed instead of serving an
    // incomplete table; the full three-value row shape is pinned by
    // `receive_folder_table_lists_the_spec_defaults_with_three_values`.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x68, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::DiskError);
    assert_eq!(probe.len(), 6, "typed error, no partial table");
    // RopGetTransportFolder (0x6D): no backend `outbox` role -> NotFound.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x6D, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    assert_eq!(probe.len(), 6);
    // RopGetOwningServers (0x42): no public-folder store, so a public FID is
    // NotFound rather than a fabricated owner ([MS-OXCSTOR] §3.2.5.6).
    let mut body = vec![0x00, 0x01];
    body.extend_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x42, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    assert_eq!(probe.len(), 6, "typed error, no server tail");
    // RopPublicFolderIsGhosted (0x45): on a PRIVATE logon IsGhosted = 0 with
    // no server tail; on a non-private (public-folder) logon the FID is not
    // in the (nonexistent) public container, so it is NotFound.
    state
        .sessions
        .with_session_mut(&sid, |s| s.set_private_logon(true));
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x45, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(probe.len(), 7);
    assert_eq!(probe[6], 0);
    state
        .sessions
        .with_session_mut(&sid, |s| s.set_private_logon(false));
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x45, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    assert_eq!(probe.len(), 6, "typed error, no server tail");
    // RopSetSpooler (0x47) and RopSpoolerLockMessage (0x48).
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x47, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    let mut lock = vec![0x00, 0x01];
    lock.extend_from_slice(&7u64.to_le_bytes());
    lock.push(0x00); // lstLock
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x48, &lock).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(
        state.sessions.message_lock_owner("u@example.com", 7),
        Some(sid),
        "the spooler lock is recorded against the owning session"
    );
    // An out-of-range LockState is refused, not silently applied.
    let mut bad_lock = vec![0x00, 0x01];
    bad_lock.extend_from_slice(&7u64.to_le_bytes());
    bad_lock.push(0x03);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x48, &bad_lock).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::InvalidParameter);
    // lstFinished implies a submit disposition the gateway never spooled for:
    // it is refused, not reported as an applied disposition.
    let mut finished = vec![0x00, 0x01];
    finished.extend_from_slice(&7u64.to_le_bytes());
    finished.push(0x02);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x48, &finished).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NoSupport);
    // RopTransportNewMail (0x51): the ROP names the message/folder by MAPI
    // ROW id, which the backend-id-string notification feed cannot address, so
    // it refuses instead of acknowledging a notification it never queued
    // ([MS-OXOMSG] §3.3.5.8).
    let mut new_mail = vec![0x00, 0x01];
    new_mail.extend_from_slice(&[0u8; 16]);
    new_mail.extend_from_slice(b"IPM.Note\0");
    new_mail.extend_from_slice(&[0u8; 4]);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x51, &new_mail).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NoSupport);
    assert_eq!(probe.len(), 6, "typed error, no invented notification");
    // RopExpandRow (0x59) / RopCollapseRow (0x5A): the gateway emits no
    // category rows, so any CategoryId is nonexistent and a TABLE handle
    // answers ecNotFound ([MS-OXCTABL] §3.2.5.17) — never a `Success · 0` that
    // acknowledges a category it never reported.
    let mut expand = vec![0x00, 0x02];
    expand.extend_from_slice(&10u16.to_le_bytes());
    expand.extend_from_slice(&0u64.to_le_bytes());
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x59, &expand).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    assert_eq!(probe.len(), 6, "typed error, no invented category");
    let mut collapse = vec![0x00, 0x02];
    collapse.extend_from_slice(&0u64.to_le_bytes());
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x5A, &collapse).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    assert_eq!(probe.len(), 6, "typed error, no invented category");
    // RopAbortSubmit (0x34): nothing is ever queued -> NotFound.
    let mut abort = vec![0x00, 0x01];
    abort.extend_from_slice(&[0u8; 16]);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x34, &abort).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    // Public-folder per-user ROPs consume their full bodies (0x61/0x63/0x64).
    let mut guid = vec![0x00, 0x01];
    guid.extend_from_slice(&[0u8; 24]);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x61, &guid).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    let mut read = vec![0x00, 0x01];
    read.extend_from_slice(&[0u8; 24]);
    read.push(0x00); // Reserved
    read.extend_from_slice(&0u32.to_le_bytes()); // DataOffset
    read.extend_from_slice(&1024u16.to_le_bytes()); // MaxDataSize
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x63, &read).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    // §2.2.3.13.1: the trailing ReplGuid is present only for a PRIVATE logon
    // with DataOffset 0. This session is not private, so the body has none.
    let mut write = vec![0x00, 0x01];
    write.extend_from_slice(&[0u8; 24]);
    write.push(0x01); // HasFinished
    write.extend_from_slice(&0u32.to_le_bytes());
    write.extend_from_slice(&3u16.to_le_bytes());
    write.extend_from_slice(b"abc");
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x64, &write).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
    // A PRIVATE logon carries the 16-byte ReplGuid; it must be consumed too.
    state
        .sessions
        .with_session_mut(&sid, |s| s.set_private_logon(true));
    let mut private_write = write.clone();
    private_write.extend_from_slice(&[0u8; 16]); // ReplGuid
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x64, &private_write).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotFound);
}

/// §2.2.9.10.1 / §2.2.9.11.1: `RopLockRegionStream` and
/// `RopUnlockRegionStream` end with `LockFlags(4)`. Not consuming it reads the
/// next ROP of the Execute buffer from the wrong offset — the sentinel proves
/// both decoders land exactly.
#[tokio::test]
async fn region_lock_rops_consume_lock_flags_and_keep_the_chain_aligned() {
    let (state, sid) = state_with_session();
    let mut lock = vec![0x00, 0x03];
    lock.extend_from_slice(&0u64.to_le_bytes());
    lock.extend_from_slice(&16u64.to_le_bytes());
    lock.extend_from_slice(&1u32.to_le_bytes()); // LockFlags
    // The lock is not enforced, so the handler answers the typed
    // `MAPI_E_NO_SUPPORT` rather than a false success.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x5B, &lock).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NoSupport);
    assert_eq!(probe.len(), 6);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x5C, &lock).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NoSupport);
    assert_eq!(probe.len(), 6);
}

/// `RopGetPerUserLongTermIds`'s request body is `DatabaseGuid(16)` with NO
/// trailing field ([MS-OXCROPS] §2.2.3.10.1). A phantom 4-byte `Start` read
/// would swallow the first 4 bytes of the next ROP in the chain; the sentinel
/// proves the cursor lands exactly.
#[tokio::test]
async fn get_per_user_long_term_ids_consumes_exactly_its_body() {
    let (state, sid) = state_with_session();
    let mut body = vec![0x00, 0x00];
    body.extend_from_slice(&[0xABu8; 16]);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x60, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    // Success body: ReturnValue(4) + LongTermIdCount(2, empty) = 8 bytes.
    assert_eq!(probe.len(), 8);
    assert_eq!(
        u16::from_le_bytes(probe[6..8].try_into().expect("count")),
        0
    );
}

#[tokio::test]
async fn read_stream_pages_and_advances_cursor() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 4, b"Hello, MAPI world".to_vec(), 0, false);
    // ReadStream: RopId(0x2C) ┬Ę LogonId(0) ┬Ę InputHandleIndex(4) ┬Ę ByteCount(5)
    let out = dispatch(&state, &sid, &[0x2C, 0, 4, 5, 0]).await;
    assert_eq!(out[0], 0x2C);
    assert_eq!(out[1], 4);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    let data_size = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(data_size, 5);
    assert_eq!(&out[8..13], b"Hello");
    // Cursor now at 5: a second read returns the next 5 bytes.
    let out2 = dispatch(&state, &sid, &[0x2C, 0, 4, 5, 0]).await;
    assert_eq!(&out2[8..13], b", MAP");
    // Final read returns the remainder("I world").
    let out3 = dispatch(&state, &sid, &[0x2C, 0, 4, 0xFF, 0xFF]).await;
    let ds3 = u16::from_le_bytes([out3[6], out3[7]]);
    let rest = String::from_utf8_lossy(&out3[8..8 + ds3 as usize]);
    assert_eq!(rest, "I world");
}

#[tokio::test]
async fn read_stream_on_attachment_download_failure_is_fail_closed() {
    // B6: a read-only attachment stream whose blob download FAILS must answer a
    // retryable typed error, never a successful zero-byte read. Serving zero
    // bytes would make the client treat the attachment as empty and possibly
    // save or forward a truncated copy. The handle must be left untouched so a
    // retry re-attempts the download.
    let (state, sid) = state_with_session();
    install_unfetched_attachment_stream(&state, &sid, 4, "M-att\u{1F}blob-xyz", 0);
    // The SESSION must succeed and the BLOB GET must fail: an unroutable base
    // would fail the session lookup instead, so the download branch this test
    // exists for would never run.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let base_for_session = base.clone();
    // Counts blob GETs so the test proves the DOWNLOAD branch ran: an earlier
    // failure (e.g. a bad session) would also yield NetworkError without ever
    // reaching this route, and the old assertions could not tell them apart.
    let downloads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let downloads_for_route = downloads.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            axum::routing::get(move || {
                let base = base_for_session.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "apiUrl": base,
                        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{base}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{base}/eventsource"),
                        "state": "s",
                        "username": "u@example.com",
                        "accounts": {"a": {"name": "u@example.com", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                        "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                        "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 100}}
                    }))
                }
            }),
        )
        .route(
            "/download/{account}/{blob}",
            axum::routing::get(move || {
                let downloads = downloads_for_route.clone();
                async move {
                    downloads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let jmap = crate::jmap::JmapClient::new(&base).expect("jmap client");
    let password = secrecy::SecretString::from("pw");
    // ReadStream: RopId(0x2C) · LogonId(0) · InputHandleIndex(4) · ByteCount(5)
    let body = [0x2C, 0, 4, 5, 0];
    let mut cur = Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    execute_one_rop(
        RopId::ROP_READ_STREAM,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: Some(&jmap),
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: Some(&password),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("read stream dispatch");
    // 6-byte failure envelope: RopId · InputHandleIndex · ReturnValue(4), no
    // DataSize/Data.
    assert_eq!(out[0], 0x2C);
    assert_eq!(out[1], 4);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NetworkError);
    assert_eq!(out.len(), 6, "no DataSize/Data on a failed read");
    // The buffer stays unfetched and the cursor does not advance.
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&4).expect("stream handle") {
        Handle::Stream { data, cursor, .. } => {
            assert!(
                data.is_none(),
                "a failed download must not attach an empty buffer"
            );
            assert_eq!(*cursor, 0, "a failed read must not advance the cursor");
        }
        _ => panic!("expected stream handle"),
    }
    assert!(
        downloads.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the failing BLOB GET must actually have been attempted, not skipped by an earlier failure"
    );
}

/// Control for the fail-closed test above, on the LAZY path: a successful
/// download of a genuinely EMPTY blob is a legitimate zero-byte read, and the
/// fetched (empty) buffer is attached so a second read does not re-download.
/// The eager control below cannot prove this: it installs `data = Some(vec![])`
/// and never exercises the download branch at all.
#[tokio::test]
async fn read_stream_on_a_lazily_downloaded_empty_blob_succeeds() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let downloads = std::sync::Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let base_for_session = base.clone();
    let hits = downloads.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            axum::routing::get(move || {
                let base = base_for_session.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "apiUrl": base,
                        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{base}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{base}/eventsource"),
                        "state": "s",
                        "username": "u@example.com",
                        "accounts": {"a": {"name": "u@example.com", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                        "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                        "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 100}}
                    }))
                }
            }),
        )
        .route(
            "/download/{account}/{blob}",
            axum::routing::get(move || {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (axum::http::StatusCode::OK, Vec::<u8>::new())
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let (state, sid) = state_with_session();
    install_unfetched_attachment_stream(&state, &sid, 4, "M-att\u{1F}blob-empty", 0);
    let jmap = crate::jmap::JmapClient::new(&base).expect("jmap client");
    let password = secrecy::SecretString::from("pw");
    let body = [0x2C, 0, 4, 5, 0];
    let mut cur = Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    execute_one_rop(
        RopId::ROP_READ_STREAM,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: Some(&jmap),
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: Some(&password),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("read stream dispatch");

    assert_eq!(out[0], 0x2C);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 0);
    assert_eq!(out.len(), 8, "Success carries the 2-byte DataSize");
    assert_eq!(downloads.load(Ordering::SeqCst), 1, "one download");

    // The fetched EMPTY buffer is attached, so a SECOND read of the same stream
    // is served from memory instead of downloading again. Dispatching the read
    // is what proves the download predicate (`!stream_meta.4`) is honoured:
    // inspecting the handle alone would still pass if every read re-downloaded.
    let body = [0x2C, 0, 4, 5, 0];
    let mut cur = Buf::new(&body);
    cur.take_u8().ok();
    let mut out2 = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    execute_one_rop(
        RopId::ROP_READ_STREAM,
        &mut cur,
        &mut out2,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: Some(&jmap),
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: Some(&password),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("second read stream dispatch");
    let rv2 = u32::from_le_bytes([out2[2], out2[3], out2[4], out2[5]]);
    assert_eq!(RopErrorCode::from_u32(rv2), RopErrorCode::Success);
    assert_eq!(
        u16::from_le_bytes([out2[6], out2[7]]),
        0,
        "the second read is a successful EOF"
    );
    assert_eq!(
        downloads.load(Ordering::SeqCst),
        1,
        "the attached buffer must not be re-downloaded"
    );
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&4).expect("stream handle") {
        Handle::Stream { data, .. } => assert_eq!(
            data.as_ref().map(|d| d.read().len()),
            Some(0),
            "an empty blob is a successful fetch"
        ),
        _ => panic!("expected stream handle"),
    }
}

#[tokio::test]
async fn read_stream_on_genuinely_empty_attachment_succeeds_with_zero_bytes() {
    // Control for the fail-closed test above: an attachment whose data is
    // already present but empty is a legitimate zero-byte read (Success,
    // DataSize 0) - the guard must not turn a genuinely empty attachment into
    // an error.
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 4, Vec::new(), 0, true);
    let out = dispatch(&state, &sid, &[0x2C, 0, 4, 5, 0]).await;
    assert_eq!(out[0], 0x2C);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    let data_size = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(data_size, 0);
    assert_eq!(out.len(), 8, "Success carries the 2-byte DataSize");
}

#[tokio::test]
async fn seek_stream_repositions_cursor() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 1, b"abcdefghij".to_vec(), 0, false);
    // SeekStream: RopId(0x2E) ┬Ę LogonId(0) ┬Ę InputHandleIndex(1) ┬Ę
    // Origin(0x00=begin) ┬Ę Offset(8 LE = 3)
    let mut body: Vec<u8> = vec![0x2E, 0, 1, 0x00];
    body.extend_from_slice(&3u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x2E);
    let new_pos = u64::from_le_bytes([
        out[6], out[7], out[8], out[9], out[10], out[11], out[12], out[13],
    ]);
    assert_eq!(new_pos, 3);
    // Reading 4 bytes from position 3 returns "defg".
    let outrs = dispatch(&state, &sid, &[0x2C, 0, 1, 4, 0]).await;
    assert_eq!(&outrs[8..12], b"defg");
}

#[tokio::test]
async fn get_stream_size_reports_buffer_length() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 2, b"0123456789".to_vec(), 0, false);
    // GetStreamSize: RopId(0x5E) ┬Ę LogonId(0) ┬Ę InputHandleIndex(2)
    let out = dispatch(&state, &sid, &[0x5E, 0, 2]).await;
    assert_eq!(out[0], 0x5E);
    let size = u32::from_le_bytes([out[6], out[7], out[8], out[9]]);
    assert_eq!(size, 10);
}

#[tokio::test]
async fn write_stream_overwrites_and_extends() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 3, b"hello".to_vec(), 0, false);
    // WriteStream "XY" at cursor 0 ŌåÆ "XYllo", cursor=2.
    let mut body: Vec<u8> = vec![0x2D, 0, 3, 2, 0];
    body.extend_from_slice(b"XY");
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x2D);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 2);
    // Write "Z" at cursor 2 ŌåÆ "XYZlo".
    let mut body2: Vec<u8> = vec![0x2D, 0, 3, 1, 0];
    body2.extend_from_slice(b"Z");
    dispatch(&state, &sid, &body2).await;
    // SeekStream back to 0 before reading the whole buffer (the cursor is
    // at 3 after the second write).
    let mut seek_body: Vec<u8> = vec![0x2E, 0, 3, 0x00];
    seek_body.extend_from_slice(&0u64.to_le_bytes());
    dispatch(&state, &sid, &seek_body).await;
    // GetStreamSize == 5, then read the full 5 bytes.
    let outgss = dispatch(&state, &sid, &[0x5E, 0, 3]).await;
    assert_eq!(
        u32::from_le_bytes([outgss[6], outgss[7], outgss[8], outgss[9]]),
        5
    );
    let outrs = dispatch(&state, &sid, &[0x2C, 0, 3, 0xFF, 0xFF]).await;
    let ds = u16::from_le_bytes([outrs[6], outrs[7]]);
    assert_eq!(String::from_utf8_lossy(&outrs[8..8 + ds as usize]), "XYZlo");
}

#[tokio::test]
async fn set_stream_size_truncates_and_clamps_cursor() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 5, b"abcdefghij".to_vec(), 9, false);
    // SetStreamSize: RopId(0x2F) ┬Ę LogonId(0) ┬Ę InputHandleIndex(5) ┬Ę StreamSize(8=4)
    let mut body: Vec<u8> = vec![0x2F, 0, 5];
    body.extend_from_slice(&4u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x2F);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    // The buffer is now 4 bytes and the cursor clamped to 4.
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&5).unwrap() {
        Handle::Stream { data, cursor, .. } => {
            assert_eq!(data.as_ref().map(|d| d.read().len()), Some(4));
            assert_eq!(*cursor, 4);
        }
        _ => panic!("expected stream handle"),
    }
}

#[tokio::test]
async fn set_stream_size_rejects_oversize() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 5, b"ab".to_vec(), 0, false);
    // A size over the spec ceiling (2^31) AND the configured per-stream
    // cap is rejected; the per-stream cap maps the rejection to
    // NotEnoughMemory (memory pressure), not InvalidParameter.
    let mut body: Vec<u8> = vec![0x2F, 0, 5];
    body.extend_from_slice(&0x8000_0001u64.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotEnoughMemory);
}

#[tokio::test]
async fn write_stream_on_readonly_attachment_is_access_denied() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 6, b"blob".to_vec(), 0, true);
    let mut body: Vec<u8> = vec![0x2D, 0, 6, 1, 0];
    body.push(0x5A);
    let out = dispatch(&state, &sid, &body).await;
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::AccessDenied);
    // On a non-success ReturnValue the failure envelope is the 6-byte
    // RopId + InputHandleIndex + ReturnValue: NO WrittenSize (MS-OXCROPS
    // 2.2.9.3.3), so the response is exactly 6 bytes.
    assert_eq!(out.len(), 6);
}

#[tokio::test]
async fn commit_stream_acks_bound_handle() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 8, b"body".to_vec(), 0, false);
    let out = dispatch(&state, &sid, &[0x5D, 0, 8]).await;
    assert_eq!(out[0], 0x5D);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
}

#[tokio::test]
async fn commit_stream_unbound_handle_is_not_found() {
    let (state, sid) = state_with_session();
    let out = dispatch(&state, &sid, &[0x5D, 0, 9]).await;
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotFound);
}

#[tokio::test]
async fn open_stream_without_jmap_reports_not_found() {
    // A Mail Message handle is installed so the OpenStream guard passes;
    // with no JMAP client the backend resolve fails with `NotFound`.
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            1,
            Handle::Message {
                backend_id: "M-1".into(),
                mailbox_id: "I".into(),
                kind: FolderKind::Mail,
                is_new: false,
            },
        );
    });
    let mut body: Vec<u8> = vec![0x2B, 0, 1, 7];
    crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING8,
        crate::mapi::store::PR_BODY,
    )
    .encode(&mut body);
    body.push(0x00);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x2B);
    assert_eq!(out[1], 7);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotFound);
}

#[tokio::test]
async fn open_stream_on_non_message_handle_is_no_support() {
    let (state, sid) = state_with_session();
    // A Table handle is not streamable.
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            1,
            Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: Vec::new(),
                rows: Vec::new(),
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 0,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });
    let mut body: Vec<u8> = vec![0x2B, 0, 1, 9];
    crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING8,
        crate::mapi::store::PR_BODY,
    )
    .encode(&mut body);
    body.push(0x00);
    let out = dispatch(&state, &sid, &body).await;
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NoSupport);
}

/// Install a JMAP-native `Handle::Attachment` at `idx` carrying `blob_id`
/// and a declared `size` (as captured by `RopOpenAttachment`).
fn install_attachment(
    state: &MapiState,
    sid: &uuid::Uuid,
    idx: u8,
    blob_id: &str,
    size: Option<u64>,
) {
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Attachment {
                email_id: "M-att".into(),
                mailbox_id: "I".into(),
                kind: FolderKind::Mail,
                attach_num: 0,
                blob_id: blob_id.into(),
                name: "doc.pdf".into(),
                content_type: "application/pdf".into(),
                size,
                is_new: false,
                owner_handle: 0,
            },
        );
    });
}

/// Build the `RopOpenStream` body for a given property tag.
fn open_stream_body(input: u8, output: u8, prop_id: u16, prop_type: u16) -> Vec<u8> {
    let mut body: Vec<u8> = vec![0x2B, 0, input, output];
    crate::mapi::data::PropertyTag::new(crate::mapi::data::PropertyType(prop_type), prop_id)
        .encode(&mut body);
    body.push(0x00); // OpenModeFlags
    body
}

#[tokio::test]
async fn open_stream_on_attachment_packs_email_blob_and_reports_size() {
    // The Attachment-handle OpenStream fast path must:
    //   * install a read-only Stream whose `backend_id` is
    //     `<emailId>\x1F<blobId>` (never the email id alone),
    //   * report the JMAP-declared `size` as the initial `StreamSize`,
    //   * only fire for `PR_ATTACH_DATA_BIN`/`PTYP_BINARY`.
    let (state, sid) = state_with_session();
    install_attachment(&state, &sid, 1, "blob-xyz", Some(4096));
    let out = dispatch(
        &state,
        &sid,
        &open_stream_body(
            1,
            7,
            crate::mapi::store::PR_ATTACH_DATA_BIN,
            crate::mapi::data::PropertyType::PTYP_BINARY.0,
        ),
    )
    .await;
    assert_eq!(out[0], 0x2B);
    assert_eq!(out[1], 7); // OutputHandleIndex
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    let stream_size = u32::from_le_bytes([out[6], out[7], out[8], out[9]]);
    assert_eq!(stream_size, 4096); // from the handle's captured size
    // The installed Stream handle carries the packed email#blob id and is
    // read-only.
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&7).unwrap() {
        Handle::Stream {
            backend_id,
            read_only,
            known_len,
            ..
        } => {
            assert_eq!(backend_id, "M-att\u{1F}blob-xyz");
            assert!(*read_only);
            assert_eq!(*known_len, Some(4096));
        }
        _ => panic!("expected stream handle"),
    }
}

#[tokio::test]
async fn open_stream_on_attachment_non_data_bin_falls_through() {
    // A metadata property (`PR_ATTACH_LONG_FILENAME`) on an Attachment
    // handle must NOT receive the binary blob ŌĆö the fast path is gated to
    // `PR_ATTACH_DATA_BIN`/`PTYP_BINARY`, so the request falls through to
    // the legacy message-scoped path. There the Attachment handle maps to
    // a non-Mail source kind, so the `NoSupport` guard fires (the critical
    // assertion: no attachment bytes are returned for a metadata query and
    // no Stream handle is installed).
    let (state, sid) = state_with_session();
    install_attachment(&state, &sid, 1, "blob-xyz", Some(4096));
    let out = dispatch(
        &state,
        &sid,
        &open_stream_body(
            1,
            7,
            crate::mapi::store::PR_ATTACH_LONG_FILENAME,
            crate::mapi::data::PropertyType::PTYP_STRING.0,
        ),
    )
    .await;
    assert_eq!(out[0], 0x2B);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NoSupport);
    // No Stream handle was installed at the output index.
    let snap = state.sessions.get(&sid).expect("session");
    assert!(!snap.handles.contains_key(&7));
}

#[tokio::test]
async fn open_stream_on_attachment_oversize_is_not_enough_memory() {
    // A declared size over `max_attachment_bytes` is rejected with
    // `NotEnoughMemory` (a RopErrorResponse, not the success shape)
    // before any download ŌĆö matching the message-scoped path.
    let (state, sid) = state_with_session();
    // `Config::default()` caps attachments well below u32::MAX; a 256 MiB
    // attachment exceeds the default ceiling.
    install_attachment(&state, &sid, 1, "blob-big", Some(256 * 1024 * 1024));
    let out = dispatch(
        &state,
        &sid,
        &open_stream_body(
            1,
            7,
            crate::mapi::store::PR_ATTACH_DATA_BIN,
            crate::mapi::data::PropertyType::PTYP_BINARY.0,
        ),
    )
    .await;
    assert_eq!(out[0], 0x2B);
    // RopErrorResponse envelope: RopId ┬Ę OutputHandleIndex ┬Ę ReturnValue(4)
    // (no StreamSize tail on a non-Success).
    assert_eq!(out[1], 7);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotEnoughMemory);
    assert_eq!(out.len(), 6);
    let snap = state.sessions.get(&sid).expect("session");
    assert!(!snap.handles.contains_key(&7));
}

// ---- FastTransfer / table-nav dispatch coverage -----------------------

/// Install a contents Table handle at `idx` with a single cached-subject
/// row, mirroring `query_rows_materialises_email_subject_and_mid` but with
/// a fixed-column-set so the FXICS source serialiser has live cells.
fn install_mail_table_with_subject(state: &MapiState, sid: &uuid::Uuid, idx: u8) {
    let email = crate::jmap::JmapEmail {
        id: Some("M1".into()),
        subject: Some("Hello MAPI".into()),
        ..crate::jmap::JmapEmail::default()
    };
    let expected_mid = crate::mapi::store::message_id_from_jmap("M1");
    // Pre-materialise cells against the chosen column set so the source
    // builder is exercised without needing a SetColumns round-trip first.
    let cs = vec![
        crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING,
            0x0037, // PR_SUBJECT
        ),
        crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_INTEGER64,
            0x674A, // PR_MID
        ),
    ];
    let cells = crate::mapi::store::email_to_cells(&email, &cs, FolderKind::Mail, "I");
    state.sessions.with_session_mut(sid, |s| {
        let row = crate::mapi::session::TableRow {
            row_id: expected_mid,
            cells,
            source: Some(
                std::sync::Arc::new(email) as std::sync::Arc<dyn std::any::Any + Send + Sync>
            ),
        };
        s.set_handle(
            idx,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs,
                rows: vec![row],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 1,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });
}

#[tokio::test]
async fn fast_transfer_source_copy_messages_then_get_buffer() {
    let (state, sid) = state_with_session();
    install_mail_table_with_subject(&state, &sid, 5);

    // RopFastTransferSourceCopyMessages: RopId(0x4B) ┬Ę LogonId(0) ┬Ę
    // InHandle(5) ┬Ę OutHandle(6) ┬Ę MessageIdCount(2 LE=1) ┬Ę MessageIds[0]
    // (8 LE) ┬Ę CopyFlags(0) ┬Ę SendOptions(0). MessageIdCount MUST be > 0.
    let mid = crate::mapi::store::message_id_from_jmap("M1");
    let mut copy_body: Vec<u8> = vec![0x4B, 0, 5, 6, 1, 0];
    copy_body.extend_from_slice(&mid.to_le_bytes());
    copy_body.extend_from_slice(&[0, 0]);
    let out = dispatch(&state, &sid, &copy_body).await;
    assert_eq!(out[0], 0x4B);
    assert_eq!(out[1], 6); // OutputHandleIndex
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    assert_eq!(out.len(), 6);

    // The source handle (6) should now carry a non-empty ICS buffer
    // beginning with the IncrSyncChg marker (0x40120003 LE ŌåÆ 03 00 12 40).
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&6).expect("source installed") {
        crate::mapi::session::Handle::FastTransferSource { buffer, done, .. } => {
            assert!(!buffer.is_empty());
            assert_eq!(&buffer[0..4], &0x40120003u32.to_le_bytes());
            assert!(!*done);
        }
        other => panic!("expected FastTransferSource, got {other:?}"),
    }

    // GetBuffer: RopId(0x4E) ┬Ę LogonId(0) ┬Ę InHandle(6) ┬Ę BufferSize(2 LE)
    // ┬Ę TransferFlags(0). Use a big buffer so a single GetBuffer returns
    // the whole stream in one shot and signals TransferStatus=Done (3).
    let gb = vec![0x4E, 0, 6, 0xFF, 0xFF, 0];
    let out = dispatch(&state, &sid, &gb).await;
    assert_eq!(out[0], 0x4E);
    assert_eq!(out[1], 6, "the input handle index is echoed");
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    // TransferStatus is a 2-byte LE field after the 4-byte ReturnValue.
    let status = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(status, 3, "expected Done in one shot");
    // Fixed wire layout (MS-OXCFXICS ┬¦3.2.6.4):
    // RopId(1) InHandle(1) RV(4) TransferStatus(2 LE) InProgressCount(2)
    // TotalStepCount(2) Reserved(1) TransferBufferSize(2 LE) Data.
    let size = u16::from_le_bytes([out[13], out[14]]) as usize;
    let data = out[15..15 + size].to_vec();
    assert!(!data.is_empty(), "expected non-empty first chunk");
    // The stream must terminate with the IncrSyncEnd marker
    // (0x40140003 LE -> 03 00 14 40).
    let end = 0x40140003u32.to_le_bytes();
    assert!(
        data.windows(4).any(|w| w == end),
        "stream must end with IncrSyncEnd"
    );
}

/// §2.2.12.4.1: `MaximumBufferSize` is a LIMIT. A client that announces 0
/// gets 0 bytes and the source does not advance (clamping to 1 handed back a
/// byte the client refused and consumed it).
#[tokio::test]
async fn get_buffer_honours_a_zero_maximum_without_consuming_data() {
    let (state, sid) = state_with_session();
    install_mail_table_with_subject(&state, &sid, 5);
    let mid = crate::mapi::store::message_id_from_jmap("M1");
    let mut copy_body: Vec<u8> = vec![0x4B, 0, 5, 6, 1, 0];
    copy_body.extend_from_slice(&mid.to_le_bytes());
    copy_body.extend_from_slice(&[0, 0]);
    let out = dispatch(&state, &sid, &copy_body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let (before_len, before_cursor) =
        match state.sessions.get(&sid).expect("session").handles.get(&6) {
            Some(crate::mapi::session::Handle::FastTransferSource { buffer, cursor, .. }) => {
                (buffer.len(), *cursor)
            }
            other => panic!("expected FastTransferSource, got {other:?}"),
        };

    // BufferSize = 0xBABE sentinel, MaximumBufferSize = 0.
    let gb = vec![0x4E, 0, 6, 0xBE, 0xBA, 0x00, 0x00];
    let out = dispatch(&state, &sid, &gb).await;
    assert_eq!(out[0], 0x4E);
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u16::from_le_bytes([out[6], out[7]]),
        1,
        "a zero maximum is InProgress, not Done"
    );
    assert_eq!(
        u16::from_le_bytes([out[13], out[14]]),
        0,
        "no data may be returned past the client's maximum"
    );
    let (after_len, after_cursor) = match state.sessions.get(&sid).expect("session").handles.get(&6)
    {
        Some(crate::mapi::session::Handle::FastTransferSource { buffer, cursor, .. }) => {
            (buffer.len(), *cursor)
        }
        other => panic!("expected FastTransferSource, got {other:?}"),
    };
    assert_eq!(
        (after_len, after_cursor),
        (before_len, before_cursor),
        "the source cursor AND buffer must be unchanged (an empty InProgress          must not consume a byte)"
    );

    // A normal follow-up still delivers the whole stream.
    let gb = vec![0x4E, 0, 6, 0xFF, 0xFF, 0];
    let out = dispatch(&state, &sid, &gb).await;
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 3, "Done");
    assert!(
        u16::from_le_bytes([out[13], out[14]]) > 0,
        "the untouched stream is served in full"
    );
}

/// §3.2.5.4: a STATIC search serves the rows captured when it started. A
/// `RopSetSearchCriteria` restart clears that snapshot and bumps the criteria
/// generation, so a search that started under the OLD criteria must not
/// install its rows afterwards.
#[tokio::test]
async fn static_search_snapshot_is_not_adopted_after_a_criteria_restart() {
    let (state, sid) = state_with_session();
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &create).await),
        RopErrorCode::Success
    );
    let (generation, folder_id) = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder {
                criteria_generation,
                folder_id,
                ..
            }) => (*criteria_generation, *folder_id),
            _ => (0, 0),
        })
        .expect("session");
    let rows = vec![crate::mapi::session::TableRow {
        row_id: 1,
        cells: Vec::new(),
        source: None,
    }];
    // A VALID restart through the ROP: an empty resAnd over one folder with
    // no stop bit. This is the production path that clears the snapshot and
    // bumps the criteria generation — removing that bump makes this test fail.
    let restriction = [0x00u8, 0x00, 0x00];
    let mut set = vec![0x30, 0, 7];
    set.extend_from_slice(&u16::try_from(restriction.len()).expect("len").to_le_bytes());
    set.extend_from_slice(&restriction);
    set.extend_from_slice(&1u16.to_le_bytes());
    set.extend_from_slice(&crate::mapi::store::folder_id_from_backend("mbx").to_le_bytes());
    set.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &set).await),
        RopErrorCode::Success,
        "a valid restart must be accepted"
    );
    let after_restart = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder {
                criteria_generation,
                snapshot,
                ..
            }) => {
                assert!(snapshot.is_none(), "the restart clears the snapshot");
                *criteria_generation
            }
            _ => 0,
        })
        .expect("session");
    assert_eq!(
        after_restart,
        generation.wrapping_add(1),
        "the restart advances the criteria generation"
    );
    // The in-flight search from BEFORE the restart tries to install its rows:
    // the generation no longer matches, so adoption is refused and the opener
    // is told (None) not to serve its stale rows.
    assert!(
        super::adopt_static_search_snapshot(
            &state.sessions,
            &sid,
            7,
            generation,
            folder_id,
            rows.clone(),
        )
        .is_none(),
        "rows captured under the old criteria must not be adopted"
    );
    let snapshot = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder { snapshot, .. }) => snapshot.clone(),
            _ => None,
        })
        .flatten();
    assert!(snapshot.is_none(), "the stale rows were not installed");
    // A search that started AFTER the restart adopts normally.
    let current = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder {
                criteria_generation,
                folder_id,
                ..
            }) => Some((*criteria_generation, *folder_id)),
            _ => None,
        })
        .flatten()
        .expect("search folder");
    let served = super::adopt_static_search_snapshot(
        &state.sessions,
        &sid,
        7,
        current.0,
        current.1,
        rows.clone(),
    )
    .expect("the current criteria adopts");
    assert_eq!(
        served.len(),
        rows.len(),
        "the current criteria's rows are kept"
    );
    assert_eq!(served.first().map(|r| r.row_id), Some(1));

    // FIRST-WINS: a second opener of the SAME generation with a DIFFERENT row
    // set gets the retained snapshot, never its own rows.
    let competing = vec![crate::mapi::session::TableRow {
        row_id: 99,
        cells: Vec::new(),
        source: None,
    }];
    let served = super::adopt_static_search_snapshot(
        &state.sessions,
        &sid,
        7,
        current.0,
        current.1,
        competing,
    )
    .expect("the same generation is still valid");
    assert_eq!(
        served.first().map(|r| r.row_id),
        Some(1),
        "the first adopted snapshot wins over a competing opener's rows"
    );

    // FOLDER IDENTITY: a search folder REPLACED at the same handle index with
    // the same generation value must reject the OLD folder's rows.
    let replacement_folder_id = folder_id.wrapping_add(0x1000);
    state.sessions.with_session_mut(&sid, |s| {
        if let Some(crate::mapi::session::Handle::SearchFolder { folder_id, .. }) = s.handle_mut(7)
        {
            *folder_id = replacement_folder_id;
        }
    });
    assert!(
        super::adopt_static_search_snapshot(&state.sessions, &sid, 7, current.0, folder_id, rows,)
            .is_none(),
        "rows from a replaced search folder must not be adopted"
    );
}

/// A calendar item's property read must FAIL CLOSED: a CalDAV outage cannot be
/// rendered as an item with no properties (GetPropertiesList would report an
/// empty tag list as a success and the client would cache a blank appointment).
/// The stub RECORDS the REPORT, so the test exercises the backend failure
/// rather than passing because no CalDAV client was configured.
#[tokio::test]
async fn calendar_item_properties_outage_is_disk_error_not_blank() {
    let hits: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .fallback(caldav_report_fail_stub)
        .layer(axum::Extension(hits.clone()));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = "http://127.0.0.1:1".into();
    cfg.caldav_base = base.clone();
    cfg.email_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let row = crate::mapi::store::folder_id_from_backend("event.ics");
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Message {
                backend_id: format!("{row:016x}"),
                mailbox_id: String::new(),
                kind: FolderKind::Calendar,
                is_new: false,
            },
        );
    });
    let caldav = crate::caldav::CaldavClient::new_from_base(&base).expect("caldav client");
    let pw = secrecy::SecretString::from("pw");
    let out =
        dispatch_with_caldav_backend(&state, &sid, Some(&caldav), Some(&pw), &[0x09, 0, 3]).await;
    assert_eq!(out.len(), 6, "typed error, no fabricated tag list");
    assert_eq!(rop_rv(&out), RopErrorCode::DiskError);
    let hits = hits.lock().unwrap().clone();
    assert!(
        hits.iter().any(|m| m == "PROPFIND"),
        "calendar discovery ran first: {hits:?}"
    );
    assert!(
        hits.iter().any(|m| m == "REPORT"),
        "the handler must have issued the CalDAV REPORT, got {hits:?}"
    );
}

/// The MAPI calendar contents table is bounded by
/// `Config::mapi_max_contents_rows` ACROSS every discovered collection (the
/// rows are retained in memory, so a per-collection bound would not bound the
/// table). A calendar above the ceiling answers the typed `NotEnoughMemory`
/// instead of pinning an unbounded set; exactly AT the ceiling is served.
#[tokio::test]
async fn calendar_contents_table_enforces_the_row_ceiling() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct StubState {
        events: std::sync::Arc<AtomicUsize>,
        hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    async fn stub(
        axum::Extension(state): axum::Extension<StubState>,
        req: axum::extract::Request,
    ) -> (axum::http::StatusCode, String) {
        let method = req.method().to_string();
        state.hits.lock().unwrap().push(method.clone());
        if method == "PROPFIND" {
            return (
                axum::http::StatusCode::MULTI_STATUS,
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
<D:response><D:href>/dav/cal/u/default/</D:href>\
<D:propstat><D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype>\
<D:displayname>Calendar</D:displayname></D:prop>\
<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"
                    .to_string(),
            );
        }
        let count = state.events.load(Ordering::SeqCst);
        let mut body = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">",
        );
        for i in 0..count {
            body.push_str(&format!(
                "<D:response><D:href>/dav/cal/u/default/evt-{i}.ics</D:href>\
<D:propstat><D:prop><D:getetag>\"e{i}\"</D:getetag><C:calendar-data>\
BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//gw//EN\r\nBEGIN:VEVENT\r\nUID:evt-{i}\r\n\
SUMMARY:Event {i}\r\nDTSTART:20260101T100000Z\r\nDTEND:20260101T110000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n</C:calendar-data></D:prop>\
<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
            ));
        }
        body.push_str("</D:multistatus>");
        (axum::http::StatusCode::MULTI_STATUS, body)
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let stub_state = StubState {
        events: std::sync::Arc::new(AtomicUsize::new(2)),
        hits: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .fallback(stub)
        .layer(axum::Extension(stub_state.clone()));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = "http://127.0.0.1:1".into();
    cfg.caldav_base = base.clone();
    cfg.email_enabled = true;
    cfg.mapi_max_contents_rows = 1;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: crate::mapi::store::CALENDAR_BACKEND_ID.to_string(),
                kind: FolderKind::Calendar,
            },
        );
    });
    let caldav = crate::caldav::CaldavClient::new_from_base(&base).expect("caldav client");
    let pw = secrecy::SecretString::from("pw");
    // RopGetContentsTable: LogonId · InputHandleIndex(3) · OutputHandleIndex(4)
    // · TableFlags(0) ([MS-OXCROPS] §2.2.1.5.1).
    let out =
        dispatch_with_caldav_backend(&state, &sid, Some(&caldav), Some(&pw), &[0x05, 0, 3, 4, 0])
            .await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::NotEnoughMemory,
        "2 events over a 1-row ceiling is a typed error, not a truncated table"
    );

    // Exactly AT the ceiling is served.
    stub_state.events.store(1, Ordering::SeqCst);
    let out =
        dispatch_with_caldav_backend(&state, &sid, Some(&caldav), Some(&pw), &[0x05, 0, 3, 4, 0])
            .await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::Success,
        "one event at a 1-row ceiling must be served"
    );
}

/// The SUCCESS half of the calendar item read: discovery (PROPFIND) finds the
/// collection, the REPORT returns one VEVENT, and the item's properties are
/// materialised (not typed-NULL). This pins the absolute-collection-URL fix:
/// `query_events` rejects the old relative href, so this test failed before it.
#[tokio::test]
async fn calendar_item_properties_read_returns_the_caldav_event() {
    let hits: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .fallback(caldav_calendar_ok_stub)
        .layer(axum::Extension(hits.clone()));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = "http://127.0.0.1:1".into();
    cfg.caldav_base = base.clone();
    cfg.email_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let row = crate::mapi::store::message_id_from_jmap("evt-1");
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Message {
                backend_id: format!("{row:016x}"),
                mailbox_id: String::new(),
                kind: FolderKind::Calendar,
                is_new: false,
            },
        );
    });
    let caldav = crate::caldav::CaldavClient::new_from_base(&base).expect("caldav client");
    let pw = secrecy::SecretString::from("pw");
    let out =
        dispatch_with_caldav_backend(&state, &sid, Some(&caldav), Some(&pw), &[0x09, 0, 3]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert!(
        out.len() > 8,
        "the event's properties are materialised, got {} bytes",
        out.len()
    );
    let hits = hits.lock().unwrap().clone();
    assert!(
        hits.iter().any(|m| m == "REPORT"),
        "REPORT was issued: {hits:?}"
    );
}

async fn caldav_calendar_ok_stub(
    axum::Extension(hits): axum::Extension<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
    req: axum::extract::Request,
) -> (axum::http::StatusCode, String) {
    let method = req.method().to_string();
    hits.lock().unwrap().push(method.clone());
    if method == "PROPFIND" {
        return (
            axum::http::StatusCode::MULTI_STATUS,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
<D:response><D:href>/dav/cal/u/default/</D:href>\
<D:propstat><D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype>\
<D:displayname>Calendar</D:displayname></D:prop>\
<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"
                .to_string(),
        );
    }
    (
        axum::http::StatusCode::MULTI_STATUS,
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
<D:response><D:href>/dav/cal/u/default/evt-1.ics</D:href>\
<D:propstat><D:prop><D:getetag>\"e1\"</D:getetag><C:calendar-data>\
BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//gw//EN\r\nBEGIN:VEVENT\r\nUID:evt-1\r\n\
SUMMARY:Team sync\r\nDTSTART:20260101T100000Z\r\nDTEND:20260101T110000Z\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n</C:calendar-data></D:prop>\
<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"
            .to_string(),
    )
}

async fn caldav_report_fail_stub(
    axum::Extension(hits): axum::Extension<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
    req: axum::extract::Request,
) -> (axum::http::StatusCode, String) {
    let method = req.method().to_string();
    hits.lock().unwrap().push(method.clone());
    if method == "PROPFIND" {
        // One confirmed calendar collection so discovery succeeds and the
        // handler proceeds to the REPORT that this test makes fail.
        return (
            axum::http::StatusCode::MULTI_STATUS,
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
<D:response><D:href>/dav/cal/u/default/</D:href>\
<D:propstat><D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype>\
<D:displayname>Calendar</D:displayname></D:prop>\
<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"
                .to_string(),
        );
    }
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "boom".to_string(),
    )
}

#[tokio::test]
async fn restrict_and_query_position_filter_table() {
    let (state, sid) = state_with_session();
    // Install a table with TWO rows whose PR_IMPORTANCE (Integer32
    // id 0x0017) differ (1 and 5). Restrict to importance==5 and verify
    // QueryPosition reflects the filtered count (denominator=1).
    let cs = vec![crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_INTEGER32,
        0x0017, // PR_IMPORTANCE
    )];
    let mk_row = |imp: i32| crate::mapi::session::TableRow {
        row_id: imp as u64,
        cells: vec![crate::mapi::data::PropertyValue::Integer32(imp)],
        source: None,
    };
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            7,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs.clone(),
                rows: vec![mk_row(1), mk_row(5)],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 2,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });

    // RopRestrict: RopId(0x14) ┬Ę LogonId(0) ┬Ę InHandle(7) ┬Ę RestrictFlags(0)
    // ┬Ę RestrictionDataSize(2 LE) ┬Ę SRestriction: Property(0x04) ┬Ę
    // RelOp EQ(4) ┬Ę Tag(type=0x0003,id=0x0017) ┬Ę TaggedValue tag ┬Ę
    // PropertyValue row-form Integer32(4 bytes)=5.
    let mut rdata = vec![0x04, 4];
    rdata.extend_from_slice(&0x0003u16.to_le_bytes());
    rdata.extend_from_slice(&0x0017u16.to_le_bytes());
    rdata.extend_from_slice(&0x0003u16.to_le_bytes());
    rdata.extend_from_slice(&0x0017u16.to_le_bytes());
    rdata.extend_from_slice(&5i32.to_le_bytes());
    let mut body = vec![0x14, 0, 7, 0];
    body.extend_from_slice(&u16::try_from(rdata.len()).unwrap().to_le_bytes());
    body.extend_from_slice(&rdata);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x14);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);

    // QueryPosition: RopId(0x17) ┬Ę LogonId(0) ┬Ę InHandle(7).
    let qp = dispatch(&state, &sid, &[0x17, 0, 7]).await;
    let num = u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]);
    let den = u32::from_le_bytes([qp[10], qp[11], qp[12], qp[13]]);
    assert_eq!(den, 1, "filtered table should have 1 row");
    assert_eq!(num, 0);

    // QueryRows serves only the filtered row (the importance==5 one).
    let qr = dispatch(&state, &sid, &[0x15, 0, 7, 0, 0, 10, 0]).await;
    let rc = u16::from_le_bytes([qr[7], qr[8]]);
    assert_eq!(rc, 1, "only the restricted row should be served");
}

/// [MS-OXCROPS] §2.2.9.9.2: the response carries `ReadByteCount` and
/// `WrittenByteCount` after the envelope. A six-byte failure envelope leaves the
/// client parsing the next chained ROP as those counts.
#[tokio::test]
async fn copy_to_stream_carries_the_counts_and_advances_both_cursors() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 3, b"abcdef".to_vec(), 0, true);
    install_stream(&state, &sid, 4, b"12".to_vec(), 2, false);
    // RopCopyToStream: RopId · LogonId · SourceHandle(3) · DestHandle(4) ·
    // ByteCount(8).
    let mut body = vec![0x3A, 0, 3, 4];
    body.extend_from_slice(&3u64.to_le_bytes());
    let out = dispatch_ctx(&state, &sid, &body).await;
    assert_eq!(out[0], 0x3A);
    assert_eq!(out[1], 3, "SourceHandleIndex is echoed");
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(out.len(), 1 + 1 + 4 + 8 + 8, "counts follow the envelope");
    assert_eq!(u64::from_le_bytes(out[6..14].try_into().expect("read")), 3);
    assert_eq!(
        u64::from_le_bytes(out[14..22].try_into().expect("written")),
        3
    );

    let cursors = state
        .sessions
        .with_handle(&sid, 3, |h| match h {
            crate::mapi::session::Handle::Stream { cursor, .. } => Some(*cursor),
            _ => None,
        })
        .flatten();
    assert_eq!(cursors, Some(3), "the source seek pointer moved by 3");
    let (dest_cursor, dest_bytes) = state
        .sessions
        .with_handle(&sid, 4, |h| match h {
            crate::mapi::session::Handle::Stream { cursor, data, .. } => Some((
                *cursor,
                data.as_ref().map(|d| d.read().clone()).unwrap_or_default(),
            )),
            _ => None,
        })
        .flatten()
        .expect("destination stream");
    assert_eq!(dest_cursor, 5, "the destination seek pointer moved by 3");
    assert_eq!(dest_bytes, b"12abc");
}

/// [MS-OXCROPS] §2.2.9.9.3: a missing destination is `NullDestinationObject`
/// (0x00000503) with its own layout (DestHandleIndex is 4 bytes here).
#[tokio::test]
async fn copy_to_stream_missing_destination_is_the_null_destination_buffer() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 3, b"abc".to_vec(), 0, true);
    let mut body = vec![0x3A, 0, 3, 9];
    body.extend_from_slice(&3u64.to_le_bytes());
    let out = dispatch_ctx(&state, &sid, &body).await;
    assert_eq!(out[0], 0x3A);
    assert_eq!(out[1], 3);
    assert_eq!(
        u32::from_le_bytes(out[2..6].try_into().expect("rv")),
        0x0000_0503
    );
    assert_eq!(out.len(), 1 + 1 + 4 + 4 + 8 + 8);
    assert_eq!(
        u32::from_le_bytes(out[6..10].try_into().expect("dest")),
        9,
        "DestHandleIndex is echoed"
    );
    // The refused copy leaves the source cursor untouched.
    let cursor = state
        .sessions
        .with_handle(&sid, 3, |h| match h {
            crate::mapi::session::Handle::Stream { cursor, .. } => Some(*cursor),
            _ => None,
        })
        .flatten();
    assert_eq!(cursor, Some(0));
}

/// A same-handle copy would advance the cursor it then writes through, so the
/// extent validated before the copy is not the extent written. It must be
/// refused with both cursors untouched ([MS-OXCPRPT] §3.2.5.19).
#[tokio::test]
async fn copy_to_stream_rejects_a_same_handle_copy() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 3, b"abcdef".to_vec(), 2, false);
    let mut body = vec![0x3A, 0, 3, 3];
    body.extend_from_slice(&2u64.to_le_bytes());
    let out = dispatch_ctx(&state, &sid, &body).await;
    assert_eq!(out[0], 0x3A);
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::InvalidParameter,
        "a same-handle copy is refused, not silently allowed to grow the stream"
    );
    let (cursor, len) = state
        .sessions
        .with_handle(&sid, 3, |h| match h {
            crate::mapi::session::Handle::Stream { data, cursor, .. } => {
                Some((*cursor, data.as_ref().map(|d| d.read().len()).unwrap_or(0)))
            }
            _ => None,
        })
        .flatten()
        .expect("stream");
    assert_eq!(cursor, 2, "the refused copy moves neither cursor");
    assert_eq!(len, 6, "the refused copy does not grow the stream");
}

/// A copy must obey the same per-stream ceiling as `RopWriteStream`, and it
/// must refuse BEFORE the source cursor moves.
#[tokio::test]
async fn copy_to_stream_enforces_the_per_stream_ceiling_before_copying() {
    let (mut state, sid) = state_with_session();
    state.cfg.max_attachment_bytes = 1024;
    install_stream(&state, &sid, 3, vec![7u8; 16], 0, true);
    install_stream(&state, &sid, 4, vec![1u8; 1024], 1024, false);
    let mut body = vec![0x3A, 0, 3, 4];
    body.extend_from_slice(&16u64.to_le_bytes());
    let out = dispatch_ctx(&state, &sid, &body).await;
    assert_eq!(out.len(), 22, "the counts layout is kept on failure");
    assert_eq!(rop_rv(&out), RopErrorCode::NotEnoughMemory);
    assert_eq!(u64::from_le_bytes(out[6..14].try_into().expect("read")), 0);
    let (src_cursor, dest_len) = state
        .sessions
        .with_handle(&sid, 3, |h| match h {
            crate::mapi::session::Handle::Stream { cursor, .. } => Some(*cursor),
            _ => None,
        })
        .flatten()
        .map(|c| {
            let len = state
                .sessions
                .with_handle(&sid, 4, |h| match h {
                    crate::mapi::session::Handle::Stream { data, .. } => {
                        Some(data.as_ref().map(|d| d.read().len()).unwrap_or(0))
                    }
                    _ => None,
                })
                .flatten();
            (c, len)
        })
        .expect("source stream");
    assert_eq!(
        src_cursor, 0,
        "the refused copy does not consume the source"
    );
    assert_eq!(dest_len, Some(1024), "the destination is not grown");
}

/// Bookmark resolution must use the table's ACTIVE view: with a restriction,
/// the cursor indexes the FILTERED rows (that is what `RopQueryRows` advances),
/// so `RopCreateBookmark` must pin the visible row, not the raw row at the same
/// offset. A row-set-indexed implementation returns row_id 1 here (importance
/// 1, filtered OUT) instead of 5.
#[tokio::test]
async fn bookmark_on_a_restricted_table_pins_the_visible_row() {
    let (state, sid) = state_with_session();
    let cs = vec![crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_INTEGER32,
        0x0017,
    )];
    let mk_row = |imp: i32| crate::mapi::session::TableRow {
        row_id: imp as u64,
        cells: vec![crate::mapi::data::PropertyValue::Integer32(imp)],
        source: None,
    };
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            7,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs.clone(),
                rows: vec![mk_row(1), mk_row(5), mk_row(2)],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 3,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });
    // Restrict to importance == 5 -> the visible view is exactly [row_id 5].
    let mut rdata = vec![0x04u8, 4];
    rdata.extend_from_slice(&0x0003u16.to_le_bytes());
    rdata.extend_from_slice(&0x0017u16.to_le_bytes());
    rdata.extend_from_slice(&0x0003u16.to_le_bytes());
    rdata.extend_from_slice(&0x0017u16.to_le_bytes());
    rdata.extend_from_slice(&5i32.to_le_bytes());
    let mut body = vec![0x14u8, 0, 7, 0];
    body.extend_from_slice(&u16::try_from(rdata.len()).expect("len").to_le_bytes());
    body.extend_from_slice(&rdata);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &body).await),
        RopErrorCode::Success
    );

    // CreateBookmark: the 3-byte header (RopId · LogonId · InputHandleIndex)
    // with NO body ([MS-OXCROPS] §2.2.5.11.1). The response echoes the
    // request's InputHandleIndex, not a nonexistent OutputHandleIndex.
    let bm = dispatch(&state, &sid, &[0x1B, 0, 7]).await;
    assert_eq!(rop_rv(&bm), RopErrorCode::Success);
    assert_eq!(bm[1], 7, "the response echoes InputHandleIndex");
    let size = u16::from_le_bytes([bm[6], bm[7]]);
    assert_eq!(size, 4, "a ULONG bookmark");
    let bookmark = u32::from_le_bytes([bm[8], bm[9], bm[10], bm[11]]);
    assert_eq!(
        bookmark, 5,
        "the bookmark names the VISIBLE row, not the raw row at the cursor"
    );

    // SeekRowBookmark resolves it and leaves the cursor on that visible row.
    let mut seek = vec![0x19, 0, 7];
    seek.extend_from_slice(&4u16.to_le_bytes());
    seek.extend_from_slice(&bookmark.to_le_bytes());
    seek.extend_from_slice(&0i32.to_le_bytes());
    seek.push(1);
    let out = dispatch(&state, &sid, &seek).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(out[6], 0, "the row is still visible");
    let cursor = state
        .sessions
        .with_handle(&sid, 7, |h| match h {
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                cursor,
                ..
            } => Some(*cursor),
            _ => None,
        })
        .flatten()
        .expect("table");
    assert_eq!(cursor, 0, "the cursor sits on the only visible row");

    // QueryPosition: cursor 0 of a one-row filtered view (same convention as
    // `restrict_and_query_position_filter_table`).
    let qp = dispatch(&state, &sid, &[0x17, 0, 7]).await;
    assert_eq!(u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]), 0);
    assert_eq!(u32::from_le_bytes([qp[10], qp[11], qp[12], qp[13]]), 1);
}

#[tokio::test]
async fn seek_row_advances_and_clamps_cursor() {
    let (state, sid) = state_with_session();
    let cs = vec![crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_INTEGER32,
        0x0017,
    )];
    let mk_row = |i: u64| crate::mapi::session::TableRow {
        row_id: i,
        cells: vec![crate::mapi::data::PropertyValue::Integer32(i as i32)],
        source: None,
    };
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            8,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs.clone(),
                rows: vec![mk_row(1), mk_row(2), mk_row(3)],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 3,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });

    // SeekRow: RopId(0x18) ┬Ę LogonId(0) ┬Ę InHandle(8) ┬Ę Origin(0) ┬Ę
    // RowCount(4 LE = 2) ┬Ę WantRowMovedCount(1). Cursor should be 2 after.
    let mut body = vec![0x18, 0, 8, 0];
    body.extend_from_slice(&2i32.to_le_bytes());
    body.push(1);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x18);
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    assert_eq!(out[6], 0, "a fully satisfied seek reports no shortfall");
    assert_eq!(
        i32::from_le_bytes([out[7], out[8], out[9], out[10]]),
        2,
        "RowsSought echoes the rows actually moved"
    );

    // QueryPosition should now report numerator=2, denominator=3.
    let qp = dispatch(&state, &sid, &[0x17, 0, 8]).await;
    let num = u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]);
    let den = u32::from_le_bytes([qp[10], qp[11], qp[12], qp[13]]);
    assert_eq!((num, den), (2, 3));

    // Seek past the end from the CURRENT position (Origin=1): RowCount=10
    // should clamp cursor at 3 and report has_sought_less=1.
    let mut body2 = vec![0x18, 0, 8, 1];
    body2.extend_from_slice(&10i32.to_le_bytes());
    body2.push(1);
    let out2 = dispatch(&state, &sid, &body2).await;
    assert_eq!(out2[6], 1, "has_sought_less when clamped");
    assert_eq!(
        i32::from_le_bytes([out2[7], out2[8], out2[9], out2[10]]),
        1,
        "RowsSought is the clamped distance"
    );

    // BOOKMARK_END (Origin=2) with a negative RowCount seeks back from the
    // end of the table.
    let mut body3 = vec![0x18, 0, 8, 2];
    body3.extend_from_slice(&(-2i32).to_le_bytes());
    body3.push(1);
    let out3 = dispatch(&state, &sid, &body3).await;
    assert_eq!(out3[0], 0x18);
    assert_eq!(out3[6], 0);
    assert_eq!(
        i32::from_le_bytes([out3[7], out3[8], out3[9], out3[10]]),
        -2
    );
    let qp = dispatch(&state, &sid, &[0x17, 0, 8]).await;
    let num = u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]);
    assert_eq!(num, 1, "cursor moved two rows back from END");
}

#[tokio::test]
async fn sort_table_reorders_rows_descending() {
    let (state, sid) = state_with_session();
    let tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_INTEGER32,
        0x0017, // PR_IMPORTANCE
    );
    let cs = vec![tag];
    let mk_row = |i: i32| crate::mapi::session::TableRow {
        row_id: i as u64,
        cells: vec![crate::mapi::data::PropertyValue::Integer32(i)],
        source: None,
    };
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            9,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs.clone(),
                rows: vec![mk_row(1), mk_row(5), mk_row(3)],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 3,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });

    // SortTable: RopId(0x13) ┬Ę LogonId(0) ┬Ę InHandle(9) ┬Ę
    // SortTableFlags(0) ┬Ę SortOrderCount(2 LE=1) ┬Ę CategoryCount(0) ┬Ę
    // ExpandedCount(0) ┬Ę SortOrder[0]: Tag(4) ┬Ę Order(0x01=desc).
    let mut body = vec![0x13, 0, 9, 0, 1, 0, 0, 0, 0, 0];
    let mut tagb = Vec::new();
    tag.encode(&mut tagb);
    body.extend_from_slice(&tagb);
    body.push(0x01);
    let out = dispatch(&state, &sid, &body).await;
    let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);

    // QueryRows(3): the served importance cells should be 5,3,1 (DESC).
    let qr = dispatch(&state, &sid, &[0x15, 0, 9, 0, 0, 3, 0]).await;
    let rc = u16::from_le_bytes([qr[7], qr[8]]);
    assert_eq!(rc, 3);
    // Each row is flag(1) + Integer32(4): off starts at 9.
    let vals: Vec<i32> = (0..3)
        .map(|i| {
            let base = 9 + i * 5;
            i32::from_le_bytes([qr[base + 1], qr[base + 2], qr[base + 3], qr[base + 4]])
        })
        .collect();
    assert_eq!(vals, vec![5, 3, 1]);
}

/// The synthetic Calendar folder row carries the `__calendar__` role so
/// `mailbox_to_cells` renders `PR_CONTAINER_CLASS=IPF.Appointment` and
/// `folder_kind_for_role` resolves to `FolderKind::Calendar` (closing
/// audit gap S2c: the calendar folder was previously invisible to
/// Outlook's hierarchy-table walk).
#[test]
fn synth_calendar_folder_row_has_ipf_appointment_class() {
    let row = synth_folder_row(
        store::CALENDAR_BACKEND_ID,
        "Calendar",
        store::CALENDAR_BACKEND_ID,
    );
    let src = row.source.expect("synth row carries a JmapMailbox source");
    let mbx = src
        .downcast_ref::<crate::jmap::JmapMailbox>()
        .expect("source is a JmapMailbox");
    assert_eq!(mbx.role.as_deref(), Some(store::CALENDAR_BACKEND_ID));
    assert_eq!(mbx.name.as_deref(), Some("Calendar"));
    let cs = [crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING,
        store::PR_CONTAINER_CLASS,
    )];
    let cells = store::mailbox_to_cells(mbx, &cs);
    use crate::mapi::data::PropertyValue;
    match &cells[0] {
        PropertyValue::String(s) => assert_eq!(s, "IPF.Appointment"),
        other => panic!("expected String cell, got {:?}", other),
    }
    assert_eq!(
        store::folder_kind_for_role(mbx.role.as_deref()),
        FolderKind::Calendar
    );
    assert_eq!(
        store::folder_kind_for_backend_id(store::CALENDAR_BACKEND_ID),
        Some(FolderKind::Calendar)
    );
}

/// The synthetic Contacts folder row renders `PR_CONTAINER_CLASS=IPF.Contact`.
#[test]
fn synth_contacts_folder_row_has_ipf_contact_class() {
    let row = synth_folder_row(
        store::CONTACTS_BACKEND_ID,
        "Contacts",
        store::CONTACTS_BACKEND_ID,
    );
    let mbx = row
        .source
        .as_ref()
        .and_then(|s| s.downcast_ref::<crate::jmap::JmapMailbox>())
        .expect("source is a JmapMailbox");
    let cs = [crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING,
        store::PR_CONTAINER_CLASS,
    )];
    let cells = store::mailbox_to_cells(mbx, &cs);
    use crate::mapi::data::PropertyValue;
    match &cells[0] {
        PropertyValue::String(s) => assert_eq!(s, "IPF.Contact"),
        other => panic!("expected String cell, got {:?}", other),
    }
    assert_eq!(
        store::folder_kind_for_role(mbx.role.as_deref()),
        FolderKind::Contacts
    );
    assert_eq!(
        store::folder_kind_for_backend_id(store::CONTACTS_BACKEND_ID),
        Some(FolderKind::Contacts)
    );
}

/// `parse_calendar_multistatus` turns a CalDAV `<C:calendar-data>`
/// multistatus body into `TableRow`s carrying a cached `CalendarItem`,
/// keyed off the iCalendar UID (via `parse_ics_event`).
#[test]
fn parse_calendar_multistatus_yields_calendar_item_rows() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:mtg-123@example\r\nSUMMARY:Standup\r\nDTSTART:20260101T090000Z\r\nDTEND:20260101T093000Z\r\nLOCATION:Room 1\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let xml = format!(
        "<?xml version=\"1.0\"?>\n<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
             <D:response><D:href>/dav/cal/u/event.ics</D:href>\
             <D:propstat><D:prop><C:calendar-data>{}</C:calendar-data></D:prop></D:propstat>\
             </D:response></D:multistatus>",
        ics
    );
    let rows =
        parse_calendar_multistatus(&xml, "https://dav/cal/u/Cal/", usize::MAX).expect("parse");
    assert_eq!(rows.len(), 1);
    let src = rows[0].source.as_ref().expect("row carries CalendarItem");
    let item = src
        .downcast_ref::<crate::calendar::CalendarItem>()
        .expect("source is a CalendarItem");
    assert_eq!(item.uid, "mtg-123@example");
    assert_eq!(item.subject, "Standup");
    // row_id is the FNV-1a of `collection_href#uid`: stable across sessions
    // AND unique across calendars that share a UID.
    assert_eq!(
        rows[0].row_id,
        store::message_id_from_jmap("https://dav/cal/u/Cal/#mtg-123@example")
    );
}

/// The same UID in two different collections must produce two different row
/// ids; hashing the bare UID merged the two events under one row.
#[test]
fn calendar_rows_identify_the_collection_so_a_shared_uid_stays_distinct() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:shared@example\r\nSUMMARY:S\r\nDTSTART:20260101T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let xml = format!(
        "<?xml version=\"1.0\"?>\n<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
             <D:response><D:href>/dav/cal/u/a.ics</D:href>\
             <D:propstat><D:prop><C:calendar-data>{}</C:calendar-data></D:prop></D:propstat>\
             </D:response></D:multistatus>",
        ics
    );
    let a = parse_calendar_multistatus(&xml, "https://dav/cal/u/A/", usize::MAX).expect("parse A");
    let b = parse_calendar_multistatus(&xml, "https://dav/cal/u/B/", usize::MAX).expect("parse B");
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_ne!(a[0].row_id, b[0].row_id);
}

/// A malformed or truncated multistatus is an OUTAGE, not an empty calendar:
/// returning zero rows would present a partial snapshot as complete.
#[test]
fn parse_calendar_multistatus_fails_closed_on_malformed_or_truncated_bodies() {
    // Not XML at all.
    assert!(parse_calendar_multistatus("", "https://dav/cal/u/Cal/", usize::MAX).is_err());
    assert!(
        parse_calendar_multistatus(
            "<?xml version=\"1.0\"?><x/>",
            "https://dav/cal/u/Cal/",
            usize::MAX
        )
        .is_err()
    );
    // A well-formed multistatus with no events is a successful empty read.
    let empty = "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\"></D:multistatus>";
    assert!(
        parse_calendar_multistatus(empty, "https://dav/cal/u/Cal/", usize::MAX)
            .expect("empty multistatus")
            .is_empty()
    );
    // A body cut off before `</multistatus>` parses without an error but is
    // not a complete snapshot.
    let truncated = "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\"><D:response>";
    assert!(parse_calendar_multistatus(truncated, "https://dav/cal/u/Cal/", usize::MAX).is_err());
}

/// A 207 whose `calendar-data` propstat FAILED for one resource must be a
/// typed error, not a partial calendar: returning only the readable events
/// would present an incomplete snapshot as complete.
#[test]
fn parse_calendar_multistatus_rejects_a_failed_calendar_data_propstat() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ok@example\r\nSUMMARY:Ok\r\nDTSTART:20260101T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let xml = format!(
        "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
         <D:response><D:href>/dav/cal/u/a.ics</D:href>\
         <D:propstat><D:prop><C:calendar-data>{ics}</C:calendar-data></D:prop>\
         <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>\
         <D:response><D:href>/dav/cal/u/b.ics</D:href>\
         <D:propstat><D:prop><C:calendar-data/></D:prop>\
         <D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat></D:response>\
         </D:multistatus>"
    );
    assert!(
        parse_calendar_multistatus(&xml, "https://dav/cal/u/Cal/", usize::MAX).is_err(),
        "a failed calendar-data propstat must fail closed"
    );
}

/// An UNRELATED optional property failing in its own propstat must NOT reject
/// the event: only a failed `calendar-data` does.
#[test]
fn parse_calendar_multistatus_ignores_an_unrelated_failed_propstat() {
    let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:ok@example\r\nSUMMARY:Ok\r\nDTSTART:20260101T090000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let xml = format!(
        "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
         <D:response><D:href>/dav/cal/u/a.ics</D:href>\
         <D:propstat><D:prop><D:getetag/></D:prop>\
         <D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>\
         <D:propstat><D:prop><C:calendar-data>{ics}</C:calendar-data></D:prop>\
         <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>\
         </D:multistatus>"
    );
    let rows = parse_calendar_multistatus(&xml, "https://dav/cal/u/Cal/", usize::MAX)
        .expect("an unrelated property failure does not reject the event");
    assert_eq!(rows.len(), 1);
}

/// A self-closing `<multistatus/>` is a valid EMPTY multistatus (RFC 4918
/// §13), not a truncated body.
#[test]
fn parse_calendar_multistatus_accepts_a_self_closing_empty_multistatus() {
    let xml = "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\"/>";
    let rows = parse_calendar_multistatus(xml, "https://dav/cal/u/Cal/", usize::MAX)
        .expect("a self-closing multistatus is a complete empty snapshot");
    assert!(rows.is_empty());
}

/// A `<response>` carrying a top-level `<status>` (instead of a `<propstat>`)
/// is a FAILED resource (RFC 4918 §14.24): the event could not be read, so the
/// snapshot is incomplete and must be a typed error.
#[test]
fn parse_calendar_multistatus_rejects_a_failed_resource_response() {
    let xml = "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">\
               <D:response><D:href>/dav/cal/u/a.ics</D:href>\
               <D:status>HTTP/1.1 404 Not Found</D:status></D:response>\
               </D:multistatus>";
    assert!(
        parse_calendar_multistatus(xml, "https://dav/cal/u/Cal/", usize::MAX).is_err(),
        "a failed resource response must fail closed, not drop the event silently"
    );
}

// ---- RopDeleteFolder DeleteFolderFlags ([MS-OXCFOLD] §2.2.1.3) ---------

#[derive(Clone)]
struct DeleteStubCtl {
    base: String,
    /// Every mailbox the stub reports from `Mailbox/query` + `Mailbox/get`,
    /// as `(id, parent_id)`. `RopDeleteFolder` inverts `FolderId` against
    /// this set and walks the subtree over it.
    mailboxes: Vec<(String, Option<String>)>,
    calls: std::sync::Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    /// When set, every `Mailbox/set destroy` is rejected with this SetError
    /// type (e.g. `mailboxHasEmail`), so the refusal path can be driven.
    refuse_with: Option<String>,
    /// When non-empty, only these mailbox ids are refused (with
    /// `refuse_with`); every other id is destroyed, so a partial refusal can
    /// be driven.
    refuse_ids: Vec<String>,
    /// When set, every `Mailbox/set destroy` is answered with a
    /// method-level `error` response of this type.
    method_error: Option<String>,
}

/// Spawn a stub JMAP server whose `Mailbox/get` reports the given
/// `(id, parent_id)` mailboxes and whose `Mailbox/set destroy` records each
/// requested id with its `onDestroyRemoveEmails` value. Returns
/// `(base_url, recorded)`.
async fn spawn_delete_folder_stub(
    mailboxes: Vec<(&'static str, Option<&'static str>)>,
) -> (
    String,
    std::sync::Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
) {
    spawn_delete_folder_stub_with(mailboxes, None, None, &[]).await
}

/// As [`spawn_delete_folder_stub`] but lets the caller script a refusal
/// (`refuse_with`, a `notDestroyed` SetError type) or a method-level error.
async fn spawn_delete_folder_stub_with(
    mailboxes: Vec<(&'static str, Option<&'static str>)>,
    refuse_with: Option<&'static str>,
    method_error: Option<&'static str>,
    refuse_ids: &[&'static str],
) -> (
    String,
    std::sync::Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
) {
    use axum::response::Response;
    use axum::routing::{get, post};

    async fn session(
        axum::Extension(ctl): axum::Extension<DeleteStubCtl>,
    ) -> axum::Json<serde_json::Value> {
        use serde_json::json;
        axum::Json(json!({
            "apiUrl": ctl.base,
            "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
            "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
            "eventSourceUrl": format!("{}/eventsource", ctl.base),
            "state": "s",
            "username": "u",
            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {}
        }))
    }

    async fn api(axum::Extension(ctl): axum::Extension<DeleteStubCtl>, body: String) -> Response {
        use serde_json::{Value, json};
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let calls = req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let call_id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "Mailbox/query" => {
                    // Honour the role filter the gateway sends: the fixture's
                    // second field IS the role (an unfiltered query must not
                    // be enough to pass a test).
                    let role = args
                        .get("filter")
                        .and_then(|f| f.get("role"))
                        .and_then(|r| r.as_str());
                    let ids: Vec<&str> = ctl
                        .mailboxes
                        .iter()
                        .filter(|(_, r)| role.is_none_or(|role| r.as_deref() == Some(role)))
                        .map(|(id, _)| id.as_str())
                        .collect();
                    json!({"accountId": "a", "ids": ids, "total": ids.len()})
                }
                "Mailbox/get" => {
                    let list: Vec<Value> = ctl
                        .mailboxes
                        .iter()
                        .map(|(id, second)| {
                            // The fixture's second field doubles as the
                            // parent id (delete-folder tests) and as the
                            // RFC 8621 role (receive-folder tests), so it is
                            // emitted as a role only when it IS one.
                            let mut obj = json!({"id": id, "name": id, "parentId": second});
                            if let Some(role) = second
                                && matches!(
                                    role.as_str(),
                                    "inbox"
                                        | "sent"
                                        | "drafts"
                                        | "trash"
                                        | "junk"
                                        | "archive"
                                        | "all"
                                        | "flagged"
                                        | "important"
                                        | "subscribed"
                                )
                            {
                                obj["role"] = json!(role);
                            }
                            obj
                        })
                        .collect();
                    json!({"accountId": "a", "list": list})
                }
                "Mailbox/set" => {
                    let destroy = args
                        .get("destroy")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let remove = args
                        .get("onDestroyRemoveEmails")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    for id in &destroy {
                        if let Some(s) = id.as_str() {
                            ctl.calls.lock().await.push((s.to_string(), remove));
                        }
                    }
                    if let Some(t) = &ctl.method_error {
                        json!({"type": t, "description": "scripted"})
                    } else if let Some(t) = &ctl.refuse_with {
                        let mut nd = serde_json::Map::new();
                        let mut destroyed = Vec::new();
                        for id in &destroy {
                            if let Some(s) = id.as_str() {
                                if ctl.refuse_ids.is_empty()
                                    || ctl.refuse_ids.iter().any(|r| r == s)
                                {
                                    nd.insert(s.to_string(), json!({"type": t}));
                                } else {
                                    destroyed.push(id.clone());
                                }
                            }
                        }
                        json!({"accountId": "a", "notDestroyed": nd, "destroyed": destroyed})
                    } else {
                        json!({"accountId": "a", "destroyed": destroy})
                    }
                }
                // RFC 8620 §3.6.2: every invocation gets a response. The
                // hard-delete walk batches `Email/query`+`Email/get`, and a
                // missing `Email/get` entry is a malformed reply the client
                // must fail closed on, so the stub answers both (empty).
                "Email/query" => json!({"accountId": "a", "ids": [], "total": 0}),
                "Email/get" => json!({"accountId": "a", "list": [], "state": "s"}),
                _ => json!({"accountId": "a"}),
            };
            if name == "Mailbox/set" && ctl.method_error.is_some() {
                responses.push(json!(["error", result, call_id]));
            } else {
                responses.push(json!([name, result, call_id]));
            }
        }
        let resp = json!({"methodResponses": responses, "sessionState": "s"});
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
            .unwrap()
    }

    let calls = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = DeleteStubCtl {
        base: base.clone(),
        mailboxes: mailboxes
            .into_iter()
            .map(|(id, parent)| (id.to_string(), parent.map(str::to_string)))
            .collect(),
        calls: calls.clone(),
        refuse_with: refuse_with.map(str::to_string),
        refuse_ids: refuse_ids.iter().map(|s| s.to_string()).collect(),
        method_error: method_error.map(str::to_string),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, calls)
}

/// Drive one `RopDeleteFolder` through the Execute dispatcher against a
/// stub JMAP backend and return the decoded `ReturnValue`.
async fn run_delete_folder_rop(base: &str, backend_id: &str, delete_flags: u8) -> RopErrorCode {
    run_delete_folder_rop_full(base, backend_id, delete_flags)
        .await
        .0
}

/// As [`run_delete_folder_rop`] but also returns the decoded
/// `PartialCompletion` byte of the `RopDeleteFolder` response
/// ([MS-OXCROPS] §2.2.4.3.2).
async fn run_delete_folder_rop_full(
    base: &str,
    backend_id: &str,
    delete_flags: u8,
) -> (RopErrorCode, u8) {
    run_delete_folder_rop_full_storage(base, backend_id, delete_flags, None).await
}

/// As [`run_delete_folder_rop_full`] but with an optional gateway storage
/// wired onto the MAPI state, so the EAS `folder_map` mirroring of the
/// destroy can be asserted.
///
/// The input handle is the synthetic Root (its backend id is ignored) and
/// the wire `FolderId` names a top-level target, exactly as [MS-OXCFOLD]
/// §2.2.1.3.1 requires, so these tests fail if the handler ever deletes the
/// handle instead of the `FolderId`.
async fn run_delete_folder_rop_full_storage(
    base: &str,
    target_id: &str,
    delete_flags: u8,
    storage: Option<std::sync::Arc<crate::storage::Storage>>,
) -> (RopErrorCode, u8) {
    run_delete_folder_rop_kind(
        base,
        target_id,
        delete_flags,
        storage,
        "0",
        crate::mapi::session::FolderKind::Root,
    )
    .await
}

/// As [`run_delete_folder_rop_full_storage`] but with an explicit PARENT
/// handle backend id and folder kind, so a delete routed through a non-mail
/// parent (Calendar/Contacts) can be asserted to be rejected and a Mail
/// handle can be pointed at a specific parent mailbox.
async fn run_delete_folder_rop_kind(
    base: &str,
    target_id: &str,
    delete_flags: u8,
    storage: Option<std::sync::Arc<crate::storage::Storage>>,
    parent_backend: &str,
    parent_kind: crate::mapi::session::FolderKind,
) -> (RopErrorCode, u8) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.to_string();
    cfg.email_enabled = true;
    let mut state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    if let Some(storage) = storage {
        state = state.with_storage(storage);
    }
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 3;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: parent_backend.into(),
                kind: parent_kind,
            },
        );
    });
    // Wire: RopId(0x1D) · LogonId(0) · InputHandle(3) ·
    // DeleteFolderFlags(1) · FolderId(hash of the target)(8).
    let mut body: Vec<u8> = vec![0x1D, 0, INPUT_HANDLE];
    body.push(delete_flags);
    body.extend(store::folder_id_from_backend(target_id).to_le_bytes());
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success, "Execute must succeed");
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x1D, "echoed RopId");
    assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    let partial = payload[6];
    (RopErrorCode::from_u32(rv), partial)
}

/// `DEL_MESSAGES` (0x01) must set `onDestroyRemoveEmails` so a non-empty
/// folder can be deleted (otherwise JMAP rejects it with `mailboxHasEmail`).
/// `DELETE_HARD_DELETE` (0x10) is required alongside it: a soft-delete
/// request is rejected as unsupported.
#[tokio::test]
async fn rop_delete_folder_del_messages_sets_on_destroy_remove_emails() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
    let rv = run_delete_folder_rop(&base, "mb-1", DEL_MESSAGES | DELETE_HARD_DELETE).await;
    assert_eq!(rv, RopErrorCode::Success);
    let rec = calls.lock().await.clone();
    assert_eq!(rec, vec![("mb-1".to_string(), true)]);
}

/// With no `DEL_MESSAGES` the removal flag stays false (an empty-folder
/// destroy only), preserving the default rule.
#[tokio::test]
async fn rop_delete_folder_without_flags_keeps_remove_emails_false() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
    let rv = run_delete_folder_rop(&base, "mb-1", DELETE_HARD_DELETE).await;
    assert_eq!(rv, RopErrorCode::Success);
    let rec = calls.lock().await.clone();
    assert_eq!(rec, vec![("mb-1".to_string(), false)]);
}

/// [MS-OXCFOLD] §3.2.5.3: with `DELETE_HARD_DELETE` clear the folder is
/// only SOFT-deleted (recoverable). The gateway has no soft-deleted state,
/// so it MUST reject the request as unsupported rather than permanently
/// destroying the mailbox through the hard-delete path.
#[tokio::test]
async fn rop_delete_folder_soft_delete_is_not_supported() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
    let (rv, _partial) = run_delete_folder_rop_full(&base, "mb-1", DEL_MESSAGES).await;
    assert_eq!(rv, RopErrorCode::NoSupport);
    assert!(
        calls.lock().await.is_empty(),
        "a soft-delete request must not permanently destroy the mailbox"
    );
}

/// `DEL_FOLDERS` (0x04) must destroy the whole subtree deepest-first so a
/// parent is never destroyed while a child still exists.
#[tokio::test]
async fn rop_delete_folder_del_folders_destroys_subtree_deepest_first() {
    let (base, calls) = spawn_delete_folder_stub(vec![
        ("root", None),
        ("child-a", Some("root")),
        ("grandchild", Some("child-a")),
        ("other", None),
        ("unrelated", Some("other")),
    ])
    .await;
    let rv = run_delete_folder_rop(&base, "root", DEL_FOLDERS | DELETE_HARD_DELETE).await;
    assert_eq!(rv, RopErrorCode::Success);
    let rec = calls.lock().await.clone();
    let ids: Vec<&str> = rec.iter().map(|(id, _)| id.as_str()).collect();
    // The root is destroyed last; both descendants before it.
    assert_eq!(ids.last().copied(), Some("root"));
    assert!(ids.contains(&"child-a"));
    assert!(ids.contains(&"grandchild"));
    assert!(
        !ids.contains(&"unrelated"),
        "a sibling subtree must not be touched: {ids:?}"
    );
}

/// [MS-OXCFOLD] §2.2.1.3.1: the input handle is the PARENT and `FolderId`
/// names the folder to delete. Deleting a child must destroy exactly that
/// child, never the handle's folder or its siblings.
#[tokio::test]
async fn rop_delete_folder_targets_folder_id_not_the_input_handle() {
    let (base, calls) = spawn_delete_folder_stub(vec![
        ("parent-folder", None),
        ("mb-child", Some("parent-folder")),
        ("mb-sibling", Some("parent-folder")),
    ])
    .await;
    // The driver wires the input handle to `parent-folder` (the target's
    // real parent); the wire `FolderId` names `mb-child`.
    let rv = run_delete_folder_rop_kind(
        &base,
        "mb-child",
        DELETE_HARD_DELETE,
        None,
        "parent-folder",
        crate::mapi::session::FolderKind::Mail,
    )
    .await
    .0;
    assert_eq!(rv, RopErrorCode::Success);
    let ids: Vec<String> = calls
        .lock()
        .await
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(
        ids,
        vec!["mb-child".to_string()],
        "only the FolderId target may be destroyed, not the parent handle"
    );
}

/// [MS-OXCFOLD] §2.2.1.3.1: the handle is the target's PARENT. A stale Mail
/// handle that no longer parents the target (another client moved it) must
/// NOT be able to delete that target — a clean NotFound, nothing destroyed.
#[tokio::test]
async fn rop_delete_folder_rejects_target_not_child_of_handle() {
    let (base, calls) = spawn_delete_folder_stub(vec![
        ("parent-a", None),
        ("parent-b", None),
        ("mb-child", Some("parent-b")),
    ])
    .await;
    // The handle names `parent-a`, but the target lives under `parent-b`.
    let (rv, _partial) = run_delete_folder_rop_kind(
        &base,
        "mb-child",
        DELETE_HARD_DELETE,
        None,
        "parent-a",
        crate::mapi::session::FolderKind::Mail,
    )
    .await;
    assert_eq!(rv, RopErrorCode::NotFound);
    assert!(
        calls.lock().await.is_empty(),
        "a target that is not a child of the handle must not be destroyed"
    );
}

/// A `FolderId` that matches no mailbox in the account is a clean NotFound
/// (nothing is destroyed), never a destroy of the parent handle.
#[tokio::test]
async fn rop_delete_folder_unresolved_folder_id_is_not_found() {
    let (base, calls) = spawn_delete_folder_stub(vec![("parent-folder", None)]).await;
    let (rv, _partial) =
        run_delete_folder_rop_full(&base, "no-such-mailbox", DELETE_HARD_DELETE).await;
    assert_eq!(rv, RopErrorCode::NotFound);
    assert!(
        calls.lock().await.is_empty(),
        "an unresolvable FolderId must not touch the store"
    );
}

/// A delete routed through a Calendar (non-mail) parent handle is a
/// malformed / cross-hierarchy ROP: `RopCreateFolder` accepts only a Mail
/// parent and Calendar is a gateway-owned leaf, so no mail folder is ever
/// its child. The handler MUST reject it with `ecNotSupported` before
/// touching the store rather than destroy whichever mail folder matches
/// `FolderId`.
#[tokio::test]
async fn rop_delete_folder_rejects_calendar_parent_handle() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-child", None)]).await;
    let (rv, _partial) = run_delete_folder_rop_kind(
        &base,
        "mb-child",
        DELETE_HARD_DELETE,
        None,
        "parent",
        crate::mapi::session::FolderKind::Calendar,
    )
    .await;
    assert_eq!(rv, RopErrorCode::NoSupport);
    assert!(
        calls.lock().await.is_empty(),
        "a non-mail parent must not reach the JMAP delete path"
    );
}

/// As above for a Contacts parent handle.
#[tokio::test]
async fn rop_delete_folder_rejects_contacts_parent_handle() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-child", None)]).await;
    let (rv, _partial) = run_delete_folder_rop_kind(
        &base,
        "mb-child",
        DELETE_HARD_DELETE,
        None,
        "parent",
        crate::mapi::session::FolderKind::Contacts,
    )
    .await;
    assert_eq!(rv, RopErrorCode::NoSupport);
    assert!(
        calls.lock().await.is_empty(),
        "a non-mail parent must not reach the JMAP delete path"
    );
}

/// A top-level mail folder's parent is the synthetic Root, so a delete
/// routed through a Root handle MUST still succeed (the target is resolved
/// from `FolderId`).
#[tokio::test]
async fn rop_delete_folder_accepts_root_parent_handle() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-top", None)]).await;
    let (rv, _partial) = run_delete_folder_rop_kind(
        &base,
        "mb-top",
        DELETE_HARD_DELETE,
        None,
        "0",
        crate::mapi::session::FolderKind::Root,
    )
    .await;
    assert_eq!(rv, RopErrorCode::Success);
    let ids: Vec<String> = calls
        .lock()
        .await
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(ids, vec!["mb-top".to_string()]);
}

/// [MS-OXCFOLD] §2.2.1.3.1: `DeleteFolderFlags` defines only 0x01, 0x04 and
/// 0x10; any other bit MUST be rejected. The ROP fails with
/// `ecInvalidParam` and no mailbox is destroyed.
#[tokio::test]
async fn rop_delete_folder_rejects_invalid_flag_bits() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
    let (rv, _partial) = run_delete_folder_rop_full(&base, "mb-1", 0x02).await;
    assert_eq!(rv, RopErrorCode::InvalidParameter);
    assert!(
        calls.lock().await.is_empty(),
        "an invalid flag must not touch the store"
    );
}

/// `DELETE_HARD_DELETE` (0x10) is a valid bit and must be accepted (the
/// gateway maps both soft and hard deletes to a permanent JMAP destroy).
#[tokio::test]
async fn rop_delete_folder_accepts_delete_hard_delete_bit() {
    let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
    let (rv, partial) = run_delete_folder_rop_full(&base, "mb-1", DELETE_HARD_DELETE).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(partial, 0);
    assert_eq!(
        calls.lock().await.clone(),
        vec![("mb-1".to_string(), false)]
    );
}

/// When the store refuses every target (`mailboxHasEmail` with
/// `DEL_MESSAGES` unset), the ROP succeeds for no target and reports
/// `PartialCompletion` rather than a hard failure ([MS-OXCFOLD] §2.2.1.3.2).
#[tokio::test]
async fn rop_delete_folder_refusal_sets_partial_completion() {
    let (base, _calls) =
        spawn_delete_folder_stub_with(vec![("mb-1", None)], Some("mailboxHasEmail"), None, &[])
            .await;
    let (rv, partial) = run_delete_folder_rop_full(&base, "mb-1", DELETE_HARD_DELETE).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(partial, 1, "a refused destroy is a partial completion");
}

/// [MS-OXCFOLD] §2.2.1.3.2 `PartialCompletion`: a LATER failure after
/// earlier destroys committed still reports the confirmed partial progress,
/// while a failure that destroyed nothing and a fully-destroyed subtree do
/// not.
#[test]
fn delete_folder_partial_completion_matrix() {
    use RopErrorCode::{DiskError, Success};
    assert_eq!(delete_folder_partial_completion(3, 3, Success), 0);
    assert_eq!(delete_folder_partial_completion(2, 3, Success), 1);
    assert_eq!(delete_folder_partial_completion(0, 3, Success), 1);
    assert_eq!(delete_folder_partial_completion(2, 3, DiskError), 1);
    assert_eq!(delete_folder_partial_completion(0, 3, DiskError), 0);
    assert_eq!(delete_folder_partial_completion(0, 0, DiskError), 0);
}

/// A refused child must not abort the rest of the subtree walk: siblings and
/// independent branches are still destroyed, while the refused mailbox and
/// its ancestors are left alone. The ROP still reports PartialCompletion.
#[tokio::test]
async fn rop_delete_folder_refusal_continues_with_independent_entries() {
    // The visit order of two same-depth children is not part of the
    // contract, so refuse EACH child in turn: whichever one is visited
    // first, the refusal must not abort the walk before the independent
    // sibling is attempted.
    for refused in ["child-a", "child-b"] {
        let sibling = if refused == "child-a" {
            "child-b"
        } else {
            "child-a"
        };
        let (base, calls) = spawn_delete_folder_stub_with(
            vec![
                ("root", None),
                ("child-a", Some("root")),
                ("child-b", Some("root")),
            ],
            Some("mailboxHasChild"),
            None,
            &[refused],
        )
        .await;
        let (rv, partial) = run_delete_folder_rop_full(
            &base,
            "root",
            DEL_FOLDERS | DEL_MESSAGES | DELETE_HARD_DELETE,
        )
        .await;
        assert_eq!(rv, RopErrorCode::Success);
        assert_eq!(partial, 1, "a surviving target is a partial completion");
        let ids: Vec<String> = calls
            .lock()
            .await
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        assert!(
            ids.contains(&refused.to_string()),
            "the refused mailbox must still be attempted: {ids:?}"
        );
        assert!(
            ids.contains(&sibling.to_string()),
            "an independent sibling must still be destroyed after a refusal of {refused}: {ids:?}"
        );
        assert!(
            !ids.contains(&"root".to_string()),
            "an ancestor of a refused mailbox must never be destroyed: {ids:?}"
        );
    }
}

/// A JMAP method-level `error` on `Mailbox/set` is a hard failure, never a
/// silent success.
#[tokio::test]
async fn rop_delete_folder_method_error_is_disk_error() {
    let (base, _calls) =
        spawn_delete_folder_stub_with(vec![("mb-1", None)], None, Some("serverFail"), &[]).await;
    let (rv, _partial) = run_delete_folder_rop_full(&base, "mb-1", DELETE_HARD_DELETE).await;
    assert_eq!(rv, RopErrorCode::DiskError);
}

/// A mailbox created through EAS (so it has a `folder_map` row keyed on its
/// JMAP mailbox id) that is later destroyed through MAPI must have its
/// mirror pruned and a `folder-delete` journaled, or EAS FolderSync /
/// GetHierarchy keep advertising the deleted folder and already-primed
/// devices never receive its Delete.
#[tokio::test]
async fn rop_delete_folder_prunes_eas_folder_map_and_journals() {
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Projects",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .unwrap();

    let (base, _calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
    let (rv, partial) = run_delete_folder_rop_full_storage(
        &base,
        "mb-1",
        DELETE_HARD_DELETE,
        Some(storage.clone()),
    )
    .await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(partial, 0);

    assert!(
        storage.get_folder(owner, "mb-1").await.unwrap().is_none(),
        "the destroyed mailbox's folder_map row must be pruned"
    );
    let journal = storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .unwrap();
    assert!(
        journal
            .iter()
            .any(|r| r.server_id == "mb-1" && r.op == "folder-delete"),
        "a folder-delete must be journaled for the destroyed mailbox"
    );
}

/// A destroyed mailbox with no `folder_map` row (e.g. a system folder,
/// whose EAS ServerId is never a JMAP mailbox id) leaves the map untouched
/// and journals nothing.
#[tokio::test]
async fn rop_delete_folder_without_mapping_row_journals_nothing() {
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";

    let (base, _calls) = spawn_delete_folder_stub(vec![("unmapped-mb", None)]).await;
    let (rv, _partial) = run_delete_folder_rop_full_storage(
        &base,
        "unmapped-mb",
        DELETE_HARD_DELETE,
        Some(storage.clone()),
    )
    .await;
    assert_eq!(rv, RopErrorCode::Success);
    assert!(
        storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap()
            .is_empty(),
        "an unmapped mailbox destroy must journal nothing"
    );
}

/// A failure to record the pre-destroy prune intent must NOT be
/// acknowledged as success, and must NOT destroy the mailbox: without a
/// durable work list a destroyed mailbox stays advertised by EAS (a stale
/// `folder_map` row with no `folder-delete`) and a retry — rebuilding the
/// subtree from the now-childless hierarchy — could never recover its id.
/// The record is FAIL-CLOSED, so the ROP reports a retryable `DiskError`
/// and the destroy never runs. The pool is closed to force the record to
/// fail.
#[tokio::test]
async fn rop_delete_folder_record_failure_is_disk_error() {
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap(),
    );
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Projects",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .unwrap();

    let (base, _calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
    // Close the pool AFTER seeding the mapping but BEFORE the ROP runs, so
    // the pre-destroy prune-intent record cannot execute and the fail-closed
    // guard aborts without destroying the mailbox.
    storage.pool().close().await;
    let (rv, _partial) = run_delete_folder_rop_full_storage(
        &base,
        "mb-1",
        DELETE_HARD_DELETE,
        Some(storage.clone()),
    )
    .await;
    assert_eq!(
        rv,
        RopErrorCode::DiskError,
        "a failed prune-intent record must surface as a retryable error, never success"
    );
}

/// Drive one `RopHardDeleteMessagesAndSubfolders` (0x92) through the
/// Execute dispatcher and return the decoded `ReturnValue` plus the raw
/// response payload. The request chains a SECOND identical ROP so the test
/// can assert the first response is exactly 7 bytes
/// (`RopId · InputHandle · ReturnValue(4) · PartialCompletion(1)`) and the
/// second ROP stays aligned — a missing `PartialCompletion` byte would shift
/// the second response.
async fn run_hard_delete_subfolders_rop(base: &str, backend_id: &str) -> (RopErrorCode, Vec<u8>) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.to_string();
    cfg.email_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    const INPUT_HANDLE: u8 = 3;
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            INPUT_HANDLE,
            crate::mapi::session::Handle::Folder {
                backend_id: backend_id.into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });
    // Wire: [RopId(0x92) · LogonId(0) · InputHandle(3) ·
    // WantAsynchronous(0) · WantDeleteAssociated(0)] × 2, so the response
    // chain carries two 7-byte buffers back-to-back.
    let body: Vec<u8> = vec![0x92, 0, INPUT_HANDLE, 0, 0, 0x92, 0, INPUT_HANDLE, 0, 0];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success, "Execute must succeed");
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = body_out[4..].to_vec();
    assert_eq!(payload[0], 0x92, "echoed RopId");
    assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    (RopErrorCode::from_u32(rv), payload)
}

/// [MS-OXCFOLD] §2.2.1.10: a hard delete removes the folder's messages AND
/// its subfolders (the folder itself survives). Each child destroy must set
/// `onDestroyRemoveEmails` (a child that still holds mail would otherwise be
/// refused), and the walk must be deepest-first so a parent is never
/// destroyed while a child still exists.
#[tokio::test]
async fn rop_hard_delete_subfolders_removes_emails_and_walks_deepest_first() {
    let (base, calls) = spawn_delete_folder_stub(vec![
        ("root", None),
        ("child-a", Some("root")),
        ("grandchild", Some("child-a")),
        ("other", None),
        ("unrelated", Some("other")),
    ])
    .await;
    let (rv, payload) = run_hard_delete_subfolders_rop(&base, "root").await;
    assert_eq!(rv, RopErrorCode::Success);
    // Response alignment: the first ROP is exactly 7 bytes
    // (`RopId · InputHandle · ReturnValue(4) · PartialCompletion(1)`) and the
    // chained second ROP's RopId follows immediately. A response that omitted
    // the trailing `PartialCompletion` byte would place the second RopId one
    // byte early (at payload[6] instead of payload[7]).
    assert_eq!(
        payload[6], 0,
        "the hard-delete response must carry a trailing PartialCompletion byte"
    );
    assert_eq!(
        payload[7], 0x92,
        "the chained second ROP must stay byte-aligned after the 7-byte first response"
    );
    let rec = calls.lock().await.clone();
    let ids: Vec<&str> = rec.iter().map(|(id, _)| id.as_str()).collect();
    // The root folder itself is NOT deleted; its whole subtree is, and every
    // child destroy removes its emails.
    assert!(
        !ids.contains(&"root"),
        "the folder itself must survive a hard delete: {ids:?}"
    );
    assert!(ids.contains(&"child-a"));
    assert!(ids.contains(&"grandchild"));
    assert!(
        !ids.contains(&"unrelated"),
        "a sibling subtree must not be touched: {ids:?}"
    );
    assert!(
        rec.iter().all(|(_, remove)| *remove),
        "every child destroy must remove emails: {rec:?}"
    );
    // Deepest-first: the grandchild is destroyed before its parent.
    let pos = |id: &str| ids.iter().position(|x| *x == id).unwrap();
    assert!(
        pos("grandchild") < pos("child-a"),
        "grandchild must be destroyed before its parent: {ids:?}"
    );
}

/// P0-1: `Execute` carries every MAPI operation, and it used to build a
/// throwaway `JmapClient` per RPC. Every new client re-ran `GET /session`
/// before its first JMAP call (its session cache is per-instance), so the
/// per-request construction cost one extra round trip per Execute on top of
/// a discarded connection pool. Two Executes that both resolve a mailbox
/// through `Mailbox/query` must therefore produce exactly ONE `/session`
/// fetch: with a per-Execute client the second Execute would fetch it again.
#[tokio::test]
async fn execute_reuses_one_jmap_client_across_rpcs() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        session_hits: StdArc<AtomicUsize>,
        api_hits: StdArc<AtomicUsize>,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        ctl.session_hits.fetch_add(1, Ordering::SeqCst);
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
        ctl.api_hits.fetch_add(1, Ordering::SeqCst);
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-target"],"total":1}),
                "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                    {"id":"mbx-target","name":"Target","parentId":null}
                ]}),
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
    let session_hits = StdArc::new(AtomicUsize::new(0));
    let api_hits = StdArc::new(AtomicUsize::new(0));
    let ctl = Ctl {
        base: base.clone(),
        session_hits: session_hits.clone(),
        api_hits: api_hits.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base;
    cfg.email_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: "mbx-other".into(),
                kind: crate::mapi::session::FolderKind::Mail,
            },
        );
    });

    let target_fid = crate::mapi::store::folder_id_from_backend("mbx-target");
    let mut body = vec![0x02u8, 0x00, 3u8, 9u8];
    body.extend_from_slice(&target_fid.to_le_bytes());
    body.push(0);

    for request_id in ["{G}:1", "{G}:2"] {
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: request_id.into(),
            client_application: None,
            client_info: None,
            username: None,
            password: Some("pw".into()),
            cookies: vec![("MapiContext".to_string(), sid.to_string())],
            body: body.clone().into(),
        };
        let resp = handle_execute(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success, "Execute {request_id}");
    }

    assert_eq!(
        api_hits.load(Ordering::SeqCst),
        2,
        "each Execute must resolve the mailbox over JMAP (one request each)"
    );
    assert_eq!(
        session_hits.load(Ordering::SeqCst),
        1,
        "the shared client must cache the JMAP session across Executes; a \
             per-Execute client would fetch it once per RPC"
    );
}
/// The MAPI contacts contents table must use the process-wide CardDAV
/// client, not build one per read.
///
/// Proof: the shared client points at a counting stub while the `Config`
/// points at a dead port. If `fetch_contact_rows` still constructed its own
/// client from `cfg` it would talk to the dead port (no stub hit, empty
/// result); because it uses the injected client, the stub is hit and its
/// keep-alive connection is reused for the second call. The control arm
/// passes `None` with `cfg` pointing at the stub: the on-demand
/// construction is still available (hand-built configs / fixtures) and
/// opens a fresh connection per call, which is exactly the cost the shared
/// client removes.
/// The contact-photo path must resolve ONE contact per request. A full
/// address-book listing (which transfers every vCard, inline photos
/// included) for each photo read is O(N²) for a folder view that
/// materialises N avatars, so the handler lists hrefs only and GETs the
/// single match.
#[tokio::test]
async fn contact_photo_by_backend_id_targets_one_contact() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }
    fn content_length(head: &str) -> usize {
        head.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0)
    }

    let multistatus = concat!(
        r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">"#,
        // The collection itself must be skipped.
        r#"<D:response><D:href>/dav/card/u/</D:href><D:propstat>"#,
        r#"<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#,
        // A member whose own status failed must not be offered.
        r#"<D:response><D:href>/dav/card/u/gone.vcf</D:href><D:propstat>"#,
        r#"<D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>"#,
        r#"<D:response><D:href>/dav/card/u/a.vcf</D:href><D:propstat>"#,
        r#"<D:prop><D:getetag>"1"</D:getetag></D:prop>"#,
        r#"<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#,
        r#"</D:multistatus>"#
    );
    // A COMPLETE 1x1 PNG: a signature alone is no longer served (it is not
    // a decodable image), so the fixture must carry the whole file.
    let vcard = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Jane Doe\r\nEMAIL:jane@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==\r\nEND:VCARD\r\n";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    // Every REPORT body the lookup sends, so a return to downloading
    // unrelated cards (`address-data`) is detected instead of passing on a
    // stub that answers every REPORT the same way.
    let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let report_log = reports.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let counter = counter.clone();
            let report_log = report_log.clone();
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(end) = find(&buf, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let total = end + 4 + content_length(&head);
                        if buf.len() < total {
                            break;
                        }
                        let body = String::from_utf8_lossy(&buf[end + 4..total]).to_string();
                        if head.starts_with("REPORT") {
                            report_log.lock().unwrap().push(body);
                        }
                        buf.drain(..total);
                        counter.fetch_add(1, Ordering::SeqCst);
                        let resp = if head.starts_with("REPORT") {
                            format!(
                                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}",
                                multistatus.len(),
                                multistatus
                            )
                        } else if head.contains("/dav/card/u/a.vcf") {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/vcard\r\nContent-Length: {}\r\n\r\n{}",
                                vcard.len(),
                                vcard
                            )
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                        };
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let shared = crate::carddav::CarddavClient::new(&Config {
        carddav_base: format!("http://{addr}/dav/card"),
        ..Config::default()
    })
    .unwrap();
    let cfg = Config {
        carddav_base: "http://127.0.0.1:1/dav/card".to_string(),
        prefer_jmap_contacts: false,
        ..Config::default()
    };
    let pw = secrecy::SecretString::from("pw");
    // Take the identity from the REAL row pipeline: whatever the Contacts
    // table publishes as `row_id` is what the client's PR_MID / EntryID
    // carries, so that is what must resolve here.
    let rows = try_fetch_contact_rows(
        &cfg,
        None,
        Some(&shared),
        "u",
        &pw,
        store::CONTACTS_BACKEND_ID,
    )
    .await
    .expect("contact rows");
    let row = rows
        .iter()
        .find(|r| {
            r.source
                .as_ref()
                .and_then(|s| s.downcast_ref::<crate::mapi::converters::ContactSource>())
                .is_some_and(|v| v.vcard.contains("UID:c1"))
        })
        .expect("the contact row");
    let row_id = row.row_id;
    // The wire MID the client reads from that row, fed straight back in.
    let vcard_source = row
        .source
        .as_ref()
        .unwrap()
        .downcast_ref::<crate::mapi::converters::ContactSource>()
        .unwrap();
    let cells = crate::mapi::converters::contact_to_cells(
        vcard_source,
        &[crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_INTEGER64,
            store::PR_MID,
        )],
        store::CONTACTS_BACKEND_ID,
        row_id,
    );
    let crate::mapi::data::PropertyValue::Integer64(mid) = cells[0] else {
        panic!("PR_MID must be an Integer64");
    };
    assert_eq!(
        mid as u64, row_id,
        "the wire MID must be the published row id, not a hash of the vCard UID"
    );
    let found =
        contact_photo_by_backend_id(&cfg, None, Some(&shared), "u", &pw, &format!("{mid:x}"))
            .await
            .expect("photo lookup")
            .expect("the contact photo is found");
    assert!(found.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(
        found.bytes.len() > 8,
        "the whole image is served, not only its signature"
    );
    assert_eq!(found.name, "ContactPicture.png");
    let seen = reports.lock().unwrap().clone();
    assert!(!seen.is_empty(), "the lookup must issue a REPORT");
    // The photo lookup must end on an href-only query: the row listing
    // that preceded it legitimately downloads address data, but re-listing
    // every card to find ONE photo would be the regression this guards.
    assert!(
        !seen.last().expect("a REPORT").contains("address-data"),
        "the targeted lookup must ask for hrefs only, never address-data: {:?}",
        seen
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        4,
        "the row listing (one href-only REPORT + one GET) plus the photo \
             lookup (one href-only REPORT + one GET); a full address-book \
             listing would transfer every vCard for each photo read"
    );

    // A handle whose contact is not in the address book is a clean miss.
    let missing = contact_photo_by_backend_id(
        &cfg,
        None,
        Some(&shared),
        "u",
        &pw,
        &format!("{:x}", store::message_id_from_jmap("/dav/card/u/nope.vcf")),
    )
    .await
    .expect("photo lookup");
    assert!(missing.is_none(), "an absent contact has no photo");
}

/// AUDIT.MD §28 / review: a Contacts row must NOT retain the contact's
/// base64 photo. `list_contacts_jmap` inlines every avatar (the ChangeKey
/// is `sha256(vCard)`), so keeping the payload in the row would hold tens
/// of MiB for a large address book; the photo is served from the
/// attachment path, which reads that one object by href.
#[test]
fn contact_table_row_retains_no_photo_payload() {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let vcard = format!(
        "BEGIN:VCARD\nVERSION:3.0\nUID:c1\nFN:Jane\nPHOTO;ENCODING=b;TYPE=PNG:{png_b64}\nEND:VCARD\n"
    );
    let row = contact_table_row(
        "jmap://contacts/c1",
        &vcard,
        crate::config::DEFAULT_MAX_ATTACHMENT_BYTES,
    );
    let src = row
        .source
        .as_ref()
        .expect("source")
        .downcast_ref::<crate::mapi::converters::ContactSource>()
        .expect("a contact row carries a ContactSource");
    assert!(
        src.has_photo,
        "the indicator must survive the strip, or the client never asks for the photo"
    );
    assert!(
        !src.vcard.contains(&png_b64[..32]),
        "the retained row must not carry the photo payload: {} bytes retained",
        src.vcard.len()
    );
    assert_eq!(src.href, "jmap://contacts/c1");
    assert_eq!(
        row.row_id,
        store::message_id_from_jmap("jmap://contacts/c1")
    );
}

/// A row the Contacts table published from CardDAV must still resolve its
/// photo when JMAP answers the full listing: the JMAP address book need not
/// contain that card, so a JMAP-first fallback would report "no photo" for
/// a contact whose vCard CardDAV can read.
#[tokio::test]
async fn contact_photo_falls_back_to_the_source_backend_when_jmap_answers() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }
    fn content_length(head: &str) -> usize {
        head.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0)
    }

    // CardDAV: REPORT unsupported (the targeted href listing is unusable),
    // PROPFIND lists the member and a GET serves its vCard.
    let propfind = concat!(
        r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">"#,
        r#"<D:response><D:href>/dav/card/u/a.vcf</D:href><D:propstat>"#,
        r#"<D:prop><D:getetag>"1"</D:getetag></D:prop>"#,
        r#"<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#,
        r#"</D:multistatus>"#
    );
    let vcard = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Jane Doe\r\nPHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==\r\nEND:VCARD\r\n";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(end) = find(&buf, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let total = end + 4 + content_length(&head);
                        if buf.len() < total {
                            break;
                        }
                        buf.drain(..total);
                        let resp = if head.starts_with("PROPFIND") {
                            format!(
                                "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}",
                                propfind.len(),
                                propfind
                            )
                        } else if head.contains("/dav/card/u/a.vcf") {
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/vcard\r\nContent-Length: {}\r\n\r\n{}",
                                vcard.len(),
                                vcard
                            )
                        } else {
                            // Every REPORT (targeted getetag-only and the
                            // multiget) is refused, so the targeted probe is
                            // unusable and the full listing must carry it.
                            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n"
                                .to_string()
                        };
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    // JMAP: healthy, advertises contacts, and lists ONE unrelated card.
    let api_hits = std::sync::Arc::new(AtomicUsize::new(0));
    let hits = api_hits.clone();
    let jmap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jmap_addr = jmap_listener.local_addr().unwrap();
    let base = format!("http://{jmap_addr}");
    let base_for_session = base.clone();
    let app = axum::Router::new()
            .route(
                "/session",
                axum::routing::get(move || {
                    let base = base_for_session.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:contacts": "a"},
                            "capabilities": {
                                "urn:ietf:params:jmap:core": {"maxObjectsInGet": 100, "maxObjectsInSet": 100},
                                "urn:ietf:params:jmap:contacts": {}
                            }
                        }))
                    }
                }),
            )
            .route(
                "/",
                axum::routing::post(move |body: String| {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let req: serde_json::Value =
                            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                        let mut responses = Vec::new();
                        for call in req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default()
                        {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            let result = match name {
                                "ContactCard/query" => serde_json::json!({
                                    "accountId": "a", "ids": ["other"], "position": 0, "total": 1
                                }),
                                "ContactCard/get" => serde_json::json!({
                                    "accountId": "a", "state": "s",
                                    "list": [{
                                        "id": "other", "uid": "other-uid",
                                        "name": {"@type": "Name", "full": "Other Person"}
                                    }]
                                }),
                                _ => serde_json::json!({}),
                            };
                            responses.push(serde_json::json!([name, result, id]));
                        }
                        axum::Json(serde_json::json!({
                            "methodResponses": responses,
                            "sessionState": "s"
                        }))
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(jmap_listener, app).await.unwrap();
    });

    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let shared = crate::carddav::CarddavClient::new(&Config {
        carddav_base: format!("http://{addr}/dav/card"),
        ..Config::default()
    })
    .unwrap();
    let cfg = Config {
        jmap_base: base,
        prefer_jmap_contacts: true,
        carddav_base: format!("http://{addr}/dav/card"),
        ..Config::default()
    };
    let pw = secrecy::SecretString::from("pw");
    let row_id = store::message_id_from_jmap("/dav/card/u/a.vcf");
    let found = contact_photo_by_backend_id(
        &cfg,
        Some(&jmap),
        Some(&shared),
        "u",
        &pw,
        &format!("{row_id:x}"),
    )
    .await
    .expect("photo lookup")
    .expect("the CardDAV-only contact photo is found even though JMAP answered");
    assert!(found.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(
        api_hits.load(Ordering::SeqCst) > 0,
        "the JMAP listing ran (and missed), which is what the fallback must survive"
    );
}

#[tokio::test]
async fn fetch_contact_rows_uses_the_shared_carddav_client() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }
    fn content_length(head: &str) -> usize {
        head.lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0)
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepts = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = accepts.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(end) = find(&buf, b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_string();
                        let total = end + 4 + content_length(&head);
                        if buf.len() < total {
                            break;
                        }
                        buf.drain(..total);
                        // 404 makes `list_contacts` fail fast; the test
                        // asserts on sockets, not rows.
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let stub_base = format!("http://{addr}/dav/card");
    let shared = crate::carddav::CarddavClient::new(&Config {
        carddav_base: stub_base.clone(),
        ..Config::default()
    })
    .unwrap();

    // `cfg` deliberately points somewhere unreachable: only the injected
    // client can reach the stub.
    let cfg = Config {
        carddav_base: "http://127.0.0.1:1/dav/card".to_string(),
        prefer_jmap_contacts: false,
        ..Config::default()
    };
    let pw = secrecy::SecretString::from("pw");
    for _ in 0..2 {
        let rows = try_fetch_contact_rows(&cfg, None, Some(&shared), "u", &pw, "contacts").await;
        assert!(rows.is_err(), "a 404 addressbook is a typed read failure");
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "the injected client must be used and its connection reused; a \
             per-call construction would never reach this stub at all"
    );

    // Control: with no injected client the function builds one from `cfg`,
    // one fresh connection per call — the pre-fix cost.
    let cfg = Config {
        carddav_base: stub_base,
        prefer_jmap_contacts: false,
        ..Config::default()
    };
    for _ in 0..2 {
        let _ = try_fetch_contact_rows(&cfg, None, None, "u", &pw, "contacts").await;
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        3,
        "each on-demand construction opens its own connection"
    );
}

// ---- RopSubmitMessage / RopTransportSend send correctness ---------------

/// Spawn a JMAP stub answering the MAPI send path. `mode` selects the
/// `EmailSubmission/set` outcome (and, for the reconcile modes, the
/// `EmailSubmission/query` answer). The counter counts submission POSTs so
/// a test can prove the gateway never resubmitted a message.
async fn spawn_mapi_send_stub(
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
        if mode == "reconcile_error" && body.contains("EmailSubmission/query") {
            // The backend cannot be asked whether the earlier attempt was
            // delivered: the gateway must refuse to resubmit.
            return Response::builder()
                .status(500)
                .body(Body::from("reconcile unavailable"))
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
                        "subject": "s",
                    }],
                }),
                "EmailSubmission/set" => {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    match mode {
                        "not_created" => json!({
                            "accountId": "a",
                            "notCreated": {"s0": {"type": "invalidProperties", "description": "bad"}},
                        }),
                        // First attempt unconfirmed, later attempts confirmed.
                        "empty_then_confirmed"
                        | "empty_then_confirmed_reconcile_hit"
                        | "empty_then_confirmed_reconcile_miss"
                        | "reconcile_error"
                            if n == 0 =>
                        {
                            json!({"accountId": "a", "created": {}})
                        }
                        _ => json!({"accountId": "a", "created": {"s0": {"id": "sub-1"}}}),
                    }
                }
                "EmailSubmission/query" => {
                    let ids = if mode.ends_with("reconcile_hit") {
                        json!(["sub-1"])
                    } else {
                        json!([])
                    };
                    let total = ids.as_array().map(Vec::len).unwrap_or(0);
                    json!({"accountId": "a", "ids": ids, "total": total})
                }
                "EmailSubmission/get" => {
                    let list = if mode.ends_with("reconcile_hit") {
                        json!([{"id": "sub-1", "emailId": "email-1"}])
                    } else {
                        json!([])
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

async fn mapi_send_state(
    base: String,
) -> (
    MapiState,
    uuid::Uuid,
    std::sync::Arc<crate::storage::Storage>,
) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base;
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory store"),
    );
    storage.init_schema().await.expect("schema");
    storage.init_schema().await.expect("schema init");
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    )
    .with_storage(storage.clone());
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            2,
            Handle::Message {
                backend_id: "email-1".into(),
                mailbox_id: "mb-drafts".into(),
                kind: FolderKind::Mail,
                is_new: false,
            },
        );
    });
    (state, sid, storage)
}

async fn submit_rop(state: &MapiState, sid: uuid::Uuid) -> RopErrorCode {
    // RopId(0x32) · LogonId(0) · InputHandleIndex(2) · SubmitFlags(0).
    let body: Vec<u8> = vec![0x32, 0, 2, 0];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    let payload = &body_out[4..];
    assert_eq!(payload[0], 0x32, "RopId echoed");
    assert_eq!(payload[1], 2, "InputHandleIndex echoed");
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    RopErrorCode::from_u32(rv)
}

async fn submit_with_window(
    state: &MapiState,
    sid: &uuid::Uuid,
    storage: &std::sync::Arc<crate::storage::Storage>,
    retry_after: i64,
) -> RopErrorCode {
    let snap = state.sessions.get(sid).expect("session");
    let pw = secrecy::SecretString::from("pw");
    let ctx = RopContext {
        session_id: sid,
        sessions: &state.sessions,
        snap: &snap,
        jmap: state.jmap.as_deref(),
        caldav: None,
        carddav: None,
        cfg: &state.cfg,
        username: "u@example.com",
        password: Some(&pw),
        logon_id: 0,
        budget: super::MAX_EXECUTE_RESPONSE_BYTES,
        subscription_manager: None,
        push_registry: &state.push_registry,
        storage: Some(storage),
    };
    submit_saved_draft(&ctx, 2, retry_after).await
}

#[tokio::test]
async fn submit_message_confirms_and_retry_is_idempotent() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("confirmed").await;
    let (state, sid, storage) = mapi_send_state(base).await;

    assert_eq!(submit_rop(&state, sid).await, RopErrorCode::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let key = mapi_send_ledger_key("email-1");
    let (status, _) = storage
        .get_email_submission_state("u@example.com", &key)
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(status, "submitted");

    // A lost response makes the client retry the same ROP. The ledger must
    // answer success without submitting the message a second time.
    assert_eq!(submit_rop(&state, sid).await, RopErrorCode::Success);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
}

#[tokio::test]
async fn submit_message_unconfirmed_is_retryable_without_resubmitting() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("empty_then_confirmed").await;
    let (state, sid, storage) = mapi_send_state(base).await;

    assert_eq!(submit_rop(&state, sid).await, RopErrorCode::NetworkError);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let key = mapi_send_ledger_key("email-1");
    let (status, _) = storage
        .get_email_submission_state("u@example.com", &key)
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(status, "pending", "an unknown outcome stays pending");

    // Inside the cool-down the retry must NOT resubmit: the earlier
    // attempt may have been delivered.
    assert_eq!(submit_rop(&state, sid).await, RopErrorCode::NetworkError);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
}

#[tokio::test]
async fn submit_message_reconciles_a_delivered_retry() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("empty_then_confirmed_reconcile_hit").await;
    let (state, sid, storage) = mapi_send_state(base).await;

    assert_eq!(
        submit_with_window(&state, &sid, &storage, 0).await,
        RopErrorCode::NetworkError
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // The cool-down has expired and the backend proves the earlier attempt
    // was delivered: answer success, do NOT submit again.
    assert_eq!(
        submit_with_window(&state, &sid, &storage, 0).await,
        RopErrorCode::Success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
    let key = mapi_send_ledger_key("email-1");
    let (status, _) = storage
        .get_email_submission_state("u@example.com", &key)
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(status, "submitted");
}

#[tokio::test]
async fn submit_message_resubmits_after_a_reconciled_non_delivery() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("empty_then_confirmed_reconcile_miss").await;
    let (state, sid, storage) = mapi_send_state(base).await;

    assert_eq!(
        submit_with_window(&state, &sid, &storage, 0).await,
        RopErrorCode::NetworkError
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // The backend proves the earlier attempt was NOT delivered, so the
    // retry may resubmit — and the second (confirmed) attempt succeeds.
    assert_eq!(
        submit_with_window(&state, &sid, &storage, 0).await,
        RopErrorCode::Success
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn submit_message_unreadable_reconcile_never_resubmits() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("reconcile_error").await;
    let (state, sid, storage) = mapi_send_state(base).await;

    assert_eq!(
        submit_with_window(&state, &sid, &storage, 0).await,
        RopErrorCode::NetworkError
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // The cool-down has expired, but the backend cannot be asked whether
    // the first attempt was delivered. Never resubmit blindly.
    assert_eq!(
        submit_with_window(&state, &sid, &storage, 0).await,
        RopErrorCode::NetworkError
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no blind resubmission");
}

#[tokio::test]
async fn submit_message_definite_rejection_is_not_success() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("not_created").await;
    let (state, sid, storage) = mapi_send_state(base).await;

    assert_eq!(submit_rop(&state, sid).await, RopErrorCode::DiskError);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let key = mapi_send_ledger_key("email-1");
    let (status, _) = storage
        .get_email_submission_state("u@example.com", &key)
        .await
        .unwrap()
        .expect("ledger row");
    assert_eq!(status, "rejected");

    // A definite rejection is safe to retry, so the next attempt submits
    // again (and is rejected again — never a false success).
    assert_eq!(submit_rop(&state, sid).await, RopErrorCode::DiskError);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Drive one `RopTransportSend` (0x4A) and return its response payload.
async fn transport_send_rop(state: &MapiState, sid: uuid::Uuid) -> Vec<u8> {
    // RopId(0x4A) · LogonId(0) · InputHandleIndex(2).
    let body: Vec<u8> = vec![0x4A, 0, 2];
    let req = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    };
    let resp = handle(req, state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _h, _ct, body_out) = resp.render();
    body_out[4..].to_vec()
}

#[tokio::test]
async fn transport_send_success_shape_and_retry_is_idempotent() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("confirmed").await;
    let (state, sid, _storage) = mapi_send_state(base).await;

    // MS-OXCROPS §2.2.7.6.2: RopId · InputHandleIndex · ReturnValue ·
    // NoPropertiesReturned(1) · PropertyValueCount(2).
    let expected = vec![0x4A, 2, 0, 0, 0, 0, 1, 0, 0];
    assert_eq!(transport_send_rop(&state, sid).await, expected);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // A lost response makes the client repeat the ROP; the ledger answers
    // success without a second submission.
    assert_eq!(transport_send_rop(&state, sid).await, expected);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
}

/// AGENTS.md "Never crash": every ROP id must survive a junk body without
/// a panic. Unknown/truncated/invalid input yields a typed ROP-level
/// error, never an unwind. This is the junk-params guard for the whole
/// Execute dispatcher, including `RopSubmitMessage`/`RopTransportSend`.
#[tokio::test]
async fn every_rop_id_survives_junk_params() {
    let (base, _calls) = spawn_mapi_send_stub("confirmed").await;
    let (state, sid, _storage) = mapi_send_state(base).await;
    let client_info = format!("{{{}}}:0", sid.as_hyphenated());

    let junk_bodies: Vec<Vec<u8>> = vec![
        Vec::new(),
        vec![0x00],
        vec![0x00, 0x00],
        vec![0x00, 0x00, 0x00],
        vec![0x02, 0xFF, 0xFF],
        vec![0xFF; 64],
        (0u8..=255).collect(),
    ];

    for rop in 0u8..=255 {
        for tail in &junk_bodies {
            let mut body = Vec::with_capacity(1 + tail.len());
            body.push(rop);
            body.extend_from_slice(tail);
            let req = MapiRequest {
                kind: RpcKind::Mailbox(MapiRequestType::Execute),
                request_id: "{G}:1".into(),
                client_application: None,
                client_info: Some(client_info.clone()),
                username: None,
                password: Some("pw".into()),
                cookies: Vec::new(),
                body: body.into(),
            };
            let resp = handle(req, &state).await;
            assert_eq!(
                resp.code,
                ResponseCode::Success,
                "ROP {rop:#04x} with junk {tail:?} must not fail the transport"
            );
        }
    }
}

#[tokio::test]
async fn transport_send_failure_uses_failure_shape() {
    use std::sync::atomic::Ordering;
    let (base, calls) = spawn_mapi_send_stub("not_created").await;
    let (state, sid, _storage) = mapi_send_state(base).await;

    // MS-OXCROPS §2.2.7.6.3: a failure response has no property fields.
    let payload = transport_send_rop(&state, sid).await;
    assert_eq!(payload.len(), 6, "failure shape is 6 bytes");
    assert_eq!(payload[0], 0x4A);
    assert_eq!(payload[1], 2);
    let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
    assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::DiskError);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// ---- FastTransfer destination upload: fail before acknowledging ----------

/// Drive one `RopFastTransferDestinationPutBuffer` against a destination
/// handle and return `(return_value, transfer_status)`.
async fn put_buffer(
    state: &MapiState,
    sid: &uuid::Uuid,
    handle: u8,
    data: &[u8],
) -> (RopErrorCode, u8) {
    let out = put_buffer_out(
        state,
        sid,
        handle,
        data,
        RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER,
    )
    .await;
    let rv = u32::from_le_bytes([
        *out.get(2).unwrap_or(&0),
        *out.get(3).unwrap_or(&0),
        *out.get(4).unwrap_or(&0),
        *out.get(5).unwrap_or(&0),
    ]);
    (RopErrorCode::from_u32(rv), *out.get(6).unwrap_or(&0))
}

/// Drive one PutBuffer-family ROP and return the whole response buffer.
async fn put_buffer_out(
    state: &MapiState,
    sid: &uuid::Uuid,
    handle: u8,
    data: &[u8],
    rop_id: RopId,
) -> Vec<u8> {
    // RopId · LogonId · InputHandleIndex · DataSize(2 LE) · Data.
    let mut body = vec![rop_id.to_u8(), 0, handle];
    body.extend_from_slice(&u16::try_from(data.len()).expect("fits").to_le_bytes());
    body.extend_from_slice(data);
    let mut cur = Buf::new(&body);
    cur.take_u8().ok(); // consume RopId
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    execute_one_rop(
        rop_id,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch ok");
    out
}

#[tokio::test]
async fn put_buffer_fails_closed_and_keeps_the_stream_staged_for_retry() {
    let state = MapiState::new(
        Config::default(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            1,
            Handle::FastTransferDestination {
                buffer: Vec::new(),
                source_operation: 0,
                parent_backend_id: "inbox".into(),
                kind: FolderKind::Mail,
                state: crate::mapi::session::FxDestinationState::Staging,
                is_synchronization: false,
                sync: Default::default(),
            },
        );
    });

    // A message start with no EndMessage: the tokenizer rejects it, and with
    // no JMAP backend the apply fails. The ROP must answer DiskError, not
    // Success, and must keep the stream staged for an identical retry.
    let malformed = crate::mapi::fxics::Marker::IncrSyncMessage
        .value()
        .to_le_bytes();
    let (rv, _) = put_buffer(&state, &sid, 1, &malformed).await;
    assert_eq!(rv, RopErrorCode::Success, "staging a chunk succeeds");
    let (rv, transfer_status) = put_buffer(&state, &sid, 1, &[]).await;
    assert_eq!(rv, RopErrorCode::DiskError, "an unapplied upload fails");
    // §2.2.3.1.2.2.2: TransferStatus 0 = Error. The field is present on every
    // response, so a client can always read the full progress tail.
    assert_eq!(transfer_status, 0);
    state.sessions.with_session_mut(&sid, |s| {
        let Some(Handle::FastTransferDestination { buffer, state, .. }) = s.handle_mut(1) else {
            panic!("destination handle");
        };
        assert_eq!(
            *state,
            crate::mapi::session::FxDestinationState::RetryPending
        );
        assert_eq!(buffer, &malformed.to_vec(), "stream retained verbatim");
    });

    // A bare finaliser replays the SAME stream (still no backend -> fails).
    let (rv, _) = put_buffer(&state, &sid, 1, &[]).await;
    assert_eq!(rv, RopErrorCode::DiskError);

    // A non-empty chunk means the client restarted: the stale stream is
    // dropped, so an empty well-formed stream now applies cleanly.
    let incr_sync_end = crate::mapi::fxics::Marker::IncrSyncEnd
        .value()
        .to_le_bytes();
    let (rv, _) = put_buffer(&state, &sid, 1, &incr_sync_end).await;
    assert_eq!(rv, RopErrorCode::Success);
    let (rv, _) = put_buffer(&state, &sid, 1, &[]).await;
    assert_eq!(rv, RopErrorCode::Success);
    state.sessions.with_session_mut(&sid, |s| {
        let Some(Handle::FastTransferDestination { state, .. }) = s.handle_mut(1) else {
            panic!("destination handle");
        };
        assert_eq!(*state, crate::mapi::session::FxDestinationState::Applied);
    });
    // A duplicate finaliser after success is a no-op, never a re-apply.
    let (rv, _) = put_buffer(&state, &sid, 1, &[]).await;
    assert_eq!(rv, RopErrorCode::Success);
}

#[tokio::test]
async fn synchronization_configure_consumes_its_whole_body_and_leaves_the_chain_aligned() {
    // §2.2.13.1.1 body: SyncType(1) + SendOptions(1) + SyncFlags(2) +
    // RestrictionDataSize(2) + RestrictionData + ExtraFlags(4) +
    // PropertyTagCount(2) + PropertyTags(4 each). The old decoder read the
    // `RopFastTransferSourceCopy*` grammar and left the restriction packet in
    // the buffer, so the NEXT ROP in the chain decoded from a wrong offset.
    let state = MapiState::new(
        Config::default(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = folder_session(&state);

    let mut body = Vec::new();
    body.extend_from_slice(&[0x70, 0, 1, 2]); // RopId, LogonId, In, Out
    body.extend_from_slice(&[0x02, 0x01]); // SynchronizationType, SendOptions
    body.extend_from_slice(&0x0003u16.to_le_bytes()); // SynchronizationFlags
    body.extend_from_slice(&4u16.to_le_bytes()); // RestrictionDataSize
    body.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]); // RestrictionData
    body.extend_from_slice(&0u32.to_le_bytes()); // SynchronizationExtraFlags
    body.extend_from_slice(&1u16.to_le_bytes()); // PropertyTagCount
    body.extend_from_slice(&0x0037_0003u32.to_le_bytes()); // PropertyTag
    // A trailing finaliser PutBuffer on the handle the configure installed.
    let tail = [0x54u8, 0, 2, 0, 0];
    body.extend_from_slice(&tail);

    let mut cur = Buf::new(&body);
    cur.take_u8().ok(); // RopId
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    execute_one_rop(
        RopId::ROP_SYNCHRONIZATION_CONFIGURE,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch ok");
    assert_eq!(
        cur.remaining(),
        tail.len(),
        "the configure body is consumed exactly, leaving the next ROP aligned"
    );
    assert_eq!(out[0], 0x70);
    assert_eq!(response_value(&out), RopErrorCode::Success);

    // The installed destination starts EMPTY: a seeded buffer would prepend
    // bytes the FXICS parser has to reject.
    state.sessions.with_session_mut(&sid, |s| {
        let Some(Handle::FastTransferDestination { buffer, state, .. }) = s.handle_mut(2) else {
            panic!("destination handle");
        };
        assert!(buffer.is_empty(), "no inline sync state exists in §3.3");
        assert_eq!(*state, crate::mapi::session::FxDestinationState::Staging);
    });

    // The aligned finaliser applies an empty stream cleanly.
    let (rv, _) = put_buffer(&state, &sid, 2, &[]).await;
    assert_eq!(rv, RopErrorCode::Success);
}

#[tokio::test]
async fn synchronization_imports_consume_their_bodies_and_keep_the_chain_aligned() {
    // §2.2.13.2–§2.2.13.6. Each import answers NoSupport, but its body MUST be
    // consumed exactly: the old code called `take_remaining()`, which silently
    // dropped every ROP that followed in the same Execute chain (and the
    // mutations those ROPs carried).
    let state = MapiState::new(
        Config::default(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = folder_session(&state);

    // One TaggedPropertyValue: PR_IMPORTANCE (0x0017) PtypInteger32 = 2.
    let mut prop_value = Vec::new();
    prop_value.extend_from_slice(&0x0017_0003u32.to_le_bytes());
    prop_value.extend_from_slice(&2i32.to_le_bytes());

    let mut message_change = vec![7u8, 0x01]; // OutputHandleIndex, ImportFlag
    message_change.extend_from_slice(&1u16.to_le_bytes());
    message_change.extend_from_slice(&prop_value);

    let mut read_states = Vec::new();
    read_states.extend_from_slice(&4u16.to_le_bytes());
    read_states.extend_from_slice(&[0xAA; 4]);

    let mut hierarchy = Vec::new();
    hierarchy.extend_from_slice(&1u16.to_le_bytes());
    hierarchy.extend_from_slice(&prop_value);
    hierarchy.extend_from_slice(&1u16.to_le_bytes());
    hierarchy.extend_from_slice(&prop_value);

    let mut deletes = vec![0x01u8]; // ImportDeleteFlags
    deletes.extend_from_slice(&1u16.to_le_bytes());
    deletes.extend_from_slice(&prop_value);

    let mut message_move = Vec::new();
    for size in [2u16, 1, 0, 1, 2] {
        message_move.extend_from_slice(&size.to_le_bytes());
        message_move.extend(std::iter::repeat_n(0x5Au8, usize::from(size)));
    }

    let cases: Vec<(RopId, Vec<u8>, u8)> = vec![
        (
            RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_CHANGE,
            message_change,
            7,
        ),
        (
            RopId::ROP_SYNCHRONIZATION_IMPORT_READ_STATE_CHANGES,
            read_states,
            1,
        ),
        (
            RopId::ROP_SYNCHRONIZATION_IMPORT_HIERARCHY_CHANGE,
            hierarchy,
            1,
        ),
        (RopId::ROP_SYNCHRONIZATION_IMPORT_DELETES, deletes, 1),
        (
            RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_MOVE,
            message_move,
            1,
        ),
    ];

    for (rop, body, echo) in cases {
        let tail = [0x54u8, 0, 1, 0, 0];
        let mut buf = vec![rop.to_u8(), 0, 1]; // RopId, LogonId, InputHandle
        buf.extend_from_slice(&body);
        buf.extend_from_slice(&tail);
        let mut cur = Buf::new(&buf);
        cur.take_u8().ok(); // RopId
        let mut out = Vec::new();
        let snap = state.sessions.get(&sid).expect("session");
        execute_one_rop(
            rop,
            &mut cur,
            &mut out,
            &RopContext {
                session_id: &sid,
                sessions: &state.sessions,
                snap: &snap,
                jmap: None,
                caldav: None,
                carddav: None,
                cfg: &Config::default(),
                username: "u@example.com",
                password: None,
                logon_id: 0,
                budget: super::MAX_EXECUTE_RESPONSE_BYTES,
                subscription_manager: None,
                push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
                storage: None,
            },
        )
        .await
        .expect("dispatch ok");
        assert_eq!(
            cur.remaining(),
            tail.len(),
            "{rop:?} must consume exactly its body"
        );
        assert_eq!(out[0], rop.to_u8());
        assert_eq!(out[1], echo, "{rop:?} echoes the documented handle");
        assert_eq!(response_value(&out), RopErrorCode::NoSupport);
    }
}

/// Create a session with a Folder handle at index 1 and return its id.
fn folder_session(state: &MapiState) -> uuid::Uuid {
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            1,
            Handle::Folder {
                backend_id: "inbox".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    sid
}

/// Drive one `RopFastTransferDestinationConfigure` (0x53).
async fn configure(state: &MapiState, sid: &uuid::Uuid, source_operation: u8) -> Vec<u8> {
    // RopId · LogonId · InputHandleIndex · OutputHandleIndex · SourceOperation ·
    // CopyFlags.
    let body = vec![
        RopId::ROP_FAST_TRANSFER_DESTINATION_CONFIGURE.to_u8(),
        0,
        1,
        2,
        source_operation,
        0,
    ];
    let mut cur = Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    execute_one_rop(
        RopId::ROP_FAST_TRANSFER_DESTINATION_CONFIGURE,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch ok");
    out
}

fn response_value(out: &[u8]) -> RopErrorCode {
    let rv = u32::from_le_bytes([
        *out.get(2).unwrap_or(&0),
        *out.get(3).unwrap_or(&0),
        *out.get(4).unwrap_or(&0),
        *out.get(5).unwrap_or(&0),
    ]);
    RopErrorCode::from_u32(rv)
}

#[tokio::test]
async fn configure_rejects_undefined_and_copy_folder_source_operations() {
    let state = MapiState::new(
        Config::default(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = folder_session(&state);

    // §3.2.5.8.2.1: an undefined SourceOperation stops the ROP.
    for op in [0x00u8, 0x05, 0xFF] {
        let out = configure(&state, &sid, op).await;
        assert_eq!(
            response_value(&out),
            RopErrorCode::InvalidParameter,
            "{op:#04x}"
        );
        assert_eq!(out[0], 0x53);
        assert_eq!(out[1], 2, "OutputHandleIndex is echoed");
        assert_eq!(out.len(), 6, "RopId · OutputHandleIndex · ReturnValue");
    }

    // CopyFolder (0x04) would create a folder: refused before streaming.
    let out = configure(&state, &sid, 0x04).await;
    assert_eq!(response_value(&out), RopErrorCode::InvalidParameter);

    // CopyMessages (0x03) installs the destination handle.
    let out = configure(&state, &sid, 0x03).await;
    assert_eq!(response_value(&out), RopErrorCode::Success);
    state.sessions.with_session_mut(&sid, |s| {
        let Some(Handle::FastTransferDestination {
            source_operation, ..
        }) = s.handle_mut(2)
        else {
            panic!("destination handle installed");
        };
        assert_eq!(*source_operation, 0x03);
    });
}

#[tokio::test]
async fn put_buffer_response_carries_the_full_progress_tail() {
    let state = MapiState::new(
        Config::default(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            1,
            Handle::FastTransferDestination {
                buffer: Vec::new(),
                source_operation: 0x03,
                parent_backend_id: "inbox".into(),
                kind: FolderKind::Mail,
                state: crate::mapi::session::FxDestinationState::Staging,
                is_synchronization: false,
                sync: Default::default(),
            },
        );
    });

    // A staged (non-final) chunk: Partial, BufferUsedSize = chunk length.
    let chunk = crate::mapi::fxics::Marker::StartMessage
        .value()
        .to_le_bytes();
    let out = put_buffer_out(
        &state,
        &sid,
        1,
        &chunk,
        RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER,
    )
    .await;
    assert_eq!(out.len(), 15, "RopId·In·ReturnValue·5 progress fields");
    assert_eq!(response_value(&out), RopErrorCode::Success);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 1, "Partial");
    assert_eq!(u16::from_le_bytes([out[8], out[9]]), 0, "InProgressCount");
    assert_eq!(u16::from_le_bytes([out[10], out[11]]), 0, "TotalStepCount");
    assert_eq!(out[12], 0, "Reserved MUST be 0");
    assert_eq!(
        u16::from_le_bytes([out[13], out[14]]),
        chunk.len() as u16,
        "BufferUsedSize"
    );

    // The finaliser fails closed (no JMAP backend): the progress tail is
    // STILL present, with TransferStatus 0 = Error.
    let out = put_buffer_out(
        &state,
        &sid,
        1,
        &[],
        RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER,
    )
    .await;
    assert_eq!(out.len(), 15);
    assert_eq!(response_value(&out), RopErrorCode::DiskError);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 0, "Error");
    assert_eq!(out[12], 0);
}

#[tokio::test]
async fn put_buffer_extended_is_dispatched_like_the_classic_rop() {
    let state = MapiState::new(
        Config::default(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            1,
            Handle::FastTransferDestination {
                buffer: Vec::new(),
                source_operation: 0x03,
                parent_backend_id: "inbox".into(),
                kind: FolderKind::Mail,
                state: crate::mapi::session::FxDestinationState::Staging,
                is_synchronization: false,
                sync: Default::default(),
            },
        );
    });
    let chunk = crate::mapi::fxics::Marker::StartMessage
        .value()
        .to_le_bytes();
    let out = put_buffer_out(
        &state,
        &sid,
        1,
        &chunk,
        RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER_EXTENDED,
    )
    .await;
    assert_eq!(out[0], 0x9D, "the response echoes the Extended RopId");
    assert_eq!(response_value(&out), RopErrorCode::Success);
    // §2.2.12.3.2: 4-byte InProgressCount/TotalStepCount.
    assert_eq!(out.len(), 19);
    assert_eq!(out[16], 0, "Reserved MUST be 0");
    state.sessions.with_session_mut(&sid, |s| {
        let Some(Handle::FastTransferDestination { buffer, .. }) = s.handle_mut(1) else {
            panic!("destination handle");
        };
        assert_eq!(buffer, &chunk.to_vec(), "the chunk was staged");
    });
}

#[tokio::test]
async fn import_hierarchy_change_echoes_the_input_handle_index() {
    let state = MapiState::new(
        Config::default(),
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = folder_session(&state);
    // 0x73 · LogonId · InputHandleIndex · HierarchyValueCount(2) ·
    // PropertyValueCount(2). §2.2.13.4.1 has NO OutputHandleIndex.
    let body = vec![0x73u8, 0, 1, 0, 0, 0, 0];
    let mut cur = Buf::new(&body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(&sid).expect("session");
    execute_one_rop(
        RopId::ROP_SYNCHRONIZATION_IMPORT_HIERARCHY_CHANGE,
        &mut cur,
        &mut out,
        &RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch ok");
    assert_eq!(out[0], 0x73);
    assert_eq!(out[1], 1, "§2.2.13.4.2 echoes InputHandleIndex");
    assert_eq!(response_value(&out), RopErrorCode::NoSupport);
    assert_eq!(out.len(), 6);
}

// ---- ROADMAP P0 item 6: contents/hierarchy tables fail closed and page ----

#[derive(Clone)]
enum ContentsMutation {
    InsertFront(String),
    Remove(String),
}

#[derive(Default)]
struct ContentsStubState {
    ids: Vec<String>,
    fail_calls: std::collections::HashSet<u64>,
    mutations: std::collections::BTreeMap<u64, ContentsMutation>,
    calls: u64,
    max_objects_in_get: u64,
    queries: Vec<(u64, Option<String>)>,
    /// Deliberately report `total: 0` with a non-empty page (an inconsistent
    /// server response the gateway must refuse rather than truncate to).
    zero_total: bool,
}

#[derive(Clone)]
struct ContentsStub {
    state: std::sync::Arc<std::sync::Mutex<ContentsStubState>>,
}

#[derive(Clone)]
struct ContentsStubCtl {
    base: String,
    stub: ContentsStub,
}

async fn contents_stub_session(
    axum::Extension(ctl): axum::Extension<ContentsStubCtl>,
) -> axum::Json<serde_json::Value> {
    let max = ctl
        .stub
        .state
        .lock()
        .map(|s| s.max_objects_in_get)
        .unwrap_or(500);
    axum::Json(serde_json::json!({
        "apiUrl": ctl.base,
        "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
        "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
        "eventSourceUrl": format!("{}/eventsource", ctl.base),
        "state": "s",
        "username": "u",
        "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
        "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
        "capabilities": {"urn:ietf:params:jmap:core": {
            "maxObjectsInGet": max,
            "maxSizeRequest": 100_000_000u64,
            "maxConcurrentRequests": 8u64,
            "maxMethodCalls": 16u64
        }}
    }))
}

fn contents_error_response() -> axum::response::Response {
    axum::response::Response::builder()
        .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
        .body(axum::body::Body::from("stub failure"))
        .unwrap_or_else(|_| axum::response::Response::new(axum::body::Body::empty()))
}

fn contents_json_response(resp: &serde_json::Value) -> axum::response::Response {
    axum::response::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(resp).unwrap_or_default(),
        ))
        .unwrap_or_else(|_| contents_error_response())
}

async fn contents_stub_api(
    axum::Extension(ctl): axum::Extension<ContentsStubCtl>,
    body: String,
) -> axum::response::Response {
    use serde_json::json;
    let req: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    let Some(call) = req
        .get("methodCalls")
        .and_then(|v| v.as_array())
        .and_then(|a| {
            a.iter()
                .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/query"))
        })
    else {
        return contents_error_response();
    };
    let args = call.get(1).cloned().unwrap_or(serde_json::Value::Null);
    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(256);
    let anchor = args
        .get("anchor")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let anchor_offset = args
        .get("anchorOffset")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let mut guard = match ctl.stub.state.lock() {
        Ok(g) => g,
        Err(_) => return contents_error_response(),
    };
    guard.calls += 1;
    let call_no = guard.calls;
    if guard.fail_calls.contains(&call_no) {
        return contents_error_response();
    }
    if let Some(m) = guard.mutations.remove(&call_no) {
        match m {
            ContentsMutation::InsertFront(id) => guard.ids.insert(0, id),
            ContentsMutation::Remove(id) => guard.ids.retain(|x| x != &id),
        }
    }
    guard.queries.push((position, anchor.clone()));
    let start = match anchor.as_deref() {
        Some(a) => match guard.ids.iter().position(|id| id == a) {
            Some(i) => {
                let shifted = i as i64 + anchor_offset;
                u64::try_from(shifted.max(0)).unwrap_or(0)
            }
            None => {
                // RFC 8620 §5.5: an unknown anchor is `anchorNotFound` on
                // both the query and the back-referenced get.
                let resp = json!({"methodResponses": [
                    ["error", {"type": "anchorNotFound"}, "q0"],
                    ["error", {"type": "anchorNotFound"}, "g0"]
                ], "sessionState": "s"});
                drop(guard);
                return contents_json_response(&resp);
            }
        },
        None => position,
    };
    let total = if guard.zero_total {
        0
    } else {
        guard.ids.len() as u64
    };
    let start = usize::try_from(start)
        .unwrap_or(usize::MAX)
        .min(guard.ids.len());
    let end = start
        .saturating_add(usize::try_from(limit).unwrap_or(usize::MAX))
        .min(guard.ids.len());
    let page: Vec<String> = guard.ids[start..end].to_vec();
    drop(guard);

    let list: Vec<serde_json::Value> = page
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "subject": format!("subject-{id}"),
                "receivedAt": "2026-01-01T00:00:00Z",
                "size": 1
            })
        })
        .collect();
    let resp = json!({"methodResponses": [
        ["Email/query", {
            "accountId": "a",
            "queryState": "qs",
            "canCalculateChanges": false,
            "position": start,
            "ids": page,
            "total": total
        }, "q0"],
        ["Email/get", {
            "accountId": "a",
            "state": "es",
            "list": list,
            "notFound": []
        }, "g0"]
    ], "sessionState": "s"});
    contents_json_response(&resp)
}

async fn spawn_contents_stub(
    ids: Vec<String>,
    fail_calls: &[u64],
    mutations: Vec<(u64, ContentsMutation)>,
    max_objects_in_get: u64,
) -> (String, ContentsStub) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let stub = ContentsStub {
        state: std::sync::Arc::new(std::sync::Mutex::new(ContentsStubState {
            ids,
            fail_calls: fail_calls.iter().copied().collect(),
            mutations: mutations.into_iter().collect(),
            calls: 0,
            max_objects_in_get,
            queries: Vec::new(),
            zero_total: false,
        })),
    };
    let ctl = ContentsStubCtl {
        base: base.clone(),
        stub: stub.clone(),
    };
    let app = axum::Router::new()
        .route("/session", axum::routing::get(contents_stub_session))
        .route("/", axum::routing::post(contents_stub_api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, stub)
}

fn table_test_state(base: &str, page_size: usize, max_rows: usize) -> (MapiState, uuid::Uuid) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.to_string();
    cfg.email_enabled = true;
    cfg.mapi_contents_page_size = page_size;
    cfg.mapi_max_contents_rows = max_rows;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: "mbx".into(),
                kind: FolderKind::Mail,
            },
        );
        s.set_handle(
            0,
            crate::mapi::session::Handle::Folder {
                backend_id: "ROOT".into(),
                kind: FolderKind::Root,
            },
        );
    });
    (state, sid)
}

async fn dispatch_with_backend(
    state: &MapiState,
    sid: &uuid::Uuid,
    jmap: Option<&crate::jmap::JmapClient>,
    password: Option<&secrecy::SecretString>,
    body: &[u8],
) -> Vec<u8> {
    dispatch_with_backend_consumed(state, sid, jmap, password, body)
        .await
        .0
}

/// Like [`dispatch_with_backend`] but also returns the number of request bytes
/// the ROP consumed, so a test can prove the handler did not read into the
/// following ROP in a chained Execute.
async fn dispatch_with_backend_consumed(
    state: &MapiState,
    sid: &uuid::Uuid,
    jmap: Option<&crate::jmap::JmapClient>,
    password: Option<&secrecy::SecretString>,
    body: &[u8],
) -> (Vec<u8>, usize) {
    let mut cur = Buf::new(body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    execute_one_rop(
        RopId::from_u8(body[0]),
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap,
            caldav: None,
            carddav: None,
            cfg: &state.cfg,
            username: "u@example.com",
            password,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch ok");
    (out, cur.position())
}

/// Dispatch one ROP with an injected CalDAV client (and no JMAP client), so a
/// test can exercise the actual REPORT path rather than a missing client.
async fn dispatch_with_caldav_backend(
    state: &MapiState,
    sid: &uuid::Uuid,
    caldav: Option<&crate::caldav::CaldavClient>,
    password: Option<&secrecy::SecretString>,
    body: &[u8],
) -> Vec<u8> {
    let mut cur = Buf::new(body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    execute_one_rop(
        RopId::from_u8(body[0]),
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav,
            carddav: None,
            cfg: &state.cfg,
            username: "u@example.com",
            password,
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch ok");
    out
}

fn rop_rv(out: &[u8]) -> RopErrorCode {
    RopErrorCode::from_u32(u32::from_le_bytes([
        out.get(2).copied().unwrap_or(0),
        out.get(3).copied().unwrap_or(0),
        out.get(4).copied().unwrap_or(0),
        out.get(5).copied().unwrap_or(0),
    ]))
}

async fn open_contents(
    state: &MapiState,
    sid: &uuid::Uuid,
    jmap: &crate::jmap::JmapClient,
    pw: &secrecy::SecretString,
) -> Vec<u8> {
    dispatch_with_backend(state, sid, Some(jmap), Some(pw), &[0x05, 0, 3, 5, 0]).await
}

async fn set_mid_column(
    state: &MapiState,
    sid: &uuid::Uuid,
    jmap: &crate::jmap::JmapClient,
    pw: &secrecy::SecretString,
) {
    let mut body = vec![0x12u8, 0, 5, 0, 1, 0];
    body.extend_from_slice(
        &crate::mapi::data::PropertyType::PTYP_INTEGER64
            .to_u16()
            .to_le_bytes(),
    );
    body.extend_from_slice(&crate::mapi::store::PR_MID.to_le_bytes());
    let out = dispatch_with_backend(state, sid, Some(jmap), Some(pw), &body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success, "SetColumns");
}

async fn query_mids(
    state: &MapiState,
    sid: &uuid::Uuid,
    jmap: &crate::jmap::JmapClient,
    pw: &secrecy::SecretString,
    row_count: u16,
) -> (RopErrorCode, u16, Vec<i64>) {
    let mut body = vec![0x15u8, 0, 5, 0, 0];
    body.extend_from_slice(&row_count.to_le_bytes());
    let out = dispatch_with_backend(state, sid, Some(jmap), Some(pw), &body).await;
    let rv = rop_rv(&out);
    let served = u16::from_le_bytes([
        out.get(7).copied().unwrap_or(0),
        out.get(8).copied().unwrap_or(0),
    ]);
    let mut mids = Vec::new();
    let mut pos = 9usize;
    for _ in 0..served {
        let Some(chunk) = out.get(pos..pos.saturating_add(9)) else {
            break;
        };
        if let Ok(bytes) = <[u8; 8]>::try_from(&chunk[1..9]) {
            mids.push(i64::from_le_bytes(bytes));
        }
        pos = pos.saturating_add(9);
    }
    (rv, served, mids)
}

#[tokio::test]
async fn contents_table_open_failure_is_disk_error_not_empty_snapshot() {
    let (base, _stub) = spawn_contents_stub(vec!["m1".into()], &[1], Vec::new(), 500).await;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let out = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(out.len(), 6, "failure is the 6-byte ROP error envelope");
    assert_eq!(rop_rv(&out), RopErrorCode::DiskError);
}

#[tokio::test]
async fn contents_table_page_n_failure_is_disk_error_and_resumes() {
    let ids: Vec<String> = (0..6).map(|i| format!("m{i}")).collect();
    // Call 1 is the open (page 0..2); the first QueryRows is served from that
    // window. Call 2 is the second page (2..4), call 3 the third page (4..6)
    // which fails, and call 4 the retry.
    let (base, stub) = spawn_contents_stub(ids, &[3], Vec::new(), 500).await;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");

    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);
    let total = u32::from_le_bytes([open[6], open[7], open[8], open[9]]);
    assert_eq!(total, 6, "the authoritative total is exposed on open");

    set_mid_column(&state, &sid, &jmap, &pw).await;
    let (rv, served, mids) = query_mids(&state, &sid, &jmap, &pw, 2).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(served, 2);
    assert_eq!(
        mids,
        vec![
            crate::mapi::store::message_id_from_jmap("m0") as i64,
            crate::mapi::store::message_id_from_jmap("m1") as i64
        ]
    );

    // The next page is fetched and served.
    let (rv, served, mids) = query_mids(&state, &sid, &jmap, &pw, 2).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(served, 2);
    assert_eq!(
        mids,
        vec![
            crate::mapi::store::message_id_from_jmap("m2") as i64,
            crate::mapi::store::message_id_from_jmap("m3") as i64
        ]
    );

    // Page N fails: the 6-byte ROP error envelope with a typed DiskError and
    // no partial row payload.
    let mut body = vec![0x15u8, 0, 5, 0, 0];
    body.extend_from_slice(&2u16.to_le_bytes());
    let out = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(
        out.len(),
        6,
        "a failed QueryRows is the 6-byte error envelope, not a success body"
    );
    assert_eq!(rop_rv(&out), RopErrorCode::DiskError);

    // The cursor did not advance, so the retry resumes at the same page and
    // completes the folder.
    let (rv, served, mids) = query_mids(&state, &sid, &jmap, &pw, 2).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(served, 2);
    assert_eq!(
        mids,
        vec![
            crate::mapi::store::message_id_from_jmap("m4") as i64,
            crate::mapi::store::message_id_from_jmap("m5") as i64
        ]
    );
    let (rv, served, _) = query_mids(&state, &sid, &jmap, &pw, 2).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(served, 0, "the walk terminates at the authoritative total");
    assert_eq!(stub.state.lock().unwrap().calls, 4);
}

#[tokio::test]
async fn hierarchy_table_query_failure_is_disk_error_not_empty() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let b = base.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            axum::routing::get(move || {
                let b = b.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "apiUrl": b,
                        "downloadUrl": "D",
                        "uploadUrl": "U",
                        "eventSourceUrl": "E",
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
            axum::routing::post(|| async {
                (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom")
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let out =
        dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &[0x04, 0, 0, 5, 0]).await;
    assert_eq!(out.len(), 6);
    assert_eq!(rop_rv(&out), RopErrorCode::DiskError);
}

#[tokio::test]
async fn calendar_contents_outage_is_disk_error_not_empty() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = "http://127.0.0.1:1".into();
    // A configured CalDAV backend that cannot be reached is an OUTAGE, not an
    // empty calendar (ROADMAP P0 item 6).
    cfg.caldav_base = "http://127.0.0.1:1/dav/cal".into();
    cfg.email_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: "CAL".into(),
                kind: FolderKind::Calendar,
            },
        );
    });
    let pw = secrecy::SecretString::from("pw");
    let out = dispatch_with_backend(&state, &sid, None, Some(&pw), &[0x05, 0, 3, 5, 0]).await;
    assert_eq!(out.len(), 6);
    assert_eq!(rop_rv(&out), RopErrorCode::DiskError);
}

/// A never-saved message has no attachments, and that is an EMPTY table
/// ([MS-OXCROPS] §2.2.4.11.2), not `NoSupport`: Outlook opens the attachment
/// table of a fresh compose and treats a typed error as a broken store.
#[tokio::test]
async fn attachment_table_of_an_unsaved_message_is_empty_not_no_support() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            4,
            crate::mapi::session::Handle::Message {
                backend_id: String::new(),
                mailbox_id: String::new(),
                kind: FolderKind::Mail,
                is_new: true,
            },
        );
    });
    // RopGetAttachmentTable ([MS-OXCROPS] §2.2.6.17.1): LogonId(1) ·
    // InputHandleIndex(1) · OutputHandleIndex(1) · TableFlags(1).
    let out = dispatch(&state, &sid, &[0x21, 0, 4, 5, 0]).await;
    assert_eq!(
        out.len(),
        6,
        "success envelope is RopId + OutputHandleIndex + ReturnValue"
    );
    assert_eq!(out[1], 5, "the table is installed at the requested handle");
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let installed = state.sessions.with_session_mut(&sid, |s| {
        matches!(
            s.handle(5),
            Some(crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: false,
                total: 0,
                ..
            })
        )
    });
    assert_eq!(installed, Some(true), "an empty table handle is installed");
}

#[tokio::test]
async fn attachment_table_account_lookup_failure_is_disk_error() {
    // A failing JMAP session must not be read as "this message has no
    // attachments" (ROADMAP P0 item 6): the client would cache an empty
    // attachment table and never re-fetch the real attachments.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base = format!("http://{addr}");
    let app = axum::Router::new().route(
        "/session",
        axum::routing::get(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (state, sid) = table_test_state(&base, 2, 100);
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Message {
                backend_id: "m1".into(),
                mailbox_id: "mbx".into(),
                kind: FolderKind::Mail,
                is_new: false,
            },
        );
    });
    let jmap = crate::jmap::JmapClient::new(&base).expect("jmap");
    let pw = secrecy::SecretString::from("pw");
    // RopGetAttachmentTable: RopId · LogonId · InputHandleIndex ·
    // OutputHandleIndex · TableFlags.
    let out =
        dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &[0x21, 0, 3, 5, 0]).await;
    assert_eq!(out.len(), 6);
    assert_eq!(rop_rv(&out), RopErrorCode::DiskError);
}

#[tokio::test]
async fn contacts_contents_outage_is_disk_error_not_empty() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = "http://127.0.0.1:1".into();
    cfg.carddav_base = "http://127.0.0.1:1/dav/card".into();
    cfg.email_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            crate::mapi::session::Handle::Folder {
                backend_id: "CONTACTS".into(),
                kind: FolderKind::Contacts,
            },
        );
    });
    let pw = secrecy::SecretString::from("pw");
    let out = dispatch_with_backend(&state, &sid, None, Some(&pw), &[0x05, 0, 3, 5, 0]).await;
    assert_eq!(out.len(), 6);
    assert_eq!(rop_rv(&out), RopErrorCode::DiskError);
}

async fn page_through_all(total: usize) {
    let ids: Vec<String> = (0..total).map(|i| format!("m{i:07}")).collect();
    let (base, _stub) = spawn_contents_stub(ids, &[], Vec::new(), 5000).await;
    // The DEFAULT full-drain ceiling (10,000) is deliberately below the
    // folder size: lazy paging must still serve the whole folder.
    let (state, sid) = table_test_state(&base, 1024, 10_000);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");

    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);
    let reported = u32::from_le_bytes([open[6], open[7], open[8], open[9]]) as usize;
    assert_eq!(
        reported, total,
        "open exposes the complete authoritative count"
    );

    set_mid_column(&state, &sid, &jmap, &pw).await;
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut served_total = 0usize;
    for _ in 0..(total / 1024 + 8) {
        let (rv, served, mids) = query_mids(&state, &sid, &jmap, &pw, 1024).await;
        assert_eq!(rv, RopErrorCode::Success);
        if served == 0 {
            break;
        }
        for mid in mids {
            assert!(seen.insert(mid), "a row id must never be delivered twice");
        }
        served_total = served_total.saturating_add(served as usize);
    }
    assert_eq!(
        served_total, total,
        "every row must be delivered exactly once"
    );
    assert_eq!(seen.len(), total, "all identities are stable and unique");
}

#[tokio::test]
async fn contents_table_pages_ten_thousand_rows_completely() {
    page_through_all(10_000).await;
}

#[tokio::test]
async fn contents_table_pages_ten_thousand_and_one_rows_completely() {
    page_through_all(10_001).await;
}

#[tokio::test]
async fn contents_table_pages_over_one_hundred_thousand_rows_completely() {
    page_through_all(100_001).await;
}

#[tokio::test]
async fn contents_paging_uses_anchor_across_concurrent_insert_and_delete() {
    let ids: Vec<String> = ["a", "b", "c", "d", "e", "f"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (base, _stub) = spawn_contents_stub(
        ids,
        &[],
        vec![
            (2, ContentsMutation::InsertFront("x".into())),
            (3, ContentsMutation::Remove("a".into())),
        ],
        500,
    )
    .await;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);
    set_mid_column(&state, &sid, &jmap, &pw).await;

    let mut seen: Vec<i64> = Vec::new();
    for _ in 0..10 {
        let (rv, served, mids) = query_mids(&state, &sid, &jmap, &pw, 2).await;
        assert_eq!(rv, RopErrorCode::Success);
        if served == 0 {
            break;
        }
        seen.extend(mids);
    }
    let expected: std::collections::HashSet<i64> = ["a", "b", "c", "d", "e", "f"]
        .iter()
        .map(|s| crate::mapi::store::message_id_from_jmap(s) as i64)
        .collect();
    let delivered: std::collections::HashSet<i64> = seen.iter().copied().collect();
    assert_eq!(seen.len(), delivered.len(), "no duplicate deliveries");
    assert_eq!(
        delivered, expected,
        "every pre-existing message is delivered exactly once despite churn"
    );
}

#[tokio::test]
async fn contents_query_rows_reports_end_origin_on_the_last_page() {
    let ids: Vec<String> = (0..4).map(|i| format!("m{i}")).collect();
    let (base, _stub) = spawn_contents_stub(ids, &[], Vec::new(), 500).await;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);
    set_mid_column(&state, &sid, &jmap, &pw).await;

    let mut body = vec![0x15u8, 0, 5, 0, 1];
    body.extend_from_slice(&2u16.to_le_bytes());
    let first = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(rop_rv(&first), RopErrorCode::Success);
    assert_eq!(first[6], 1, "more rows remain: Origin is CURRENT");
    assert_eq!(u16::from_le_bytes([first[7], first[8]]), 2);

    let second = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(rop_rv(&second), RopErrorCode::Success);
    assert_eq!(second[6], 2, "no rows remain: Origin is END");
    assert_eq!(u16::from_le_bytes([second[7], second[8]]), 2);

    let third = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(rop_rv(&third), RopErrorCode::Success);
    assert_eq!(third[6], 2, "EOF stays END");
    assert_eq!(u16::from_le_bytes([third[7], third[8]]), 0);
}

#[tokio::test]
async fn contents_query_rows_no_advance_keeps_the_cursor() {
    let ids: Vec<String> = (0..3).map(|i| format!("m{i}")).collect();
    let (base, _stub) = spawn_contents_stub(ids, &[], Vec::new(), 500).await;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);
    set_mid_column(&state, &sid, &jmap, &pw).await;

    // QueryRowsFlags bit 0x01 = NoAdvance.
    let mut body = vec![0x15u8, 0, 5, 1, 1];
    body.extend_from_slice(&1u16.to_le_bytes());
    let first = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(rop_rv(&first), RopErrorCode::Success);
    assert_eq!(u16::from_le_bytes([first[7], first[8]]), 1);
    let again = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(rop_rv(&again), RopErrorCode::Success);
    assert_eq!(
        first[9..],
        again[9..],
        "NoAdvance must re-serve the same row"
    );

    let (rv, served, mids) = query_mids(&state, &sid, &jmap, &pw, 1).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(served, 1);
    assert_eq!(
        mids,
        vec![crate::mapi::store::message_id_from_jmap("m0") as i64],
        "the cursor was never advanced, so the normal read starts at m0"
    );
    let (rv, served, mids) = query_mids(&state, &sid, &jmap, &pw, 1).await;
    assert_eq!(rv, RopErrorCode::Success);
    assert_eq!(served, 1);
    assert_eq!(
        mids,
        vec![crate::mapi::store::message_id_from_jmap("m1") as i64],
        "the advancing read moved the cursor"
    );
}

#[tokio::test]
async fn query_rows_on_a_non_table_handle_is_not_supported() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            2,
            crate::mapi::session::Handle::Folder {
                backend_id: "mbx".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    let out = dispatch(&state, &sid, &[0x15, 0, 2, 0, 1, 2, 0]).await;
    assert_eq!(
        out.len(),
        6,
        "a non-table handle answers the 6-byte error envelope"
    );
    assert_eq!(out[0], 0x15);
    assert_eq!(out[1], 2, "the InputHandleIndex is echoed");
    assert_eq!(rop_rv(&out), RopErrorCode::NoSupport);
}

#[tokio::test]
async fn set_columns_on_a_non_table_handle_is_not_supported() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            2,
            crate::mapi::session::Handle::Folder {
                backend_id: "mbx".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    // RopSetColumns: RopId · LogonId · InputHandleIndex · SetColumnFlags ·
    // PropertyTagCount.
    let out = dispatch(&state, &sid, &[0x12, 0, 2, 0, 0, 0]).await;
    assert_eq!(out.len(), 6);
    assert_eq!(out[0], 0x12);
    assert_eq!(out[1], 2);
    assert_eq!(rop_rv(&out), RopErrorCode::NoSupport);
}

#[tokio::test]
async fn contents_table_inconsistent_zero_total_fails_closed() {
    let ids: Vec<String> = (0..3).map(|i| format!("m{i}")).collect();
    let (base, stub) = spawn_contents_stub(ids, &[], Vec::new(), 500).await;
    stub.state.lock().unwrap().zero_total = true;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let out = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(out.len(), 6);
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::DiskError,
        "a zero total with a non-empty page must not cap the table at one page"
    );
}

#[tokio::test]
async fn bookmark_roundtrip_on_a_paged_contents_table() {
    let ids: Vec<String> = (0..4).map(|i| format!("m{i}")).collect();
    let (base, _stub) = spawn_contents_stub(ids, &[], Vec::new(), 500).await;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);
    set_mid_column(&state, &sid, &jmap, &pw).await;
    let (rv, served, _) = query_mids(&state, &sid, &jmap, &pw, 2).await;
    assert_eq!((rv, served), (RopErrorCode::Success, 2), "cursor is at 2");

    // RopCreateBookmark: RopId · LogonId · InputHandleIndex — NO body
    // ([MS-OXCROPS] §2.2.5.11.1). A trailing ROP follows so the consumed-byte
    // count proves the handler did not eat the next RopId.
    let (bookmark_out, consumed) = dispatch_with_backend_consumed(
        &state,
        &sid,
        Some(&jmap),
        Some(&pw),
        &[0x1B, 0, 5, 0x01, 0x00, 5],
    )
    .await;
    assert_eq!(
        consumed, 3,
        "CreateBookmark consumes exactly its 3-byte request"
    );
    assert_eq!(rop_rv(&bookmark_out), RopErrorCode::Success);
    // §2.2.5.11.2: the success buffer is
    // ReturnValue · BookmarkSize(2) · Bookmark.
    assert_eq!(
        u16::from_le_bytes([bookmark_out[6], bookmark_out[7]]),
        4,
        "BookmarkSize"
    );
    let bookmark = u32::from_le_bytes([
        bookmark_out[8],
        bookmark_out[9],
        bookmark_out[10],
        bookmark_out[11],
    ]);
    assert_eq!(
        bookmark,
        (crate::mapi::store::message_id_from_jmap("m2") & 0xFFFF_FFFF) as u32,
        "the bookmark pins the cursor row's stable id"
    );

    // RopSeekRowBookmark: BookmarkSize(2) · Bookmark(4) · RowCount(4) ·
    // WantRowMovedCount(1). Seeking by 0 positions at the bookmarked row.
    let mut seek = vec![0x19u8, 0, 5, 4, 0];
    seek.extend_from_slice(&bookmark.to_le_bytes());
    seek.extend_from_slice(&0i32.to_le_bytes());
    seek.push(1);
    let out = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &seek).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(out[6], 0, "the bookmark row is visible");
    assert_eq!(out[7], 0, "a zero-distance seek is fully satisfied");
    assert_eq!(i32::from_le_bytes([out[8], out[9], out[10], out[11]]), 0);
    let qp = dispatch(&state, &sid, &[0x17, 0, 5]).await;
    assert_eq!(
        u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]),
        2,
        "the cursor sits on the bookmarked row"
    );

    // An unknown bookmark is reported as no longer visible instead of seeking
    // to a hash-derived unrelated row.
    let mut seek = vec![0x19u8, 0, 5, 4, 0];
    seek.extend_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    seek.extend_from_slice(&0i32.to_le_bytes());
    seek.push(1);
    let out = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &seek).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(out[6], 1, "unknown bookmark -> RowNoLongerVisible");
    let qp = dispatch(&state, &sid, &[0x17, 0, 5]).await;
    assert_eq!(
        u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]),
        2,
        "the cursor is unchanged"
    );
}

fn importance_restrict_body() -> Vec<u8> {
    // RopRestrict (0x14) · LogonId · InHandle(5) · RestrictFlags(0) ·
    // RestrictionDataSize(2 LE) · SRestriction(Property: PR_IMPORTANCE == 5).
    let mut rdata = vec![0x04u8, 4];
    rdata.extend_from_slice(&0x0003u16.to_le_bytes());
    rdata.extend_from_slice(&0x0017u16.to_le_bytes());
    rdata.extend_from_slice(&0x0003u16.to_le_bytes());
    rdata.extend_from_slice(&0x0017u16.to_le_bytes());
    rdata.extend_from_slice(&5i32.to_le_bytes());
    let mut body = vec![0x14u8, 0, 5, 0];
    body.extend_from_slice(&u16::try_from(rdata.len()).unwrap().to_le_bytes());
    body.extend_from_slice(&rdata);
    body
}

#[tokio::test]
async fn restrict_drains_paged_table_and_fails_closed() {
    let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    let (base, stub) = spawn_contents_stub(ids, &[2], Vec::new(), 500).await;
    let (state, sid) = table_test_state(&base, 2, 100);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);

    let body = importance_restrict_body();
    let out = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::DiskError,
        "drain failure is typed"
    );

    stub.state.lock().unwrap().fail_calls.clear();
    let out = dispatch_with_backend(&state, &sid, Some(&jmap), Some(&pw), &body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success, "restrict retry drains");
    let total = state
        .sessions
        .with_handle(&sid, 5, |h| match h {
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                total,
                ..
            } => *total,
            _ => u64::MAX,
        })
        .unwrap_or(u64::MAX);
    assert_eq!(total, 0, "none of the stub rows report importance 5");
}

#[tokio::test]
async fn restrict_over_ceiling_is_not_enough_memory_not_truncation() {
    let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    let (base, _stub) = spawn_contents_stub(ids, &[], Vec::new(), 500).await;
    let (state, sid) = table_test_state(&base, 2, 3);
    let jmap = crate::jmap::JmapClient::new(&base).unwrap();
    let pw = secrecy::SecretString::from("pw");
    let open = open_contents(&state, &sid, &jmap, &pw).await;
    assert_eq!(rop_rv(&open), RopErrorCode::Success);
    let out = dispatch_with_backend(
        &state,
        &sid,
        Some(&jmap),
        Some(&pw),
        &importance_restrict_body(),
    )
    .await;
    assert_eq!(rop_rv(&out), RopErrorCode::NotEnoughMemory);
}

/// ROADMAP item 9 (P0 background-task leak): an abandoned MAPI session must
/// not leak the mailbox's JMAP EventSource push monitor. A `NewMail`
/// registration opens one monitor; `Disconnect` removes the session and must
/// drop the sink's RAII lease, cancelling the monitor (and releasing the
/// credential it held). Before the fix, `SessionManager::remove` only cleared
/// sinks and the monitor refcount leaked for the process lifetime.
#[tokio::test]
async fn disconnect_releases_push_monitor_and_credentials() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = "http://127.0.0.1:1".into();
    let registry = std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new());
    let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
    let state = MapiState::with_subscription_manager(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        mgr,
    )
    .with_push_registry(registry.clone());
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });

    // RopRegisterNotification (0x29): RopId · LogonId · Input · Output ·
    // NotificationTypes(2 LE) · WantWholeStore(1). NewMail + whole store.
    let exec = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: vec![0x29, 0, 0, 4, 0x02, 0x00, 0x01].into(),
    };
    let resp = handle(exec, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    assert_eq!(
        registry.monitor_count(),
        1,
        "a NewMail registration must open one push monitor"
    );

    let disc = MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Disconnect),
        request_id: "{G}:2".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: None,
        cookies: Vec::new(),
        body: Vec::new().into(),
    };
    let resp = handle(disc, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    assert_eq!(state.sessions.len(), 0, "Disconnect drops the session");
    assert_eq!(
        registry.monitor_count(),
        0,
        "Disconnect must release the session's push monitor"
    );
}

// ---- P1 MAPI feature completeness: formerly NoSupport/false-success ROPs ----

/// The `LongTermID` codec ([MS-OXCDATA] §2.2.1.3.1): `DatabaseGuid` is the
/// mailbox's replica GUID, `GlobalCounter` is 6 bytes, `Pad` is zero. A GUID
/// from another mailbox is rejected rather than mapped to a bogus id.
#[test]
fn long_term_id_codec_is_spec_shaped() {
    let replica = crate::mapi::logon::replica_guid("u@example.com");
    for counter in [0u64, 1, 0x0000_ffff_ffff_ffff] {
        let ltid = encode_long_term_id(replica, counter);
        assert_eq!(&ltid[..16], &replica, "DatabaseGuid is the replica GUID");
        assert_eq!(&ltid[22..24], &[0, 0], "Pad MUST be zero (§2.2.1.3.1)");
        assert_eq!(decode_long_term_id(&ltid, replica), Some(counter));
    }
    let mut foreign = encode_long_term_id(replica, 7);
    foreign[0] ^= 0xff;
    assert_eq!(decode_long_term_id(&foreign, replica), None);
    assert_eq!(
        decode_long_term_id(&[0u8; 23], replica),
        None,
        "a short id is rejected, never over-read"
    );
}

#[tokio::test]
async fn long_term_id_rops_round_trip_on_the_wire() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory store"),
    );
    storage.init_schema().await.expect("schema");
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    )
    .with_storage(storage);
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    // [MS-OXCSTOR] §3.2.5.8: the LongTermID KEEPS the input ObjectId's 48-bit
    // counter and swaps its REPLID for the mapped replica GUID. The advertised
    // ROOT FID therefore round-trips to exactly itself.
    let root_fid = crate::mapi::store::folder_id_from_backend("ROOT");
    let mut body = vec![0x43, 0, 0]; // LongTermIdFromId
    body.extend_from_slice(&root_fid.to_le_bytes());
    let out = dispatch_ctx(&state, &sid, &body).await;
    assert_eq!(out[0], 0x43);
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        out.len(),
        6 + 24,
        "the 24-byte LongTermID follows the header"
    );
    let ltid = out[6..30].to_vec();
    let mut counter = [0u8; 8];
    counter[2..].copy_from_slice(&ltid[16..22]);
    assert_eq!(
        u64::from_be_bytes(counter),
        crate::mapi::store::gid_from_object_id(root_fid),
        "the FID's own counter survives the conversion (6-byte big-endian GLOBCNT)"
    );

    let mut body2 = vec![0x44, 0, 0]; // IdFromLongTermId
    body2.extend_from_slice(&ltid);
    let out2 = dispatch_ctx(&state, &sid, &body2).await;
    assert_eq!(out2[0], 0x44);
    assert_eq!(rop_rv(&out2), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out2[6..14].try_into().expect("object id")),
        root_fid,
        "LongTermID -> ObjectId is the exact inverse"
    );

    // §3.2.5.9 excludes object-existence and prior-assignment checks: a GID
    // the client reserved itself (never converted forward) still converts.
    let mut gid_body = vec![0x7F, 0, 3]; // GetLocalReplicaIds: LogonId, Handle, IdCount
    gid_body.extend_from_slice(&1u32.to_le_bytes());
    let gid_out = dispatch_ctx(&state, &sid, &gid_body).await;
    assert_eq!(rop_rv(&gid_out), RopErrorCode::Success);
    let mut counter = [0u8; 8];
    counter[2..].copy_from_slice(&gid_out[22..28]);
    let reserved = u64::from_be_bytes(counter);
    let mut from_gid = vec![0x44, 0, 0];
    from_gid.extend_from_slice(&ltid[..16]);
    from_gid.extend_from_slice(&reserved.to_be_bytes()[2..]);
    from_gid.extend_from_slice(&[0u8; 2]);
    let out_gid = dispatch_ctx(&state, &sid, &from_gid).await;
    assert_eq!(
        rop_rv(&out_gid),
        RopErrorCode::Success,
        "a reserved GID converts without a prior forward call"
    );
    assert_eq!(
        u64::from_le_bytes(out_gid[6..14].try_into().expect("object id")),
        crate::mapi::store::object_id_from_gid(reserved)
    );

    let mut foreign = ltid;
    foreign[0] ^= 0xff;
    let mut body3 = vec![0x44, 0, 0];
    body3.extend_from_slice(&foreign);
    let out3 = dispatch_ctx(&state, &sid, &body3).await;
    assert_eq!(
        rop_rv(&out3),
        RopErrorCode::NotFound,
        "a foreign store GUID is a typed NotFound"
    );
}

#[tokio::test]
async fn get_per_user_long_term_ids_is_an_empty_success() {
    let (state, sid) = state_with_session();
    let mut body = vec![0x60, 0, 0];
    body.extend_from_slice(&[0u8; 16]); // DatabaseGuid (no Start field)
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x60);
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    // §2.2.3.10.2: LongTermIdCount is 16-bit.
    assert_eq!(out.len(), 8);
    assert_eq!(
        u16::from_le_bytes(out[6..8].try_into().expect("count")),
        0,
        "the gateway hosts no public folders"
    );
}

fn install_empty_table(state: &MapiState, sid: &uuid::Uuid, idx: u8) {
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: 3,
                parent_backend_id: "mbx".into(),
                column_set: Vec::new(),
                rows: Vec::new(),
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 0,
                restriction: Default::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });
}

#[tokio::test]
async fn collapse_state_round_trips_and_rejects_oversize() {
    let (state, sid) = state_with_session();
    install_empty_table(&state, &sid, 5);
    let blob = b"view-state".to_vec();
    let mut set = vec![0x6C, 0, 5];
    set.extend_from_slice(&u16::try_from(blob.len()).expect("len").to_le_bytes());
    set.extend_from_slice(&blob);
    let out = dispatch(&state, &sid, &set).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        usize::from(u16::from_le_bytes(
            out[6..8].try_into().expect("bookmark size")
        )),
        0,
        "an empty table has no current-row bookmark"
    );

    // GetCollapseState: RowId(8) + RowInstanceNumber(4).
    let get = [0x6B, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let out2 = dispatch(&state, &sid, &get).await;
    assert_eq!(rop_rv(&out2), RopErrorCode::Success);
    let size = usize::from(u16::from_le_bytes(
        out2[6..8].try_into().expect("state size"),
    ));
    let envelope = &out2[8..8 + size];
    let (row_id, _instance, payload) =
        super::decode_collapse_state(envelope).expect("the gateway envelope decodes");
    assert_eq!(payload, &blob[..], "the client payload round-trips");
    assert_eq!(row_id, 0, "an empty table preserves the zero row id");

    // Exactly at the cap is accepted; one byte past is refused before storage.
    let at_cap = vec![0x41u8; 32 * 1024];
    let mut ok = vec![0x6C, 0, 5];
    ok.extend_from_slice(&u16::try_from(at_cap.len()).expect("len").to_le_bytes());
    ok.extend_from_slice(&at_cap);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &ok).await),
        RopErrorCode::Success
    );

    let over = vec![0x42u8; 32 * 1024 + 1];
    let mut bad = vec![0x6C, 0, 5];
    bad.extend_from_slice(&u16::try_from(over.len()).expect("len").to_le_bytes());
    bad.extend_from_slice(&over);
    let out3 = dispatch(&state, &sid, &bad).await;
    assert_eq!(rop_rv(&out3), RopErrorCode::NotEnoughMemory);
    assert_eq!(out3.len(), 6, "a failure carries only the ROP header");
    // The refused request must not have replaced the stored state: a handler
    // that wrote the oversize blob before checking would leave the table with
    // 32 KiB + 1 bytes of view state.
    let out4 = dispatch(&state, &sid, &get).await;
    assert_eq!(rop_rv(&out4), RopErrorCode::Success);
    let size = usize::from(u16::from_le_bytes(
        out4[6..8].try_into().expect("state size"),
    ));
    let (_, _, payload) = super::decode_collapse_state(&out4[8..8 + size])
        .expect("the gateway envelope still decodes");
    assert_eq!(
        payload,
        &at_cap[..],
        "the previously accepted state survives the refused request"
    );
}

#[tokio::test]
async fn write_and_commit_stream_writes_bytes_into_the_stream() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 5, Vec::new(), 0, false);
    let mut body = vec![0x90, 0, 5];
    body.extend_from_slice(&5u16.to_le_bytes());
    body.extend_from_slice(b"hello");
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(out[0], 0x90, "the response echoes the WriteAndCommit RopId");
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u16::from_le_bytes(out[6..8].try_into().expect("written size")),
        5
    );
    let (data, dirty) = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle(5) {
            Some(Handle::Stream { data, is_dirty, .. }) => Some((
                data.clone(),
                is_dirty.load(std::sync::atomic::Ordering::SeqCst),
            )),
            _ => None,
        })
        .flatten()
        .expect("stream handle");
    assert_eq!(
        data.as_ref().map(|d| d.read().clone()),
        Some(b"hello".to_vec())
    );
    assert!(dirty, "the committed write marks the stream dirty for save");
}

#[tokio::test]
async fn write_and_commit_stream_refuses_a_read_only_stream() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 5, b"abc".to_vec(), 0, true);
    let mut body = vec![0x90, 0, 5];
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(b"x");
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::AccessDenied);
    assert_eq!(out.len(), 6);
}

#[tokio::test]
async fn clone_stream_shares_the_buffer_and_inherits_the_cursor() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 5, b"abc".to_vec(), 3, true);
    let out = dispatch(&state, &sid, &[0x3B, 0, 5, 6]).await;
    assert_eq!(out[0], 0x3B);
    assert_eq!(out[1], 6, "the output handle index is echoed");
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let (src_cursor, cloned) = state
        .sessions
        .with_session_mut(&sid, |s| {
            let src = match s.handle(5) {
                Some(Handle::Stream { cursor, .. }) => *cursor,
                _ => 0,
            };
            let cloned = match s.handle(6) {
                Some(Handle::Stream {
                    data,
                    cursor,
                    read_only,
                    ..
                }) => Some((data.clone(), *cursor, *read_only)),
                _ => None,
            };
            (src, cloned)
        })
        .expect("session");
    assert_eq!(src_cursor, 3, "the source cursor is untouched");
    let (data, cursor, read_only) = cloned.expect("the clone is installed at the output index");
    assert_eq!(
        data.as_ref().map(|d| d.read().clone()),
        Some(b"abc".to_vec())
    );
    assert_eq!(
        cursor, 3,
        "§3.2.5.9.4: the clone carries the source's current position"
    );
    assert!(read_only, "a read-only source clones read-only");
}

/// [MS-OXCPRPT] §3.2.5.24: "Changes made to the stream in one Stream object
/// MUST be immediately visible in the other." The clone must therefore share
/// the backing buffer — a deep copy would pass a cursor check and still fail
/// this one — while the two cursors advance independently.
#[tokio::test]
async fn clone_stream_writes_are_visible_in_both_handles() {
    let (state, sid) = state_with_session();
    install_stream(&state, &sid, 5, b"abc".to_vec(), 0, false);
    let out = dispatch(&state, &sid, &[0x3B, 0, 5, 6]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    // Write "X" through the CLONE at its cursor 0 -> "Xbc".
    let mut body: Vec<u8> = vec![0x2D, 0, 6, 1, 0];
    body.push(b'X');
    let w = dispatch(&state, &sid, &body).await;
    assert_eq!(rop_rv(&w), RopErrorCode::Success);
    let (src, cloned) = state
        .sessions
        .with_session_mut(&sid, |s| {
            let snap = |idx| match s.handle(idx) {
                Some(Handle::Stream { data, cursor, .. }) => {
                    Some((data.as_ref().map(|d| d.read().clone()), *cursor))
                }
                _ => None,
            };
            (snap(5), snap(6))
        })
        .expect("session");
    assert_eq!(
        src.as_ref().and_then(|(d, _)| d.clone()),
        Some(b"Xbc".to_vec()),
        "the write through the clone is visible in the source"
    );
    assert_eq!(
        cloned.as_ref().and_then(|(d, _)| d.clone()),
        Some(b"Xbc".to_vec())
    );
    assert_eq!(src.expect("source").1, 0, "the source cursor is untouched");
    assert_eq!(
        cloned.expect("clone").1,
        1,
        "only the clone's cursor advanced"
    );
}

/// A stream commit must NOT destroy the SHARED buffer: a `RopCloneStream`
/// clone points at the same `Arc`, and [MS-OXCPRPT] §3.2.5.24 requires the
/// bytes stay visible in both objects. The old commit emptied the buffer and
/// detached one handle, so a clone kept stale data a later write would commit
/// as if the destination client authored it.
#[tokio::test]
async fn committing_a_dirty_stream_keeps_the_shared_buffer_for_clones() {
    let (state, sid) = state_with_session();
    let shared = std::sync::Arc::new(parking_lot::RwLock::new(b"abc".to_vec()));
    let tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING8,
        crate::mapi::store::PR_BODY,
    );
    state.sessions.with_session_mut(&sid, |s| {
        for idx in [5u8, 6u8] {
            s.set_handle(
                idx,
                crate::mapi::session::Handle::Stream {
                    source_handle_index: 4,
                    kind: crate::mapi::session::FolderKind::Mail,
                    backend_id: "m1".into(),
                    mailbox_id: "drafts".into(),
                    property_tag: tag,
                    data: Some(shared.clone()),
                    known_len: None,
                    cursor: 3,
                    is_dirty: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                    read_only: false,
                },
            );
        }
    });
    let snap = state.sessions.get(&sid).expect("session");
    let ctx = RopContext {
        session_id: &sid,
        sessions: &state.sessions,
        snap: &snap,
        jmap: None,
        caldav: None,
        carddav: None,
        cfg: &Config::test_with_mail_domain("example.com"),
        username: "u@example.com",
        password: None,
        logon_id: 0,
        budget: 1 << 20,
        subscription_manager: None,
        push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
        storage: None,
    };
    let (bytes, got) =
        super::take_dirty_stream_bytes(&ctx, 4, |t| t.property_id == crate::mapi::store::PR_BODY)
            .expect("a dirty stream commits");
    assert_eq!(bytes, b"abc".to_vec());
    assert_eq!(got.property_id, crate::mapi::store::PR_BODY);
    let (d5, dirty5, d6, dirty6) = state
        .sessions
        .with_session_mut(&sid, |s| {
            let get = |i| match s.handle(i) {
                Some(crate::mapi::session::Handle::Stream { data, is_dirty, .. }) => (
                    data.as_ref().map(|d| d.read().clone()),
                    is_dirty.load(std::sync::atomic::Ordering::SeqCst),
                ),
                _ => (None, false),
            };
            let a = get(5);
            let b = get(6);
            (a.0, a.1, b.0, b.1)
        })
        .expect("session");
    assert_eq!(d5, Some(b"abc".to_vec()), "the source keeps its bytes");
    assert_eq!(
        d6,
        Some(b"abc".to_vec()),
        "the clone still sees the same bytes"
    );
    assert!(!dirty5 && !dirty6, "neither handle is re-committed");
    // A second commit finds nothing dirty, so the clone is not re-committed.
    assert!(
        super::take_dirty_stream_bytes(&ctx, 4, |t| t.property_id == crate::mapi::store::PR_BODY)
            .is_none()
    );
}

/// A write through the ORIGINAL handle marks the SHARED dirty flag, so a clone
/// that outlives the original (the original is released) still commits the
/// edited bytes. A per-handle dirty bool lost the edit: the clone stayed clean
/// and `SaveChanges` skipped the bytes.
#[tokio::test]
async fn clone_shares_dirty_state_so_a_released_source_does_not_lose_the_edit() {
    let (state, sid) = state_with_session();
    let tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING8,
        crate::mapi::store::PR_BODY,
    );
    let shared = std::sync::Arc::new(parking_lot::RwLock::new(b"orig".to_vec()));
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            5,
            crate::mapi::session::Handle::Stream {
                source_handle_index: 4,
                kind: crate::mapi::session::FolderKind::Mail,
                backend_id: "m1".into(),
                mailbox_id: "drafts".into(),
                property_tag: tag,
                data: Some(shared.clone()),
                known_len: None,
                cursor: 0,
                is_dirty: crate::mapi::session::new_dirty_flag(),
                read_only: false,
            },
        );
    });
    // CloneStream 5 -> 6 shares the data cell AND the dirty flag.
    let out = dispatch(&state, &sid, &[0x3B, 0, 5, 6]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    // Write one byte through the ORIGINAL (5).
    let (code, written) = super::stage_stream_write(
        &state.sessions,
        &sid,
        &Config::test_with_mail_domain("example.com"),
        5,
        b"X",
    );
    assert_eq!(code, RopErrorCode::Success);
    assert_eq!(written, 1);
    // Release the original: the clone (6) is the only surviving handle.
    state.sessions.with_session_mut(&sid, |s| {
        s.free_handle(5);
    });
    let snap = state.sessions.get(&sid).expect("session");
    let ctx = RopContext {
        session_id: &sid,
        sessions: &state.sessions,
        snap: &snap,
        jmap: None,
        caldav: None,
        carddav: None,
        cfg: &Config::test_with_mail_domain("example.com"),
        username: "u@example.com",
        password: None,
        logon_id: 0,
        budget: 1 << 20,
        subscription_manager: None,
        push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
        storage: None,
    };
    let (bytes, _tag) =
        super::take_dirty_stream_bytes(&ctx, 4, |t| t.property_id == crate::mapi::store::PR_BODY)
            .expect("the clone still carries the edit through the shared dirty flag");
    assert_eq!(&bytes[..1], b"X", "the clone commits the edited bytes");
}

#[tokio::test]
async fn clone_stream_rejects_a_non_stream_handle() {
    let (state, sid) = state_with_session();
    let out = dispatch(&state, &sid, &[0x3B, 0, 5, 6]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::NotFound);
}

#[tokio::test]
async fn receive_folder_registration_round_trips() {
    // The FID must be a folder the mailbox actually contains (§3.2.5.3), so
    // the state carries a stub JMAP mailbox and the id is derived from it.
    let (state, sid, _storage) = receive_folder_state(vec![("mbx-inbox", Some("inbox"))]).await;
    let fid = crate::mapi::store::folder_id_from_backend("mbx-inbox");
    let mut set = vec![0x26, 0, 0];
    set.extend_from_slice(&fid.to_le_bytes());
    set.extend_from_slice(b"IPM.Note\0");
    let out = dispatch_ctx(&state, &sid, &set).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);

    // A subclass resolves through its parent registration (§2.2.1.2), and the
    // echoed ExplicitMessageClass keeps the spelling the client registered.
    let mut get = vec![0x27, 0, 0];
    get.extend_from_slice(b"ipm.note.sub\0");
    let out2 = dispatch_ctx(&state, &sid, &get).await;
    assert_eq!(rop_rv(&out2), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out2[6..14].try_into().expect("folder id")),
        fid
    );
    let class = String::from_utf8_lossy(&out2[14..out2.len() - 1]).to_string();
    assert_eq!(
        class, "IPM.Note",
        "the explicit class echoes the registration"
    );
}

#[tokio::test]
async fn set_receive_folder_rejects_a_malformed_class() {
    let (state, sid) = state_with_session();
    let mut set = vec![0x26, 0, 0];
    set.extend_from_slice(&1u64.to_le_bytes());
    set.extend_from_slice(b".bad\0");
    let out = dispatch(&state, &sid, &set).await;
    assert_eq!(rop_rv(&out), RopErrorCode::InvalidParameter);
}

#[tokio::test]
async fn get_receive_folder_without_backend_fails_closed() {
    let (state, sid) = state_with_session();
    let mut get = vec![0x27, 0, 0];
    get.extend_from_slice(b"IPM.Note\0");
    let out = dispatch(&state, &sid, &get).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::DiskError,
        "an unresolvable Inbox is a typed error, never a false Success"
    );
}

/// [MS-OXOMSG] §3.3.5.6: `lstLock` fails when ANOTHER client holds the lock
/// (`ecNotInQueue`), the owner's unlock releases it, and a lock dies with the
/// session that took it.
#[tokio::test]
async fn spooler_lock_is_store_wide_and_dies_with_its_owner() {
    let (state, sid) = state_with_session();
    let sid2 = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let lock_body = |message_id: u64, lock_state: u8| {
        let mut body = vec![0x00, 0x01];
        body.extend_from_slice(&message_id.to_le_bytes());
        body.push(lock_state);
        body
    };

    // §3.3.5.6: only a session registered through RopSetSpooler may lock.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x47, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid2, 0x47, &[0x00, 0x01]).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);

    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x48, &lock_body(9, 0)).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(
        state.sessions.message_lock_owner("u@example.com", 9),
        Some(sid)
    );

    // A second client cannot take the same lock.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid2, 0x48, &lock_body(9, 0)).await;
    assert_eq!(
        rop_rv(&probe),
        RopErrorCode::NotInQueue,
        "another client's lstLock is refused"
    );
    // ...and cannot release it either.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid2, 0x48, &lock_body(9, 1)).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotInQueue);
    assert_eq!(
        state.sessions.message_lock_owner("u@example.com", 9),
        Some(sid)
    );

    // The owner's unlock releases it, after which the other client may lock.
    let (probe, _) = chained_rop_and_sentinel(&state, &sid, 0x48, &lock_body(9, 1)).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(state.sessions.message_lock_owner("u@example.com", 9), None);
    let (probe, _) = chained_rop_and_sentinel(&state, &sid2, 0x48, &lock_body(9, 0)).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);

    // A lock is released when its owning session disconnects.
    assert!(state.sessions.remove(&sid2));
    assert_eq!(
        state.sessions.message_lock_owner("u@example.com", 9),
        None,
        "the lock dies with its owner"
    );
}

// ---- Receive folder table ([MS-OXCSTOR] §2.2.1.3/§2.2.1.4) ----------------

/// Drive one ROP through the real dispatcher with the fixture's JMAP client,
/// password and SQLite store wired into the context.
async fn dispatch_ctx(state: &MapiState, sid: &uuid::Uuid, body: &[u8]) -> Vec<u8> {
    let mut cur = Buf::new(body);
    cur.take_u8().ok(); // consume RopId (dispatcher convention)
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    let pw = secrecy::SecretString::from("pw");
    execute_one_rop(
        RopId::from_u8(body[0]),
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: state.jmap.as_deref(),
            caldav: None,
            carddav: None,
            cfg: &state.cfg,
            username: "u@example.com",
            password: Some(&pw),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &state.push_registry,
            storage: state.storage.as_ref(),
        },
    )
    .await
    .expect("dispatch ok");
    out
}

/// A state with a stub JMAP mailbox list and a real in-memory store.
async fn receive_folder_state(
    mailboxes: Vec<(&'static str, Option<&'static str>)>,
) -> (
    MapiState,
    uuid::Uuid,
    std::sync::Arc<crate::storage::Storage>,
) {
    let (base, _calls) = spawn_delete_folder_stub(mailboxes).await;
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base;
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory store"),
    );
    storage.init_schema().await.expect("schema");
    storage.init_schema().await.expect("schema init");
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    )
    .with_storage(storage.clone());
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    (state, sid, storage)
}

fn set_receive_folder_body(folder_id: u64, class: &str) -> Vec<u8> {
    let mut body = vec![0x26, 0, 0];
    body.extend_from_slice(&folder_id.to_le_bytes());
    body.extend_from_slice(class.as_bytes());
    body.push(0);
    body
}

fn get_receive_folder_body(class: &str) -> Vec<u8> {
    let mut body = vec![0x27, 0, 0];
    body.extend_from_slice(class.as_bytes());
    body.push(0);
    body
}

/// Parse a `RopGetReceiveFolderTable` response into `(fid, class, modified)`
/// rows, asserting the §2.2.1.4.2 three-value shape (and that the row stream is
/// consumed exactly, so a missing or extra value cannot pass).
fn parse_receive_folder_rows(payload: &[u8]) -> Vec<(u64, String, u64)> {
    assert_eq!(payload[0], 0x68, "RopId");
    let count = u32::from_le_bytes(payload[6..10].try_into().expect("row count")) as usize;
    let mut pos = 10;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        assert_eq!(payload[pos], 0x00, "StandardPropertyRow flag");
        pos += 1;
        let fid = u64::from_le_bytes(payload[pos..pos + 8].try_into().expect("fid"));
        pos += 8;
        let mut end = pos;
        while payload[end] != 0 {
            end += 1;
        }
        let class = String::from_utf8_lossy(&payload[pos..end]).to_string();
        pos = end + 1;
        let modified = u64::from_le_bytes(payload[pos..pos + 8].try_into().expect("time"));
        pos += 8;
        rows.push((fid, class, modified));
    }
    assert_eq!(pos, payload.len(), "the row stream is consumed exactly");
    rows
}

/// §3.2.3: a fresh mailbox's table holds "", "IPM", "Report.IPM" → Inbox and
/// "IPC" → Root, each row carrying the three §2.2.1.4.2 values.
/// §3.2.3 seeds "IPM" and "Report.IPM" to Inbox, so `IPM.Note` must resolve to
/// Inbox through its parent class even when the client has pointed the EMPTY
/// class at another folder — and the answer must not depend on whether
/// `GetReceiveFolderTable` ran first. Seeding only on a miss answers Archive
/// here.
#[tokio::test]
async fn get_receive_folder_resolves_ipm_to_inbox_despite_an_empty_class_registration() {
    let (state, sid, _storage) =
        receive_folder_state(vec![("mbx-archive", None), ("mbx-inbox", Some("inbox"))]).await;
    let inbox = crate::mapi::store::folder_id_from_backend("mbx-inbox");
    let archive = crate::mapi::store::folder_id_from_backend("mbx-archive");
    // SetReceiveFolder("", Archive).
    let mut set = vec![0x26, 0, 0];
    set.extend_from_slice(&archive.to_le_bytes());
    set.push(0);
    assert_eq!(
        rop_rv(&dispatch_ctx(&state, &sid, &set).await),
        RopErrorCode::Success
    );

    // GetReceiveFolder("IPM.Note") -> Inbox, explicit class "IPM".
    let mut get = vec![0x27, 0, 0];
    get.extend_from_slice(b"IPM.Note\0");
    let out = dispatch_ctx(&state, &sid, &get).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        inbox,
        "IPM.Note resolves through the IPM default, not the empty class"
    );
    assert_eq!(
        String::from_utf8_lossy(&out[14..out.len() - 1]),
        "IPM",
        "the explicit class is the seeded IPM row"
    );

    // The client's own empty-class registration is untouched.
    let mut get_empty = vec![0x27, 0, 0];
    get_empty.push(0);
    let out2 = dispatch_ctx(&state, &sid, &get_empty).await;
    assert_eq!(rop_rv(&out2), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out2[6..14].try_into().expect("fid")),
        archive
    );
}

#[tokio::test]
async fn receive_folder_table_lists_the_spec_defaults_with_three_values() {
    let (state, sid, _storage) =
        receive_folder_state(vec![("mbx-archive", None), ("mbx-inbox", Some("inbox"))]).await;
    let out = dispatch_ctx(&state, &sid, &[0x68, 0, 0]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let rows = parse_receive_folder_rows(&out);
    assert_eq!(rows.len(), 4, "the four §3.2.3 default rows");
    let inbox = crate::mapi::store::folder_id_from_backend("mbx-inbox");
    let root = crate::mapi::store::folder_id_from_backend("ROOT");
    for (fid, class, modified) in &rows {
        let expected = if class == "IPC" { root } else { inbox };
        assert_eq!(*fid, expected, "class {class:?} target");
        assert!(*modified > 0, "class {class:?} has a real FILETIME");
    }
    let classes: Vec<&str> = rows.iter().map(|(_, c, _)| c.as_str()).collect();
    assert_eq!(classes, vec!["", "IPC", "IPM", "Report.IPM"]);
}

/// §3.2.5.3: the receive folder must be a folder OF THE MAILBOX. A
/// client-created search folder is session-scoped and no mailbox backs it, so
/// persisting it would leave a registration `RopOpenFolder` can never resolve.
#[tokio::test]
async fn set_receive_folder_rejects_a_session_scoped_search_folder() {
    let (state, sid, storage) =
        receive_folder_state(vec![("mbx-archive", None), ("mbx-inbox", Some("inbox"))]).await;
    // RopCreateFolder with FolderType=2 (search) allocates a search FID.
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    assert_eq!(
        rop_rv(&dispatch_ctx(&state, &sid, &create).await),
        RopErrorCode::Success
    );
    let search_fid = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder { folder_id, .. }) => Some(*folder_id),
            _ => None,
        })
        .flatten()
        .expect("search folder handle");
    let out = dispatch_ctx(
        &state,
        &sid,
        &set_receive_folder_body(search_fid, "IPM.Note.Search"),
    )
    .await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::NotFound,
        "a search folder is not a mailbox folder"
    );
    assert!(
        storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read")
            .iter()
            .all(|(_, _, fid, _)| *fid != search_fid),
        "nothing may be persisted for a session-scoped folder"
    );
}

/// A registration is mailbox state: it is persisted, so a NEW session on the
/// same store still resolves it ([MS-OXCSTOR] §3.2.3/§3.2.5.3).
#[tokio::test]
async fn set_receive_folder_persists_across_sessions() {
    let (state, sid, storage) =
        receive_folder_state(vec![("mbx-archive", None), ("mbx-inbox", Some("inbox"))]).await;
    let archive = crate::mapi::store::folder_id_from_backend("mbx-archive");
    let out = dispatch_ctx(
        &state,
        &sid,
        &set_receive_folder_body(archive, "IPM.Note.X"),
    )
    .await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);

    let persisted = storage
        .get_mapi_receive_folders("u@example.com")
        .await
        .expect("read");
    assert!(
        persisted
            .iter()
            .any(|(key, explicit, fid, _)| key == "ipm.note.x"
                && explicit == "IPM.Note.X"
                && *fid == archive),
        "the registration is durable: {persisted:?}"
    );

    let sid2 = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let out = dispatch_ctx(&state, &sid2, &get_receive_folder_body("ipm.note.x.sub")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        archive,
        "a fresh session resolves the persisted row through the parent walk"
    );
    assert_eq!(
        String::from_utf8_lossy(&out[14..out.len() - 1]),
        "IPM.Note.X",
        "the explicit class echoes the registration"
    );
}

/// A receive-folder row written by a build whose ObjectId layout put the
/// ReplicaId in the HIGH half cannot resolve against this build's folder ids,
/// so the refresh drops it and the §3.2.3 defaults re-seed. Without the drop,
/// `RopGetReceiveFolder` answers a stale Inbox id that `RopOpenFolder` rejects.
#[tokio::test]
async fn stale_object_id_layout_receive_folder_row_is_dropped_and_reseeded() {
    let (state, sid, storage) =
        receive_folder_state(vec![("mbx-archive", None), ("mbx-inbox", Some("inbox"))]).await;
    let inbox = crate::mapi::store::folder_id_from_backend("mbx-inbox");
    // The pre-`object_id_from_parts` layout: ReplicaId in the high 16 bits.
    let stale = (u64::from(crate::mapi::store::REPLID) << 48) | 0x0000_1234_5678_9abc;
    assert_ne!(
        crate::mapi::store::replid_from_object_id(stale),
        crate::mapi::store::REPLID,
        "the fixture must carry a foreign REPLID"
    );
    storage
        .set_mapi_receive_folder("u@example.com", "ipm", "IPM", stale, 1)
        .await
        .expect("seed a pre-upgrade row");

    let out = dispatch_ctx(&state, &sid, &get_receive_folder_body("IPM.Note")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        inbox,
        "the seeded Inbox default replaces the unresolvable row"
    );
    let persisted = storage
        .get_mapi_receive_folders("u@example.com")
        .await
        .expect("read");
    assert!(
        persisted
            .iter()
            .any(|(key, _, fid, _)| key == "ipm" && *fid == inbox),
        "the default re-seeded over the stale row: {persisted:?}"
    );
    assert!(
        !persisted.iter().any(|(_, _, fid, _)| *fid == stale),
        "the stale id is gone: {persisted:?}"
    );

    // A CLIENT registration (not one of the seeded defaults) is only cleaned by
    // the refresh filter: with the row still mirrored, the parent-chain walk
    // would answer the unresolvable id.
    storage
        .set_mapi_receive_folder("u@example.com", "ipm.note.x", "IPM.Note.X", stale, 2)
        .await
        .expect("seed a pre-upgrade client row");
    let out = dispatch_ctx(&state, &sid, &get_receive_folder_body("IPM.Note.X")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        inbox,
        "the stale client row is not served; the Inbox default answers"
    );
}

/// §3.2.5.3: the IPM and Report.IPM rows are not client-configurable.
#[tokio::test]
async fn set_receive_folder_rejects_ipm_and_report_ipm() {
    let (state, sid, _storage) =
        receive_folder_state(vec![("mbx-archive", None), ("mbx-inbox", Some("inbox"))]).await;
    let archive = crate::mapi::store::folder_id_from_backend("mbx-archive");
    for class in ["IPM", "ipm", "Report.IPM", "report.ipm"] {
        let out = dispatch_ctx(&state, &sid, &set_receive_folder_body(archive, class)).await;
        assert_eq!(
            rop_rv(&out),
            RopErrorCode::AccessDenied,
            "class {class:?} is store-managed"
        );
    }
}

/// §3.2.5.3: an empty class combined with a zero FolderId is ecError.
#[tokio::test]
async fn set_receive_folder_rejects_empty_class_with_zero_fid() {
    let (state, sid, _storage) = receive_folder_state(vec![("mbx-inbox", Some("inbox"))]).await;
    let out = dispatch_ctx(&state, &sid, &set_receive_folder_body(0, "")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::GenericError);
}

/// §3.2.5.3: a zero FolderId DELETES the row instead of storing an invalid FID.
#[tokio::test]
async fn set_receive_folder_zero_fid_deletes_the_row() {
    let (state, sid, storage) =
        receive_folder_state(vec![("mbx-archive", None), ("mbx-inbox", Some("inbox"))]).await;
    let archive = crate::mapi::store::folder_id_from_backend("mbx-archive");
    let inbox = crate::mapi::store::folder_id_from_backend("mbx-inbox");
    let out = dispatch_ctx(
        &state,
        &sid,
        &set_receive_folder_body(archive, "IPM.Note.X"),
    )
    .await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);

    let out = dispatch_ctx(&state, &sid, &set_receive_folder_body(0, "IPM.Note.X")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert!(
        !storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read")
            .iter()
            .any(|(key, _, _, _)| key == "ipm.note.x"),
        "the row is gone from the store"
    );
    // The class now resolves through its parent, not to the deleted FID.
    let out = dispatch_ctx(&state, &sid, &get_receive_folder_body("ipm.note.x")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        inbox,
        "the IPM default (Inbox) applies again"
    );
}

/// §3.2.5.3: the receive folder MUST be a folder within the user's mailbox.
#[tokio::test]
async fn set_receive_folder_rejects_a_foreign_fid() {
    let (state, sid, _storage) = receive_folder_state(vec![("mbx-inbox", Some("inbox"))]).await;
    let foreign = crate::mapi::store::folder_id_from_backend("someone-elses-folder");
    let out = dispatch_ctx(
        &state,
        &sid,
        &set_receive_folder_body(foreign, "IPM.Note.X"),
    )
    .await;
    assert_eq!(rop_rv(&out), RopErrorCode::NotFound);
}

/// A failed mailbox listing must not silently accept an unvalidated FID.
#[tokio::test]
async fn set_receive_folder_fails_closed_when_the_mailbox_lookup_fails() {
    use axum::routing::{get, post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let session_base = base.clone();
    let hits: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .route(
            "/session",
            get(move || {
                let b = session_base.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "apiUrl": b,
                        "downloadUrl": format!("{b}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{b}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{b}/eventsource"),
                        "state": "s",
                        "username": "u",
                        "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                        "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                        "capabilities": {}
                    }))
                }
            }),
        )
        .route(
            "/",
            post(
                |axum::Extension(hits): axum::Extension<
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                >,
                 axum::Json(body): axum::Json<serde_json::Value>| async move {
                    // The Inbox-role resolution MUST succeed so the test reaches
                    // the target inventory; the inventory then fails.
                    let inbox_lookup = body
                        .get("methodCalls")
                        .and_then(|v| v.as_array())
                        .map(|calls| {
                            calls.iter().any(|call| {
                                call.get(0).and_then(|m| m.as_str()) == Some("Mailbox/query")
                                    && call
                                        .get(1)
                                        .and_then(|args| args.get("filter"))
                                        .and_then(|f| f.get("role"))
                                        .and_then(|r| r.as_str())
                                        == Some("inbox")
                            })
                        })
                        .unwrap_or(false);
                    if inbox_lookup {
                        hits.lock().unwrap().push("inbox".into());
                        return (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "methodResponses": [[
                                    "Mailbox/query",
                                    {
                                        "accountId": "a",
                                        "queryState": "q",
                                        "canCalculateChanges": false,
                                        "position": 0,
                                        "ids": ["mbx-inbox"],
                                        "total": 1
                                    },
                                    "mq0"
                                ]],
                                "sessionState": "s"
                            })),
                        );
                    }
                    hits.lock().unwrap().push("inventory".into());
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({"error": "scripted outage"})),
                    )
                },
            ),
        )
        .layer(axum::Extension(hits.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let fid = crate::mapi::store::folder_id_from_backend("mbx-inbox");
    let out = dispatch_ctx(&state, &sid, &set_receive_folder_body(fid, "IPM.Note.X")).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::DiskError,
        "an unvalidatable registration is a typed error"
    );
    let hits = hits.lock().unwrap().clone();
    assert!(
        hits.iter().any(|h| h == "inbox"),
        "the Inbox seeding succeeded first: {hits:?}"
    );
    assert!(
        hits.iter().any(|h| h == "inventory"),
        "the target inventory lookup was reached and failed: {hits:?}"
    );
}

/// §3.2.3: the IPC row needs no JMAP lookup — it targets the mailbox Root — so
/// it is servable even with no backend configured.
#[tokio::test]
async fn get_receive_folder_serves_the_ipc_root_without_a_backend() {
    let (state, sid) = state_with_session();
    let out = dispatch(&state, &sid, &get_receive_folder_body("IPC")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        crate::mapi::store::folder_id_from_backend("ROOT")
    );
}

/// The 48-bit GID space boundary: a batch that ends exactly at the ceiling
/// fits; one past it does not (the allocator answers `NotEnoughMemory` rather
/// than wrapping onto ids a client already holds).
#[test]
fn gid_batch_fits_stays_inside_the_48_bit_space() {
    assert!(
        !super::gid_batch_fits(0, 1),
        "a start below the client half is refused (it could alias a store id)"
    );
    assert!(
        super::gid_batch_fits(1u64 << 47, 1),
        "the first client-half id fits"
    );
    assert!(
        super::gid_batch_fits(super::GID_SPACE - 1, 1),
        "last id fits"
    );
    assert!(
        !super::gid_batch_fits(super::GID_SPACE, 1),
        "one past the ceiling is refused"
    );
    assert!(
        !super::gid_batch_fits(super::GID_SPACE - 10, 11),
        "a batch straddling the ceiling is refused"
    );
    assert!(
        super::gid_batch_fits(super::GID_SPACE - 10, 10),
        "a batch ending exactly at the ceiling fits"
    );
}

/// The process-local (storage-less) allocator must seed in the CLIENT-GID half
/// (bit 47 set), like the durable allocator, so a reservation can never collide
/// with a store-derived ObjectId (which keeps bit 47 clear).
#[test]
fn process_local_gid_seed_is_in_the_upper_half() {
    let seed = super::gid_allocator_seed();
    assert!(
        ((1u64 << 47)..(1u64 << 48)).contains(&seed),
        "seed {seed:#x} must lie in the client-GID half"
    );
    assert!(
        super::gid_batch_fits(seed, super::MAX_GID_BATCH),
        "the seed must leave room for a maximum batch"
    );
}

#[tokio::test]
async fn synchronization_collector_round_trips_uploaded_state() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            Handle::Folder {
                backend_id: "mbx".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    // OpenCollector: input folder 3 -> output 4, contents collector.
    let out = dispatch(&state, &sid, &[0x7E, 0, 3, 4, 1]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);

    // UploadStateStream Begin (declared 3 bytes) + Continue ("abc") + End.
    let mut begin = vec![0x75, 0, 4];
    begin.extend_from_slice(&0x6796_0102u32.to_le_bytes()); // StateProperty
    begin.extend_from_slice(&3u32.to_le_bytes()); // TransferBufferSize
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &begin).await),
        RopErrorCode::Success
    );
    let mut cont = vec![0x76, 0, 4];
    cont.extend_from_slice(&3u32.to_le_bytes());
    cont.extend_from_slice(b"abc");
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &cont).await),
        RopErrorCode::Success
    );
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &[0x77, 0, 4]).await),
        RopErrorCode::Success
    );

    // GetTransferState: input 4 -> output 6.
    let out = dispatch(&state, &sid, &[0x82, 0, 4, 6]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert!(
        state
            .sessions
            .with_handle(&sid, 6, |h| matches!(h, Handle::TransferState { .. }))
            .unwrap_or(false),
        "a transfer-state download handle is installed"
    );

    // FastTransferSourceGetBuffer serves the checkpoint stream, which carries
    // the uploaded propList verbatim.
    let mut getbuf = vec![0x4E, 0, 6];
    getbuf.extend_from_slice(&0x1000u16.to_le_bytes()); // BufferSize
    getbuf.push(0); // TransferFlags
    let out = dispatch(&state, &sid, &getbuf).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert!(
        out.windows(3).any(|w| w == b"abc"),
        "the uploaded ICS state is relayed inside the transfer stream"
    );
}

#[tokio::test]
async fn synchronization_get_transfer_state_rejects_a_non_sync_handle() {
    let (state, sid) = state_with_session();
    let out = dispatch(&state, &sid, &[0x82, 0, 5, 6]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::InvalidParameter);
}

/// [MS-OXCROPS] §2.2.13.8: each transfer-state stream is retained in the
/// session, so the total is capped. A new stream that would push the session
/// past `MAX_SESSION_TRANSFER_STATE_BYTES` is refused with `NotEnoughMemory`
/// and installs nothing; REPLACING an existing slot excludes that slot's
/// buffer from the total, so a reused index is not charged twice.
#[tokio::test]
async fn synchronization_get_transfer_state_bounds_retained_streams() {
    let (state, sid) = state_with_session();
    let cap = super::MAX_SESSION_TRANSFER_STATE_BYTES;
    // A near-ceiling TransferState at handle 5.
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            5,
            crate::mapi::session::Handle::TransferState {
                buffer: std::sync::Arc::new(vec![0u8; cap - 40]),
                cursor: 0,
                done: false,
                forbidden: Vec::new(),
            },
        );
        let mut state_map = std::collections::BTreeMap::new();
        state_map.insert(0x4000_0003u32, vec![0xAAu8; 64]);
        s.set_handle(
            3,
            crate::mapi::session::Handle::SyncUploadContext {
                parent_backend_id: "mbx".into(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_contents: true,
                sync: crate::mapi::session::SyncState {
                    completed: state_map,
                    ..Default::default()
                },
            },
        );
    });
    // New stream into a FRESH slot: the live near-ceiling buffer plus the new
    // stream exceeds the cap.
    let out = dispatch(&state, &sid, &[0x82, 0, 3, 6]).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::NotEnoughMemory,
        "the retained streams are bounded"
    );
    let snap = state.sessions.get(&sid).expect("session");
    assert!(
        !snap.handles.contains_key(&6),
        "a refused stream installs nothing"
    );

    // Replacing the near-ceiling slot excludes its buffer, so the same small
    // stream fits.
    let out = dispatch(&state, &sid, &[0x82, 0, 3, 5]).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::Success,
        "a replaced slot is not double-counted"
    );
}

#[tokio::test]
async fn run_search_folder_stop_flag_is_empty_without_touching_the_backend() {
    let cfg = Config::test_with_mail_domain("example.com");
    // An unroutable base: reaching it would error, so an Ok proves STOP
    // short-circuits before any network call.
    let jc = crate::jmap::JmapClient::new("http://127.0.0.1:1").expect("client");
    let pw = secrecy::SecretString::from("pw".to_string());
    let outcome = run_search_folder(
        &cfg,
        &jc,
        "u@example.com",
        &pw,
        &[1, 2, 3],
        SEARCH_FLAG_STOP,
    )
    .await
    .expect("STOP returns a stopped signal");
    assert!(
        outcome.is_none(),
        "STOP short-circuits with no backend query (None, not Some(empty))"
    );
}

#[tokio::test]
async fn run_search_folder_fails_closed_when_the_backend_is_unreachable() {
    let cfg = Config::test_with_mail_domain("example.com");
    let jc = crate::jmap::JmapClient::new("http://127.0.0.1:1").expect("client");
    let pw = secrecy::SecretString::from("pw".to_string());
    let err = run_search_folder(&cfg, &jc, "u@example.com", &pw, &[1], 0)
        .await
        .expect_err("an unreachable backend is a typed error, not an empty search");
    assert_eq!(err, RopErrorCode::DiskError);
}

#[tokio::test]
async fn search_folder_criteria_persist_and_drive_the_contents_table() {
    let (state, sid) = state_with_session();
    // Create a search folder at handle 7 (parent = mail folder 3).
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    let out = dispatch(&state, &sid, &create).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let folder_id = u64::from_le_bytes(out[6..14].try_into().expect("folder id"));
    assert_ne!(folder_id, 0, "a search folder gets a stable synthetic FID");

    // SetSearchCriteria: an empty resAnd (matches all), one folder in scope,
    // STOP so the contents-table open below never reaches a backend.
    let restriction = [0x00u8, 0x00, 0x00];
    let mut set = vec![0x30, 0, 7];
    set.extend_from_slice(&u16::try_from(restriction.len()).expect("len").to_le_bytes());
    set.extend_from_slice(&restriction);
    set.extend_from_slice(&1u16.to_le_bytes());
    set.extend_from_slice(&store::folder_id_from_backend("mbx").to_le_bytes());
    set.extend_from_slice(&SEARCH_FLAG_STOP.to_le_bytes());
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &set).await),
        RopErrorCode::Success
    );

    // GetSearchCriteria echoes the restriction and folder scope.
    let out = dispatch(&state, &sid, &[0x31, 0, 7, 0, 1, 1]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let rsize = usize::from(u16::from_le_bytes(
        out[6..8].try_into().expect("restriction size"),
    ));
    assert_eq!(&out[8..8 + rsize], &restriction[..]);
    // §2.2.4.5.2: LogonId follows the restriction packet and MUST echo the
    // request's LogonId (0 here). Omitting it shifts FolderIdCount by a byte.
    assert_eq!(out[8 + rsize], 0, "LogonId echo");
    let fcount_off = 8 + rsize + 1;
    let fcount = usize::from(u16::from_le_bytes(
        out[fcount_off..fcount_off + 2].try_into().expect("count"),
    ));
    assert_eq!(fcount, 1);
    let fid = u64::from_le_bytes(
        out[fcount_off + 2..fcount_off + 10]
            .try_into()
            .expect("folder id"),
    );
    assert_eq!(fid, store::folder_id_from_backend("mbx"));

    // A STOPped search that never populated must NOT be reported COMPLETE:
    // otherwise the client sees "completed, zero results" instead of "not run".
    let flags_off = fcount_off + 2 + fcount * 8;
    let search_state = u32::from_le_bytes(
        out[flags_off..flags_off + 4]
            .try_into()
            .expect("search flags"),
    );
    assert_eq!(
        search_state & super::SEARCH_STATE_COMPLETE,
        0,
        "an unpopulated, stopped search is not complete"
    );

    // Open the contents table: STOP short-circuits to an empty success.
    let jc = crate::jmap::JmapClient::new("http://127.0.0.1:1").expect("client");
    let pw = secrecy::SecretString::from("pw".to_string());
    let out = dispatch_with_backend(&state, &sid, Some(&jc), Some(&pw), &[0x05, 0, 7, 8, 0]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u32::from_le_bytes(out[6..10].try_into().expect("row count")),
        0,
        "a stopped search yields an empty contents table"
    );

    // Opening the contents table must NOT mark a stopped search complete: a
    // search that never ran is not "completed, zero results".
    let out = dispatch(&state, &sid, &[0x31, 0, 7, 0, 1, 1]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let rsize = usize::from(u16::from_le_bytes(
        out[6..8].try_into().expect("restriction size"),
    ));
    let fcount_off = 8 + rsize + 1;
    let fcount = usize::from(u16::from_le_bytes(
        out[fcount_off..fcount_off + 2].try_into().expect("count"),
    ));
    let flags_off = fcount_off + 2 + fcount * 8;
    let search_state = u32::from_le_bytes(
        out[flags_off..flags_off + 4]
            .try_into()
            .expect("search flags"),
    );
    assert_eq!(
        search_state & super::SEARCH_STATE_COMPLETE,
        0,
        "a stopped search stays non-complete after the contents-table open"
    );
}

#[tokio::test]
async fn search_folder_without_criteria_opens_empty() {
    let (state, sid) = state_with_session();
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &create).await),
        RopErrorCode::Success
    );
    let out = dispatch(&state, &sid, &[0x05, 0, 7, 8, 0]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u32::from_le_bytes(out[6..10].try_into().expect("row count")),
        0,
        "a search folder with no criteria is empty, not an error"
    );
}

#[tokio::test]
async fn set_search_criteria_first_call_requires_data() {
    let (state, sid) = state_with_session();
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &create).await),
        RopErrorCode::Success
    );
    // Both RestrictionData and FolderIds empty on the FIRST search is
    // InvalidParameter (§2.2.1.4.1).
    let mut set = vec![0x30, 0, 7];
    set.extend_from_slice(&0u16.to_le_bytes()); // empty restriction
    set.extend_from_slice(&0u16.to_le_bytes()); // empty folder ids
    set.extend_from_slice(&0u32.to_le_bytes()); // flags
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &set).await),
        RopErrorCode::InvalidParameter
    );
}

#[test]
fn build_transfer_state_stream_emits_tagged_prop_values() {
    let mut state = std::collections::BTreeMap::new();
    // `MetaTagCnsetSeen` (0x67960102, [MS-OXCFXICS] §2.2.1.1.2) is a PtypBinary
    // state property; the spec's checkpoint example writes the tag, a 4-byte
    // length and then the value, so the bytes are asserted EXACTLY (a substring
    // scan cannot tell a missing count from a present one).
    let value = b"idset-value";
    state.insert(0x6796_0102u32, value.to_vec());
    let (stream, _forbidden) = build_transfer_state_stream(Some(&state));
    let mut expected = Vec::new();
    expected.extend_from_slice(
        &crate::mapi::fxics::Marker::IncrSyncStateBegin
            .value()
            .to_le_bytes(),
    );
    expected.extend_from_slice(&0x6796_0102u32.to_le_bytes());
    expected.extend_from_slice(
        &u32::try_from(value.len())
            .expect("value length")
            .to_le_bytes(),
    );
    expected.extend_from_slice(value);
    expected.extend_from_slice(
        &crate::mapi::fxics::Marker::IncrSyncStateEnd
            .value()
            .to_le_bytes(),
    );
    assert_eq!(
        stream, expected,
        "state element = begin · tag · count · value · end"
    );
    assert!(
        stream.ends_with(
            &crate::mapi::fxics::Marker::IncrSyncStateEnd
                .value()
                .to_le_bytes()
        ),
        "the state element closes with IncrSyncStateEnd"
    );
    // No IncrSyncEnd: a state stream is not a full download stream
    // (§2.2.4.1.5).
    assert!(
        !stream.windows(4).any(|w| w
            == crate::mapi::fxics::Marker::IncrSyncEnd
                .value()
                .to_le_bytes()),
        "a state stream must not carry IncrSyncEnd"
    );
}

#[test]
fn valid_message_class_enforces_the_spec_shape() {
    assert!(valid_message_class("IPM.Note"));
    assert!(valid_message_class("IPM.Note.SMIME.MultipartSigned"));
    assert!(!valid_message_class(""));
    assert!(!valid_message_class(".bad"));
    assert!(!valid_message_class("bad."));
    assert!(!valid_message_class("a..b"));
    assert!(!valid_message_class("bad\tclass"));
    // Length limit is EXCLUSIVE of 255 ([MS-OXCMSG] §2.2.1.1): 254 bytes pass,
    // 255 fail. A printable class has no periods so only the length decides.
    assert!(
        valid_message_class(&"A".repeat(254)),
        "a 254-byte message class is within the limit"
    );
    assert!(
        !valid_message_class(&"A".repeat(255)),
        "a 255-byte message class exceeds the limit"
    );
}

#[tokio::test]
async fn synchronization_upload_state_is_bounded_at_the_cap() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            Handle::Folder {
                backend_id: "mbx".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &[0x7E, 0, 3, 4, 1]).await),
        RopErrorCode::Success
    );

    // A declared size exactly at the cap is accepted; one byte past is refused
    // before any buffer is grown.
    let mut at = vec![0x75, 0, 4];
    at.extend_from_slice(&0x6796_0102u32.to_le_bytes());
    at.extend_from_slice(&(MAX_SYNC_STATE_BYTES as u32).to_le_bytes());
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &at).await),
        RopErrorCode::Success
    );
    let mut over = vec![0x75, 0, 4];
    over.extend_from_slice(&0x6796_0102u32.to_le_bytes());
    over.extend_from_slice(&((MAX_SYNC_STATE_BYTES as u32) + 1).to_le_bytes());
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &over).await),
        RopErrorCode::NotEnoughMemory
    );

    // Fill the buffer exactly to the cap across a single Continue, then one
    // more byte is refused by the accumulated-length guard.
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &at).await),
        RopErrorCode::Success
    );
    let chunk = vec![0u8; MAX_SYNC_STATE_BYTES];
    let mut cont = vec![0x76, 0, 4];
    cont.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
    cont.extend_from_slice(&chunk);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &cont).await),
        RopErrorCode::Success
    );
    let mut extra = vec![0x76, 0, 4];
    extra.extend_from_slice(&1u32.to_le_bytes());
    extra.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &extra).await),
        RopErrorCode::InvalidParameter,
        "a chunk past the declared length is malformed, not a memory refusal"
    );
    // End the full-cap upload, then a NEW property whose declared size pushes
    // the aggregate past the cap is refused before any buffer is grown.
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &[0x77, 0, 4]).await),
        RopErrorCode::Success
    );
    let mut other = vec![0x75, 0, 4];
    other.extend_from_slice(&0x67DA_0102u32.to_le_bytes());
    other.extend_from_slice(&1u32.to_le_bytes());
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &other).await),
        RopErrorCode::NotEnoughMemory,
        "the aggregate cap spans every property"
    );
}

/// [MS-OXCFXICS] §2.2.1.1 defines exactly four ICS state properties. An
/// upload naming anything else is refused, which is what bounds the per-session
/// map (a zero-length `Begin` would otherwise add an EMPTY entry for free).
#[tokio::test]
async fn synchronization_upload_state_rejects_an_unknown_property() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            3,
            Handle::Folder {
                backend_id: "mbx".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &[0x7E, 0, 3, 4, 1]).await),
        RopErrorCode::Success
    );
    let begin = |tag: u32| {
        let mut body = vec![0x75, 0, 4];
        body.extend_from_slice(&tag.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body
    };
    for tag in crate::mapi::session::SyncState::VALID_TAGS {
        assert_eq!(
            rop_rv(&dispatch(&state, &sid, &begin(tag)).await),
            RopErrorCode::Success,
            "a defined ICS property is accepted"
        );
    }
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &begin(0x0100_0003)).await),
        RopErrorCode::InvalidParameter,
        "an undefined StateProperty is refused"
    );
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &begin(0x6796_0102)).await),
        RopErrorCode::Success,
        "re-Begin of an existing property is allowed"
    );
}

/// `RopGetLocalReplicaIds` (§2.2.13.13) reserves a GID range under the
/// mailbox's replica GUID instead of answering NoSupport, and consecutive
/// calls hand out non-overlapping ranges.
#[tokio::test]
async fn get_local_replica_ids_reserves_monotonic_ranges() {
    let (state, sid) = table_test_state("http://127.0.0.1:1", 0, 0);
    // LogonId · InputHandleIndex(3) · IdCount(4 LE) = 100.
    let body = [0x00, 0x03, 100, 0, 0, 0];
    let (probe, _sentinel) = chained_rop_and_sentinel(&state, &sid, 0x7F, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(probe[0], 0x7F);
    assert_eq!(probe[1], 3, "InputHandleIndex echoed");
    assert_eq!(probe.len(), 1 + 1 + 4 + 16 + 6, "ReplGuid + GlobalCount");
    let mut first = [0u8; 6];
    first.copy_from_slice(&probe[22..28]);
    assert_ne!(first, [0u8; 6], "a nonzero GID range is allocated");

    let (probe2, _sentinel2) = chained_rop_and_sentinel(&state, &sid, 0x7F, &body).await;
    assert_eq!(rop_rv(&probe2), RopErrorCode::Success);
    let mut second = [0u8; 6];
    second.copy_from_slice(&probe2[22..28]);
    // GLOBCNT is high-order-first ([MS-OXCFXICS] §2.2.2.5), so decode it
    // BIG-endian — a little-endian read reverses the range and makes any
    // monotonic comparison meaningless.
    let globcnt = |b: [u8; 6]| b.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x));
    let first_u = globcnt(first);
    let second_u = globcnt(second);
    assert!(
        second_u >= first_u + 100,
        "the second batch starts after the first (no overlap): {first_u} -> {second_u}"
    );
    assert_eq!(
        &probe[6..22],
        &probe2[6..22],
        "one replica GUID per mailbox"
    );
}

/// A GID batch above the documented cap is refused rather than allocated.
#[tokio::test]
async fn get_local_replica_ids_rejects_an_oversized_batch() {
    let (state, sid) = table_test_state("http://127.0.0.1:1", 0, 0);
    let body = [0x00, 0x03, 0xFF, 0xFF, 0xFF, 0x7F];
    let (probe, _sentinel) = chained_rop_and_sentinel(&state, &sid, 0x7F, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NotEnoughMemory);
    assert_eq!(probe.len(), 6, "failure buffer is the bare envelope");
}

/// `RopOptionsData` (§2.2.7.9) answers the spec's empty options block and
/// keeps the following ROP in the chain aligned.
#[tokio::test]
async fn options_data_answers_the_empty_block_and_keeps_the_chain_aligned() {
    let (state, sid) = table_test_state("http://127.0.0.1:1", 0, 0);
    // LogonId · InputHandleIndex(3) · "SMTP\0" · WantWin32(1).
    let body = [0x00, 0x03, b'S', b'M', b'T', b'P', 0x00, 0x01];
    let (probe, sentinel) = chained_rop_and_sentinel(&state, &sid, 0x6F, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(probe.len(), 11, "envelope + Reserved + two sizes");
    assert_eq!(probe[6], 0x01, "Reserved MUST be 0x01");
    assert_eq!(&probe[7..11], &[0, 0, 0, 0], "both sizes zero");
    assert_eq!(sentinel[0], 0x01, "sentinel follows (chain aligned)");
}

/// `RopTellVersion` (§2.2.12.9) consumes `Version(6)` and acknowledges.
#[tokio::test]
async fn tell_version_consumes_its_body_and_keeps_the_chain_aligned() {
    let (state, sid) = table_test_state("http://127.0.0.1:1", 0, 0);
    // LogonId · InputHandleIndex(3) · Version(6) = 15.1.2501.
    let body = [0x00, 0x03, 0x0F, 0x00, 0x01, 0x00, 0xC5, 0x09];
    let (probe, sentinel) = chained_rop_and_sentinel(&state, &sid, 0x86, &body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(probe.len(), 6, "bare envelope");
    assert_eq!(sentinel[0], 0x01, "sentinel follows (chain aligned)");
}

/// `RopProgress` (§2.2.8.13.1) is a CLIENT request (`LogonId ·
/// InputHandleIndex · WantCancel`). The gateway has no asynchronous task to
/// report on, so it answers `NoSupport`, but it MUST still consume the body
/// or the next ROP is decoded from the `WantCancel` byte.
#[tokio::test]
async fn progress_consumes_its_body_and_keeps_the_chain_aligned() {
    let (state, sid) = table_test_state("http://127.0.0.1:1", 0, 0);
    // LogonId · InputHandleIndex(3) · WantCancel(1).
    let body = [0x00, 0x03, 0x01];
    let (probe, sentinel) = chained_rop_and_sentinel(&state, &sid, 0x50, &body).await;
    assert_eq!(probe[0], 0x50, "the progress ROP answered");
    assert_eq!(rop_rv(&probe), RopErrorCode::NoSupport);
    assert_eq!(
        sentinel[0], 0x01,
        "the sentinel must follow: WantCancel was consumed"
    );
}

/// [MS-OXCROPS] §2.2.6.11.1: the request carries ClientData(24) when the logon
/// was created WITHOUT `LogonFlags.Private`. The ROP must consume it, or the
/// next ROP in the same Execute chain is decoded from inside the ClientData
/// (every mutation after the read flag would be lost or misapplied).
#[tokio::test]
async fn set_message_read_flag_consumes_optional_client_data_and_stays_aligned() {
    let (state, sid) = table_test_state("http://127.0.0.1:1", 0, 0);
    // LogonId · ResponseHandleIndex(3) · InputHandleIndex(3) · ReadFlags ·
    // ClientData(24). The default harness logon is NOT private.
    let mut body = vec![0x00, 0x03, 0x03, 0x00];
    body.extend_from_slice(&[0xAA; 24]);
    let (probe, sentinel) = chained_rop_and_sentinel(&state, &sid, 0x11, &body).await;
    assert_eq!(probe[0], 0x11, "the read-flag ROP answered");
    assert_eq!(
        sentinel[0], 0x01,
        "the sentinel must follow: ClientData(24) was consumed"
    );

    // A PRIVATE logon sends NO ClientData; consuming 24 bytes there would eat
    // the next ROP instead.
    state
        .sessions
        .with_session_mut(&sid, |s| s.set_private_logon(true));
    let body = [0x00, 0x03, 0x03, 0x00];
    let (probe, sentinel) = chained_rop_and_sentinel(&state, &sid, 0x11, &body).await;
    assert_eq!(probe[0], 0x11);
    assert_eq!(
        sentinel[0], 0x01,
        "a private logon's body ends at ReadFlags"
    );
}

/// `RopGetMessageStatus`/`RopSetMessageStatus` ([MS-OXCMSG] §3.2.5.8/§3.2.5.9)
/// require a FOLDER input handle and answer ecNullObject otherwise; with a
/// folder handle the reply carries the gateway's held `PidTagMessageStatus`
/// bits (none — they describe a remote store, §2.2.1.8).
#[tokio::test]
async fn message_status_rops_require_a_folder_handle() {
    let (state, sid) = table_test_state("http://127.0.0.1:1", 0, 0);
    // Get: LogonId · InputHandleIndex(3) · MessageId(8).
    let get_body = [0x00, 0x03, 0, 0, 0, 0, 0, 0, 0, 0];
    let (probe, _s) = chained_rop_and_sentinel(&state, &sid, 0x1F, &get_body).await;
    assert_eq!(
        rop_rv(&probe),
        RopErrorCode::Success,
        "handle 3 is a Folder in the harness"
    );
    assert_eq!(&probe[6..10], &0u32.to_le_bytes(), "no remote-store bits");

    // Set: LogonId · InputHandleIndex(3) · MessageId(8) · Flags(4) · Mask(4).
    let set_body = [
        0x00, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x10, 0, 0, 0x00, 0x10, 0, 0,
    ];
    let (probe, _s) = chained_rop_and_sentinel(&state, &sid, 0x20, &set_body).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::Success);
    assert_eq!(&probe[6..10], &0u32.to_le_bytes(), "pre-request flags");

    // A message handle is not a Folder: ecNullObject, not a false Success.
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            4,
            crate::mapi::session::Handle::Message {
                backend_id: "E1".into(),
                mailbox_id: "M1".into(),
                kind: crate::mapi::session::FolderKind::Mail,
                is_new: false,
            },
        );
    });
    let mut get_msg = vec![0x00, 0x04];
    get_msg.extend_from_slice(&0u64.to_le_bytes());
    let (probe, _s) = chained_rop_and_sentinel(&state, &sid, 0x1F, &get_msg).await;
    assert_eq!(rop_rv(&probe), RopErrorCode::NullObject);
    assert_eq!(probe.len(), 6, "failure buffer is the bare envelope");
}

/// [MS-OXCSTOR] §3.2.5.8: the ObjectId's REPLID MUST be a valid mapping-table
/// entry (and MUST NOT be zero); an unknown replica is ecNotFound, never
/// silently mapped onto this mailbox's replica GUID.
#[tokio::test]
async fn long_term_id_from_id_rejects_a_foreign_or_zero_replica() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    );
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    for object_id in [
        crate::mapi::store::object_id_from_parts(0, 5),
        crate::mapi::store::object_id_from_parts(2, 0),
        crate::mapi::store::object_id_from_parts(7, 5),
    ] {
        let mut body = vec![0x43, 0, 0];
        body.extend_from_slice(&object_id.to_le_bytes());
        let out = dispatch_ctx(&state, &sid, &body).await;
        assert_eq!(out.len(), 6, "typed failure, no fabricated LongTermID");
        assert_eq!(
            rop_rv(&out),
            RopErrorCode::NotFound,
            "object_id={object_id:#x}"
        );
    }
}

/// §3.2.5.3: `RopSetReceiveFolder(IPC, 0)` deletes the row. The §3.2.3
/// defaults are seeded on FIRST use only, so a later lookup must not
/// resurrect a registration the client removed (the class then falls back to
/// the empty-class default, as for any unregistered class).
#[tokio::test]
async fn deleting_the_ipc_receive_folder_is_not_resurrected() {
    let (state, sid, storage) = receive_folder_state(vec![("mbx-inbox", Some("inbox"))]).await;
    let root = crate::mapi::store::folder_id_from_backend("ROOT");
    let inbox = crate::mapi::store::folder_id_from_backend("mbx-inbox");

    let out = dispatch_ctx(&state, &sid, &get_receive_folder_body("IPC")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        root,
        "a fresh mailbox seeds IPC -> Root"
    );

    let out = dispatch_ctx(&state, &sid, &set_receive_folder_body(0, "IPC")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert!(
        !storage
            .get_mapi_receive_folders("u@example.com")
            .await
            .expect("read")
            .iter()
            .any(|(key, _, _, _)| key == "ipc"),
        "the IPC row is gone from the store"
    );

    let out = dispatch_ctx(&state, &sid, &get_receive_folder_body("IPC")).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(
        u64::from_le_bytes(out[6..14].try_into().expect("fid")),
        inbox,
        "the deleted IPC row is not re-seeded; the empty-class default applies"
    );
}

/// [MS-OXCFOLD] §3.2.5.4: STOP has no effect after a dynamic search's initial
/// population completes. A STOP-only `RopSetSearchCriteria` must leave the
/// retained results, the flags and the criteria generation untouched; treating
/// it as replacement criteria cleared the snapshot and the next table open
/// returned an empty folder.
#[tokio::test]
async fn stop_after_completed_search_preserves_the_snapshot() {
    let (state, sid) = state_with_session();
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &create).await),
        RopErrorCode::Success
    );
    // Simulate a completed dynamic population.
    state.sessions.with_session_mut(&sid, |s| {
        if let Some(crate::mapi::session::Handle::SearchFolder {
            criteria_set,
            snapshot,
            search_flags,
            criteria_generation,
            ..
        }) = s.handle_mut(7)
        {
            *criteria_set = true;
            *snapshot = Some(vec![crate::mapi::session::TableRow {
                row_id: 1,
                cells: Vec::new(),
                source: None,
            }]);
            *search_flags = 0;
            *criteria_generation = 5;
        }
    });
    // STOP-only SetSearchCriteria: RestrictionDataSize=0, FolderCount=0, STOP.
    let mut body = vec![0x30, 0, 7];
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&SEARCH_FLAG_STOP.to_le_bytes());
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let (has_snapshot, flags, generation) = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder {
                snapshot,
                search_flags,
                criteria_generation,
                ..
            }) => (snapshot.is_some(), *search_flags, *criteria_generation),
            _ => (false, 99, 0),
        })
        .expect("session");
    assert!(
        has_snapshot,
        "STOP after completion must not clear the results"
    );
    assert_eq!(flags, 0, "STOP-only does not replace the criteria flags");
    assert_eq!(generation, 5, "STOP-only does not restart the search");
}

/// §3.2.5.4 first-wins: two concurrent opens of an unpopulated static search
/// both run the backend. The FIRST completed set is the one the search keeps;
/// the later finisher must not overwrite it (the backend may have changed in
/// between).
#[tokio::test]
async fn static_search_adoption_is_first_wins() {
    let (state, sid) = state_with_session();
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &create).await),
        RopErrorCode::Success
    );
    let (generation, folder_id) = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder {
                criteria_generation,
                folder_id,
                ..
            }) => (*criteria_generation, *folder_id),
            _ => (0, 0),
        })
        .expect("session");
    let first = vec![crate::mapi::session::TableRow {
        row_id: 1,
        cells: Vec::new(),
        source: None,
    }];
    let second = vec![crate::mapi::session::TableRow {
        row_id: 2,
        cells: Vec::new(),
        source: None,
    }];
    let served_first =
        super::adopt_static_search_snapshot(&state.sessions, &sid, 7, generation, folder_id, first)
            .expect("first adoption");
    let served_second = super::adopt_static_search_snapshot(
        &state.sessions,
        &sid,
        7,
        generation,
        folder_id,
        second,
    )
    .expect("second opener of the same generation");
    assert_eq!(served_first.first().map(|r| r.row_id), Some(1));
    assert_eq!(
        served_second.first().map(|r| r.row_id),
        Some(1),
        "the later finisher is SERVED the first set, not its own rows"
    );
    let snapshot = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(crate::mapi::session::Handle::SearchFolder { snapshot, .. }) => snapshot.clone(),
            _ => None,
        })
        .flatten();
    assert_eq!(
        snapshot.as_ref().and_then(|r| r.first()).map(|r| r.row_id),
        Some(1),
        "the first captured set wins"
    );
}

/// [MS-OXCFXICS] §2.2.4.1: a FastTransfer stream may be split between atoms or
/// inside a `varSizeValue`, never strictly inside a marker/propDef/length. The
/// state stream is two 4-byte markers when empty, so a 5-byte limit must yield
/// 4 bytes, not a marker plus a torn byte of the next.
#[test]
fn transfer_state_split_never_tears_an_atom() {
    let (empty, forbidden) = super::build_transfer_state_stream(None);
    assert_eq!(empty.len(), 8, "two 4-byte markers");
    assert_eq!(super::legal_transfer_take(empty.len(), 0, 5, &forbidden), 4);
    assert_eq!(super::legal_transfer_take(empty.len(), 0, 4, &forbidden), 4);
    assert_eq!(super::legal_transfer_take(empty.len(), 0, 8, &forbidden), 8);
    assert_eq!(
        super::legal_transfer_take(empty.len(), 0, 3, &forbidden),
        0,
        "a buffer too small for the first marker yields nothing (client retries)"
    );
    // A state value is a varSizeValue: a cut inside it IS legal.
    let mut state = std::collections::BTreeMap::new();
    state.insert(0x4017_0003u32, vec![0u8; 16]);
    let (stream, forbidden) = super::build_transfer_state_stream(Some(&state));
    // marker(0..4) tag(4..8) length(8..12) value(12..28) end-marker(28..32)
    assert_eq!(stream.len(), 32);
    assert_eq!(
        super::legal_transfer_take(stream.len(), 0, 16, &forbidden),
        16
    );
    assert_eq!(
        super::legal_transfer_take(stream.len(), 0, 10, &forbidden),
        8,
        "10 lands inside the length lexeme; cut at the preceding atom boundary"
    );
    assert_eq!(
        super::legal_transfer_take(stream.len(), 0, 9, &forbidden),
        8,
        "9 lands inside the length lexeme"
    );
    assert_eq!(
        super::legal_transfer_take(stream.len(), 0, 31, &forbidden),
        28,
        "31 lands inside the end marker"
    );
}

/// §2.2.5.16.3 / §2.2.5.17.3: CollapseRow/ExpandRow answer `ecNotFound` on a
/// non-table handle. Answering `Success · 0` claimed a collapse on a handle
/// that has no rows at all.
#[tokio::test]
async fn collapse_and_expand_row_report_a_nonexistent_category() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            8,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: Vec::new(),
                rows: Vec::new(),
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 0,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
        s.set_handle(
            9,
            crate::mapi::session::Handle::Folder {
                backend_id: "ROOT".into(),
                kind: FolderKind::Root,
            },
        );
    });
    let expand_body = |handle: u8| {
        let mut b = vec![0x59, 0, handle];
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&0u64.to_le_bytes());
        b
    };
    let collapse_body = |handle: u8| {
        let mut b = vec![0x5A, 0, handle];
        b.extend_from_slice(&0u64.to_le_bytes());
        b
    };
    // A folder handle and an unknown handle are both non-table objects:
    // [MS-OXCTABL] §3.2.5.17/§3.2.5.18 make that ecNotSupported
    // (0x80040102), not a missing category.
    for handle in [9u8, 77] {
        assert_eq!(
            rop_rv(&dispatch(&state, &sid, &expand_body(handle)).await),
            RopErrorCode::NoSupport,
            "ExpandRow handle {handle}"
        );
        assert_eq!(
            rop_rv(&dispatch(&state, &sid, &collapse_body(handle)).await),
            RopErrorCode::NoSupport,
            "CollapseRow handle {handle}"
        );
    }
    // A TABLE handle answers ecNotFound: the gateway never emits a category
    // id, so every CategoryId the client can name is nonexistent
    // ([MS-OXCTABL] §3.2.5.17). Success here would acknowledge a category that
    // was never reported.
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &expand_body(8)).await),
        RopErrorCode::NotFound,
        "ExpandRow on a table with no categories"
    );
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &collapse_body(8)).await),
        RopErrorCode::NotFound,
        "CollapseRow on a table with no categories"
    );
}

/// §2.2.13.13 exhaustion answers the typed `NotEnoughMemory`, not a retryable
/// `DiskError` (which would make the client retry a permanent condition).
#[tokio::test]
async fn get_local_replica_ids_reports_exhaustion_as_not_enough_memory() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory store"),
    );
    storage.init_schema().await.expect("schema");
    storage
        .reserve_replica_gids("u@example.com", 1)
        .await
        .expect("seed");
    sqlx::query("UPDATE mapi_gid_counter SET next_gid = ?1 WHERE owner = ?2")
        .bind((1i64 << 48) - 1)
        .bind("u@example.com")
        .execute(storage.pool())
        .await
        .expect("force the counter to the top");
    let state = MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    )
    .with_storage(storage);
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    let mut body = vec![0x7F, 0, 0];
    body.extend_from_slice(&10u32.to_le_bytes());
    let out = dispatch_ctx(&state, &sid, &body).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::NotEnoughMemory,
        "permanent exhaustion is typed"
    );
}

// ---- PR #2119 review hardening: table/stream/restriction bounds ----

fn table_for_test(is_hierarchy: bool, row_ids: &[u64], cursor: u64) -> Handle {
    Handle::Table {
        kind: FolderKind::Mail,
        parent_handle: -1,
        parent_backend_id: "mbx".into(),
        is_hierarchy,
        is_contents: !is_hierarchy,
        column_set: Vec::new(),
        rows: row_ids
            .iter()
            .map(|id| crate::mapi::session::TableRow {
                row_id: *id,
                cells: Vec::new(),
                source: None,
            })
            .collect(),
        window_start: 0,
        page_source: None,
        cursor: usize::try_from(cursor).unwrap_or(0),
        total: row_ids.len() as u64,
        restriction: crate::mapi::restrict::SRestriction::default(),
        sort_orders: Vec::new(),
        next_bookmark: 0,
        collapse_state: Vec::new(),
    }
}

/// §3.2.5.6: the gateway builds tables synchronously, so there is never an
/// asynchronous operation to abort. `Success` would claim one was aborted.
#[tokio::test]
async fn abort_on_a_synchronous_table_reports_unable_to_abort() {
    let (state, sid) = state_with_session();
    state
        .sessions
        .with_session_mut(&sid, |s| s.set_handle(5, table_for_test(false, &[1, 2], 0)));
    let out = dispatch(&state, &sid, &[0x38, 0, 5]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::UnableToAbort);
}

#[tokio::test]
async fn abort_on_a_non_table_handle_is_not_supported() {
    let (state, sid) = state_with_session();
    let out = dispatch(&state, &sid, &[0x38, 0, 5]).await;
    assert_eq!(rop_rv(&out), RopErrorCode::NoSupport);
}

/// §3.2.5.17/§3.2.5.18: ExpandRow/CollapseRow are CONTENTS-table operations.
/// A hierarchy table has no categories, so the ROP must be refused rather
/// than answered `Success` without doing anything.
#[tokio::test]
async fn expand_and_collapse_row_reject_a_hierarchy_table() {
    let (state, sid) = state_with_session();
    state
        .sessions
        .with_session_mut(&sid, |s| s.set_handle(5, table_for_test(true, &[1, 2], 0)));
    let mut expand = vec![0x59, 0, 5, 0xFF, 0xFF];
    expand.extend_from_slice(&0u64.to_le_bytes());
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &expand).await),
        RopErrorCode::NoSupport
    );
    let mut collapse = vec![0x5A, 0, 5];
    collapse.extend_from_slice(&0u64.to_le_bytes());
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &collapse).await),
        RopErrorCode::NoSupport
    );
}

/// §3.2.5.20: restoring a collapse state moves the table cursor to the
/// preserved row and returns that row's bookmark.
#[tokio::test]
async fn set_collapse_state_moves_the_cursor_to_the_preserved_row() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(5, table_for_test(false, &[10, 20, 30], 0))
    });
    let mut st = vec![1u8];
    st.extend_from_slice(&30u64.to_le_bytes());
    st.extend_from_slice(&0u32.to_le_bytes());
    st.extend_from_slice(&0u16.to_le_bytes());
    let mut body = vec![0x6C, 0, 5];
    body.extend_from_slice(&u16::try_from(st.len()).unwrap_or(0).to_le_bytes());
    body.extend_from_slice(&st);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    let cursor = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(5) {
            Some(Handle::Table { cursor, .. }) => Some(*cursor),
            _ => None,
        })
        .flatten()
        .expect("cursor");
    assert_eq!(cursor, 2, "the cursor lands on the preserved row");
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 4, "4-byte bookmark");
    assert_eq!(
        u32::from_le_bytes([out[8], out[9], out[10], out[11]]),
        30,
        "the bookmark names the preserved row"
    );
}

/// [MS-OXCTABL] §3.2.5.19/§3.2.5.20: a collapse state is only valid on a
/// CONTENTS table. A hierarchy table must answer `ecNotSupported`, not store
/// a state or move its cursor.
#[tokio::test]
async fn collapse_state_is_rejected_on_a_non_contents_table() {
    let (state, sid) = state_with_session();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(5, table_for_test(true, &[10, 20], 0))
    });
    // SetCollapseState.
    let st = [1u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut set = vec![0x6C, 0, 5];
    set.extend_from_slice(&u16::try_from(st.len()).unwrap_or(0).to_le_bytes());
    set.extend_from_slice(&st);
    let out = dispatch(&state, &sid, &set).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::NoSupport,
        "SetCollapseState on a hierarchy table is ecNotSupported"
    );
    // GetCollapseState: RowId(8) + RowInstanceNumber(4).
    let get = [0x6B, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let out = dispatch(&state, &sid, &get).await;
    assert_eq!(
        rop_rv(&out),
        RopErrorCode::NoSupport,
        "GetCollapseState on a hierarchy table is ecNotSupported"
    );
    let cursor = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(5) {
            Some(Handle::Table { cursor, .. }) => Some(*cursor),
            _ => None,
        })
        .flatten()
        .expect("cursor");
    assert_eq!(cursor, 0, "a rejected state must not move the cursor");
}

/// A declared payload length shorter than the bytes that follow must be
/// rejected: otherwise trailing bytes bypass the size cap and vanish later.
#[test]
fn collapse_state_rejects_a_short_declared_payload_length() {
    let mut st = vec![1u8];
    st.extend_from_slice(&7u64.to_le_bytes());
    st.extend_from_slice(&0u32.to_le_bytes());
    st.extend_from_slice(&0u16.to_le_bytes());
    st.push(0xAA);
    assert!(super::decode_collapse_state(&st).is_none());
}

/// Opening a client-created search folder by its folder id must return the
/// search folder, not `NotFound`: the id is client-visible in the hierarchy.
#[tokio::test]
async fn open_folder_resolves_a_client_search_folder_fid() {
    let (state, sid) = state_with_session();
    let mut create = vec![0x1C, 0, 3, 7, 2, 0, 0, 0];
    create.extend_from_slice(b"Search\0");
    create.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &create).await),
        RopErrorCode::Success
    );
    let fid = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(7) {
            Some(Handle::SearchFolder { folder_id, .. }) => Some(*folder_id),
            _ => None,
        })
        .flatten()
        .expect("fid");
    // A SECOND search folder proves the open resolves the REQUESTED fid rather
    // than the first search folder it happens to find.
    let mut create2 = vec![0x1C, 0, 3, 6, 2, 0, 0, 0];
    create2.extend_from_slice(b"Other\0");
    create2.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &create2).await),
        RopErrorCode::Success
    );
    let fid2 = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(6) {
            Some(Handle::SearchFolder { folder_id, .. }) => Some(*folder_id),
            _ => None,
        })
        .flatten()
        .expect("second fid");
    assert_ne!(fid, fid2, "the two search folders have distinct fids");
    let mut open = vec![0x02, 0, 0, 8];
    open.extend_from_slice(&fid2.to_le_bytes());
    open.push(0);
    assert_eq!(
        rop_rv(&dispatch(&state, &sid, &open).await),
        RopErrorCode::Success
    );
    let opened = state
        .sessions
        .with_session_mut(&sid, |s| match s.handle_mut(8) {
            Some(Handle::SearchFolder { folder_id, .. }) => Some(*folder_id),
            _ => None,
        })
        .flatten();
    assert_eq!(
        opened,
        Some(fid2),
        "the opened handle must be the REQUESTED search folder, not the first one"
    );
}

/// A categorized `RopSortTable` (CategoryCount/ExpandedCount != 0) must be
/// rejected BEFORE the table is touched: the gateway builds no category rows,
/// so acknowledging it would leave the client unable to expand/collapse.
#[tokio::test]
async fn sort_table_rejects_a_categorized_sort() {
    let (state, sid) = state_with_session();
    let tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_INTEGER32,
        0x0017, // PR_IMPORTANCE
    );
    let cs = vec![tag];
    let mk_row = |i: i32| crate::mapi::session::TableRow {
        row_id: i as u64,
        cells: vec![crate::mapi::data::PropertyValue::Integer32(i)],
        source: None,
    };
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            9,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs.clone(),
                rows: vec![mk_row(1), mk_row(5), mk_row(3)],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 3,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });

    // SortTable: RopId(0x13) · LogonId(0) · InHandle(9) · SortTableFlags(0) ·
    // SortOrderCount(1) · CategoryCount(1) · ExpandedCount(0) · SortOrder.
    let mut body = vec![0x13, 0, 9, 0, 1, 0, 1, 0, 0, 0];
    let mut tagb = Vec::new();
    tag.encode(&mut tagb);
    body.extend_from_slice(&tagb);
    body.push(0x01);
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::NoSupport);

    // The table is untouched: a subsequent QueryRows returns the ORIGINAL
    // ascending order 1,5,3 (a rejected sort must not reorder anything).
    let qr = dispatch(&state, &sid, &[0x15, 0, 9, 0, 0, 3, 0]).await;
    assert_eq!(u16::from_le_bytes([qr[7], qr[8]]), 3);
    let vals: Vec<i32> = (0..3)
        .map(|i| {
            let base = 9 + i * 5;
            i32::from_le_bytes([qr[base + 1], qr[base + 2], qr[base + 3], qr[base + 4]])
        })
        .collect();
    assert_eq!(vals, vec![1, 5, 3]);
}

/// A flat `RopSortTable` may only use `Order` 0x00 (ascending) or 0x01
/// (descending) ([MS-OXCDATA] §2.13.1). 0x04 (maximum-category) and undefined
/// values are rejected BEFORE the table is touched, never treated as ascending.
#[tokio::test]
async fn sort_table_rejects_an_invalid_order_byte() {
    let (state, sid) = state_with_session();
    let tag = crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_INTEGER32,
        0x0017, // PR_IMPORTANCE
    );
    let cs = vec![tag];
    let mk_row = |i: i32| crate::mapi::session::TableRow {
        row_id: i as u64,
        cells: vec![crate::mapi::data::PropertyValue::Integer32(i)],
        source: None,
    };
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            9,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs.clone(),
                rows: vec![mk_row(1), mk_row(5), mk_row(3)],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 3,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });
    // SortTable: RopId(0x13) · LogonId(0) · InHandle(9) · SortTableFlags(0) ·
    // SortOrderCount(1) · CategoryCount(0) · ExpandedCount(0) · SortOrder.
    let mut body = vec![0x13, 0, 9, 0, 1, 0, 0, 0, 0, 0];
    let mut tagb = Vec::new();
    tag.encode(&mut tagb);
    body.extend_from_slice(&tagb);
    body.push(0x04); // maximum-category: invalid for a flat sort
    let out = dispatch(&state, &sid, &body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::NoSupport);
    // The table keeps its original order (a rejected sort reorders nothing).
    let qr = dispatch(&state, &sid, &[0x15, 0, 9, 0, 0, 3, 0]).await;
    let vals: Vec<i32> = (0..3)
        .map(|i| {
            let base = 9 + i * 5;
            i32::from_le_bytes([qr[base + 1], qr[base + 2], qr[base + 3], qr[base + 4]])
        })
        .collect();
    assert_eq!(vals, vec![1, 5, 3]);
}

/// `RopGetPropertiesAll` must pick the tag set by HANDLE KIND: a Folder handle
/// gets the folder columns (`PR_DISPLAY_NAME`/`PR_CONTAINER_CLASS`), which the
/// message set omits. A handle-agnostic message set silently drops the folder
/// name Outlook shows.
#[test]
fn get_properties_all_uses_the_folder_tag_set_for_a_folder_handle() {
    let folder = crate::mapi::session::Handle::Folder {
        backend_id: "mbx".into(),
        kind: FolderKind::Mail,
    };
    let ids: Vec<u16> = super::properties_all_tags(&folder)
        .iter()
        .map(|t| t.property_id)
        .collect();
    assert!(ids.contains(&0x3001), "a folder exposes PR_DISPLAY_NAME");
    assert!(ids.contains(&0x3613), "a folder exposes PR_CONTAINER_CLASS");
    let message = crate::mapi::session::Handle::Message {
        backend_id: "m".into(),
        mailbox_id: "mbx".into(),
        kind: FolderKind::Mail,
        is_new: false,
    };
    let msg_ids: Vec<u16> = super::properties_all_tags(&message)
        .iter()
        .map(|t| t.property_id)
        .collect();
    assert!(
        !msg_ids.contains(&0x3613),
        "the message set must not carry PR_CONTAINER_CLASS"
    );
}

/// [MS-OXCFXICS] §2.2.3.1.1.3.1: `MessageIdCount` MUST be > 0. An empty
/// selection is a typed error, not "all messages in the view".
#[tokio::test]
async fn fast_transfer_source_copy_messages_rejects_an_empty_selection() {
    let (state, sid) = state_with_session();
    install_mail_table_with_subject(&state, &sid, 5);
    // MessageIdCount(0) · CopyFlags(0) · SendOptions(0).
    let copy_body: Vec<u8> = vec![0x4B, 0, 5, 6, 0, 0, 0, 0];
    let out = dispatch(&state, &sid, &copy_body).await;
    assert_eq!(out[0], 0x4B);
    assert_eq!(rop_rv(&out), RopErrorCode::InvalidParameter);
    // No source handle was installed.
    let snap = state.sessions.get(&sid).expect("session");
    assert!(
        !snap.handles.contains_key(&6),
        "no stream for an empty selection"
    );
}

/// A first row larger than the remaining Execute budget must NOT be appended
/// (that would drop the ROP-continuation suffix); it is a typed error and the
/// cursor does not advance.
#[tokio::test]
async fn query_rows_rejects_a_first_row_larger_than_the_budget() {
    let (state, sid) = state_with_session();
    let subject = "x".repeat(500);
    let cs = vec![crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING,
        0x0037, // PR_SUBJECT
    )];
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            5,
            crate::mapi::session::Handle::Table {
                is_hierarchy: false,
                is_contents: true,
                kind: FolderKind::Mail,
                parent_handle: -1,
                parent_backend_id: "I".into(),
                column_set: cs,
                rows: vec![crate::mapi::session::TableRow {
                    row_id: 1,
                    cells: vec![crate::mapi::data::PropertyValue::String(subject)],
                    source: None,
                }],
                window_start: 0,
                page_source: None,
                cursor: 0,
                total: 1,
                restriction: crate::mapi::restrict::SRestriction::default(),
                sort_orders: Vec::new(),
                next_bookmark: 0,
                collapse_state: Vec::new(),
            },
        );
    });
    // QueryRows(1) with a 100-byte budget: the ~1 KB row cannot fit.
    let body = [0x15u8, 0, 5, 0, 0, 1, 0];
    let out = dispatch_budgeted(&state, &sid, &body, 100).await;
    assert_eq!(rop_rv(&out), RopErrorCode::NotEnoughMemory);
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&5) {
        Some(crate::mapi::session::Handle::Table { cursor, .. }) => {
            assert_eq!(
                *cursor, 0,
                "an oversized first row must not advance the cursor"
            );
        }
        other => panic!("expected Table, got {other:?}"),
    }
}

/// The GetBuffer response reserves its FULL 15-byte fixed header. A budget of
/// exactly 15 leaves zero bytes for the transfer buffer (the old 14-byte
/// reservation overshot by one).
#[tokio::test]
async fn get_buffer_reserves_its_full_fifteen_byte_header() {
    let (state, sid) = state_with_session();
    install_mail_table_with_subject(&state, &sid, 5);
    let mid = crate::mapi::store::message_id_from_jmap("M1");
    let mut copy_body: Vec<u8> = vec![0x4B, 0, 5, 6, 1, 0];
    copy_body.extend_from_slice(&mid.to_le_bytes());
    copy_body.extend_from_slice(&[0, 0]);
    let out = dispatch(&state, &sid, &copy_body).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);

    // GetBuffer with a 15-byte remaining budget: only the fixed header fits.
    let gb = vec![0x4E, 0, 6, 0xFF, 0xFF, 0];
    let out = dispatch_budgeted(&state, &sid, &gb, 15).await;
    assert_eq!(rop_rv(&out), RopErrorCode::Success);
    assert_eq!(out.len(), 15, "the 15-byte header fills the budget exactly");
    assert_eq!(
        u16::from_le_bytes([out[13], out[14]]),
        0,
        "no transfer buffer may be returned past the budget"
    );
}

/// [MS-OXCFOLD] §2.2.1.5.2: `RopGetSearchCriteria` reports the STATE of the
/// search. A never-run / STOPped search is state 0; an initial population that
/// is in flight is `SEARCH_RUNNING` (NOT `SEARCH_COMPLETE`); a completed
/// population is `SEARCH_COMPLETE` (even with zero matches) and never RUNNING.
#[test]
fn search_state_reports_running_while_population_is_in_flight() {
    assert_eq!(super::search_state_flags(false, false, 0), 0);
    let running = super::search_state_flags(false, true, 0);
    assert_eq!(
        running & super::SEARCH_STATE_RUNNING,
        super::SEARCH_STATE_RUNNING
    );
    assert_eq!(running & super::SEARCH_STATE_COMPLETE, 0);
    let done = super::search_state_flags(true, false, 0);
    assert_eq!(
        done & super::SEARCH_STATE_COMPLETE,
        super::SEARCH_STATE_COMPLETE
    );
    assert_eq!(done & super::SEARCH_STATE_RUNNING, 0);
    let echoed = super::search_state_flags(
        true,
        false,
        super::SEARCH_FLAG_RECURSIVE | super::SEARCH_FLAG_STATIC,
    );
    assert_eq!(
        echoed & super::SEARCH_STATE_RECURSIVE,
        super::SEARCH_STATE_RECURSIVE
    );
    assert_eq!(
        echoed & super::SEARCH_STATE_STATIC,
        super::SEARCH_STATE_STATIC
    );
}

/// Stub JMAP hierarchy endpoint for the permission-table and open-message
/// fail-closed tests. `fail` makes every API call a 500 so a swallowed backend
/// error would show up as an empty table / a false `NotFound`.
#[derive(Clone)]
struct HierarchyStubCtl {
    base: String,
    fail: bool,
    share_with: Option<serde_json::Value>,
    /// Simulate a server that CLAMPS an unpaged `Mailbox/query` to a prefix
    /// while honouring `position`/`limit` for a paged walk.
    prefix_on_unpaged: bool,
    /// Number of JMAP API POSTs the stub received. A test that expects a
    /// backend FAILURE asserts this is non-zero, so an earlier failure (e.g. a
    /// session lookup) cannot masquerade as the branch under test.
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

async fn hierarchy_stub_session(
    axum::Extension(ctl): axum::Extension<HierarchyStubCtl>,
) -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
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

async fn hierarchy_stub_api(
    axum::Extension(ctl): axum::Extension<HierarchyStubCtl>,
    body: String,
) -> axum::response::Response {
    ctl.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if ctl.fail {
        return axum::response::Response::builder()
            .status(500)
            .body(axum::body::Body::from("backend down"))
            .expect("500 response");
    }
    let req: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    let mut responses = Vec::new();
    let mut last_query_ids: Vec<String> = Vec::new();
    for call in req
        .get("methodCalls")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
        let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
        let result = match name {
            "Mailbox/query" => {
                let args = call.get(1).cloned().unwrap_or(serde_json::Value::Null);
                if ctl.prefix_on_unpaged {
                    let all = ["mbx", "mbx2", "mbx3"];
                    let limit = args.get("limit").and_then(|v| v.as_u64());
                    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                    let ids: Vec<&str> = match limit {
                        Some(limit) => {
                            let start = usize::try_from(position).unwrap_or(0).min(all.len());
                            let end = start
                                .saturating_add(usize::try_from(limit).unwrap_or(0))
                                .min(all.len());
                            all[start..end].to_vec()
                        }
                        // Unpaged: a server-clamped prefix, not the full set.
                        None => all[..1].to_vec(),
                    };
                    last_query_ids = ids.iter().map(|id| (*id).to_string()).collect();
                    serde_json::json!({"accountId":"a","ids":ids,"total":all.len()})
                } else {
                    last_query_ids = vec!["mbx".to_string()];
                    serde_json::json!({"accountId":"a","ids":["mbx"],"total":1})
                }
            }
            "Mailbox/get" => {
                let list: Vec<serde_json::Value> = last_query_ids
                    .iter()
                    .map(|id| {
                        serde_json::json!({
                            "id": id,
                            "name": if id == "mbx" { "Inbox" } else { id },
                            "shareWith": ctl.share_with.clone()
                        })
                    })
                    .collect();
                serde_json::json!({"accountId":"a","state":"m1","list":list})
            }
            "Email/query" => serde_json::json!({"accountId":"a","ids":[],"total":0}),
            _ => serde_json::json!({"accountId":"a"}),
        };
        responses.push(serde_json::json!([name, result, cid]));
    }
    let resp = serde_json::json!({"methodResponses": responses, "sessionState": "s"});
    axum::response::Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&resp).expect("json"),
        ))
        .expect("200 response")
}

async fn spawn_hierarchy_stub(fail: bool, share_with: Option<serde_json::Value>) -> String {
    spawn_hierarchy_stub_counted(fail, share_with).await.0
}

/// Like [`spawn_hierarchy_stub`], but also returns a counter of API POSTs so a
/// test can prove the backend was actually reached.
async fn spawn_hierarchy_stub_counted(
    fail: bool,
    share_with: Option<serde_json::Value>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    spawn_hierarchy_stub_full(fail, share_with, false).await
}

/// Like [`spawn_hierarchy_stub_counted`], but `prefix_on_unpaged` makes an
/// unpaged `Mailbox/query` return only its first id while a paged walk returns
/// the whole set.
async fn spawn_hierarchy_stub_full(
    fail: bool,
    share_with: Option<serde_json::Value>,
    prefix_on_unpaged: bool,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use axum::routing::{get, post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("addr").port()
    );
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ctl = HierarchyStubCtl {
        base: base.clone(),
        fail,
        share_with,
        prefix_on_unpaged,
        calls: calls.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(hierarchy_stub_session))
        .route("/", post(hierarchy_stub_api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (base, calls)
}

fn mapi_state_with_jmap(base: &str) -> MapiState {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.to_string();
    cfg.email_enabled = true;
    MapiState::new(
        cfg,
        std::sync::Arc::new(AuthVerifier::new(&Config::default())),
    )
}

async fn dispatch_with_jmap(
    state: &MapiState,
    sid: &uuid::Uuid,
    body: &[u8],
    jmap: &crate::jmap::JmapClient,
) -> Vec<u8> {
    let mut cur = Buf::new(body);
    cur.take_u8().ok();
    let mut out = Vec::new();
    let snap = state.sessions.get(sid).expect("session");
    let password = secrecy::SecretString::from("pw");
    execute_one_rop(
        RopId::from_u8(body[0]),
        &mut cur,
        &mut out,
        &RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: Some(jmap),
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: Some(&password),
            logon_id: 0,
            budget: super::MAX_EXECUTE_RESPONSE_BYTES,
            subscription_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        },
    )
    .await
    .expect("dispatch");
    out
}

fn install_mail_folder_handle(state: &MapiState, sid: &uuid::Uuid, idx: u8, backend: &str) {
    state.sessions.with_session_mut(sid, |s| {
        s.set_handle(
            idx,
            Handle::Folder {
                backend_id: backend.into(),
                kind: FolderKind::Mail,
            },
        );
    });
}

fn response_code(out: &[u8]) -> RopErrorCode {
    assert!(out.len() >= 6, "a ROP response is at least 6 bytes");
    RopErrorCode::from_u32(u32::from_le_bytes([out[2], out[3], out[4], out[5]]))
}

#[tokio::test]
async fn permission_table_backend_failure_is_disk_error_not_empty() {
    let (base, calls) = spawn_hierarchy_stub_counted(true, None).await;
    let state = mapi_state_with_jmap(&base);
    let jmap = crate::jmap::JmapClient::new(&base).expect("client");
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    install_mail_folder_handle(&state, &sid, 3, "mbx");

    // RopId 0x3E · LogonId · InputHandleIndex · OutputHandleIndex · TableFlags.
    let body = vec![0x3E, 0, 3, 9, 0];
    let out = dispatch_with_jmap(&state, &sid, &body, &jmap).await;
    assert_eq!(
        response_code(&out),
        RopErrorCode::DiskError,
        "a hierarchy outage must not be reported as an empty permission table"
    );
    assert_eq!(out.len(), 6, "failure is the 6-byte ROP error envelope");
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the failing backend must have been reached, not short-circuited earlier"
    );
}

#[tokio::test]
async fn permission_table_without_sharing_is_a_valid_empty_table() {
    let base = spawn_hierarchy_stub(false, None).await;
    let state = mapi_state_with_jmap(&base);
    let jmap = crate::jmap::JmapClient::new(&base).expect("client");
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    install_mail_folder_handle(&state, &sid, 3, "mbx");

    let body = vec![0x3E, 0, 3, 9, 0];
    let out = dispatch_with_jmap(&state, &sid, &body, &jmap).await;
    assert_eq!(response_code(&out), RopErrorCode::Success);
    assert_eq!(
        u32::from_le_bytes([out[6], out[7], out[8], out[9]]),
        0,
        "a mailbox with no sharing entries has an empty (valid) table"
    );
}

/// A folder handle can name a mailbox that is NOT in the prefix an unpaged
/// `Mailbox/query` returns (the server may clamp `limit`, RFC 8620 §5.5), e.g.
/// the mailbox `RopCreateFolder` just created. The permission table must walk
/// the COMPLETE hierarchy (`query_all_mailboxes`) before treating a miss as a
/// vanished mailbox; otherwise a valid, unshared folder answers `DiskError`
/// forever and the client cannot read its (empty) sharing list.
///
/// Mutation caught: using the unpaged `query_mailboxes` in the permission table
/// (the pre-fix code), which returns only the first id here.
#[tokio::test]
async fn permission_table_finds_a_mailbox_outside_the_unpaged_query_prefix() {
    let (base, _calls) = spawn_hierarchy_stub_full(false, None, true).await;
    let state = mapi_state_with_jmap(&base);
    let jmap = crate::jmap::JmapClient::new(&base).expect("client");
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    // "mbx3" is absent from the unpaged prefix but present in the full walk.
    install_mail_folder_handle(&state, &sid, 3, "mbx3");

    let body = vec![0x3E, 0, 3, 9, 0];
    let out = dispatch_with_jmap(&state, &sid, &body, &jmap).await;
    assert_eq!(
        response_code(&out),
        RopErrorCode::Success,
        "a valid mailbox outside the unpaged prefix must open an empty table, not DiskError"
    );
    assert_eq!(
        u32::from_le_bytes([out[6], out[7], out[8], out[9]]),
        0,
        "the unshared mailbox has an empty (valid) table"
    );
}

#[tokio::test]
async fn open_message_backend_failure_is_retryable_not_not_found() {
    let (base, calls) = spawn_hierarchy_stub_counted(true, None).await;
    let state = mapi_state_with_jmap(&base);
    let jmap = crate::jmap::JmapClient::new(&base).expect("client");
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    // A consumed contents table: no cached row source, so resolution must page
    // the parent mailbox through Email/query.
    install_empty_table(&state, &sid, 5);
    let mut body = vec![RopId::ROP_OPEN_MESSAGE.to_u8()];
    crate::mapi::rops::RopOpenMessageRequest {
        logon_id: 0,
        input_handle_index: 5,
        output_handle_index: 9,
        folder_id: 0,
        message_id: 0x1234_5678,
        open_mode_flags: 0,
    }
    .encode(&mut body);
    let out = dispatch_with_jmap(&state, &sid, &body, &jmap).await;
    assert_eq!(
        response_code(&out),
        RopErrorCode::DiskError,
        "a failed Email/query must be retryable, not a false NotFound"
    );
    assert!(
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the failing Email/query must have been reached, not short-circuited earlier"
    );
}

#[tokio::test]
async fn open_message_missing_id_is_not_found() {
    let base = spawn_hierarchy_stub(false, None).await;
    let state = mapi_state_with_jmap(&base);
    let jmap = crate::jmap::JmapClient::new(&base).expect("client");
    let sid = state
        .sessions
        .create(crate::mapi::session::SessionPrincipal {
            email: "u@example.com".into(),
            basic_auth: true,
        });
    install_empty_table(&state, &sid, 5);
    let mut body = vec![RopId::ROP_OPEN_MESSAGE.to_u8()];
    crate::mapi::rops::RopOpenMessageRequest {
        logon_id: 0,
        input_handle_index: 5,
        output_handle_index: 9,
        folder_id: 0,
        message_id: 0x1234_5678,
        open_mode_flags: 0,
    }
    .encode(&mut body);
    let out = dispatch_with_jmap(&state, &sid, &body, &jmap).await;
    assert_eq!(
        response_code(&out),
        RopErrorCode::NotFound,
        "an id absent from a successful query is genuinely not found"
    );
}
