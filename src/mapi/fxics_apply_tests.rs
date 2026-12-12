// src/mapi/fxics_apply_tests.rs
//
// FastTransfer UPLOAD apply (P0 "silent mutation loss"): the stream parser,
// the patch builder, the destination state machine and the fail-closed apply
// contract against a stub JMAP backend.

use std::sync::Arc;

use secrecy::SecretString;
use tokio::sync::Mutex;

use crate::mapi::data::PropertyType as T;
use crate::mapi::fxics::{IcsStreamBuilder, Marker};
use crate::mapi::fxics_apply::{
    FxApplyError, FxOp, FxUploadCtx, apply_fasttransfer_upload, fx_decode_bool, fx_decode_i32,
    fx_decode_mid_cell, fx_decode_raw_mid, fx_decode_string, fx_is_mid_cell, parse_fxics_upload,
};
use crate::mapi::session::{
    FolderKind, FxDestinationState, Handle, PutBufferOutcome, PutBufferReject,
};
use crate::mapi::store;

fn mid_tag() -> u32 {
    ((store::PR_MID as u32) << 16) | (T::PTYP_INTEGER64.to_u16() as u32)
}

fn int32_tag(pid: u16) -> u32 {
    ((pid as u32) << 16) | (T::PTYP_INTEGER32.to_u16() as u32)
}

fn bool_tag(pid: u16) -> u32 {
    ((pid as u32) << 16) | (T::PTYP_BOOLEAN.to_u16() as u32)
}

fn str_tag(pid: u16) -> u32 {
    ((pid as u32) << 16) | (T::PTYP_STRING.to_u16() as u32)
}

fn pushfx_mid(b: &mut IcsStreamBuilder, mid: u64) {
    b.push_property(mid_tag(), &mid.to_le_bytes());
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn jmap_client(base: &str) -> crate::jmap::JmapClient {
    crate::jmap::JmapClient::new(base).expect("client")
}

fn password() -> SecretString {
    SecretString::from("pw".to_string())
}

fn destination() -> Handle {
    Handle::FastTransferDestination {
        buffer: Vec::new(),
        source_operation: 0,
        parent_backend_id: "inbox".to_string(),
        kind: FolderKind::Mail,
        state: FxDestinationState::Staging,
        is_synchronization: false,
        sync: Default::default(),
    }
}

// ---- cell decoders ---------------------------------------------------------

#[test]
fn fx_decode_raw_mid_reads_8_bytes_le() {
    let mid = store::message_id_from_jmap("M-1");
    assert_eq!(fx_decode_raw_mid(&mid.to_le_bytes()), Some(mid));
    assert_eq!(fx_decode_raw_mid(&[0u8; 7]), None);
    assert_eq!(fx_decode_raw_mid(&[]), None);
}

#[test]
fn fx_decode_mid_cell_requires_pr_mid_integer64_tag() {
    let mid = store::message_id_from_jmap("M-2");
    assert_eq!(fx_decode_mid_cell(mid_tag(), &mid.to_le_bytes()), Some(mid));
    assert!(fx_is_mid_cell(mid_tag()));
    assert!(!fx_is_mid_cell(int32_tag(store::PR_MID)));
    assert!(!fx_is_mid_cell(
        ((store::PR_SUBJECT as u32) << 16) | (T::PTYP_INTEGER64.to_u16() as u32)
    ));
}

#[test]
fn fx_decode_bool_and_i32_handle_pads_and_truncation() {
    assert_eq!(fx_decode_bool(&[0x01, 0x00]), Some(true));
    assert_eq!(fx_decode_bool(&[0x00, 0x00]), Some(false));
    assert_eq!(fx_decode_bool(&[0x00, 0x01]), Some(true));
    assert_eq!(fx_decode_bool(&[0u8; 1]), None);
    assert_eq!(fx_decode_i32(&[0x40, 0x00, 0x00, 0x00]), Some(0x40));
    assert_eq!(fx_decode_i32(&[0u8; 3]), None);
}

#[test]
fn fx_decode_string_handles_utf16le_and_string8() {
    assert_eq!(
        fx_decode_string(T::PTYP_STRING, &[0x48, 0x00, 0x69, 0x00]),
        Some("Hi".to_string())
    );
    assert_eq!(
        fx_decode_string(T::PTYP_STRING8, b"Hello"),
        Some("Hello".to_string())
    );
    assert_eq!(fx_decode_string(T::PTYP_INTEGER32, &[0u8; 4]), None);
}

// ---- stream parser ---------------------------------------------------------

#[test]
fn parse_reads_chg_del_and_read_spans_in_order() {
    let mid_a = store::message_id_from_jmap("A");
    let mid_b = store::message_id_from_jmap("B");
    let mid_c = store::message_id_from_jmap("C");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid_a);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("Hi"));
    b.push_marker(Marker::EndMessage);
    b.push_marker(Marker::IncrSyncDel);
    pushfx_mid(&mut b, mid_b);
    b.push_marker(Marker::IncrSyncRead);
    pushfx_mid(&mut b, mid_c);
    // mfRead = 0x00000001 ([MS-OXCMSG] §2.2.1.6).
    b.push_property(int32_tag(store::PR_MESSAGE_FLAGS), &1u32.to_le_bytes());
    let buf = b.finish();

    let (ops, events) = parse_fxics_upload(&buf, 0).expect("parse");
    assert!(events > 0);
    assert_eq!(ops.len(), 3);
    match &ops[0] {
        FxOp::Change(msgs) => {
            assert_eq!(msgs.len(), 1);
            assert_eq!(msgs[0].mid(), Some(mid_a));
            assert_eq!(msgs[0].cells.len(), 2);
        }
        other => panic!("expected change span, got {other:?}"),
    }
    match &ops[1] {
        FxOp::Delete(mids) => assert_eq!(mids, &vec![mid_b]),
        other => panic!("expected delete span, got {other:?}"),
    }
    match &ops[2] {
        FxOp::Read(pairs) => assert_eq!(pairs, &vec![(mid_c, true)]),
        other => panic!("expected read span, got {other:?}"),
    }
}

#[test]
fn parse_fails_closed_on_unbalanced_marker() {
    // StartMessage with no EndMessage: the tokenizer's balance check rejects it.
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    let mut buf = b.finish();
    // `finish` appended IncrSyncEnd, but the message start is still open.
    assert!(parse_fxics_upload(&buf, 0).is_err());
    buf.clear();
    assert!(parse_fxics_upload(&buf, 0).is_ok());
}

#[test]
fn parse_marks_recipient_subobject_and_keeps_outer_cells() {
    let mid = store::message_id_from_jmap("R");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    b.push_marker(Marker::StartRecip);
    b.push_property(str_tag(store::PR_EMAIL_ADDRESS), &utf16("a@example.com"));
    b.push_marker(Marker::EndToRecip);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("outer"));
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert!(msgs[0].sub_objects, "recipient block must be recorded");
    // The recipient's cell must not leak into the message's own cells.
    assert_eq!(msgs[0].cells.len(), 2, "mid + subject only");
    assert!(
        msgs[0]
            .to_jmap_patch()
            .expect("patch")
            .is_some_and(|v| v.get("subject").is_some())
    );
}

#[test]
fn parse_marks_fai_message() {
    let mid = store::message_id_from_jmap("F");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::StartFaiMsg);
    pushfx_mid(&mut b, mid);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert!(msgs[0].fai);
}

#[test]
fn parse_read_span_keeps_mid_across_unrelated_cell() {
    let mid = store::message_id_from_jmap("E-9");
    let noise_tag = (0xABCDu32 << 16) | (T::PTYP_INTEGER32.to_u16() as u32);
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncRead);
    pushfx_mid(&mut b, mid);
    b.push_property(noise_tag, &[0u8; 4]);
    b.push_property(bool_tag(store::PR_READ), &[0x01, 0x00]);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Read(pairs) = &ops[0] else {
        panic!("expected read");
    };
    assert_eq!(pairs, &vec![(mid, true)]);
}

// ---- patch builder ---------------------------------------------------------

#[test]
fn message_patch_maps_subject_read_flag_importance() {
    let mid = store::message_id_from_jmap("P");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("Subject"));
    b.push_property(int32_tag(store::PR_MESSAGE_FLAGS), &0x41u32.to_le_bytes());
    b.push_property(int32_tag(store::PR_IMPORTANCE), &2u32.to_le_bytes());
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    let patch = msgs[0].to_jmap_patch().expect("patch").expect("some");
    assert_eq!(patch["subject"], "Subject");
    assert_eq!(patch["keywords/$seen"], serde_json::json!(true));
    assert_eq!(patch["keywords/$important"], serde_json::json!(true));
}

#[test]
fn message_flags_fail_closed_on_wrong_type() {
    let mid = store::message_id_from_jmap("Q");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_MESSAGE_FLAGS), &utf16("nope"));
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert!(msgs[0].to_jmap_patch().is_err());
}

#[test]
fn unsupported_content_is_detected() {
    let mid = store::message_id_from_jmap("C");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_BODY), &utf16("new body"));
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert_eq!(msgs[0].unsupported_content(), Some("message body"));
}

#[test]
fn move_dest_ignores_the_parent_folder_echo() {
    let mid = store::message_id_from_jmap("M");
    let parent = store::folder_id_from_backend("inbox");
    let other = store::folder_id_from_backend("archive");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(mid_tag_for(store::PR_FOLDER_ID), &parent.to_le_bytes());
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert_eq!(msgs[0].move_dest_mid(parent), Ok(None));

    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(mid_tag_for(store::PR_FOLDER_ID), &other.to_le_bytes());
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert_eq!(msgs[0].move_dest_mid(parent), Ok(Some(other)));
}

fn mid_tag_for(pid: u16) -> u32 {
    ((pid as u32) << 16) | (T::PTYP_INTEGER64.to_u16() as u32)
}

// ---- destination state machine --------------------------------------------

#[test]
fn put_buffer_stages_then_finalises_and_replays_after_failure() {
    let mut h = destination();
    assert!(matches!(
        h.fast_transfer_put_buffer(b"abc", 1024),
        Ok(PutBufferOutcome::Staged)
    ));
    let PutBufferOutcome::Apply(stream) = h.fast_transfer_put_buffer(b"", 1024).expect("finalise")
    else {
        panic!("expected apply");
    };
    assert_eq!(stream.buffer, b"abc");
    // While applying, another chunk is a retryable refusal (never dropped).
    assert_eq!(
        h.fast_transfer_put_buffer(b"x", 1024),
        Err(PutBufferReject::Busy)
    );
    // A failed apply restores the stream and marks it retry-pending.
    h.finish_fast_transfer_apply(false, stream.buffer);
    let PutBufferOutcome::Apply(replayed) = h.fast_transfer_put_buffer(b"", 1024).expect("replay")
    else {
        panic!("expected replay apply");
    };
    assert_eq!(replayed.buffer, b"abc", "identical replay of the stream");
    // A successful apply makes a duplicate finaliser a no-op.
    h.finish_fast_transfer_apply(true, replayed.buffer);
    assert!(matches!(
        h.fast_transfer_put_buffer(b"", 1024),
        Ok(PutBufferOutcome::Staged)
    ));
}

#[test]
fn put_buffer_restart_after_failure_drops_the_stale_stream() {
    let mut h = destination();
    let _ = h.fast_transfer_put_buffer(b"old", 1024);
    let PutBufferOutcome::Apply(stream) = h.fast_transfer_put_buffer(b"", 1024).expect("apply")
    else {
        panic!("expected apply");
    };
    h.finish_fast_transfer_apply(false, stream.buffer);
    // A non-empty chunk means the client restarted the transfer.
    assert!(matches!(
        h.fast_transfer_put_buffer(b"new", 1024),
        Ok(PutBufferOutcome::Staged)
    ));
    let PutBufferOutcome::Apply(stream) = h.fast_transfer_put_buffer(b"", 1024).expect("apply")
    else {
        panic!("expected apply");
    };
    assert_eq!(stream.buffer, b"new");
}

#[test]
fn put_buffer_enforces_the_cap() {
    let mut h = destination();
    assert_eq!(
        h.fast_transfer_put_buffer(&[0u8; 8], 4),
        Err(PutBufferReject::TooLarge)
    );
    let mut folder = Handle::Folder {
        backend_id: "inbox".to_string(),
        kind: FolderKind::Mail,
    };
    assert_eq!(
        folder.fast_transfer_put_buffer(b"x", 4),
        Err(PutBufferReject::NotADestination)
    );
}

// ---- apply against a stub JMAP backend ------------------------------------

#[derive(Clone, Copy)]
enum SetMode {
    Accept,
    NotFound,
    Refuse(&'static str),
    MethodError,
}

#[derive(Clone)]
struct StubCtl {
    base: String,
    /// `(jmap id, mailbox ids)` the folder enumeration reports.
    emails: Vec<(String, Vec<String>)>,
    /// Every `(method name, arguments)` the client sent, in order.
    calls: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    set_mode: SetMode,
    query_error: bool,
    /// Mailboxes `Mailbox/query`/`Mailbox/get` report (the move target map).
    mailboxes: Vec<String>,
    /// Honour `filter.inMailbox` on `Email/query` (default: report every
    /// message for every mailbox, which is enough for single-folder tests).
    filter_by_mailbox: bool,
    /// Ids the most recent `Email/query` returned, so the `Email/get` that
    /// back-references it can answer with the same (filtered) page.
    last_query: Arc<Mutex<Vec<String>>>,
}

async fn spawn_stub(
    emails: Vec<(String, Vec<String>)>,
    set_mode: SetMode,
    query_error: bool,
) -> (String, Arc<Mutex<Vec<(String, serde_json::Value)>>>) {
    spawn_stub_with(emails, set_mode, query_error, false).await
}

async fn spawn_stub_with(
    emails: Vec<(String, Vec<String>)>,
    set_mode: SetMode,
    query_error: bool,
    filter_by_mailbox: bool,
) -> (String, Arc<Mutex<Vec<(String, serde_json::Value)>>>) {
    use axum::response::Response;
    use axum::routing::{get, post};

    async fn session(
        axum::Extension(ctl): axum::Extension<StubCtl>,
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

    async fn api(axum::Extension(ctl): axum::Extension<StubCtl>, body: String) -> Response {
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
            ctl.calls
                .lock()
                .await
                .push((name.to_string(), args.clone()));
            let result = match name {
                "Email/query" => {
                    if ctl.query_error {
                        responses.push(json!(["error", {"type": "serverFail", "description": "scripted"}, call_id]));
                        continue;
                    }
                    let wanted = args
                        .get("filter")
                        .and_then(|f| f.get("inMailbox"))
                        .and_then(|v| v.as_str());
                    let ids: Vec<&str> = ctl
                        .emails
                        .iter()
                        .filter(|(_, mailboxes)| {
                            !ctl.filter_by_mailbox
                                || wanted.is_none_or(|w| mailboxes.iter().any(|m| m == w))
                        })
                        .map(|(id, _)| id.as_str())
                        .collect();
                    if ctl.filter_by_mailbox {
                        *ctl.last_query.lock().await =
                            ids.iter().map(|id| (*id).to_string()).collect();
                    }
                    json!({"accountId": "a", "ids": ids, "total": ids.len(), "queryState": "q1"})
                }
                "Email/get" => {
                    let page = ctl.last_query.lock().await.clone();
                    let list: Vec<Value> = ctl
                        .emails
                        .iter()
                        .filter(|(id, _)| !ctl.filter_by_mailbox || page.iter().any(|p| p == id))
                        .map(|(id, mids)| {
                            let mut mailbox = serde_json::Map::new();
                            for m in mids {
                                mailbox.insert(m.clone(), json!(true));
                            }
                            json!({"id": id, "mailboxIds": mailbox})
                        })
                        .collect();
                    json!({"accountId": "a", "list": list, "state": "s"})
                }
                "Mailbox/query" => {
                    json!({"accountId": "a", "ids": ctl.mailboxes, "total": ctl.mailboxes.len(), "queryState": "mq"})
                }
                "Mailbox/get" => {
                    let list: Vec<Value> = ctl
                        .mailboxes
                        .iter()
                        .map(|id| json!({"id": id, "name": id}))
                        .collect();
                    json!({"accountId": "a", "list": list, "state": "s"})
                }
                "Email/set" => {
                    let update = args.get("update").and_then(|v| v.as_object()).cloned();
                    let destroy = args.get("destroy").and_then(|v| v.as_array()).cloned();
                    match ctl.set_mode {
                        SetMode::MethodError => {
                            responses.push(json!(["error", {"type": "serverFail", "description": "scripted"}, call_id]));
                            continue;
                        }
                        SetMode::Accept => {
                            if let Some(u) = update {
                                let updated: serde_json::Map<String, Value> =
                                    u.keys().map(|k| (k.clone(), Value::Null)).collect();
                                json!({"accountId": "a", "updated": updated})
                            } else {
                                json!({"accountId": "a", "destroyed": destroy.unwrap_or_default()})
                            }
                        }
                        mode => {
                            let ty = match mode {
                                SetMode::NotFound => "notFound",
                                SetMode::Refuse(t) => t,
                                _ => "serverFail",
                            };
                            if let Some(u) = update {
                                let mut nd = serde_json::Map::new();
                                for k in u.keys() {
                                    nd.insert(k.clone(), json!({"type": ty}));
                                }
                                json!({"accountId": "a", "notUpdated": nd})
                            } else {
                                let mut nd = serde_json::Map::new();
                                for id in destroy.unwrap_or_default() {
                                    if let Some(s) = id.as_str() {
                                        nd.insert(s.to_string(), json!({"type": ty}));
                                    }
                                }
                                json!({"accountId": "a", "notDestroyed": nd})
                            }
                        }
                    }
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

    let calls = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = StubCtl {
        base: base.clone(),
        emails,
        calls: calls.clone(),
        set_mode,
        query_error,
        mailboxes: vec!["inbox".to_string(), "archive".to_string()],
        filter_by_mailbox,
        last_query: Arc::new(Mutex::new(Vec::new())),
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(ctl));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, calls)
}

fn ctx<'a>(
    jc: Option<&'a crate::jmap::JmapClient>,
    pw: Option<&'a SecretString>,
    kind: FolderKind,
) -> FxUploadCtx<'a> {
    FxUploadCtx {
        jc,
        password: pw,
        username: "u@example.com",
        parent_backend_id: "inbox",
        kind,
        source_operation: 0,
    }
}

fn change_stream(mid: u64, cells: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    for (tag, bytes) in cells {
        b.push_property(*tag, bytes);
    }
    b.push_marker(Marker::EndMessage);
    b.finish()
}

#[tokio::test]
async fn apply_reads_deletes_and_changes_against_the_backend() {
    let m1 = store::message_id_from_jmap("M1");
    let m2 = store::message_id_from_jmap("M2");
    let (base, calls) = spawn_stub(
        vec![
            ("M1".to_string(), vec!["inbox".to_string()]),
            ("M2".to_string(), vec!["inbox".to_string()]),
        ],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();

    let mut b2 = IcsStreamBuilder::new();
    b2.push_marker(Marker::IncrSyncRead);
    pushfx_mid(&mut b2, m1);
    b2.push_property(bool_tag(store::PR_READ), &[0x01, 0x00]);
    b2.push_marker(Marker::IncrSyncDel);
    pushfx_mid(&mut b2, m2);
    b2.push_marker(Marker::IncrSyncChg);
    b2.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b2, m1);
    b2.push_property(str_tag(store::PR_SUBJECT), &utf16("Edited"));
    b2.push_marker(Marker::EndMessage);
    let buf = b2.finish();

    let report = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect("apply");
    assert_eq!(report.reads_applied, 1);
    assert_eq!(report.deletes_applied, 1);
    assert_eq!(report.changes_applied, 1);
    assert_eq!(report.absent, 0);

    let calls = calls.lock().await.clone();
    let sets: Vec<_> = calls.iter().filter(|(n, _)| n == "Email/set").collect();
    assert_eq!(sets.len(), 3, "one set per op: {calls:?}");
    assert_eq!(sets[0].1["update"]["M1"]["keywords/$seen"], true);
    assert_eq!(sets[1].1["destroy"], serde_json::json!(["M2"]));
    assert_eq!(sets[2].1["update"]["M1"]["subject"], "Edited");
}

#[tokio::test]
async fn apply_fails_closed_when_the_backend_refuses_a_change() {
    let m1 = store::message_id_from_jmap("M1");
    let (base, _) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Refuse("serverFail"),
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(m1, &[(str_tag(store::PR_SUBJECT), utf16("x"))]);
    let err = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect_err("must fail closed");
    assert!(matches!(err, FxApplyError::Incomplete(_)), "{err:?}");
}

#[tokio::test]
async fn apply_fails_closed_on_a_method_level_rejection() {
    let m1 = store::message_id_from_jmap("M1");
    let (base, _) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::MethodError,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(m1, &[(str_tag(store::PR_SUBJECT), utf16("x"))]);
    assert!(
        apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn apply_treats_not_found_as_an_already_absent_item() {
    let m1 = store::message_id_from_jmap("M1");
    let (base, calls) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::NotFound,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(m1, &[(str_tag(store::PR_SUBJECT), utf16("x"))]);
    let report = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect("notFound is the desired end state");
    assert_eq!(report.changes_applied, 0);
    assert_eq!(report.absent, 1);
    let calls = calls.lock().await.clone();
    assert_eq!(
        calls.iter().filter(|(n, _)| n == "Email/set").count(),
        1,
        "the update is attempted, then treated as absent"
    );
}

#[tokio::test]
async fn apply_refuses_a_new_message_before_acknowledging() {
    let unknown = store::message_id_from_jmap("not-in-the-collection");
    let (base, calls) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(unknown, &[(str_tag(store::PR_SUBJECT), utf16("New"))]);
    let err = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect_err("a create has no stable identity: refuse it");
    assert!(
        format!("{err}").contains("new-message upload is not supported"),
        "{err}"
    );
    let calls = calls.lock().await.clone();
    assert!(
        calls.iter().all(|(n, _)| n != "Email/set"),
        "nothing may be written: {calls:?}"
    );
}

#[tokio::test]
async fn apply_refuses_a_body_change() {
    let m1 = store::message_id_from_jmap("M1");
    let (base, calls) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(m1, &[(str_tag(store::PR_BODY), utf16("new body"))]);
    assert!(
        apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
            .await
            .is_err()
    );
    let calls = calls.lock().await.clone();
    assert!(calls.iter().all(|(n, _)| n != "Email/set"));
}

#[tokio::test]
async fn apply_refuses_a_recipient_change() {
    let m1 = store::message_id_from_jmap("M1");
    let (base, _) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, m1);
    b.push_marker(Marker::StartRecip);
    b.push_property(str_tag(store::PR_EMAIL_ADDRESS), &utf16("b@example.com"));
    b.push_marker(Marker::EndToRecip);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    assert!(
        apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn apply_moves_a_message_to_a_resolved_folder() {
    let m1 = store::message_id_from_jmap("M1");
    let dest = store::folder_id_from_backend("archive");
    let (base, calls) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(
        m1,
        &[(
            mid_tag_for(store::PR_FOLDER_ID),
            dest.to_le_bytes().to_vec(),
        )],
    );
    let report = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect("move");
    assert_eq!(report.moves_applied, 1);
    let calls = calls.lock().await.clone();
    let set = calls
        .iter()
        .find(|(n, _)| n == "Email/set")
        .expect("Email/set");
    assert_eq!(set.1["update"]["M1"]["mailboxIds/archive"], true);
    assert_eq!(
        set.1["update"]["M1"]["mailboxIds/inbox"],
        serde_json::Value::Null
    );
}

#[tokio::test]
async fn apply_move_to_an_unknown_folder_fails_closed() {
    let m1 = store::message_id_from_jmap("M1");
    let dest = store::folder_id_from_backend("no-such-folder");
    let (base, _) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(
        m1,
        &[(
            mid_tag_for(store::PR_FOLDER_ID),
            dest.to_le_bytes().to_vec(),
        )],
    );
    assert!(
        apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn apply_fails_closed_when_the_collection_cannot_be_enumerated() {
    let m1 = store::message_id_from_jmap("M1");
    let (base, _) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        true,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(m1, &[(str_tag(store::PR_SUBJECT), utf16("x"))]);
    let err = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect_err("enumeration failure must not degrade to 'absent'");
    assert!(format!("{err}").contains("enumerate"), "{err}");
}

#[tokio::test]
async fn apply_without_a_backend_fails_closed_for_mutations() {
    let m1 = store::message_id_from_jmap("M1");
    let buf = change_stream(m1, &[(str_tag(store::PR_SUBJECT), utf16("x"))]);
    assert!(
        apply_fasttransfer_upload(ctx(None, None, FolderKind::Mail), &buf)
            .await
            .is_err()
    );
    // An empty stream is a clean no-op even without a backend.
    let empty = IcsStreamBuilder::new().finish();
    assert!(
        apply_fasttransfer_upload(ctx(None, None, FolderKind::Mail), &empty)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn apply_rejects_a_non_mail_destination() {
    let m1 = store::message_id_from_jmap("M1");
    let buf = change_stream(m1, &[(str_tag(store::PR_SUBJECT), utf16("x"))]);
    assert!(
        apply_fasttransfer_upload(ctx(None, None, FolderKind::Calendar), &buf)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn apply_skips_fai_messages() {
    let m1 = store::message_id_from_jmap("F");
    let (base, calls) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::StartFaiMsg);
    pushfx_mid(&mut b, m1);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let report = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect("fai skipped");
    assert_eq!(report.fai_skipped, 1);
    let calls = calls.lock().await.clone();
    assert!(calls.iter().all(|(n, _)| n != "Email/set"));
}

#[tokio::test]
async fn apply_is_idempotent_on_an_identical_replay() {
    let m1 = store::message_id_from_jmap("M1");
    let (base, calls) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let buf = change_stream(m1, &[(str_tag(store::PR_SUBJECT), utf16("same"))]);
    let first = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect("first");
    let first_calls = calls.lock().await.clone();
    let second = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect("second");
    let all = calls.lock().await.clone();
    assert_eq!(first.changes_applied, second.changes_applied);
    // The replay issues the identical write, not a create.
    let sets: Vec<_> = all.iter().filter(|(n, _)| n == "Email/set").collect();
    assert_eq!(sets.len(), 2);
    assert_eq!(sets[0].1, sets[1].1);
    let _ = first_calls;
}

#[test]
fn parse_fails_closed_on_a_delete_without_a_resolvable_mid() {
    // A delete identified only by an ICS source key (an identity the gateway
    // does not model) must not be acknowledged as a no-op.
    let source_key_tag = ((0x65E0u32) << 16) | (T::PTYP_BINARY.to_u16() as u32);
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncDel);
    b.push_property(source_key_tag, &[1, 2, 3, 4]);
    let buf = b.finish();
    assert!(parse_fxics_upload(&buf, 0).is_err());
}

#[test]
fn parse_fails_closed_on_a_read_flag_without_a_mid() {
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncRead);
    b.push_property(bool_tag(store::PR_READ), &[0x01, 0x00]);
    let buf = b.finish();
    assert!(parse_fxics_upload(&buf, 0).is_err());
}

#[test]
fn parse_fails_closed_on_a_dangling_read_mid() {
    let mid = store::message_id_from_jmap("D");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncRead);
    pushfx_mid(&mut b, mid);
    let buf = b.finish();
    assert!(parse_fxics_upload(&buf, 0).is_err());
}

// ---- source-stream roots ([MS-OXCFXICS] §2.2.3.1.2.1.1, §2.2.4.2) ---------

/// A binary property cell: the value carries its own 2-byte COUNT in the
/// ROP-buffer context ([MS-OXCDATA] §2.11.1), and `push_property` writes the
/// payload verbatim for `PtypBinary`, so the count is supplied here.
fn pushfx_binary(b: &mut IcsStreamBuilder, tag: u32, data: &[u8]) {
    let mut v = Vec::with_capacity(data.len() + 2);
    v.extend_from_slice(&u16::try_from(data.len()).expect("fits").to_le_bytes());
    v.extend_from_slice(data);
    b.push_property(tag, &v);
}

fn ctx_src<'a>(
    jc: Option<&'a crate::jmap::JmapClient>,
    pw: Option<&'a SecretString>,
    kind: FolderKind,
    source_operation: u8,
) -> FxUploadCtx<'a> {
    FxUploadCtx {
        source_operation,
        ..ctx(jc, pw, kind)
    }
}

#[test]
fn parse_message_list_upload_collects_messages() {
    let mid = store::message_id_from_jmap("ML");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("copied"));
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let (ops, events) = parse_fxics_upload(&buf, 0x03).expect("parse");
    assert!(events > 0);
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change, got {ops:?}");
    };
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].mid(), Some(mid));
    assert!(msgs[0].from_source_stream);
    assert!(!msgs[0].fai);
    assert_eq!(msgs[0].cells.len(), 2);
}

#[test]
fn parse_message_list_marks_fai_and_recipient_subobjects() {
    let mid = store::message_id_from_jmap("ML2");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartFaiMsg);
    pushfx_mid(&mut b, mid);
    b.push_marker(Marker::StartRecip);
    b.push_property(str_tag(store::PR_EMAIL_ADDRESS), &utf16("a@example.com"));
    b.push_marker(Marker::EndToRecip);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let (ops, _) = parse_fxics_upload(&buf, 0x03).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert!(msgs[0].fai);
    assert!(msgs[0].sub_objects, "recipient block must be recorded");
    assert_eq!(msgs[0].cells.len(), 1, "only the mid is a message cell");
}

#[test]
fn parse_message_content_upload_has_no_message_wrapper() {
    let mid = store::message_id_from_jmap("MC");
    let mut b = IcsStreamBuilder::new();
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("content"));
    let buf = b.finish();

    let (ops, _) = parse_fxics_upload(&buf, 0x02).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].mid(), Some(mid));
    assert!(msgs[0].from_source_stream);
}

#[test]
fn parse_folder_content_upload_ignores_folder_props() {
    let mid = store::message_id_from_jmap("FC");
    let mut b = IcsStreamBuilder::new();
    // Folder-level propList of `folderContent`: describes the SOURCE folder,
    // so it must not land on the message.
    b.push_property(str_tag(store::PR_DISPLAY_NAME), &utf16("Inbox"));
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("inside"));
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let (ops, _) = parse_fxics_upload(&buf, 0x01).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].mid(), Some(mid));
    assert_eq!(msgs[0].cells.len(), 2, "mid + subject, no folder cells");
}

#[test]
fn parse_folder_content_rejects_subfolder_creation() {
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartSubFld);
    b.push_property(str_tag(store::PR_DISPLAY_NAME), &utf16("Child"));
    b.push_marker(Marker::EndFolder);
    let buf = b.finish();
    let err = parse_fxics_upload(&buf, 0x01).expect_err("folder create refused");
    assert!(matches!(err, FxApplyError::Incomplete(_)), "{err:?}");
}

#[test]
fn parse_top_folder_upload_is_refused() {
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartTopFld);
    b.push_property(str_tag(store::PR_DISPLAY_NAME), &utf16("New"));
    b.push_marker(Marker::EndFolder);
    let buf = b.finish();
    let err = parse_fxics_upload(&buf, 0x04).expect_err("top folder refused");
    assert!(matches!(err, FxApplyError::Incomplete(_)), "{err:?}");
}

#[test]
fn parse_rejects_meta_tag_new_fx_folder() {
    let mut b = IcsStreamBuilder::new();
    pushfx_binary(&mut b, 0x4011_0102, &[0u8; 8]);
    let buf = b.finish();
    let err = parse_fxics_upload(&buf, 0x01).expect_err("new folder refused");
    assert!(matches!(err, FxApplyError::Incomplete(_)), "{err:?}");
}

#[test]
fn parse_fx_del_prop_marks_the_message_as_a_sub_object_mutation() {
    let mid = store::message_id_from_jmap("DEL");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    // MetaTagFXDelProp: "delete these subobjects" — a content mutation.
    b.push_property(
        ((0x4016u32) << 16) | (T::PTYP_INTEGER32.to_u16() as u32),
        &0u32.to_le_bytes(),
    );
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let (ops, _) = parse_fxics_upload(&buf, 0x03).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert!(
        msgs[0].sub_objects,
        "a subobject delete must not be silently ignored"
    );
}

#[test]
fn parse_rejects_an_idset_based_read_span() {
    // §2.2.4.3.22: a read-state element names its items with
    // MetaTagIdsetRead/MetaTagIdsetUnread IDSETs, which are REPLID-based and
    // cannot name a gateway item. Acknowledging one would be a silent no-op.
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncRead);
    pushfx_binary(&mut b, 0x402D_0102, &[0, 0, 0, 0, 1, 1, 2]);
    let buf = b.finish();
    assert!(parse_fxics_upload(&buf, 0).is_err());
}

#[test]
fn parse_message_flags_uses_only_the_mf_read_bit() {
    let mid = store::message_id_from_jmap("FL");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncRead);
    pushfx_mid(&mut b, mid);
    // mfFAI (0x40) is not a read decision: the message stays unread.
    b.push_property(int32_tag(store::PR_MESSAGE_FLAGS), &0x40u32.to_le_bytes());
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    match &ops[0] {
        FxOp::Read(pairs) => assert_eq!(pairs, &vec![(mid, false)]),
        other => panic!("expected read span, got {other:?}"),
    }

    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncRead);
    pushfx_mid(&mut b, mid);
    b.push_property(int32_tag(store::PR_MESSAGE_FLAGS), &0x41u32.to_le_bytes());
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    match &ops[0] {
        FxOp::Read(pairs) => assert_eq!(pairs, &vec![(mid, true)]),
        other => panic!("expected read span, got {other:?}"),
    }
}

#[test]
fn parse_source_stream_folder_id_is_not_a_move_directive() {
    // In a `messageList`/`messageContent` root, PR_FOLDER_ID describes where
    // the message lives; reading it as an ICS move target would move the
    // message to its SOURCE folder.
    let mid = store::message_id_from_jmap("MV");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(
        int32_tag(store::PR_PARENT_FOLDER_ID),
        &0x0BADu32.to_le_bytes(),
    );
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0x03).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert!(msgs[0].from_source_stream);
    // The apply only consults a move cell for an incremental bag. The helper
    // itself refuses a folder-id cell it cannot decode instead of reporting
    // "no move", so a short-term id can never be dropped silently.
    assert_eq!(msgs[0].move_dest_mid(1), Err("move destination"));
}

#[test]
fn fx_decode_string_strips_a_single_trailing_nul() {
    // §2.2.4.1.3: the writer MAY append the terminator; a reader MUST verify
    // the trailing zero(s) before truncating.
    assert_eq!(
        fx_decode_string(T::PTYP_STRING, &[b'H', 0, b'i', 0, 0, 0]),
        Some("Hi".to_string())
    );
    assert_eq!(
        fx_decode_string(T::PTYP_STRING8, b"Hi\0"),
        Some("Hi".to_string())
    );
    // Only ONE terminator is stripped; a value that legitimately ends in a
    // NUL is otherwise unchanged.
    assert_eq!(
        fx_decode_string(T::PTYP_STRING8, b"Hi\0\0"),
        Some("Hi\0".to_string())
    );
}

#[test]
fn parse_sniffs_the_root_when_the_source_operation_is_absent() {
    let mid = store::message_id_from_jmap("SN");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    let (ops, _) = parse_fxics_upload(&buf, 0).expect("parse");
    let FxOp::Change(msgs) = &ops[0] else {
        panic!("expected change");
    };
    assert_eq!(msgs[0].mid(), Some(mid));
}

#[test]
fn parse_rejects_a_second_message_start_inside_an_open_bag() {
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, store::message_id_from_jmap("X"));
    b.push_marker(Marker::StartMessage);
    b.push_marker(Marker::EndMessage);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    assert!(parse_fxics_upload(&buf, 0x03).is_err());
}

#[test]
fn parse_rejects_incremental_markers_in_a_source_stream() {
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    b.push_marker(Marker::IncrSyncDel);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();
    assert!(parse_fxics_upload(&buf, 0x03).is_err());
}

#[tokio::test]
async fn apply_message_list_upload_patches_the_stored_message() {
    let (base, calls) = spawn_stub(
        vec![("ML1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let mid = store::message_id_from_jmap("ML1");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("from a copy"));
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let report =
        apply_fasttransfer_upload(ctx_src(Some(&jc), Some(&pw), FolderKind::Mail, 0x03), &buf)
            .await
            .expect("applied");
    assert_eq!(report.changes_applied, 1);
    let all = calls.lock().await.clone();
    let sets: Vec<_> = all.iter().filter(|(n, _)| n == "Email/set").collect();
    assert_eq!(sets.len(), 1, "exactly one write");
    assert_eq!(sets[0].1["update"]["ML1"]["subject"], "from a copy");
}

#[tokio::test]
async fn apply_message_list_create_without_a_mid_fails_closed() {
    let (base, calls) = spawn_stub(
        vec![("ML1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("brand new"));
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let err =
        apply_fasttransfer_upload(ctx_src(Some(&jc), Some(&pw), FolderKind::Mail, 0x03), &buf)
            .await
            .expect_err("a create without a gateway identity cannot be acknowledged");
    assert!(matches!(err, FxApplyError::Incomplete(_)), "{err:?}");
    let all = calls.lock().await.clone();
    assert!(
        all.iter().all(|(n, _)| n != "Email/set"),
        "nothing may be written for an unappliable create"
    );
}

#[tokio::test]
async fn apply_message_list_with_recipients_fails_closed() {
    let (base, calls) = spawn_stub(
        vec![("ML2".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let mid = store::message_id_from_jmap("ML2");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("moved"));
    b.push_marker(Marker::StartRecip);
    b.push_property(str_tag(store::PR_EMAIL_ADDRESS), &utf16("b@example.com"));
    b.push_marker(Marker::EndToRecip);
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let err =
        apply_fasttransfer_upload(ctx_src(Some(&jc), Some(&pw), FolderKind::Mail, 0x03), &buf)
            .await
            .expect_err("a recipient change is not expressible");
    assert!(matches!(err, FxApplyError::Incomplete(_)), "{err:?}");
    let all = calls.lock().await.clone();
    assert!(all.iter().all(|(n, _)| n != "Email/set"));
}

/// Spawn the stub with per-mailbox `Email/query` filtering, so a message that
/// lives in one mailbox is absent from another's enumeration.
async fn spawn_filtered_stub(
    emails: Vec<(String, Vec<String>)>,
) -> (String, Arc<Mutex<Vec<(String, serde_json::Value)>>>) {
    spawn_stub_with(emails, SetMode::Accept, false, true).await
}

#[tokio::test]
async fn apply_message_list_move_cell_is_not_a_move() {
    // A `messageList` bag describes a COPY: `PR_PARENT_FOLDER_ID` says where
    // the source message lived, so it must not be read as a move target.
    let (base, calls) = spawn_stub(
        vec![("M1".to_string(), vec!["inbox".to_string()])],
        SetMode::Accept,
        false,
    )
    .await;
    let jc = jmap_client(&base);
    let pw = password();
    let mid = store::message_id_from_jmap("M1");
    let other_folder = store::folder_id_from_backend("archive");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::StartMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(str_tag(store::PR_SUBJECT), &utf16("copied in"));
    b.push_property(
        mid_tag_for(store::PR_PARENT_FOLDER_ID),
        &other_folder.to_le_bytes(),
    );
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let report =
        apply_fasttransfer_upload(ctx_src(Some(&jc), Some(&pw), FolderKind::Mail, 0x03), &buf)
            .await
            .expect("applied");
    assert_eq!(report.changes_applied, 1);
    assert_eq!(report.moves_applied, 0);
    let all = calls.lock().await.clone();
    assert!(
        all.iter().all(|(n, _)| n != "Mailbox/query"),
        "no folder map is needed for a copy"
    );
    let sets: Vec<_> = all.iter().filter(|(n, _)| n == "Email/set").collect();
    assert_eq!(sets.len(), 1);
    let update = &sets[0].1["update"]["M1"];
    assert_eq!(update["subject"], "copied in");
    assert!(
        update.get("mailboxIds/archive").is_none(),
        "a source-stream bag must not move the message"
    );
}

#[tokio::test]
async fn apply_retried_move_is_idempotent() {
    // The first attempt moved M9 inbox -> archive and a later op failed; the
    // retry enumerates the SOURCE folder, which no longer holds M9. The move's
    // postcondition holds, so the retry must not fail (and must not re-write).
    let (base, calls) =
        spawn_filtered_stub(vec![("M9".to_string(), vec!["archive".to_string()])]).await;
    let jc = jmap_client(&base);
    let pw = password();
    let mid = store::message_id_from_jmap("M9");
    let dest = store::folder_id_from_backend("archive");
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncMessage);
    pushfx_mid(&mut b, mid);
    b.push_property(mid_tag_for(store::PR_FOLDER_ID), &dest.to_le_bytes());
    b.push_marker(Marker::EndMessage);
    let buf = b.finish();

    let report = apply_fasttransfer_upload(ctx(Some(&jc), Some(&pw), FolderKind::Mail), &buf)
        .await
        .expect("a retried move is already applied");
    let all = calls.lock().await.clone();
    assert_eq!(report.changes_applied, 1);
    assert_eq!(report.moves_applied, 1);
    assert!(
        all.iter().all(|(n, _)| n != "Email/set"),
        "the already-applied move must not be written again"
    );
}
