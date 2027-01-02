use super::{
    AUTHORIZATION_URI, AppState, Arc, AttachmentFetchOutcome, BASE64, Bytes,
    EXCHANGE_ACTIVESYNC_CLIENT_ID, EasRequest, EmailSyncCtx, EmailSyncRequestCtx, EmailSyncRoute,
    Engine, FolderCmdCtx, HashMap, HashSet, HeaderMap, HeaderValue, Instant, ItemOperationsCtx,
    JmapClient, KEYWORD_SCAN_MAX_PAGES, KEYWORD_SCAN_PAGE, KeywordScanCtx, LocalContentKind,
    LocalContentSyncCtx, MAX_CLIENT_ID_CHARS, MAX_PING_DEVICE_ID_LEN, MAX_PING_DEVICES_PER_OWNER,
    Method, PING_CACHE, PING_CACHE_TTL, PING_IN_FLIGHT, PendingEmailOp, PingCacheEntry, PingFolder,
    PingFolderKind, PingInvocation, Query, Response, SYNC_RESPONSE_PREFIX, SYNC_RESPONSE_SUFFIX,
    SecretString, State, StatusCode, StdDuration, SyncCollection, SyncCtx, TRUSTED_ISSUERS, Wbxml,
    active_user_emails, calendar_attachment_outcome, classify_query_change_ops, collapse_email_ops,
    count_sync_commands, decode_request_body, descendant_mailboxes_deepest_first,
    eas_provision_doc_xml, eas_supports_server_error_retry, effective_ping_heartbeat,
    effective_sync_window, extract_all_tag_blocks, extract_body_for_multipart,
    extract_first_tag_text, extract_inner_collection, handle, handle_email_delta_sync,
    handle_email_initial_sync, handle_email_sync, handle_folder_create, handle_folder_sync,
    handle_get_hierarchy, handle_get_item_estimate, handle_item_operations,
    handle_local_content_sync, handle_meeting_response, handle_move_items, handle_ping,
    handle_search, handle_settings, handle_sync_collections, header,
    item_operations_sticky_options, ledger_client_id, multipart_item_operations_response,
    multipart_requested, oof_audience_from_oof_messages, options_response, parse_basic_auth,
    parse_global_window_size, parse_item_operations_byte_range,
    parse_item_operations_empty_folders, parse_item_operations_fetches,
    parse_item_operations_moves, parse_request, parse_search_request, parse_sync_collections,
    ping_cache_lookup, ping_cache_store, ping_device_key_part, policy_key_accepted, push_base64,
    render_attachment_properties, route_email_sync, scan_email_keyword_changes,
    scoped_collection_id, search_response_envelope, sendmail_client_id, timeout, unauth_response,
    wbxml_body, xml_escape, xml_or_wbxml_response,
};
use axum::http::header::WWW_AUTHENTICATE;

#[test]
fn test_unauth_response_includes_bearer_and_basic() {
    let resp = unauth_response("test-req-1");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let www_auth_values: Vec<&str> = resp
        .headers()
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .map(|v| v.to_str().unwrap_or(""))
        .collect();

    let has_basic = www_auth_values.iter().any(|v| v.starts_with("Basic "));
    let has_bearer = www_auth_values.iter().any(|v| v.starts_with("Bearer "));

    assert!(has_basic, "WWW-Authenticate must include Basic scheme");
    assert!(
        has_bearer,
        "WWW-Authenticate must include Bearer scheme for AutoDetect compatibility"
    );
}

/// quick-xml emits a separate text event around every character reference,
/// so trimming PER EVENT would delete the spaces that surround an entity.
/// Only the finished value's boundaries may be trimmed.
#[test]
fn extract_first_tag_text_keeps_spaces_around_entities() {
    let xml = "<SyncKey>  abc &amp; def  </SyncKey>";
    assert_eq!(
        extract_first_tag_text(xml, b"SyncKey").as_deref(),
        Some("abc & def")
    );
    // Interior whitespace and line breaks survive; the edges are trimmed.
    let multiline = "<Body>\n  line one\n  line two\n</Body>";
    assert_eq!(
        extract_first_tag_text(multiline, b"Body").as_deref(),
        Some("line one\n  line two")
    );
}

/// C6: `extract_all_tag_blocks` keeps its exact (non-nesting-aware,
/// inner-text, lossy-UTF-8) semantics after the `memchr::memmem` rewrite.
#[test]
fn extract_all_tag_blocks_keeps_inner_text_and_first_close() {
    // Inner text only, one entry per block, in document order.
    let xml = "<OofMessage><Enabled>1</Enabled></OofMessage>\
                   <OofMessage><Enabled>0</Enabled></OofMessage>";
    assert_eq!(
        extract_all_tag_blocks(xml, b"OofMessage"),
        vec![
            "<Enabled>1</Enabled>".to_string(),
            "<Enabled>0</Enabled>".to_string()
        ]
    );
    // NOT nesting-aware: the first `</R>` closes the block, so the nested
    // open tag is part of the returned text.
    let nested = "<R><R>x</R>y</R>";
    assert_eq!(
        extract_all_tag_blocks(nested, b"R"),
        vec!["<R>x".to_string()]
    );
    // A block with no close tag ends the scan; earlier blocks survive.
    let unclosed = "<R>a</R><R>b";
    assert_eq!(
        extract_all_tag_blocks(unclosed, b"R"),
        vec!["a".to_string()]
    );
    // Verbatim bytes, entities NOT resolved (unlike the text helpers).
    assert_eq!(
        extract_all_tag_blocks("<R>a &amp; b</R>", b"R"),
        vec!["a &amp; b".to_string()]
    );
    // Invalid UTF-8 is replaced, not dropped.
    assert_eq!(
        extract_all_tag_blocks("<R>\u{FFFD}</R>", b"R"),
        vec!["\u{FFFD}".to_string()]
    );
    assert!(extract_all_tag_blocks("<R/>", b"R").is_empty());
    assert!(extract_all_tag_blocks("", b"R").is_empty());
    // A long body with many blocks: every block is found, in order.
    let body: String = (0..200).map(|i| format!("<R>{i}</R>")).collect();
    let blocks = extract_all_tag_blocks(&body, b"R");
    assert_eq!(blocks.len(), 200);
    assert_eq!(blocks[0], "0");
    assert_eq!(blocks[199], "199");
}

#[test]
fn test_unauth_response_bearer_contains_exchange_client_id() {
    let resp = unauth_response("test-req-2");

    let bearer_value = resp
        .headers()
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            if s.starts_with("Bearer ") {
                Some(s.to_string())
            } else {
                None
            }
        });

    let bearer = bearer_value.expect("Bearer WWW-Authenticate header must be present");
    assert!(
        bearer.contains(EXCHANGE_ACTIVESYNC_CLIENT_ID),
        "Bearer header must contain Exchange ActiveSync client_id, got: {}",
        bearer
    );
}

#[test]
fn test_unauth_response_basic_realm() {
    let resp = unauth_response("test-req-3");

    let basic_value = resp
        .headers()
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .find_map(|v| {
            let s = v.to_str().ok()?;
            if s.starts_with("Basic ") {
                Some(s.to_string())
            } else {
                None
            }
        });

    let basic = basic_value.expect("Basic WWW-Authenticate header must be present");
    assert!(
        basic.contains("realm=\"Microsoft-Server-ActiveSync\""),
        "Basic header must contain correct realm, got: {}",
        basic
    );
}

#[test]
fn test_unauth_response_includes_ms_server_activesync_header() {
    let resp = unauth_response("test-req-4");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let ms_header = resp
        .headers()
        .get("MS-Server-ActiveSync")
        .expect("MS-Server-ActiveSync header must be present");
    assert_eq!(ms_header, "16.1");
}

#[test]
fn test_bearer_challenge_constants_are_well_known() {
    // Per MS-XOAUTH §4.1, these values must never change — they
    // are the identifiers that Exchange Server and AutoDetect expect.
    assert_eq!(
        EXCHANGE_ACTIVESYNC_CLIENT_ID,
        "00000002-0000-0ff1-ce00-000000000000"
    );
    assert_eq!(TRUSTED_ISSUERS, "00000001-0001-0000-c000-000000000000@*");
    assert_eq!(
        AUTHORIZATION_URI,
        "https://login.microsoftonline.com/common/oauth2/authorize"
    );
}

#[test]
fn test_parse_basic_auth_rejects_bearer() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer eyJ0eXAiOiJKV1QiLCJhbGciOiJSUzI1NiIsIng1dCI6Ik1rcE..."),
    );
    assert!(
        parse_basic_auth(&headers).is_none(),
        "parse_basic_auth must reject Bearer auth — the gateway only supports Basic"
    );
}

#[test]
fn test_parse_basic_auth_accepts_basic() {
    let mut headers = HeaderMap::new();
    // Base64("user:pass") = "dXNlcjpwYXNz"
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Basic dXNlcjpwYXNz"),
    );
    let result = parse_basic_auth(&headers);
    assert!(result.is_some(), "parse_basic_auth must accept Basic auth");
    let (user, _) = result.unwrap();
    assert_eq!(user, "user");
}

#[tokio::test]
async fn test_options_response_includes_protocol_headers() {
    let resp = options_response("test-req-5");
    assert_eq!(resp.status(), StatusCode::OK);

    let allow = resp
        .headers()
        .get("Allow")
        .expect("Allow header must be present");
    assert!(allow.to_str().unwrap().contains("OPTIONS"));
    assert!(allow.to_str().unwrap().contains("POST"));

    let versions = resp
        .headers()
        .get("MS-ASProtocolVersions")
        .expect("MS-ASProtocolVersions must be present");
    let versions_str = versions.to_str().unwrap();
    assert!(versions_str.contains("16.1"));

    let commands = resp
        .headers()
        .get("MS-ASProtocolCommands")
        .expect("MS-ASProtocolCommands must be present");
    let commands_str = commands.to_str().unwrap();
    assert!(commands_str.contains("Sync"));
    assert!(commands_str.contains("FolderSync"));
    assert!(commands_str.contains("Provision"));
}

#[test]
fn test_forwarded_https_enforced_absent_header_passes() {
    let headers = HeaderMap::new();
    assert!(
        crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
        "Missing x-forwarded-proto must pass (direct HTTP access)"
    );
}

#[test]
fn test_forwarded_https_enforced_https_passes() {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    assert!(
        crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
        "x-forwarded-proto: https must pass"
    );
}

#[test]
fn test_forwarded_https_enforced_http_fails() {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
    assert!(
        !crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
        "x-forwarded-proto: http must fail"
    );
}

#[test]
fn test_forwarded_https_cf_visitor_https_passes() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "cf-visitor",
        HeaderValue::from_static(r#"{"scheme":"https"}"#),
    );
    assert!(
        crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
        "cf-visitor https must pass"
    );
}

#[test]
fn test_forwarded_https_cf_visitor_http_fails() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "cf-visitor",
        HeaderValue::from_static(r#"{"scheme":"http"}"#),
    );
    assert!(
        !crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
        "cf-visitor http must fail"
    );
}

#[test]
fn test_forwarded_https_cf_visitor_malformed_fails() {
    let mut headers = HeaderMap::new();
    headers.insert("cf-visitor", HeaderValue::from_static("not-json"));
    assert!(
        !crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
        "malformed cf-visitor must fail"
    );
}

#[test]
fn test_forwarded_https_x_forwarded_proto_whitespace_passes() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-proto",
        HeaderValue::from_str("  https  ").expect("valid header"),
    );
    assert!(
        crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
        "x-forwarded-proto with surrounding whitespace must pass"
    );
}

#[test]
fn test_scoped_collection_id_is_deterministic() {
    let a = scoped_collection_id("1", "device-abc");
    let b = scoped_collection_id("1", "device-abc");
    assert_eq!(a, b, "Same inputs must produce same scoped collection ID");

    let c = scoped_collection_id("1", "device-xyz");
    assert_ne!(
        a, c,
        "Different device IDs must produce different scoped IDs"
    );
}

#[test]
fn test_active_user_emails_plain_username() {
    let emails = active_user_emails("alice", "mail.example.com");
    assert_eq!(emails, vec!["alice@mail.example.com"]);
}

#[test]
fn test_active_user_emails_email_username() {
    // Always uses mail_domain, not the username\'s domain
    let emails = active_user_emails("bob@example.org", "mail.example.com");
    assert_eq!(emails, vec!["bob@mail.example.com"]);
}

#[test]
fn test_active_user_emails_trailing_at() {
    let emails = active_user_emails("carol@", "mail.example.com");
    assert_eq!(emails, vec!["carol@mail.example.com"]);
}

#[test]
fn test_active_user_emails_non_canonical_domain() {
    // Key use-case: user authenticated with wrong domain
    let emails = active_user_emails("contact@exchange.com", "example.com");
    assert_eq!(emails, vec!["contact@example.com"]);
}

#[test]
fn test_parse_sync_collections_multi() {
    // Simulate Android multi-collection Sync: one Calendar, one Email
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:">
  <Collections>
    <Collection>
      <SyncKey>0</SyncKey>
      <CollectionId>1</CollectionId>
      <Class>Calendar</Class>
      <GetChanges>1</GetChanges>
      <WindowSize>25</WindowSize>
      <FilterType>5</FilterType>
    </Collection>
    <Collection>
      <SyncKey>0</SyncKey>
      <CollectionId>2</CollectionId>
      <Class>Email</Class>
      <GetChanges>1</GetChanges>
      <WindowSize>50</WindowSize>
    </Collection>
  </Collections>
</Sync>"#;

    let collections = parse_sync_collections(xml);
    assert_eq!(collections.len(), 2, "Should parse 2 collections");

    assert_eq!(collections[0].class.as_deref(), Some("Calendar"));
    assert_eq!(collections[0].collection_id.as_deref(), Some("1"));
    assert_eq!(collections[0].sync_key.as_deref(), Some("0"));
    assert_eq!(collections[0].window_size, Some(25));
    assert_eq!(collections[0].filter_type, Some(5));
    assert!(collections[0].get_changes);
    // Verify raw XML captured — must only contain Calendar collection content
    assert!(
        collections[0].xml.contains("<Class>Calendar</Class>"),
        "Calendar collection xml should contain Calendar class"
    );
    assert!(
        !collections[0].xml.contains("<Class>Email</Class>"),
        "Calendar collection xml should NOT contain Email class (cross-collection leakage)"
    );

    assert_eq!(collections[1].class.as_deref(), Some("Email"));
    assert_eq!(collections[1].collection_id.as_deref(), Some("2"));
    assert_eq!(collections[1].sync_key.as_deref(), Some("0"));
    assert_eq!(collections[1].window_size, Some(50));
    assert!(collections[1].get_changes);
    // Verify raw XML captured — must only contain Email collection content
    assert!(
        collections[1].xml.contains("<Class>Email</Class>"),
        "Email collection xml should contain Email class"
    );
    assert!(
        !collections[1].xml.contains("<Class>Calendar</Class>"),
        "Email collection xml should NOT contain Calendar class (cross-collection leakage)"
    );
}

#[test]
fn test_parse_sync_collections_single() {
    // Single-collection Sync (older clients)
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:">
  <Collections>
    <Collection>
      <SyncKey>abc123</SyncKey>
      <CollectionId>1</CollectionId>
      <Class>Calendar</Class>
    </Collection>
  </Collections>
</Sync>"#;

    let collections = parse_sync_collections(xml);
    assert_eq!(collections.len(), 1);
    assert_eq!(collections[0].class.as_deref(), Some("Calendar"));
    assert_eq!(collections[0].sync_key.as_deref(), Some("abc123"));
    // GetChanges defaults to true when absent per MS-ASCMD §2.2.3.72
    assert!(
        collections[0].get_changes,
        "GetChanges should default to true when absent"
    );
    // Verify raw XML captured
    assert!(
        collections[0].xml.contains("<SyncKey>abc123</SyncKey>"),
        "Single collection xml should contain its SyncKey"
    );
}

#[test]
fn test_parse_sync_collections_get_changes_default() {
    // When <GetChanges> is absent, it defaults to true per MS-ASCMD §2.2.3.72
    let xml = r#"<Collection><SyncKey>0</SyncKey><CollectionId>1</CollectionId></Collection>"#;
    let collections = parse_sync_collections(xml);
    assert_eq!(collections.len(), 1);
    assert!(
        collections[0].get_changes,
        "GetChanges must default to true"
    );

    // Explicit <GetChanges>0</GetChanges> should set it to false
    let xml_zero = r#"<Collection><SyncKey>0</SyncKey><CollectionId>1</CollectionId><GetChanges>0</GetChanges></Collection>"#;
    let colls = parse_sync_collections(xml_zero);
    assert!(!colls[0].get_changes, "GetChanges=0 must be false");
}

#[test]
fn test_parse_sync_collections_preserves_entity_split_collection_id() {
    // A Type 13 folder named `R&D` has a CalDAV href containing `&`;
    // FolderSync escapes it as `&amp;` on the wire, so quick-xml delivers
    // the value as Text + GeneralRef + Text. The parser must rebuild the
    // COMPLETE decoded id — assigning per event kept only the last segment
    // and the follow-up Sync missed the stored collection (Status 4).
    let server_id = "/cal/user/R&D/";
    let wire = xml_escape(server_id);
    assert!(
        wire.contains("&amp;"),
        "fixture must exercise an entity: {wire}"
    );
    let xml = format!(
        "<Collection><SyncKey>0</SyncKey><CollectionId>{wire}</CollectionId><Class>Calendar</Class></Collection>"
    );
    let collections = parse_sync_collections(&xml);
    assert_eq!(collections.len(), 1);
    assert_eq!(
        collections[0].collection_id.as_deref(),
        Some(server_id),
        "the entity-split id must be reassembled exactly"
    );
    assert_eq!(collections[0].class.as_deref(), Some("Calendar"));
    assert_eq!(collections[0].sync_key.as_deref(), Some("0"));
}

#[test]
fn test_extract_inner_collection() {
    let resp_xml = r#"<?xml version="1.0" encoding="utf-8"?><Sync xmlns="AirSync:"><Collections><Collection><Class>Calendar</Class><SyncKey>new</SyncKey><CollectionId>1</CollectionId><Status>1</Status></Collection></Collections></Sync>"#;
    let inner = extract_inner_collection(resp_xml);
    assert!(inner.contains("<Class>Calendar</Class>"));
    assert!(inner.contains("<SyncKey>new</SyncKey>"));
    assert!(inner.starts_with("<Collection"));
    assert!(inner.ends_with("</Collection>"));
    assert!(
        !inner.contains("<Sync xmlns"),
        "Should not contain outer Sync wrapper"
    );
}

#[test]
fn test_eas_email_collection_id_mapping() {
    use crate::email::eas_collection_id_to_mailbox_role;

    assert_eq!(eas_collection_id_to_mailbox_role("2"), Some("inbox"));
    assert_eq!(eas_collection_id_to_mailbox_role("3"), Some("drafts"));
    assert_eq!(eas_collection_id_to_mailbox_role("4"), Some("trash"));
    assert_eq!(eas_collection_id_to_mailbox_role("5"), Some("sent"));
    assert_eq!(eas_collection_id_to_mailbox_role("6"), None);
    assert_eq!(eas_collection_id_to_mailbox_role("12"), Some("junk"));
    assert_eq!(eas_collection_id_to_mailbox_role("1"), None);
    assert_eq!(eas_collection_id_to_mailbox_role("99"), None);
}

#[test]
fn test_classification_logic_with_class_and_id() {
    use crate::email::is_eas_email_collection_id;

    let test_cases = [
        (Some("Email"), "2", true, false),
        (Some("Email"), "5", true, false),
        (Some("Mail"), "5", true, false),
        (Some("Mail"), "2", true, false),
        (None, "3", true, false),
        (None, "4", true, false),
        (None, "12", true, false),
        (Some("Unknown"), "3", true, false),
        (Some("Calendar"), "1", false, true),
        (None, "1", false, true),
        (Some("Contacts"), "9", false, false),
        (Some("Tasks"), "7", false, false),
    ];

    for (class, collection_id, expect_email, expect_calendar) in test_cases {
        let is_email = match class {
            Some(c) if c.eq_ignore_ascii_case("Email") => true,
            _ => is_eas_email_collection_id(collection_id),
        };
        let is_calendar = match class {
            Some(c) if c.eq_ignore_ascii_case("Calendar") => true,
            _ => collection_id == "1",
        };
        assert_eq!(
            is_email, expect_email,
            "Class={:?}, CollectionId={}",
            class, collection_id
        );
        assert_eq!(
            is_calendar, expect_calendar,
            "Class={:?}, CollectionId={}",
            class, collection_id
        );
    }
}

#[test]
fn test_ping_folder_kind_classification() {
    use super::ping_folder_kind;

    let cases = [
        ("1", "Calendar", Some(PingFolderKind::Calendar)),
        ("2", "Email", Some(PingFolderKind::Email)),
        ("3", "Email", Some(PingFolderKind::Email)),
        ("5", "Email", Some(PingFolderKind::Email)),
        ("6", "Email", Some(PingFolderKind::Email)),
        ("12", "Email", Some(PingFolderKind::Email)),
        ("8", "Contacts", Some(PingFolderKind::Contacts)),
        ("7", "Tasks", Some(PingFolderKind::Tasks)),
        ("10", "Notes", Some(PingFolderKind::Notes)),
        // Unknown id falls back to the class name.
        ("99", "Tasks", Some(PingFolderKind::Tasks)),
        ("99", "notes", Some(PingFolderKind::Notes)),
        // Fully unknown id + class yields None (Status 7).
        ("99", "CalendarX", None),
        ("99", "Bogus", None),
    ];

    for (id, class, expected) in cases {
        let folder = PingFolder {
            id: id.to_string(),
            class_name: class.to_string(),
        };
        assert_eq!(
            ping_folder_kind(&folder),
            expected,
            "id={} class={}",
            id,
            class
        );
    }
}

#[tokio::test]
async fn test_ping_email_folder_wakes_on_push_event() {
    let state = test_ping_state().await;
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Ping xmlns="Ping:"><HeartbeatInterval>120</HeartbeatInterval>
<Folders><Folder><Id>4</Id><Class>Email</Class></Folder></Folders></Ping>"#;
    let wbxml = Wbxml::new();
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("push-test-device".to_string()),
        ..Default::default()
    };

    let mgr = state.subscription_manager.clone();
    let publisher = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        mgr.publish(crate::notifications::NotificationEvent::NewMail {
            owner: "user@example.com".to_string(),
            folder_id: "mb-inbox".to_string(),
            item_id: "email-1".to_string(),
            change_key: "s-1".to_string(),
        });
    });

    let password = SecretString::from("pw");
    let resp = handle_ping(
        &state,
        &PingInvocation {
            owner: "user@example.com",
            password: &password,
            req: &req,
            xml,
            request_id: "req-push-wake",
        },
        &wbxml,
        false,
    )
    .await;
    publisher.abort();

    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("response body");
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("<Status>2</Status>"),
        "push event must wake Ping with Status 2, got: {text}"
    );
    assert!(
        text.contains("<Folder>4</Folder>"),
        "changed folder must be listed, got: {text}"
    );
    assert_eq!(
        state.push_registry.monitor_count(),
        0,
        "Ping exit must release its push-monitor sink"
    );
}

/// Test AppState identically shaped to the live-push test above: JMAP
/// pointed at unroutable loopback so monitors idle and probes fail fast.
/// Fresh per test so push-registry counts and storage are exact.
async fn test_ping_state() -> Arc<AppState> {
    use crate::models::AppState;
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
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

fn ping_xml(heartbeat: u64, folders: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Ping xmlns="Ping:"><HeartbeatInterval>{heartbeat}</HeartbeatInterval>
<Folders>{folders}</Folders></Ping>"#
    )
}

async fn response_text(resp: Response) -> String {
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("response body");
    String::from_utf8_lossy(&body).into_owned()
}

#[test]
fn test_effective_ping_heartbeat_clamping() {
    use crate::config::DEFAULT_CLOUDFLARE_PING_CAP_SECS;

    // A configured cap applies to every Ping, Cloudflare or not.
    assert_eq!(effective_ping_heartbeat(3540, Some(80), false), 80);
    assert_eq!(effective_ping_heartbeat(3540, Some(80), true), 80);
    assert_eq!(effective_ping_heartbeat(60, Some(80), false), 60);
    // Without a configured cap, only Cloudflare-proxied requests clamp.
    assert_eq!(
        effective_ping_heartbeat(3540, None, true),
        DEFAULT_CLOUDFLARE_PING_CAP_SECS
    );
    assert_eq!(effective_ping_heartbeat(3540, None, false), 3540);
    assert_eq!(effective_ping_heartbeat(60, None, true), 60);
    assert_eq!(
        DEFAULT_CLOUDFLARE_PING_CAP_SECS, 80,
        "cap must stay below Cloudflare's 125s Proxy Read Timeout"
    );
}

#[test]
fn test_parse_request_detects_cloudflare_via_cf_ray() {
    let xml = ping_xml(300, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);
    let query = HashMap::new();

    let mut headers = HeaderMap::new();
    let req = parse_request(&query, &xml, &headers);
    assert!(
        !req.via_cloudflare,
        "direct request must not be flagged as Cloudflare-proxied"
    );

    headers.insert("CF-RAY", HeaderValue::from_static("8f3b2a1c0d9e4f56-FRA"));
    let req = parse_request(&query, &xml, &headers);
    assert!(
        req.via_cloudflare,
        "CF-RAY header must flag the request as Cloudflare-proxied"
    );
}

#[tokio::test]
async fn test_policy_key_accepted_gate_matrix() {
    use crate::models::AppState;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let storage = Arc::new(storage);

    // Enforcement OFF (default): every command is accepted regardless of key.
    let permissive = Arc::new(AppState::new(
        crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            eas_require_policy_key: false,
            ..Default::default()
        },
        storage.clone(),
    ));
    assert!(
        policy_key_accepted(&permissive, "u@example.com", "d", "Sync", None).await,
        "enforcement off must accept an absent key"
    );

    // Enforcement ON.
    let strict = Arc::new(AppState::new(
        crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            eas_require_policy_key: true,
            ..Default::default()
        },
        storage.clone(),
    ));
    // Bootstrap commands are always allowed so a client can re-provision.
    assert!(policy_key_accepted(&strict, "u@example.com", "d", "Provision", None).await);
    assert!(policy_key_accepted(&strict, "u@example.com", "d", "OPTIONS", None).await);
    // No stored key yet -> a non-bootstrap command is refused.
    assert!(!policy_key_accepted(&strict, "u@example.com", "d", "Sync", Some("0")).await);

    storage
        .set_provision_policy("u@example.com", "d", "abc123", "acknowledged")
        .await
        .expect("store policy");
    assert!(policy_key_accepted(&strict, "u@example.com", "d", "Sync", Some("abc123")).await);
    assert!(!policy_key_accepted(&strict, "u@example.com", "d", "Sync", Some("wrong")).await);
    // A missing key defaults to "0", which does not match.
    assert!(!policy_key_accepted(&strict, "u@example.com", "d", "Sync", None).await);
}

#[tokio::test]
async fn test_ping_honors_configured_heartbeat_cap() {
    use crate::models::AppState;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        max_ping_heartbeat_secs: Some(2),
        ..Default::default()
    };
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));

    let xml = ping_xml(600, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);
    let wbxml = Wbxml::new();
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("cap-device".to_string()),
        // The configured cap applies regardless of Cloudflare detection.
        via_cloudflare: false,
        ..Default::default()
    };
    let password = SecretString::from("pw");

    let started = Instant::now();
    let resp = timeout(
        StdDuration::from_secs(10),
        handle_ping(
            &state,
            &PingInvocation {
                owner: "cap-user@example.com",
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-ping-cap",
            },
            &wbxml,
            false,
        ),
    )
    .await
    .expect("Ping must not wait the full 600s heartbeat");
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>1</Status>"),
        "capped Ping must end with Status 1, got: {text}"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= StdDuration::from_secs(2),
        "Ping returned before the configured cap elapsed ({elapsed:?})"
    );
    assert!(
        elapsed < StdDuration::from_secs(10),
        "Ping must stop at the 2s cap, not the 600s heartbeat ({elapsed:?})"
    );
}

/// A Ping holding a Tasks folder with an unreachable CalDAV backend must
/// probe once, disable, and still serve journal-based detection: the Ping
/// ends at the heartbeat cap with Status 1, and a client-side journal
/// change (seeded task) fires Status 2 for the Tasks folder.
#[tokio::test]
async fn test_ping_tasks_folder_survives_backend_outage_and_fires_on_local_change() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        caldav_base: "http://127.0.0.1:1".to_string(),
        email_enabled: false,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        max_ping_heartbeat_secs: Some(2),
        ..Default::default()
    };
    let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();

    // Phase 1: no journal activity at all — the ping must end cleanly at
    // the cap (probe failed -> disabled -> journal detection runs alone).
    let xml = ping_xml(600, r#"<Folder><Id>7</Id><Class>Tasks</Class></Folder>"#);
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("probe-device".to_string()),
        via_cloudflare: false,
        ..Default::default()
    };
    let started = Instant::now();
    let resp = timeout(
        StdDuration::from_secs(10),
        handle_ping(
            &state,
            &PingInvocation {
                owner: "probe-user@example.com",
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-ping-probe-1",
            },
            &wbxml,
            false,
        ),
    )
    .await
    .expect("Ping must not hang on an unreachable backend");
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>1</Status>"),
        "outage Ping must end with Status 1, got: {text}"
    );
    assert!(
        started.elapsed() < StdDuration::from_secs(10),
        "Ping must stop at the cap, not wait the 600s heartbeat"
    );

    // Phase 2: journal detection must survive the probe failure. Complete
    // one Tasks Sync for this device (persists the journal watermark past
    // the seed), journal a NEW task, then ping: the first pass must fire
    // Status 2 naming the Tasks folder — the probe disable must have
    // silenced only the backend poll, not the journal check.
    let owner = "probe-user@example.com";
    let device = "probe-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    state
        .storage
        .upsert_task(
            owner,
            "seed-1",
            &crate::storage::TaskFields {
                subject: Some("Probe seed"),
                ..Default::default()
            },
        )
        .await
        .expect("seed task");
    let coll = tasks_collection("0", Some(50));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: owner,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        xml.contains("<Status>1</Status>"),
        "seed sync must succeed: {xml}"
    );
    // A journal change the ping must see on its first pass.
    state
        .storage
        .upsert_task(
            owner,
            "seed-2",
            &crate::storage::TaskFields {
                subject: Some("Probe seed 2"),
                ..Default::default()
            },
        )
        .await
        .expect("second seed task");

    let xml = ping_xml(600, r#"<Folder><Id>7</Id><Class>Tasks</Class></Folder>"#);
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("probe-device".to_string()),
        via_cloudflare: false,
        ..Default::default()
    };
    let resp = timeout(
        StdDuration::from_secs(15),
        handle_ping(
            &state,
            &PingInvocation {
                owner,
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-ping-probe-2",
            },
            &wbxml,
            false,
        ),
    )
    .await
    .expect("Ping must not hang on an unreachable backend");
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>2</Status>"),
        "journal change must fire Status 2 despite backend outage, got: {text}"
    );
    assert!(
        text.contains("<Folder>7</Folder>"),
        "the Tasks folder must be named, got: {text}"
    );
}

#[tokio::test]
async fn test_ping_cache_entry_expires_after_ttl() {
    let owner = "ttl-user@example.com";
    let key = format!("{}:ttl-device", owner);
    ping_cache_store(
        owner,
        key.clone(),
        PingCacheEntry {
            heartbeat: 300,
            folders: vec![PingFolder {
                id: "4".to_string(),
                class_name: "Email".to_string(),
            }],
            last_seen: Instant::now(),
        },
    )
    .await;
    assert!(
        ping_cache_lookup(&key).await.is_some(),
        "fresh entry must be visible"
    );

    // Age the entry beyond the TTL and confirm it vanishes rather than
    // steering a future bare Ping with stale folders/heartbeat.
    {
        let mut cache = PING_CACHE.lock().await;
        if let Some(entry) = cache.get_mut(&key) {
            entry.last_seen = Instant::now()
                .checked_sub(PING_CACHE_TTL + StdDuration::from_secs(5))
                .expect("TTL fits within Instant history");
        }
    }
    assert!(
        ping_cache_lookup(&key).await.is_none(),
        "stale entry must be expired"
    );
    let cache = PING_CACHE.lock().await;
    assert!(
        cache.peek(&key).is_none(),
        "expired entry must be evicted, not just hidden"
    );
}

#[tokio::test]
async fn test_ping_cache_caps_devices_per_owner() {
    let owner = "cap-owner@example.com";
    let total = MAX_PING_DEVICES_PER_OWNER + 3;
    for i in 0..total {
        ping_cache_store(
            owner,
            format!("{}:device-{}", owner, i),
            PingCacheEntry {
                heartbeat: 300,
                folders: Vec::new(),
                last_seen: Instant::now(),
            },
        )
        .await;
        // Distinct last_seen so eviction order is deterministic.
        tokio::task::yield_now().await;
    }
    let cache = PING_CACHE.lock().await;
    let prefix = format!("{}:", owner);
    let kept = cache.iter().filter(|(k, _)| k.starts_with(&prefix)).count();
    assert_eq!(
        kept, MAX_PING_DEVICES_PER_OWNER,
        "re-provision churn must not exceed the per-owner device cap"
    );
    // Newest entries survive; the oldest is evicted.
    assert!(
        cache
            .peek(&format!("{}:device-{}", owner, total - 1))
            .is_some()
    );
    assert!(cache.peek(&format!("{}:device-{}", owner, 0)).is_none());
}

#[tokio::test]
async fn test_ping_cache_key_truncates_long_device_id() {
    let long_id = "x".repeat(500);
    assert_eq!(ping_device_key_part(&long_id).len(), MAX_PING_DEVICE_ID_LEN);
}

#[tokio::test]
async fn test_ping_superseded_by_newer_ping_same_device() {
    let state = test_ping_state().await;
    let owner = "supersede-user@example.com";
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = ping_xml(300, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);

    let req_old = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("supersede-device".to_string()),
        ..Default::default()
    };
    let state_old = state.clone();
    let wbxml_old = Wbxml::new();
    let xml_old = xml.clone();
    let pw_old = SecretString::from("pw");
    let old_ping = tokio::spawn(async move {
        handle_ping(
            &state_old,
            &PingInvocation {
                owner,
                password: &pw_old,
                req: &req_old,
                xml: &xml_old,
                request_id: "req-ping-old",
            },
            &wbxml_old,
            false,
        )
        .await
    });

    // Let the old Ping fully register before the newer one arrives.
    tokio::time::sleep(StdDuration::from_millis(150)).await;
    assert!(
        PING_IN_FLIGHT.contains_key("supersede-user@example.com:supersede-device"),
        "old Ping must be in flight"
    );

    let req_new = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("supersede-device".to_string()),
        ..Default::default()
    };
    let state_new = state.clone();
    let new_ping = tokio::spawn(async move {
        handle_ping(
            &state_new,
            &PingInvocation {
                owner,
                password: &password,
                req: &req_new,
                xml: &xml,
                request_id: "req-ping-new",
            },
            &wbxml,
            false,
        )
        .await
    });

    let old_text = response_text(
        timeout(StdDuration::from_secs(10), old_ping)
            .await
            .expect("superseded Ping must answer promptly")
            .expect("spawned Ping must not panic"),
    )
    .await;
    assert!(
        old_text.contains("<Status>1</Status>"),
        "superseded Ping must answer Status 1, got: {old_text}"
    );
    assert!(
        !old_text.contains("<Status>2</Status>"),
        "superseded Ping must not report changes, got: {old_text}"
    );
    assert!(
        PING_IN_FLIGHT.contains_key("supersede-user@example.com:supersede-device"),
        "the newer Ping's entry survives the old Ping's cleanup"
    );

    // The surviving Ping is still live: wake it with a push event and
    // confirm it answers Status 2 and cleans up the in-flight map.
    state
        .subscription_manager
        .publish(crate::notifications::NotificationEvent::NewMail {
            owner: owner.to_string(),
            folder_id: "mb-inbox".to_string(),
            item_id: "email-9".to_string(),
            change_key: "s-1".to_string(),
        });
    let new_text = response_text(
        timeout(StdDuration::from_secs(10), new_ping)
            .await
            .expect("surviving Ping must answer on change")
            .expect("spawned Ping must not panic"),
    )
    .await;
    assert!(
        new_text.contains("<Status>2</Status>"),
        "surviving Ping must wake on change, got: {new_text}"
    );
    assert!(
        !PING_IN_FLIGHT.contains_key("supersede-user@example.com:supersede-device"),
        "supersede test device entry must be removed after both Pings end"
    );
    assert_eq!(state.push_registry.monitor_count(), 0);
}

#[tokio::test]
async fn test_ping_multiple_devices_share_monitor_and_both_wake() {
    let state = test_ping_state().await;
    let owner = "multi-device@example.com";
    let xml = ping_xml(300, r#"<Folder><Id>2</Id><Class>Email</Class></Folder>"#);

    let mut handles = Vec::new();
    for (device, req_id) in [("android-phone", "r1"), ("tablet", "r2")] {
        let st = state.clone();
        let xml = xml.clone();
        let handle = tokio::spawn(async move {
            let req = EasRequest {
                command: "Ping".to_string(),
                device_id: Some(device.to_string()),
                ..Default::default()
            };
            let pw = SecretString::from("pw");
            let wbxml = Wbxml::new();
            handle_ping(
                &st,
                &PingInvocation {
                    owner,
                    password: &pw,
                    req: &req,
                    xml: &xml,
                    request_id: req_id,
                },
                &wbxml,
                false,
            )
            .await
        });
        handles.push(handle);
    }

    tokio::time::sleep(StdDuration::from_millis(150)).await;
    assert_eq!(
        state.push_registry.monitor_count(),
        1,
        "two devices of one mailbox share a single push monitor"
    );
    assert!(
        PING_IN_FLIGHT.contains_key("multi-device@example.com:android-phone")
            && PING_IN_FLIGHT.contains_key("multi-device@example.com:tablet"),
        "each device has its own Ping"
    );

    state
        .subscription_manager
        .publish(crate::notifications::NotificationEvent::NewMail {
            owner: owner.to_string(),
            folder_id: "mb-inbox".to_string(),
            item_id: "email-7".to_string(),
            change_key: "s-2".to_string(),
        });

    for h in handles {
        let text = response_text(
            timeout(StdDuration::from_secs(10), h)
                .await
                .expect("both device Pings must wake")
                .expect("spawned Ping must not panic"),
        )
        .await;
        assert!(
            text.contains("<Status>2</Status>"),
            "each device wakes on the shared monitor's event, got: {text}"
        );
    }
    assert_eq!(
        state.push_registry.monitor_count(),
        0,
        "monitor torn down once the last device's Ping ends"
    );
    assert!(
        !PING_IN_FLIGHT.contains_key("multi-device@example.com:android-phone")
            && !PING_IN_FLIGHT.contains_key("multi-device@example.com:tablet")
    );
}

#[tokio::test]
async fn test_ping_journal_history_does_not_storm_email_folder() {
    let state = test_ping_state().await;
    let owner = "storm-user@example.com";

    // Simulate journal history (e.g. surviving a container restart):
    // calendar upserts + a deletion, plus an email folder whose sync
    // state is a JMAP token — never a `seq:` watermark.
    state
        .storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    state
        .storage
        .add_delete_tombstone(owner, "cal-2")
        .await
        .expect("journal delete");
    state
        .storage
        .set_sync_key(owner, "4::storm-device", "synckey", Some("s-42"))
        .await
        .expect("store JMAP state token");

    let password = SecretString::from("pw");
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("storm-device".to_string()),
        ..Default::default()
    };
    let xml = ping_xml(60, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);
    let wbxml = Wbxml::new();

    // Before the fix, this returned Status 2 immediately (and forever):
    // since=0 matched every journaled row. It must now stay asleep.
    let result = timeout(
        StdDuration::from_millis(600),
        handle_ping(
            &state,
            &PingInvocation {
                owner,
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-storm",
            },
            &wbxml,
            false,
        ),
    )
    .await;
    assert!(
        result.is_err(),
        "email Ping must not answer Status 2 from unrelated journal history"
    );
    assert_eq!(state.push_registry.monitor_count(), 0);
    assert!(!PING_IN_FLIGHT.contains_key("storm-user@example.com:storm-device"));
}

#[tokio::test]
async fn test_ping_unsynced_calendar_folder_uses_baseline_not_zero() {
    let state = test_ping_state().await;
    let owner = "baseline-user@example.com";

    // Journal history predating this device's first calendar sync.
    state
        .storage
        .upsert_item_map(owner, "http://cal/a", "calendar/", "cal-a", "uid-a", "ea")
        .await
        .expect("journal upsert");
    state
        .storage
        .upsert_item_map(owner, "http://cal/b", "calendar/", "cal-b", "uid-b", "eb")
        .await
        .expect("journal upsert");

    let password = SecretString::from("pw");
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("baseline-device".to_string()),
        ..Default::default()
    };
    let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);
    let wbxml = Wbxml::new();

    let ping = tokio::spawn(async move {
        handle_ping(
            &state,
            &PingInvocation {
                owner,
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-baseline",
            },
            &wbxml,
            false,
        )
        .await
    });

    // Pre-Ping history must not fire; the Ping sleeps at its baseline.
    tokio::time::sleep(StdDuration::from_millis(300)).await;
    assert!(
        !ping.is_finished(),
        "pre-existing journal history must not wake the new-device Ping"
    );
    ping.abort();
    let _ = ping.await; // join so the guard's Drop runs before we assert
    assert!(!PING_IN_FLIGHT.contains_key("baseline-user@example.com:baseline-device"));
}

#[tokio::test]
async fn test_ping_uses_journal_seq_column_when_token_is_provider_state() {
    let state = test_ping_state().await;
    let owner = "colwm-user@example.com";

    // History the client already consumed; the (JMAP calendar path) token
    // is a provider state, with the journal watermark in the column.
    state
        .storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    let head = state
        .storage
        .get_latest_change_seq()
        .await
        .expect("journal head");
    state
        .storage
        .set_sync_key(
            owner,
            "1::colwm-device",
            "synckey",
            Some("Some(query-state)"),
        )
        .await
        .expect("store provider token");
    state
        .storage
        .set_journal_watermark(owner, "1::colwm-device", head)
        .await
        .expect("store watermark");

    let password = SecretString::from("pw");
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("colwm-device".to_string()),
        ..Default::default()
    };
    let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);

    let st = state.clone();
    let ping = tokio::spawn(async move {
        let wbxml = Wbxml::new();
        handle_ping(
            &st,
            &PingInvocation {
                owner,
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-colwm",
            },
            &wbxml,
            false,
        )
        .await
    });

    tokio::time::sleep(StdDuration::from_millis(300)).await;
    assert!(
        !ping.is_finished(),
        "consumed history below the column watermark must not wake the Ping"
    );

    // A change past the watermark is still detected on the next tick.
    state
        .storage
        .upsert_item_map(owner, "http://cal/2", "calendar/", "cal-2", "uid-2", "e2")
        .await
        .expect("journal upsert");
    let resp = timeout(StdDuration::from_secs(20), ping)
        .await
        .expect("change past the column watermark must wake the Ping")
        .expect("spawned Ping must not panic");
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>2</Status>") && text.contains("<Folder>1</Folder>"),
        "change past the column watermark must report the folder, got: {text}"
    );
}

#[tokio::test]
async fn test_get_item_estimate_counts_only_after_journal_watermark() {
    let state = test_ping_state().await;
    let owner = "estimate-user@example.com";

    // Two consumed rows, then one new row after the sync.
    state
        .storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    state
        .storage
        .upsert_item_map(owner, "http://cal/2", "calendar/", "cal-2", "uid-2", "e2")
        .await
        .expect("journal upsert");
    let head = state
        .storage
        .get_latest_change_seq()
        .await
        .expect("journal head");
    state
        .storage
        .set_sync_key(
            owner,
            "1::est-device",
            "keystored",
            Some("non-seq-query-state"),
        )
        .await
        .expect("store provider token");
    state
        .storage
        .set_journal_watermark(owner, "1::est-device", head)
        .await
        .expect("store watermark");
    state
        .storage
        .upsert_item_map(owner, "http://cal/3", "calendar/", "cal-3", "uid-3", "e3")
        .await
        .expect("journal upsert");

    let req = EasRequest {
        command: "GetItemEstimate".to_string(),
        sync_key: Some("keystored".to_string()),
        collection_id: Some("1".to_string()),
        device_id: Some("est-device".to_string()),
        ..Default::default()
    };
    let resp =
        handle_get_item_estimate(&state, owner, &req, &Wbxml::new(), false, "req-estimate").await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Estimate>1</Estimate>"),
        "estimate must count only rows after the column watermark, got: {text}"
    );
}

#[tokio::test]
async fn test_ping_seq_watermark_change_wakes_calendar_folder() {
    let state = test_ping_state().await;
    let owner = "delta-user@example.com";

    // Device already delta-synced the calendar up to the current head…
    state
        .storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    let head = state
        .storage
        .get_latest_change_seq()
        .await
        .expect("journal head");
    state
        .storage
        .set_sync_key(
            owner,
            "1::delta-device",
            "synckey",
            Some(&format!("seq:{head}")),
        )
        .await
        .expect("store seq watermark");

    let password = SecretString::from("pw");
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("delta-device".to_string()),
        ..Default::default()
    };
    let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);

    let st = state.clone();
    let ping = tokio::spawn(async move {
        let wbxml = Wbxml::new();
        handle_ping(
            &st,
            &PingInvocation {
                owner,
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-delta",
            },
            &wbxml,
            false,
        )
        .await
    });

    tokio::time::sleep(StdDuration::from_millis(300)).await;
    assert!(
        !ping.is_finished(),
        "no changes yet — Ping must stay asleep"
    );

    // …then a change lands past the watermark: Tick wake within 15s.
    state
        .storage
        .upsert_item_map(owner, "http://cal/2", "calendar/", "cal-2", "uid-2", "e2")
        .await
        .expect("journal upsert");

    let resp = timeout(StdDuration::from_secs(20), ping)
        .await
        .expect("calendar change past the watermark must wake the Ping")
        .expect("spawned Ping must not panic");
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>2</Status>") && text.contains("<Folder>1</Folder>"),
        "calendar change past the watermark must report the calendar folder, got: {text}"
    );
    assert!(!PING_IN_FLIGHT.contains_key("delta-user@example.com:delta-device"));
}

/// §16: a Ping holding a folder whose watermark is below the pruned journal
/// floor must wake immediately (Status 2) so the client's follow-up Sync
/// can force the full resync. Without this delivery half a long-offline
/// device would sleep through its own re-prime.
#[tokio::test]
async fn test_ping_stale_watermark_wakes_folder_immediately() {
    let state = test_ping_state().await;
    let owner = "stale-ping@example.com";

    // Journal history + a device whose watermark the floor scan cannot read
    // (a provider-state token, as a calendar collection's JMAP
    // `query_state` is) sitting below a floor produced by another device's
    // higher, readable watermark.
    state
        .storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    state
        .storage
        .set_sync_key(owner, "1::stale-device", "k", Some("opaque-provider-state"))
        .await
        .expect("stale watermark");
    state
        .storage
        .set_sync_key(owner, "1::other", "k2", Some("seq:50"))
        .await
        .expect("higher watermark");
    assert!(state.storage.prune_change_journal(owner).await.unwrap() > 0);
    assert!(
        state
            .storage
            .journal_window_stale(owner, 0)
            .await
            .expect("stale check"),
        "precondition: the device watermark is below the floor"
    );

    let password = SecretString::from("pw");
    let req = EasRequest {
        command: "Ping".to_string(),
        device_id: Some("stale-device".to_string()),
        ..Default::default()
    };
    let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);
    let resp = timeout(
        StdDuration::from_secs(5),
        handle_ping(
            &state,
            &PingInvocation {
                owner,
                password: &password,
                req: &req,
                xml: &xml,
                request_id: "req-stale",
            },
            &Wbxml::new(),
            false,
        ),
    )
    .await
    .expect("a stale watermark must wake the Ping at once, not sleep");
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>2</Status>") && text.contains("<Folder>1</Folder>"),
        "stale watermark must report the folder, got: {text}"
    );
}

/// [MS-ASCMD] §2.2.3.25: the children of `Changes` are ordered Count, then
/// all Update, then Delete, then Add. A schema-driven client parser is
/// entitled to rely on it.
#[tokio::test]
async fn test_folder_sync_changes_children_follow_the_schema_order() {
    let state = test_sync_state().await;
    let owner = "hierarchy-order@example.com";
    let device = "device-order";

    // Two folders the device already knows, then one added after its prime.
    for (id, name) in [("mbx-keep", "Keep"), ("mbx-drop", "Drop")] {
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: id,
                    parent_id: "0",
                    display_name: name,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: id,
                },
                "folder-add",
            )
            .await
            .expect("persist folder");
    }
    let wbxml = Wbxml::new();
    let prime_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some("0".to_string()),
        ..Default::default()
    };
    let prime_text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &prime_req,
            &wbxml,
            false,
            "prime",
        )
        .await,
    )
    .await;
    let key = extract_first_tag_text(&prime_text, b"SyncKey")
        .expect("prime must return a SyncKey")
        .to_string();

    // Now: an Update (rename), a Delete, and an Add — journaled in the
    // reverse of the wire order to prove the renderer re-buckets.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-new",
                parent_id: "0",
                display_name: "New",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-new",
            },
            "folder-add",
        )
        .await
        .expect("journal add");
    state
        .storage
        .delete_folders_journaled(owner, &["mbx-drop".to_string()])
        .await
        .expect("journal delete");
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-keep",
                parent_id: "0",
                display_name: "Kept",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-keep",
            },
            "folder-update",
        )
        .await
        .expect("journal update");

    let delta_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some(key),
        ..Default::default()
    };
    let delta_text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &delta_req,
            &wbxml,
            false,
            "delta",
        )
        .await,
    )
    .await;

    let count_at = delta_text.find("<Count>").expect("Count element");
    let update_at = delta_text.find("<Update>").expect("Update element");
    let delete_at = delta_text.find("<Delete>").expect("Delete element");
    let add_at = delta_text.find("<Add>").expect("Add element");
    assert!(
        count_at < update_at && update_at < delete_at && delete_at < add_at,
        "Changes children must be Count, Update, Delete, Add (got: {delta_text})"
    );
    assert!(
        delta_text.contains("<Count>3</Count>"),
        "one op per folder (got: {delta_text})"
    );
}

/// AUDIT5 §2 / PR #2046: incremental FolderSync must compact each
/// ServerId's journal entries relative to the CLIENT's starting state. A
/// folder created and then renamed before a second device's first
/// incremental FolderSync must reach that device as an `<Add>` carrying the
/// latest DisplayName — never an `<Update>` for a folder it never received.
#[tokio::test]
async fn test_folder_sync_create_then_rename_reaches_new_device_as_add() {
    let state = test_sync_state().await;
    let owner = "hierarchy-two-device@example.com";
    let device = "device-b";

    // A folder that already existed when the device primed.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-pre",
                parent_id: "0",
                display_name: "Pre-existing",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-pre",
            },
            "folder-add",
        )
        .await
        .expect("persist pre-existing folder");

    // Device B primes the hierarchy (SyncKey 0) — this stores its watermark
    // at the current head and returns the key its next call must carry.
    let wbxml = Wbxml::new();
    let prime_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some("0".to_string()),
        ..Default::default()
    };
    let prime_text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &prime_req,
            &wbxml,
            false,
            "prime",
        )
        .await,
    )
    .await;
    assert!(
        prime_text.contains("<Status>1</Status>"),
        "prime must succeed, got: {prime_text}"
    );
    assert!(
        prime_text.contains("<ServerId>mbx-pre</ServerId>"),
        "prime must list the pre-existing folder, got: {prime_text}"
    );
    let key = extract_first_tag_text(&prime_text, b"SyncKey")
        .expect("prime must return a SyncKey")
        .to_string();

    // Create-then-rename between device B's syncs: the same ServerId gets a
    // `folder-add` followed by a `folder-update`.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-1",
                parent_id: "0",
                display_name: "Original",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-1",
            },
            "folder-add",
        )
        .await
        .expect("persist created folder");
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-1",
                parent_id: "0",
                display_name: "Renamed",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-1",
            },
            "folder-update",
        )
        .await
        .expect("rename created folder");

    let delta_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some(key),
        ..Default::default()
    };
    let text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &delta_req,
            &wbxml,
            false,
            "delta",
        )
        .await,
    )
    .await;
    assert!(
        text.contains("<Status>1</Status>"),
        "incremental FolderSync must succeed, got: {text}"
    );
    assert!(
            text.contains(
                "<Add><ServerId>mbx-1</ServerId><ParentId>0</ParentId><DisplayName>Renamed</DisplayName><Type>12</Type></Add>"
            ),
            "create-then-rename must reach a new device as an Add with the latest name, got: {text}"
        );
    assert!(
        !text.contains("<Update><ServerId>mbx-1</ServerId>"),
        "a folder the device never received must not be an Update, got: {text}"
    );
}

/// AUDIT5 §2 / PR #2046: a folder deletion whose backend destroy already
/// succeeded but whose `folder_map` prune failed must still reach the client.
/// The destroyed id is recorded in `pending_folder_prune`; the next
/// FolderSync replays the prune, journals the `folder-delete`, and delivers
/// the `<Delete>` inside that same window (a retry can no longer re-derive
/// the id from the live backend).
#[tokio::test]
async fn test_folder_sync_replays_deferred_prune_as_delete() {
    use crate::models::AppState;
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

    // The LIVE hierarchy holds only `mbx-other`: the destroyed `mbx-1` is
    // confirmed gone, so the deferred prune must be replayed.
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-other"],"total":1}),
                "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                    {"id":"mbx-other","name":"Other"}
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

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "deferred-prune@example.com";
    let device = "device-a";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-1",
                parent_id: "0",
                display_name: "Doomed",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-1",
            },
            "folder-add",
        )
        .await
        .expect("persist folder");

    let wbxml = Wbxml::new();
    let prime_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some("0".to_string()),
        ..Default::default()
    };
    let prime_text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &prime_req,
            &wbxml,
            false,
            "prime",
        )
        .await,
    )
    .await;
    assert!(
        prime_text.contains("<ServerId>mbx-1</ServerId>"),
        "prime must list the folder, got: {prime_text}"
    );
    let key = extract_first_tag_text(&prime_text, b"SyncKey")
        .expect("prime must return a SyncKey")
        .to_string();

    // The backend mailbox was destroyed but the mirror failed: the id is
    // recorded as a deferred prune and the mapping row survives.
    state
        .storage
        .record_pending_folder_prunes(owner, &["mbx-1".to_string()])
        .await
        .expect("record deferred prune");
    assert!(
        state
            .storage
            .get_folder(owner, "mbx-1")
            .await
            .unwrap()
            .is_some(),
        "the mapping must still be present before the replay"
    );

    // The next FolderSync replays the prune and delivers the Delete.
    let delta_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some(key),
        ..Default::default()
    };
    let delta_text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &delta_req,
            &wbxml,
            false,
            "delta",
        )
        .await,
    )
    .await;
    assert!(
        delta_text.contains("<Delete><ServerId>mbx-1</ServerId></Delete>"),
        "the deferred prune must be delivered as a Delete, got: {delta_text}"
    );
    assert!(
        state
            .storage
            .get_folder(owner, "mbx-1")
            .await
            .unwrap()
            .is_none(),
        "the replayed prune must remove the mapping"
    );
}

/// A pending folder-map prune whose backend mailbox is STILL PRESENT must be
/// RETAINED for the initiating destroy operation, not replayed: a destroy
/// that was refused (or is still in flight) recorded an intent before the
/// attempt, and pruning blindly would strand a LIVE folder's mapping — EAS
/// would stop advertising a folder that still exists. The intent is kept so
/// the destroy's own retry can still reconcile its outcome.
#[tokio::test]
async fn test_folder_sync_retains_prune_for_live_folder() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        /// Number of `Mailbox/query` calls the reconcile made: proves the
        /// delta actually consulted the live hierarchy (a test that never
        /// hit the backend could pass for the wrong reason).
        mailbox_queries: StdArc<AtomicUsize>,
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

    // The LIVE hierarchy still holds `mbx-1`, so the intent must be retained
    // and the mapping kept.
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
                "Mailbox/query" => {
                    ctl.mailbox_queries.fetch_add(1, Ordering::SeqCst);
                    json!({"accountId":"a","ids":["mbx-1"],"total":1})
                }
                "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                    {"id":"mbx-1","name":"Still Here"}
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
    let mailbox_queries = StdArc::new(AtomicUsize::new(0));
    let ctl = Ctl {
        base: base.clone(),
        mailbox_queries: mailbox_queries.clone(),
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
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "live-folder@example.com";
    let device = "device-a";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-1",
                parent_id: "0",
                display_name: "Still Here",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-1",
            },
            "folder-add",
        )
        .await
        .expect("persist folder");

    let wbxml = Wbxml::new();
    let prime_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some("0".to_string()),
        ..Default::default()
    };
    let prime_text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &prime_req,
            &wbxml,
            false,
            "prime",
        )
        .await,
    )
    .await;
    let key = extract_first_tag_text(&prime_text, b"SyncKey")
        .expect("prime must return a SyncKey")
        .to_string();

    // A destroy intent was recorded, but the backend mailbox is still live.
    // The intent is RETAINED (not withdrawn): the initiating destroy
    // operation owns clearing it — on refusal, or by pruning after a
    // confirmed destroy — and a process stop between the backend destroy and
    // its direct prune would otherwise lose the only recovery record for a
    // mailbox already gone from the live hierarchy. A retained intent for a
    // live folder is harmless: it is re-evaluated on the next reconcile and
    // never prunes a live row.
    state
        .storage
        .record_pending_folder_prunes(owner, &["mbx-1".to_string()])
        .await
        .expect("record deferred prune");

    let delta_req = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some(key),
        ..Default::default()
    };
    let delta_text = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &delta_req,
            &wbxml,
            false,
            "delta",
        )
        .await,
    )
    .await;
    assert!(
        delta_text.contains("<Status>1</Status>"),
        "the delta must SUCCEED while keeping the live folder, got: {delta_text}"
    );
    assert!(
        !delta_text.contains("<Delete>"),
        "a live folder must NOT be deleted, got: {delta_text}"
    );
    assert!(
        mailbox_queries.load(Ordering::SeqCst) > 0,
        "the delta must reconcile the intent against the LIVE hierarchy"
    );
    assert!(
        state
            .storage
            .get_folder(owner, "mbx-1")
            .await
            .unwrap()
            .is_some(),
        "a live folder's mapping must survive the reconcile"
    );
    assert_eq!(
        state
            .storage
            .list_pending_folder_prunes(owner)
            .await
            .unwrap(),
        vec!["mbx-1".to_string()],
        "a live folder's intent must be RETAINED for the initiating destroy operation"
    );
}

/// A folder mutation by one device must NOT advance that device's
/// folder-hierarchy watermark past changes journaled by ANOTHER device.
/// Rotating the key preserves the mutating device's own acknowledged
/// position, so its next FolderSync still receives the earlier unseen
/// change instead of skipping it.
#[tokio::test]
async fn test_folder_mutation_rotation_preserves_unseen_earlier_change() {
    let state = test_sync_state().await;
    let owner = "hierarchy-rotate@example.com";
    let device_a = "device-a";
    let device_b = "device-b";
    let wbxml = Wbxml::new();

    // Both devices prime the hierarchy (watermark at the current head).
    let prime = |device: &str| EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device.to_string()),
        sync_key: Some("0".to_string()),
        ..Default::default()
    };
    let text_a = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &prime(device_a),
            &wbxml,
            false,
            "p-a",
        )
        .await,
    )
    .await;
    let key_a = extract_first_tag_text(&text_a, b"SyncKey")
        .expect("device-a prime SyncKey")
        .to_string();
    let text_b = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &prime(device_b),
            &wbxml,
            false,
            "p-b",
        )
        .await,
    )
    .await;
    let key_b = extract_first_tag_text(&text_b, b"SyncKey")
        .expect("device-b prime SyncKey")
        .to_string();

    // ANOTHER device adds a folder — journaled BELOW the global head the
    // mutating device's key rotation would otherwise jump to.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-other",
                parent_id: "0",
                display_name: "FromOtherDevice",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-other",
            },
            "folder-add",
        )
        .await
        .expect("journal the other device's add");

    // Device A performs a successful mutation, rotating its key.
    let new_key_a =
        crate::eas_folders::rotate_hierarchy_sync_key(&state, owner, device_a, &key_a).await;
    assert!(
        !new_key_a.is_empty() && new_key_a != "0",
        "a rotation must issue a real key, not force a re-prime: {new_key_a}"
    );
    assert_ne!(new_key_a, key_a, "the mutating device's key must rotate");

    // Device A's next FolderSync (with the rotated key) must STILL see the
    // other device's earlier Add — not skip it.
    let delta_a = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device_a.to_string()),
        sync_key: Some(new_key_a),
        ..Default::default()
    };
    let resp_a2 = handle_folder_sync(
        &state,
        owner,
        &SecretString::from("pw"),
        &delta_a,
        &wbxml,
        false,
        "d-a",
    )
    .await;
    // `X-MS-RP` marks a PRIME response only, so its absence proves this was
    // served as an incremental delta (not a silent re-prime that would make
    // the `<Add>` assertion pass trivially).
    assert!(
        !resp_a2.headers().contains_key("X-MS-RP"),
        "the rotated key must be served as an incremental FolderSync"
    );
    let text_a2 = response_text(resp_a2).await;
    assert!(text_a2.contains("<Status>1</Status>"), "delta-a: {text_a2}");
    assert!(
        text_a2.contains("<ServerId>mbx-other</ServerId>"),
        "the mutating device must still receive the earlier unseen change: {text_a2}"
    );

    // Device B (never mutated) still receives it too.
    let delta_b = EasRequest {
        command: "FolderSync".to_string(),
        device_id: Some(device_b.to_string()),
        sync_key: Some(key_b),
        ..Default::default()
    };
    let text_b2 = response_text(
        handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &delta_b,
            &wbxml,
            false,
            "d-b",
        )
        .await,
    )
    .await;
    assert!(
        text_b2.contains("<ServerId>mbx-other</ServerId>"),
        "the unaffected device receives the change: {text_b2}"
    );
}

/// GetHierarchy must FAIL CLOSED when the user-created folder list cannot be
/// read: a hierarchy that silently omits those folders would be taken by
/// the client as the complete set.
#[tokio::test]
async fn test_get_hierarchy_fails_closed_when_folder_list_read_fails() {
    let state = test_ping_state().await;
    let owner = "hierarchy-failclosed@example.com";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mbx-1",
                parent_id: "0",
                display_name: "User Folder",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mbx-1",
            },
            "folder-add",
        )
        .await
        .expect("persist a user folder");
    // Close the pool so `list_folders` fails during the handler.
    state.storage.pool().close().await;

    let wbxml = Wbxml::new();
    let ctx = FolderCmdCtx {
        state: &state,
        owner,
        password: &SecretString::from("pw"),
        device_id: "dev",
        xml: "",
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "gh-failclosed",
    };
    let resp = handle_get_hierarchy(&ctx).await;
    assert_eq!(
        resp.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "a folder-list read failure must surface as HTTP 500, not a partial hierarchy"
    );
}

/// §2.2.1.8: GetHierarchy returns ONLY email folders, and §2.2.3.186.4
/// allows only Types 1–6. A persisted CalDAV calendar folder (Type 13) must
/// be EXCLUDED, and a user mail folder (FolderSync Type 12) must be rendered
/// as the GetHierarchy-legal Type 1.
#[tokio::test]
async fn test_get_hierarchy_email_only_and_type_one() {
    let state = test_ping_state().await;
    let owner = "hierarchy-types@example.com";
    for (server_id, folder_type, backend_kind) in
        [("mb-mail", 12, "jmap"), ("cal-folder", 13, "caldav")]
    {
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id,
                    parent_id: "0",
                    display_name: server_id,
                    folder_type,
                    backend_kind,
                    backend_id: server_id,
                },
                "folder-add",
            )
            .await
            .expect("persist folder");
    }
    let wbxml = Wbxml::new();
    let ctx = FolderCmdCtx {
        state: &state,
        owner,
        password: &SecretString::from("pw"),
        device_id: "dev",
        xml: "",
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "gh-types",
    };
    let text = response_text(handle_get_hierarchy(&ctx).await).await;
    assert!(
        text.contains("<ServerId>mb-mail</ServerId>"),
        "a mail folder must be listed: {text}"
    );
    // Each assertion is scoped to its OWN <Folder> element so one folder's
    // value can never satisfy another folder's expectation.
    fn folder_block<'a>(text: &'a str, server_id: &str) -> &'a str {
        let needle = format!("<ServerId>{server_id}</ServerId>");
        let at = text.find(&needle).expect("folder must be present");
        let start = text[..at].rfind("<Folder>").expect("folder start");
        let end = text[at..].find("</Folder>").expect("folder end") + at;
        &text[start..end]
    }
    assert!(
        folder_block(&text, "mb-mail").contains("<Type>1</Type>"),
        "a user mail folder must render as GetHierarchy Type 1: {text}"
    );
    for (server_id, legacy_type) in [
        ("2", "2"),
        ("3", "3"),
        ("4", "4"),
        ("5", "5"),
        ("6", "6"),
        ("12", "1"),
    ] {
        assert!(
            folder_block(&text, server_id).contains(&format!("<Type>{legacy_type}</Type>")),
            "folder {server_id} must render Type {legacy_type} in its own element: {text}"
        );
    }
    assert!(
        !text.contains("<Type>12</Type>") && !text.contains("<Type>13</Type>"),
        "GetHierarchy must not emit a Type outside 1–6: {text}"
    );
    assert!(
        !text.contains("cal-folder"),
        "a CalDAV calendar folder must be excluded from GetHierarchy: {text}"
    );
    // [MS-ASCMD] §2.2.1.8/§6.19: the response root is `<Folders>`; a
    // `GetHierarchy` wrapper is not part of the response.
    assert!(
        text.contains("<Folders") && !text.contains("<GetHierarchy"),
        "the response root must be Folders: {text}"
    );
}

/// An EMPTY successful GetHierarchy still answers a `<Folders/>` root — an
/// empty body would leave the client with no hierarchy at all.
#[tokio::test]
async fn test_get_hierarchy_empty_response_root_is_folders() {
    // Email (and CardDAV) disabled: GetHierarchy then answers the EMPTY
    // branch, which is the branch this test exists to pin.
    let state = test_sync_state().await;
    let owner = "hierarchy-empty@example.com";
    let wbxml = Wbxml::new();
    let ctx = FolderCmdCtx {
        state: &state,
        owner,
        password: &SecretString::from("pw"),
        device_id: "dev",
        xml: "",
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "gh-empty",
    };
    let text = response_text(handle_get_hierarchy(&ctx).await).await;
    assert!(
        text.contains("<Folders") && !text.contains("<GetHierarchy"),
        "an empty response root must be Folders: {text}"
    );
    assert!(
        !text.contains("<Folder>"),
        "the empty branch must carry no folder children: {text}"
    );
}

/// FolderCreate must reject a missing or non-numeric `<Type>` as malformed
/// (Status 10) without creating a mailbox. The Type child is REQUIRED
/// ([MS-ASCMD] §2.2.3.186.2); defaulting an absent value to a mail folder
/// would create a mailbox the client never asked for.
#[tokio::test]
async fn test_folder_create_rejects_missing_or_malformed_type() {
    let state = test_ping_state().await;
    let owner = "fc-malformed@example.com";
    let wbxml = Wbxml::new();
    for xml in [
        // No <Type> child at all.
        r#"<?xml version="1.0" encoding="utf-8"?><FolderCreate xmlns="FolderHierarchy:"><SyncKey>0</SyncKey><ParentId>0</ParentId><DisplayName>My Folder</DisplayName></FolderCreate>"#,
        // Non-numeric <Type>.
        r#"<?xml version="1.0" encoding="utf-8"?><FolderCreate xmlns="FolderHierarchy:"><SyncKey>0</SyncKey><ParentId>0</ParentId><DisplayName>My Folder</DisplayName><Type>abc</Type></FolderCreate>"#,
    ] {
        let ctx = FolderCmdCtx {
            state: &state,
            owner,
            password: &SecretString::from("pw"),
            device_id: "dev",
            xml,
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "fc-malformed",
        };
        let text = response_text(handle_folder_create(&ctx).await).await;
        assert!(
            text.contains("<Status>10</Status>"),
            "a malformed Type must be Status 10, got: {text}"
        );
        assert!(
            state.storage.list_folders(owner).await.unwrap().is_empty(),
            "a malformed Type create must persist no folder row"
        );
    }
}

/// §16: GetItemEstimate against a stale watermark reports the invalid-key
/// status (4) rather than a wrong count the client would resume from.
#[tokio::test]
async fn test_get_item_estimate_stale_watermark_reports_invalid_key() {
    let state = test_ping_state().await;
    let owner = "stale-estimate@example.com";

    state
        .storage
        .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
        .await
        .expect("journal upsert");
    state
        .storage
        .set_sync_key(
            owner,
            "1::est-device",
            "keystored",
            Some("opaque-provider-state"),
        )
        .await
        .expect("stale watermark");
    state
        .storage
        .set_sync_key(owner, "1::other", "k2", Some("seq:50"))
        .await
        .expect("higher watermark");
    assert!(state.storage.prune_change_journal(owner).await.unwrap() > 0);

    let req = EasRequest {
        command: "GetItemEstimate".to_string(),
        sync_key: Some("keystored".to_string()),
        collection_id: Some("1".to_string()),
        device_id: Some("est-device".to_string()),
        ..Default::default()
    };
    let resp =
        handle_get_item_estimate(&state, owner, &req, &Wbxml::new(), false, "req-stale-est").await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>4</Status>"),
        "a stale watermark must report the invalid-key status, got: {text}"
    );
}

// ===================== Sync WindowSize (MS-ASCMD §2.2.3.199) ===========

/// Extract the first `<SyncKey>` value from a rendered collection XML.
fn first_sync_key(coll_xml: &str) -> String {
    let start = coll_xml
        .find("<SyncKey>")
        .expect("collection response must contain a SyncKey")
        + "<SyncKey>".len();
    let end = coll_xml[start..]
        .find("</SyncKey>")
        .expect("SyncKey must be closed")
        + start;
    coll_xml[start..end].to_string()
}

/// Same shape as `test_sync_state` but with the CalDAV backend
/// configured at an unroutable address, so the Tasks/Notes reconcile
/// path exercises its outage behavior (warn and serve the mirror).
async fn backend_outage_sync_state() -> Arc<AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        caldav_base: "http://127.0.0.1:1".to_string(),
        email_enabled: false,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// A Tasks Sync must survive a CalDAV backend outage: the reconcile is
/// skipped with a warning and the response still delivers the mirror
/// state, so an outage degrades to the pre-§15 behavior instead of
/// failing the collection.
#[tokio::test]
async fn test_local_content_sync_survives_backend_outage() {
    let state = backend_outage_sync_state().await;
    let user = "outage-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 2).await;

    let coll = tasks_collection("0", Some(50));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        xml.contains("<Status>1</Status>"),
        "collection must stay healthy during a backend outage: {xml}"
    );
    assert_eq!(
        xml.matches("<Add>").count(),
        2,
        "mirror state served: {xml}"
    );
}

/// In-memory AppState with JMAP pointed at unroutable loopback, for
/// exercising the gateway-local Tasks/Notes sync paths.
async fn test_sync_state() -> Arc<AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: false,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// Seed `count` tasks owned by `owner` with server ids task-000…
async fn seed_tasks(state: &AppState, owner: &str, count: usize) {
    for i in 0..count {
        state
            .storage
            .upsert_task(
                owner,
                &format!("task-{i:03}"),
                &crate::storage::TaskFields {
                    subject: Some(&format!("Task {i}")),
                    importance: Some(1),
                    sensitivity: Some(0),
                    start_date: None,
                    due_date: None,
                    utc_start_date: None,
                    utc_due_date: None,
                    complete: 0,
                    date_completed: None,
                    reminder_set: 0,
                    reminder_time: None,
                    categories: None,
                    body: Some("seed"),
                    caldav_href: None,
                    etag: None,
                    uid: None,
                },
            )
            .await
            .expect("seed task");
    }
}

fn tasks_collection(sync_key: &str, window: Option<usize>) -> SyncCollection {
    SyncCollection {
        sync_key: Some(sync_key.to_string()),
        collection_id: Some(crate::tasks::TASKS_COLLECTION_ID.to_string()),
        class: Some("Tasks".to_string()),
        window_size: window,
        get_changes: true,
        filter_type: None,
        conversation_mode: false,
        deletes_as_moves: true,
        options: None,
        xml: String::new(),
    }
}

#[test]
fn test_parse_global_window_size_only_direct_child_of_sync_root() {
    // Present at depth 1 (direct child of Sync) → parsed and clamped.
    assert_eq!(
        parse_global_window_size(
            r#"<Sync xmlns="AirSync:"><WindowSize>25</WindowSize><Collections/></Sync>"#
        ),
        Some(25)
    );
    // Absent → None.
    assert_eq!(
        parse_global_window_size(r#"<Sync xmlns="AirSync:"><Collections/></Sync>"#),
        None
    );
    // Per-collection WindowSize only → NOT a global limit.
    assert_eq!(
        parse_global_window_size(
            r#"<Sync xmlns="AirSync:"><Collections><Collection><WindowSize>25</WindowSize></Collection></Collections></Sync>"#
        ),
        None,
        "per-collection WindowSize must not be mistaken for the global limit"
    );
    // Spec clamps: 0 and >512 are interpreted as 512 (MS-ASCMD §2.2.3.199).
    assert_eq!(
        parse_global_window_size(r#"<Sync xmlns="AirSync:"><WindowSize>0</WindowSize></Sync>"#),
        Some(512)
    );
    assert_eq!(
        parse_global_window_size(r#"<Sync xmlns="AirSync:"><WindowSize>600</WindowSize></Sync>"#),
        Some(512)
    );
    // Empty element → treated as absent.
    assert_eq!(
        parse_global_window_size(r#"<Sync xmlns="AirSync:"><WindowSize/></Sync>"#),
        None
    );
}

#[test]
fn test_effective_sync_window_spec_table() {
    // No global budget: per-collection rules only (absent → 100, 0 → 512,
    // >512 → 512, else verbatim).
    assert_eq!(effective_sync_window(None, None), 100);
    assert_eq!(effective_sync_window(Some(0), None), 512);
    assert_eq!(effective_sync_window(Some(513), None), 512);
    assert_eq!(effective_sync_window(Some(25), None), 25);
    // Global budget clamps the per-collection value.
    assert_eq!(effective_sync_window(Some(25), Some(10)), 10);
    assert_eq!(effective_sync_window(None, Some(10)), 10);
    assert_eq!(effective_sync_window(Some(0), Some(10)), 10);
    assert_eq!(effective_sync_window(Some(200), Some(300)), 200);
    // A global budget of 0 exhausts the window before any collection runs.
    assert_eq!(effective_sync_window(Some(50), Some(0)), 0);
}

#[test]
fn test_count_sync_commands_counts_all_command_kinds() {
    assert_eq!(
        count_sync_commands(
            "<Commands><Add>1</Add><Change>2</Change><Delete>3</Delete></Commands><Status>1</Status>"
        ),
        3
    );
    assert_eq!(count_sync_commands("<Status>1</Status>"), 0);
}

#[test]
fn test_collapse_email_ops_across_chained_batches() {
    // RFC 8621 §4.4.5 keeps created/updated/destroyed disjoint within one
    // Email/changes response, but chained hasMoreChanges batches can
    // repeat an id. One surviving op per id, first-occurrence order.
    use PendingEmailOp as P;
    let id = |s: &str| s.to_string();

    // add then delete: the message did not exist at the diff base and no
    // longer exists — nothing to tell the client.
    assert!(collapse_email_ops(vec![P::add(id("m1")), P::delete(id("m1")),]).is_empty());

    // add then change: still one add, rendered from current state.
    assert_eq!(
        collapse_email_ops(vec![P::add(id("m1")), P::change(id("m1"))]),
        vec![P::add(id("m1"))]
    );

    // repeated changes: one change.
    assert_eq!(
        collapse_email_ops(vec![P::change(id("m1")), P::change(id("m1"))]),
        vec![P::change(id("m1"))]
    );

    // change then delete: existed at the base, gone now — a delete.
    assert_eq!(
        collapse_email_ops(vec![P::change(id("m1")), P::delete(id("m1"))]),
        vec![P::delete(id("m1"))]
    );

    // delete then add cannot occur (JMAP ids are never reused), but the
    // last op must win deterministically if a backend misbehaves.
    assert_eq!(
        collapse_email_ops(vec![P::delete(id("m1")), P::add(id("m1"))]),
        vec![P::add(id("m1"))]
    );

    // Independent ids keep their first-occurrence order.
    assert_eq!(
        collapse_email_ops(vec![
            P::change(id("a")),
            P::add(id("b")),
            P::change(id("b")),
            P::add(id("c")),
            P::delete(id("c")),
            P::delete(id("d")),
        ]),
        vec![
            P::change(id("a")),
            P::add(id("b")),
            // c: first op is add, last is delete — dropped.
            P::delete(id("d")),
        ]
    );
}

/// A previously delivered message that left the mailbox on one
/// `queryChanges` page and re-entered it on a LATER page must reach the
/// client as an in-place `<Change>`, never a second `<Add>`: the per-page
/// classifier cannot see the other page, so the decision is made on the
/// delivered ledger alone.
#[test]
fn test_classify_query_change_ops_cross_page_readd_is_change() {
    use PendingEmailOp as P;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let delivered = HashSet::from([String::from("m9")]);

    let page_one = classify_query_change_ops(&[], &s(&["m9"]), &[], &delivered);
    assert_eq!(page_one, vec![P::delete("m9".into())]);
    let page_two = classify_query_change_ops(&s(&["m9"]), &[], &[], &delivered);
    assert_eq!(
        page_two,
        vec![P::change("m9".into())],
        "a re-added delivered id is an in-place update"
    );
    let mut both = page_one;
    both.extend(page_two);
    assert_eq!(
        collapse_email_ops(both),
        vec![P::change("m9".into())],
        "the collapsed window reports one Change, not Delete+Add"
    );

    // A message the collection never delivered stays an `<Add>` even when
    // the server reports it as both added and removed.
    assert_eq!(
        classify_query_change_ops(&s(&["new"]), &s(&["new"]), &[], &delivered),
        vec![P::add("new".into())]
    );
}

#[test]
fn test_classify_query_change_ops_maps_add_remove_and_in_place() {
    use PendingEmailOp as P;
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

    // A pure arrival is an Add; a pure departure is a Delete.
    assert_eq!(
        classify_query_change_ops(&s(&["m1"]), &[], &[], &HashSet::new()),
        vec![P::add("m1".into())]
    );
    assert_eq!(
        classify_query_change_ops(&[], &s(&["m2"]), &[], &HashSet::new()),
        vec![P::delete("m2".into())]
    );

    // An id in BOTH lists with NO prior delivery: this mailbox newly
    // matches (message moved in), so it's an `<Add>`, not a `<Change>`.
    assert_eq!(
        classify_query_change_ops(&s(&["m3"]), &s(&["m3"]), &[], &HashSet::new()),
        vec![P::add("m3".into())]
    );
    assert_eq!(
        collapse_email_ops(classify_query_change_ops(
            &s(&["m3"]),
            &s(&["m3"]),
            &[],
            &HashSet::new()
        ),),
        vec![P::add("m3".into())]
    );

    // An overlap id previously delivered by this collection is an in-place
    // `<Change>`.
    assert_eq!(
        classify_query_change_ops(
            &s(&["m3"]),
            &s(&["m3"]),
            &[],
            &HashSet::from([String::from("m3")]),
        ),
        vec![P::change("m3".into())]
    );

    // Mixed page: adds then deletes, each id classified independently,
    // an overlapping id not previously delivered is an `<Add>`.
    assert_eq!(
        classify_query_change_ops(&s(&["a", "b"]), &s(&["b", "c"]), &[], &HashSet::new()),
        vec![
            P::add("a".into()),
            P::add("b".into()),
            P::delete("c".into()),
        ]
    );
    // Mixed page with b previously delivered: overlap is a `<Change>`.
    assert_eq!(
        classify_query_change_ops(
            &s(&["a", "b"]),
            &s(&["b", "c"]),
            &[],
            &HashSet::from([String::from("b")]),
        ),
        vec![
            P::add("a".into()),
            P::change("b".into()),
            P::delete("c".into()),
        ]
    );

    // `updated` ids previously delivered are in-place `<Change>` ops;
    // ids not yet delivered are `<Add>`.
    assert_eq!(
        classify_query_change_ops(
            &[],
            &[],
            &s(&["m1", "m2"]),
            &HashSet::from([String::from("m1")]),
        ),
        vec![P::change("m1".into()), P::add("m2".into())]
    );
    // `updated` id also in `added` takes the `added` classification.
    assert_eq!(
        classify_query_change_ops(&s(&["m1"]), &[], &s(&["m1"]), &HashSet::new(),),
        vec![P::add("m1".into())]
    );
}

#[tokio::test]
async fn test_email_delta_sync_uses_mailbox_scoped_query_changes() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;
    use tokio::sync::Mutex as TokioMutex;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        calls: StdArc<TokioMutex<Vec<Value>>>,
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
            ctl.calls
                .lock()
                .await
                .push(json!({"method": name, "args": args.clone()}));
            let result = match name {
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m1", "index": 0}],
                    "removed": ["m2"],
                }),
                "Email/get" => json!({
                    "accountId": "a",
                    "state": "S1",
                    "list": [{
                        "id": "m1",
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
                    }],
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
    let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let ctl = Ctl {
        base: base.clone(),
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
        jmap_base: base.clone(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_delta_sync(&EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    })
    .await
    .unwrap();

    let recorded = calls.lock().await.clone();
    let qc = recorded
        .iter()
        .find(|c| c.get("method").and_then(|m| m.as_str()) == Some("Email/queryChanges"))
        .expect("delta must issue Email/queryChanges");
    assert_eq!(
        qc["args"]["filter"]["inMailbox"], "mbx-inbox",
        "delta must scope the feed to the collection's own mailbox"
    );
    assert!(
        recorded
            .iter()
            .all(|c| c.get("method").and_then(|m| m.as_str()) != Some("Email/changes")),
        "the account-wide Email/changes must never drive a single collection"
    );
    assert!(
        xml.contains("<Add><ServerId>") && xml.contains("<Delete><ServerId>"),
        "an arrival renders as Add and a departure as Delete: {xml}"
    );
}

/// A transient mailbox-role resolution failure must FAIL CLOSED: the whole
/// email Sync returns an error (the caller answers Status 5) with the stored
/// query state untouched. Flattening the error to "no mailbox" would make
/// the delta clear its stored token and answer an empty success window,
/// losing every change made during the outage until a full re-prime.
#[tokio::test]
async fn test_email_sync_mailbox_resolution_failure_preserves_token() {
    use crate::models::AppState;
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
        // A transient backend failure on the role-resolution query.
        let has_query = req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .map(|calls| {
                calls
                    .iter()
                    .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Mailbox/query"))
            })
            .unwrap_or(false);
        if has_query {
            return axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("backend down"))
                .unwrap();
        }
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                serde_json::to_vec(&json!({"methodResponses": [], "sessionState": "s"})).unwrap(),
            ))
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "oldkey",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;

    assert!(
        result.is_err(),
        "a mailbox-resolution failure must fail the Sync closed, not answer empty: {result:?}"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "the stored query state must be preserved so the delta can resume"
    );
}

/// [MS-ASCMD] §2.2.3.181.4: a non-zero incoming `SyncKey` on the DELTA path
/// MUST match the key this collection last issued. A stale key (the client
/// retrying its last received key after a lost response) must answer Status 3
/// + SyncKey 0 so the client re-primes, rather than being diffed against the
/// NEWER stored token/baseline (which would silently swallow a flag-only
/// `<Change>` the lost response carried). A never-issued key is equally
/// rejected.
#[tokio::test]
async fn test_email_delta_rejects_stale_key_with_status_3() {
    use crate::models::AppState;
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
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                _ => json!({"accountId":"a"}),
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({"methodResponses": responses, "sessionState": "s"}))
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // A completed prime stored `key-1`; no cursor is present, so a non-zero
    // key routes to the DELTA path where the key is validated.
    state
        .storage
        .set_sync_key(owner, &scoped, "key-1", Some("QS0"))
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    // The client retries its LAST RECEIVED key `key-0` — never issued.
    let xml = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "key-0",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("a stale key must answer a Status 3 body, not an error");
    assert!(
        xml.contains("<Status>3</Status>"),
        "a stale non-zero key must force a re-prime: {xml}"
    );
    assert!(
        xml.contains("<SyncKey>0</SyncKey>"),
        "Status 3 must carry SyncKey 0: {xml}"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("key-1".to_string(), Some("QS0".to_string()))),
        "the stored key/state must be untouched by a rejected stale Sync"
    );
}

/// A delta whose undelivered remainder cannot be made durable must FAIL
/// CLOSED: it may not acknowledge the delivered window with Status 1 +
/// `<MoreAvailable/>` while the stored JMAP token still sits at the old
/// state (the next delta would then re-diff and replay the already-delivered
/// commands as duplicate Adds/Deletes, and the client could never drain the
/// delta while storage stays broken). It must return a retryable error, leave
/// the stored token untouched, and leave no queue behind — then drain
/// cleanly once storage recovers.
#[tokio::test]
async fn test_email_delta_overflow_queue_persist_failure_fails_closed() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        let base = ctl.base;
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
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                // Two arrivals so a window of 1 leaves a non-empty remainder.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m1", "index": 0}, {"id": "m2", "index": 1}],
                    "removed": [],
                }),
                // Render bodies for the explicitly requested ids; the
                // keyword scan's back-referenced `#ids` is empty here.
                "Email/get" => {
                    let ids = args
                        .get("ids")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let list: Vec<Value> = ids
                        .iter()
                        .filter_map(|id| id.as_str())
                        .map(|id| {
                            json!({
                                "id": id,
                                "blobId": format!("b-{id}"),
                                "threadId": format!("t-{id}"),
                                "mailboxIds": {"mbx-inbox": true},
                                "keywords": {},
                                "subject": "hello",
                                "from": [],
                                "to": [],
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
                // Empty live mailbox → the keyword scan finds nothing.
                "Email/query" => {
                    json!({"accountId": "a", "queryState": "S1", "ids": [], "total": 0, "position": 0})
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();

    // Poison the overflow-queue write so `set_email_sync_pending` fails.
    sqlx::query(
        "CREATE TRIGGER poison_pending BEFORE INSERT ON email_sync_pending \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let ctx = EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 1,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    };

    let result = handle_email_delta_sync(&ctx).await;
    assert!(
        result.is_err(),
        "an unpersistable overflow queue must not be acknowledged: {result:?}"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "the stored sync key/token must be untouched on the fail-closed path"
    );
    assert!(
        state
            .storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "no queue may be left behind when the persist failed"
    );

    // Storage recovers: the same delta now drains cleanly — the delivered
    // window is acknowledged and the remainder is durably queued.
    sqlx::query("DROP TRIGGER poison_pending")
        .execute(state.storage.pool())
        .await
        .unwrap();
    let xml = handle_email_delta_sync(&ctx)
        .await
        .expect("delta must succeed once storage recovers");
    assert!(
        xml.contains("<Status>1</Status>") && xml.contains("<MoreAvailable/>"),
        "the recovered delta acknowledges the clipped window: {xml}"
    );
    assert!(
        state
            .storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap()
            .is_some(),
        "the recovered delta durably queues its remainder"
    );
}

/// Draining a persisted overflow queue must commit the queue removal AND
/// the stored key/token advance TOGETHER. If the queue were removed but the
/// key write failed (or vice versa), the next delta would recompute the
/// whole change set — or re-deliver the stale queue — and the client would
/// see duplicate Adds/Changes/Deletes. The drain therefore runs in one
/// transaction and FAILS CLOSED (retryable) on any write error, leaving the
/// queue and token untouched.
#[tokio::test]
async fn test_email_delta_queue_drain_is_atomic_and_fails_closed() {
    use crate::models::AppState;
    use std::sync::Arc as StdArc;

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        // No JMAP call is made for a queued delete, so an unroutable base
        // is fine and keeps the test hermetic.
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    // A single-op queue that fits the window, so the drain branch runs and
    // the delivered op (a delete) needs no JMAP round-trip.
    state
        .storage
        .set_email_sync_pending(
            owner,
            &scoped,
            r#"[{"op":"delete","id":"m1"}]"#,
            "Sbase",
            &[],
        )
        .await
        .unwrap();

    // Poison the key advance so the transaction's second write aborts.
    sqlx::query(
        "CREATE TRIGGER poison_sync_key BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let ctx = EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    };

    let result = handle_email_delta_sync(&ctx).await;
    assert!(
        result.is_err(),
        "a drain whose key advance fails must not be acknowledged: {result:?}"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "the stored sync key/token must be untouched on the drain-failure path"
    );
    assert!(
        state
            .storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap()
            .is_some(),
        "the queue must survive a failed drain (the DELETE rolls back with the key write)"
    );

    // Storage recovers: the same drain commits both writes atomically.
    sqlx::query("DROP TRIGGER poison_sync_key")
        .execute(state.storage.pool())
        .await
        .unwrap();
    let xml = handle_email_delta_sync(&ctx)
        .await
        .expect("the drain must succeed once storage recovers");
    assert!(
        xml.contains("<Delete><ServerId>") && !xml.contains("<MoreAvailable/>"),
        "the recovered drain delivers the queued delete and completes: {xml}"
    );
    assert!(
        state
            .storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "the drained queue must be removed"
    );
    assert_eq!(
        state
            .storage
            .get_sync_key(owner, &scoped)
            .await
            .unwrap()
            .map(|(_, token)| token),
        Some(Some("Sbase".to_string())),
        "the stored token must advance to the queue's base state"
    );
}

/// A drain must CLAIM the queue: two overlapping Sync requests can both
/// read and render the same queued operations, and without a claim the
/// second `DELETE` would remove zero rows yet still advance the token and
/// acknowledge a window it did not own. `drain_email_sync_queue` therefore
/// gates on the `DELETE`'s `rows_affected`: the first caller gets `true`,
/// every later caller gets `false` with the stored token left untouched.
#[tokio::test]
async fn test_email_delta_queue_drain_claims_and_loser_does_not_advance() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");

    storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    let ops1 = r#"[{"op":"delete","id":"m1"}]"#;
    storage
        .set_email_sync_pending(owner, &scoped, ops1, "Sbase", &[])
        .await
        .unwrap();

    // The first drain claims the queue and advances the token.
    let won = storage
        .drain_email_sync_queue(owner, &scoped, ops1, "newkey", "Sbase", &[])
        .await
        .unwrap();
    assert!(won, "the first drain must claim the queue");

    // A second drain (the losing overlapping Sync) deletes zero rows and
    // must NOT advance the token: the stored key/token stay at the
    // winner's values, and the call reports the claim loss.
    let lost = storage
        .drain_email_sync_queue(owner, &scoped, ops1, "loserkey", "Sloser", &[])
        .await
        .unwrap();
    assert!(
        !lost,
        "a second drain must report the queue already claimed"
    );
    assert_eq!(
        storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("newkey".to_string(), Some("Sbase".to_string()))),
        "the losing drain must not overwrite the winner's key/token"
    );
}

/// A drain is bound to the EXACT queue row it rendered (`ops_json` AND
/// `base_state`). If an overlapping Sync REPLACED the queue between the
/// read and the drain, the stale drain must delete zero rows, report
/// `Ok(false)`, leave the stored token untouched, and leave the
/// replacement queue intact for the next Sync to drain — otherwise its
/// flag-only operations would be advanced past without being rendered.
#[tokio::test]
async fn test_email_delta_queue_drain_binds_to_rendered_payload() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");

    storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    let rendered = r#"[{"op":"delete","id":"m1"}]"#;
    storage
        .set_email_sync_pending(owner, &scoped, rendered, "Sbase", &[])
        .await
        .unwrap();
    // A concurrent Sync replaces the queue with a NEW payload.
    let replacement = r#"[{"op":"change","id":"m2"}]"#;
    storage
        .set_email_sync_pending(owner, &scoped, replacement, "Sbase2", &[])
        .await
        .unwrap();

    // The stale drain (rendered payload) must lose the claim.
    let claimed = storage
        .drain_email_sync_queue(owner, &scoped, rendered, "newkey", "Sbase", &[])
        .await
        .unwrap();
    assert!(
        !claimed,
        "a drain must not claim a queue row it did not render"
    );
    assert_eq!(
        storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "a stale drain must not advance the stored token"
    );
    assert_eq!(
        storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap(),
        Some((replacement.to_string(), "Sbase2".to_string())),
        "the replacement queue must survive for the next Sync to drain"
    );
}

/// A transient `folder_map` read failure during a Class-omitted Sync must
/// fail the collection closed (retryable Status 6), NOT fall through to the
/// unsupported-collection Status 4: a custom folder would otherwise never
/// sync until a manual re-prime.
#[tokio::test]
async fn test_sync_collection_class_omitted_folder_read_failure_fails_closed() {
    let state = test_sync_state().await;
    let owner = "user@example.com";
    let device = "device-failclosed";
    // Poison the folder_map read the Class-omitted routing performs.
    sqlx::query("DROP TABLE folder_map")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let coll = SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some("custom-mail-folder".to_string()),
        class: None,
        ..Default::default()
    };
    let ctx = SyncCtx {
        state: &state,
        username: owner,
        password: &SecretString::from("pw"),
        wbxml: &Wbxml::new(),
        as_wbxml: false,
        request_id: "test-req",
        device_id: device,
        global_window_size: None,
    };
    let resp = handle_sync_collections(&ctx, &[coll]).await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>5</Status>"),
        "a folder-map read failure must fail the collection closed: {text}"
    );
    assert!(
        !text.contains("<Status>4</Status>"),
        "it must not be misreported as an unsupported collection: {text}"
    );
}

/// A SYSTEM collection's class is inferable from its id alone, so a
/// Class-omitted Sync of one must NOT touch `folder_map` and must instead
/// reach the LIVE email handler: with the mapping table unavailable and a
/// backend that resolves the role to an empty mailbox, the collection still
/// succeeds with Status 1.
#[tokio::test]
async fn test_sync_collection_class_omitted_system_folder_ignores_folder_map() {
    use crate::models::AppState;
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

    // The Junk role resolves to NO mailbox and the mailbox query is empty:
    // the delta scopes to nothing and succeeds with an empty window.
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
            let result = match name {
                "Mailbox/query" => {
                    json!({"accountId":"a","ids":[],"total":0,"queryState":"q0"})
                }
                "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[]}),
                "Email/queryChanges" => json!({
                    "accountId": "a", "oldQueryState": "q0", "newQueryState": "q1",
                    "added": [], "removed": []
                }),
                _ => json!({"accountId":"a"}),
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({"methodResponses": responses, "sessionState": "s"}))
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    let owner = "user@example.com";
    let device = "device-system";
    sqlx::query("DROP TABLE folder_map")
        .execute(state.storage.pool())
        .await
        .unwrap();

    // Collection "12" is the system Junk Email folder: no Class needed.
    let coll = SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some("12".to_string()),
        class: None,
        ..Default::default()
    };
    let ctx = SyncCtx {
        state: &state,
        username: owner,
        password: &SecretString::from("pw"),
        wbxml: &Wbxml::new(),
        as_wbxml: false,
        request_id: "test-req",
        device_id: device,
        global_window_size: None,
    };
    let resp = handle_sync_collections(&ctx, &[coll]).await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Class>Email</Class>"),
        "a system folder must route by id, never via folder_map: {text}"
    );
    assert!(
        text.contains("<Status>1</Status>"),
        "the live email handler must answer the empty window with Status 1: {text}"
    );
}

/// The email delta must surface a flag (`keywords`) change that
/// `Email/queryChanges` cannot report — it tracks only query-set
/// membership — by diffing the live mailbox against the stored keyword
/// baseline.
#[tokio::test]
async fn test_email_delta_reports_keyword_change_from_baseline() {
    use crate::models::AppState;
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    // Baseline: m1 was UNREAD. The live mailbox now reports `$seen`, so the
    // delta must emit a Change even though the query feed is silent.
    state
        .storage
        .set_email_keyword_baseline(owner, &scoped, "{\"m1\":[]}")
        .await
        .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_delta_sync(&EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    })
    .await
    .unwrap();

    assert!(
        xml.contains("<Change><ServerId>"),
        "a flag change invisible to Email/queryChanges must render a Change: {xml}"
    );
    assert!(
        !xml.contains("<Add><ServerId>"),
        "the message did not enter the mailbox, so it must not be an Add: {xml}"
    );
    // The baseline advanced to the observed keywords.
    let baseline = state
        .storage
        .get_email_keyword_baseline(owner, &scoped)
        .await
        .unwrap()
        .expect("baseline persisted after a delivered change");
    assert!(
        baseline.contains("\"$seen\""),
        "baseline must record the new keyword set: {baseline}"
    );
}

/// With no stored baseline, the first delta captures one WITHOUT reporting
/// every message as an update (the client already has them from the prime).
#[tokio::test]
async fn test_email_delta_captures_baseline_without_reporting_updates() {
    use crate::models::AppState;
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
                    "list": [{
                        "id": "m1",
                        "mailboxIds": {"mbx-inbox": true},
                        "keywords": {"$seen": true},
                    }],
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_delta_sync(&EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    })
    .await
    .unwrap();

    assert!(
        !xml.contains("<Change><ServerId>") && !xml.contains("<Add><ServerId>"),
        "no prior baseline: the first delta must not report every message: {xml}"
    );
    let baseline = state
        .storage
        .get_email_keyword_baseline(owner, &scoped)
        .await
        .unwrap()
        .expect("the first delta captures the baseline");
    assert!(
        baseline.contains("\"m1\""),
        "baseline keyed by email id: {baseline}"
    );
}

/// A delivered `<Add>` must seed the flag baseline for the new message, so a
/// flag edit before the rotating scan reaches it is still reported (the
/// `queryChanges` feed cannot report it, and without a baseline row the
/// first observation would be recorded as a fresh capture).
#[tokio::test]
async fn test_email_delta_seeds_baseline_for_delivered_add() {
    use crate::models::AppState;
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
                "id": "m2",
                "blobId": "b2",
                "threadId": "t2",
                "mailboxIds": {"mbx-inbox": true},
                "keywords": {"$seen": true},
                "subject": "fresh",
                "from": [{"name": "S", "email": "s@example.com"}],
                "to": [{"name": "R", "email": "r@example.com"}],
                "receivedAt": "2026-11-10T12:00:00Z",
                "sentAt": "2026-11-10T12:00:00Z",
                "size": 10,
                "preview": "hi",
                "hasAttachment": false
            });
            let result = match name {
                // The new message entered the mailbox: it is an Add.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m2", "index": 0}],
                    "removed": [],
                }),
                // The rotating scan window starts past the new message, so
                // it is never observed by the scan in this delta.
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": [],
                    "total": 0,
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    // An empty baseline exists, but no row for the new message m2.
    state
        .storage
        .set_email_keyword_baseline(owner, &scoped, "{}")
        .await
        .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_delta_sync(&EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    })
    .await
    .unwrap();

    assert!(
        xml.contains("<Add><ServerId>"),
        "m2 must be delivered: {xml}"
    );
    let row = state
        .storage
        .get_email_keyword(owner, &scoped, "m2")
        .await
        .unwrap();
    assert_eq!(
        row,
        Some(vec!["$seen".to_string()]),
        "a delivered Add must seed the flag baseline for the new message"
    );
}

/// The seed written for a delivered `<Add>` must WIN over the older scan
/// snapshot: the scan captures its page's keywords before the response is
/// rendered, so a message that is BOTH in the scan window and delivered as
/// an Add would otherwise have its fresh seed overwritten by the stale
/// snapshot, forcing a duplicate flag `<Change>` on the next delta.
#[tokio::test]
async fn test_email_delta_add_seed_wins_over_stale_scan_snapshot() {
    use crate::models::AppState;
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
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                // The new message entered the mailbox: it is an Add.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m2", "index": 0}],
                    "removed": [],
                }),
                // The rotating scan window ALSO observes m2.
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": ["m2"],
                    "total": 1,
                    "position": 0,
                }),
                "Email/get" => {
                    // The scan uses a `#ids` back-reference; the Add render
                    // uses an explicit `ids` array. The scan snapshot reports
                    // m2 as flag-less (captured before the fresh flags),
                    // while the render sees the current `$seen`.
                    let is_scan = args.get("#ids").is_some();
                    let keywords = if is_scan {
                        json!({})
                    } else {
                        json!({"$seen": true})
                    };
                    json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [{
                            "id": "m2",
                            "blobId": "b2",
                            "threadId": "t2",
                            "mailboxIds": {"mbx-inbox": true},
                            "keywords": keywords,
                            "subject": "fresh",
                            "from": [{"name": "S", "email": "s@example.com"}],
                            "to": [{"name": "R", "email": "r@example.com"}],
                            "receivedAt": "2026-11-10T12:00:00Z",
                            "sentAt": "2026-11-10T12:00:00Z",
                            "size": 10,
                            "preview": "hi",
                            "hasAttachment": false
                        }],
                    })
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    // A baseline exists for m2 that DIFFERS from the scan's snapshot (so the
    // scan produces an upsert that would clobber the fresh seed).
    state
        .storage
        .upsert_email_keyword(owner, &scoped, "m2", &["$flagged".to_string()])
        .await
        .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_delta_sync(&EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    })
    .await
    .unwrap();

    assert!(
        xml.contains("<Add><ServerId>"),
        "m2 must be delivered as an Add: {xml}"
    );
    // The delivered Add's fresh seed must survive the stale scan snapshot.
    let row = state
        .storage
        .get_email_keyword(owner, &scoped, "m2")
        .await
        .unwrap();
    assert_eq!(
        row,
        Some(vec!["$seen".to_string()]),
        "the delivered Add's seed must win over the older scan snapshot"
    );
}

/// A failed baseline SEED for a delivered `<Add>` must fail the whole delta
/// closed (Status 5) with the stored token untouched and no overflow queue,
/// so the next Sync re-derives and re-delivers the same Add. Acknowledging
/// the Add without its baseline would let the rotating scan record the
/// message's keywords as a first observation (no `<Change>`), leaving the
/// client's flags stale.
#[tokio::test]
async fn test_email_delta_add_seed_failure_fails_closed() {
    use crate::models::AppState;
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
                // The new message entered the mailbox: it is an Add.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m2", "index": 0}],
                    "removed": [],
                }),
                // Empty live mailbox → the rotating scan finds nothing.
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": [],
                    "total": 0,
                    "position": 0,
                }),
                "Email/get" => json!({
                    "accountId": "a",
                    "state": "S1",
                    "list": [{
                        "id": "m2",
                        "blobId": "b2",
                        "threadId": "t2",
                        "mailboxIds": {"mbx-inbox": true},
                        "keywords": {"$seen": true},
                        "subject": "fresh",
                        "from": [],
                        "to": [],
                        "receivedAt": "2026-11-10T12:00:00Z",
                        "sentAt": "2026-11-10T12:00:00Z",
                        "size": 10,
                        "preview": "hi",
                        "hasAttachment": false
                    }],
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    // Poison the baseline seed write so the delivered Add's seed fails.
    sqlx::query(
        "CREATE TRIGGER poison_kw BEFORE INSERT ON email_keyword_baseline \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let ctx = EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    };

    let result = handle_email_delta_sync(&ctx).await;
    assert!(
        result.is_err(),
        "an Add whose baseline seed failed must not be acknowledged: {result:?}"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "the stored sync key/token must be untouched on the seed-failure path"
    );
    assert!(
        state
            .storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "no queue may be left behind when the seed failed"
    );

    // Storage recovers: the same delta now delivers the Add AND seeds it.
    sqlx::query("DROP TRIGGER poison_kw")
        .execute(state.storage.pool())
        .await
        .unwrap();
    let xml = handle_email_delta_sync(&ctx).await.unwrap();
    assert!(
        xml.contains("<Add><ServerId>"),
        "m2 must be delivered: {xml}"
    );
    assert_eq!(
        state
            .storage
            .get_email_keyword(owner, &scoped, "m2")
            .await
            .unwrap(),
        Some(vec!["$seen".to_string()]),
        "the retry must seed the baseline for the delivered Add"
    );
}

/// A transient `Email/get` failure for a queued created/changed op must fail
/// the delta closed (Status 5) with the stored token untouched — NOT be
/// treated as a vanished item that is silently dropped. Otherwise a
/// transient backend error loses the email change permanently.
#[tokio::test]
async fn test_email_delta_fetch_error_fails_closed_not_vanished() {
    use crate::models::AppState;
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
        // A transient backend error on the Email/get (the fetch that renders
        // the queued op). Return a 500 so `get_emails` errors.
        let has_get = req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .map(|calls| {
                calls
                    .iter()
                    .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/get"))
            })
            .unwrap_or(false);
        if has_get {
            return axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("backend down"))
                .unwrap();
        }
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
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m2", "index": 0}],
                    "removed": [],
                }),
                "Email/query" => json!({
                    "accountId": "a",
                    "queryState": "S1",
                    "ids": [],
                    "total": 0,
                    "position": 0,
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let ctx = EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    };

    let result = handle_email_delta_sync(&ctx).await;
    assert!(
        result.is_err(),
        "a transient Email/get failure must not be treated as a vanished item: {result:?}"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "the stored sync key/token must be untouched on the fetch-failure path"
    );
    assert!(
        state
            .storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "no queue may be left behind when the fetch failed"
    );
}

/// A FAILED baseline read must not be treated as a missing row: doing so
/// would record the new keywords as a fresh capture and swallow the flag
/// change. The scan must stop and HOLD its rotating position so the next
/// sweep re-reads the same window.
#[tokio::test]
async fn test_email_keyword_scan_holds_position_on_baseline_read_error() {
    use crate::models::AppState;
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
                // Quiet membership feed: the only change source is the scan.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [],
                    "removed": [],
                }),
                // One id per page, far more pages than the scan bound.
                "Email/query" => {
                    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                    last_query_ids = vec![format!("m{position}")];
                    json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": last_query_ids,
                        "total": 100_000,
                        "position": position,
                    })
                }
                "Email/get" => {
                    let list: Vec<Value> = last_query_ids
                        .iter()
                        .map(|id| json!({"id": id, "keywords": {}}))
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();
    // Seed the FIRST scan page's row with a BLOB value. SQLite keeps BLOBs
    // as BLOBs even in a TEXT-affinity column, so the typed `String` decode
    // in `get_email_keyword` FAILS — exercising the read-error path — while
    // writes to any other row still succeed.
    sqlx::query(
        "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json) \
             VALUES (?1, ?2, 'm0', x'00ff')",
    )
    .bind(owner)
    .bind(&scoped)
    .execute(state.storage.pool())
    .await
    .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let _ = handle_email_delta_sync(&EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    })
    .await
    .unwrap();

    // The failed read holds the position at the start of the affected page
    // (0) instead of sweeping the whole bounded window past it.
    let position = state
        .storage
        .get_email_keyword_scan_position(owner, &scoped)
        .await
        .unwrap();
    assert_eq!(
        position, 0,
        "a failed baseline read must hold the rotating scan position"
    );
}

/// A FAILED sync-token write must fail the delta closed AND must not advance
/// the flag baseline. If the token write failed silently while the baseline
/// advanced, a later `Email/queryChanges` from the stale stored token would
/// not re-report a flag-only `<Change>` (the feed reports membership only),
/// so the client would never learn about that edit. The delta must return an
/// error with the stored token untouched, and the baseline row (observed by
/// the scan) must NOT have been persisted.
#[tokio::test]
async fn test_email_delta_token_write_failure_does_not_advance_baseline() {
    use crate::models::AppState;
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
                // Quiet membership feed: the only change source is the scan.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [],
                    "removed": [],
                }),
                // A single live message so the scan observes (and would
                // persist) a baseline row.
                "Email/query" => {
                    last_query_ids = vec!["m0".to_string()];
                    json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": last_query_ids,
                        "total": 1,
                        "position": 0,
                    })
                }
                "Email/get" => {
                    let list: Vec<Value> = last_query_ids
                        .iter()
                        .map(|id| json!({"id": id, "keywords": {"$seen": true}}))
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();

    // Poison the sync-token write so the token commit fails.
    sqlx::query(
        "CREATE TRIGGER poison_sync_key BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let ctx = EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 512,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    };

    let result = handle_email_delta_sync(&ctx).await;
    assert!(
        result.is_err(),
        "a failed token write must not be acknowledged: {result:?}"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "the stored sync key/token must be untouched on the token-failure path"
    );
    assert!(
        state
            .storage
            .get_email_keyword(owner, &scoped, "m0")
            .await
            .unwrap()
            .is_none(),
        "the flag baseline must NOT advance when the token write failed"
    );

    // Storage recovers: the same delta commits the token AND the baseline.
    sqlx::query("DROP TRIGGER poison_sync_key")
        .execute(state.storage.pool())
        .await
        .unwrap();
    let xml = handle_email_delta_sync(&ctx)
        .await
        .expect("the delta must succeed once storage recovers");
    assert!(
        xml.contains("<Status>1</Status>"),
        "the recovered delta acknowledges the window: {xml}"
    );
    assert_eq!(
        state
            .storage
            .get_email_keyword(owner, &scoped, "m0")
            .await
            .unwrap(),
        Some(vec!["$seen".to_string()]),
        "the recovered delta persists the baseline row"
    );
}

/// A CLIPPED delta window (one that queues a remainder) commits the
/// overflow queue AND the response key in ONE transaction. If that write
/// fails, BOTH roll back and the delta refuses to acknowledge the window
/// (retryable error): the stored key stays at the pre-delta state, so a
/// retry re-derives the delivered ops from the unchanged token rather than
/// draining a queue whose `base_state` already sits past them (losing the
/// window's `deliver` ops, which are not queued).
#[tokio::test]
async fn test_email_delta_clipped_write_failure_rolls_back_queue_and_key() {
    use crate::models::AppState;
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
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                // Two arrivals so a window of 1 leaves a non-empty remainder
                // and drives the CLIPPED branch.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [{"id": "m1", "index": 0}, {"id": "m2", "index": 1}],
                    "removed": [],
                }),
                // The scan's page: one live message m0 (never delivered by
                // the membership feed), so the scan produces an upsert the
                // clipped branch would otherwise persist.
                "Email/query" => {
                    json!({"accountId": "a", "queryState": "S1", "ids": ["m0"], "total": 1, "position": 0})
                }
                "Email/get" => {
                    if args.get("#ids").is_some() {
                        // Back-referenced scan get: return the keyword row.
                        json!({"accountId": "a", "state": "S1", "list": [{"id": "m0", "keywords": {"$seen": true}}]})
                    } else {
                        let ids = args
                            .get("ids")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let list: Vec<Value> = ids
                            .iter()
                            .filter_map(|id| id.as_str())
                            .map(|id| {
                                json!({
                                    "id": id,
                                    "blobId": format!("b-{id}"),
                                    "threadId": format!("t-{id}"),
                                    "mailboxIds": {"mbx-inbox": true},
                                    "keywords": {},
                                    "subject": "hello",
                                    "from": [],
                                    "to": [],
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
        .await
        .unwrap();

    // Poison ONLY the sync-token write. The overflow-queue write (a
    // different table) must still succeed so the branch is reached with a
    // durable remainder.
    sqlx::query(
        "CREATE TRIGGER poison_sync_key BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let ctx = EmailSyncCtx {
        state: &state,
        jmap: &jmap,
        account_id: "a",
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        window: 1,
        options: &options,
        conversation_mode: false,
        mailbox_id: None,
        delta_mailbox_id: Some("mbx-inbox"),
    };

    let result = handle_email_delta_sync(&ctx).await;
    assert!(
        result.is_err(),
        "a failed atomic queue+key write must refuse to acknowledge the clipped window"
    );
    assert_eq!(
        state.storage.get_sync_key(owner, &scoped).await.unwrap(),
        Some(("oldkey".to_string(), Some("S0".to_string()))),
        "the stored token must be untouched when its write failed"
    );
    assert!(
        state
            .storage
            .get_email_sync_pending(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "the queue write must roll back together with the failed key write"
    );
    assert!(
        state
            .storage
            .get_email_keyword(owner, &scoped, "m0")
            .await
            .unwrap()
            .is_none(),
        "the flag baseline must NOT advance when the window was not acknowledged"
    );
    // The delivered `<Add>` (m1) staged a rendered keyword seed; it is written
    // in the SAME transaction as the queue+key, so the failed write must roll
    // it back too. Were it written eagerly, the retry's scan would find the
    // baseline already at the live keywords and suppress the `<Change>` the
    // client still needs.
    assert!(
        state
            .storage
            .get_email_keyword(owner, &scoped, "m1")
            .await
            .unwrap()
            .is_none(),
        "a delivered op's rendered keyword seed must roll back with the failed window"
    );
}

/// The per-delta flag scan must be BOUNDED: it walks at most
/// `KEYWORD_SCAN_MAX_PAGES` pages per delta from a rotating position and
/// persists where it stopped, so a delta never pays O(mailbox) in JMAP
/// calls even on a huge mailbox.
#[tokio::test]
async fn test_email_keyword_scan_is_bounded_and_rotates_position() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        positions: std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>,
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
        // The scan issues `Email/get` with a `#ids` back-reference to the
        // preceding `Email/query`; the stub resolves it by remembering the
        // ids that query returned.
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
                // Quiet membership feed EXCEPT a departure, so the test can
                // assert the departing id's baseline row is pruned.
                "Email/queryChanges" => json!({
                    "accountId": "a",
                    "oldQueryState": "S0",
                    "newQueryState": "S1",
                    "added": [],
                    "removed": ["gone-1"],
                }),
                "Email/query" => {
                    // Only the flag scan issues Email/query here (the delta
                    // never renders bodies for a change). Record the
                    // requested position so the test can assert the sweep
                    // advances in bounded steps.
                    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                    ctl.positions.lock().await.push(position);
                    last_query_ids = (0..500).map(|i| format!("m{}", position + i)).collect();
                    json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": last_query_ids,
                        "total": 100_000,
                        "position": position,
                    })
                }
                "Email/get" => {
                    let list: Vec<Value> = last_query_ids
                        .iter()
                        .map(|id| json!({"id": id, "keywords": {}}))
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

    let positions = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let ctl = Ctl {
        base: base.clone(),
        positions: positions.clone(),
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
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();

    // Seed a baseline row for a message that has since left the mailbox; a
    // delta that reports it as `removed` must prune the row.
    state
        .storage
        .upsert_email_keyword(owner, &scoped, "gone-1", &["$seen".to_string()])
        .await
        .unwrap();

    async fn run_delta(
        state: &Arc<AppState>,
        jmap: &Arc<JmapClient>,
        scoped: &str,
        key: &str,
        owner: &str,
        password: &SecretString,
        options: &crate::eas_sync_options::EasSyncCollectionOptions,
    ) {
        state
            .storage
            .set_sync_key(owner, scoped, key, Some("S0"))
            .await
            .unwrap();
        handle_email_delta_sync(&EmailSyncCtx {
            state,
            jmap,
            account_id: "a",
            username: owner,
            password,
            collection_id: "2",
            state_collection_id: scoped,
            window: 512,
            options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        })
        .await
        .unwrap();
    }

    run_delta(&state, &jmap, &scoped, "key-1", owner, &password, &options).await;
    let first = positions.lock().await.clone();
    assert_eq!(
        first.len() as u32,
        KEYWORD_SCAN_MAX_PAGES,
        "one delta must issue exactly the bounded number of scan pages: {first:?}"
    );
    assert_eq!(
        first.first().copied(),
        Some(0),
        "the first delta starts the sweep at the top: {first:?}"
    );
    // The sweep advanced by one page per query and stopped at the bound.
    for (i, p) in first.iter().enumerate() {
        assert_eq!(
            *p,
            (i as u64) * KEYWORD_SCAN_PAGE,
            "contiguous paging: {first:?}"
        );
    }
    let stopped = state
        .storage
        .get_email_keyword_scan_position(owner, &scoped)
        .await
        .unwrap();
    assert_eq!(
        stopped,
        KEYWORD_SCAN_MAX_PAGES as u64 * KEYWORD_SCAN_PAGE,
        "the next sweep resumes where this one stopped"
    );

    // The next delta resumes from the stored position instead of restarting.
    positions.lock().await.clear();
    run_delta(&state, &jmap, &scoped, "key-2", owner, &password, &options).await;
    let second = positions.lock().await.clone();
    assert_eq!(
        second.first().copied(),
        Some(stopped),
        "the second delta resumes the rotating sweep: {second:?}"
    );
    assert_eq!(
        second.len() as u32,
        KEYWORD_SCAN_MAX_PAGES,
        "each delta stays bounded: {second:?}"
    );

    // A message the feed reported as leaving the mailbox has its baseline
    // row pruned (it can never be observed by a later scan page).
    assert!(
        state
            .storage
            .get_email_keyword(owner, &scoped, "gone-1")
            .await
            .unwrap()
            .is_none(),
        "a departing message's baseline row must be pruned"
    );
}

/// When the sweep exhausts `KEYWORD_SCAN_MAX_PAGES` with more entries still
/// pending, it stopped before the mailbox end, so the outcome must be marked
/// `deferred` — otherwise the EWS caller reports `IncludesLastItemInRange=true`
/// and the client never re-syncs to learn of a flag edit on the unvisited
/// tail (the update is only delayed until a later delta, never lost).
#[tokio::test]
async fn test_email_keyword_scan_marks_page_cap_exit_deferred() {
    use crate::models::AppState;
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

    // Every page reports a FULL page (`more == true`) with a large `total`,
    // so the sweep always exits by exhausting the page budget.
    async fn api(
        axum::Extension(_ctl): axum::Extension<Ctl>,
        body: String,
    ) -> axum::response::Response {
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
                "Email/query" => {
                    let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                    last_query_ids = (0..KEYWORD_SCAN_PAGE)
                        .map(|i| format!("m{}", position + i))
                        .collect();
                    json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": last_query_ids,
                        "total": 100_000,
                        "position": position,
                    })
                }
                "Email/get" => {
                    let list: Vec<Value> = last_query_ids
                        .iter()
                        .map(|id| json!({"id": id, "keywords": {}}))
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let mut ops: Vec<PendingEmailOp> = Vec::new();
    let outcome = scan_email_keyword_changes(
        &KeywordScanCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            mailbox_id: "mbx-inbox",
            username: owner,
            password: &password,
            state_collection_id: &scoped,
        },
        &HashSet::new(),
        &mut ops,
        None,
    )
    .await;
    assert!(
        outcome.deferred,
        "a sweep that exhausts the page budget with entries pending must be deferred"
    );
    assert_eq!(
        outcome.position,
        u64::from(KEYWORD_SCAN_MAX_PAGES) * KEYWORD_SCAN_PAGE,
        "the rotating position must advance to the page-cap boundary for the next sweep"
    );
}

/// A caller-supplied change budget (`max_ops`, the EWS `MaxChangesReturned`
/// remainder) must cap the flag scan's `<Change>` emission and HOLD the
/// rotating position so the deferred edits remain discoverable, setting
/// `deferred` so the caller can tell the client to sync again. The scan's own
/// `KEYWORD_SCAN_MAX_PAGES` bound does not apply to a budget that trips first.
#[tokio::test]
async fn test_email_keyword_scan_defers_excess_changes_and_holds_position() {
    use crate::models::AppState;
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
                "Email/query" => {
                    // Three messages, all with a CHANGED flag set (baseline
                    // seeded empty below), so every one would emit a `<Change>`
                    // without a budget.
                    last_query_ids = vec!["m1".into(), "m2".into(), "m3".into()];
                    json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": last_query_ids,
                        "total": 3,
                        "position": 0,
                    })
                }
                "Email/get" => {
                    let list: Vec<Value> = last_query_ids
                        .iter()
                        .map(|id| json!({"id": id, "keywords": {"$seen": true}}))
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    // Seed empty baselines so all three ids are "changed" (they are `$seen`
    // live).
    for id in ["m1", "m2", "m3"] {
        state
            .storage
            .upsert_email_keyword(owner, &scoped, id, &[])
            .await
            .unwrap();
    }

    // Budget of 1: only the first changed id may be emitted; the cursor holds
    // at the page start (0) so the rest stay discoverable.
    let mut ops: Vec<PendingEmailOp> = Vec::new();
    let outcome = scan_email_keyword_changes(
        &KeywordScanCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            mailbox_id: "mbx-inbox",
            username: owner,
            password: &password,
            state_collection_id: &scoped,
        },
        &HashSet::new(),
        &mut ops,
        Some(1),
    )
    .await;
    let changes = ops.iter().filter(|o| !o.is_delete()).count();
    assert_eq!(changes, 1, "the budget must cap emitted flag changes");
    assert!(
        outcome.deferred,
        "a spent budget must mark the scan deferred"
    );
    assert_eq!(
        outcome.position, 0,
        "the held cursor must stay at the page start so the deferred edits re-emit"
    );
    // Only the emitted id's baseline may advance; the deferred ids must NOT be
    // recorded, or their change would be swallowed on the next sweep (the scan
    // returns the rows for the caller to persist only after delivery).
    assert_eq!(
        outcome.upserts.len(),
        1,
        "only the emitted id's baseline may advance: {:?}",
        outcome.upserts
    );
    assert_eq!(outcome.upserts[0].0, "m1");
    assert!(
        outcome.upserts[0].1.contains(&"$seen".to_string()),
        "the emitted id's baseline must record the new keywords"
    );
}

#[test]
fn test_route_email_sync_keys_off_cursor_presence() {
    // SyncKey "0" always primes from scratch, even with a leftover cursor.
    assert_eq!(route_email_sync("0", false), EmailSyncRoute::Initial);
    assert_eq!(route_email_sync("0", true), EmailSyncRoute::Initial);
    // A non-zero key issued by a clipped initial window must RESUME the
    // initial sync — routing it to the delta path would permanently
    // truncate the mailbox at one window.
    assert_eq!(
        route_email_sync("key-1", true),
        EmailSyncRoute::InitialContinuation
    );
    // No cursor: a non-zero key is a steady-state delta Sync.
    assert_eq!(route_email_sync("key-1", false), EmailSyncRoute::Delta);
}

#[test]
fn test_count_sync_commands_ignores_response_echoes() {
    // MS-ASCMD §2.2.3.199: the window bounds changed items the server
    // returns; the <Responses> echoes of the client's own mutations
    // (§2.2.3.154) are acknowledgments and must not consume budget.
    assert_eq!(
        count_sync_commands(
            "<Collection><Status>1</Status><Responses><Add><ClientId>c1</ClientId><ServerId>s1</ServerId><Status>1</Status></Add><Change><ServerId>s2</ServerId><Status>1</Status></Change></Responses><Commands><Add>x</Add></Commands></Collection>"
        ),
        1
    );
    // Responses without any Commands section contribute nothing.
    assert_eq!(
        count_sync_commands(
            "<Collection><Status>1</Status><Responses><Delete><ServerId>s3</ServerId><Status>1</Status></Delete></Responses></Collection>"
        ),
        0
    );
}

#[test]
fn test_parse_request_window_size_clamps_legacy_path() {
    // The legacy single-collection fallback path shares the spec rule:
    // 0 and >512 are interpreted as 512 (MS-ASCMD §2.2.3.199).
    let mut query = HashMap::new();
    query.insert("Cmd".to_string(), "Sync".to_string());
    let headers = HeaderMap::new();

    let req = parse_request(
        &query,
        r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class><WindowSize>0</WindowSize></Collection></Collections></Sync>"#,
        &headers,
    );
    assert_eq!(req.window_size, Some(512), "0 must be interpreted as 512");

    let req = parse_request(
        &query,
        r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class><WindowSize>600</WindowSize></Collection></Collections></Sync>"#,
        &headers,
    );
    assert_eq!(
        req.window_size,
        Some(512),
        ">512 must be interpreted as 512"
    );

    let req = parse_request(
        &query,
        r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class><WindowSize>25</WindowSize></Collection></Collections></Sync>"#,
        &headers,
    );
    assert_eq!(req.window_size, Some(25), "in-range values pass through");

    let req = parse_request(
        &query,
        r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class></Collection></Collections></Sync>"#,
        &headers,
    );
    assert_eq!(req.window_size, None, "absent WindowSize stays absent");
}

/// A Tasks/Notes page must be bounded by BYTES before its SyncKey and journal
/// watermark commit. The router refuses an over-ceiling body AFTER those
/// writes, so the client's retry would be answered Status 3 and the collection
/// would resync from scratch — with a ceiling the page can never satisfy, that
/// is an endless loop. `WindowSize` is only an upper bound, so the page is
/// clipped instead, exactly like the Contacts page.
///
/// Mutation caught: committing the key/watermark and then rendering a page that
/// the router vetoes (the pre-fix order), or ignoring the byte budget entirely.
#[tokio::test]
async fn local_content_sync_page_is_byte_bounded_before_it_commits() {
    let mut state = test_sync_state().await;
    // A ceiling that fits a handful of tasks but not all of them.
    Arc::get_mut(&mut state)
        .expect("sole owner")
        .cfg
        .max_response_bytes = 4096;
    let user = "byte-budget-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    // Each task carries a body large enough that only a few fit the ceiling.
    for i in 0..20 {
        state
            .storage
            .upsert_task(
                user,
                &format!("task-{i:03}"),
                &crate::storage::TaskFields {
                    subject: Some(&format!("Task {i}")),
                    importance: Some(1),
                    sensitivity: Some(0),
                    start_date: None,
                    due_date: None,
                    utc_start_date: None,
                    utc_due_date: None,
                    complete: 0,
                    date_completed: None,
                    reminder_set: 0,
                    reminder_time: None,
                    categories: None,
                    body: Some(&"b".repeat(700)),
                    caldav_href: None,
                    etag: None,
                    uid: None,
                },
            )
            .await
            .expect("seed task");
    }

    // A window far larger than the ceiling allows: the byte budget clips it.
    let coll = tasks_collection("0", Some(100));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    let fragment_len = xml.len();
    let total = crate::eas::SYNC_RESPONSE_PREFIX.len()
        + fragment_len
        + crate::eas::SYNC_RESPONSE_SUFFIX.len();
    assert!(
        total <= 4096,
        "the page must fit the ceiling before its key commits ({total} bytes)"
    );
    assert!(
        xml.contains("<Status>1</Status>"),
        "a clipped page is still a success: {xml}"
    );
    assert!(
        xml.contains("<MoreAvailable/>"),
        "the clipped remainder must be announced: {xml}"
    );
    let adds = xml.matches("<Add>").count();
    assert!(
        adds > 0 && adds < 20,
        "the page must deliver a PREFIX of the live set, not all or nothing: {adds}"
    );

    // The committed key is the one the client was told, and the next Sync
    // resumes from the cursor and delivers the remainder.
    let key = first_sync_key(&xml);
    assert_eq!(
        state
            .storage
            .get_sync_key(user, &state_coll)
            .await
            .unwrap()
            .map(|(k, _)| k),
        Some(key.clone()),
        "the acknowledged key must be the committed one"
    );
    let coll = tasks_collection(&key, Some(100));
    let next = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        next.contains("<Status>1</Status>"),
        "the continuation must be accepted, not rejected as a stale key: {next}"
    );
    assert!(
        next.matches("<Add>").count() > 0,
        "the continuation must deliver the remainder: {next}"
    );
}

/// A Tasks/Notes mutation batch whose RECEIPTS alone cannot fit the response
/// ceiling is refused with Status 6 BEFORE any write commits. The rows and the
/// rotated SyncKey would otherwise commit, the router would veto the
/// over-ceiling acknowledgement with a bare 500, and a retry would rebuild the
/// same oversized receipt list forever. The same pre-write check covers the
/// `GetChanges=0` acknowledgement path.
///
/// Mutation caught: applying the mutations first and only then discovering the
/// receipts do not fit (the pre-fix behavior, which committed rows and the key).
#[tokio::test]
async fn local_content_sync_refuses_an_oversized_receipt_batch_before_any_write() {
    use std::fmt::Write as _;

    const CEILING: usize = 1024;
    const MUTATIONS: usize = 20;
    for (kind, class, collection_id, get_changes) in [
        (
            LocalContentKind::Tasks,
            "Tasks",
            crate::tasks::TASKS_COLLECTION_ID,
            true,
        ),
        (
            LocalContentKind::Tasks,
            "Tasks",
            crate::tasks::TASKS_COLLECTION_ID,
            false,
        ),
        (
            LocalContentKind::Notes,
            "Notes",
            crate::tasks::NOTES_COLLECTION_ID,
            true,
        ),
        (
            LocalContentKind::Notes,
            "Notes",
            crate::tasks::NOTES_COLLECTION_ID,
            false,
        ),
    ] {
        let mut state = test_sync_state().await;
        Arc::get_mut(&mut state)
            .expect("sole owner")
            .cfg
            .max_response_bytes = CEILING;
        let user = "receipt-budget-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(collection_id, device);
        let mut coll = SyncCollection {
            sync_key: Some("0".to_string()),
            collection_id: Some(collection_id.to_string()),
            class: Some(class.to_string()),
            window_size: None,
            get_changes,
            filter_type: None,
            conversation_mode: false,
            deletes_as_moves: true,
            options: None,
            xml: String::new(),
        };
        let mut mutations = String::new();
        for i in 0..MUTATIONS {
            let _ = write!(
                mutations,
                "<Add><ClientId>c{i}</ClientId><ApplicationData><Subject>S{i}</Subject></ApplicationData></Add>"
            );
        }
        coll.xml = mutations;
        let fragment = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind,
            global_budget: None,
            already_rendered: 0,
        })
        .await;
        let total = SYNC_RESPONSE_PREFIX.len() + fragment.len() + SYNC_RESPONSE_SUFFIX.len();
        assert!(
            fragment.contains("<Status>6</Status>"),
            "{class} (get_changes={get_changes}): an unfittable receipt batch must be refused: {fragment}"
        );
        assert!(
            !fragment.contains("<Responses>"),
            "{class}: no receipt may be echoed for a refused batch: {fragment}"
        );
        assert!(
            total <= CEILING,
            "{class}: the refusal ({total} bytes) must fit the {CEILING}-byte ceiling"
        );
        assert_eq!(
            state
                .storage
                .get_sync_key(user, &state_coll)
                .await
                .expect("read sync key"),
            None,
            "{class}: a refused batch must not rotate the SyncKey"
        );
        let empty = match kind {
            LocalContentKind::Tasks => state
                .storage
                .list_tasks_after(user, None, 100)
                .await
                .expect("list tasks")
                .is_empty(),
            LocalContentKind::Notes => state
                .storage
                .list_notes_after(user, None, 100)
                .await
                .expect("list notes")
                .is_empty(),
        };
        assert!(empty, "{class}: the batch must be refused BEFORE any write");
    }
}

/// A Tasks mutation whose receipt fits but whose first server command does not
/// must still acknowledge the committed mutation. The `Add` already minted a
/// ServerId; dropping the receipt leaves the client unable to correlate its
/// item (and a retry would recreate the same oversized page). The page commits
/// nothing, so the incoming key is echoed unchanged.
///
/// Mutation caught: the initial-page "first command cannot fit" return
/// discarding `mutation_responses` (the pre-fix behavior).
#[tokio::test]
async fn local_content_sync_acknowledges_mutations_when_the_page_cannot_fit() {
    const CEILING: usize = 1024;
    let mut state = test_sync_state().await;
    Arc::get_mut(&mut state)
        .expect("sole owner")
        .cfg
        .max_response_bytes = CEILING;
    let user = "receipt-page-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    let mut coll = tasks_collection("0", Some(100));
    coll.xml = format!(
        "<Add><ClientId>c0</ClientId><ApplicationData><Subject>Small ack</Subject><Body>{}</Body></ApplicationData></Add>",
        "b".repeat(4000)
    );
    let fragment = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    let total = SYNC_RESPONSE_PREFIX.len() + fragment.len() + SYNC_RESPONSE_SUFFIX.len();
    assert!(
        fragment.contains("<Status>6</Status>"),
        "an undeliverable first command must be reported: {fragment}"
    );
    assert!(
        fragment.contains("<Responses><Add><ClientId>c0</ClientId><ServerId>task-"),
        "the committed Add's receipt must ride on the failure: {fragment}"
    );
    assert!(
        fragment.contains("<SyncKey>0</SyncKey>"),
        "the page committed nothing, so the incoming key must be echoed: {fragment}"
    );
    assert!(
        !fragment.contains("<Commands>"),
        "a failed page must not deliver a server command: {fragment}"
    );
    assert!(
        total <= CEILING,
        "the failure plus receipts ({total} bytes) must fit the {CEILING}-byte ceiling"
    );
    let tasks = state
        .storage
        .list_tasks_after(user, None, 100)
        .await
        .expect("list tasks");
    assert_eq!(tasks.len(), 1, "the mutation really committed");
}

/// The DELTA branch's "first command cannot fit" return must also carry the
/// receipts of the mutations applied in the same request.
///
/// Mutation caught: the delta return discarding `mutation_responses`.
#[tokio::test]
async fn local_content_sync_delta_acknowledges_mutations_when_the_page_cannot_fit() {
    const CEILING: usize = 1024;
    let mut state = test_sync_state().await;
    Arc::get_mut(&mut state)
        .expect("sole owner")
        .cfg
        .max_response_bytes = CEILING;
    let user = "receipt-delta-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);

    // Prime an empty store to obtain a live delta cursor.
    let coll = tasks_collection("0", Some(100));
    let prime = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        prime.contains("<Status>1</Status>"),
        "the empty prime must succeed: {prime}"
    );
    let key = first_sync_key(&prime);

    // A delta carrying an Add whose stored body cannot fit the page.
    let mut coll = tasks_collection(&key, Some(100));
    coll.xml = format!(
        "<Add><ClientId>d0</ClientId><ApplicationData><Subject>Small delta ack</Subject><Body>{}</Body></ApplicationData></Add>",
        "b".repeat(4000)
    );
    let fragment = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    let total = SYNC_RESPONSE_PREFIX.len() + fragment.len() + SYNC_RESPONSE_SUFFIX.len();
    assert!(
        fragment.contains("<Status>6</Status>"),
        "an undeliverable first delta command must be reported: {fragment}"
    );
    assert!(
        fragment.contains("<Responses><Add><ClientId>d0</ClientId><ServerId>task-"),
        "the committed delta Add's receipt must ride on the failure: {fragment}"
    );
    assert!(
        fragment.contains(&format!("<SyncKey>{key}</SyncKey>")),
        "the page committed nothing, so the incoming key must be echoed: {fragment}"
    );
    assert!(
        !fragment.contains("<Commands>"),
        "a failed page must not deliver a server command: {fragment}"
    );
    assert!(
        total <= CEILING,
        "the failure plus receipts ({total} bytes) must fit the {CEILING}-byte ceiling"
    );
}

#[tokio::test]
async fn test_local_content_sync_initial_windows_across_requests() {
    let state = test_sync_state().await;
    let user = "window-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 250).await;

    // Window 100 over 250 tasks: 100 Adds + MoreAvailable.
    let coll = tasks_collection("0", Some(100));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "first window: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 100, "first window: {xml}");
    assert!(xml.contains("<MoreAvailable/>"), "first window: {xml}");
    assert!(
        xml.contains("<Commands>"),
        "server changes must be wrapped in <Commands>: {xml}"
    );
    let key1 = first_sync_key(&xml);

    // Follow-up: the cursor resumes at task-100, delivering the next 100.
    let coll = tasks_collection(&key1, Some(100));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key1,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "second window: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 100, "second window: {xml}");
    assert!(xml.contains("<MoreAvailable/>"), "second window: {xml}");
    assert!(
        !xml.contains("task-099<"),
        "second window must not redeliver first-window items: {xml}"
    );
    let key2 = first_sync_key(&xml);

    // Third window: the remaining 50, no MoreAvailable.
    let coll = tasks_collection(&key2, Some(100));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key2,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "third window: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 50, "third window: {xml}");
    assert!(
        !xml.contains("<MoreAvailable/>"),
        "third window must close the sync: {xml}"
    );
    let key3 = first_sync_key(&xml);

    // Fourth: a steady-state delta with nothing new — empty Commands.
    let coll = tasks_collection(&key3, Some(100));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key3,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "steady state: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 0, "steady state: {xml}");
    assert!(!xml.contains("<MoreAvailable/>"), "steady state: {xml}");
}

#[tokio::test]
async fn test_local_content_sync_continuation_preserves_journal_changes() {
    // The exact regression under review: while a windowed initial sync
    // paginates, mutations of ALREADY-DELIVERED items land in the journal
    // above the sync's base position. Continuation windows must keep the
    // stored watermark at that base (not jump it to the current head) so
    // the delta after the cursor drains delivers the modify/delete —
    // otherwise the journal pruner erases those rows for good and the
    // client keeps a deleted task forever.
    let state = test_sync_state().await;
    let user = "continuation-journal@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 5).await;

    // Window 1 of 2: delivers task-000 and task-001, clips.
    let coll = tasks_collection("0", Some(2));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "window 1: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 2, "window 1: {xml}");
    assert!(xml.contains("<MoreAvailable/>"), "window 1: {xml}");
    let key1 = first_sync_key(&xml);

    // Mid-pagination mutations, all journaled above the sync's base:
    // * task-001 was DELIVERED in window 1 and is now deleted — the
    //   client must see a <Delete> eventually.
    // * task-002 is modified before its window delivers it — the client
    //   must see the new subject in window 2.
    // * task-000a sorts before the keyset cursor, so no continuation
    //   window can ever deliver it; only the journal delta can.
    state
        .storage
        .delete_task(user, "task-001")
        .await
        .expect("delete task-001");
    state
        .storage
        .upsert_task(
            user,
            "task-002",
            &crate::storage::TaskFields {
                subject: Some("Task 2 MODIFIED MID-SYNC"),
                importance: Some(1),
                caldav_href: None,
                etag: None,
                uid: None,
                ..Default::default()
            },
        )
        .await
        .expect("modify task-002");
    state
        .storage
        .upsert_task(
            user,
            "task-000a",
            &crate::storage::TaskFields {
                subject: Some("Created mid-sync"),
                importance: Some(1),
                caldav_href: None,
                etag: None,
                uid: None,
                ..Default::default()
            },
        )
        .await
        .expect("create task-000a");

    // Window 2: continues the keyset live set strictly after task-001.
    // task-001 is gone from the live set and task-000a sorts before the
    // cursor, so this window delivers exactly task-002 and task-003.
    let coll = tasks_collection(&key1, Some(2));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key1,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "window 2: {xml}");
    assert!(
        !xml.contains("task-001<"),
        "deleted task-001 must not be re-delivered: {xml}"
    );
    assert!(
        !xml.contains("task-000a"),
        "item below the keyset cursor must wait for the delta: {xml}"
    );
    let key2 = first_sync_key(&xml);
    assert_eq!(
        state
            .storage
            .get_local_sync_cursor(user, &state_coll)
            .await
            .expect("cursor read"),
        Some(("task-003".to_string(), 5)),
        "cursor must advance to the last delivered key and carry the base seq"
    );

    // Window 3: the last live item, closing the initial sync.
    let coll = tasks_collection(&key2, Some(2));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key2,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "window 3: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 1, "window 3: {xml}");
    assert!(!xml.contains("<MoreAvailable/>"), "window 3: {xml}");
    let key3 = first_sync_key(&xml);
    assert_eq!(
        state
            .storage
            .get_local_sync_cursor(user, &state_coll)
            .await
            .expect("cursor read"),
        None,
        "the initial sync must drop its cursor when the live set drains"
    );

    // The first delta after the drain walks from base_seq. It must
    // deliver the mid-pagination delete (task-001 was already shown to
    // the client) and the creation below the keyset cursor; the
    // modified task-002 was already delivered by window 2's live-set
    // read and is re-delivered as a harmless duplicate Add.
    let coll = tasks_collection(&key3, None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key3,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "delta: {xml}");
    assert!(
        xml.contains("<Delete><ServerId>task-001</ServerId></Delete>"),
        "the mid-pagination delete must be delta-delivered: {xml}"
    );
    assert!(
        xml.contains("MODIFIED MID-SYNC"),
        "the mid-pagination modify must be delta-delivered: {xml}"
    );
    assert!(
        xml.contains("task-000a"),
        "an item created below the keyset cursor must be delta-delivered: {xml}"
    );
    assert_eq!(
        xml.matches("<Add>").count(),
        2,
        "exactly the two live additions (modified task-002 and task-000a) may appear: {xml}"
    );
}

#[tokio::test]
async fn test_local_content_sync_reprime_with_key_zero_restarts_from_beginning() {
    // A client that re-primes with SyncKey "0" (Status 3 recovery,
    // re-provisioning, account reset) must never inherit the cursor of
    // the sync it abandoned: it restarts from the first item, not from
    // the old resume position.
    let state = test_sync_state().await;
    let user = "reprime-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 4).await;

    // Window 1 of 2 clips and leaves a cursor at task-001.
    let coll = tasks_collection("0", Some(2));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert_eq!(xml.matches("<Add>").count(), 2, "window 1: {xml}");
    assert!(
        state
            .storage
            .get_local_sync_cursor(user, &state_coll)
            .await
            .expect("cursor read")
            .is_some(),
        "clipped window must leave a cursor"
    );

    // Re-prime: the SAME key "0" must discard the cursor and start over.
    let coll = tasks_collection("0", Some(2));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("task-000"), "re-prime restarts at zero: {xml}");
    assert!(
        xml.contains("task-001"),
        "re-prime must not skip already-delivered items: {xml}"
    );
    let key = first_sync_key(&xml);
    assert_eq!(
        state
            .storage
            .get_local_sync_cursor(user, &state_coll)
            .await
            .expect("cursor read"),
        Some(("task-001".to_string(), 4)),
        "the fresh initial sync owns the cursor again"
    );

    // The follow-up Sync with the re-issued key continues the new
    // initial sync (not a delta): the next two items.
    let coll = tasks_collection(&key, Some(2));
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("task-002"), "continuation: {xml}");
    assert!(xml.contains("task-003"), "continuation: {xml}");
    assert!(
        !xml.contains("task-000<"),
        "continuation must not re-deliver already-delivered items: {xml}"
    );
}

#[tokio::test]
async fn test_local_content_sync_delta_delivers_journal_changes() {
    let state = test_sync_state().await;
    let user = "delta-window-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 2).await;

    let coll = tasks_collection("0", None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert_eq!(xml.matches("<Add>").count(), 2, "initial: {xml}");
    assert!(!xml.contains("<MoreAvailable/>"), "initial: {xml}");
    let key = first_sync_key(&xml);

    // A new task lands (journal 'upsert') and one is removed ('delete').
    state
        .storage
        .upsert_task(
            user,
            "task-new",
            &crate::storage::TaskFields {
                subject: Some("New task"),
                importance: Some(1),
                sensitivity: Some(0),
                start_date: None,
                due_date: None,
                utc_start_date: None,
                utc_due_date: None,
                complete: 0,
                date_completed: None,
                reminder_set: 0,
                reminder_time: None,
                categories: None,
                body: None,
                caldav_href: None,
                etag: None,
                uid: None,
            },
        )
        .await
        .expect("journal upsert");
    state
        .storage
        .delete_task(user, "task-001")
        .await
        .expect("journal delete");

    let coll = tasks_collection(&key, None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "delta: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 1, "delta adds: {xml}");
    assert_eq!(xml.matches("<Delete>").count(), 1, "delta deletes: {xml}");
    assert!(
        xml.contains("task-new"),
        "delta must deliver the new task: {xml}"
    );
    assert!(
        !xml.contains("task-000"),
        "delta must not redeliver unchanged items: {xml}"
    );
    assert!(!xml.contains("<MoreAvailable/>"), "delta: {xml}");
}

#[tokio::test]
async fn test_local_content_sync_invalid_key_returns_status_3() {
    let state = test_sync_state().await;
    let user = "stale-key-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 1).await;

    let coll = tasks_collection("0", None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert_eq!(xml.matches("<Add>").count(), 1, "initial: {xml}");

    // A key that was never issued must force re-priming (Status 3).
    let coll = tasks_collection("bogus-key", None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "bogus-key",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        xml.contains("<Status>3</Status>"),
        "stale key must answer Status 3: {xml}"
    );
    assert!(xml.contains("<SyncKey>0</SyncKey>"), "Status 3: {xml}");
}

/// §16: a device resuming from a `seq:` watermark below the pruned journal
/// floor can no longer reconstruct its delta. The SyncKey still matches
/// (the device is not lying about its identity), but the stored window is
/// gone — the collection must answer Status 3 with SyncKey 0 so the client
/// does a clean full resync instead of silently accepting a re-keyed gap.
///
/// The staleness is produced through the real storage path: the device's
/// watermark is a provider-state token (opaque to the floor scan, as a
/// calendar collection's JMAP `query_state` is), so another device's
/// higher watermark lets pruning advance past it.
#[tokio::test]
async fn test_local_content_sync_stale_watermark_forces_status_3() {
    let state = test_sync_state().await;
    let user = "stale-wm-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 5).await;

    // The device primes and consumes the journal up to the current head,
    // but its token is a provider state the floor scan cannot read.
    let head = state.storage.get_latest_change_seq().await.unwrap_or(0);
    state
        .storage
        .set_sync_key(
            user,
            &state_coll,
            "stale-key",
            Some("opaque-provider-state"),
        )
        .await
        .expect("store opaque watermark");
    state
        .storage
        .set_journal_watermark(user, &state_coll, head)
        .await
        .expect("store column watermark");
    assert!(head > 0, "seeding must have journaled changes");

    // A second device whose watermark the scan can read at a high position
    // lets the pruner floor the journal above this device's token.
    state
        .storage
        .set_sync_key(user, "7::other-device", "other-key", Some("seq:999"))
        .await
        .expect("store higher watermark");
    state
        .storage
        .prune_change_journal(user)
        .await
        .expect("prune");
    assert!(
        state
            .storage
            .journal_window_stale(user, 0)
            .await
            .expect("stale check"),
        "the pruned floor must exceed the device's effective watermark"
    );

    // The key still matches, but the window is stale: Status 3, SyncKey 0.
    let coll = tasks_collection("stale-key", None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "stale-key",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        xml.contains("<Status>3</Status>"),
        "stale watermark must force a full resync: {xml}"
    );
    assert!(
        xml.contains("<SyncKey>0</SyncKey>"),
        "Status 3 must carry SyncKey 0: {xml}"
    );
    assert_eq!(
        xml.matches("<Add>").count(),
        0,
        "no delta may be delivered across the gap: {xml}"
    );

    // Re-priming with SyncKey 0 delivers the full live set cleanly.
    let coll = tasks_collection("0", None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "re-prime: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 5, "re-prime full set: {xml}");
}

/// §16: a stale-key Sync that also carries client mutations must be rejected
/// BEFORE those mutations are applied — otherwise the client would never
/// receive their `<Responses>` acknowledgement and could not reconcile the
/// side effects it triggered. The guard runs before mutation parsing.
#[tokio::test]
async fn test_local_content_sync_stale_key_with_mutations_applies_nothing() {
    let state = test_sync_state().await;
    let user = "stale-mut-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 3).await;

    // Make the collection's window stale: a second device's watermark lets
    // the pruner floor the journal above this device's token.
    let head = state.storage.get_latest_change_seq().await.unwrap_or(0);
    assert!(head > 0, "seeding must have journaled changes");
    state
        .storage
        .set_sync_key(
            user,
            &state_coll,
            "stale-key",
            Some("opaque-provider-state"),
        )
        .await
        .expect("store opaque watermark");
    state
        .storage
        .set_sync_key(user, "9::other", "k", Some("seq:9999"))
        .await
        .expect("higher watermark");
    state
        .storage
        .prune_change_journal(user)
        .await
        .expect("prune");
    assert!(
        state
            .storage
            .journal_window_stale(user, 0)
            .await
            .expect("stale check"),
        "the pruned floor must exceed the device's effective watermark"
    );

    // A stale-key Sync carrying an Add mutation must not persist the task.
    let mut coll = tasks_collection("stale-key", None);
    coll.xml = r#"<Collection><Class>Tasks</Class><Add><ServerId></ServerId><ApplicationData><Subject>Should not persist</Subject></ApplicationData></Add></Collection>"#.to_string();
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "stale-key",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        xml.contains("<Status>3</Status>"),
        "stale key must force a resync: {xml}"
    );
    assert_eq!(
        xml.matches("<Responses>").count(),
        0,
        "a rejected stale-key request must carry no mutation acknowledgements: {xml}"
    );
    let tasks = state
        .storage
        .list_tasks_after(user, None, 100)
        .await
        .expect("list tasks");
    assert!(
        tasks
            .iter()
            .all(|t| t.subject.as_deref() != Some("Should not persist")),
        "the mutation must not have been applied"
    );
}

/// §16: a healthy delta sync — its watermark at or above the pruned floor —
/// must NOT be forced to resync. Guards against the guard over-firing.
#[tokio::test]
async fn test_local_content_sync_watermark_at_pruned_floor_still_deltas() {
    let state = test_sync_state().await;
    let user = "floor-ok-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 2).await;

    // Initial sync consumes the journal and stores a readable `seq:` token.
    let coll = tasks_collection("0", None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "initial: {xml}");
    let key = first_sync_key(&xml);
    let floor = state.storage.get_latest_change_seq().await.unwrap_or(0);
    // A third device with a high watermark lets pruning run up to this
    // device's own watermark (the minimum), never above it.
    state
        .storage
        .set_sync_key(user, "7::other", "k", Some(&format!("seq:{floor}")))
        .await
        .expect("other watermark");
    state
        .storage
        .prune_change_journal(user)
        .await
        .expect("prune");
    assert!(
        !state
            .storage
            .journal_window_stale(user, floor)
            .await
            .expect("stale check"),
        "a watermark at the floor is intact"
    );

    // A change after the floor is delivered as a normal delta (Status 1).
    state
        .storage
        .upsert_task(
            user,
            "task-new",
            &crate::storage::TaskFields {
                subject: Some("After prune"),
                importance: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("post-prune change");
    let coll = tasks_collection(&key, None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        xml.contains("<Status>1</Status>"),
        "healthy delta must not be forced to resync: {xml}"
    );
    assert!(
        xml.contains("task-new"),
        "the post-prune change must be delivered: {xml}"
    );
}

#[tokio::test]
async fn test_local_content_sync_get_changes_zero_rotates_key_only() {
    let state = test_sync_state().await;
    let user = "getchanges-user@example.com";
    let device = "test-device";
    let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
    seed_tasks(&state, user, 3).await;

    let coll = tasks_collection("0", None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: "0",
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    let key = first_sync_key(&xml);

    // GetChanges=0: the key must rotate but nothing may be resent, even
    // though the journal is non-empty at this point.
    let mut coll = tasks_collection(&key, None);
    coll.get_changes = false;
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(xml.contains("<Status>1</Status>"), "getchanges=0: {xml}");
    assert_eq!(xml.matches("<Add>").count(), 0, "getchanges=0: {xml}");
    let key2 = first_sync_key(&xml);
    assert_ne!(key, key2, "key must rotate even with no changes sent");

    // GetChanges=0 must not consume the journal: a change that already
    // landed before the acknowledge-only request still has to reach the
    // client on the next GetChanges=1 Sync (MS-ASCMD §2.2.3.72), and the
    // journal pruner must never floor above it. An acknowledge-only
    // rotation that stored the current head would drop (and then prune)
    // this row permanently.
    state
        .storage
        .upsert_task(
            user,
            "task-001",
            &crate::storage::TaskFields {
                subject: Some("Changed before ack"),
                importance: Some(1),
                caldav_href: None,
                etag: None,
                uid: None,
                ..Default::default()
            },
        )
        .await
        .expect("change lands before the GetChanges=0 request");
    let mut coll = tasks_collection(&key2, None);
    coll.get_changes = false;
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key2,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert_eq!(
        xml.matches("<Add>").count(),
        0,
        "second getchanges=0: {xml}"
    );
    let key3 = first_sync_key(&xml);

    // The next real Sync must still deliver the pre-ack change.
    let coll = tasks_collection(&key3, None);
    let xml = handle_local_content_sync(&LocalContentSyncCtx {
        state: &state,
        username: user,
        password: "",
        collection_id: crate::tasks::TASKS_COLLECTION_ID,
        state_collection_id: &state_coll,
        incoming_key: &key3,
        coll: &coll,
        kind: LocalContentKind::Tasks,
        global_budget: None,
        already_rendered: 0,
    })
    .await;
    assert!(
        xml.contains("Changed before ack"),
        "GetChanges=0 must not consume journal changes: {xml}"
    );
}

#[tokio::test]
async fn test_sync_collections_global_window_budget_stops_processing() {
    let state = test_sync_state().await;
    let user = "global-budget-user@example.com";
    let device = "budget-device";
    seed_tasks(&state, user, 7).await;

    let ctx = SyncCtx {
        state: &state,
        username: user,
        password: &SecretString::from("pw"),
        wbxml: &Wbxml::new(),
        as_wbxml: false,
        request_id: "test-req",
        device_id: device,
        global_window_size: Some(5),
    };

    // Two Tasks collections in one request with a global WindowSize of 5:
    // the first collection consumes the entire budget (5 of 7 tasks) and
    // the second must not be processed at all (MS-ASCMD §2.2.3.199).
    let collections = vec![
        tasks_collection("0", Some(10)),
        tasks_collection("0", Some(10)),
    ];
    let resp = handle_sync_collections(&ctx, &collections).await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>1</Status>"),
        "global-budget response: {text}"
    );
    assert_eq!(
        text.matches("<Add>").count(),
        5,
        "global WindowSize must cap the whole response: {text}"
    );
    assert!(text.contains("<MoreAvailable/>"), "global budget: {text}");
    assert_eq!(
        text.matches("<CollectionId>").count(),
        1,
        "budget-exhausted collections must be skipped entirely: {text}"
    );
}

/// A user-created calendar-family folder (a CalDAV collection, Type 13)
/// whose `folder_map` row is `backend_kind = "caldav"` must route to the
/// Calendar Sync path even when the client omits the protocol-optional
/// `<Class>` ([MS-ASCMD] §2.2.3.30). Without the inference the collection
/// falls through to the unsupported-collection Status 4 and the folder can
/// never sync.
#[tokio::test]
async fn test_sync_collection_class_omitted_caldav_folder_routes_to_calendar() {
    let state = test_sync_state().await;
    let owner = "user@example.com";
    let device = "device-caldav";
    let folder_href = "/dav/cal/user@example.com/Side%20Project/";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: folder_href,
                parent_id: "0",
                display_name: "Side Project",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: folder_href,
            },
            "folder-add",
        )
        .await
        .unwrap();

    let coll = SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some(folder_href.to_string()),
        class: None,
        ..Default::default()
    };
    let ctx = SyncCtx {
        state: &state,
        username: owner,
        password: &SecretString::from("pw"),
        wbxml: &Wbxml::new(),
        as_wbxml: false,
        request_id: "test-req",
        device_id: device,
        global_window_size: None,
    };
    let resp = handle_sync_collections(&ctx, &[coll]).await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Class>Calendar</Class>"),
        "a mapped CalDAV folder with no Class must route to the Calendar path: {text}"
    );
    assert!(
        !text.contains("<Status>4</Status>"),
        "it must not fall through to the unsupported-collection status: {text}"
    );
}

/// The initial Provision response (PolicyKey 0 path) must be WBXML-
/// encodable. The template mixes `Settings:`-prefixed elements with the
/// Provision default namespace, so the `Settings` prefix must be declared
/// in the exact case the elements use ([MS-ASPROV] §2.2.2.53;
/// `xmlns:settings` would leave `Settings:DeviceInformation` undeclared
/// and resolving against the Provision code page, where DeviceInformation
/// has no token). The embedded EASProvisionDoc likewise declares the
/// exact-case Provision namespace URI so its unqualified children map to
/// code page 14 directly.
#[test]
fn test_initial_provision_response_is_wbxml_encodable() {
    let doc = eas_provision_doc_xml();
    let response = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Provision xmlns="Provision:" xmlns:Settings="Settings:">
  <Settings:DeviceInformation>
    <Settings:Status>1</Settings:Status>
  </Settings:DeviceInformation>
  <Status>1</Status>
  <Policies>
    <Policy>
      <PolicyType>MS-EAS-Provisioning-WBXML</PolicyType>
      <Status>1</Status>
      <PolicyKey>0</PolicyKey>
      <Data>
        {doc}
      </Data>
    </Policy>
  </Policies>
</Provision>"#,
    );
    Wbxml::new()
        .encode(&response)
        .expect("initial Provision response must encode without unknown tags");
}

/// [MS-ASPROV] §2.2.2.1.1 / [MS-ASCMD] §2.2.3.46: the advertised policy
/// must impose NO device-password / encryption friction. Both target
/// clients (the Android Exchange wizard and Outlook Android) consume
/// this same EASProvisionDoc, so decode the real WBXML Provision response
/// and pin the
/// all-off matrix — a future edit that flips a bit would make Android or
/// Outlook enforce (or refuse over) a local PIN.
#[test]
fn provision_policy_document_imposes_no_device_password_friction() {
    let response = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Provision xmlns="Provision:" xmlns:Settings="Settings:">
  <Settings:DeviceInformation>
    <Settings:Status>1</Settings:Status>
  </Settings:DeviceInformation>
  <Status>1</Status>
  <Policies>
    <Policy>
      <PolicyType>MS-EAS-Provisioning-WBXML</PolicyType>
      <Status>1</Status>
      <PolicyKey>0</PolicyKey>
      <Data>
        {doc}
      </Data>
    </Policy>
  </Policies>
</Provision>"#,
        doc = eas_provision_doc_xml()
    );
    let wbxml = Wbxml::new()
        .encode(&response)
        .expect("Provision response must encode");
    let decoded = Wbxml::new()
        .decode(&wbxml)
        .expect("Provision response must decode");

    for (tag, want) in [
        ("DevicePasswordEnabled", "0"),
        ("AlphanumericDevicePasswordRequired", "0"),
        ("PasswordRecoveryEnabled", "0"),
        ("RequireStorageCardEncryption", "0"),
        ("RequireDeviceEncryption", "0"),
        ("DevicePasswordHistory", "0"),
        ("RequireSignedSMIMEMessages", "0"),
        ("RequireEncryptedSMIMEMessages", "0"),
    ] {
        assert_eq!(
            extract_first_tag_text(&decoded, tag.as_bytes()).as_deref(),
            Some(want),
            "policy {tag} must be {want}: {decoded}"
        );
    }
    // Empty MinDevicePasswordLength means "no minimum"; any value would let
    // the client enforce a PIN length locally.
    let min_len = extract_first_tag_text(&decoded, b"MinDevicePasswordLength");
    assert!(
        min_len.as_deref().is_none_or(str::is_empty),
        "MinDevicePasswordLength must be empty, got {min_len:?}: {decoded}"
    );
}

/// [MS-ASCMD] §2.2.3.125.4: an ItemOperations Fetch without its own
/// `<Options>` reuses the sticky block the previous Sync established
/// for that collection. Sync persists under the device-scoped key
/// `"{collection_id}::{device_id}"`, so the ItemOperations lookup must
/// resolve the same scoped key — the plain CollectionId would never
/// match the stored row and every Fetch would silently fall back to
/// default options.
#[tokio::test]
async fn test_item_operations_sticky_options_use_sync_scoped_key() {
    use crate::eas_sync_options::{EasBodyPreference, EasSyncCollectionOptions};

    let state = test_sync_state().await;
    let user = "sticky-io@example.com";
    let device = "sticky-device";
    let collection_id = "2";

    let mut opts = EasSyncCollectionOptions {
        body_preferences: vec![EasBodyPreference {
            body_type: 1,
            truncation_size: Some(512),
            all_or_none: Some(true),
            preview: Some(64),
        }],
        explicitly_set: true,
        ..Default::default()
    };

    // What handle_sync_collections does: persist under the scoped key.
    let state_collection_id = scoped_collection_id(collection_id, device);
    state
        .storage
        .set_sync_collection_options(user, &state_collection_id, &opts)
        .await
        .expect("seed sticky options");

    // A Fetch with no Options block of its own must resolve to the
    // sticky block (same truncation, AllOrNone, and preview).
    let resolved = item_operations_sticky_options(&state, user, collection_id, device, None).await;
    assert_eq!(
        resolved.body_preferences, opts.body_preferences,
        "sticky block must be found via the device-scoped key"
    );
    assert!(resolved.body_preferences[0].all_or_none.is_some());

    // A Fetch that carries its own explicit Options overrides the
    // sticky block ([MS-ASCMD] §2.2.3.125.4).
    opts.body_preferences[0].truncation_size = Some(99);
    opts.body_preferences[0].all_or_none = None;
    let resolved =
        item_operations_sticky_options(&state, user, collection_id, device, Some(opts)).await;
    assert_eq!(resolved.body_preferences[0].truncation_size, Some(99));

    // A different device never sees another device's sticky block.
    let resolved =
        item_operations_sticky_options(&state, user, collection_id, "other-device", None).await;
    assert!(
        resolved.body_preferences.is_empty(),
        "sticky options are device-scoped: {:?}",
        resolved.body_preferences
    );
}

/// [MS-ASCMD] §2.2.3.143.2: the Range value is "m-n", zero-indexed,
/// m ≤ n. Everything else is malformed and maps to status 8.
#[test]
fn parse_item_operations_byte_range_matrix() {
    assert_eq!(parse_item_operations_byte_range("0-9"), Some(0..10));
    assert_eq!(parse_item_operations_byte_range("5-5"), Some(5..6));
    assert_eq!(parse_item_operations_byte_range("3 - 9"), Some(3..10));
    assert_eq!(
        parse_item_operations_byte_range("0-18446744073709551614"),
        Some(0..18446744073709551615)
    );
    for bad in [
        "",
        "9-0",
        "abc",
        "5",
        "-5",
        "5-",
        "a-9",
        "9-a",
        "1-2-3",
        "0-18446744073709551615",
    ] {
        assert!(
            parse_item_operations_byte_range(bad).is_none(),
            "Range {bad:?} must be rejected as malformed"
        );
    }
}

/// A Fetch's `<Options><Range>` travels on the ItemOperations code page
/// (the WBXML root namespace), so the streaming parser must capture it
/// from both the plain-XML and the WBXML-decoded forms.
#[test]
fn parse_item_operations_fetches_extracts_range() {
    let xml = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        r#"<ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">"#,
        r#"<Fetch><Store>Mailbox</Store>"#,
        r#"<AirSyncBase:FileReference>blob-123</AirSyncBase:FileReference>"#,
        r#"<Options><Range>0-1023</Range></Options>"#,
        r#"</Fetch>"#,
        r#"</ItemOperations>"#,
    );
    let fetches = parse_item_operations_fetches(xml);
    assert_eq!(fetches.len(), 1);
    assert_eq!(fetches[0].store, "Mailbox");
    assert_eq!(
        fetches[0].file_reference.as_deref(),
        Some("blob-123"),
        "AirSyncBase-prefixed FileReference is still captured by local name"
    );
    assert_eq!(fetches[0].byte_range.as_deref(), Some("0-1023"));

    // WBXML round-trip: what a client sends on the wire decodes to the
    // same parse (root page 20 keeps Range unqualified).
    let wbxml = Wbxml::new();
    let encoded = wbxml.encode(xml).expect("request must encode");
    let decoded = wbxml.decode(&encoded).expect("request must decode");
    let fetches_rt = parse_item_operations_fetches(&decoded);
    assert_eq!(fetches_rt.len(), 1);
    assert_eq!(fetches_rt[0].byte_range.as_deref(), Some("0-1023"));
    assert_eq!(fetches_rt[0].file_reference.as_deref(), Some("blob-123"));
}

/// Chunked base64 must byte-match a single-shot encode for every size,
/// including non-multiples of the chunk and of 3.
#[test]
fn push_base64_matches_single_shot_encode() {
    for len in [0usize, 1, 2, 3, 3071, 3072, 3073, 6144, 9215, 9216, 12_347] {
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let mut chunked = String::new();
        push_base64(&mut chunked, &bytes);
        assert_eq!(
            chunked,
            BASE64.encode(&bytes),
            "chunked encode must equal single-shot at len {len}"
        );
    }
}

/// The attachment `Properties` shape per [MS-ASCMD] §2.2.3.139.2 and the
/// §4.10.4.4 example: ContentType + Total (+ Range when requested) with
/// inline base64 `Data`, or `<Part>` for multipart delivery.
#[test]
fn render_attachment_properties_shapes() {
    let outcome = AttachmentFetchOutcome {
        data: b"hello".to_vec(),
        content_type: "application/pdf".to_string(),
        total_size: Some(5),
        window: (0, 5),
        complete: true,
    };
    let inline = render_attachment_properties(&outcome, false, None);
    assert_eq!(
        inline,
        "<Properties>\
             <AirSyncBase:ContentType>application/pdf</AirSyncBase:ContentType>\
             <Total>5</Total>\
             <Data>aGVsbG8=</Data>\
             </Properties>"
    );
    assert!(
        !inline.contains("<Range>"),
        "no Range in the request → none echoed"
    );

    // Ranged fetch: authoritative window echoes as inclusive "m-n".
    let ranged = render_attachment_properties(&outcome, true, None);
    assert!(ranged.contains("<Range>0-4</Range>"), "got: {ranged}");

    // Multipart: no inline Data, only the part index
    // ([MS-ASCMD] §2.2.3.130).
    let part = render_attachment_properties(&outcome, false, Some(1));
    assert!(part.contains("<Part>1</Part>"));
    assert!(!part.contains("<Data>"));

    // Unknown total ([MS-ASCMD] §2.2.3.184.2, 0...1): Total omitted.
    let unknown_total = AttachmentFetchOutcome {
        total_size: None,
        ..outcome
    };
    let no_total = render_attachment_properties(&unknown_total, false, None);
    assert!(!no_total.contains("<Total>"), "got: {no_total}");
}

/// The MultiPartResponse binary layout per [MS-ASCMD] §2.2.1.10.1.1:
/// PartsCount + per-part Offset/Length metadata (little-endian u32,
/// offsets from the first byte of the structure), then the parts —
/// WBXML first, raw content after.
#[tokio::test]
async fn multipart_item_operations_response_binary_layout() {
    let xml = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        r#"<ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">"#,
        r#"<Status>1</Status><Response><Fetch><Status>1</Status>"#,
        r#"<Properties><Part>1</Part></Properties></Fetch></Response>"#,
        r#"</ItemOperations>"#,
    );
    let content = b"raw attachment bytes".to_vec();
    let wbxml = Wbxml::new();
    let response = multipart_item_operations_response(
        &wbxml,
        xml,
        vec![content.clone()],
        "req-multipart-test",
    );
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.ms-sync.multipart")
    );
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body must be collectable");
    assert!(body.len() > 4 + 8 * 2, "body must hold header + parts");

    let parts_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    assert_eq!(parts_count, 2, "WBXML part + one content part");
    let meta0_off = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
    let meta0_len = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
    let meta1_off = u32::from_le_bytes(body[12..16].try_into().unwrap()) as usize;
    let meta1_len = u32::from_le_bytes(body[16..20].try_into().unwrap()) as usize;
    assert_eq!(meta0_off, 20, "first part starts after all metadata");
    assert_eq!(meta1_off, meta0_off + meta0_len, "parts are contiguous");
    assert_eq!(meta1_len, content.len());

    // Part 0 is the WBXML and decodes back to the same document.
    let wbxml_part = &body[meta0_off..meta0_off + meta0_len];
    let decoded = wbxml.decode(wbxml_part).expect("part 0 must be WBXML");
    assert!(decoded.contains("<Part>1</Part>"), "got: {decoded}");
    // Part 1 carries the raw, unencoded content bytes.
    assert_eq!(&body[meta1_off..meta1_off + meta1_len], content.as_slice());
}

/// [MS-ASCMD] §2.2.3.130: in a multipart response the Part element
/// replaces the Body's Data element; the binary part carries the
/// *unescaped* body characters.
#[test]
fn extract_body_for_multipart_moves_data_to_part() {
    let properties = concat!(
        "<AirSyncBase:Body><AirSyncBase:Type>2</AirSyncBase:Type>",
        "<AirSyncBase:EstimatedDataSize>17</AirSyncBase:EstimatedDataSize>",
        "<AirSyncBase:Data><p>Hi &amp; bye</p></AirSyncBase:Data>",
        "</AirSyncBase:Body>",
    );
    let (xml, raw) =
        extract_body_for_multipart(properties, 1).expect("inline body Data must be extractable");
    assert_eq!(raw, "<p>Hi & bye</p>", "XML character data is unescaped");
    // [MS-ASCMD] §4.10.5.2: the Part element replaces the Body's Data
    // element, sitting directly under airsyncbase:Body.
    assert!(
            xml.contains(
                "<AirSyncBase:EstimatedDataSize>17</AirSyncBase:EstimatedDataSize><Part>1</Part></AirSyncBase:Body>"
            ),
            "got: {xml}"
        );
    assert!(
        !xml.contains("AirSyncBase:Data") && !xml.contains("Hi"),
        "the body characters must not remain inline: {xml}"
    );

    // No inline body Data → properties pass through untouched.
    assert_eq!(
        extract_body_for_multipart(
            "<AirSyncBase:Body><AirSyncBase:Type>2</AirSyncBase:Type></AirSyncBase:Body>",
            1
        ),
        None
    );
}

/// `MS-ASAcceptMultiPart` parsing per [MS-ASHTTP] §2.2.1.1.2.5: only the
/// literal "T" (case-insensitive, whitespace-tolerant) requests
/// multipart; absent/F values mean inline.
#[test]
fn multipart_header_parsing() {
    let mut headers = HeaderMap::new();
    assert!(!multipart_requested(&headers), "absent header → inline");
    for value in ["F", "f", "false", "0", ""] {
        headers.insert(
            "MS-ASAcceptMultiPart",
            HeaderValue::from_str(value).unwrap(),
        );
        assert!(
            !multipart_requested(&headers),
            "{value:?} must not request multipart"
        );
    }
    for value in ["T", "t", " T "] {
        headers.insert(
            "MS-ASAcceptMultiPart",
            HeaderValue::from_str(value).unwrap(),
        );
        assert!(
            multipart_requested(&headers),
            "{value:?} must request multipart"
        );
    }
}

fn calendar_attachment(
    content_base64: &str,
    content_type: &str,
) -> crate::attachment::FileAttachment {
    crate::attachment::FileAttachment {
        id: "calatt-1".to_string(),
        parent_item_server_id: "EWS-evt-1".to_string(),
        owner: "owner@example.com".to_string(),
        name: "notes.txt".to_string(),
        content_type: content_type.to_string(),
        content_size: 0,
        content_base64: content_base64.to_string(),
        is_inline: false,
        content_id: None,
        content_location: None,
        last_modified_time: None,
    }
}

/// Window slicing over gateway-managed (calendar) attachments,
/// including the clamped-window (status 17), past-EOF (8),
/// oversized-window (8) and whole-item-over-budget (11) paths.
#[test]
fn calendar_attachment_outcome_window_matrix() {
    let payload = (0..1000u32).map(|i| (i % 256) as u8).collect::<Vec<u8>>();
    let b64 = BASE64.encode(&payload);
    let att = calendar_attachment(&b64, "application/octet-stream");

    // Whole item.
    let whole = calendar_attachment_outcome(&att, None, 4096).expect("whole item");
    assert_eq!(whole.data, payload);
    assert_eq!(whole.window, (0, 1000));
    assert_eq!(whole.total_size, Some(1000));
    assert!(whole.complete);

    // Window fully inside the content.
    let win = calendar_attachment_outcome(&att, Some(100..300), 4096).expect("window");
    assert_eq!(win.data, payload[100..300].to_vec());
    assert_eq!(win.window, (100, 300));
    assert!(win.complete);

    // Window clamped at EOF → status 17 payload (complete=false). The
    // declared span stays within the byte budget so the clamp, not the
    // budget check, is what shortens it.
    let clamped = calendar_attachment_outcome(&att, Some(900..2000), 4096).expect("clamped window");
    assert_eq!(clamped.data, payload[900..].to_vec());
    assert_eq!(clamped.window, (900, 1000));
    assert!(!clamped.complete, "short window signals status 17");

    // Errors.
    assert_eq!(
        calendar_attachment_outcome(&att, Some(1000..1500), 4096).unwrap_err(),
        8,
        "range starting at EOF → status 8"
    );
    assert_eq!(
        calendar_attachment_outcome(&att, Some(0..5000), 4096).unwrap_err(),
        8,
        "window over the budget → status 8"
    );
    assert_eq!(
        calendar_attachment_outcome(&att, Some(900..5000), 4096).unwrap_err(),
        8,
        "declared span past the budget → status 8"
    );
    assert_eq!(
        calendar_attachment_outcome(&att, None, 999).unwrap_err(),
        11,
        "whole item over the budget → status 11"
    );
    let corrupt = calendar_attachment("not!!valid!!base64!!", "application/octet-stream");
    assert_eq!(
        calendar_attachment_outcome(&corrupt, None, 4096).unwrap_err(),
        15,
        "undecodable stored content → status 15"
    );

    // Empty content, no range → the file is empty; a range over it → 8.
    let empty = calendar_attachment("", "text/plain");
    assert_eq!(
        calendar_attachment_outcome(&empty, None, 4096).unwrap_err(),
        10
    );
    assert_eq!(
        calendar_attachment_outcome(&empty, Some(0..1), 4096).unwrap_err(),
        8
    );
}

/// End-to-end ItemOperations attachment Fetch against the gateway's own
/// calendar-attachment store: [MS-ASCMD] §4.10.4.4-shaped response with
/// Content-Type/Total/Data, the ranged variant with Range + status
/// 17 when the window runs past EOF, and the multipart variant where
/// the bytes travel as a raw binary part referenced by `<Part>`.
#[tokio::test]
async fn handle_item_operations_calendar_attachment_fetch() {
    let state = test_sync_state().await;
    let owner = "calowner@example.com";
    let payload = (0..300u32).map(|i| (i % 256) as u8).collect::<Vec<u8>>();
    state
        .storage
        .upsert_item_map(
            owner,
            "cal-href",
            "res-href",
            "EWS-evt-1",
            "uid-1",
            "etag-1",
        )
        .await
        .expect("seed parent item");
    let created = state
        .attachment_manager
        .create_file_attachment(&crate::attachment::CreateAttachmentParams {
            owner,
            parent_item_server_id: "EWS-evt-1",
            name: "data.bin",
            content_type: "application/octet-stream",
            content_base64: &BASE64.encode(&payload),
            is_inline: false,
            content_id: None,
            content_location: None,
        })
        .await
        .expect("seed attachment");
    let attachment_id = created.id.clone();

    let wbxml = Wbxml::new();
    let request = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:"><Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{attachment_id}</AirSyncBase:FileReference></Fetch></ItemOperations>"#
    );
    let response = handle_item_operations(&ItemOperationsCtx {
        state: &state,
        username: owner,
        password: &SecretString::from("pw"),
        xml: &request,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-cal-att",
        device_id: "test-device",
        multipart: false,
    })
    .await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("collect response");
    let xml = String::from_utf8(body.to_vec()).unwrap();
    assert!(xml.contains("<Status>1</Status>"), "got: {xml}");
    assert!(
        xml.contains("<AirSyncBase:ContentType>application/octet-stream</AirSyncBase:ContentType>"),
        "got: {xml}"
    );
    assert!(xml.contains("<Total>300</Total>"), "got: {xml}");
    assert!(
        xml.contains(&format!("<Data>{}</Data>", BASE64.encode(&payload))),
        "got: {xml}"
    );
    assert!(
        !xml.contains("<Range>"),
        "unranged fetch echoes no Range: {xml}"
    );

    // Ranged fetch past EOF: the authoritative short window and
    // status 17 ("Partial success").
    let request = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:"><Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{attachment_id}</AirSyncBase:FileReference><Options><Range>200-400</Range></Options></Fetch></ItemOperations>"#
    );
    let response = handle_item_operations(&ItemOperationsCtx {
        state: &state,
        username: owner,
        password: &SecretString::from("pw"),
        xml: &request,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-cal-att-range",
        device_id: "test-device",
        multipart: false,
    })
    .await;
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("collect response");
    let xml = String::from_utf8(body.to_vec()).unwrap();
    assert!(xml.contains("<Status>17</Status>"), "got: {xml}");
    assert!(xml.contains("<Range>200-299</Range>"), "got: {xml}");
    assert!(xml.contains("<Total>300</Total>"), "got: {xml}");
    assert!(
        xml.contains(&format!("<Data>{}</Data>", BASE64.encode(&payload[200..]))),
        "got: {xml}"
    );

    // The WBXML-decoded form of a ranged request parses identically
    // (Range lives on the root ItemOperations code page).
    let encoded = wbxml.encode(&request).expect("encode request");
    let decoded = wbxml.decode(&encoded).expect("decode request");
    assert!(decoded.contains("<Range>200-400</Range>"), "got: {decoded}");

    // Multipart ([MS-ASHTTP] §2.2.1.1.2.5): the WBXML part references
    // the raw bytes via <Part>1</Part>, and part 1 carries the bytes.
    let request = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:"><Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{attachment_id}</AirSyncBase:FileReference></Fetch></ItemOperations>"#
    );
    let response = handle_item_operations(&ItemOperationsCtx {
        state: &state,
        username: owner,
        password: &SecretString::from("pw"),
        xml: &request,
        wbxml: &wbxml,
        as_wbxml: true,
        request_id: "req-cal-att-mp",
        device_id: "test-device",
        multipart: true,
    })
    .await;
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.ms-sync.multipart")
    );
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("collect response");
    let parts_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    assert_eq!(parts_count, 2, "WBXML part + one content part");
    let meta1_off = u32::from_le_bytes(body[12..16].try_into().unwrap()) as usize;
    let meta1_len = u32::from_le_bytes(body[16..20].try_into().unwrap()) as usize;
    assert_eq!(meta1_len, payload.len());
    assert_eq!(
        &body[meta1_off..meta1_off + meta1_len],
        payload.as_slice(),
        "part 1 carries the raw attachment bytes"
    );
    let meta0_off = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
    let meta0_len = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
    let decoded = wbxml
        .decode(&body[meta0_off..meta0_off + meta0_len])
        .expect("part 0 is the WBXML response");
    assert!(decoded.contains("<Part>1</Part>"), "got: {decoded}");
    assert!(
        !decoded.contains(&BASE64.encode(&payload)),
        "the payload must not travel inline in multipart mode: {decoded}"
    );
    assert!(decoded.contains("<Total>300</Total>"), "got: {decoded}");
}

/// Seed a gateway-managed file attachment and return its id.
async fn seed_file_attachment(
    state: &AppState,
    owner: &str,
    parent_item_server_id: &str,
    name: &str,
    len: usize,
) -> String {
    let payload = vec![0x42u8; len];
    let b64 = BASE64.encode(&payload);
    let created = state
        .attachment_manager
        .create_file_attachment(&crate::attachment::CreateAttachmentParams {
            owner,
            parent_item_server_id,
            name,
            content_type: "application/octet-stream",
            content_base64: &b64,
            is_inline: false,
            content_id: None,
            content_location: None,
        })
        .await
        .expect("seed attachment");
    created.id
}

/// The configured attachment budget caps not only each single Fetch but
/// the cumulative content one ItemOperations response carries
/// ([MS-ASCMD] §2.2.3.67 allows "multiple fetch operations … within one
/// ItemOperations request", and the request-body limit bounds only the
/// Fetch addresses, not the data each materializes). A Fetch that would
/// overflow the remainder is answered with [MS-ASCMD] §2.2.3.177.8
/// status 11 ("The requested data size is too large", Item scope), the
/// Fetches still execute in request order, and a single-Fetch request
/// keeps succeeding — the budget is per request, and one Fetch can never
/// trip it on its own.
#[tokio::test]
async fn handle_item_operations_attachment_cumulative_budget() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: false,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        max_attachment_bytes: 1024,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let owner = "budget@example.com";
    state
        .storage
        .upsert_item_map(
            owner,
            "cal-href",
            "res-href",
            "EWS-evt-1",
            "uid-1",
            "etag-1",
        )
        .await
        .expect("seed parent item");
    let id_a = seed_file_attachment(&state, owner, "EWS-evt-1", "a.bin", 700).await;
    let id_b = seed_file_attachment(&state, owner, "EWS-evt-1", "b.bin", 700).await;

    async fn run(
        state: &Arc<AppState>,
        owner: &str,
        fetch_bodies: &[String],
        multipart: bool,
        as_wbxml: bool,
    ) -> axum::body::Bytes {
        let request = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">{}</ItemOperations>"#,
            fetch_bodies.join("")
        );
        let response = handle_item_operations(&ItemOperationsCtx {
            state,
            username: owner,
            password: &SecretString::from("pw"),
            xml: &request,
            wbxml: &Wbxml::new(),
            as_wbxml,
            request_id: "req-budget",
            device_id: "test-device",
            multipart,
        })
        .await;
        axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("collect response")
    }
    let fetch_xml = |id: &str| {
        format!(
            r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{id}</AirSyncBase:FileReference></Fetch>"#
        )
    };

    // Three Fetches whose combined content (2100 bytes) exceeds the
    // 1024-byte budget: the first is served, the rest are answered with
    // status 11 — each identified by its own FileReference, in request
    // order, without aborting the command.
    let body = run(
        &state,
        owner,
        &[fetch_xml(&id_a), fetch_xml(&id_a), fetch_xml(&id_b)],
        false,
        false,
    )
    .await;
    let xml = String::from_utf8(body.to_vec()).unwrap();
    let a_block = format!(
        "<Fetch><Status>1</Status><AirSyncBase:FileReference>{id_a}</AirSyncBase:FileReference><AirSync:Class>Calendar</AirSync:Class><Properties><AirSyncBase:ContentType>application/octet-stream</AirSyncBase:ContentType><Total>700</Total><Data>{}</Data></Properties></Fetch>",
        BASE64.encode([0x42u8; 700])
    );
    assert!(xml.contains(&a_block), "first Fetch is served: {xml}");
    assert!(
            xml.contains(&format!(
                "<Fetch><Status>11</Status><AirSyncBase:FileReference>{id_a}</AirSyncBase:FileReference></Fetch>"
            )),
            "second Fetch overflows the remainder: {xml}"
        );
    assert!(
            xml.contains(&format!(
                "<Fetch><Status>11</Status><AirSyncBase:FileReference>{id_b}</AirSyncBase:FileReference></Fetch>"
            )),
            "a different attachment counts against the same budget: {xml}"
        );

    // A single-Fetch request of the very same attachment still succeeds:
    // the budget is per request and one Fetch alone never trips it.
    let body = run(&state, owner, &[fetch_xml(&id_b)], false, false).await;
    let xml = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        xml.contains(&format!(
            "<Fetch><Status>1</Status><AirSyncBase:FileReference>{id_b}</AirSyncBase:FileReference>"
        )),
        "single Fetch is not budget-limited: {xml}"
    );

    // Multipart: the overflowing Fetch pushes no binary part, so the
    // parts metadata stays consistent with the <Part> references the
    // WBXML actually emits.
    let body = run(
        &state,
        owner,
        &[fetch_xml(&id_a), fetch_xml(&id_a)],
        true,
        true,
    )
    .await;
    let parts_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    assert_eq!(parts_count, 2, "WBXML part + exactly one content part");
    let meta0_off = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
    let meta0_len = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
    let decoded = Wbxml::new()
        .decode(&body[meta0_off..meta0_off + meta0_len])
        .expect("part 0 is the WBXML response");
    assert!(decoded.contains("<Part>1</Part>"), "got: {decoded}");
    assert!(
            decoded.contains(&format!(
                "<Fetch><Status>11</Status><AirSyncBase:FileReference>{id_a}</AirSyncBase:FileReference></Fetch>"
            )),
            "second Fetch is budget-rejected: {decoded}"
        );
}

/// Status-code mapping of the attachment Fetch paths per
/// [MS-ASCMD] §2.2.3.177.8: unknown store → 9; FileReference with a
/// non-Range Options child → 2; malformed Range → 8; unroutable email
/// backend → 3.
#[tokio::test]
async fn handle_item_operations_attachment_status_mapping() {
    let state = test_sync_state().await;
    let owner = "statusmap@example.com";

    let make = |body: &str| {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">{body}</ItemOperations>"#
        )
    };
    async fn run(state: &Arc<crate::models::AppState>, owner: &str, request: &str) -> String {
        let response = handle_item_operations(&ItemOperationsCtx {
            state,
            username: owner,
            password: &SecretString::from("pw"),
            xml: request,
            wbxml: &Wbxml::new(),
            as_wbxml: false,
            request_id: "req-status-map",
            device_id: "test-device",
            multipart: false,
        })
        .await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("collect response");
        String::from_utf8(body.to_vec()).unwrap()
    }

    // [MS-ASCMD] §2.2.3.178.2: only Mailbox (and the unsupported
    // Document Library) are valid stores.
    let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>DocumentLibrary</Store><AirSyncBase:FileReference>x</AirSyncBase:FileReference></Fetch>"#,
            ),
        )
        .await;
    assert!(
        xml.contains("<Status>9</Status>"),
        "unknown store → 9: {xml}"
    );

    // §2.2.3.143.2: with a FileReference, Range is the only legal
    // Options child.
    let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>x</AirSyncBase:FileReference><Options><AirSyncBase:BodyPreference><AirSyncBase:Type>1</AirSyncBase:Type></AirSyncBase:BodyPreference></Options></Fetch>"#,
            ),
        )
        .await;
    assert!(
        xml.contains("<Status>2</Status>"),
        "invalid option → 2: {xml}"
    );

    // Malformed Range.
    let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>x</AirSyncBase:FileReference><Options><Range>9-0</Range></Options></Fetch>"#,
            ),
        )
        .await;
    assert!(
        xml.contains("<Status>8</Status>"),
        "malformed range → 8: {xml}"
    );

    // A FileReference that is neither gateway-managed nor backed by a
    // reachable email backend: server error, not "attachment missing".
    let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>nosuchblob</AirSyncBase:FileReference></Fetch>"#,
            ),
        )
        .await;
    assert!(
        xml.contains("<Status>3</Status>"),
        "email backend disabled → 3: {xml}"
    );
    assert!(
        xml.contains("<AirSyncBase:FileReference>nosuchblob</AirSyncBase:FileReference>"),
        "the failing Fetch is identified by its FileReference: {xml}"
    );
}

/// The Oof Set audience matching must survive the WBXML wire form: the
/// decoder renders valueless elements as `<AppliesToExternalKnown>
/// </AppliesToExternalKnown>` (Start+End), not the `<Tag/>` self-closing
/// form. A Settings request round-tripped through a real WBXML
/// encode/decode must therefore still yield the per-audience replies and
/// the ExternalAudience the client asked for ([MS-ASCMD] §2.2.3.122).
#[test]
fn test_oof_audience_matching_survives_wbxml_decode() {
    use crate::oof::ExternalAudience;

    let request_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:">
  <Oof>
    <Get/>
    <Set>
      <OofState>1</OofState>
      <OofMessage>
        <AppliesToInternal/>
        <Enabled>1</Enabled>
        <ReplyMessage>I am away (internal)</ReplyMessage>
      </OofMessage>
      <OofMessage>
        <AppliesToExternalKnown/>
        <Enabled>1</Enabled>
        <ReplyMessage>I am away (known external)</ReplyMessage>
      </OofMessage>
      <OofMessage>
        <AppliesToExternalUnknown/>
        <Enabled>1</Enabled>
        <ReplyMessage>I am away (unknown external)</ReplyMessage>
      </OofMessage>
    </Set>
  </Oof>
</Settings>"#;

    // The exact wire path a target client takes: WBXML encode, then the
    // gateway's decode, then the `<Oof>` inner-content extraction.
    let wbxml = Wbxml::new()
        .encode(request_xml)
        .expect("Settings request must encode");
    let decoded = Wbxml::new()
        .decode(&wbxml)
        .expect("Settings request must decode");
    let oof_inner = decoded
        .find("<Oof>")
        .map(|start| start + "<Oof>".len())
        .and_then(|start| {
            decoded[start..]
                .find("</Oof>")
                .map(|end| &decoded[start..start + end])
        })
        .expect("decoded request must carry an Oof block");
    assert!(
        oof_inner.contains("<AppliesToInternal></AppliesToInternal>"),
        "decoder must render valueless tags as Start+End pairs, got: {oof_inner}"
    );

    let wire = oof_audience_from_oof_messages(oof_inner);
    let (internal_reply, external_reply, audience) = (
        wire.internal_reply,
        wire.external_reply,
        wire.external_audience,
    );
    assert_eq!(internal_reply.as_deref(), Some("I am away (internal)"));
    assert_eq!(
        external_reply.as_deref(),
        Some("I am away (unknown external)"),
        "later OofMessage nodes overwrite the external reply"
    );
    assert_eq!(audience, ExternalAudience::All);

    // Known-only audience after WBXML round-trip.
    let known_only = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>1</OofState><OofMessage><AppliesToExternalKnown/><Enabled>1</Enabled><ReplyMessage>away known</ReplyMessage></OofMessage></Set></Oof></Settings>"#;
    let decoded = Wbxml::new()
        .decode(&Wbxml::new().encode(known_only).expect("encode"))
        .expect("decode");
    let oof_inner = decoded
        .find("<Oof>")
        .map(|start| start + "<Oof>".len())
        .and_then(|start| {
            decoded[start..]
                .find("</Oof>")
                .map(|end| &decoded[start..start + end])
        })
        .expect("Oof block");
    let wire = oof_audience_from_oof_messages(oof_inner);
    let (external_reply, audience) = (wire.external_reply, wire.external_audience);
    assert_eq!(external_reply.as_deref(), Some("away known"));
    assert_eq!(audience, ExternalAudience::KnownExternal);

    // Plain-XML self-closing form still matches (XML-mode clients). An
    // internal-only reply means NO external auto-reply — `None`, not
    // `All` ([MS-ASCMD] §2.2.3.127/§2.2.3.128/§2.2.3.129).
    let plain = "<Set><OofState>1</OofState><OofMessage><AppliesToInternal/><Enabled>1</Enabled><ReplyMessage>plain internal</ReplyMessage></OofMessage></Set>";
    let wire = oof_audience_from_oof_messages(plain);
    let (internal_reply, audience) = (wire.internal_reply, wire.external_audience);
    assert_eq!(internal_reply.as_deref(), Some("plain internal"));
    assert_eq!(audience, ExternalAudience::None);

    // Disabled OofMessage nodes are skipped entirely.
    let disabled = "<Set><OofState>1</OofState><OofMessage><AppliesToExternalUnknown/><Enabled>0</Enabled><ReplyMessage>ignored</ReplyMessage></OofMessage></Set>";
    let wire = oof_audience_from_oof_messages(disabled);
    let (internal_reply, external_reply, audience) = (
        wire.internal_reply,
        wire.external_reply,
        wire.external_audience,
    );
    assert_eq!(internal_reply, None);
    assert_eq!(external_reply, None);
    assert_eq!(audience, ExternalAudience::None);
}

/// [MS-ASCMD] §2.2.3.123: a rich-text auto-reply keeps `BodyType` 2 per
/// audience through the parse, and an unknown value degrades to text.
#[test]
fn oof_message_body_type_is_captured_per_audience() {
    let inner = "<Set><OofState>1</OofState>\
             <OofMessage><AppliesToInternal/><Enabled>1</Enabled>\
             <ReplyMessage>&lt;b&gt;away&lt;/b&gt;</ReplyMessage><BodyType>2</BodyType></OofMessage>\
             <OofMessage><AppliesToExternalKnown/><AppliesToExternalUnknown/>\
             <Enabled>1</Enabled><ReplyMessage>away</ReplyMessage><BodyType>9</BodyType></OofMessage>\
             </Set>";
    let wire = oof_audience_from_oof_messages(inner);
    assert_eq!(wire.internal_body_type, 2);
    assert_eq!(wire.external_body_type, 1, "unknown values degrade to text");
    assert_eq!(wire.internal_reply.as_deref(), Some("<b>away</b>"));
    assert_eq!(wire.external_audience, crate::oof::ExternalAudience::All);
}

/// [MS-ASCMD] §2.2.3.122: the Oof section carries `<Get/>` or `<Set>`.
/// Detecting the marker outside the Oof block made every request look like
/// a Get, so a Settings Oof GET ran the SET path (absent OofState → 0) and
/// silently DISABLED the user's auto-reply; a real SET was answered with
/// the Get form instead of a bare Status. Both halves are pinned against a
/// recording JMAP stub so the backend writes are observable.
#[tokio::test]
async fn settings_oof_get_never_writes_and_set_answers_bare_status() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        calls: StdArc<std::sync::Mutex<Vec<String>>>,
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
            ctl.calls.lock().unwrap().push(name.to_string());
            let result = match name {
                "VacationResponse/get" => json!({
                    "accountId": "a",
                    "state": "v1",
                    "list": [{"id": "singleton", "isEnabled": true, "textBody": "away"}]
                }),
                "VacationResponse/set" => {
                    json!({"accountId": "a", "updated": {"singleton": null}})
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
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = Ctl {
        base: base.clone(),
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
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let pw = SecretString::from("pw");

    // GET: renders the stored settings and issues NO write.
    let get_body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Get/></Oof></Settings>"#;
    let text = response_text(
        handle_settings(
            &state,
            "user@example.com",
            &pw,
            &Wbxml::new(),
            false,
            "rid",
            get_body,
        )
        .await,
    )
    .await;
    assert!(text.contains("<Oof>"), "{text}");
    assert!(text.contains("<Get>"), "{text}");
    assert!(text.contains("<OofState>1</OofState>"), "{text}");
    assert!(
        !calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "VacationResponse/set"),
        "an Oof GET must never write settings"
    );

    // SET: writes once and answers a bare Status block (no Get form).
    let set_body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>1</OofState><OofMessage><AppliesToInternal/><Enabled>1</Enabled><ReplyMessage>away</ReplyMessage><BodyType>1</BodyType></OofMessage></Set></Oof></Settings>"#;
    let text = response_text(
        handle_settings(
            &state,
            "user@example.com",
            &pw,
            &Wbxml::new(),
            false,
            "rid",
            set_body,
        )
        .await,
    )
    .await;
    assert!(
        text.contains("<Oof><Status>1</Status></Oof>"),
        "a Set answers a bare Status: {text}"
    );
    assert!(
        !text.contains("<Get>"),
        "a Set must not render a Get: {text}"
    );
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == "VacationResponse/set")
            .count(),
        1,
        "a Set writes exactly once"
    );
}

/// Stub JMAP backend for the OOF merge tests: serves `/session`, answers
/// `VacationResponse/get` with `get_result`, `VacationResponse/set` with a
/// success, and records every `POST /` body so the written arguments are
/// observable.
async fn spawn_oof_stub(
    get_result: serde_json::Value,
) -> (
    String,
    std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct OofStubCtl {
        get_result: Arc<Mutex<Value>>,
        recorded: Arc<Mutex<Vec<Value>>>,
    }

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

    async fn api(
        axum::Extension(ctl): axum::Extension<OofStubCtl>,
        body: String,
    ) -> axum::response::Response {
        let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        ctl.recorded.lock().unwrap().push(request.clone());
        let mut responses = Vec::new();
        for call in request
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let result = match name {
                "VacationResponse/get" => ctl.get_result.lock().unwrap().clone(),
                "VacationResponse/set" => {
                    json!({"accountId": "a", "updated": {"singleton": null}})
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
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let ctl = OofStubCtl {
        get_result: Arc::new(Mutex::new(get_result)),
        recorded: recorded.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, recorded)
}

async fn oof_state_with_jmap(base: String) -> std::sync::Arc<crate::models::AppState> {
    use secrecy::SecretString;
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
    std::sync::Arc::new(crate::models::AppState::new(
        cfg,
        std::sync::Arc::new(storage),
    ))
}

/// [MS-ASCMD] §2.2.3.123: `OofMessage` is OPTIONAL, and an omitted message
/// means "leave the reply alone". A bare `<Set><OofState>0</OofState></Set>`
/// (the shape Outlook sends to switch auto-reply off) must not erase the
/// stored reply: the gateway merges the stored settings before writing.
#[tokio::test]
async fn settings_oof_set_without_messages_preserves_stored_reply() {
    let (base, recorded) = spawn_oof_stub(serde_json::json!({
        "accountId": "a",
        "state": "v1",
        "list": [{"id": "singleton", "isEnabled": true, "textBody": "away"}]
    }))
    .await;
    let state = oof_state_with_jmap(base).await;
    let pw = SecretString::from("pw");
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>0</OofState></Set></Oof></Settings>"#;
    let text = response_text(
        handle_settings(
            &state,
            "user@example.com",
            &pw,
            &Wbxml::new(),
            false,
            "rid",
            body,
        )
        .await,
    )
    .await;
    assert!(text.contains("<Oof><Status>1</Status></Oof>"), "{text}");
    let rec = recorded.lock().unwrap().clone();
    let set_args = rec
        .iter()
        .flat_map(|r| {
            r.get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        })
        .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("VacationResponse/set"))
        .map(|c| c[1].clone())
        .expect("a Set must write");
    let update = &set_args["update"]["singleton"];
    assert_eq!(update["isEnabled"], serde_json::json!(false));
    assert_eq!(
        update["textBody"],
        serde_json::json!("away"),
        "the stored reply must survive a bare disable: {update}"
    );
}

/// A read failure during the merge must FAIL the Set (Status 6) rather than
/// write an empty reply, which would silently erase the user's message.
#[tokio::test]
async fn settings_oof_set_without_messages_fails_closed_on_read_error() {
    let (base, recorded) =
        spawn_oof_stub(serde_json::json!({"type": "serverFail", "description": "boom"})).await;
    let state = oof_state_with_jmap(base).await;
    let pw = SecretString::from("pw");
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>1</OofState></Set></Oof></Settings>"#;
    let text = response_text(
        handle_settings(
            &state,
            "user@example.com",
            &pw,
            &Wbxml::new(),
            false,
            "rid",
            body,
        )
        .await,
    )
    .await;
    assert!(text.contains("<Oof><Status>6</Status></Oof>"), "{text}");
    assert!(
        !recorded.lock().unwrap().iter().any(|r| {
            r.get("methodCalls")
                .and_then(|v| v.as_array())
                .is_some_and(|calls| {
                    calls
                        .iter()
                        .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("VacationResponse/set"))
                })
        }),
        "a failed merge must not write settings"
    );
}

/// [MS-ASCMD] §2.2.3.45 / §2.2.3.46: Settings echoes a `Status` for BOTH
/// the `DeviceInformation` and `DevicePassword` sections, and a
/// DeviceInformation-only request must not be answered with an unsolicited
/// `UserInformation` block. No `WWW-Authenticate` challenge and no global
/// `Status` 142 is ever emitted for the no-op policy.
#[tokio::test]
async fn settings_echoes_device_information_and_device_password_status_one() {
    let state = test_ping_state().await;
    let request = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:">
  <DeviceInformation>
    <Set>
      <FriendlyName>Phone</FriendlyName>
      <Model>Pixel</Model>
      <OS>Android</OS>
    </Set>
  </DeviceInformation>
  <DevicePassword>
    <Set>
      <Password>secret</Password>
    </Set>
  </DevicePassword>
</Settings>"#;
    let response = handle_settings(
        &state,
        "user@example.com",
        &SecretString::from("pw"),
        &Wbxml::new(),
        false,
        "rid",
        request,
    )
    .await;
    assert!(
        response.headers().get("www-authenticate").is_none(),
        "Settings must never challenge for a no-op policy"
    );
    let text = response_text(response).await;
    assert!(
        text.contains("<DeviceInformation><Status>1</Status></DeviceInformation>"),
        "DeviceInformation must be echoed with Status 1: {text}"
    );
    assert!(
        text.contains("<DevicePassword><Status>1</Status></DevicePassword>"),
        "DevicePassword must answer Status 1: {text}"
    );
    assert!(
        !text.contains("<UserInformation>"),
        "a DeviceInformation-only request must not gain a UserInformation block: {text}"
    );
    assert!(
        !text.contains(">142<"),
        "no global 142 for a no-op policy: {text}"
    );

    // DeviceInformation WITHOUT DevicePassword: the `!has_device_information`
    // half of the unsolicited-UserInformation condition is what suppresses
    // the fallback here, so it needs its own case.
    let only_device_information = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:">
  <DeviceInformation>
    <Set>
      <FriendlyName>Phone</FriendlyName>
      <Model>Pixel</Model>
      <OS>Android</OS>
    </Set>
  </DeviceInformation>
</Settings>"#;
    let response = handle_settings(
        &state,
        "user@example.com",
        &SecretString::from("pw"),
        &Wbxml::new(),
        false,
        "rid",
        only_device_information,
    )
    .await;
    let text = response_text(response).await;
    assert!(
        text.contains("<DeviceInformation><Status>1</Status></DeviceInformation>"),
        "DeviceInformation must be echoed with Status 1: {text}"
    );
    assert!(
        !text.contains("<UserInformation>"),
        "DeviceInformation alone must not gain a UserInformation block: {text}"
    );
    assert!(
        !text.contains("<DevicePassword>"),
        "no DevicePassword block was requested: {text}"
    );
}

/// [MS-ASCMD] §2.2.1.11 / §6.25: a MeetingResponse with no `<Request>`
/// child cannot produce a spec-shaped Result and is rejected with 400.
#[tokio::test]
async fn meeting_response_without_request_element_is_bad_request() {
    let state = test_sync_state().await;
    let response = handle_meeting_response(
            &state,
            "user@example.com",
            &SecretString::from("pw"),
            r#"<?xml version="1.0" encoding="utf-8"?><MeetingResponse xmlns="MeetingResponse:"></MeetingResponse>"#,
            &Wbxml::new(),
            false,
            "rid",
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

fn make_meeting_response(body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><MeetingResponse xmlns="MeetingResponse:">{body}</MeetingResponse>"#
    )
}

async fn run_meeting_response(state: &Arc<crate::models::AppState>, xml: &str) -> String {
    let response = handle_meeting_response(
        state,
        "user@example.com",
        &SecretString::from("pw"),
        xml,
        &Wbxml::new(),
        false,
        "rid",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    response_text(response).await
}

/// [MS-ASCMD] §2.2.3.92.1: an InstanceId that passes schema validation
/// but is not a valid dateTime yields Status 104 — the raw wire value is
/// echoed back untouched.
#[tokio::test]
async fn meeting_response_malformed_instance_id_yields_104() {
    let state = test_sync_state().await;
    let xml = make_meeting_response(
        r#"<Request><UserResponse>1</UserResponse><RequestId>em-abc</RequestId><InstanceId>not-a-date</InstanceId></Request>"#,
    );
    let body = run_meeting_response(&state, &xml).await;
    assert!(
        body.contains("<Status>104</Status>"),
        "expected status 104, body: {body}"
    );
    assert!(
        body.contains("<RequestId>em-abc</RequestId>"),
        "body: {body}"
    );
    assert!(
        body.contains("<InstanceId>not-a-date</InstanceId>"),
        "body: {body}"
    );
}

/// [MS-ASCMD] §2.2.3.151 / §2.2.3.98.2 / §2.2.3.194: an address must be
/// exactly one of RequestId / search:LongId, and UserResponse must be
/// 1/2/3 — each violation is Status 2 per §2.2.3.177.9.
#[tokio::test]
async fn meeting_response_address_and_user_response_validation() {
    let state = test_sync_state().await;
    let xml = make_meeting_response(
            &[
                r#"<Request><UserResponse>1</UserResponse><RequestId>em-a</RequestId><LongId>em-b</LongId></Request>"#,
                r#"<Request><UserResponse>1</UserResponse></Request>"#,
                r#"<Request><UserResponse>7</UserResponse><RequestId>em-c</RequestId></Request>"#,
            ]
            .concat(),
        );
    let body = run_meeting_response(&state, &xml).await;
    assert_eq!(body.matches("<Result>").count(), 3, "body: {body}");
    assert_eq!(
        body.matches("<Status>2</Status>").count(),
        3,
        "body: {body}"
    );
}

/// [MS-ASCMD] §2.2.3.140/§2.2.3.141: ProposedStartTime and ProposedEndTime
/// are an all-or-nothing pair — one without the other is Status 2.
#[tokio::test]
async fn meeting_response_lone_proposed_time_is_invalid() {
    let state = test_sync_state().await;
    let xml = make_meeting_response(
        r#"<Request><UserResponse>2</UserResponse><RequestId>em-a</RequestId><SendResponse><ProposedStartTime>2026-07-10T09:00:00.000Z</ProposedStartTime></SendResponse></Request>"#,
    );
    let body = run_meeting_response(&state, &xml).await;
    assert!(
        body.contains("<Status>2</Status>"),
        "expected status 2, body: {body}"
    );
}

/// [MS-ASCMD] §2.2.3.177.9 Status 2: the request references an item
/// other than a meeting request, email, or calendar item — an unknown
/// calendar address never touches the backend.
#[tokio::test]
async fn meeting_response_unknown_calendar_address_is_invalid_item() {
    let state = test_sync_state().await;
    let xml = make_meeting_response(
        r#"<Request><UserResponse>1</UserResponse><RequestId>cal-does-not-exist</RequestId></Request>"#,
    );
    let body = run_meeting_response(&state, &xml).await;
    assert!(
        body.contains("<Status>2</Status>"),
        "expected status 2, body: {body}"
    );
}

/// [MS-ASCMD] §2.2.3.177.9 Status 3: a server/backend failure resolving
/// the addressed item. The test JMAP endpoint is unroutable, so an em-
/// address deterministically fails with a server error, not Status 2.
#[tokio::test]
async fn meeting_response_unresolvable_email_address_is_server_error() {
    let state = test_sync_state().await;
    let xml = make_meeting_response(
        r#"<Request><UserResponse>1</UserResponse><RequestId>em-unreachable</RequestId></Request>"#,
    );
    let body = run_meeting_response(&state, &xml).await;
    assert!(
        body.contains("<Status>3</Status>"),
        "expected status 3, body: {body}"
    );
}

/// [MS-ASWBXML] code page 8: the rendered response must survive a full
/// WBXML round-trip through the actual binary response path (as_wbxml)
/// — the deployed clients receive this form.
#[tokio::test]
async fn meeting_response_handler_roundtrips_through_wbxml() {
    let state = test_sync_state().await;
    let xml = make_meeting_response(
        r#"<Request><UserResponse>1</UserResponse><RequestId>cal-does-not-exist</RequestId><InstanceId>2026-07-10T09:00:00.000Z</InstanceId></Request>"#,
    );
    let response = handle_meeting_response(
        &state,
        "user@example.com",
        &SecretString::from("pw"),
        &xml,
        &Wbxml::new(),
        true,
        "rid",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("wbxml body");
    let decoded = Wbxml::new()
        .decode(&bytes)
        .expect("MeetingResponse WBXML response must decode");
    assert!(decoded.contains("<MeetingResponse"), "{decoded}");
    assert!(decoded.contains("<Status>2</Status>"), "{decoded}");
    assert!(
        decoded.contains("<InstanceId>2026-07-10T09:00:00.000Z</InstanceId>"),
        "{decoded}"
    );
}

/// In-memory AppState pointing at an unreachable loopback JMAP endpoint so
/// every credential probe fails as a backend outage.
async fn auth_outage_state() -> Arc<AppState> {
    use crate::models::AppState;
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
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

fn basic_auth_header_value(user: &str, pass: &str) -> HeaderValue {
    let encoded = BASE64.encode(format!("{user}:{pass}"));
    HeaderValue::from_str(&format!("Basic {encoded}")).unwrap()
}

/// A backend outage on the EAS front door must answer 503 + Retry-After,
/// never 401 (which makes Outlook re-prompt for a password) — AUDIT.md §17.
#[tokio::test]
async fn handle_returns_503_not_401_when_auth_backend_is_down() {
    let state = auth_outage_state().await;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        basic_auth_header_value("user@example.com", "pw"),
    );
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    let body = Bytes::from_static(
        b"<?xml version=\"1.0\"?><FolderSync xmlns=\"AirSync:\"><SyncKey>0</SyncKey></FolderSync>",
    );

    let resp = handle(
        State(state),
        Method::POST,
        Query(HashMap::new()),
        headers,
        body,
    )
    .await;

    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a backend outage must be retryable, not 401"
    );
    assert!(resp.headers().contains_key(header::RETRY_AFTER));
    assert!(!resp.headers().contains_key(header::WWW_AUTHENTICATE));
}

/// A backend outage that RESOLVES on the next request is not cached into a
/// sticky rejection: the first probe answers 503, the very next one with the
/// same credentials must authenticate and serve the request.
#[tokio::test]
async fn handle_backend_outage_is_not_cached_and_recovers() {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        up: Arc<AtomicBool>,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::response::Response {
        if !ctl.up.load(Ordering::SeqCst) {
            return axum::response::Response::builder()
                .status(503)
                .body(axum::body::Body::empty())
                .unwrap();
        }
        axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({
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
                    .unwrap(),
                ))
                .unwrap()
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mb-inbox"],"total":1}),
                "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                    {"id":"mb-inbox","name":"Inbox","role":"inbox","parentId":null,
                     "sortOrder":0,"totalEmails":0,"unreadEmails":0,"totalThreads":0,
                     "unreadThreads":0,"myRights":{"mayRead":true,"mayAddItems":true,
                     "mayRemoveItems":true,"maySetSeen":true,"maySetKeywords":true,
                     "mayCreateChild":false,"mayRename":false,"mayDelete":false,
                     "maySubmit":false}}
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
    let up = Arc::new(AtomicBool::new(false));
    let ctl = Ctl {
        base: base.clone(),
        up: up.clone(),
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
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base,
        caldav_base: String::new(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        // Keep the probe rate cap out of the way: this test measures cache
        // stickiness, not probe spacing.
        auth_probe_min_interval_ms: 0,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));

    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        basic_auth_header_value("user@example.com", "pw"),
    );
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    // The front door decodes the body as WBXML unconditionally, so a real
    // encoded FolderSync prime is required to reach the handler.
    let body = Bytes::from(
            Wbxml::new()
                .encode(
                    r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><SyncKey>0</SyncKey></FolderSync>"#,
                )
                .expect("encode FolderSync prime"),
        );
    let mut query = HashMap::new();
    query.insert("Cmd".to_string(), "FolderSync".to_string());
    query.insert("DeviceId".to_string(), "dev-recover".to_string());
    query.insert("SyncKey".to_string(), "0".to_string());

    let first = handle(
        State(state.clone()),
        Method::POST,
        Query(query.clone()),
        headers.clone(),
        body.clone(),
    )
    .await;
    assert_eq!(
        first.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "the first probe must see the outage"
    );

    // The backend recovers; the SAME credentials must now authenticate.
    up.store(true, Ordering::SeqCst);
    let second = handle(State(state), Method::POST, Query(query), headers, body).await;
    assert_eq!(
        second.status(),
        StatusCode::OK,
        "the outage must not be cached: the second request must authenticate"
    );
    let second_is_wbxml = second
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("wbxml"));
    let text = if second_is_wbxml {
        let bytes = axum::body::to_bytes(second.into_body(), usize::MAX)
            .await
            .expect("response body");
        Wbxml::new()
            .decode(&bytes)
            .expect("decode FolderSync response")
    } else {
        response_text(second).await
    };
    assert!(
        text.contains("<FolderSync") && text.contains("<SyncKey>"),
        "the recovered request must serve the folder hierarchy, got: {text}"
    );
}

#[test]
fn server_error_retry_status_gated_on_protocol_version() {
    // 111 is only valid for 14.0+ ([MS-ASCMD] §2.2.3.177.8); 2.5/12.0/12.1
    // must get a bare HTTP 503 with no status element.
    assert!(!eas_supports_server_error_retry("12.0"));
    assert!(!eas_supports_server_error_retry("12.1"));
    assert!(!eas_supports_server_error_retry("2.5"));
    assert!(eas_supports_server_error_retry("14.0"));
    assert!(eas_supports_server_error_retry("14.1"));
    assert!(eas_supports_server_error_retry("16.0"));
    assert!(eas_supports_server_error_retry("16.1"));
    // A bare major treats as the base version; garbage is unsupported.
    assert!(eas_supports_server_error_retry("16"));
    assert!(!eas_supports_server_error_retry("garbage"));
    assert!(!eas_supports_server_error_retry(""));
}

async fn outage_response_for_version(version: Option<&str>) -> Response {
    let state = auth_outage_state().await;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        basic_auth_header_value("user@example.com", "pw"),
    );
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    if let Some(v) = version {
        headers.insert(
            "MS-ASProtocolVersion",
            HeaderValue::from_str(v).expect("version header"),
        );
    }
    let body = Bytes::from_static(
        b"<?xml version=\"1.0\"?><FolderSync xmlns=\"AirSync:\"><SyncKey>0</SyncKey></FolderSync>",
    );
    handle(
        State(state),
        Method::POST,
        Query(HashMap::new()),
        headers,
        body,
    )
    .await
}

#[tokio::test]
async fn outage_omits_status_111_for_12_1() {
    let resp = outage_response_for_version(Some("12.1")).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resp.headers().contains_key(header::RETRY_AFTER));
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        body.is_empty(),
        "12.1 must get a bare 503 (no Status 111), got {:?}",
        String::from_utf8_lossy(&body)
    );
}

#[tokio::test]
async fn outage_includes_status_111_for_16_1() {
    let resp = outage_response_for_version(Some("16.1")).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains(">111<"),
        "16.1 must get Status 111, got {text}"
    );
}

#[tokio::test]
async fn outage_without_version_header_is_bare_503() {
    let resp = outage_response_for_version(None).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        body.is_empty(),
        "an unknown protocol version must get the widest-compat bare 503"
    );
}

/// §11: Search `<Options>` parsing — Range echo from within `<Store>`.
#[test]
fn test_search_request_range_from_options() {
    let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>10-19</Range><MaxItems>5</MaxItems></Options></Store></Search>"#;
    let req = parse_search_request(xml);
    assert_eq!(req.store_name, "Mailbox");
    assert_eq!(req.query_text.as_deref(), Some("test"));
    assert_eq!(req.range_start, 10);
    assert_eq!(req.range_end, 19);
    assert_eq!(req.max_items, Some(5));
}

/// §11: Search `<Options>` — missing Range defaults to 0-99.
#[test]
fn test_search_request_default_range() {
    let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query></Store></Search>"#;
    let req = parse_search_request(xml);
    assert_eq!(req.range_start, 0);
    assert_eq!(req.range_end, 99);
    assert_eq!(req.max_items, None);
}

/// §11: Search `<Options>` — Range without MaxItems.
#[test]
fn test_search_request_range_no_max_items() {
    let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>20-39</Range></Options></Store></Search>"#;
    let req = parse_search_request(xml);
    assert_eq!(req.range_start, 20);
    assert_eq!(req.range_end, 39);
    assert_eq!(req.max_items, None);
}

/// §11: Search `<Options>` — GAL store with Range/MaxItems.
#[test]
fn test_search_request_gal_store_range() {
    let xml = r#"<Search xmlns="Search:"><Store><Name>GAL</Name><Query>smith</Query><Options><Range>0-49</Range><MaxItems>10</MaxItems></Options></Store></Search>"#;
    let req = parse_search_request(xml);
    assert_eq!(req.store_name, "GAL");
    assert_eq!(req.query_text.as_deref(), Some("smith"));
    assert_eq!(req.range_start, 0);
    assert_eq!(req.range_end, 49);
    assert_eq!(req.max_items, Some(10));
}

/// §11: `search_response_envelope` echoes Range and Total correctly.
#[test]
fn test_search_response_envelope_range_and_total() {
    let response = search_response_envelope(
        "1",
        Some("0-4"),
        Some(42),
        "<Result><AirSync:Class>Email</AirSync:Class><LongId>em-abc</LongId><AirSync:CollectionId>2</AirSync:CollectionId><Properties/></Result>",
        "",
    );
    assert!(response.contains("<Range>0-4</Range>"), "{response}");
    assert!(response.contains("<Total>42</Total>"), "{response}");
    assert!(response.contains("<Status>1</Status>"), "{response}");
}

/// §11: A Range whose end is `usize::MAX` is capped so `range_end + 1`
/// (GAL bound) and `range_end - range_start + 1` (window length) never
/// overflow (§11, CodeRabbit stability review on PR #2007).
#[test]
fn test_search_request_range_end_capped_below_usize_max() {
    let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>0-18446744073709551615</Range></Options></Store></Search>"#;
    let req = parse_search_request(xml);
    assert_eq!(req.range_end, usize::MAX - 1);
    assert_eq!(req.range_start, 0);
}

/// §11: A malformed Range where start > end clamps start to end (zero-width
/// window) instead of underflowing.
#[test]
fn test_search_request_range_start_clamped_to_end() {
    let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>50-10</Range></Options></Store></Search>"#;
    let req = parse_search_request(xml);
    assert_eq!(req.range_start, 10);
    assert_eq!(req.range_end, 10);
}

/// §11: DocumentLibrary store → status 11 (not served).
#[test]
fn test_search_document_library_status_11() {
    let xml = r#"<?xml version="1.0"?>
<Search xmlns="Search:"><Store><Name>DocumentLibrary</Name><Query>test</Query></Store></Search>"#;
    let req = parse_search_request(xml);
    assert_eq!(req.store_name, "DocumentLibrary");
    // handle_search returns status 11 for non-Mailbox/GAL stores.
    assert_ne!(req.store_name, "Mailbox");
    assert!(!req.store_name.eq_ignore_ascii_case("GAL"));
}

/// §11: `handle_search` exercises the DocumentLibrary path and returns
/// protocol status 11 ("FolderSync required") — not just a store-name
/// check. A DocumentLibrary store is not served even with no backend
/// configured.
#[tokio::test]
async fn test_search_document_library_handle_returns_status_11() {
    use crate::models::AppState;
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
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let wbxml = Wbxml::new();
    let xml = r#"<Search xmlns="Search:"><Store><Name>DocumentLibrary</Name><Query>test</Query></Store></Search>"#;
    let resp = handle_search(
        &state,
        "user@example.com",
        SecretString::from("pw"),
        xml,
        &wbxml,
        false,
        "test-request",
    )
    .await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Status>11</Status>"),
        "DocumentLibrary search must return status 11, got: {text}"
    );
}

/// A clipped initial sync whose resume-cursor write fails must FAIL CLOSED:
/// the next non-zero Sync would otherwise find no cursor, route to the
/// DELTA path from the first page's query state, and never deliver the
/// messages on the later pages.
#[tokio::test]
async fn test_email_initial_sync_fails_closed_when_cursor_persist_fails() {
    use crate::models::AppState;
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
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS0","ids":["m1","m2"],"total":3,"position":0})
                }
                "Email/get" => json!({"accountId":"a","state":"D0","list":[
                    {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"},
                    {"id":"m2","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s2","receivedAt":"2026-01-01T00:00:00Z"}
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // Poison the cursor write so a clipped prime cannot persist its resume
    // point. The mailbox (total 3) exceeds the window (2), so the prime is
    // clipped and MUST persist the cursor before acknowledging.
    sqlx::query(
        "CREATE TRIGGER poison_cursor BEFORE INSERT ON email_sync_cursor \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "0",
        window: 2,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;

    assert!(
        result.is_err(),
        "a failed cursor write on a clipped prime must fail closed: {result:?}"
    );
    assert!(
        state
            .storage
            .get_email_sync_cursor(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "no cursor row may exist when the persist failed"
    );
}

/// A failed keyword-baseline capture must FAIL CLOSED the initial prime:
/// `Email/queryChanges` cannot report a flag-only edit, so a prime that
/// proceeds without a baseline would silently drop a flag edit made before
/// the rotating scan first reaches the message.
#[tokio::test]
async fn test_email_initial_sync_fails_closed_when_baseline_capture_fails() {
    use crate::models::AppState;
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
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                }
                "Email/get" => json!({"accountId":"a","state":"D0","list":[
                    {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"}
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    sqlx::query(
        "CREATE TRIGGER poison_kw BEFORE INSERT ON email_keyword_baseline \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "0",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;

    assert!(
        result.is_err(),
        "a failed keyword-baseline capture must fail the prime closed: {result:?}"
    );
    assert!(
        state
            .storage
            .get_email_sync_cursor(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "the prime must not acknowledge (no cursor) when the baseline capture failed"
    );
}

/// An initial prime must SEED the flag baseline for every message it
/// delivers as an `<Add>`: a message that arrived during pagination is
/// absent from the baseline captured at the start of the sync, and the
/// bounded rotating scan records a first observation WITHOUT a `<Change>`,
/// so a flag edit made before the scan reaches the message would be silently
/// dropped. The delivered keywords must therefore be recorded.
#[tokio::test]
async fn test_email_initial_sync_seeds_keyword_baseline_for_delivered_adds() {
    use crate::models::AppState;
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
                    // sees a STALE flag set; the delivery fetch requests the
                    // full property set and sees the CURRENT set. Only the
                    // delivered-Add seed can make the final baseline match
                    // the current set.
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "0",
        window: 10,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;
    assert!(result.is_ok(), "initial prime must succeed: {result:?}");

    let seeded = state
        .storage
        .get_email_keyword(owner, &scoped, "m1")
        .await
        .unwrap();
    let mut expected = vec!["$flagged".to_string(), "$seen".to_string()];
    expected.sort();
    assert_eq!(
        seeded,
        Some(expected),
        "the delivered <Add>'s keywords must be seeded into the flag baseline"
    );
}

/// A DRAINED initial Sync whose `sync_state` write fails must FAIL CLOSED:
/// the client is told to continue from a fresh SyncKey, and its next
/// non-zero Sync routes to the DELTA path. If the query-state token was not
/// stored, that delta starts from an empty state, answers an empty success
/// window, and the mailbox stays unprimed until a manual re-prime.
#[tokio::test]
async fn test_email_initial_sync_fails_closed_when_state_write_fails() {
    use crate::models::AppState;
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
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                }
                "Email/get" => json!({"accountId":"a","state":"D0","list":[
                    {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"}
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // Poison the SyncKey/state write. The mailbox (total 1) fits the window
    // (512), so the prime DRAINS and MUST persist the state token before
    // acknowledging.
    sqlx::query(
        "CREATE TRIGGER poison_state BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
    )
    .execute(state.storage.pool())
    .await
    .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "0",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;

    assert!(
        result.is_err(),
        "a failed state write on a drained prime must fail closed: {result:?}"
    );
}

/// [MS-ASCMD] §2.2.3.72: a Sync with `<GetChanges>0</GetChanges>` asks only
/// for the client's own mutations to be acknowledged. Nothing may be
/// delivered OR consumed — the previous query token must survive, so the
/// queued change still reaches the client on its next GetChanges=1 Sync.
#[tokio::test]
async fn test_email_sync_get_changes_false_acknowledges_without_consuming_the_feed() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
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
        ctl.seen.lock().unwrap().push(req.clone());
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
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                }
                // One message arrived after the prime: the delta from QS0
                // must report it.
                "Email/queryChanges" => json!({
                    "accountId":"a","oldQueryState":"QS0","newQueryState":"QS1",
                    "added":[{"id":"m2","index":0}]
                }),
                "Email/get" => json!({"accountId":"a","state":"D0","list":[
                    {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"},
                    {"id":"m2","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s2","receivedAt":"2026-01-02T00:00:00Z"}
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
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let ctl = Ctl {
        base: base.clone(),
        seen: seen.clone(),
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
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-gc");
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();

    // Prime: one message, drained, token QS0.
    let prime = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "0",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("prime must succeed");
    assert!(prime.contains("<Status>1</Status>"), "prime: {prime}");
    let prime_key = extract_first_tag_text(&prime, b"SyncKey")
        .expect("prime key")
        .to_string();
    let stored = state
        .storage
        .get_sync_key(owner, &scoped)
        .await
        .unwrap()
        .expect("stored key");
    assert_eq!(stored.1.as_deref(), Some("QS0"), "prime stores the token");

    // GetChanges=0 with the client's key: acknowledged, nothing delivered.
    let ack = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: &prime_key,
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: false,
    })
    .await
    .expect("acknowledgement must succeed");
    assert!(ack.contains("<Status>1</Status>"), "ack: {ack}");
    assert!(
        !ack.contains("<Commands>"),
        "GetChanges=0 must deliver nothing: {ack}"
    );
    let ack_key = extract_first_tag_text(&ack, b"SyncKey")
        .expect("ack key")
        .to_string();
    assert_ne!(ack_key, prime_key, "the key must still rotate");
    let after_ack = state
        .storage
        .get_sync_key(owner, &scoped)
        .await
        .unwrap()
        .expect("stored key after ack");
    assert_eq!(after_ack.0, ack_key, "the new key is persisted");
    assert_eq!(
        after_ack.1.as_deref(),
        Some("QS0"),
        "the query token must NOT be consumed by a GetChanges=0 Sync"
    );

    // The next GetChanges=1 Sync from the acknowledged key still diffs from
    // the PRE-ack query state, so the change that arrived in between is
    // requested (not skipped).
    let before = seen.lock().unwrap().len();
    let delta = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: &ack_key,
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("delta must succeed");
    assert!(delta.contains("<Status>1</Status>"), "delta: {delta}");
    let queried_from: Vec<String> = seen.lock().unwrap()[before..]
        .iter()
        .flat_map(|req| {
            req.get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
        })
        .filter(|call| call.get(0).and_then(|v| v.as_str()) == Some("Email/queryChanges"))
        .filter_map(|call| {
            call.get(1)
                .and_then(|args| args.get("sinceQueryState"))
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .collect();
    assert_eq!(
        queried_from,
        vec!["QS0".to_string()],
        "the delta must resume from the pre-ack state, not a consumed one (delta: {delta})"
    );
}

/// A transient JMAP account lookup failure on the FIRST email Sync must FAIL
/// CLOSED, not be acknowledged with a fresh (unstored) SyncKey: the client's
/// next non-zero Sync would then enter the delta path with no state and
/// receive repeated empty-success windows, so the mailbox is never primed.
#[tokio::test]
async fn test_email_initial_sync_fails_closed_when_account_lookup_fails() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use std::sync::Arc as StdArc;

    // The session endpoint 500s, so `get_account_id` (which reads the
    // session) errors before any Email/query runs.
    async fn session() -> axum::response::Response {
        axum::response::Response::builder()
            .status(500)
            .body(axum::body::Body::from("backend down"))
            .unwrap()
    }

    async fn api(_body: String) -> axum::response::Response {
        axum::response::Response::builder()
            .status(500)
            .body(axum::body::Body::from("backend down"))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api));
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "0",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;

    assert!(
        result.is_err(),
        "a failed JMAP account lookup must fail the prime closed: {result:?}"
    );
}

/// A transient cursor READ failure must FAIL the routing decision closed:
/// flattening it to "no cursor" would route a clipped-prime continuation to
/// the delta path from the first page's query state (which already covers
/// the not-yet-delivered tail), permanently skipping those messages.
#[tokio::test]
async fn test_email_sync_fails_closed_when_cursor_read_fails() {
    use crate::models::AppState;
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
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS0","ids":[],"total":0,"position":0})
                }
                "Email/get" => json!({"accountId":"a","state":"D0","list":[]}),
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // A matching key so the routing key-validation passes and the cursor
    // read is actually reached.
    state
        .storage
        .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
        .await
        .unwrap();
    // Poison the cursor read so routing cannot decide.
    sqlx::query("DROP TABLE email_sync_cursor")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "contkey",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;

    assert!(
        result.is_err(),
        "a failed cursor read must fail the sync closed: {result:?}"
    );
}

/// The initial-sync handler re-reads the resume cursor after the routing
/// guard already did. That SECOND read must fail closed too: flattening it
/// to "no cursor" would restart the walk from position 0 with no anchor or
/// base state, re-deriving every already-delivered page and re-capturing
/// the keyword baseline.
#[tokio::test]
async fn test_email_initial_sync_fails_closed_when_cursor_reread_fails() {
    use crate::models::AppState;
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
        _body: String,
    ) -> axum::response::Response {
        let resp = json!({"methodResponses": [], "sessionState": "s"});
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // Poison the cursor read the handler itself performs.
    sqlx::query("DROP TABLE email_sync_cursor")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let jmap = state.jmap_client.as_ref().unwrap().clone();
    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_initial_sync(
        &EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        },
        "inbox",
    )
    .await;

    assert!(
        result.is_err(),
        "the initial-sync cursor re-read must fail closed, not restart the walk: {result:?}"
    );
}

/// A continuation of a clipped initial sync must pin its page on the last
/// delivered message with an RFC 8620 §5.5 `anchor` (+`anchorOffset: 1`),
/// not a numeric `position` — a concurrent deletion would otherwise shift
/// the tail below the stale offset and skip a message forever.
#[tokio::test]
async fn test_email_initial_sync_continuation_uses_anchor() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        queries: StdArc<std::sync::Mutex<Vec<Value>>>,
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
            if name == "Email/query" {
                ctl.queries
                    .lock()
                    .unwrap()
                    .push(call.get(1).cloned().unwrap_or(Value::Null));
            }
            let result = match name {
                "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS1","ids":["m3"],"total":5,"position":3})
                }
                "Email/get" => json!({"accountId":"a","state":"D1","list":[
                    {"id":"m3","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s3","receivedAt":"2026-01-01T00:00:00Z"}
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
    let ctl = Ctl {
        base: base.clone(),
        queries: StdArc::new(std::sync::Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl.clone()));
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // A clipped prime left a cursor pinned on m2 (the last delivered id),
    // committing the cursor AND the continuation SyncKey together.
    state
        .storage
        .set_email_sync_cursor(owner, &scoped, 2, Some("QS0"), Some("m2"))
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "contkey",
        window: 2,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("continuation sync");

    assert!(
        xml.contains("<Add><ServerId>em-m3</ServerId>"),
        "the continuation must deliver the next message: {xml}"
    );
    let queries = ctl.queries.lock().unwrap().clone();
    let anchored = queries.iter().any(|q| {
        q.get("anchor").and_then(|v| v.as_str()) == Some("m2")
            && q.get("anchorOffset").and_then(|v| v.as_i64()) == Some(1)
    });
    assert!(
        anchored,
        "the continuation must pin its page on the last delivered id via anchor/anchorOffset: {queries:?}"
    );
}

/// A non-zero SyncKey that does not match the key the collection last
/// issued is REJECTED with Status 3 + SyncKey 0, and no JMAP work runs.
/// This covers a prime CONTINUATION whose response was LOST: the clipped
/// prime committed its cursor and key atomically, so a retry carrying the
/// PREVIOUS key must NOT resume from the advanced cursor (that would skip the
/// lost page, and those messages are already inside the initial query state,
/// so no later delta recovers them).
#[tokio::test]
async fn test_email_sync_rejects_stale_sync_key_with_status_3() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        hits: StdArc<std::sync::atomic::AtomicUsize>,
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
        _body: String,
    ) -> axum::response::Response {
        ctl.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        axum::response::Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                serde_json::to_vec(&json!({"methodResponses": [], "sessionState": "s"})).unwrap(),
            ))
            .unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let ctl = Ctl {
        base: base.clone(),
        hits: StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl.clone()));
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // The clipped prime committed the cursor AND the key `K1`; the client
    // retries with the PREVIOUS key `K0`.
    state
        .storage
        .set_email_sync_cursor(owner, &scoped, 2, Some("QS0"), Some("m2"))
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, &scoped, "K1", Some("QS0"))
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "K0",
        window: 2,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("a stale key is answered, not errored");

    assert!(
        xml.contains("<Status>3</Status>") && xml.contains("<SyncKey>0</SyncKey>"),
        "a stale SyncKey must force a re-prime (Status 3 + SyncKey 0): {xml}"
    );
    assert_eq!(
        ctl.hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a rejected stale key must not touch the backend"
    );
}

/// When the anchor no longer exists the server answers `anchorNotFound`;
/// the continuation must NOT resume from a numeric `position` — more than
/// the anchor may have been deleted above the stored offset, so a numeric
/// resume can skip an undelivered message (permanently, since it is already
/// inside the initial query state). It restarts the page from the HEAD
/// (position 0, no anchor) and re-delivers the prefix, which the client
/// deduplicates by ServerId.
#[tokio::test]
async fn test_email_initial_sync_anchor_not_found_restarts_from_head() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;

    #[derive(Clone)]
    struct Ctl {
        base: String,
        queries: StdArc<std::sync::Mutex<Vec<Value>>>,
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
        let calls = req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // Stalwart rejects the whole request when the anchor is gone: BOTH
        // the Email/query and the Email/get that back-references it carry
        // the `anchorNotFound` error (RFC 8620 §5.5/§3.7).
        let request_has_gone_anchor = calls.iter().any(|c| {
            c.get(1)
                .and_then(|a| a.get("anchor"))
                .and_then(|v| v.as_str())
                == Some("gone")
        });
        let mut responses = Vec::new();
        for call in calls {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            if name == "Email/query" {
                ctl.queries
                    .lock()
                    .unwrap()
                    .push(call.get(1).cloned().unwrap_or(Value::Null));
            }
            let result = if request_has_gone_anchor {
                json!({"type":"anchorNotFound"})
            } else {
                match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS1","ids":["m3"],"total":5,"position":2})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D1","list":[
                        {"id":"m3","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s3","receivedAt":"2026-01-01T00:00:00Z"}
                    ]}),
                    _ => json!({"accountId":"a"}),
                }
            };
            let method = if request_has_gone_anchor {
                "error".to_string()
            } else {
                name.to_string()
            };
            responses.push(json!([method, result, cid]));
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
        queries: StdArc::new(std::sync::Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl.clone()));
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // The pinned anchor (the last delivered id of the previous window) was
    // deleted from the mailbox meanwhile; the stored offset (2) is the
    // index PAST that window. The continuation SyncKey is committed with it.
    state
        .storage
        .set_email_sync_cursor(owner, &scoped, 2, Some("QS0"), Some("gone"))
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "contkey",
        window: 2,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("continuation sync");

    assert!(
        xml.contains("<Add><ServerId>em-m3</ServerId>"),
        "a vanished anchor must restart from the head and still deliver: {xml}"
    );
    // The anchored attempt is recorded, then the restart: the fallback
    // Email/query must carry `position == 0` (the head) and NO anchor, so it
    // cannot skip an undelivered message the deleted anchor's numeric
    // offset would have jumped over.
    let queries = ctl.queries.lock().unwrap().clone();
    let fallback = queries
        .iter()
        .find(|q| q.get("anchor").is_none())
        .expect("a fallback (anchor-less) Email/query must be issued");
    assert_eq!(
        fallback.get("position").and_then(|v| v.as_u64()),
        Some(0),
        "the fallback must restart from the head (position 0): {queries:?}"
    );
    assert!(
        queries
            .iter()
            .any(|q| q.get("anchor").and_then(|v| v.as_str()) == Some("gone")),
        "the first attempt must still pin the (now-gone) anchor: {queries:?}"
    );
}

/// An anchored continuation page that returns NO items terminates the walk
/// even when `total` has grown (mail arriving mid-sync). Without this the
/// `position + delivered < total` test would spin a fresh empty window
/// forever; the messages that arrived are delivered by the delta from the
/// first window's state instead.
#[tokio::test]
async fn test_email_initial_sync_empty_anchored_page_terminates() {
    use crate::models::AppState;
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
                // The anchor was the oldest match: zero items, but `total`
                // grew to 5 from mail that arrived during pagination.
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS1","ids":[],"total":5,"position":5})
                }
                "Email/get" => json!({"accountId":"a","state":"D1","list":[]}),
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    state
        .storage
        .set_email_sync_cursor(owner, &scoped, 5, Some("QS0"), Some("m5"))
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "contkey",
        window: 2,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("continuation sync");

    assert!(xml.contains("<Status>1</Status>"), "sync succeeds: {xml}");
    assert!(
        !xml.contains("<MoreAvailable/>"),
        "an empty anchored page must terminate the walk, not spin forever: {xml}"
    );
    assert!(
        state
            .storage
            .get_email_sync_cursor(owner, &scoped)
            .await
            .unwrap()
            .is_none(),
        "the drained cursor must be cleared"
    );
}

/// The `remaining` decision (and the stored fallback cursor) must use the
/// RFC 8620 §5.5 response `position`, not a locally accumulated numeric
/// offset. When a message before the anchor is deleted, the anchor's live
/// index drops BELOW the stored offset; a stale-offset subtraction would
/// then report "drained" while items remain and drop them permanently
/// (they are already covered by the first window's query state, so the
/// delta never re-reports them).
#[tokio::test]
async fn test_email_initial_sync_uses_authoritative_query_position() {
    use crate::models::AppState;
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
                // The anchor now sits at index 4 (a message before it was
                // deleted), so the AUTHORITATIVE position is 4 — below the
                // stored offset of 5. Two items delivered from index 4 with
                // total 7 leaves ONE item (index 6) undelivered.
                "Email/query" => {
                    json!({"accountId":"a","queryState":"QS1","ids":["m6","m7"],"total":7,"position":4})
                }
                "Email/get" => json!({"accountId":"a","state":"D1","list":[
                    {"id":"m6","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s6","receivedAt":"2026-01-01T00:00:00Z"},
                    {"id":"m7","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s7","receivedAt":"2026-01-01T00:00:00Z"}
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    let scoped = scoped_collection_id("2", "dev-1");
    // A clipped prime left a cursor at numeric offset 5 pinned on m5,
    // committing the cursor and the continuation SyncKey together.
    state
        .storage
        .set_email_sync_cursor(owner, &scoped, 5, Some("QS0"), Some("m5"))
        .await
        .unwrap();
    state
        .storage
        .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let xml = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "2",
        state_collection_id: &scoped,
        incoming_sync_key: "contkey",
        window: 2,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await
    .expect("continuation sync");

    assert!(
        xml.contains("<MoreAvailable/>"),
        "an undelivered tail must keep the walk open (authoritative position): {xml}"
    );
    // The stored fallback offset must be the authoritative 4 + 2 = 6, not
    // the stale 5 + 2 = 7.
    let (position, _, anchor) = state
        .storage
        .get_email_sync_cursor(owner, &scoped)
        .await
        .unwrap()
        .expect("cursor persists while a tail remains");
    assert_eq!(
        position, 6,
        "the stored fallback offset must be the authoritative position"
    );
    assert_eq!(
        anchor.as_deref(),
        Some("m7"),
        "anchor pins the last delivered"
    );
}

/// A transient `get_folder` failure while resolving a non-system
/// CollectionId must FAIL CLOSED (Status 5), not be conflated with an
/// unmapped collection — answering Status 1 with no cursor/query state
/// would make every later non-zero Sync take the empty-state path and skip
/// the folder's existing mail until a manual re-prime.
#[tokio::test]
async fn test_email_sync_fails_closed_when_folder_read_fails() {
    use crate::models::AppState;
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
        _body: String,
    ) -> axum::response::Response {
        // The folder read fails before any JMAP call; answer generically.
        let resp = json!({"methodResponses": [], "sessionState": "s"});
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
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

    let owner = "u@example.com";
    // A user-created folder CollectionId (not a system id) forces the
    // folder_map read; poison it so the read errors.
    let scoped = scoped_collection_id("f-user-1", "dev-1");
    sqlx::query("DROP TABLE folder_map")
        .execute(state.storage.pool())
        .await
        .unwrap();

    let password = SecretString::from("pw");
    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let result = handle_email_sync(&EmailSyncRequestCtx {
        state: &state,
        username: owner,
        password: &password,
        collection_id: "f-user-1",
        state_collection_id: &scoped,
        incoming_sync_key: "0",
        window: 512,
        options: Some(&options),
        conversation_mode: false,
        get_changes: true,
    })
    .await;

    assert!(
        result.is_err(),
        "a folder-read failure must fail the Sync closed, not answer empty: {result:?}"
    );
}

/// [MS-ASCMD] §2.2.3.177.10 MoveItems per-item status matrix, end to end
/// against a JMAP stub: 3 success, 1 invalid source item (absent or not in
/// SrcFldId), 2 invalid destination (Outbox, unmapped folder), 4 same
/// source and destination, 7 retryable backend failure; plus the root
/// Status 5 for a request carrying no `<Move>` at all.
#[tokio::test]
async fn test_move_items_status_matrix_and_source_membership() {
    use crate::models::AppState;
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

    // One stub answers every JMAP call the move path makes: role lookup
    // (Mailbox/query), membership + source read (Email/get) and the move
    // itself (Email/set). `m-fail` is refused by Email/set so the move
    // reports a retryable failure.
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
                        "inbox" => json!(["mb-inbox"]),
                        "sent" => json!(["mb-sent"]),
                        _ => json!([]),
                    };
                    json!({"accountId": "a", "ids": ids})
                }
                "Email/get" => {
                    let ids = args
                        .get("ids")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let id = ids
                        .first()
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if id == "m-gone" {
                        json!({"accountId": "a", "list": [], "notFound": ["m-gone"]})
                    } else {
                        json!({
                            "accountId": "a",
                            "state": "e1",
                            "list": [{
                                "id": id,
                                "threadId": "t1",
                                "mailboxIds": {"mb-inbox": true},
                                "keywords": {},
                                "size": 1,
                                "receivedAt": "2026-01-01T00:00:00Z",
                            }],
                        })
                    }
                }
                "Email/set" => {
                    let update = args
                        .get("update")
                        .and_then(|v| v.as_object())
                        .cloned()
                        .unwrap_or_default();
                    let mut updated = serde_json::Map::new();
                    let mut not_updated = serde_json::Map::new();
                    for id in update.keys() {
                        if id == "m-fail" {
                            not_updated.insert(id.clone(), json!({"type": "forbiddenToSend"}));
                        } else {
                            updated.insert(id.clone(), Value::Null);
                        }
                    }
                    json!({
                        "accountId": "a",
                        "updated": Value::Object(updated),
                        "notUpdated": Value::Object(not_updated),
                    })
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
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    let owner = "move-items@example.com";
    // A user-created mail folder is addressable as a move destination.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-custom",
                parent_id: "0",
                display_name: "Custom",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-custom",
            },
            "folder-add",
        )
        .await
        .expect("persist folder");

    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<MoveItems xmlns="Move:">
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>2</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>6</DstFldId></Move>
  <Move><SrcMsgId>em-m-gone</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m-fail</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>mb-unmapped</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>mb-custom</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>1</SrcFldId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>calendar</SrcFldId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>1</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><DstFldId>5</DstFldId></Move>
</MoveItems>"#;
    let password = SecretString::from("pw");
    let text = response_text(
        handle_move_items(&state, owner, &password, xml, &Wbxml::new(), false, "move").await,
    )
    .await;

    // The per-item `<Response>` elements are emitted in request order, so
    // the status sequence pins each decision independently.
    let statuses: Vec<String> = text
        .split("<Response>")
        .skip(1)
        .filter_map(|r| extract_first_tag_text(r, b"Status"))
        .collect();
    assert_eq!(
        // `cal-1` moves to collection 1 without naming a source, so it is a
        // same-collection calendar move: status 4, never a fabricated
        // success. An email `Move` with no `SrcFldId` is an invalid request
        // (5) — rejected before any write, because the source membership
        // could not be named.
        // The four `cal-1` rows that follow pin the calendar matrix: the
        // same collection under both spellings (4), a source outside the
        // calendar (1), and a destination outside it (2).
        statuses,
        vec![
            "3", "4", "2", "1", "7", "2", "3", "4", "4", "4", "1", "2", "5"
        ],
        "unexpected MoveItems status matrix: {text}"
    );
    assert!(
        text.contains("<DstMsgId>em-m1</DstMsgId>"),
        "a successful move must echo a DstMsgId: {text}"
    );

    // No <Move> at all: the root Status is 5 (invalid request).
    let empty = response_text(
        handle_move_items(
            &state,
            owner,
            &password,
            r#"<MoveItems xmlns="Move:"></MoveItems>"#,
            &Wbxml::new(),
            false,
            "empty",
        )
        .await,
    )
    .await;
    assert!(
        empty.contains("<Status>5</Status>"),
        "a MoveItems request with no <Move> must answer root Status 5: {empty}"
    );
}

#[test]
fn parse_item_operations_moves_reads_both_request_shapes() {
    let conversation = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <Move><ConversationId>QUJD</ConversationId><airsync:DstFldId>mb-dst</airsync:DstFldId></Move>
        </ItemOperations>"#;
    let moves = parse_item_operations_moves(conversation);
    assert_eq!(moves.len(), 1);
    assert_eq!(moves[0].conversation_id.as_deref(), Some("QUJD"));
    assert_eq!(moves[0].dst_fld_id, "mb-dst");
    assert!(moves[0].src_msg_id.is_none());

    let message = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <Move><airsync:SrcMsgId>em-src</airsync:SrcMsgId>
              <airsync:SrcFldId>2</airsync:SrcFldId>
              <airsync:DstFldId>4</airsync:DstFldId></Move>
            <Move><airsync:SrcMsgId>em-two</airsync:SrcMsgId><airsync:DstFldId>5</airsync:DstFldId></Move>
        </ItemOperations>"#;
    let moves = parse_item_operations_moves(message);
    assert_eq!(moves.len(), 2);
    assert_eq!(moves[0].src_msg_id.as_deref(), Some("em-src"));
    assert_eq!(moves[0].src_fld_id.as_deref(), Some("2"));
    assert_eq!(moves[1].dst_fld_id, "5");
}

#[test]
fn parse_item_operations_empty_folders_reads_delete_subfolders() {
    let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <EmptyFolderContents><airsync:CollectionId>15</airsync:CollectionId></EmptyFolderContents>
            <EmptyFolderContents><airsync:CollectionId>mb-x</airsync:CollectionId>
              <Options><DeleteSubFolders/></Options></EmptyFolderContents>
        </ItemOperations>"#;
    let ops = parse_item_operations_empty_folders(xml);
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0].collection_id, "15");
    assert!(!ops[0].delete_subfolders);
    assert_eq!(ops[1].collection_id, "mb-x");
    assert!(
        ops[1].delete_subfolders,
        "DeleteSubFolders flag must be read"
    );
}

#[test]
fn descendant_mailboxes_are_deepest_first() {
    use crate::jmap::JmapMailbox;
    let mb = |id: &str, parent: Option<&str>| JmapMailbox {
        id: Some(id.to_string()),
        name: None,
        parent_id: parent.map(str::to_string),
        role: None,
        sort_order: None,
        total_emails: None,
        unread_emails: None,
        total_threads: None,
        unread_threads: None,
        is_subscribed: None,
        share_with: None,
    };
    let list = vec![
        mb("root", None),
        mb("a", Some("root")),
        mb("a1", Some("a")),
        mb("b", Some("root")),
    ];
    let ids = descendant_mailboxes_deepest_first(&list, "root");
    assert_eq!(ids.len(), 3, "root itself is not a descendant: {ids:?}");
    assert!(
        ids.iter().position(|i| i == "a1").unwrap() < ids.iter().position(|i| i == "a").unwrap(),
        "a1 must precede its parent a: {ids:?}"
    );
}

/// §11: an ItemOperations request with no recognised operation must answer
/// a WBXML/XML Status 2 instead of an HTTP 400.
#[tokio::test]
async fn item_operations_without_operation_answers_status_2() {
    let state = test_ping_state().await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = r#"<ItemOperations xmlns="ItemOperations:"></ItemOperations>"#;
    let resp = handle_item_operations(&ItemOperationsCtx {
        state: &state,
        username: "u@example.com",
        password: &password,
        xml,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "r1",
        device_id: "dev",
        multipart: false,
    })
    .await;
    let text = response_text(resp).await;
    assert!(text.contains("<Status>2</Status>"), "{text}");
}

/// §11: a conversation-scoped `<Move>` cannot be reversed from the EAS
/// ConversationId GUID, so it must report "action not supported" (156)
/// rather than a false success or an HTTP 400.
#[tokio::test]
async fn item_operations_conversation_move_reports_not_supported() {
    let state = test_ping_state().await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <Move><ConversationId>QUJD</ConversationId><airsync:DstFldId>2</airsync:DstFldId></Move>
        </ItemOperations>"#;
    let resp = handle_item_operations(&ItemOperationsCtx {
        state: &state,
        username: "u@example.com",
        password: &password,
        xml,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "r2",
        device_id: "dev",
        multipart: false,
    })
    .await;
    let text = response_text(resp).await;
    assert!(
        text.contains("<Move><ConversationId>QUJD</ConversationId><Status>156</Status></Move>"),
        "conversation move must be refused with 156 and echo the id: {text}"
    );
}

/// §11: EmptyFolderContents with no backend configured must report a
/// server error (3), never a success that would make the client drop mail
/// it believes is deleted.
#[tokio::test]
async fn item_operations_empty_folder_without_backend_reports_status_3() {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        email_enabled: false,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <EmptyFolderContents><airsync:CollectionId>15</airsync:CollectionId></EmptyFolderContents>
        </ItemOperations>"#;
    let resp = handle_item_operations(&ItemOperationsCtx {
        state: &state,
        username: "u@example.com",
        password: &password,
        xml,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "r3",
        device_id: "dev",
        multipart: false,
    })
    .await;
    let text = response_text(resp).await;
    assert!(
            text.contains("<EmptyFolderContents><Status>3</Status><AirSync:CollectionId>15</AirSync:CollectionId></EmptyFolderContents>"),
            "empty folder without a backend must report Status 3: {text}"
        );
}

/// §11 end to end: EmptyFolderContents drains the JMAP mailbox and echoes
/// Status 1 + the collection id. The stub answers two messages on the
/// first Email/query page, then an empty page once they are destroyed.
#[tokio::test]
async fn item_operations_empty_folder_drains_mailbox_via_jmap() {
    use crate::models::AppState;
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        destroyed: StdArc<AtomicUsize>,
        queried: StdArc<AtomicUsize>,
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
                "Mailbox/query" => json!({"accountId":"a","ids":["mb-in"],"total":1}),
                "Mailbox/get" => {
                    json!({"accountId":"a","state":"m1","list":[{"id":"mb-in","name":"Inbox","role":"inbox"}]})
                }
                "Email/query" => {
                    let n = ctl.queried.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        json!({"accountId":"a","ids":["e1","e2"]})
                    } else {
                        json!({"accountId":"a","ids":[]})
                    }
                }
                "Email/set" => {
                    let ids = call
                        .get(1)
                        .and_then(|a| a.get("destroy"))
                        .and_then(|d| d.as_array())
                        .cloned()
                        .unwrap_or_default();
                    ctl.destroyed.fetch_add(ids.len(), Ordering::SeqCst);
                    let destroyed: Vec<Value> = ids.into_iter().collect();
                    json!({"accountId":"a","destroyed":destroyed})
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
    let destroyed = StdArc::new(AtomicUsize::new(0));
    let queried = StdArc::new(AtomicUsize::new(0));
    let ctl = Ctl {
        base: base.clone(),
        destroyed: destroyed.clone(),
        queried: queried.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <EmptyFolderContents><airsync:CollectionId>2</airsync:CollectionId></EmptyFolderContents>
        </ItemOperations>"#;
    let resp = handle_item_operations(&ItemOperationsCtx {
        state: &state,
        username: "u@example.com",
        password: &password,
        xml,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "r4",
        device_id: "dev",
        multipart: false,
    })
    .await;
    let text = response_text(resp).await;
    assert!(
            text.contains("<EmptyFolderContents><Status>1</Status><AirSync:CollectionId>2</AirSync:CollectionId></EmptyFolderContents>"),
            "empty folder must succeed: {text}"
        );
    assert_eq!(
        destroyed.load(Ordering::SeqCst),
        2,
        "both messages must be destroyed"
    );
    assert!(
        queried.load(Ordering::SeqCst) >= 2,
        "paging must re-query until empty"
    );
}

#[test]
fn parse_find_request_reads_16_1_mailbox_shape() {
    let xml = r#"<Find xmlns="Find:" xmlns:A0="AirSync:"><SearchId>s</SearchId><ExecuteSearch><MailBoxSearchCriterion><Query><A0:Class>Email</A0:Class><FreeText>subject: mobile</FreeText></Query><Options><Range>0-5</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(xml).expect("valid request");
    assert!(!req.is_gal);
    assert_eq!(req.query, "subject: mobile");
    assert_eq!(req.range_end, 5);
    assert_eq!(req.collection_id, None);
}

#[test]
fn parse_find_request_reads_a_folder_scope() {
    let xml = r#"<Find xmlns="Find:" xmlns:A0="AirSync:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>invoice</FreeText><A0:CollectionId>mbx-7</A0:CollectionId></Query><Options><Range>0-9</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(xml).expect("valid request");
    assert_eq!(req.collection_id.as_deref(), Some("mbx-7"));
}

#[test]
fn parse_find_request_detects_gal_criterion() {
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><GALSearchCriterion><Query><FreeText>bob</FreeText></Query><Options><Range>0-19</Range></Options></GALSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(xml).expect("valid request");
    assert!(req.is_gal);
    assert_eq!(req.query, "bob");
    assert_eq!(req.range_end, 19);
}

#[test]
fn parse_find_request_keeps_a_nonzero_range_start_for_pagination() {
    // A continuation request may start above 0; the handler decides legality
    // against the SearchId ([MS-ASCMD] §2.2.3.160), so the parser must NOT
    // reset the start to 0 (that would re-serve page one forever).
    let xml = r#"<Find xmlns="Find:"><SearchId>00000000-0000-0000-0000-000000000000</SearchId><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><Range>10-19</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(xml).expect("valid request");
    assert_eq!(req.range_start, 10);
    assert_eq!(req.range_end, 19);
    assert_eq!(
        req.search_id.as_deref(),
        Some("00000000-0000-0000-0000-000000000000")
    );
}

#[test]
fn find_range_start_gate_requires_a_known_search_id() {
    // New search (start 0) is always allowed; a non-zero start needs a known
    // SearchId, else status 4 (StartWithRangeZero).
    assert!(super::find_range_start_allowed(0, false));
    assert!(super::find_range_start_allowed(0, true));
    assert!(!super::find_range_start_allowed(10, false));
    assert!(super::find_range_start_allowed(10, true));
}

#[test]
fn render_find_range_zero_places_status_4_in_the_response() {
    // §2.2.3.177.2: status 4 is a child of <Response>; the schema requires
    // Store + Status + Total inside <Response> (§6.8). Parse the (namespace-
    // declared) rendered XML and assert the ELEMENT HIERARCHY, so a renderer
    // that put status 4 under <Find> and status 1 under <Response> — which a
    // flat `contains` check would accept — fails here.
    let xml = super::render_find_range_zero("Mailbox");
    let doc = roxmltree::Document::parse(&xml).expect("rendered XML parses");
    let find = doc.root_element();
    assert_eq!(find.tag_name().name(), "Find");
    let child = |name: &str| {
        find.children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(name))
    };
    // Find/Status MUST be 1 (success framing).
    assert_eq!(
        child("Status").and_then(|n: roxmltree::Node| n.text()),
        Some("1"),
        "Find/Status must be 1, xml: {xml}"
    );
    // Exactly one <Response>, and status 4 lives INSIDE it (not under Find).
    assert_eq!(
        find.children()
            .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("Response"))
            .count(),
        1,
        "exactly one <Response>, xml: {xml}"
    );
    let response = child("Response").expect("Response present");
    let rc = |name: &str| {
        response
            .children()
            .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case(name))
    };
    assert_eq!(
        rc("Status").and_then(|n: roxmltree::Node| n.text()),
        Some("4"),
        "Response/Status must be 4, xml: {xml}"
    );
    assert!(rc("Store").is_some(), "Store must be under Response");
    assert!(
        rc("Total").and_then(|n: roxmltree::Node| n.text()) == Some("0"),
        "Total 0 must be under Response"
    );

    // WBXML round-trip (the client speaks WBXML only) preserves status 4.
    let wbxml = Wbxml::new();
    let encoded = wbxml.encode(&xml).expect("range-zero response must encode");
    let decoded = wbxml
        .decode(&encoded)
        .expect("range-zero response must decode");
    assert!(decoded.contains("<Status>4</Status>"), "decoded: {decoded}");
}

#[test]
fn find_response_range_saturates_on_hostile_start() {
    // A known SearchId permits a non-zero start; `usize::MAX` with one shown row
    // must not overflow-check-panic in the echoed <Range>.
    assert_eq!(
        super::find_response_range(usize::MAX, 1),
        Some((usize::MAX, usize::MAX))
    );
    assert_eq!(super::find_response_range(5, 3), Some((5, 7)));
    assert_eq!(super::find_response_range(0, 0), None);
}

/// A stub JMAP backend for Find handler tests: an `Email/query` result set,
/// `Email/get` rows for the requested ids (back-reference aware), and empty
/// mailbox tables. `query_calls` counts `Email/query` invocations so a
/// continuation can be proven NOT to re-query.
async fn spawn_find_stub(
    initial_ids: Vec<String>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc as StdArc, Mutex};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        ids: StdArc<Mutex<Vec<String>>>,
        query_calls: StdArc<AtomicUsize>,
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
        use std::sync::atomic::Ordering;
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
                "Email/query" => {
                    ctl.query_calls.fetch_add(1, Ordering::SeqCst);
                    let ids = ctl.ids.lock().map(|v| v.clone()).unwrap_or_default();
                    last_query_ids = ids.clone();
                    json!({"accountId": "a", "ids": ids, "total": ids.len(), "queryState": "s"})
                }
                "Email/get" => {
                    let requested: Vec<String> = args
                        .get("ids")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_else(|| last_query_ids.clone());
                    let list: Vec<Value> = requested
                        .iter()
                        .map(|id| {
                            json!({
                                "id": id,
                                "blobId": format!("blob-{id}"),
                                "threadId": "t",
                                "mailboxIds": {"mbx": true},
                                "keywords": {},
                                "subject": format!("subject-{id}"),
                                "from": [{"name": "S", "email": "s@example.com"}],
                                "receivedAt": "2026-11-10T12:00:00Z",
                                "preview": "p",
                                "hasAttachment": false
                            })
                        })
                        .collect();
                    json!({"accountId": "a", "state": "S", "list": list})
                }
                "Mailbox/query" => {
                    json!({"accountId": "a", "ids": [], "total": 0, "queryState": "s"})
                }
                "Mailbox/get" => json!({"accountId": "a", "state": "s", "list": []}),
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
        ids: StdArc::new(Mutex::new(initial_ids)),
        query_calls: StdArc::new(AtomicUsize::new(0)),
    };
    let query_calls = ctl.query_calls.clone();
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, query_calls)
}

/// An AppState wired to the stub at `base`.
async fn find_state(base: &str) -> Arc<AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)))
}

async fn find_body_text(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

fn find_mailbox_xml(search_id: Option<&str>, range: &str) -> String {
    let sid = search_id
        .map(|s| format!("<SearchId>{s}</SearchId>"))
        .unwrap_or_default();
    format!(
        r#"<Find xmlns="Find:">{sid}<ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><Range>{range}</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#
    )
}

#[tokio::test]
async fn find_continuation_serves_a_stable_snapshot_without_requerying() {
    use std::sync::atomic::Ordering;
    let (base, query_calls) = spawn_find_stub(vec!["a".into(), "b".into(), "c".into()]).await;
    let state = find_state(&base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();

    // New search (Range 0-0): page 1 is "a", total 3; the snapshot records a,b,c.
    let xml = find_mailbox_xml(Some("S"), "0-0");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r1").await)
            .await;
    assert!(
        body.contains("em-a"),
        "page 1 must be the first result: {body}"
    );
    assert!(
        !body.contains("em-b"),
        "page 1 must not leak page 2: {body}"
    );
    assert!(body.contains("<Total>3</Total>"), "total must be 3: {body}");

    // Continuation Range 1-1 must serve "b" from the snapshot, keep total 3, and
    // NOT re-run Email/query (a re-query on changed data is exactly the
    // skip/repeat bug the snapshot prevents).
    query_calls.store(0, Ordering::SeqCst);
    let xml = find_mailbox_xml(Some("S"), "1-1");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r2").await)
            .await;
    assert!(
        body.contains("em-b"),
        "continuation must serve the snapshot row b: {body}"
    );
    assert!(
        body.contains("<Total>3</Total>"),
        "total must stay pinned at 3: {body}"
    );
    assert_eq!(
        query_calls.load(Ordering::SeqCst),
        0,
        "a continuation must NOT re-run Email/query (it serves the snapshot)"
    );

    // The LAST page must be the remaining row and must not repeat a row an
    // earlier page already served: a window that silently re-serves page 1
    // would still contain "em-b" and pass the assertions above.
    let xml = find_mailbox_xml(Some("S"), "2-2");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r3").await)
            .await;
    assert!(
        body.contains("em-c"),
        "page 3 must serve the last snapshot row: {body}"
    );
    assert!(
        !body.contains("em-a") && !body.contains("em-b"),
        "page 3 must not repeat an id an earlier page served: {body}"
    );
    assert!(
        body.contains("<Total>3</Total>"),
        "total must stay pinned at 3: {body}"
    );
}

#[tokio::test]
async fn find_rejects_nonzero_start_for_unknown_search_id_without_touching_the_backend() {
    use std::sync::atomic::Ordering;
    let (base, query_calls) = spawn_find_stub(vec!["a".into()]).await;
    let state = find_state(&base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();

    // Unknown SearchId + nonzero Range start → status 4, and NO Email/query.
    let xml = find_mailbox_xml(Some("NEVER"), "5-9");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r1").await)
            .await;
    assert!(
        body.contains("<Status>4</Status>"),
        "must be status 4: {body}"
    );
    // Precisely: no JMAP METHOD call is issued. The session fetch (a GET) may
    // happen and is expected; `query_calls` counts `Email/query` only, so it
    // cannot be read as "no backend traffic at all".
    assert_eq!(
        query_calls.load(Ordering::SeqCst),
        0,
        "status 4 must not issue Email/query"
    );

    // Control: Range 0-0 with the same SearchId reaches the backend (proves the
    // gate above is what short-circuited, not a broken stub).
    let xml = find_mailbox_xml(Some("NEVER"), "0-0");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r2").await)
            .await;
    assert!(
        body.contains("em-a"),
        "control must reach the backend: {body}"
    );
    assert!(
        query_calls.load(Ordering::SeqCst) >= 1,
        "control must run Email/query"
    );
}

#[test]
fn parse_find_request_rejects_both_criteria() {
    // §6.7 makes the criterion an xs:choice of exactly one; both is ambiguous.
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query></MailBoxSearchCriterion><GALSearchCriterion><Query><FreeText>y</FreeText></Query></GALSearchCriterion></ExecuteSearch></Find>"#;
    assert_eq!(
        super::parse_find_request(xml),
        Err(super::FindParseError::Invalid)
    );
}

#[test]
fn parse_find_request_bounds_the_window_span() {
    // A single response never spans more than MAX_FIND_WINDOW rows even when the
    // requested Range is wider; a continuation may still start beyond it. The
    // endpoints stay within the spec's 0 <= m <= n <= 999.
    let xml = r#"<Find xmlns="Find:"><SearchId>s</SearchId><ExecuteSearch><MailBoxSearchCriterion><Options><Range>100-999</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(xml).expect("valid");
    assert_eq!(req.range_start, 100);
    assert_eq!(req.range_end, 100 + super::MAX_FIND_WINDOW - 1);
}

#[test]
fn parse_find_request_rejects_a_missing_criterion() {
    // No criterion is a protocol error, never an implicit whole-mailbox dump.
    let xml = r#"<Find xmlns="Find:"><SearchId>s</SearchId><ExecuteSearch></ExecuteSearch></Find>"#;
    assert_eq!(
        super::parse_find_request(xml),
        Err(super::FindParseError::Invalid)
    );
}

#[test]
fn parse_find_request_clamps_a_valid_wide_range() {
    // 0-999 is the widest legal window; the response span is still capped.
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Options><Range>0-999</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(xml).expect("valid request");
    assert_eq!(req.range_end, super::MAX_FIND_WINDOW - 1);
}

#[test]
fn parse_find_request_rejects_a_range_above_the_spec_limit() {
    // [MS-ASCMD] §2.2.3.143.1: 0 <= m <= n <= 999. A larger endpoint is a
    // protocol error, not a silently clamped range.
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Options><Range>0-100000</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    assert_eq!(
        super::parse_find_request(xml),
        Err(super::FindParseError::Invalid)
    );
}

#[test]
fn parse_find_request_rejects_a_present_but_invalid_range() {
    // A PRESENT `9-3` (n < m) is a protocol error; it must NOT fall back to the
    // default range (which would run a new search and overwrite the snapshot).
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Options><Range>9-3</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    assert_eq!(
        super::parse_find_request(xml),
        Err(super::FindParseError::Invalid)
    );
}

#[test]
fn parse_find_request_defaults_only_when_range_is_absent() {
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(xml).expect("valid");
    assert_eq!(req.range_start, 0);
    assert_eq!(req.range_end, super::MAX_FIND_WINDOW - 1);
}

#[test]
fn jmap_find_filter_maps_kql_property_prefixes() {
    assert_eq!(
        super::jmap_find_filter("subject: hi", None),
        Some(serde_json::json!({"subject": "hi"}))
    );
    assert_eq!(
        super::jmap_find_filter("FROM: alice@example.com", None),
        Some(serde_json::json!({"from": "alice@example.com"}))
    );
    assert_eq!(
        super::jmap_find_filter("plain words", None),
        Some(serde_json::json!({"text": "plain words"}))
    );
    assert_eq!(super::jmap_find_filter("   ", None), None);
    // An incomplete restriction is a protocol error (status 2), not "no
    // restriction"; the test helper flattens the error to `None`.
    assert_eq!(super::jmap_find_filter("subject:", None), None);
    assert_eq!(super::build_find_filter("subject:", &[]), Err(()));
}

#[test]
fn jmap_find_filter_scopes_to_a_collection() {
    assert_eq!(
        super::jmap_find_filter("invoice", Some("mbx-7")),
        Some(serde_json::json!({"text": "invoice", "inMailbox": "mbx-7"}))
    );
    // A folder scope with no text still produces a valid inMailbox filter.
    assert_eq!(
        super::jmap_find_filter("", Some("mbx-7")),
        Some(serde_json::json!({"inMailbox": "mbx-7"}))
    );
}

#[test]
fn render_find_response_is_16_1_and_wbxml_encodable() {
    let results = r#"<Result><airsync:Class>Email</airsync:Class><airsync:ServerId>id1</airsync:ServerId><airsync:CollectionId>2</airsync:CollectionId><Properties><email:Subject>Hi</email:Subject><HasAttachments>0</HasAttachments></Properties></Result>"#;
    let xml = super::render_find_response("Mailbox", "1", results, Some((0, 0)), Some(1));
    assert!(xml.contains("<itemoperations:Store>Mailbox</itemoperations:Store>"));
    assert!(xml.contains("<Range>0-0</Range>"));
    assert!(xml.contains("<Total>1</Total>"));

    // Every element in the response must resolve to a WBXML token, so the
    // client (which speaks WBXML only) can decode it.
    let wbxml = Wbxml::new();
    let encoded = wbxml
        .encode(&xml)
        .expect("Find response must encode as WBXML");
    let decoded = wbxml.decode(&encoded).expect("Find response must decode");
    assert!(decoded.contains("<Status>1</Status>"), "decoded: {decoded}");
    assert!(decoded.contains("id1"), "decoded: {decoded}");
}

#[test]
fn eas_command_inventory_is_complete() {
    // The commands the gateway advertises in the OPTIONS response must each have
    // a grammar entry, otherwise `validate_payload` rejects the request as
    // "Unsupported command" before any handler runs.
    for command in [
        "Sync",
        "FolderSync",
        "Provision",
        "MeetingResponse",
        "MoveItems",
        "Settings",
        "Ping",
        "ItemOperations",
        "Search",
        "ResolveRecipients",
        "GetItemEstimate",
        "ValidateCert",
        "SendMail",
        "SmartReply",
        "SmartForward",
        "FolderCreate",
        "FolderDelete",
        "FolderUpdate",
        "GetHierarchy",
        "GetAttachment",
        "Find",
    ] {
        assert!(
            super::command_grammar(command).is_some(),
            "{command} must have a command grammar"
        );
    }
}

#[test]
fn render_find_status_is_a_bare_status_document() {
    // Find's `<Response>` is optional, but its `Total` child is required
    // (§6.8), so an error must omit the whole `<Response>` block.
    let xml = super::render_find_status("6");
    assert!(xml.contains("<Find xmlns=\"Find:\"><Status>6</Status></Find>"));
    assert!(
        !xml.contains("<Response>"),
        "error must not emit a Total-less Response: {xml}"
    );
}

#[test]
fn truncate_chars_respects_char_boundaries() {
    assert_eq!(super::truncate_chars("abcde", 5), "abcde");
    assert_eq!(super::truncate_chars("abcdef", 5), "abcde");
    // "aé" is 3 bytes; byte 2 is inside 'é', so truncating at 2 keeps "a".
    assert_eq!(super::truncate_chars("aé", 2), "a");
    assert_eq!(super::truncate_chars("aé", 3), "aé");
    assert_eq!(super::truncate_chars("", 10), "");
}

// ---------------------------------------------------------------------------
// Find snapshot hardening (PR #2124 round-3): store scoping, missing-row
// invalidation, fail-closed snapshot build, one-query page+snapshot, ordering.
// ---------------------------------------------------------------------------

struct FindStub2 {
    base: String,
    fail_query: std::sync::Arc<std::sync::atomic::AtomicBool>,
    fail_get: std::sync::Arc<std::sync::atomic::AtomicBool>,
    existing: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    mailboxes: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

/// A Find stub whose `Email/query` can be made to FAIL and whose `Email/get`
/// returns only ids that still exist, so a row deleted between pages is
/// observable.
async fn spawn_find_stub2(initial: Vec<String>) -> FindStub2 {
    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc as StdArc, Mutex};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        existing: StdArc<Mutex<Vec<String>>>,
        fail_query: StdArc<AtomicBool>,
        fail_get: StdArc<AtomicBool>,
        mailboxes: StdArc<Mutex<Vec<String>>>,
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
        use std::sync::atomic::Ordering;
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
            let response = match name {
                "Email/query" => {
                    if ctl.fail_query.load(Ordering::SeqCst) {
                        json!(["error", {"type": "serverFail"}, cid])
                    } else {
                        let ids = ctl.existing.lock().map(|v| v.clone()).unwrap_or_default();
                        json!([
                            name,
                            {"accountId": "a", "ids": ids, "total": ids.len(), "queryState": "s"},
                            cid
                        ])
                    }
                }
                "Email/get" if ctl.fail_get.load(Ordering::SeqCst) => {
                    json!(["error", {"type": "serverFail"}, cid])
                }
                "Email/get" => {
                    let requested: Vec<String> = args
                        .get("ids")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let existing = ctl.existing.lock().map(|v| v.clone()).unwrap_or_default();
                    let list: Vec<Value> = requested
                        .iter()
                        .filter(|id| existing.contains(id))
                        .map(|id| {
                            json!({
                                "id": id,
                                "blobId": format!("blob-{id}"),
                                "threadId": "t",
                                "mailboxIds": {"mbx": true},
                                "keywords": {},
                                "subject": format!("subject-{id}"),
                                "from": [{"name": "S", "email": "s@example.com"}],
                                "receivedAt": "2026-11-10T12:00:00Z",
                                "preview": "p",
                                "hasAttachment": false
                            })
                        })
                        .collect();
                    json!([name, {"accountId": "a", "state": "S", "list": list}, cid])
                }
                "Mailbox/query" => {
                    let ids = ctl.mailboxes.lock().map(|v| v.clone()).unwrap_or_default();
                    json!([name, {"accountId": "a", "ids": ids, "total": ids.len(), "queryState": "s"}, cid])
                }
                "Mailbox/get" => {
                    let ids = ctl.mailboxes.lock().map(|v| v.clone()).unwrap_or_default();
                    let list: Vec<Value> = ids
                        .iter()
                        .map(|id| json!({"id": id, "name": id, "parentId": null, "role": null, "totalEmails": 0, "unreadEmails": 0}))
                        .collect();
                    json!([name, {"accountId": "a", "state": "s", "list": list}, cid])
                }
                _ => json!([name, {"accountId": "a"}, cid]),
            };
            responses.push(response);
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
    let existing = StdArc::new(Mutex::new(initial));
    let fail_query = StdArc::new(AtomicBool::new(false));
    let fail_get = StdArc::new(AtomicBool::new(false));
    let mailboxes = StdArc::new(Mutex::new(Vec::new()));
    let ctl = Ctl {
        base: base.clone(),
        existing: existing.clone(),
        fail_query: fail_query.clone(),
        fail_get: fail_get.clone(),
        mailboxes: mailboxes.clone(),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    FindStub2 {
        base,
        fail_query,
        fail_get,
        existing,
        mailboxes,
    }
}

fn find_snapshot(
    is_gal: bool,
    ticket: u64,
    ids: Vec<String>,
    rows: Vec<String>,
) -> super::FindSnapshot {
    super::FindSnapshot {
        is_gal,
        generation_ticket: ticket,
        total: (ids.len() + rows.len()) as u64,
        ids,
        rows,
        scope_ids: Vec::new(),
    }
}

#[test]
fn find_snapshot_publish_is_generation_ordered() {
    // A request that STARTED earlier (lower ticket) must never overwrite a
    // result that started later (higher ticket), regardless of completion order.
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let state = find_state("http://127.0.0.1:1").await;
        let key = super::find_search_key("u", "S");
        super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, 5, vec!["new".into()], vec![]),
        );
        super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, 3, vec!["old".into()], vec![]),
        );
        assert_eq!(
            state.find_searches.get(&key).expect("snapshot").ids,
            vec!["new".to_string()],
            "an earlier-started publish must not overwrite a newer snapshot"
        );
        super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, 9, vec!["newer".into()], vec![]),
        );
        assert_eq!(
            state.find_searches.get(&key).expect("snapshot").ids,
            vec!["newer".to_string()],
            "a newer publish must win"
        );
    });
}

#[test]
fn find_publish_floor_blocks_an_older_publish_after_invalidation() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let state = find_state("http://127.0.0.1:1").await;
        let key = super::find_search_key("u", "S");
        assert!(super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, 5, vec!["new".into()], vec![]),
        ));
        // A later request invalidates the stored snapshot (a row vanished).
        assert!(super::invalidate_find_snapshot_if_ticket(&state, &key, 5));
        assert!(state.find_searches.get(&key).is_none());
        // An earlier-started publish must STILL be refused: the high-water mark
        // outlives the invalidated entry, so it cannot resurrect a stale search.
        assert!(!super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, 3, vec!["old".into()], vec![]),
        ));
        assert!(
            state.find_searches.get(&key).is_none(),
            "an older publish must not resurrect the invalidated snapshot"
        );
        // A genuinely newer publish is still accepted.
        assert!(super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, 9, vec!["newer".into()], vec![]),
        ));
        assert_eq!(
            state.find_searches.get(&key).expect("snapshot").ids,
            vec!["newer".to_string()]
        );
    });
}

#[test]
fn invalidate_find_snapshot_only_drops_the_matching_generation() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let state = find_state("http://127.0.0.1:1").await;
        let key = super::find_search_key("u", "S");
        super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, 5, vec!["keep".into()], vec![]),
        );
        // A continuation of an OLDER snapshot (ticket 3) that fails must not drop
        // the newer stored snapshot (ticket 5).
        assert!(!super::invalidate_find_snapshot_if_ticket(&state, &key, 3));
        assert_eq!(
            state.find_searches.get(&key).expect("snapshot").ids,
            vec!["keep".to_string()],
            "a mismatched invalidate must not drop a newer snapshot"
        );
        // The matching ticket does drop it.
        assert!(super::invalidate_find_snapshot_if_ticket(&state, &key, 5));
        assert!(state.find_searches.get(&key).is_none());
    });
}

#[test]
fn find_gal_window_defaults_to_100_without_range() {
    // A GAL search with no `<Range>` returns the GAL default of 100, not the
    // Mailbox default of 512 ([MS-ASCMD] §2.2.1.2).
    let no_range = r#"<Find xmlns="Find:"><ExecuteSearch><GalSearchCriterion><Query>ann</Query></GalSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(no_range).expect("valid");
    assert!(req.is_gal);
    assert!(!req.range_present);
    assert_eq!(super::find_gal_window(&req), 100);

    let with_range = r#"<Find xmlns="Find:"><ExecuteSearch><GalSearchCriterion><Query>ann</Query><Options><Range>0-9</Range></Options></GalSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(with_range).expect("valid");
    assert!(req.range_present);
    assert_eq!(super::find_gal_window(&req), 10);
}

#[test]
fn first_active_mailbox_in_scope_ignores_folders_outside_the_scope() {
    let email = crate::jmap::JmapEmail {
        id: Some("m".into()),
        mailbox_ids: Some(std::collections::HashMap::from([
            ("aaa".to_string(), true),  // sorts first but OUTSIDE the scope
            ("zzz".to_string(), true),  // in scope
            ("mmm".to_string(), false), // in scope but inactive
        ])),
        ..Default::default()
    };
    let scope: std::collections::HashSet<String> =
        ["zzz".to_string(), "mmm".to_string()].into_iter().collect();
    assert_eq!(
        super::first_active_mailbox_in_scope(&email, &scope),
        Some("zzz".to_string()),
        "must pick the in-scope active mailbox, not the globally-first folder"
    );
    let only_inactive: std::collections::HashSet<String> =
        ["mmm".to_string()].into_iter().collect();
    assert_eq!(
        super::first_active_mailbox_in_scope(&email, &only_inactive),
        None
    );
}

#[test]
fn render_find_mailbox_row_prefers_an_in_scope_collection() {
    let email = crate::jmap::JmapEmail {
        id: Some("m".into()),
        mailbox_ids: Some(std::collections::HashMap::from([
            ("aaa".to_string(), true), // outside the scope, sorts first
            ("zzz".to_string(), true), // in scope
        ])),
        ..Default::default()
    };
    let req = super::parse_find_request(
        r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><CollectionId>root</CollectionId><Options><DeepTraversal/></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#,
    )
    .expect("valid");
    let scope: std::collections::HashSet<String> = ["root".to_string(), "zzz".to_string()]
        .into_iter()
        .collect();
    let row = super::render_find_mailbox_row(&email, &req, None, Some(&scope)).expect("row");
    assert!(
        row.contains("<airsync:CollectionId>zzz</airsync:CollectionId>"),
        "must report the in-scope folder, got: {row}"
    );
    assert!(
        !row.contains(">aaa<"),
        "must not report an out-of-scope folder, got: {row}"
    );
    // Without a scope (defensive) the row falls back to the scoped ROOT, never
    // an unrelated folder that merely sorts first.
    let row = super::render_find_mailbox_row(&email, &req, None, None).expect("row");
    assert!(
        row.contains("<airsync:CollectionId>root</airsync:CollectionId>"),
        "a missing scope must fall back to the scoped root, got: {row}"
    );
    assert!(
        !row.contains(">aaa<"),
        "must never report an out-of-scope folder, got: {row}"
    );
}

/// A JMAP stub whose `Email/query` returns a DIFFERENT `queryState` on each
/// page, so a multi-page snapshot build can detect the result set changing.
async fn spawn_query_state_stub() -> String {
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

    async fn api(axum::Extension(_ctl): axum::Extension<Ctl>, body: String) -> axum::Json<Value> {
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
            let result = if name == "Email/query" {
                let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                let (ids, state) = if position == 0 {
                    (vec!["a", "b"], "s0")
                } else {
                    (vec!["c", "d"], "s1")
                };
                json!({"accountId": "a", "ids": ids, "total": 4, "queryState": state})
            } else {
                json!({"accountId": "a"})
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({"methodResponses": responses, "sessionState": "s"}))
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
    base
}

#[tokio::test]
async fn fetch_find_ids_rejects_a_query_that_changes_between_pages() {
    let base = spawn_query_state_stub().await;
    let state = find_state(&base).await;
    let client = state.jmap_client.clone().expect("jmap client");
    let pw = SecretString::from("pw");
    // cap > the first page size forces a second page whose `queryState` differs.
    let result = super::fetch_find_ids(&client, "a", None, "u", &pw, 10).await;
    assert!(
        result.is_err(),
        "a queryState change between pages must fail closed, not commit a partial snapshot"
    );
}

#[tokio::test]
async fn find_first_page_fetch_failure_publishes_no_snapshot() {
    // A first-page Email/get failure must answer 111 and publish NOTHING, so the
    // client never later continues a snapshot whose first page it never received.
    let stub = spawn_find_stub2(vec!["a".into(), "b".into()]).await;
    *stub.mailboxes.lock().unwrap() = vec!["mbx".into()];
    stub.fail_get
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let state = find_state(&stub.base).await;
    let key = super::find_search_key("u", "S");
    let body = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><CollectionId>mbx</CollectionId></MailBoxSearchCriterion><SearchId>S</SearchId></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(body).expect("valid");
    let resp = super::handle_find_mailbox(
        &state,
        "u",
        &SecretString::from("pw"),
        &req,
        None,
        Some(key.clone()),
        super::FIND_SEARCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        &Wbxml::new(),
        false,
        "req-find",
    )
    .await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("111"),
        "a first-page fetch failure must answer status 111, got: {text}"
    );
    assert!(
        state.find_searches.get(&key).is_none(),
        "a failed first page must not publish a continuation snapshot"
    );
}

#[tokio::test]
async fn find_unknown_folder_replaces_the_stale_snapshot_with_empty() {
    // A scoped search whose folder no longer resolves must REPLACE any stale
    // snapshot for the SearchId with an empty one, so a later non-zero Range
    // cannot continue the deleted folder's old rows.
    let stub = spawn_find_stub2(vec!["a".into(), "b".into()]).await;
    *stub.mailboxes.lock().unwrap() = vec!["mbx".into()];
    let state = find_state(&stub.base).await;
    let key = super::find_search_key("u", "S");
    let scoped = |cid: &str| {
        format!(
            r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><CollectionId>{cid}</CollectionId></MailBoxSearchCriterion><SearchId>S</SearchId></ExecuteSearch></Find>"#
        )
    };
    // 1) A live folder primes a NON-empty snapshot.
    let req = super::parse_find_request(&scoped("mbx")).expect("valid");
    let _ = super::handle_find_mailbox(
        &state,
        "u",
        &SecretString::from("pw"),
        &req,
        None,
        Some(key.clone()),
        super::FIND_SEARCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        &Wbxml::new(),
        false,
        "req-find",
    )
    .await;
    assert_eq!(
        state.find_searches.get(&key).expect("snapshot").ids,
        vec!["a".to_string(), "b".to_string()]
    );
    // 2) The folder is gone: an unknown CollectionId replaces the stale
    //    snapshot with an EMPTY one.
    *stub.mailboxes.lock().unwrap() = Vec::new();
    let req = super::parse_find_request(&scoped("ghost")).expect("valid");
    let _ = super::handle_find_mailbox(
        &state,
        "u",
        &SecretString::from("pw"),
        &req,
        None,
        Some(key.clone()),
        super::FIND_SEARCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        &Wbxml::new(),
        false,
        "req-find",
    )
    .await;
    let snap = state.find_searches.get(&key).expect("snapshot");
    assert!(snap.ids.is_empty(), "the stale rows must be dropped");
    assert_eq!(snap.total, 0);
}

#[tokio::test]
async fn find_mailbox_continuation_rejects_a_gal_store_snapshot() {
    // A GAL snapshot makes the SearchId "known", but a Mailbox request must not
    // be admitted as its continuation: it is `StartWithRangeZero` (status 4).
    let state = find_state("http://127.0.0.1:1").await;
    let key = super::find_search_key("u", "S");
    state.find_searches.insert(
        key,
        find_snapshot(true, 1, vec![], vec!["<Result/>".into()]),
    );
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = find_mailbox_xml(Some("S"), "1-1");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r").await)
            .await;
    assert!(
        body.contains("<Status>4</Status>"),
        "a Mailbox continuation over a GAL snapshot must be status 4: {body}"
    );
}

#[tokio::test]
async fn find_continuation_missing_row_restarts_instead_of_compacting() {
    let stub = spawn_find_stub2(vec!["a".into(), "b".into(), "c".into()]).await;
    let state = find_state(&stub.base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();

    let xml = find_mailbox_xml(Some("S"), "0-0");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r1").await)
            .await;
    assert!(body.contains("em-a"), "page 1 is a: {body}");
    assert!(body.contains("<Total>3</Total>"), "total is 3: {body}");

    // "b" is deleted between pages.
    stub.existing.lock().unwrap().retain(|id| id != "b");

    let xml = find_mailbox_xml(Some("S"), "1-1");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r2").await)
            .await;
    assert!(
        body.contains("<Status>4</Status>"),
        "a vanished snapshot row must restart the search (status 4), not compact: {body}"
    );
    assert!(
        state
            .find_searches
            .get(&super::find_search_key("u", "S"))
            .is_none(),
        "the stale snapshot must be invalidated"
    );
}

#[tokio::test]
async fn find_first_page_and_continuation_share_one_snapshot() {
    let stub = spawn_find_stub2(vec!["a".into(), "b".into(), "c".into()]).await;
    let state = find_state(&stub.base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();

    let xml = find_mailbox_xml(Some("S"), "0-0");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r1").await)
            .await;
    assert!(body.contains("em-a"), "page 1 is a: {body}");
    assert!(body.contains("<Total>3</Total>"), "total is 3: {body}");

    // Three NEW messages are prepended between pages; a fresh query at position
    // 1 would return "y", but the continuation must serve the SAME snapshot
    // ("b"). (The snapshot ids a/b/c still exist, so this is not a F12 miss.)
    {
        let mut guard = stub.existing.lock().unwrap();
        let mut new = vec!["x".to_string(), "y".to_string(), "z".to_string()];
        new.extend(guard.iter().cloned());
        *guard = new;
    }
    let xml = find_mailbox_xml(Some("S"), "1-1");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r2").await)
            .await;
    assert!(
        body.contains("em-b"),
        "continuation must serve the pinned snapshot row b: {body}"
    );
    assert!(
        !body.contains("em-y"),
        "must not serve a fresh query row: {body}"
    );
    assert!(
        body.contains("<Total>3</Total>"),
        "total stays pinned: {body}"
    );
}

#[tokio::test]
async fn find_new_search_fails_closed_when_the_snapshot_query_fails() {
    let stub = spawn_find_stub2(vec!["a".into()]).await;
    stub.fail_query
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let state = find_state(&stub.base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();

    let xml = find_mailbox_xml(Some("S"), "0-0");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r").await)
            .await;
    assert!(
        body.contains("<Status>111</Status>"),
        "a failed snapshot query must be a retryable error, not a pageable success: {body}"
    );
    assert!(
        state
            .find_searches
            .get(&super::find_search_key("u", "S"))
            .is_none(),
        "no snapshot may be committed when the query failed"
    );
}

#[test]
fn format_eas_address_bounds_each_field_before_formatting() {
    let addr = crate::jmap::JmapEmailAddress {
        name: Some("n".repeat(1_000_000)),
        email: Some("e".repeat(1_000_000)),
    };
    let s = super::format_eas_address(&addr);
    assert!(
        s.len() <= 2 * super::FIND_ADDRESS_MAX + 8,
        "the formatted address must be bounded by the field caps, got {}",
        s.len()
    );
}

#[test]
fn find_snapshot_retained_bytes_counts_ids_and_rows() {
    let snap = find_snapshot(false, 0, vec!["a".repeat(1000)], vec!["r".repeat(2000)]);
    assert!(
        snap.retained_bytes() >= 3000,
        "retained bytes must count ids and rows: {}",
        snap.retained_bytes()
    );
}

#[tokio::test]
async fn find_scoped_search_resolves_a_live_raw_mailbox_id() {
    // Unscoped Find advertises a roleless folder's RAW JMAP mailbox id as the
    // CollectionId; a scoped search echoing it must resolve it against the live
    // mailboxes (not return an empty window).
    let stub = spawn_find_stub2(vec!["a".into()]).await;
    *stub.mailboxes.lock().unwrap() = vec!["projects".into()];
    let state = find_state(&stub.base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><CollectionId>projects</CollectionId><Options><Range>0-0</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let body =
        find_body_text(super::handle_find(&state, "u", &password, xml, &wbxml, false, "r").await)
            .await;
    assert!(
        body.contains("em-a"),
        "a live raw mailbox id must resolve to a real scope: {body}"
    );
}

#[tokio::test]
async fn find_scoped_search_rejects_an_unknown_collection() {
    // With no matching live mailbox, an unknown CollectionId is an empty window.
    let stub = spawn_find_stub2(vec!["a".into()]).await;
    let state = find_state(&stub.base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><CollectionId>nope</CollectionId><Options><Range>0-0</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let body =
        find_body_text(super::handle_find(&state, "u", &password, xml, &wbxml, false, "r").await)
            .await;
    assert!(
        body.contains("<Total>0</Total>"),
        "an unknown collection is an empty window: {body}"
    );
    assert!(
        !body.contains("em-a"),
        "no rows for an unknown collection: {body}"
    );
}

#[test]
fn kql_boolean_operators_translate_to_jmap_filters() {
    assert_eq!(
        super::jmap_find_filter("subject:alpha OR from:alice@example.com", None),
        Some(
            serde_json::json!({"operator":"OR","conditions":[{"subject":"alpha"},{"from":"alice@example.com"}]})
        )
    );
    assert_eq!(
        super::jmap_find_filter("subject:alpha AND body:beta", None),
        Some(
            serde_json::json!({"operator":"AND","conditions":[{"subject":"alpha"},{"body":"beta"}]})
        )
    );
    assert_eq!(
        super::jmap_find_filter("NOT spam", None),
        Some(serde_json::json!({"operator":"NOT","conditions":[{"text":"spam"}]}))
    );
    // Mixed boolean without parentheses is untranslatable -> rejected (status 2).
    assert_eq!(super::build_find_filter("a OR b AND c", &[]), Err(()));
    // An operator inside quotes is literal text, not an operator.
    assert_eq!(
        super::jmap_find_filter("subject:\"a OR b\"", None),
        Some(serde_json::json!({"subject":"a OR b"}))
    );
}

#[test]
fn kql_not_inside_and_or_is_translated() {
    // A `NOT` operand of AND/OR must be translated as a NOT condition, not
    // searched for as the literal text "NOT from:bob".
    assert_eq!(
        super::jmap_find_filter("subject:alpha AND NOT from:bob", None),
        Some(serde_json::json!({
            "operator":"AND",
            "conditions":[
                {"subject":"alpha"},
                {"operator":"NOT","conditions":[{"from":"bob"}]}
            ]
        }))
    );
    assert_eq!(
        super::jmap_find_filter("subject:alpha OR NOT from:bob", None),
        Some(serde_json::json!({
            "operator":"OR",
            "conditions":[
                {"subject":"alpha"},
                {"operator":"NOT","conditions":[{"from":"bob"}]}
            ]
        }))
    );
}

#[test]
fn kql_incomplete_restriction_and_bare_operator_are_rejected() {
    // A property restriction with no value must be a protocol error, never a
    // silent "no restriction" (which would broaden the search).
    assert_eq!(super::build_find_filter("subject:", &[]), Err(()));
    assert_eq!(super::build_find_filter("from:", &[]), Err(()));
    assert_eq!(super::build_find_filter("body:   ", &[]), Err(()));
    // A bare boolean keyword is not a meaningful text search.
    assert_eq!(super::build_find_filter("AND", &[]), Err(()));
    assert_eq!(super::build_find_filter("NOT", &[]), Err(()));
    // A valid restriction still works.
    assert_eq!(
        super::jmap_find_filter("subject:hi", None),
        Some(serde_json::json!({"subject":"hi"}))
    );
}

#[test]
fn kql_deep_not_nesting_is_rejected_without_overflow() {
    // 10,000 nested NOTs would recurse far past the stack; the depth cap must
    // reject it as a protocol error instead of overflowing.
    let deep = "NOT ".repeat(10_000) + "x";
    assert_eq!(super::build_find_filter(&deep, &[]), Err(()));
    // A modest nesting still translates.
    assert_eq!(
        super::jmap_find_filter("NOT NOT spam", None),
        Some(serde_json::json!({
            "operator":"NOT",
            "conditions":[{"operator":"NOT","conditions":[{"text":"spam"}]}]
        }))
    );
}

#[test]
fn build_find_filter_scopes_to_a_mailbox_set() {
    let two = vec!["a".to_string(), "b".to_string()];
    assert_eq!(
        super::build_find_filter("q", &two),
        Ok(Some(
            serde_json::json!({"operator":"AND","conditions":[{"text":"q"},{"operator":"OR","conditions":[{"inMailbox":"a"},{"inMailbox":"b"}]}]})
        ))
    );
    // A single mailbox merges flat (the common shape).
    assert_eq!(
        super::build_find_filter("q", &["a".to_string()]),
        Ok(Some(serde_json::json!({"text":"q","inMailbox":"a"})))
    );
}

#[test]
fn parse_find_request_reads_deep_traversal() {
    let deep = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><DeepTraversal/></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    assert!(
        super::parse_find_request(deep)
            .expect("valid")
            .deep_traversal
    );
    let shallow = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    assert!(
        !super::parse_find_request(shallow)
            .expect("valid")
            .deep_traversal
    );
}

async fn spawn_mailbox_tree_stub(nodes: Vec<(&str, Option<&str>)>) -> String {
    use axum::routing::{get, post};
    use serde_json::{Value, json};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        nodes: Vec<(String, Option<String>)>,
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
                "Mailbox/query" => {
                    let ids: Vec<&str> = ctl.nodes.iter().map(|(id, _)| id.as_str()).collect();
                    json!({"accountId": "a", "ids": ids, "total": ids.len(), "queryState": "s"})
                }
                "Mailbox/get" => {
                    let list: Vec<Value> = ctl
                        .nodes
                        .iter()
                        .map(|(id, parent)| {
                            json!({"id": id, "name": id, "parentId": parent, "role": null, "totalEmails": 0, "unreadEmails": 0})
                        })
                        .collect();
                    json!({"accountId": "a", "state": "s", "list": list})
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
    let nodes: Vec<(String, Option<String>)> = nodes
        .into_iter()
        .map(|(i, p)| (i.to_string(), p.map(str::to_string)))
        .collect();
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(Ctl {
            base: base.clone(),
            nodes,
        }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

#[tokio::test]
async fn find_deep_traversal_includes_descendant_mailboxes() {
    let base = spawn_mailbox_tree_stub(vec![
        ("inbox", None),
        ("sub1", Some("inbox")),
        ("sub2", Some("sub1")),
        ("other", None),
    ])
    .await;
    let state = find_state(&base).await;
    let client = state.jmap_client.clone().expect("jmap client");
    let pw = SecretString::from("pw");
    let ids = super::find_scope_mailboxes(&client, Some("inbox"), true, "u", &pw)
        .await
        .expect("ok");
    let set: std::collections::HashSet<_> = ids.into_iter().collect();
    assert!(set.contains("inbox") && set.contains("sub1") && set.contains("sub2"));
    assert!(!set.contains("other"), "must not include a sibling subtree");
    // Non-deep returns only the scoped mailbox.
    let ids = super::find_scope_mailboxes(&client, Some("inbox"), false, "u", &pw)
        .await
        .expect("ok");
    assert_eq!(ids, vec!["inbox".to_string()]);
}

#[tokio::test]
async fn find_deep_traversal_rejects_an_incomplete_hierarchy() {
    // A descendant whose parent is not in the listing means the hierarchy is
    // partial: "Search Underlying Folders" would silently omit mailboxes, so it
    // must fail closed instead of returning Status 1 with a subset.
    let base = spawn_mailbox_tree_stub(vec![
        ("inbox", None),
        ("sub1", Some("inbox")),
        ("orphan", Some("missing-parent")),
    ])
    .await;
    let state = find_state(&base).await;
    let client = state.jmap_client.clone().expect("jmap client");
    let pw = SecretString::from("pw");
    assert!(
        super::find_scope_mailboxes(&client, Some("inbox"), true, "u", &pw)
            .await
            .is_err(),
        "an incomplete hierarchy must fail closed, not omit descendants"
    );

    // A scoped mailbox that is absent from the hierarchy is equally incomplete.
    let base = spawn_mailbox_tree_stub(vec![("inbox", None)]).await;
    let state = find_state(&base).await;
    let client = state.jmap_client.clone().expect("jmap client");
    assert!(
        super::find_scope_mailboxes(&client, Some("ghost"), true, "u", &pw)
            .await
            .is_err(),
        "a scoped mailbox missing from the hierarchy must fail closed"
    );
}

#[test]
fn parse_find_request_window_span_boundary() {
    // 0-511 is a full window; 0-512 is clamped to the same span (MAX_FIND_WINDOW).
    let full = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><Range>0-511</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(full).expect("valid");
    assert_eq!((req.range_start, req.range_end), (0, 511));
    let one_past = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><Range>0-512</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(one_past).expect("valid");
    assert_eq!(
        (req.range_start, req.range_end),
        (0, 511),
        "the response span is capped at MAX_FIND_WINDOW"
    );
}

#[test]
fn join_eas_addresses_bounds_the_output() {
    let addrs: Vec<crate::jmap::JmapEmailAddress> = (0..1000)
        .map(|i| crate::jmap::JmapEmailAddress {
            name: Some("n".repeat(100)),
            email: Some(format!("u{i}@example.com")),
        })
        .collect();
    let out = super::join_eas_addresses(Some(&addrs), 512);
    assert!(
        out.len() <= 512,
        "the joined address list must be bounded, got {}",
        out.len()
    );
}

// ---------------------------------------------------------------------------
// PR #2124 post-`3aac250` review hardening.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn resolve_email_mailbox_id_outbox_does_not_touch_backend() {
    // The synthetic Outbox (CollectionId "6") has no JMAP mailbox. It must
    // resolve to `Ok(None)` WITHOUT a live raw-id lookup: the JMAP base here is
    // unreachable, so a backend call would surface as `Err`.
    let state = find_state("http://127.0.0.1:1").await;
    let jmap = state.jmap_client.clone().expect("jmap client");
    let out =
        super::resolve_email_mailbox_id(&state, &jmap, "a", "u", &SecretString::from("pw"), "6")
            .await
            .expect("the Outbox must resolve without a backend error");
    assert_eq!(out, None);
}

#[test]
fn parse_find_rejects_duplicate_criteria() {
    let two_mailbox = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>a</FreeText></Query></MailBoxSearchCriterion><MailBoxSearchCriterion><Query><FreeText>b</FreeText></Query></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    assert!(
        super::parse_find_request(two_mailbox).is_err(),
        "two MailBoxSearchCriterion must be a protocol error"
    );
    let two_gal = r#"<Find xmlns="Find:"><ExecuteSearch><GALSearchCriterion><Query>a</Query></GALSearchCriterion><GALSearchCriterion><Query>b</Query></GALSearchCriterion></ExecuteSearch></Find>"#;
    assert!(super::parse_find_request(two_gal).is_err());
}

#[test]
fn kql_not_binds_tighter_than_or() {
    // `NOT a OR b` is `(NOT a) OR b` ([MS-KQL] §2.1.13), NOT `NOT (a OR b)`.
    let cond = super::kql_condition("NOT subject:alpha OR from:bob")
        .expect("translatable")
        .expect("non-empty");
    assert_eq!(cond["operator"], "OR");
    let conds = cond["conditions"].as_array().expect("conditions");
    assert_eq!(conds.len(), 2);
    assert_eq!(conds[0]["operator"], "NOT");
    assert_eq!(conds[0]["conditions"][0]["subject"], "alpha");
    assert_eq!(conds[1]["from"], "bob");
}

#[test]
fn kql_rejects_unquoted_parentheses() {
    // Parenthesized grouping is unsupported; an unquoted `(`/`)` is a protocol
    // error rather than a silently mis-split query.
    assert!(super::kql_condition("subject:(a OR b)").is_err());
    assert!(super::kql_condition("(subject:a)").is_err());
    // A quoted literal parenthesis is preserved as text.
    assert!(super::kql_condition("\"(paren)\"").is_ok());
}

#[tokio::test]
async fn find_publish_floor_is_retained_while_a_search_is_in_flight() {
    let state = find_state("http://127.0.0.1:1").await;
    let key = super::find_search_key("u", "S");
    // Two in-flight NEW searches for the same key (an older and a newer ticket).
    let (guard_old, t_old) = super::begin_find_search(&state, key.clone());
    let (guard_new, t_new) = super::begin_find_search(&state, key.clone());
    assert!(t_new > t_old, "tickets are monotonic");
    assert!(super::publish_find_snapshot(
        &state,
        &key,
        find_snapshot(false, t_new, vec!["new".into()], vec![]),
    ));
    // The newer search finishes; the older is STILL in flight, so the floor must
    // survive (the older publish must be refused).
    drop(guard_new);
    assert!(
        state.find_publish_floor.contains_key(&key),
        "the floor must be retained while an older search is in flight"
    );
    assert!(
        !super::publish_find_snapshot(
            &state,
            &key,
            find_snapshot(false, t_old, vec!["old".into()], vec![]),
        ),
        "an older publish must be refused while the floor is held"
    );
    // With no in-flight search left, the floor is dropped (bounded by active
    // operations, not an evicting capacity).
    drop(guard_old);
    assert!(!state.find_publish_floor.contains_key(&key));
}

#[derive(Clone)]
struct ManyContactsDir {
    n: usize,
}

impl crate::directory::DirectoryLookup for ManyContactsDir {
    fn search_blocking(
        &self,
        _query: &str,
        limit: Option<usize>,
    ) -> Result<crate::directory::SearchResult, crate::directory::DirectoryError> {
        let mut contacts: Vec<crate::directory::Contact> = (0..self.n)
            .map(|i| crate::directory::Contact {
                display_name: format!("User {i}"),
                email: format!("user{i}@example.com"),
                title: None,
                office: None,
                phone: None,
                department: None,
                company: None,
                last_modified: None,
            })
            .collect();
        let total = contacts.len();
        if let Some(l) = limit {
            contacts.truncate(l);
        }
        Ok(crate::directory::SearchResult {
            contacts,
            distribution_lists: Vec::new(),
            is_truncated: false,
            total_estimate: total,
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
        Ok(Vec::new())
    }
    fn is_available(&self) -> bool {
        true
    }
}

async fn find_state_with_directory(
    base: &str,
    dir: Arc<dyn crate::directory::DirectoryLookup>,
) -> Arc<AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let cfg = crate::config::Config {
        jmap_base: base.to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let mut st = crate::models::AppState::new(cfg, Arc::new(storage));
    st.directory = Some(dir);
    Arc::new(st)
}

#[tokio::test]
async fn gal_find_serves_the_257th_match_with_true_total() {
    // 257 matches with an explicit Range 0-256: the 257th row must be served and
    // Total must be the true match count (not a truncated 256).
    let dir: Arc<dyn crate::directory::DirectoryLookup> = Arc::new(ManyContactsDir { n: 257 });
    let state = find_state_with_directory("http://127.0.0.1:1", dir).await;
    let key = super::find_search_key("u", "S");
    let body = r#"<Find xmlns="Find:"><ExecuteSearch><GalSearchCriterion><Query>a</Query><Options><Range>0-256</Range></Options></GalSearchCriterion><SearchId>S</SearchId></ExecuteSearch></Find>"#;
    let req = super::parse_find_request(body).expect("valid");
    let generation = super::FIND_SEARCH_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let resp = super::handle_find_gal(
        &state,
        &req,
        None,
        Some(key),
        generation,
        &Wbxml::new(),
        false,
        "req-gal",
    )
    .await;
    let text = find_body_text(resp).await;
    assert_eq!(
        text.matches("<Result>").count(),
        257,
        "the 257th GAL match must be served: {text}"
    );
    assert!(
        text.contains("<Total>257</Total>"),
        "Total must be the true match count: {text}"
    );
}

#[test]
fn email_still_in_find_scope_uses_active_membership() {
    // A scoped Find continuation must not report a message under a folder it has
    // LEFT: the decision reads the message's CURRENT active mailbox membership.
    let scope: std::collections::HashSet<String> =
        std::collections::HashSet::from(["mbx".to_string()]);
    let in_scope: crate::jmap::JmapEmail = serde_json::from_value(serde_json::json!(
        {"id": "e1", "mailboxIds": {"mbx": true}}
    ))
    .expect("email");
    let moved: crate::jmap::JmapEmail = serde_json::from_value(serde_json::json!(
        {"id": "e2", "mailboxIds": {"other": true}}
    ))
    .expect("email");
    let unknown: crate::jmap::JmapEmail =
        serde_json::from_value(serde_json::json!({"id": "e3"})).expect("email");
    // Plain scoped search: exact active membership of the requested folder.
    assert!(super::email_still_in_find_scope(
        &in_scope,
        "mbx",
        false,
        Some(&scope)
    ));
    assert!(!super::email_still_in_find_scope(
        &moved,
        "mbx",
        false,
        Some(&scope)
    ));
    // DeepTraversal: ANY active in-scope mailbox counts.
    assert!(super::email_still_in_find_scope(
        &in_scope,
        "mbx",
        true,
        Some(&scope)
    ));
    assert!(!super::email_still_in_find_scope(
        &moved,
        "mbx",
        true,
        Some(&scope)
    ));
    // Unknown membership is treated as out of scope, so the continuation
    // re-primes at Range 0 (a safe re-fetch) rather than echoing a stale folder.
    assert!(!super::email_still_in_find_scope(
        &unknown,
        "mbx",
        false,
        Some(&scope)
    ));
}

/// A Range-0 REFRESH of an existing Find SearchId that fails must answer 111
/// and RETAIN the prior snapshot: the client's last successful view is still
/// servable, and it must retry Range 0 rather than continue a failed refresh.
#[tokio::test]
async fn find_failed_refresh_retains_the_prior_snapshot() {
    let stub = spawn_find_stub2(vec!["a".into(), "b".into()]).await;
    let state = find_state(&stub.base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let key = super::find_search_key("u", "S");

    let xml = find_mailbox_xml(Some("S"), "0-0");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r1").await)
            .await;
    assert!(body.contains("em-a"), "first page: {body}");
    assert!(body.contains("<Total>2</Total>"), "total: {body}");
    let primed = state.find_searches.get(&key).expect("primed snapshot");
    assert_eq!(primed.ids, vec!["a".to_string(), "b".to_string()]);

    stub.fail_query
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r2").await)
            .await;
    assert!(
        body.contains("<Status>111</Status>"),
        "a failed Range-0 refresh is a retryable error: {body}"
    );
    let retained = state
        .find_searches
        .get(&key)
        .expect("the prior snapshot must be retained");
    assert_eq!(retained.ids, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(retained.total, 2);

    // The retained snapshot still serves a continuation without rerunning
    // `Email/query` (the row itself is rendered by `Email/get`, so the stub
    // still answers that).
    let xml = find_mailbox_xml(Some("S"), "1-1");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r3").await)
            .await;
    assert!(
        body.contains("em-b"),
        "the retained snapshot serves the next page: {body}"
    );
}

/// Freeze the 16.1 `<Find><Response>` wire shape (nested ExecuteSearch,
/// Result items, Store/Range/Total) so a field move is a reviewable diff.
#[tokio::test]
async fn find_response_matches_the_16_1_snapshot() {
    let stub = spawn_find_stub2(vec!["a".into(), "b".into()]).await;
    let state = find_state(&stub.base).await;
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    let xml = find_mailbox_xml(Some("S"), "0-0");
    let body =
        find_body_text(super::handle_find(&state, "u", &password, &xml, &wbxml, false, "r").await)
            .await;
    insta::assert_snapshot!("find_16_1_response", body);
}

/// A Contacts Sync page that cannot hold its FIRST pending server change must
/// still deliver the receipts of the client's OWN mutations. They were already
/// applied, and answering Status 6 without them leaves the client unable to
/// learn the ServerId of a contact it just created (a later read-only Sync
/// delivers the server page but never the receipts). The page then reports
/// `<MoreAvailable/>` so the client comes back for the pending change.
/// Mutation caught: `?`-ing the page-budget error straight into Status 6.
#[tokio::test]
async fn contacts_sync_acknowledges_mutations_when_the_page_cannot_fit() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use serde_json::json;
    use std::fmt::Write as _;

    const CEILING: usize = 4096;
    const RECEIPTS: usize = 28;
    // ONE unmapped card whose rendered `<Add>` cannot share the page with the
    // receipts of the 28 Add mutations below.
    let big = json!({
        "id": "big",
        "uid": "uid-big",
        "name": {"@type": "Name", "full": "Big Card"},
        "emails": {"e1": {"address": "big@example.com"}},
        "note": "n".repeat(3000),
    });
    let (base, _store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![big]).await;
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
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let wbxml = Wbxml::new();
    let password = SecretString::from("pw");
    let ctx = SyncCtx {
        state: &state,
        username: "u",
        password: &password,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-contacts-budget",
        device_id: "dev1",
        global_window_size: None,
    };

    let mut xml = String::new();
    for i in 0..RECEIPTS {
        let _ = write!(
            xml,
            "<Add><ClientId>c{i}</ClientId><ApplicationData><Contacts:FirstName>N{i}</Contacts:FirstName>\
             <Contacts:Email1Address>n{i}@example.com</Contacts:Email1Address></ApplicationData></Add>"
        );
    }
    let coll = SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some("8".to_string()),
        class: Some("Contacts".to_string()),
        xml: xml.clone(),
        ..Default::default()
    };
    let first = response_text(handle_sync_collections(&ctx, &[coll]).await).await;
    assert!(
        first.contains("<Status>1</Status>"),
        "the applied mutations must be acknowledged: {first}"
    );
    assert!(
        first.contains("<MoreAvailable/>"),
        "the pending card must be announced: {first}"
    );
    assert_eq!(
        first.matches("<Add><ServerId>").count(),
        RECEIPTS,
        "every applied mutation must carry its receipt: {first}"
    );
    assert!(
        !first.contains("Big Card") && !first.contains("big@example.com"),
        "the over-budget card must not be delivered in this page: {first}"
    );
    assert!(
        first.len() <= CEILING,
        "the reply ({} bytes) must stay inside the response ceiling",
        first.len()
    );

    // The page committed nothing, so the handler echoes the SAME key: the
    // client's next Sync is still a prime and now delivers the pending card.
    assert!(
        first.contains("<SyncKey>0</SyncKey>"),
        "an undelivered page must not advance the SyncKey: {first}"
    );
    let coll = SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some("8".to_string()),
        class: Some("Contacts".to_string()),
        ..Default::default()
    };
    let second = response_text(handle_sync_collections(&ctx, &[coll]).await).await;
    assert!(
        second.contains("<Status>1</Status>") && !second.contains("<MoreAvailable/>"),
        "the pending card must now be delivered and the page complete: {second}"
    );
    assert!(
        second.contains("Big Card") || second.contains("big@example.com"),
        "the pending card must reach the client: {second}"
    );
}

/// A client mutation whose receipt is DROPPED is a lost write: the client
/// cannot learn the minted ServerId of an `Add` (it retries, creating a
/// second contact) and has no acknowledgement for a `Change`/`Delete`. So the
/// receipts ride along even when the server page cannot be read at all — the
/// collection still reports the failure (Status 6, key unchanged) so the
/// client retries the page later, but the writes it already committed are
/// acknowledged in the same reply ([MS-ASCMD] §2.2.3.154: `Responses` is
/// present whenever the server processed client operations).
///
/// Mutation caught: the `Status 6` branch discarding `contact_mutation_responses`
/// (the previous behavior for every non-page-budget failure).
#[tokio::test]
async fn contacts_sync_acknowledges_mutations_when_the_listing_fails() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use serde_json::json;
    use std::fmt::Write as _;

    // The `boomquery` sentinel makes the backend LISTING fail while
    // `ContactCard/set` still succeeds, so the mutations below are applied.
    let (base, store) = crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![
        json!({"id": "boomquery", "uid": "uid-boom"}),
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
        max_response_bytes: 64 * 1024,
        ..Default::default()
    };
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let wbxml = Wbxml::new();
    let password = SecretString::from("pw");
    let ctx = SyncCtx {
        state: &state,
        username: "u",
        password: &password,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-contacts-listing-fail",
        device_id: "dev1",
        global_window_size: None,
    };

    let mut xml = String::new();
    for i in 0..2 {
        let _ = write!(
            xml,
            "<Add><ClientId>c{i}</ClientId><ApplicationData><Contacts:FirstName>N{i}</Contacts:FirstName>\
             <Contacts:Email1Address>n{i}@example.com</Contacts:Email1Address></ApplicationData></Add>"
        );
    }
    let coll = SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some("8".to_string()),
        class: Some("Contacts".to_string()),
        xml,
        ..Default::default()
    };
    let text = response_text(handle_sync_collections(&ctx, &[coll]).await).await;
    assert!(
        text.contains("<Status>6</Status>"),
        "the failed page must be reported: {text}"
    );
    assert_eq!(
        text.matches("<Add><ServerId>").count(),
        2,
        "both applied mutations must be acknowledged even though the page failed: {text}"
    );
    assert!(
        text.contains("<SyncKey>0</SyncKey>"),
        "a failed page must not advance the SyncKey: {text}"
    );
    assert!(
        !text.contains("<MoreAvailable/>"),
        "a failed page promises no progress, so it must not ask for an immediate re-sync: {text}"
    );
    assert!(
        store.lock().unwrap().len() >= 3,
        "the mutations really were applied to the backend"
    );
}

/// A mutation batch whose RECEIPTS alone cannot fit the response ceiling is
/// refused with Status 6 BEFORE any write commits: a write whose receipt the
/// router then refuses loses the only acknowledgement the client gets (an
/// `Add`'s minted ServerId), and a retry would rebuild the same over-ceiling
/// receipts. Mutation caught: applying the mutations first and only then
/// discovering the receipts do not fit (nothing is written here).
#[tokio::test]
async fn contacts_receipt_budget_refuses_the_batch_before_any_write() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use std::fmt::Write as _;

    const CEILING: usize = 1024;
    const MUTATIONS: usize = 20;
    let (base, store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(Vec::new()).await;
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
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    let wbxml = Wbxml::new();
    let password = SecretString::from("pw");
    let ctx = SyncCtx {
        state: &state,
        username: "u",
        password: &password,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-contacts-receipts",
        device_id: "dev1",
        global_window_size: None,
    };

    let mut xml = String::new();
    for i in 0..MUTATIONS {
        let _ = write!(
            xml,
            "<Add><ClientId>c{i}</ClientId><ApplicationData><Contacts:FirstName>N{i}</Contacts:FirstName>\
             <Contacts:Email1Address>n{i}@example.com</Contacts:Email1Address></ApplicationData></Add>"
        );
    }
    let coll = SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some("8".to_string()),
        class: Some("Contacts".to_string()),
        xml,
        ..Default::default()
    };
    let body = response_text(handle_sync_collections(&ctx, &[coll]).await).await;
    assert!(
        body.contains("<Status>6</Status>"),
        "an unfittable receipt batch must be refused: {body}"
    );
    assert!(
        !body.contains("<Add><ServerId>"),
        "no receipt may be echoed for a refused batch: {body}"
    );
    assert!(
        body.len() <= CEILING,
        "the refusal ({}) must fit the ceiling",
        body.len()
    );
    assert_eq!(
        store.lock().unwrap().len(),
        0,
        "the batch must be refused BEFORE any contact is written"
    );
}

/// The receipts-only fallback echoes the client's INCOMING SyncKey, and the
/// Contacts branch accepts a key far longer than the 32 bytes the gateway
/// mints. Sizing the page against a 32-byte key let a 512-byte key plus ONE
/// `Add` receipt produce a 1,029-byte reply at the 1,024-byte ceiling: the
/// router refused it AFTER the `Add` had committed, so the ServerId that write
/// was acknowledged with never reached the client. Reserving the incoming
/// key's own length refuses the batch BEFORE any write. Mutation caught:
/// reserving `CONTACTS_SYNC_KEY_LEN` unconditionally.
#[tokio::test]
async fn contacts_receipt_budget_reserves_the_incoming_sync_key() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use serde_json::json;

    const CEILING: usize = 1024;
    // A pending card that cannot share the page with the receipts, so the
    // handler takes the receipts-only fallback (the reply that echoes the
    // incoming key).
    let big = json!({
        "id": "big",
        "uid": "uid-big",
        "name": {"@type": "Name", "full": "Big Card"},
        "emails": {"e1": {"address": "big@example.com"}},
        "note": "n".repeat(3000),
    });
    let (base, store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![big]).await;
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
    let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
    // The stub starts with the seeded card, so "no write" is "length unchanged".
    let seeded = store.lock().unwrap().len();
    let wbxml = Wbxml::new();
    let password = SecretString::from("pw");
    let ctx = SyncCtx {
        state: &state,
        username: "u",
        password: &password,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-contacts-key-reservation",
        device_id: "dev1",
        global_window_size: None,
    };

    let coll = SyncCollection {
        sync_key: Some("k".repeat(512)),
        collection_id: Some("8".to_string()),
        class: Some("Contacts".to_string()),
        xml: "<Add><ClientId>c0</ClientId><ApplicationData><Contacts:FirstName>N0</Contacts:FirstName>\
              <Contacts:Email1Address>n0@example.com</Contacts:Email1Address></ApplicationData></Add>"
            .to_string(),
        ..Default::default()
    };
    let body = response_text(handle_sync_collections(&ctx, &[coll]).await).await;
    assert!(
        body.contains("<Status>6</Status>"),
        "a batch whose receipts only fit a 32-byte key must be refused: {body}"
    );
    assert!(
        !body.contains("<Add><ServerId>"),
        "no receipt may be echoed for a refused batch: {body}"
    );
    assert!(
        body.len() <= CEILING,
        "the refusal ({}) must fit the ceiling",
        body.len()
    );
    assert_eq!(
        store.lock().unwrap().len(),
        seeded,
        "the batch must be refused BEFORE any contact is written"
    );
}

/// The per-collection admission bound is exact: a collection is started when
/// its minimum envelope still fits, and skipped one byte past. Mutation caught:
/// `<=` → `<` (refuses an exactly-fitting collection) or dropping the check
/// (a Contacts page sized against the ceiling is followed by another collection
/// and the router vetoes the whole reply after the page committed).
#[test]
fn sync_reply_admits_a_collection_at_the_envelope_limit_and_refuses_one_past() {
    let fixed = super::SYNC_RESPONSE_PREFIX.len()
        + super::SYNC_RESPONSE_SUFFIX.len()
        + super::SYNC_COLLECTION_MIN_ENVELOPE_BYTES;
    assert!(
        super::sync_reply_has_room_for_collection(0, fixed),
        "an empty reply must admit a collection that exactly fills the ceiling"
    );
    assert!(
        !super::sync_reply_has_room_for_collection(0, fixed - 1),
        "one byte short of the envelope must refuse the collection"
    );
    assert!(
        super::sync_reply_has_room_for_collection(1, fixed + 1),
        "one byte of headroom above the envelope must admit it"
    );
    assert!(
        !super::sync_reply_has_room_for_collection(1, fixed),
        "already-rendered bytes count against the envelope"
    );
}

/// A collection whose fixed envelope cannot fit the remaining reply budget is
/// not PROCESSED: it is omitted from the reply and its state is untouched, so
/// the client's next Sync re-offers it (MS-ASCMD §2.2.3.199 windowing
/// semantics). Mutation caught: processing the collection anyway (its Contacts
/// page would commit `contact_map` rows and a SyncKey into a reply the router
/// refuses because an EARLIER collection had already filled the ceiling).
#[tokio::test]
async fn a_collection_that_cannot_fit_the_reply_is_skipped_before_it_is_processed() {
    use crate::config::Config;
    use crate::models::AppState;
    use crate::storage::Storage;
    use serde_json::json;

    let big = json!({
        "id": "big",
        "uid": "uid-big",
        // Rendered as FirstName/FileAs, so the `<Add>` itself is ~3 KB and a
        // second collection cannot share the reply.
        "name": {"@type": "Name", "full": "N".repeat(3000)},
        "emails": {"e1": {"address": "big@example.com"}},
    });
    let (base, _store) =
        crate::contacts::contact_test_support::spawn_stub_contacts_server(vec![big]).await;
    async fn state_with_ceiling(base: &str, ceiling: usize) -> Arc<AppState> {
        let cfg = Config {
            jmap_base: base.to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            prefer_jmap_contacts: true,
            max_response_bytes: ceiling,
            ..Default::default()
        };
        let storage = Storage::new("sqlite::memory:").await.expect("storage");
        storage.init_schema().await.expect("schema");
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }
    let password = SecretString::from("pw");
    let wbxml = Wbxml::new();
    // Collection 9 carries a DISTINCT `<Options>` block: the handler persists
    // sticky options under the ACTUAL collection id (`9::{device}`), so their
    // presence is the mechanism that proves collection 9 was processed. Its
    // SyncKey cannot be used — `contacts::diff_contacts` always commits under
    // `8::{device}` — so a key assertion would pass even if collection 9 ran.
    let coll = |id: &str| SyncCollection {
        sync_key: Some("0".to_string()),
        collection_id: Some(id.to_string()),
        class: Some("Contacts".to_string()),
        options: (id == "9").then(|| crate::eas_sync_options::EasSyncCollectionOptions {
            filter_type: Some(3),
            explicitly_set: true,
            ..Default::default()
        }),
        ..Default::default()
    };

    // Measure the first collection's fragment with room for the card.
    let state = state_with_ceiling(&base, 8192).await;
    let ctx = SyncCtx {
        state: &state,
        username: "u",
        password: &password,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-sync-admission",
        device_id: "dev-admission",
        global_window_size: None,
    };
    let first = response_text(handle_sync_collections(&ctx, &[coll("8")]).await).await;
    assert!(
        first.contains("<CollectionId>8</CollectionId>"),
        "the first collection must be delivered: {first}"
    );
    let fragment = first
        .len()
        .saturating_sub(super::SYNC_RESPONSE_PREFIX.len())
        .saturating_sub(super::SYNC_RESPONSE_SUFFIX.len());
    let envelope = super::SYNC_RESPONSE_PREFIX.len()
        + super::SYNC_RESPONSE_SUFFIX.len()
        + fragment
        + super::SYNC_COLLECTION_MIN_ENVELOPE_BYTES;
    assert!(
        envelope > 1024,
        "the fixture must leave less than one collection envelope ({envelope})"
    );

    // One byte short of a second envelope: collection 9 is skipped.
    let state = state_with_ceiling(&base, envelope - 1).await;
    let ctx = SyncCtx {
        state: &state,
        username: "u",
        password: &password,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-sync-admission",
        device_id: "dev-admission",
        global_window_size: None,
    };
    let text = response_text(handle_sync_collections(&ctx, &[coll("8"), coll("9")]).await).await;
    assert!(
        text.contains("<CollectionId>8</CollectionId>"),
        "the first collection must still be delivered: {text}"
    );
    assert!(
        !text.contains("<CollectionId>9</CollectionId>"),
        "a collection without room must be omitted entirely: {text}"
    );
    assert!(
        state
            .storage
            .get_sync_collection_options("u", "9::dev-admission")
            .await
            .expect("options read")
            .is_none(),
        "a skipped collection must not persist its sticky options (it was never processed)"
    );

    // Control: one byte more admits the second collection.
    let state = state_with_ceiling(&base, envelope).await;
    let ctx = SyncCtx {
        state: &state,
        username: "u",
        password: &password,
        wbxml: &wbxml,
        as_wbxml: false,
        request_id: "req-sync-admission",
        device_id: "dev-admission",
        global_window_size: None,
    };
    let text = response_text(handle_sync_collections(&ctx, &[coll("8"), coll("9")]).await).await;
    assert!(
        text.contains("<CollectionId>9</CollectionId>"),
        "a collection that exactly fits the remaining budget must be processed: {text}"
    );
    assert_eq!(
        state
            .storage
            .get_sync_collection_options("u", "9::dev-admission")
            .await
            .expect("options read")
            .and_then(|o| o.filter_type),
        Some(3),
        "the admitted control must have processed collection 9 (its options were persisted)"
    );
}

/// A WBXML response whose document carries a value at or above
/// `wbxml::SHARED_MIN_LEN` is served straight from the encoder's segments: the
/// shared value is streamed, never concatenated into a second buffer, and the
/// bytes on the wire are exactly `Wbxml::encode`. A document made only of
/// inline segments keeps one buffer (and therefore a known length).
#[tokio::test]
async fn large_wbxml_responses_stream_their_shared_segments() {
    use http_body::Body as _;

    let value = "A".repeat(crate::wbxml::SHARED_MIN_LEN.saturating_mul(2));
    let xml = format!(r#"<Sync xmlns="AirSync:"><SyncKey>{value}</SyncKey></Sync>"#);
    let wbxml = Wbxml::new();
    let encoded = wbxml.encode(&xml).expect("encode");

    let large = xml_or_wbxml_response(&wbxml, true, &xml, "req-large");
    assert_eq!(large.status(), StatusCode::OK);
    assert_eq!(
        large
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/vnd.ms-sync.wbxml")
    );
    assert_eq!(
        large.body().size_hint().exact(),
        Some(u64::try_from(encoded.len()).expect("length")),
        "a segmented body must still declare its exact length: an unknown \
         length would slip past `validation::guard_response_size` and lose \
         `Content-Length`"
    );
    assert_eq!(
        large
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        None,
        "the length comes from the body's size hint, not a hand-set header"
    );
    // Count the FRAMES, not just the bytes: a regression that concatenated
    // every segment into one buffer would still pass the byte comparison.
    let mut body = std::pin::pin!(large.into_body());
    let mut frames = 0usize;
    let mut streamed: Vec<u8> = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx)).await {
        let data = frame.expect("frame");
        let chunk = data.into_data().expect("a data frame");
        assert!(!chunk.is_empty(), "no empty frames");
        frames = frames.saturating_add(1);
        streamed.extend_from_slice(&chunk);
    }
    assert!(
        frames >= 2,
        "a document with a shared value must arrive in more than one frame, got {frames}"
    );
    assert_eq!(
        streamed, encoded,
        "the frames must assemble to the encoding"
    );
    assert!(
        wbxml
            .decode(&streamed)
            .expect("streamed body must decode")
            .contains(&value)
    );

    let small_xml = r#"<Sync xmlns="AirSync:"><SyncKey>1</SyncKey></Sync>"#;
    let small = xml_or_wbxml_response(&wbxml, true, small_xml, "req-small");
    assert_eq!(
        small.body().size_hint().exact(),
        Some(wbxml.encode(small_xml).expect("encode").len() as u64),
        "an inline-only document must stay one buffer with a known length"
    );

    let plain = xml_or_wbxml_response(&wbxml, false, small_xml, "req-plain");
    assert_eq!(
        plain
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/xml; charset=utf-8")
    );
}

/// `wbxml_body` must never lose or reorder a byte across segments: the streamed
/// body and the concatenated body are the same document.
#[tokio::test]
async fn wbxml_body_streams_exactly_the_concatenated_segments() {
    let value = "Z".repeat(crate::wbxml::SHARED_MIN_LEN.saturating_mul(3));
    let xml = format!(
        r#"<Sync xmlns="AirSync:"><SyncKey>{value}</SyncKey><SyncKey>tail</SyncKey></Sync>"#
    );
    let wbxml = Wbxml::new();
    let body = wbxml_body(wbxml.encode_segments(&xml).expect("encode"));
    assert!(
        !http_body::Body::is_end_stream(&body),
        "a streamed document must not report an empty body before it is read"
    );
    let streamed = axum::body::to_bytes(body, 1 << 22).await.expect("body");
    let contiguous = axum::body::to_bytes(
        wbxml_body(
            wbxml
                .encode_segments(r#"<Sync xmlns="AirSync:"><SyncKey>tail</SyncKey></Sync>"#)
                .expect("encode"),
        ),
        1 << 22,
    )
    .await
    .expect("body");
    assert_eq!(
        streamed.as_ref(),
        wbxml.encode(&xml).expect("encode").as_slice()
    );
    assert!(
        wbxml
            .decode(&streamed)
            .expect("decode")
            .ends_with("tail</SyncKey></Sync>")
    );
    assert_eq!(
        contiguous.as_ref(),
        wbxml
            .encode(r#"<Sync xmlns="AirSync:"><SyncKey>tail</SyncKey></Sync>"#)
            .expect("encode")
            .as_slice()
    );
}

/// The request path derives its decode limits from the body it accepted: a
/// `SendMail` carrying a 9 MiB attachment passes the ingress ceiling and must
/// decode, even though the codec's fixed per-value default is 8 MiB.
#[test]
fn request_body_limits_follow_the_accepted_body_size() {
    let raw = vec![b'A'; 9 * 1024 * 1024];
    let attachment = base64::engine::general_purpose::STANDARD.encode(&raw);
    let xml = format!(
        r#"<SendMail xmlns="ComposeMail:"><ClientId>c1</ClientId><Mime>{attachment}</Mime></SendMail>"#
    );
    let encoded = Wbxml::new().encode(&xml).expect("encode");
    let decoded = decode_request_body(&Wbxml::new(), &encoded).expect("decode");
    assert!(
        decoded.contains(&attachment),
        "the attachment must survive the round trip"
    );
}

/// …and the derived limits still refuse a tag bomb: the element ceiling does
/// not scale with the body, so a body of one-byte tag tokens hits it first.
#[test]
fn request_body_limits_still_refuse_a_tag_bomb() {
    let mut body = vec![0x03, 0x01, 0x6A, 0x00, 0x45];
    body.extend(std::iter::repeat_n(0x05u8, 1_048_000));
    body.push(0x01);
    let err = decode_request_body(&Wbxml::new(), &body)
        .expect_err("one-byte tag tokens must hit the element ceiling");
    assert!(err.to_string().contains("element limit"), "{err}");
}

/// A `ClientId` becomes a durable ledger key, so an absurd one is dropped
/// instead of stored: the decode limits now scale with the request body, which
/// no longer implies a small value.
#[test]
fn an_absurd_client_id_is_not_a_ledger_key() {
    assert!(matches!(ledger_client_id(None), Ok(None)));
    assert!(matches!(ledger_client_id(Some("   ")), Ok(None)));
    assert!(matches!(
        ledger_client_id(Some(" 0f8fad5b-0000-0000-0000-000000000000 ")),
        Ok(Some("0f8fad5b-0000-0000-0000-000000000000"))
    ));
    let longest = "a".repeat(MAX_CLIENT_ID_CHARS);
    assert!(matches!(
        ledger_client_id(Some(&longest)),
        Ok(Some(id)) if id == longest
    ));
    // The limit is in CHARACTERS, as `xs:maxLength` is: 40 four-byte code
    // points are 160 bytes and still valid.
    let wide = "\u{1F600}".repeat(MAX_CLIENT_ID_CHARS);
    assert!(matches!(
        ledger_client_id(Some(&wide)),
        Ok(Some(id)) if id == wide
    ));
    let past = "a".repeat(MAX_CLIENT_ID_CHARS.saturating_add(1));
    assert!(
        ledger_client_id(Some(&past)).is_err(),
        "a ClientId past the protocol cap must be refused, not silently \
         dropped: sending without the key would make a retry a duplicate"
    );
    let huge = "a".repeat(8 * 1024 * 1024);
    assert!(ledger_client_id(Some(&huge)).is_err());
}

/// A ClientId that cannot be a ledger key refuses the send (Status 2) instead
/// of letting it through unledgered, where a retry would duplicate it.
#[tokio::test]
async fn an_unledgerable_client_id_refuses_the_send() {
    let wbxml = Wbxml::new();
    let long = "a".repeat(MAX_CLIENT_ID_CHARS.saturating_add(1));
    let refusal = sendmail_client_id(Some(&long), &wbxml, false, "req-1")
        .expect_err("an oversized ClientId must be refused");
    assert_eq!(refusal.status(), StatusCode::OK);
    let body = axum::body::to_bytes(refusal.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains(">2<"),
        "MS-ASCMD 2.2.1.17 Status 2 = protocol error, got {text}"
    );
    // A normal UUID-shaped id passes through unchanged.
    let id = sendmail_client_id(
        Some(" 0f8fad5b-0000-0000-0000-000000000000 "),
        &wbxml,
        false,
        "r",
    )
    .expect("a UUID is a fine key");
    assert_eq!(id, Some("0f8fad5b-0000-0000-0000-000000000000"));
}
