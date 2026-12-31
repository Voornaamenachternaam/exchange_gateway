//! End-to-end tests for MAPI draft composition ([MS-OXCMSG] §2.2.3).
//!
//! The composition path stages subject, recipients, body streams and
//! attachments on a message handle and commits them with one `Email/import`
//! (JMAP cannot patch a stored Email's content, RFC 8621 §4.6). These tests
//! drive the real ROP chain through [`crate::mapi::handler::handle`] against a
//! stub JMAP backend that records the exact wire traffic.

use std::sync::Arc;

use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::auth::AuthVerifier;
use crate::config::Config;
use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue, TaggedPropertyValue};
use crate::mapi::handler::MapiState;
use crate::mapi::session::{FolderKind, Handle, SessionPrincipal};
use crate::mapi::store;
use crate::mapi::transport::{MapiRequest, MapiRequestType, ResponseCode, RpcKind};

const DRAFTS_HANDLE: u8 = 3;
const MESSAGE_HANDLE: u8 = 4;
const BODY_STREAM: u8 = 5;
const ATTACH_HANDLE: u8 = 6;
const ATTACH_STREAM: u8 = 7;

/// Recorded traffic of the composition stub backend.
#[derive(Default)]
struct StubRecord {
    uploads: Vec<Vec<u8>>,
    imports: Vec<Value>,
    destroyed: Vec<String>,
    downloads: Vec<String>,
    /// Each `Email/set` `update` patch, as `(id, patch)`.
    updates: Vec<(String, Value)>,
}

struct StubCtl {
    base: String,
    record: Arc<Mutex<StubRecord>>,
    stored_attachments: Vec<Value>,
    import_failure: Option<String>,
    query_ids: Vec<String>,
    hide_imported: bool,
    /// When set, `Email/get` reports this subject instead of the imported
    /// message's own, emulating a backend that alters the stored message.
    subject_override: Option<String>,
}

async fn stub_session(axum::Extension(ctl): axum::Extension<Arc<StubCtl>>) -> axum::Json<Value> {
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

/// Bytes every stored blob serves; the rebuild test asserts they survive.
const STORED_BLOB_BYTES: &[u8] = b"hello world";

async fn stub_download(
    axum::Extension(ctl): axum::Extension<Arc<StubCtl>>,
    axum::extract::Path((_account, blob)): axum::extract::Path<(String, String)>,
) -> Response {
    ctl.record.lock().await.downloads.push(blob);
    Response::builder()
        .status(200)
        .header("content-type", "application/octet-stream")
        .body(axum::body::Body::from(STORED_BLOB_BYTES.to_vec()))
        .unwrap_or_else(|_| Response::new(axum::body::Body::empty()))
}

async fn stub_upload(
    axum::Extension(ctl): axum::Extension<Arc<StubCtl>>,
    body: axum::body::Bytes,
) -> axum::Json<Value> {
    ctl.record.lock().await.uploads.push(body.to_vec());
    axum::Json(json!({
        "accountId": "a",
        "blobId": "blob-imported",
        "type": "message/rfc822",
        "size": body.len(),
    }))
}

async fn stub_api(axum::Extension(ctl): axum::Extension<Arc<StubCtl>>, body: String) -> Response {
    let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let calls = request
        .get("methodCalls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut responses = Vec::new();
    for call in calls {
        let name = call.get(0).and_then(Value::as_str).unwrap_or("");
        let args = call.get(1).cloned().unwrap_or(Value::Null);
        let call_id = call.get(2).and_then(Value::as_str).unwrap_or("c0");
        let result = match name {
            "Email/import" => {
                ctl.record.lock().await.imports.push(args.clone());
                match &ctl.import_failure {
                    Some(kind) => json!({
                        "accountId": "a",
                        "notCreated": {"i0": {"type": kind, "description": "scripted"}},
                    }),
                    None => json!({
                        "accountId": "a",
                        "created": {"i0": {"id": "mail-new", "blobId": "blob-imported", "threadId": "t1", "size": 10}},
                    }),
                }
            }
            "Email/get" => {
                if ctl.hide_imported {
                    json!({"accountId": "a", "list": [], "state": "s"})
                } else {
                    // Echo the headers of the message the gateway imported, so
                    // the read-back verification is exercised against a
                    // faithful server (a stub with a fixed subject would hide
                    // a real round-trip defect).
                    let uploaded = ctl.record.lock().await.uploads.last().cloned();
                    let parsed = uploaded
                        .as_deref()
                        .and_then(|bytes| mail_parser::MessageParser::default().parse(bytes));
                    let addr = |list: Option<mail_parser::AddressList<'_>>| -> Value {
                        Value::Array(
                            list.map(|a| {
                                a.mailboxes()
                                    .filter_map(|m| m.address().map(str::to_string))
                                    .map(|e| json!({"email": e}))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        )
                    };
                    let (mut subject, to, cc) = match &parsed {
                        Some(msg) => (
                            msg.subject().unwrap_or_default().to_string(),
                            addr(msg.to()),
                            addr(msg.cc()),
                        ),
                        None => (
                            String::new(),
                            Value::Array(Vec::new()),
                            Value::Array(Vec::new()),
                        ),
                    };
                    if let Some(forced) = &ctl.subject_override {
                        subject = forced.clone();
                    }
                    // Expose the imported bodies so the MAPI read path (e.g.
                    // PR_RTF_COMPRESSED synthesis) is exercised against a
                    // faithful server, not an empty body.
                    let extract =
                        |parts: Vec<mail_parser::MessagePart<'_>>, want: &str| -> Option<String> {
                            parts
                                .into_iter()
                                .find(|p| match p.content_type() {
                                    None => want == "plain",
                                    Some(_) => p.is_content_type("text", want),
                                })
                                .and_then(|p| p.text().map(|t| t.to_string()))
                        };
                    let text_body = parsed
                        .as_ref()
                        .and_then(|m| extract(m.text_body().collect(), "plain"));
                    let html_body = parsed
                        .as_ref()
                        .and_then(|m| extract(m.html_body().collect(), "html"));
                    let mut body_values = serde_json::Map::new();
                    let mut text_parts = Vec::new();
                    let mut html_parts = Vec::new();
                    if let Some(t) = &text_body {
                        body_values.insert(
                            "t".to_string(),
                            json!({"value": t, "isEncodingProblem": false, "isTruncated": false}),
                        );
                        text_parts.push(json!({"partId": "t", "type": "text/plain"}));
                    }
                    if let Some(h) = &html_body {
                        body_values.insert(
                            "h".to_string(),
                            json!({"value": h, "isEncodingProblem": false, "isTruncated": false}),
                        );
                        html_parts.push(json!({"partId": "h", "type": "text/html"}));
                    }
                    json!({
                        "accountId": "a",
                        "list": [{
                            "id": "mail-new",
                            "blobId": "blob-imported",
                            "threadId": "t1",
                            "mailboxIds": {"drafts-mbox": true},
                            "keywords": {"$draft": true},
                            "subject": subject,
                            "to": to,
                            "cc": cc,
                            "attachments": ctl.stored_attachments,
                            "bodyValues": body_values,
                            "textBody": text_parts,
                            "htmlBody": html_parts,
                        }],
                        "state": "s"
                    })
                }
            }
            "Email/query" => {
                json!({"accountId": "a", "ids": ctl.query_ids, "total": ctl.query_ids.len()})
            }
            "Email/set" => {
                let ids: Vec<String> = args
                    .get("destroy")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                ctl.record.lock().await.destroyed.extend(ids.clone());
                // RFC 8621 §5.3: echo every patched id in `updated`, or the
                // gateway (correctly) treats the write as unconfirmed.
                let updates = args.get("update").and_then(Value::as_object).cloned();
                let updated: serde_json::Map<String, Value> = match &updates {
                    Some(map) => {
                        let mut rec = ctl.record.lock().await;
                        rec.updates
                            .extend(map.iter().map(|(id, patch)| (id.clone(), patch.clone())));
                        map.keys().map(|id| (id.clone(), Value::Null)).collect()
                    }
                    None => serde_json::Map::new(),
                };
                json!({"accountId": "a", "destroyed": ids, "updated": updated})
            }
            _ => json!({"accountId": "a"}),
        };
        responses.push(json!([name, result, call_id]));
    }
    let resp = json!({"methodResponses": responses, "sessionState": "s"});
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&resp).unwrap_or_default(),
        ))
        .unwrap_or_else(|_| Response::new(axum::body::Body::empty()))
}

async fn spawn_stub(
    stored_attachments: Vec<Value>,
    import_failure: Option<&str>,
    query_ids: Vec<String>,
    hide_imported: bool,
) -> (String, Arc<Mutex<StubRecord>>) {
    spawn_stub_with_subject(
        stored_attachments,
        import_failure,
        query_ids,
        hide_imported,
        None,
    )
    .await
}

async fn spawn_stub_with_subject(
    stored_attachments: Vec<Value>,
    import_failure: Option<&str>,
    query_ids: Vec<String>,
    hide_imported: bool,
    subject_override: Option<String>,
) -> (String, Arc<Mutex<StubRecord>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let base = format!(
        "http://127.0.0.1:{}",
        listener.local_addr().expect("addr").port()
    );
    let record = Arc::new(Mutex::new(StubRecord::default()));
    let ctl = Arc::new(StubCtl {
        base: base.clone(),
        record: record.clone(),
        stored_attachments,
        import_failure: import_failure.map(str::to_string),
        query_ids,
        hide_imported,
        subject_override,
    });
    let app = axum::Router::new()
        .route("/session", get(stub_session))
        .route("/upload/{account}", post(stub_upload))
        .route("/download/{account}/{blob}", get(stub_download))
        .route("/", post(stub_api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!("compose stub server failed: {e}");
        }
    });
    (base, record)
}

fn compose_state(base: &str) -> (MapiState, uuid::Uuid) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.to_string();
    cfg.email_enabled = true;
    let state = MapiState::new(cfg, Arc::new(AuthVerifier::new(&Config::default())));
    let sid = state.sessions.create(SessionPrincipal {
        email: "u@example.com".into(),
        basic_auth: true,
    });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            DRAFTS_HANDLE,
            Handle::Folder {
                backend_id: "drafts-mbox".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    (state, sid)
}

fn execute_body(sid: &uuid::Uuid, body: Vec<u8>) -> MapiRequest {
    MapiRequest {
        kind: RpcKind::Mailbox(MapiRequestType::Execute),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
        username: None,
        password: Some("pw".into()),
        cookies: Vec::new(),
        body: body.into(),
    }
}

async fn run(state: &MapiState, sid: &uuid::Uuid, body: Vec<u8>) -> Vec<u8> {
    let resp = crate::mapi::handler::handle(execute_body(sid, body), state).await;
    assert_eq!(resp.code, ResponseCode::Success, "Execute must succeed");
    let (_status, _headers, _ct, bytes) = resp.render();
    bytes.get(4..).map(<[u8]>::to_vec).unwrap_or_default()
}

fn return_value(payload: &[u8], offset: usize) -> crate::mapi::rops::RopErrorCode {
    let mut raw = [0u8; 4];
    for (i, slot) in raw.iter_mut().enumerate() {
        *slot = payload.get(offset + i).copied().unwrap_or(0);
    }
    crate::mapi::rops::RopErrorCode::from_u32(u32::from_le_bytes(raw))
}

fn utf16z(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn recipient_row(row_id: u32, recipient_type: u8, name: &str, email: &str) -> Vec<u8> {
    let mut flags: u16 = 0x0200 | 0x0008 | 0x0003; // U | E | Type SMTP
    if !name.is_empty() {
        flags |= 0x0010; // D
    }
    let mut row = Vec::new();
    row.extend_from_slice(&flags.to_le_bytes());
    row.extend_from_slice(&utf16z(email));
    if !name.is_empty() {
        row.extend_from_slice(&utf16z(name));
    }
    row.extend_from_slice(&0u16.to_le_bytes()); // RecipientColumnCount
    let mut out = Vec::new();
    out.extend_from_slice(&row_id.to_le_bytes());
    out.push(recipient_type);
    out.extend_from_slice(&u16::try_from(row.len()).unwrap_or(u16::MAX).to_le_bytes());
    out.extend_from_slice(&row);
    out
}

fn modify_recipients_body(input: u8, rows: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![0x0E, 0, input];
    body.extend_from_slice(&0u16.to_le_bytes()); // ColumnCount
    body.extend_from_slice(&u16::try_from(rows.len()).unwrap_or(0).to_le_bytes());
    for row in rows {
        body.extend_from_slice(row);
    }
    body
}

fn set_properties_body(input: u8, values: &[TaggedPropertyValue]) -> Vec<u8> {
    let mut payload = Vec::new();
    for value in values {
        value.encode_rop_buffer(&mut payload);
    }
    let mut body = vec![0x0A, 0, input];
    let size = u16::try_from(payload.len() + 2).unwrap_or(u16::MAX);
    body.extend_from_slice(&size.to_le_bytes());
    body.extend_from_slice(&u16::try_from(values.len()).unwrap_or(0).to_le_bytes());
    body.extend_from_slice(&payload);
    body
}

fn string_prop(id: u16, text: &str) -> TaggedPropertyValue {
    TaggedPropertyValue {
        tag: PropertyTag::new(PropertyType::PTYP_STRING, id),
        value: PropertyValue::String(text.to_string()),
    }
}

fn string8_prop(id: u16, text: &str) -> TaggedPropertyValue {
    TaggedPropertyValue {
        tag: PropertyTag::new(PropertyType::PTYP_STRING8, id),
        value: PropertyValue::String8(text.to_string()),
    }
}

fn int32_prop(id: u16, value: i32) -> TaggedPropertyValue {
    TaggedPropertyValue {
        tag: PropertyTag::new(PropertyType::PTYP_INTEGER32, id),
        value: PropertyValue::Integer32(value),
    }
}

fn open_stream_body(input: u8, output: u8, id: u16, kind: PropertyType) -> Vec<u8> {
    let mut body = vec![0x2B, 0, input, output];
    PropertyTag::new(kind, id).encode(&mut body);
    body.push(0x02); // read/write
    body
}

/// A `PidTagBody` stream opened as `PT_UNICODE` carries UTF-16LE, exactly as
/// Classic Outlook writes it.
fn write_unicode_stream_body(input: u8, text: &str) -> Vec<u8> {
    let bytes: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    write_stream_body(input, &bytes)
}

fn write_stream_body(input: u8, data: &[u8]) -> Vec<u8> {
    let mut body = vec![0x2D, 0, input];
    body.extend_from_slice(&u16::try_from(data.len()).unwrap_or(0).to_le_bytes());
    body.extend_from_slice(data);
    body
}

fn create_message_body() -> Vec<u8> {
    let mut body = vec![0x06, 0, DRAFTS_HANDLE, MESSAGE_HANDLE];
    body.extend_from_slice(&1252u16.to_le_bytes()); // code page
    body.extend_from_slice(&0u64.to_le_bytes()); // folder id
    body.push(0); // associated flag
    body
}

fn save_changes_message_body(input: u8) -> Vec<u8> {
    vec![0x0C, 0, 2, input, 0]
}

fn decode_utf16_text(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

/// `RopCreateMessage` on the drafts folder creates a mail message handle with
/// no backend id.
#[tokio::test]
async fn create_message_creates_composable_mail_handle() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    let payload = run(&state, &sid, create_message_body()).await;
    assert_eq!(payload.first().copied(), Some(0x06), "echoed RopId");
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&MESSAGE_HANDLE) {
        Some(Handle::Message {
            backend_id,
            mailbox_id,
            is_new,
            kind,
        }) => {
            assert!(backend_id.is_empty());
            assert_eq!(mailbox_id, "drafts-mbox");
            assert!(*is_new);
            assert_eq!(*kind, FolderKind::Mail);
        }
        other => panic!("expected a new mail message handle, got {other:?}"),
    }
}

/// `RopModifyRecipients` stages To/Cc/Bcc rows, `RopReadRecipients` reads them
/// back, and `RopRemoveAllRecipients` clears them.
#[tokio::test]
async fn recipients_stage_read_back_and_clear() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;

    let rows = vec![
        recipient_row(0, 1, "Bob", "bob@example.com"),
        recipient_row(1, 2, "", "carol@example.com"),
        recipient_row(2, 3, "Dan", "dan@example.com"),
    ];
    let payload = run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );

    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(staged.to_addrs(), vec!["Bob <bob@example.com>"]);
    assert_eq!(staged.cc_addrs(), vec!["carol@example.com"]);
    assert_eq!(staged.bcc_addrs(), vec!["Dan <dan@example.com>"]);
    assert!(staged.dirty);

    let mut body = vec![0x0F, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let row_count = u16::from_le_bytes([payload[6], payload[7]]);
    assert_eq!(row_count, 3, "three staged recipients");
    let text = decode_utf16_text(&payload[8..]);
    assert!(text.contains("bob@example.com"), "row text: {text:?}");
    assert!(text.contains("Bob"), "row text: {text:?}");

    let mut body = vec![0x0D, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&0u32.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert!(staged.recipients.is_empty());
}

/// A recipient row with the same `RowId` replaces the earlier one, and a
/// zero-size row removes it.
#[tokio::test]
async fn recipient_rows_replace_by_row_id_and_zero_size_removes() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![recipient_row(0, 1, "", "old@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let rows = vec![recipient_row(0, 2, "New", "new@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(staged.recipients.len(), 1, "row 0 replaced, not appended");
    assert_eq!(staged.cc_addrs(), vec!["New <new@example.com>"]);

    let mut row = Vec::new();
    row.extend_from_slice(&0u32.to_le_bytes());
    row.push(1);
    row.extend_from_slice(&0u16.to_le_bytes());
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &[row])).await;
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert!(staged.recipients.is_empty(), "zero-size row removes row 0");
}

/// The full compose chain — subject, body stream, attachment stream — is
/// imported as ONE RFC 5322 message whose parts carry the staged values, and
/// the message handle is re-pointed at the imported email.
#[tokio::test]
async fn compose_save_imports_full_mime_with_recipients_and_attachment() {
    let (base, record) = spawn_stub(
        vec![json!({
            "blobId": "blob-att",
            "size": 11,
            "type": "text/plain",
            "name": "notes.txt",
        })],
        None,
        Vec::new(),
        false,
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;

    let rows = vec![
        recipient_row(0, 1, "Bob", "bob@example.com"),
        recipient_row(1, 2, "", "carol@example.com"),
    ];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;

    let subject = vec![string_prop(store::PR_SUBJECT, "Hello draft")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;

    let payload = run(
        &state,
        &sid,
        open_stream_body(
            MESSAGE_HANDLE,
            BODY_STREAM,
            store::PR_BODY,
            PropertyType::PTYP_STRING,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(
        &state,
        &sid,
        write_unicode_stream_body(BODY_STREAM, "Body text here"),
    )
    .await;
    let payload = run(&state, &sid, vec![0x5D, 0, BODY_STREAM]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );

    let payload = run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    assert_eq!(payload.first().copied(), Some(0x23), "echoed RopId");
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let name = vec![string8_prop(store::PR_ATTACH_LONG_FILENAME, "notes.txt")];
    run(&state, &sid, set_properties_body(ATTACH_HANDLE, &name)).await;
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            ATTACH_HANDLE,
            ATTACH_STREAM,
            store::PR_ATTACH_DATA_BIN,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(
        &state,
        &sid,
        write_stream_body(ATTACH_STREAM, b"hello world"),
    )
    .await;
    let payload = run(&state, &sid, vec![0x25, 0, 2, ATTACH_HANDLE, 0]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );

    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(payload.first().copied(), Some(0x0C), "echoed RopId");
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "save must succeed"
    );

    let rec = record.lock().await;
    assert_eq!(rec.uploads.len(), 1, "exactly one MIME blob upload");
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert!(mime.contains("Subject: Hello draft"), "mime: {mime}");
    assert!(mime.contains("To: Bob <bob@example.com>"), "mime: {mime}");
    assert!(mime.contains("Cc: carol@example.com"), "mime: {mime}");
    assert!(mime.contains("Body text here"), "mime: {mime}");
    assert!(mime.contains("notes.txt"), "mime: {mime}");
    assert!(
        mime.contains("aGVsbG8gd29ybGQ="),
        "base64 attachment: {mime}"
    );
    assert!(mime.contains("multipart/mixed"), "mime: {mime}");

    assert_eq!(rec.imports.len(), 1, "exactly one Email/import");
    let import = &rec.imports[0];
    let entry = &import["emails"]["i0"];
    assert_eq!(entry["blobId"], "blob-imported");
    assert_eq!(entry["mailboxIds"]["drafts-mbox"], true);
    assert_eq!(entry["keywords"]["$draft"], true);
    assert!(rec.destroyed.is_empty(), "a fresh draft destroys nothing");

    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&MESSAGE_HANDLE) {
        Some(Handle::Message {
            backend_id, is_new, ..
        }) => {
            assert_eq!(backend_id, "mail-new");
            assert!(!*is_new);
        }
        other => panic!("expected the message handle to be re-pointed, got {other:?}"),
    }
}

/// Saving an already-saved draft imports the new content and destroys the
/// superseded email only after the read-back confirmed the import.
#[tokio::test]
async fn compose_resave_supersedes_the_previous_draft() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "First")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;

    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            MESSAGE_HANDLE,
            Handle::Message {
                backend_id: "mail-old".into(),
                mailbox_id: "drafts-mbox".into(),
                kind: FolderKind::Mail,
                is_new: false,
            },
        );
    });
    let subject = vec![string_prop(store::PR_SUBJECT, "Second")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    assert_eq!(rec.uploads.len(), 2, "each save uploads one MIME blob");
    let mime = String::from_utf8_lossy(&rec.uploads[1]).into_owned();
    assert!(mime.contains("Subject: Second"), "mime: {mime}");
    assert_eq!(
        rec.destroyed,
        vec!["mail-old"],
        "superseded draft destroyed"
    );
}

/// A draft saved before any recipient is added still serialises.
#[test]
fn build_mime_without_recipients_is_valid() {
    let mut compose = crate::mapi::compose::ComposeMessage::new();
    compose.subject = "Draft".into();
    compose.set_body(
        false,
        b"empty draft".to_vec(),
        crate::mapi::data::PropertyType::PTYP_STRING,
    );
    let mime = compose
        .build_mime("u@example.com", "<gen@example.com>")
        .expect("a recipient-less draft must serialise");
    let text = String::from_utf8_lossy(&mime).into_owned();
    assert!(text.contains("Subject: Draft"), "mime: {text}");
    assert!(!text.contains("undisclosed-recipients"), "mime: {text}");
    assert!(!text.contains("Bcc:"), "mime: {text}");
}

/// An `Email/import` that reports `notCreated` fails the save and leaves the
/// staged composition intact so the client can retry.
#[tokio::test]
async fn compose_import_failure_keeps_staged_state() {
    let (base, record) = spawn_stub(Vec::new(), Some("serverFail"), Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Keep me")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_ne!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "a failed import must not report success"
    );
    assert!(record.lock().await.destroyed.is_empty());
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(staged.subject, "Keep me", "staged content survives");
    assert!(staged.dirty);
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&MESSAGE_HANDLE) {
        Some(Handle::Message { is_new, .. }) => assert!(*is_new, "still unsaved"),
        other => panic!("expected the message handle, got {other:?}"),
    }
}

/// A read-back that does not show the staged attachment rolls the import back
/// instead of acknowledging a save that lost a part.
#[tokio::test]
async fn compose_import_missing_attachment_is_rolled_back() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    let name = vec![string8_prop(store::PR_ATTACH_LONG_FILENAME, "lost.txt")];
    run(&state, &sid, set_properties_body(ATTACH_HANDLE, &name)).await;
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            ATTACH_HANDLE,
            ATTACH_STREAM,
            store::PR_ATTACH_DATA_BIN,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(&state, &sid, write_stream_body(ATTACH_STREAM, b"payload")).await;
    run(&state, &sid, vec![0x25, 0, 2, ATTACH_HANDLE, 0]).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_ne!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "a lost attachment must not be acknowledged"
    );
    assert_eq!(
        record.lock().await.destroyed,
        vec!["mail-new"],
        "the unverified import is rolled back"
    );
}

/// A retry after a lost `Email/import` response adopts the message it already
/// created (found by Message-ID) instead of importing a duplicate.
#[tokio::test]
async fn compose_retry_adopts_unconfirmed_import_by_message_id() {
    let (base, record) = spawn_stub(Vec::new(), None, vec!["mail-new".to_string()], false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Once")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    state.sessions.with_session_mut(&sid, |s| {
        s.compose_mut(MESSAGE_HANDLE).import_attempted = true;
    });
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    assert!(
        rec.imports.is_empty(),
        "an unconfirmed import is adopted, not repeated"
    );
    let snap = state.sessions.get(&sid).expect("session");
    match snap.handles.get(&MESSAGE_HANDLE) {
        Some(Handle::Message { backend_id, .. }) => assert_eq!(backend_id, "mail-new"),
        other => panic!("expected the message handle, got {other:?}"),
    }
}

/// Before the first save the client reads back exactly what it staged.
#[tokio::test]
async fn compose_state_is_readable_before_first_save() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![recipient_row(0, 1, "Bob", "bob@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Staged subject")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;

    // RopGetPropertiesSpecific: LogonId · InputHandleIndex · PropertyTagCount
    // · PropertyTags.
    let mut body = vec![0x07, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&u16::MAX.to_le_bytes()); // PropertySizeLimit
    body.extend_from_slice(&1u16.to_le_bytes()); // WantUnicode
    let tags = [store::PR_SUBJECT, store::PR_DISPLAY_TO];
    body.extend_from_slice(&u16::try_from(tags.len()).unwrap_or(0).to_le_bytes());
    for tag in tags {
        PropertyTag::new(PropertyType::PTYP_STRING, tag).encode(&mut body);
    }
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let want: Vec<u8> = "Staged subject"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert!(
        payload.windows(want.len()).any(|w| w == want),
        "PR_SUBJECT must read back as staged"
    );
}

/// Submitting a never-saved message persists it first, so the send has a
/// backend draft (the gateway submits through JMAP EmailSubmission/set).
#[tokio::test]
async fn submit_unsaved_message_saves_before_sending() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![recipient_row(0, 1, "Bob", "bob@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Send me")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    // RopSubmitMessage: LogonId · InputHandleIndex · SubmitFlags.
    let payload = run(&state, &sid, vec![0x32, 0, MESSAGE_HANDLE, 0]).await;
    // The stub advertises no submission capability, so the submit itself
    // fails retryably — but the composition was persisted first.
    assert_ne!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    assert_eq!(
        rec.uploads.len(),
        1,
        "the draft was persisted before sending"
    );
    assert_eq!(rec.imports.len(), 1, "one Email/import");
}

/// A save with no JMAP backend answers `NotFound` (retryable) and leaves the
/// staged body intact — it must never be a silent success.
#[tokio::test]
async fn save_without_backend_is_retryable_and_keeps_the_body() {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    let state = MapiState::new(cfg, Arc::new(AuthVerifier::new(&Config::default())));
    let sid = state.sessions.create(SessionPrincipal {
        email: "u@example.com".into(),
        basic_auth: true,
    });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            MESSAGE_HANDLE,
            Handle::Message {
                backend_id: String::new(),
                mailbox_id: "drafts-mbox".into(),
                kind: FolderKind::Mail,
                is_new: true,
            },
        );
    });
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            MESSAGE_HANDLE,
            BODY_STREAM,
            store::PR_BODY,
            PropertyType::PTYP_STRING,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(
        &state,
        &sid,
        write_unicode_stream_body(BODY_STREAM, "kept body"),
    )
    .await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NotFound,
        "no backend -> retryable NotFound"
    );
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(staged.body_text.as_deref(), Some("kept body"));
}

/// A Calendar/Contacts message handle has no recipient table: the recipient
/// ROPs answer `NoSupport` and change nothing.
#[tokio::test]
async fn recipient_rops_on_non_mail_handle_answer_no_support() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            MESSAGE_HANDLE,
            Handle::Message {
                backend_id: "appt-1".into(),
                mailbox_id: "calendar".into(),
                kind: FolderKind::Calendar,
                is_new: false,
            },
        );
    });
    let rows = vec![recipient_row(0, 1, "Bob", "bob@example.com")];
    let payload = run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NoSupport
    );
}

/// The attachment table of a message being composed lists its staged
/// attachments before the message is saved.
#[tokio::test]
async fn staged_attachments_appear_in_the_attachment_table() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    // RopGetAttachmentTable: LogonId · InputHandleIndex · OutputHandleIndex ·
    // TableFlags.
    let payload = run(&state, &sid, vec![0x21, 0, MESSAGE_HANDLE, 8, 0]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let row_count = state
        .sessions
        .with_session_mut(&sid, |s| match s.handles.get(&8) {
            Some(Handle::Table { rows, .. }) => Some(rows.len()),
            _ => None,
        })
        .flatten();
    assert_eq!(row_count, Some(1), "one staged attachment row");
}

/// The staged attachment ceiling is enforced instead of growing without
/// bound: the next `RopCreateAttachment` answers `NotEnoughMemory`.
#[tokio::test]
async fn attachment_ceiling_is_enforced() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    state.sessions.with_session_mut(&sid, |s| {
        let compose = s.compose_mut(MESSAGE_HANDLE);
        for _ in 0..crate::mapi::compose::MAX_COMPOSE_ATTACHMENTS {
            compose.add_attachment();
        }
    });
    let payload = run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory
    );
}

/// `RopModifyRecipients` past the recipient ceiling answers
/// `NotEnoughMemory` and keeps the staged list bounded.
#[tokio::test]
async fn recipient_ceiling_is_enforced() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    state.sessions.with_session_mut(&sid, |s| {
        let compose = s.compose_mut(MESSAGE_HANDLE);
        for n in 0..crate::mapi::compose::MAX_COMPOSE_RECIPIENTS {
            let row = u32::try_from(n).unwrap_or(u32::MAX);
            compose.upsert_recipient(row, 1, String::new(), format!("u{n}@example.com"));
        }
    });
    let rows = vec![recipient_row(999_999, 1, "", "overflow@example.com")];
    let payload = run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory
    );
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(
        staged.recipients.len(),
        crate::mapi::compose::MAX_COMPOSE_RECIPIENTS
    );
}

/// A staged attachment whose bytes were never written is imported as an empty
/// part rather than dropping the client's entry.
#[tokio::test]
async fn attachment_without_bytes_is_imported_as_empty_part() {
    let (base, record) = spawn_stub(
        vec![json!({
            "blobId": "blob-empty",
            "size": 0,
            "type": "application/octet-stream",
            "name": "empty.bin",
        })],
        None,
        Vec::new(),
        false,
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    let name = vec![string8_prop(store::PR_ATTACH_LONG_FILENAME, "empty.bin")];
    run(&state, &sid, set_properties_body(ATTACH_HANDLE, &name)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert!(mime.contains("empty.bin"), "mime: {mime}");
}

/// The composed MIME pins a unique `Message-ID` derived from the save
/// generation, so a retry can reconcile a lost import response.
#[tokio::test]
async fn composed_message_carries_a_generation_message_id() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Id")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    let generation = state
        .sessions
        .with_session_mut(&sid, |s| {
            s.compose(MESSAGE_HANDLE).map(|c| c.generation.clone())
        })
        .flatten()
        .expect("compose state");
    run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert!(
        mime.contains(&format!("Message-ID: <sgw.{generation}@")),
        "Message-ID must be derived from the generation: {mime}"
    );
}

/// Attachment bytes written as a `PR_ATTACH_DATA_BIN` property value stage
/// exactly like the stream path (some clients send small attachments inline).
#[tokio::test]
async fn attachment_bytes_via_set_properties_are_staged() {
    let (base, record) = spawn_stub(
        vec![json!({
            "blobId": "blob-inline",
            "size": 3,
            "type": "application/octet-stream",
            "name": "inline.bin",
        })],
        None,
        Vec::new(),
        false,
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    let values = vec![
        TaggedPropertyValue {
            tag: PropertyTag::new(PropertyType::PTYP_BINARY, store::PR_ATTACH_DATA_BIN),
            value: PropertyValue::Binary(b"abc".to_vec()),
        },
        string8_prop(store::PR_ATTACH_LONG_FILENAME, "inline.bin"),
    ];
    let payload = run(&state, &sid, set_properties_body(ATTACH_HANDLE, &values)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert!(mime.contains("YWJj"), "base64 of abc: {mime}");
}

/// An `important` flag stages the `$important` keyword alongside `$draft`.
#[tokio::test]
async fn important_flag_imports_the_keyword() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let values = vec![TaggedPropertyValue {
        tag: PropertyTag::new(PropertyType::PTYP_INTEGER32, store::PR_IMPORTANCE),
        value: PropertyValue::Integer32(2),
    }];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &values)).await;
    run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    let rec = record.lock().await;
    let keywords = &rec.imports[0]["emails"]["i0"]["keywords"];
    assert_eq!(keywords["$draft"], true);
    assert_eq!(keywords["$important"], true);
}

/// A save must not report success when the read-back cannot show the imported
/// message at all.
#[tokio::test]
async fn save_fails_when_read_back_is_unavailable() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), true).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "No read-back")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_ne!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    assert_eq!(record.lock().await.imports.len(), 1);
}

/// The staged state is dropped when the message handle is released, so a
/// long-lived session cannot accumulate compose buffers.
#[tokio::test]
async fn releasing_the_message_handle_drops_the_compose_state() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Transient")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    // RopRelease: LogonId · InputHandleIndex.
    let payload = run(&state, &sid, vec![0x01, 0, MESSAGE_HANDLE]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let present = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).is_some())
        .unwrap_or(false);
    assert!(!present, "compose state released with the handle");
}

/// The composition path uses the session's credentials; no password answers
/// `AccessDenied` rather than silently writing nowhere.
#[tokio::test]
async fn save_without_credentials_is_access_denied() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let mut req = execute_body(&sid, save_changes_message_body(MESSAGE_HANDLE));
    req.password = None;
    let resp = crate::mapi::handler::handle(req, &state).await;
    assert_eq!(resp.code, ResponseCode::Success);
    let (_status, _headers, _ct, bytes) = resp.render();
    let payload = bytes.get(4..).unwrap_or_default();
    assert_eq!(
        return_value(payload, 2),
        crate::mapi::rops::RopErrorCode::AccessDenied
    );
}

/// Several attachments plus an inline (CID) image: the serialised message is
/// `multipart/mixed` around a `multipart/related` whose inline part carries
/// the `Content-ID` the HTML body references.
#[tokio::test]
async fn compose_multiple_attachments_and_inline_cid() {
    let (base, record) = spawn_stub(
        vec![
            json!({"blobId": "b1", "size": 3, "type": "text/plain", "name": "a.txt"}),
            json!({"blobId": "b2", "size": 2, "type": "application/octet-stream", "name": "b.bin"}),
            json!({"blobId": "b3", "size": 4, "type": "image/png", "name": "logo.png", "cid": "img1", "disposition": "inline"}),
        ],
        None,
        Vec::new(),
        false,
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![recipient_row(0, 1, "Bob", "bob@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;

    // HTML body referencing the inline image.
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            MESSAGE_HANDLE,
            BODY_STREAM,
            store::PR_BODY_HTML,
            PropertyType::PTYP_STRING,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(
        &state,
        &sid,
        write_unicode_stream_body(BODY_STREAM, "<p><img src=\"cid:img1\"></p>"),
    )
    .await;
    run(&state, &sid, vec![0x5D, 0, BODY_STREAM]).await;

    let staged = [
        ("a.txt", "aaa", None, None),
        ("b.bin", "bb", None, None),
        ("logo.png", "png!", Some("img1"), Some("inline")),
    ];
    for (index, (name, body, cid, disposition)) in staged.iter().enumerate() {
        let handle = 20 + u8::try_from(index).unwrap_or(0) * 2;
        let stream = handle + 1;
        run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, handle]).await;
        let mut values = vec![string8_prop(store::PR_ATTACH_LONG_FILENAME, name)];
        if let Some(cid) = cid {
            values.push(string8_prop(store::PR_ATTACH_CONTENT_ID, cid));
        }
        if let Some(disposition) = disposition {
            values.push(string8_prop(store::TAG_ATTACH_DISPOSITION, disposition));
        }
        let payload = run(&state, &sid, set_properties_body(handle, &values)).await;
        assert_eq!(
            return_value(&payload, 2),
            crate::mapi::rops::RopErrorCode::Success
        );
        let payload = run(
            &state,
            &sid,
            open_stream_body(
                handle,
                stream,
                store::PR_ATTACH_DATA_BIN,
                PropertyType::PTYP_BINARY,
            ),
        )
        .await;
        assert_eq!(
            return_value(&payload, 2),
            crate::mapi::rops::RopErrorCode::Success
        );
        run(&state, &sid, write_stream_body(stream, body.as_bytes())).await;
        let payload = run(&state, &sid, vec![0x25, 0, 2, handle, 0]).await;
        assert_eq!(
            return_value(&payload, 2),
            crate::mapi::rops::RopErrorCode::Success
        );
    }

    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert!(mime.contains("multipart/mixed"), "mime: {mime}");
    assert!(mime.contains("multipart/related"), "mime: {mime}");
    assert!(mime.contains("a.txt"), "mime: {mime}");
    assert!(mime.contains("b.bin"), "mime: {mime}");
    assert!(mime.contains("logo.png"), "mime: {mime}");
    assert!(mime.contains("Content-ID: <img1>"), "mime: {mime}");
    assert!(mime.contains("cid:img1"), "mime: {mime}");
    assert_eq!(
        rec.imports.len(),
        1,
        "one import for the whole message with all parts"
    );
}

/// A non-ASCII subject and attachment filename are RFC 2047/2231 encoded, so
/// the imported draft renders them correctly in every client.
#[tokio::test]
async fn compose_unicode_subject_and_filename() {
    let (base, record) = spawn_stub(
        vec![json!({
            "blobId": "b1",
            "size": 3,
            "type": "text/plain",
            "name": "übersicht.txt",
        })],
        None,
        Vec::new(),
        false,
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![recipient_row(0, 1, "Jörg", "joerg@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Grüße – Ω")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    let name = vec![string_prop(store::PR_ATTACH_LONG_FILENAME, "übersicht.txt")];
    run(&state, &sid, set_properties_body(ATTACH_HANDLE, &name)).await;
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            ATTACH_HANDLE,
            ATTACH_STREAM,
            store::PR_ATTACH_DATA_BIN,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(&state, &sid, write_stream_body(ATTACH_STREAM, b"abc")).await;
    run(&state, &sid, vec![0x25, 0, 2, ATTACH_HANDLE, 0]).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert!(
        mime.to_ascii_lowercase().contains("=?utf-8?"),
        "the subject and filename must be encoded-words: {mime}"
    );
    // The raw (non-ASCII) form must not leak into the headers.
    assert!(!mime.contains("Subject: Grüße"), "mime: {mime}");
}

/// Deleting a staged attachment removes it from the message before the save.
#[tokio::test]
async fn deleted_staged_attachment_is_not_imported() {
    let (base, record) = spawn_stub(
        vec![json!({
            "blobId": "b1",
            "size": 0,
            "type": "text/plain",
            "name": "x.txt",
        })],
        None,
        Vec::new(),
        false,
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    for handle in [ATTACH_HANDLE, ATTACH_HANDLE + 2] {
        run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, handle]).await;
        let name = vec![string8_prop(store::PR_ATTACH_LONG_FILENAME, "x.txt")];
        run(&state, &sid, set_properties_body(handle, &name)).await;
    }
    // RopDeleteAttachment: LogonId · InputHandleIndex · AttachmentId(4).
    let mut body = vec![0x24, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&1u32.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(staged.attachments.len(), 1, "one attachment removed");
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert_eq!(
        mime.matches("x.txt").count(),
        1,
        "only the surviving attachment is imported: {mime}"
    );
}

/// The cumulative compose budget caps the SUM of staged attachment bytes, so
/// a client cannot stage many large attachments and exhaust the process.
#[tokio::test]
async fn compose_total_attachment_budget_is_enforced() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.clone();
    cfg.email_enabled = true;
    cfg.max_attachment_bytes = 1024;
    cfg.mapi_max_compose_bytes = 1024;
    let state = MapiState::new(cfg, Arc::new(AuthVerifier::new(&Config::default())));
    let sid = state.sessions.create(SessionPrincipal {
        email: "u@example.com".into(),
        basic_auth: true,
    });
    run(&state, &sid, create_message_body()).await;

    // First attachment: 900 bytes — fits.
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            ATTACH_HANDLE,
            ATTACH_STREAM,
            store::PR_ATTACH_DATA_BIN,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(
        &state,
        &sid,
        write_stream_body(ATTACH_STREAM, &vec![b'a'; 900]),
    )
    .await;
    let payload = run(&state, &sid, vec![0x25, 0, 2, ATTACH_HANDLE, 0]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );

    // Second attachment: another 900 bytes would exceed the 1 KiB total.
    let second = ATTACH_HANDLE + 2;
    let stream = second + 1;
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, second]).await;
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            second,
            stream,
            store::PR_ATTACH_DATA_BIN,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    // The cumulative budget is enforced when the bytes arrive, not when the
    // attachment is committed: the write that would exceed it is refused, so
    // the memory is never allocated in the first place.
    let payload = run(&state, &sid, write_stream_body(stream, &vec![b'b'; 900])).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory,
        "the cumulative budget must reject the second attachment's bytes"
    );
    let payload = run(&state, &sid, vec![0x25, 0, 2, second, 0]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "committing the (now empty) part is not itself an error"
    );
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(
        staged.total_attachment_bytes, 900,
        "the rejected attachment is not staged"
    );
}

#[test]
fn opening_a_draft_keeps_stored_html_but_sanitizes_the_client_projection() {
    use crate::jmap::{JmapBodyPart, JmapBodyValue, JmapEmail};
    use std::collections::HashMap;

    let stored = r#"<style>p{color:red}</style><p onclick="alert(1)">Hi</p>"#;
    let email = JmapEmail {
        body_values: Some(HashMap::from([(
            "html".to_string(),
            JmapBodyValue {
                value: stored.to_string(),
                is_encoding_problem: None,
                is_truncated: None,
            },
        )])),
        html_body: Some(vec![JmapBodyPart {
            part_id: "html".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/html".to_string()),
            charset: Some("utf-8".to_string()),
        }]),
        ..Default::default()
    };

    let compose =
        crate::mapi::compose::ComposeMessage::from_email(&email).expect("stored body is complete");
    assert_eq!(
        compose.body_html.as_deref(),
        Some(stored),
        "persistence must keep the stored markup"
    );
    let client = compose.body_html_for_client().expect("html body");
    assert!(!client.contains("style"), "got {client}");
    assert!(!client.contains("onclick"), "got {client}");
    assert!(client.contains("Hi"), "got {client}");
}

/// `PidTagBody` is `PT_UNICODE` for Classic Outlook: the stream bytes are
/// UTF-16LE, so they must not be decoded as UTF-8.
#[test]
fn body_stream_decoding_follows_the_property_type() {
    use crate::mapi::data::PropertyType;
    let mut compose = crate::mapi::compose::ComposeMessage::new();
    let text = "Grüße – naïve ✓";
    let mut utf16: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    utf16.extend_from_slice(&[0, 0]); // clients often include the terminator
    compose.set_body(false, utf16, PropertyType::PTYP_STRING);
    assert_eq!(compose.body_text.as_deref(), Some(text));

    // HTML arrives as UTF-8 (PR_INTERNET_CPID 65001) and survives unchanged.
    compose.set_body(
        true,
        "<p>Grüße</p>".as_bytes().to_vec(),
        PropertyType::PTYP_BINARY,
    );
    assert_eq!(compose.body_html.as_deref(), Some("<p>Grüße</p>"));

    // A BOM-prefixed UTF-16 stream keeps its text without the BOM.
    let mut with_bom = vec![0xFF, 0xFE];
    with_bom.extend("Hi".encode_utf16().flat_map(|u| u.to_le_bytes()));
    compose.set_body(false, with_bom, PropertyType::PTYP_STRING);
    assert_eq!(compose.body_text.as_deref(), Some("Hi"));
}

/// A second save after a successful first save rebuilds the attachments from
/// their STORED blobs. Rebuilding from the staged parts instead would import
/// an empty part (a MAPI-staged attachment has no blob id), silently losing
/// the user's attachment.
#[tokio::test]
async fn second_save_rebuilds_attachments_from_the_stored_blobs() {
    let (base, record) = spawn_stub(
        vec![json!({
            "blobId": "blob-stored",
            "size": STORED_BLOB_BYTES.len(),
            "type": "text/plain",
            "name": "notes.txt",
        })],
        None,
        Vec::new(),
        false,
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![recipient_row(0, 1, "Bob", "bob@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "First save")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;

    // Stage an attachment whose bytes are only known in memory.
    run(&state, &sid, vec![0x23, 0, MESSAGE_HANDLE, ATTACH_HANDLE]).await;
    let name = vec![string8_prop(store::PR_ATTACH_LONG_FILENAME, "notes.txt")];
    run(&state, &sid, set_properties_body(ATTACH_HANDLE, &name)).await;
    run(
        &state,
        &sid,
        open_stream_body(
            ATTACH_HANDLE,
            ATTACH_STREAM,
            store::PR_ATTACH_DATA_BIN,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    run(
        &state,
        &sid,
        write_stream_body(ATTACH_STREAM, b"hello world"),
    )
    .await;
    run(&state, &sid, vec![0x25, 0, 2, ATTACH_HANDLE, 0]).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );

    // The re-pointed state must carry the STORED blob id, not just metadata.
    let staged = state
        .sessions
        .with_session_mut(&sid, |s| s.compose(MESSAGE_HANDLE).cloned())
        .flatten()
        .expect("compose state");
    assert_eq!(staged.attachments.len(), 1);
    assert_eq!(
        staged.attachments[0].blob_id.as_deref(),
        Some("blob-stored"),
        "the saved state adopts the stored blob id"
    );
    assert!(staged.attachments[0].data.is_none());

    // A second save re-downloads that blob and imports the real bytes.
    let subject = vec![string_prop(store::PR_SUBJECT, "Second save")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let imports = record.lock().await.imports.clone();
    assert_eq!(imports.len(), 2, "one import per save");
    let uploads = record.lock().await.uploads.clone();
    let second = String::from_utf8_lossy(uploads.last().expect("second upload"));
    assert!(
        second.contains("aGVsbG8gd29ybGQ="),
        "second save carries the base64 attachment bytes: {second}"
    );
    assert!(
        record
            .lock()
            .await
            .downloads
            .contains(&"blob-stored".to_string()),
        "the second save re-downloads the stored blob"
    );
}

/// Build a compose state whose attachment/compose budgets are small enough to
/// exercise the stream caps without allocating megabytes.
fn budget_state(base: &str, per_stream: usize, compose: usize) -> (MapiState, uuid::Uuid) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.to_string();
    cfg.email_enabled = true;
    cfg.max_attachment_bytes = per_stream;
    cfg.mapi_max_compose_bytes = compose;
    let state = MapiState::new(cfg, Arc::new(AuthVerifier::new(&Config::default())));
    let sid = state.sessions.create(SessionPrincipal {
        email: "u@example.com".into(),
        basic_auth: true,
    });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            DRAFTS_HANDLE,
            Handle::Folder {
                backend_id: "drafts-mbox".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    (state, sid)
}

/// Open a writable attachment-data stream on a freshly created attachment and
/// return its handle index.
async fn open_attachment_stream(
    state: &MapiState,
    sid: &uuid::Uuid,
    attach_handle: u8,
    stream_handle: u8,
) {
    let payload = run(state, sid, vec![0x23, 0, MESSAGE_HANDLE, attach_handle]).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "RopCreateAttachment"
    );
    let payload = run(
        state,
        sid,
        open_stream_body(
            attach_handle,
            stream_handle,
            store::PR_ATTACH_DATA_BIN,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "RopOpenStream"
    );
}

/// `RopWriteStream` grows a handle buffer one request at a time, so the
/// per-attachment ceiling must be enforced on EVERY write — checking only at
/// `RopSaveChangesAttachment` would happen after the memory was allocated.
#[tokio::test]
async fn write_stream_cannot_exceed_the_per_attachment_cap() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = budget_state(&base, 1024, 8192);
    run(&state, &sid, create_message_body()).await;
    open_attachment_stream(&state, &sid, ATTACH_HANDLE, ATTACH_STREAM).await;

    let payload = run(
        &state,
        &sid,
        write_stream_body(ATTACH_STREAM, &vec![b'a'; 1024]),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );

    let payload = run(&state, &sid, write_stream_body(ATTACH_STREAM, b"x")).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory,
        "a write past the per-attachment ceiling is refused"
    );

    let buffered = state
        .sessions
        .with_session_mut(&sid, |s| {
            s.handle(ATTACH_STREAM).and_then(|h| match h {
                Handle::Stream { data, .. } => data.as_ref().map(|d| d.read().len()),
                _ => None,
            })
        })
        .flatten();
    assert_eq!(
        buffered,
        Some(1024),
        "the buffer was not grown past the cap"
    );
}

/// The compose budget bounds the SUM of the session's staged bytes, so a
/// client cannot pin unbounded memory by opening many attachment streams.
#[tokio::test]
async fn write_stream_respects_the_session_compose_budget() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = budget_state(&base, 1024, 2048);
    run(&state, &sid, create_message_body()).await;

    open_attachment_stream(&state, &sid, 10, 20).await;
    let payload = run(&state, &sid, write_stream_body(20, &vec![b'a'; 1024])).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );

    open_attachment_stream(&state, &sid, 11, 21).await;
    let payload = run(&state, &sid, write_stream_body(21, &vec![b'b'; 1024])).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "the second attachment fills the remaining budget"
    );

    open_attachment_stream(&state, &sid, 12, 22).await;
    let payload = run(&state, &sid, write_stream_body(22, b"z")).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory,
        "the session-wide compose budget is exhausted"
    );
}

/// `RopSetStreamSize` can grow a buffer without writing to it, so it must
/// honour the session budget too (a single handle is already capped above).
#[tokio::test]
async fn set_stream_size_respects_the_session_compose_budget() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = budget_state(&base, 1024, 2048);
    run(&state, &sid, create_message_body()).await;
    open_attachment_stream(&state, &sid, 10, 20).await;
    run(&state, &sid, write_stream_body(20, &vec![b'a'; 1024])).await;

    open_attachment_stream(&state, &sid, 11, 21).await;
    let mut body = vec![0x2F, 0, 21];
    body.extend_from_slice(&1024u64.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "exactly the remaining budget is allowed"
    );

    let mut body = vec![0x2F, 0, 21];
    body.extend_from_slice(&2048u64.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::NotEnoughMemory,
        "growing past the session budget is refused"
    );
}

/// Wire a state with the gateway SQLite store so the draft-Bcc persistence is
/// exercised for real (the in-memory database is per test).
fn storage_state(
    base: &str,
    storage: std::sync::Arc<crate::storage::Storage>,
) -> (MapiState, uuid::Uuid) {
    let mut cfg = Config::test_with_mail_domain("example.com");
    cfg.mapi_enabled = true;
    cfg.jmap_base = base.to_string();
    cfg.email_enabled = true;
    let mut state = MapiState::new(cfg, Arc::new(AuthVerifier::new(&Config::default())));
    state.storage = Some(storage);
    let sid = state.sessions.create(SessionPrincipal {
        email: "u@example.com".into(),
        basic_auth: true,
    });
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            DRAFTS_HANDLE,
            Handle::Folder {
                backend_id: "drafts-mbox".into(),
                kind: FolderKind::Mail,
            },
        );
    });
    (state, sid)
}

/// A Bcc recipient must never reach the stored message: the stored MIME is what
/// a submission transmits, so a `Bcc:` header there would disclose every Bcc
/// address to every recipient (RFC 5322 §3.6.3). It is recorded against the
/// draft instead, where the send envelope and a reopened draft find it.
#[tokio::test]
async fn bcc_recipients_are_persisted_outside_the_message() {
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("storage"),
    );
    storage.init_schema().await.expect("schema");
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = storage_state(&base, storage.clone());
    run(&state, &sid, create_message_body()).await;
    let rows = vec![
        recipient_row(0, 1, "Bob", "bob@example.com"),
        recipient_row(1, 3, "Secret", "secret@example.com"),
    ];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "With Bcc")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "save"
    );

    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(rec.uploads.first().expect("uploaded MIME")).to_string();
    assert!(
        !mime.to_ascii_lowercase().contains("bcc:"),
        "the stored message must not carry a Bcc header: {mime}"
    );
    assert!(
        mime.contains("bob@example.com"),
        "To recipient kept: {mime}"
    );
    drop(rec);

    let stored = storage
        .get_mapi_draft_bcc("u@example.com", "mail-new")
        .await
        .expect("read bcc");
    assert_eq!(
        stored,
        vec!["secret@example.com".to_string()],
        "the Bcc recipient is recorded against the saved draft"
    );
}

/// Reopening a saved draft restores its Bcc rows from the side record, so the
/// user sees (and can still send to) the recipients they typed earlier.
#[tokio::test]
async fn reopening_a_draft_restores_its_bcc_recipients() {
    let storage = std::sync::Arc::new(
        crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("storage"),
    );
    storage.init_schema().await.expect("schema");
    storage
        .set_mapi_draft_bcc(
            "u@example.com",
            "mail-new",
            &["secret@example.com".to_string()],
        )
        .await
        .expect("seed bcc");

    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = storage_state(&base, storage);
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            MESSAGE_HANDLE,
            Handle::Message {
                backend_id: "mail-new".into(),
                mailbox_id: "drafts-mbox".into(),
                kind: FolderKind::Mail,
                is_new: false,
            },
        );
    });
    let mut body = vec![0x0F, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "RopReadRecipients"
    );
    let rows = parse_read_recipients(&payload);
    assert_eq!(rows.len(), 1, "the stored Bcc row is restored");
    assert_eq!(
        rows[0].2, "secret@example.com",
        "the Bcc address is the restored row"
    );
    assert_eq!(rows[0].1, 3, "PidTagRecipientType is Bcc (3)");
}

/// The send envelope must contain the draft's Bcc recipients (they are absent
/// from the message, so nothing else can carry them), without duplicating an
/// address the client also staged as To/Cc.
#[test]
fn envelope_merge_adds_bcc_without_duplicates() {
    let mut rcpts = vec!["bob@example.com".to_string()];
    crate::mapi::handler::merge_envelope_recipients(
        &mut rcpts,
        &[
            "secret@example.com".to_string(),
            "BOB@example.com".to_string(),
            "  ".to_string(),
            "other@example.com".to_string(),
        ],
    );
    assert_eq!(
        rcpts,
        vec![
            "bob@example.com".to_string(),
            "secret@example.com".to_string(),
            "other@example.com".to_string()
        ]
    );
}

/// A backend that stores something other than what was composed must not be
/// reported as a successful save: the client would believe its draft is safe
/// while the stored copy differs. The save answers `DiskError` and the altered
/// import is rolled back.
#[tokio::test]
async fn save_fails_closed_when_the_backend_alters_the_message() {
    let (base, record) = spawn_stub_with_subject(
        Vec::new(),
        None,
        Vec::new(),
        false,
        Some("Altered".to_string()),
    )
    .await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![recipient_row(0, 1, "Bob", "bob@example.com")];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Original")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::DiskError,
        "an altered stored message is a failed save"
    );
    let rec = record.lock().await;
    assert!(
        rec.destroyed.iter().any(|id| id == "mail-new"),
        "the altered import is rolled back: {:?}",
        rec.destroyed
    );
}

/// Classic Outlook composes rich text through `PR_RTF_COMPRESSED`: it opens
/// the stream, writes an MS-OXRTFCP stream, and saves. The gateway must accept
/// the stream (not reject it), persist readable content, and let the client
/// read an equivalent RTF stream back.
#[tokio::test]
async fn rtf_body_stream_roundtrips_and_saves_rich_content() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "RTF draft")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;

    // Open the RTF body stream (writable) and write a genuine compressed stream.
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            MESSAGE_HANDLE,
            BODY_STREAM,
            store::PR_RTF_COMPRESSED,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "opening the RTF body stream on a staged message must succeed"
    );
    let raw_rtf = "{\\rtf1\\ansi\\deff0 {\\fonttbl{\\f0 Calibri;}}\\f0 Rich \\b body\\b0  here}";
    let compressed = crate::mapi::rtf::compress(raw_rtf).expect("compress");
    run(&state, &sid, write_stream_body(BODY_STREAM, &compressed)).await;

    // Save: the imported MIME must carry the readable content.
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "save must succeed"
    );
    {
        let rec = record.lock().await;
        let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
        assert!(mime.contains("Rich"), "mime: {mime}");
        assert!(mime.contains("body"), "mime: {mime}");
        assert!(mime.contains("multipart/alternative"), "mime: {mime}");
    }

    // Read the RTF body back from the SAVED message: the gateway synthesises a
    // genuine compressed stream from the stored body, so the content and bold
    // formatting round-trip.
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            MESSAGE_HANDLE,
            BODY_STREAM,
            store::PR_RTF_COMPRESSED,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let read = run(&state, &sid, vec![0x2C, 0, BODY_STREAM, 0xFF, 0xFF]).await;
    assert_eq!(
        return_value(&read, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let data_size = u16::from_le_bytes([read[6], read[7]]) as usize;
    let read_bytes = read.get(8..8 + data_size).unwrap_or_default();
    let roundtripped = crate::mapi::rtf::decompress(read_bytes).expect("valid compressed RTF");
    assert!(roundtripped.contains("Rich"), "got {roundtripped}");
    assert!(
        roundtripped.contains("\\b "),
        "bold preserved: {roundtripped}"
    );
}

/// An UNCOMPRESSED (`MELA`) stream whose declared RAWSIZE runs past its actual
/// contents must be a typed error, never a panic. The underlying codec slices
/// `data[16..RAWSIZE+16]` verbatim, so the wrapper has to reject this first.
#[tokio::test]
async fn uncompressed_rtf_with_lying_rawsize_is_rejected_without_panic() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            MESSAGE_HANDLE,
            BODY_STREAM,
            store::PR_RTF_COMPRESSED,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    // COMPSIZE=16 (12 + 4 content bytes), RAWSIZE=100 (lies), COMPTYPE=MELA,
    // CRC=0, then only four content bytes.
    let mut blob = Vec::new();
    blob.extend_from_slice(&16u32.to_le_bytes());
    blob.extend_from_slice(&100u32.to_le_bytes());
    blob.extend_from_slice(&0x414C_454Du32.to_le_bytes());
    blob.extend_from_slice(&0u32.to_le_bytes());
    blob.extend_from_slice(b"abcd");
    run(&state, &sid, write_stream_body(BODY_STREAM, &blob)).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::InvalidParameter,
        "an UNCOMPRESSED stream with a lying RAWSIZE must be a typed error"
    );
    let rec = record.lock().await;
    assert!(rec.uploads.is_empty(), "nothing may be imported");
    assert!(rec.imports.is_empty(), "nothing may be imported");
}

/// A malformed RTF stream is a typed client error, never a panic, and nothing
/// is imported.
#[tokio::test]
async fn malformed_rtf_body_stream_is_rejected_without_import() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let payload = run(
        &state,
        &sid,
        open_stream_body(
            MESSAGE_HANDLE,
            BODY_STREAM,
            store::PR_RTF_COMPRESSED,
            PropertyType::PTYP_BINARY,
        ),
    )
    .await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    // 16 zero bytes: a header whose COMPTYPE is invalid.
    run(&state, &sid, write_stream_body(BODY_STREAM, &[0u8; 16])).await;
    let payload = run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::InvalidParameter,
        "a malformed compressed RTF stream must be a typed error"
    );
    let rec = record.lock().await;
    assert!(rec.uploads.is_empty(), "nothing may be imported");
    assert!(rec.imports.is_empty(), "nothing may be imported");
}

/// Parse a `RopReadRecipients` response ([MS-OXCROPS] §2.2.6.6.2) into
/// `(RowId, RecipientType, email, name)` tuples. Asserts the one-byte
/// `RowCount`, the per-row `RowId · RecipientType · CodePageId · Reserved ·
/// RecipientRowSize` framing (§2.2.6.6.2.1), and that the row stream is
/// consumed exactly — a two-byte count or unframed UTF-16 cannot pass.
type RecipientPage = Vec<(u32, u8, String, String)>;

fn parse_read_recipients(payload: &[u8]) -> RecipientPage {
    assert_eq!(payload[0], 0x0F, "RopId");
    let count = usize::from(payload[6]);
    let mut pos = 7;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        let row_id = u32::from_le_bytes(payload[pos..pos + 4].try_into().expect("row id"));
        pos += 4;
        let recipient_type = payload[pos];
        pos += 1;
        let _code_page = u16::from_le_bytes(payload[pos..pos + 2].try_into().expect("cp"));
        pos += 2;
        let reserved = u16::from_le_bytes(payload[pos..pos + 2].try_into().expect("reserved"));
        assert_eq!(reserved, 0, "Reserved MUST be 0");
        pos += 2;
        let size = usize::from(u16::from_le_bytes(
            payload[pos..pos + 2].try_into().expect("row size"),
        ));
        pos += 2;
        let row = &payload[pos..pos + size];
        pos += size;
        let flags = u16::from_le_bytes(row[0..2].try_into().expect("flags"));
        assert_ne!(flags & 0x0200, 0, "the row is Unicode");
        let mut idx = 2;
        let email = take_utf16z(row, &mut idx);
        let name = if flags & 0x0010 != 0 {
            take_utf16z(row, &mut idx)
        } else {
            String::new()
        };
        assert_eq!(
            u16::from_le_bytes(row[idx..idx + 2].try_into().expect("columns")),
            0,
            "RecipientColumnCount"
        );
        idx += 2;
        // [MS-OXCDATA] §2.8.3.2/§2.8.1.1: a PropertyRow starts with a Flag byte
        // even with zero columns. Require exactly the StandardPropertyRow flag
        // and no trailing bytes, so an encoder that omits it (a shorter
        // RecipientRowSize) fails this parse.
        assert_eq!(
            row.len() - idx,
            1,
            "a zero-column PropertyRow is the column count + one flag byte"
        );
        assert_eq!(row[idx], 0x00, "StandardPropertyRow flag");
        rows.push((row_id, recipient_type, email, name));
    }
    assert_eq!(pos, payload.len(), "the row stream is consumed exactly");
    rows
}

/// Parse a CHAIN of `RopReadRecipients` responses response by response. Each
/// response must begin at a ROP boundary with its own RopId + handle, be
/// exactly consumed (the single-response parser asserts that), and be either a
/// `Success` page or the six-byte `ecBufferTooSmall` envelope.
fn parse_read_recipients_chain(payload: &[u8]) -> (Vec<RecipientPage>, bool) {
    let mut pages = Vec::new();
    let mut pos = 0usize;
    let mut tail_seen = false;
    while pos < payload.len() {
        let rest = payload.get(pos..).expect("response start");
        if rest[0] == 0xFF {
            // [MS-OXCROPS] §2.2.15.1.1: `RopId(0xFF) · SizeNeeded(2) ·
            // RequestBuffers`. The aggregate budget stopped the chain; the
            // suffix is the INTACT unexecuted input, so it must be a whole
            // number of the 9-byte `ReadRecipients` requests.
            assert!(rest.len() >= 3, "the tail has RopId + SizeNeeded");
            let size_needed = u16::from_le_bytes(rest[1..3].try_into().expect("size needed"));
            assert_eq!(size_needed, u16::MAX, "SizeNeeded is the saturated bound");
            assert_eq!(
                (rest.len() - 3) % 9,
                0,
                "the tail suffix holds whole ReadRecipients requests"
            );
            tail_seen = true;
            break;
        }
        assert_eq!(
            rest[0], 0x0F,
            "each response starts with its RopId at {pos}"
        );
        assert_eq!(rest[1], MESSAGE_HANDLE, "the response echoes the handle");
        let rv = u32::from_le_bytes(rest[2..6].try_into().expect("return value"));
        if rv == crate::mapi::rops::RopErrorCode::BufferTooSmall.to_u32() {
            // [MS-OXCROPS] §2.2.6.6.3: the failure envelope ends at
            // `ReturnValue`, so exactly 6 bytes belong to this response.
            pages.push(Vec::new());
            pos += 6;
            continue;
        }
        assert_eq!(rv, 0, "a page response is Success");
        let count = usize::from(rest[6]);
        let mut end = 7usize;
        for _ in 0..count {
            // RowId(4) · RecipientType(1) · CodePageId(2) · Reserved(2).
            end += 9;
            let size = usize::from(u16::from_le_bytes(
                rest.get(end..end + 2)
                    .expect("row size")
                    .try_into()
                    .expect("2 bytes"),
            ));
            end += 2 + size;
        }
        pages.push(parse_read_recipients(
            rest.get(..end).expect("one response"),
        ));
        pos += end;
    }
    (pages, tail_seen)
}

fn take_utf16z(buf: &[u8], pos: &mut usize) -> String {
    let mut units = Vec::new();
    loop {
        let u = u16::from_le_bytes(buf[*pos..*pos + 2].try_into().expect("unit"));
        *pos += 2;
        if u == 0 {
            break;
        }
        units.push(u);
    }
    String::from_utf16_lossy(&units)
}

/// [MS-OXCROPS] §2.2.6.6.1: `RopReadRecipients`'s `RowId` is the FIRST row to
/// return, not an index into the recipient vector. A client that assigns
/// sparse RowIds must still get the right window (the old code skipped
/// `RowId` entries and returned nothing), each row framed as a
/// `ReadRecipientRow` carrying its own `RowId` and `RecipientType`.
#[tokio::test]
async fn read_recipients_starts_at_the_requested_row_id_not_an_index() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let rows = vec![
        recipient_row(5, 1, "Five", "five@example.com"),
        recipient_row(9, 2, "Nine", "nine@example.com"),
    ];
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;

    let mut body = vec![0x0F, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&6u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    assert_eq!(
        parse_read_recipients(&payload),
        vec![(9, 2, "nine@example.com".to_string(), "Nine".to_string())],
        "only RowId 9 is at or after 6, and its RowId/type are echoed"
    );

    // From RowId 0 both rows are returned, in RowId order.
    let mut body = vec![0x0F, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        parse_read_recipients(&payload),
        vec![
            (5, 1, "five@example.com".to_string(), "Five".to_string()),
            (9, 2, "nine@example.com".to_string(), "Nine".to_string()),
        ],
        "rows come back in RowId order with their own types"
    );
}

/// The response of ONE `RopReadRecipients` is byte-bounded, and the bound
/// never splits a row: a compose with 255 recipients carrying 4,096-character
/// names would otherwise produce a ~2 MB response that an Execute chain can
/// repeat. The client pages with the next `RowId`.
#[tokio::test]
async fn read_recipients_response_is_byte_bounded_and_pageable() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let long_name = "N".repeat(4096);
    let rows: Vec<Vec<u8>> = (0..200u32)
        .map(|i| recipient_row(i + 1, 1, &long_name, &format!("r{i}@example.com")))
        .collect();
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;

    let mut body = vec![0x0F, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    let page = parse_read_recipients(&payload);
    assert!(!page.is_empty(), "at least one complete row fits");
    assert!(
        page.len() < 200,
        "the byte bound must stop the page before every row is returned"
    );
    assert!(
        payload.len() <= 256 * 1024 + 16,
        "one response stays within the byte bound, got {}",
        payload.len()
    );

    // Resume from the RowId after the last delivered row: the remainder is
    // served, so nothing is unreachable.
    let next = page.last().expect("a delivered row").0 + 1;
    let mut body = vec![0x0F, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&next.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let payload = run(&state, &sid, body).await;
    let rest = parse_read_recipients(&payload);
    assert!(
        !rest.is_empty(),
        "the remainder is reachable from the next RowId"
    );
    assert_eq!(rest[0].0, next, "pagination resumes exactly at RowId");
}

/// A 512-ROP Execute chain of identical `ReadRecipients` requests must keep
/// its TOTAL response near the aggregate budget instead of the ~130 MiB the
/// per-ROP 256 KiB cap alone would allow. The mechanism is the per-ROP clamp
/// (`ctx.budget` shrinks as the chain fills), so the later requests serve
/// progressively shorter prefixes of the same row list and finally answer the
/// six-byte `ecBufferTooSmall` envelope; the client pages by `RowId`.
///
/// The payload is parsed RESPONSE BY RESPONSE: every response must start at a
/// ROP boundary with its own RopId/handle and be exactly consumed, the number
/// of responses must equal the number of ROPs sent, and a corrupted response
/// length cannot hide behind a suffix match.
#[tokio::test]
async fn execute_chain_stops_at_the_aggregate_response_budget() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let long_name = "N".repeat(4096);
    let rows: Vec<Vec<u8>> = (0..200u32)
        .map(|i| recipient_row(i + 1, 1, &long_name, &format!("r{i}@example.com")))
        .collect();
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    // The response to ONE ReadRecipients; every ROP below requests the same
    // rows, so each response has exactly this length.
    let mut one = vec![0x0F, 0, MESSAGE_HANDLE];
    one.extend_from_slice(&0u32.to_le_bytes());
    one.extend_from_slice(&0u16.to_le_bytes());
    let single = run(&state, &sid, one.clone()).await.len();
    assert!(single > 0, "a single ReadRecipients returns rows");
    // 512 ReadRecipients ROPs: each response is bounded at 256 KiB, so the
    // chain would reach >100 MiB without the aggregate bound.
    let mut body = Vec::new();
    for _ in 0..512 {
        body.extend_from_slice(&one);
    }
    let payload = run(&state, &sid, body.clone()).await;
    assert!(
        payload.len() <= 8 * 1024 * 1024 + single,
        "the chain stays within the aggregate budget plus one response, got {}",
        payload.len()
    );
    let (pages, tail_seen) = parse_read_recipients_chain(&payload);
    assert!(
        pages.len() <= 512,
        "at most one response per ROP, got {}",
        pages.len()
    );
    if tail_seen {
        // The aggregate budget is a HARD bound: the chain stopped at it and
        // returned the unexecuted remainder in a well-formed tail rather than
        // overrun the buffer. The tail's exact shape is asserted by the parser
        // and exhaustively by `execute_chain_defers_the_unexecuted_suffix_at_the_budget`.
        assert!(
            payload.contains(&0xFF),
            "a stopped chain carries the 0xFF tail"
        );
    } else {
        assert_eq!(
            pages.len(),
            512,
            "every chained ReadRecipients answers exactly one response"
        );
    }
    assert_eq!(
        pages.first().map(Vec::len),
        Some(parse_read_recipients(&run(&state, &sid, one.clone()).await).len()),
        "the first response is a full page"
    );
    let full = pages[0].len();
    assert!(full > 0, "a full page carries rows");
    assert!(
        pages
            .iter()
            .all(|p| p.len() <= full && p[..] == pages[0][..p.len()]),
        "every response is a PREFIX of the same row list (the shrinking budget          serves fewer rows, never a split row)"
    );
    assert!(
        pages.iter().any(Vec::is_empty),
        "the budget clamp answered the tail of the chain with ecBufferTooSmall"
    );
    if !tail_seen {
        assert!(
            !payload.contains(&0xFF),
            "a fully consumed chain carries no RopBufferTooSmall suffix"
        );
    }
}

/// A chain that fills the aggregate budget must STOP before the next ROP and
/// answer `RopBufferTooSmall` carrying the unexecuted input suffix
/// ([MS-OXCROPS] §3.2.4.3), never run that ROP and discard its reply.
/// `RopReadStream` makes premature execution observable: every served chunk
/// advances the stream cursor, so a deferred request leaves the cursor at
/// exactly the bytes actually served, and replaying the suffix continues from
/// there without a gap or a repeat.
#[tokio::test]
async fn execute_chain_defers_the_unexecuted_suffix_at_the_budget() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    // A position-dependent filler proves the replay resumes at the exact
    // offset: a re-read or a skipped chunk changes the first replayed byte.
    let total = 20 * 1024 * 1024usize;
    let filler: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
    state.sessions.with_session_mut(&sid, |s| {
        s.set_handle(
            BODY_STREAM,
            Handle::Stream {
                source_handle_index: MESSAGE_HANDLE,
                kind: FolderKind::Mail,
                backend_id: String::new(),
                mailbox_id: String::new(),
                property_tag: crate::mapi::data::PropertyTag::new(
                    PropertyType::PTYP_BINARY,
                    store::PR_BODY,
                ),
                data: Some(Arc::new(parking_lot::RwLock::new(filler))),
                known_len: Some(total as u64),
                cursor: 0,
                is_dirty: crate::mapi::session::new_dirty_flag(),
                read_only: true,
            },
        );
    });
    // 200 identical ReadStream ROPs, 5 bytes each.
    let one = [0x2Cu8, 0, BODY_STREAM, 0xFF, 0xFF];
    let mut input = Vec::with_capacity(200 * one.len());
    for _ in 0..200 {
        input.extend_from_slice(&one);
    }
    let payload = run(&state, &sid, input.clone()).await;

    // Walk the responses until the `RopBufferTooSmall` tail.
    let mut pos = 0usize;
    let mut responses = 0usize;
    let mut served = 0usize;
    let mut tail = None;
    while pos < payload.len() {
        let rest = payload.get(pos..).expect("response start");
        if rest[0] == 0xFF {
            let size_needed = usize::from(u16::from_le_bytes(
                rest[1..3].try_into().expect("size needed"),
            ));
            tail = Some((size_needed, rest[3..].to_vec()));
            break;
        }
        assert_eq!(rest[0], 0x2C, "each response is a RopReadStream");
        assert_eq!(rest[1], BODY_STREAM, "the response echoes the handle");
        assert_eq!(
            u32::from_le_bytes(rest[2..6].try_into().expect("return value")),
            0,
            "a served chunk is Success"
        );
        let size = usize::from(u16::from_le_bytes(
            rest[6..8].try_into().expect("data size"),
        ));
        served += size;
        responses += 1;
        pos += 8 + size;
    }
    let (size_needed, unexecuted) = tail.expect("the chain defers the tail");
    assert!(
        responses > 100,
        "the budget really filled before deferring: {responses} responses"
    );
    let expected_unexecuted = input.get(responses * one.len()..).expect("suffix");
    assert_eq!(
        unexecuted, expected_unexecuted,
        "the tail carries exactly the unexecuted input bytes"
    );
    // [MS-OXCROPS] §2.2.15.1.1: `SizeNeeded` is the required OUTPUT-buffer
    // size, not a function of the unexecuted INPUT byte count. The exact
    // deferred output size is unknowable without executing the deferred ROPs,
    // and the 8 MiB aggregate budget exceeds what a u16 can express, so the
    // gateway reports the maximum representable value (a safe upper bound).
    assert_eq!(
        size_needed,
        usize::from(u16::MAX),
        "SizeNeeded is the maximum representable output-buffer size"
    );

    // The deferred ROP did NOT run: the cursor is exactly the served bytes.
    let cursor = state
        .sessions
        .with_session_mut(&sid, |s| {
            s.handle(BODY_STREAM).and_then(|h| match h {
                Handle::Stream { cursor, .. } => Some(*cursor),
                _ => None,
            })
        })
        .flatten()
        .expect("the stream handle survives");
    assert_eq!(
        cursor, served as u64,
        "a deferred request must not advance the stream"
    );

    // Replaying the suffix continues exactly where the chain stopped.
    let replay = run(&state, &sid, unexecuted.clone()).await;
    let mut replay_pos = 0usize;
    let mut replayed = 0usize;
    let mut first = None;
    while replay_pos < replay.len() {
        let rest = replay.get(replay_pos..).expect("replay response");
        assert_eq!(rest[0], 0x2C);
        let size = usize::from(u16::from_le_bytes(
            rest[6..8].try_into().expect("data size"),
        ));
        let chunk = rest.get(8..8 + size).expect("chunk");
        first.get_or_insert_with(|| chunk.first().copied());
        replayed += size;
        replay_pos += 8 + size;
    }
    assert_eq!(
        first,
        Some(Some((served % 251) as u8)),
        "the replay resumes at the served offset, not before or after it"
    );
    let cursor = state
        .sessions
        .with_session_mut(&sid, |s| {
            s.handle(BODY_STREAM).and_then(|h| match h {
                Handle::Stream { cursor, .. } => Some(*cursor),
                _ => None,
            })
        })
        .flatten()
        .expect("the stream handle survives");
    assert_eq!(
        cursor,
        (served + replayed) as u64,
        "the replayed suffix advances the cursor by exactly its bytes"
    );
}

/// An Execute body larger than the response budget cannot be echoed back as a
/// replay suffix, so it must be rejected BEFORE any ROP runs (transport code 9)
/// rather than executed and truncated mid-chain.
#[tokio::test]
async fn execute_rejects_a_body_too_large_to_continue_intact() {
    let (base, _record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    // Create a real message handle, then prefix the oversized chain with a
    // VALID RopRelease for it. If the rejection happened AFTER dispatching the
    // first ROP (the regression this test guards), the release would run and
    // the handle would vanish — so asserting it still exists proves the body
    // is rejected BEFORE any ROP runs.
    run(&state, &sid, create_message_body()).await;
    let mut body = vec![0x01u8, 0x00, MESSAGE_HANDLE]; // RopRelease(logon, handle)
    body.resize(
        crate::mapi::handler::MAX_EXECUTE_RESPONSE_BYTES + 1024,
        0x0F,
    );
    let resp = crate::mapi::handler::handle(execute_body(&sid, body), &state).await;
    assert_eq!(
        resp.code,
        ResponseCode::TooLarge,
        "an Execute body too large to continue intact is rejected up front"
    );
    let snap = state.sessions.get(&sid).expect("session");
    assert!(
        snap.handles.contains_key(&MESSAGE_HANDLE),
        "the oversized body is rejected before any ROP runs, so the RopRelease never executed"
    );
}

/// `RopSetPropertiesNoReplicate` (0x79) has the same grammar as
/// `RopSetProperties` (§2.2.8.7.1 vs §2.2.8.6.1) and must APPLY the write, not
/// answer `NoSupport`: the gateway is the only replica.
#[tokio::test]
async fn set_properties_no_replicate_stages_the_subject_like_set_properties() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let mut body = set_properties_body(
        MESSAGE_HANDLE,
        &[string_prop(store::PR_SUBJECT, "No replicate")],
    );
    body[0] = 0x79;
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        payload[0], 0x79,
        "the response echoes the no-replicate RopId"
    );
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    let rec = record.lock().await;
    let mime = String::from_utf8_lossy(&rec.uploads[0]).into_owned();
    assert!(mime.contains("Subject: No replicate"), "mime: {mime}");
}

/// `RopDeletePropertiesNoReplicate` (0x7A) has the same grammar as
/// `RopDeleteProperties` (§2.2.8.8.1) and must DELEGATE to it — the gateway is
/// the only replica, so "no replicate" is the ordinary delete. The assertion is
/// the JMAP patch the delete actually issues on a SAVED message, so a
/// success-only stub (or a response that merely echoes the request) cannot
/// pass.
#[tokio::test]
async fn delete_properties_no_replicate_delegates_to_delete_properties() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    // A MUTABLE keyword property: PR_IMPORTANCE maps to `keywords/$important`,
    // which `Email/set` can patch. (PR_SUBJECT is immutable JMAP content and is
    // covered by `delete_subject_is_no_support_and_issues_no_patch` below.)
    let delete_body = |rop: u8| {
        let mut body = vec![rop, 0, MESSAGE_HANDLE];
        body.extend_from_slice(&1u16.to_le_bytes());
        PropertyTag::new(PropertyType::PTYP_INTEGER32, store::PR_IMPORTANCE).encode(&mut body);
        body
    };

    for rop in [0x0B, 0x7A] {
        run(&state, &sid, create_message_body()).await;
        let importance = vec![int32_prop(store::PR_IMPORTANCE, 2)];
        run(
            &state,
            &sid,
            set_properties_body(MESSAGE_HANDLE, &importance),
        )
        .await;
        run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;

        // Clear the recorded patches so the assertion below can only be
        // satisfied by a patch THIS delete issued: the 0x0B iteration would
        // otherwise leave its own `updates` entry for the 0x7A iteration.
        record.lock().await.updates.clear();
        let payload = run(&state, &sid, delete_body(rop)).await;
        assert_eq!(payload[0], rop, "response echoes the request RopId");
        assert_eq!(
            return_value(&payload, 2),
            crate::mapi::rops::RopErrorCode::Success,
            "delete 0x{rop:02X} succeeds on a saved message"
        );
        let rec = record.lock().await;
        assert_eq!(
            rec.updates.len(),
            1,
            "delete 0x{rop:02X} issues exactly one Email/set patch"
        );
        let (id, patch) = rec.updates.last().expect("the delete issued Email/set");
        assert_eq!(id, "mail-new");
        assert_eq!(
            patch.get("keywords/$important"),
            Some(&Value::Null),
            "delete 0x{rop:02X} clears the mutable importance keyword: {patch:?}"
        );
    }
}

/// PR_SUBJECT is immutable JMAP content (RFC 8621 §4.6): a Delete must NOT
/// issue an `Email/set` `subject` patch (the backend rejects/discards it, a
/// false success). The tag is reported as a per-property NO_SUPPORT instead.
#[tokio::test]
async fn delete_subject_is_no_support_and_issues_no_patch() {
    let (base, record) = spawn_stub(Vec::new(), None, Vec::new(), false).await;
    let (state, sid) = compose_state(&base);
    run(&state, &sid, create_message_body()).await;
    let subject = vec![string_prop(store::PR_SUBJECT, "Keep me")];
    run(&state, &sid, set_properties_body(MESSAGE_HANDLE, &subject)).await;
    run(&state, &sid, save_changes_message_body(MESSAGE_HANDLE)).await;
    record.lock().await.updates.clear();
    let mut body = vec![0x0Bu8, 0, MESSAGE_HANDLE];
    body.extend_from_slice(&1u16.to_le_bytes());
    PropertyTag::new(PropertyType::PTYP_STRING, store::PR_SUBJECT).encode(&mut body);
    let payload = run(&state, &sid, body).await;
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success,
        "the ROP itself succeeds; the subject tag is reported per-property"
    );
    assert!(
        record.lock().await.updates.is_empty(),
        "deleting an immutable PR_SUBJECT must not issue an Email/set patch"
    );
}

/// [MS-OXCMSG] §2.2.3.6.2: `RowCount` MUST be less than 0xFF, so one
/// `RopReadRecipients` response carries at most 254 rows; the client pages on
/// the next `RowId`. The table may legitimately hold more.
#[tokio::test]
async fn read_recipients_caps_the_page_at_254_rows() {
    let (state, sid) = compose_state("http://127.0.0.1:1");
    run(&state, &sid, create_message_body()).await;
    let rows: Vec<Vec<u8>> = (1..=300u32)
        .map(|i| recipient_row(i, 1, "", &format!("u{i}@example.com")))
        .collect();
    run(&state, &sid, modify_recipients_body(MESSAGE_HANDLE, &rows)).await;
    let payload = run(
        &state,
        &sid,
        vec![0x0F, 0, MESSAGE_HANDLE, 0, 0, 0, 0, 0, 0],
    )
    .await;
    assert_eq!(payload.first().copied(), Some(0x0F));
    assert_eq!(
        return_value(&payload, 2),
        crate::mapi::rops::RopErrorCode::Success
    );
    assert_eq!(
        payload[6], 254,
        "one page never exceeds the 0xFF wire limit"
    );
}
