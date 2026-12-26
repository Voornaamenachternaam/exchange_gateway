use super::{
    AuthContext, SecretString, StatusCode, all_attrs, config_folder_key, first_attr, folder_id_el,
    handle_copy_folder, handle_create_folder, handle_delete_folder, handle_move_folder,
    handle_update_folder, raw_inner_xml,
};

#[test]
fn first_attr_extracts_id() {
    let xml = r#"<m:GetFolder xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="abc123" ChangeKey="1"/></m:FolderIds></m:GetFolder>"#;
    assert_eq!(first_attr(xml, "FolderId", "Id"), Some("abc123".into()));
    assert_eq!(first_attr(xml, "FolderId", "ChangeKey"), Some("1".into()));
    assert_eq!(first_attr(xml, "Nope", "Id"), None);
}

#[test]
fn all_attrs_scoped_to_container() {
    let xml = r#"<m:DeleteFolder xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="a"/><t:FolderId Id="b"/></m:FolderIds><t:FolderId Id="outside"/></m:DeleteFolder>"#;
    let ids = all_attrs(xml, Some("FolderIds"), "FolderId", "Id");
    assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn raw_inner_xml_extracts_fragment() {
    let body = r#"<m:SetUserConfiguration xmlns:m="m" xmlns:t="t"><m:UserConfiguration><t:UserConfigurationName Name="X"/><t:XmlData><a b="1">hi</a></t:XmlData></m:UserConfiguration></m:SetUserConfiguration>"#;
    let doc = roxmltree::Document::parse(body).unwrap();
    let uc = doc
        .descendants()
        .find(|n| n.tag_name().name() == "UserConfiguration")
        .unwrap();
    let inner = raw_inner_xml(uc, body, "XmlData").unwrap();
    assert_eq!(inner, r#"<a b="1">hi</a>"#);
}

#[test]
fn config_folder_key_defaults_to_root() {
    assert_eq!(
        config_folder_key("<m:SetUserConfiguration/>"),
        "msgfolderroot"
    );
    let with_dist = r#"<m:SetUserConfiguration xmlns:m="m" xmlns:t="t"><m:UserConfiguration><t:UserConfigurationName Name="X"><t:DistinguishedFolderId Id="Calendar"/></t:UserConfigurationName></m:UserConfiguration></m:SetUserConfiguration>"#;
    assert_eq!(config_folder_key(with_dist), "calendar");
}

#[test]
fn folder_id_element_is_wellformed() {
    let el = folder_id_el("id<>");
    assert!(el.contains("Id=\"id&lt;&gt;\""));
    assert!(el.contains("ChangeKey=\"1\""));
}

// ---- CreateFolder input validation -----------------------------------

#[tokio::test]
async fn create_folder_rejects_control_characters_in_display_name() {
    // The refusal happens BEFORE Mailbox/set: Stalwart v1.2.2+ refuses a
    // mailbox name holding a control character. `&#x7f;` (DEL) is legal XML
    // 1.0 and `char::is_control()`, so this is a reachable request.
    let (base, calls) = spawn_delete_stub(vec![json!({"id": "mb-1", "parentId": null})]).await;
    let state = state_with_mapped_folder(base).await;
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:CreateFolder xmlns:m="m" xmlns:t="t"><m:ParentFolderId><t:FolderId Id="mb-1"/></m:ParentFolderId><m:Folders><t:Folder><t:DisplayName>Pro&#x7f;jects</t:DisplayName></t:Folder></m:Folders></m:CreateFolder>"#;
    let text = body_text(handle_create_folder(&state, &auth, body).await).await;
    assert!(
        text.contains("ErrorInvalidProperty"),
        "a control character must be an invalid property: {text}"
    );
    let recorded = calls.lock().await.clone();
    let mailbox_set = recorded.iter().any(|call| {
        call.get("methodCalls")
            .and_then(|c| c.as_array())
            .is_some_and(|calls| {
                calls
                    .iter()
                    .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Mailbox/set"))
            })
    });
    assert!(
        !mailbox_set,
        "a malformed DisplayName must never reach Mailbox/set"
    );
}

// ---- DeleteFolder hard-delete mirror tests ---------------------------

use axum::routing::{get, post};
use serde_json::{Value, json};
use std::sync::Arc as StdArc;
use tokio::sync::Mutex as TokioMutex;

/// Minimal JMAP stub for the hard-delete path: a session, a `Mailbox/query`
/// that returns `mailboxes` (each `{"id","parentId"}`), a `Mailbox/get`
/// that echoes them, an empty `Email/query` (no messages to destroy), and a
/// `Mailbox/set` that reports every requested destroy as destroyed (unless
/// its id is in `refuse`, which is answered as a `notDestroyed` refusal).
async fn spawn_delete_stub(mailboxes: Vec<Value>) -> (String, StdArc<TokioMutex<Vec<Value>>>) {
    spawn_delete_stub_refusing(mailboxes, Vec::new()).await
}

/// As [`spawn_delete_stub`] but every id in `refuse` is answered with a
/// `Mailbox/set` `notDestroyed` refusal (`mailboxHasChild`), modelling a
/// mid-walk abort after some descendants were already destroyed.
async fn spawn_delete_stub_refusing(
    mailboxes: Vec<Value>,
    refuse: Vec<String>,
) -> (String, StdArc<TokioMutex<Vec<Value>>>) {
    use axum::response::Response;
    let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let session_base = base.clone();
    let mailboxes_for_api = mailboxes.clone();
    let base_calls = calls.clone();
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
                post(move |body: String| {
                    let calls = base_calls.clone();
                    let mailboxes = mailboxes_for_api.clone();
                    let refuse = refuse.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let method_calls = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let mut responses = Vec::new();
                        for call in method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let args = call.get(1).cloned().unwrap_or(Value::Null);
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let (mname, result) = match name {
                                "Mailbox/query" => {
                                    let ids: Vec<Value> = mailboxes
                                        .iter()
                                        .filter_map(|m| m.get("id").cloned())
                                        .collect();
                                    ("Mailbox/query", json!({"accountId": "a", "ids": ids}))
                                }
                                "Mailbox/get" => {
                                    ("Mailbox/get", json!({"accountId": "a", "list": mailboxes}))
                                }
                                "Email/query" => {
                                    ("Email/query", json!({"accountId": "a", "ids": [], "total": 0}))
                                }
                                // RFC 8620 §3.6.2: every invocation gets a
                                // response. The gateway batches
                                // `Email/query`+`Email/get`, and a missing
                                // `Email/get` entry is a malformed reply the
                                // client must fail closed on, so the stub
                                // answers it (an empty page: no messages to
                                // destroy).
                                "Email/get" => (
                                    "Email/get",
                                    json!({"accountId": "a", "list": [], "state": "s"}),
                                ),
                                "Mailbox/set" => {
                                    let destroy: Vec<String> = args
                                        .get("destroy")
                                        .and_then(|v| v.as_array())
                                        .map(|a| {
                                            a.iter()
                                                .filter_map(|v| v.as_str().map(str::to_string))
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let mut destroyed: Vec<String> = Vec::new();
                                    let mut not_destroyed = serde_json::Map::new();
                                    for mb in destroy {
                                        if refuse.contains(&mb) {
                                            not_destroyed.insert(
                                                mb,
                                                json!({"type": "mailboxHasChild"}),
                                            );
                                        } else {
                                            destroyed.push(mb);
                                        }
                                    }
                                    (
                                        "Mailbox/set",
                                        json!({
                                            "accountId": "a",
                                            "destroyed": destroyed,
                                            "notDestroyed": Value::Object(not_destroyed),
                                        }),
                                    )
                                }
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp =
                            json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, calls)
}

/// An EWS hard-delete of an EAS-created folder must prune its `folder_map`
/// row and journal a `folder-delete`, so EAS `FolderSync`/`GetHierarchy`
/// stop advertising it and primed devices receive its Delete.
#[tokio::test]
async fn hard_delete_prunes_eas_folder_map_and_journals() {
    let (base, _calls) = spawn_delete_stub(vec![
        json!({"id": "mb-parent", "parentId": null}),
        json!({"id": "mb-child", "parentId": "mb-parent"}),
    ])
    .await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    for (sid, name) in [("mb-parent", "Parent"), ("mb-child", "Child")] {
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: sid,
                    parent_id: "0",
                    display_name: name,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: sid,
                },
                "folder-add",
            )
            .await
            .unwrap();
    }
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-parent"/></m:FolderIds></m:DeleteFolder>"#;
    let resp = handle_delete_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("NoError"), "hard delete must succeed: {text}");
    assert!(
        state
            .storage
            .get_folder(owner, "mb-parent")
            .await
            .unwrap()
            .is_none(),
        "the parent mapping must be pruned"
    );
    assert!(
        state
            .storage
            .get_folder(owner, "mb-child")
            .await
            .unwrap()
            .is_none(),
        "the descendant mapping must be pruned"
    );
    let journal = state
        .storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .unwrap();
    let deletes: Vec<&str> = journal
        .iter()
        .filter(|r| r.op == "folder-delete")
        .map(|r| r.server_id.as_str())
        .collect();
    assert!(
        deletes.contains(&"mb-parent") && deletes.contains(&"mb-child"),
        "both destroyed mailboxes must be journaled as folder-delete: {deletes:?}"
    );
    assert!(
        state
            .storage
            .list_pending_folder_prunes(owner)
            .await
            .unwrap()
            .is_empty(),
        "a successful delete must leave no deferred-prune rows behind"
    );
}

/// A hard-delete whose JMAP mailbox ids have NO `folder_map` row (e.g. a
/// system mailbox referenced by a native id) must still succeed — the
/// mirror is a no-op, never an error.
#[tokio::test]
async fn hard_delete_without_mapping_row_journals_nothing() {
    let (base, _calls) = spawn_delete_stub(vec![json!({"id": "mb-sys", "parentId": null})]).await;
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
    let owner = "u@example.com";
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-sys"/></m:FolderIds></m:DeleteFolder>"#;
    let resp = handle_delete_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("NoError"),
        "an unmapped delete must succeed: {text}"
    );
    let journal = state
        .storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .unwrap();
    assert!(
        journal.iter().all(|r| r.op != "folder-delete"),
        "an unmapped mailbox must journal nothing"
    );
}

/// A hard-delete whose pre-destroy prune-intent record cannot be written
/// must NOT be acknowledged as success, and must NOT destroy the mailbox:
/// without a durable work list a destroyed mailbox would stay advertised by
/// EAS (a stale `folder_map` row with no `folder-delete`) and a retry —
/// rebuilding the subtree from the now-childless hierarchy — could never
/// recover its id. The record is therefore FAIL-CLOSED.
#[tokio::test]
async fn hard_delete_record_failure_is_internal_error_and_destroys_nothing() {
    let (base, calls) = spawn_delete_stub(vec![json!({"id": "mb-1", "parentId": null})]).await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Folder",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    // Close the pool so the pre-destroy prune-intent record cannot execute;
    // JMAP calls are HTTP and still succeed. The record is FAIL-CLOSED, so
    // the mailbox is NOT destroyed when its intent cannot be durably
    // recorded.
    state.storage.pool().close().await;
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:DeleteFolder>"#;
    let resp = handle_delete_folder(&state, &auth, body).await;
    assert_eq!(
        resp.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "a failed mirror write must surface as a retryable server error"
    );
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("ErrorInternalServerError"),
        "the fault must be a retryable EWS code, got: {text}"
    );
    // The fail-closed guard must have aborted BEFORE the destructive call:
    // no `Mailbox/set` destroy may have reached the backend.
    let recorded = calls.lock().await;
    assert!(
        !recorded.iter().any(|c| c["method"] == "Mailbox/set"),
        "a failed prune-intent record must not destroy the mailbox: {recorded:?}"
    );
}

/// A walk that aborts part-way (a mid-subtree `Mailbox/set` refusal) must
/// still mirror the mailboxes destroyed before the abort: they are already
/// gone from JMAP, and a retry re-queries the now-childless hierarchy so it
/// could never recover their ids — leaving their `folder_map` rows
/// advertised by EAS forever.
#[tokio::test]
async fn hard_delete_partial_failure_prunes_destroyed_descendants() {
    // Root → child; the child destroys cleanly, the root is refused
    // (`mailboxHasChild`), modelling an abort after the descendant is gone.
    let (base, _calls) = spawn_delete_stub_refusing(
        vec![
            json!({"id": "mb-root", "parentId": null}),
            json!({"id": "mb-child", "parentId": "mb-root"}),
        ],
        vec!["mb-root".to_string()],
    )
    .await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    for (sid, name) in [("mb-root", "Root"), ("mb-child", "Child")] {
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: sid,
                    parent_id: "0",
                    display_name: name,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: sid,
                },
                "folder-add",
            )
            .await
            .unwrap();
    }
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-root"/></m:FolderIds></m:DeleteFolder>"#;
    let resp = handle_delete_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("ErrorCannotDeleteObject"),
        "a refused destroy must surface as a delete error: {text}"
    );
    assert!(
        state
            .storage
            .get_folder(owner, "mb-child")
            .await
            .unwrap()
            .is_none(),
        "the destroyed descendant's mapping must be pruned on the failure path"
    );
    assert!(
        state
            .storage
            .get_folder(owner, "mb-root")
            .await
            .unwrap()
            .is_some(),
        "the refused root's mapping must be preserved"
    );
    let journal = state
        .storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .unwrap();
    assert!(
        journal
            .iter()
            .any(|r| r.op == "folder-delete" && r.server_id == "mb-child"),
        "the destroyed descendant must be journaled as folder-delete"
    );
    assert!(
        journal
            .iter()
            .all(|r| r.op != "folder-delete" || r.server_id != "mb-root"),
        "the refused root must not be journaled as deleted"
    );
}

/// Spawn a JMAP stub where the initial hierarchy walk succeeds but
/// `Mailbox/set` returns HTTP 500 (an UNKNOWN destroy outcome) and every
/// SUBSEQUENT `Mailbox/query` (the handler's reconciliation probe) also
/// returns HTTP 500, so the reconciliation cannot confirm whether the
/// mailbox still exists.
async fn spawn_delete_stub_unknown_outcome() -> String {
    use axum::response::Response;
    use std::sync::atomic::{AtomicBool, Ordering};
    let saw_set = StdArc::new(AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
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
                post(move |body: String| {
                    let saw_set = saw_set.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let name = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .and_then(|a| a.first())
                            .and_then(|c| c.get(0))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if name == "Mailbox/set" {
                            saw_set.store(true, Ordering::SeqCst);
                            return Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("backend down"))
                                .unwrap();
                        }
                        // Any `Mailbox/query` AFTER the failed destroy is the
                        // reconciliation probe: fail it (unknown outcome).
                        if name == "Mailbox/query" && saw_set.load(Ordering::SeqCst) {
                            return Response::builder()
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
                            let mname = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            let result = match mname {
                                "Mailbox/query" => json!({"accountId": "a", "ids": ["mb-1"], "total": 1}),
                                "Mailbox/get" => json!({"accountId": "a", "list": [{"id": "mb-1", "name": "Folder", "parentId": null}]}),
                                "Email/query" => json!({"accountId": "a", "ids": [], "total": 0}),
                                "Email/get" => json!({"accountId": "a", "list": []}),
                                _ => json!({"accountId": "a"}),
                            };
                            responses.push(json!([mname, result, cid]));
                        }
                        let resp = json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// When `Mailbox/set` returns an UNKNOWN outcome (transport error) and the
/// reconciliation `Mailbox/query` ALSO fails, the durable prune intent must
/// be RETAINED (not withdrawn as if the folder were confirmed present): a
/// retry can no longer rediscover a child that was in fact destroyed, so
/// dropping the intent would let EAS advertise its stale mapping forever.
#[tokio::test]
async fn hard_delete_unknown_outcome_retains_pending_intent() {
    let base = spawn_delete_stub_unknown_outcome().await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Folder",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:DeleteFolder>"#;
    let resp = handle_delete_folder(&state, &auth, body).await;
    assert_eq!(
        resp.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "an unknown destroy outcome must surface as a retryable error"
    );
    assert!(
        state
            .storage
            .list_pending_folder_prunes(owner)
            .await
            .unwrap()
            .contains(&"mb-1".to_string()),
        "an unknown outcome must RETAIN the prune intent as unresolved work"
    );
    assert!(
        state
            .storage
            .get_folder(owner, "mb-1")
            .await
            .unwrap()
            .is_some(),
        "the mapping must NOT be pruned when absence is unconfirmed"
    );
}

/// Spawn a JMAP stub that accepts a `Mailbox/set` rename of `rename_id`,
/// recording the wire calls so a test can assert the update was issued.
async fn spawn_rename_stub(rename_id: &'static str) -> (String, StdArc<TokioMutex<Vec<Value>>>) {
    use axum::response::Response;
    let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let session_base = base.clone();
    let base_calls = calls.clone();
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
                post(move |body: String| {
                    let calls = base_calls.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let method_calls = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let mut responses = Vec::new();
                        for call in method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let args = call.get(1).cloned().unwrap_or(Value::Null);
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let (mname, result) = match name {
                                "Mailbox/set" => {
                                    // Report the rename as applied.
                                    (
                                        "Mailbox/set",
                                        json!({
                                            "accountId": "a",
                                            "updated": { rename_id: Value::Null },
                                        }),
                                    )
                                }
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp =
                            json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, calls)
}

/// An EWS `UpdateFolder` rename of an EAS-created mail folder must mirror
/// the new DisplayName into `folder_map` AND journal a `folder-update`, so
/// EAS `GetHierarchy` stops advertising the old name and already-primed
/// devices receive the change.
#[tokio::test]
async fn update_folder_rename_mirrors_eas_folder_map_and_journals() {
    let (base, _calls) = spawn_rename_stub("mb-1").await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Old Name",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="mb-1"/><t:Updates><t:SetFolderField><t:Folder><t:DisplayName>New Name</t:DisplayName></t:Folder></t:SetFolderField></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#;
    let resp = handle_update_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("NoError"), "rename must succeed: {text}");
    let row = state
        .storage
        .get_folder(owner, "mb-1")
        .await
        .unwrap()
        .expect("the mapping row must survive the rename");
    assert_eq!(
        row.display_name, "New Name",
        "the mirrored DisplayName must reflect the rename"
    );
    let journal = state
        .storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .unwrap();
    assert!(
        journal
            .iter()
            .any(|r| r.op == "folder-update" && r.server_id == "mb-1"),
        "the rename must be journaled as folder-update: {:?}",
        journal
            .iter()
            .map(|r| (&r.op, &r.server_id))
            .collect::<Vec<_>>()
    );
}

/// An EWS `UpdateFolder` rename of a mailbox that has NO `folder_map` row
/// (one EAS never advertised) must succeed but journal NOTHING — the mirror
/// never fabricates an EAS-visible folder.
#[tokio::test]
async fn update_folder_rename_without_mapping_row_journals_nothing() {
    let (base, _calls) = spawn_rename_stub("mb-unmapped").await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    let owner = "u@example.com";
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="mb-unmapped"/><t:Updates><t:SetFolderField><t:Folder><t:DisplayName>Renamed</t:DisplayName></t:Folder></t:SetFolderField></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#;
    let resp = handle_update_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("NoError"), "rename must succeed: {text}");
    assert!(
        state
            .storage
            .get_folder(owner, "mb-unmapped")
            .await
            .unwrap()
            .is_none(),
        "an unmapped mailbox must not gain a folder_map row"
    );
    let journal = state
        .storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .unwrap();
    assert!(
        journal.iter().all(|r| r.op != "folder-update"),
        "an unmapped mailbox must journal no folder-update"
    );
}

/// Spawn a JMAP stub whose `Mailbox/set` reports NO update at all (the id is
/// in neither `updated` nor `notUpdated`), so `update_mailbox` returns
/// `Ok(false)`.
async fn spawn_rename_stub_unapplied() -> String {
    use axum::response::Response;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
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
                post(move |body: String| async move {
                    let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let method_calls = req
                        .get("methodCalls")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let mut responses = Vec::new();
                    for call in method_calls {
                        let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                        let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                        let result = match name {
                            // Report NO update: `updated` empty, no `notUpdated`.
                            "Mailbox/set" => json!({"accountId": "a", "updated": {}}),
                            _ => json!({"accountId": "a"}),
                        };
                        responses.push(json!([name, result, id]));
                    }
                    let resp = json!({"methodResponses": responses, "sessionState": "s"});
                    Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                        .unwrap()
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// Build an app state with a single JMAP-backed `folder_map` row
/// (`mb-1`/`Old Name`, top-level) against the given stub base.
async fn state_with_mapped_folder(base: String) -> StdArc<crate::models::AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
    storage.init_schema().await.unwrap();
    storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-1",
                parent_id: "0",
                display_name: "Old Name",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-1",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)))
}

fn update_folder_body(id: &str, name: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="{id}"/><t:Updates><t:SetFolderField><t:Folder><t:DisplayName>{name}</t:DisplayName></t:Folder></t:SetFolderField></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#
    )
}

async fn body_text(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

/// When the backend reports the rename as NOT applied, the handler must fail
/// (never mirror a name the backend never adopted) and leave `folder_map`
/// and the journal untouched.
#[tokio::test]
async fn update_folder_rename_not_applied_by_backend_does_not_mirror() {
    let base = spawn_rename_stub_unapplied().await;
    let state = state_with_mapped_folder(base).await;
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let resp = handle_update_folder(&state, &auth, &update_folder_body("mb-1", "New Name")).await;
    let text = body_text(resp).await;
    assert!(
        !text.contains("NoError"),
        "an unapplied rename must not be acknowledged as success: {text}"
    );
    let row = state
        .storage
        .get_folder("u@example.com", "mb-1")
        .await
        .unwrap()
        .expect("the mapping row must survive");
    assert_eq!(
        row.display_name, "Old Name",
        "the unapplied rename must not be mirrored into folder_map"
    );
    let journal = state
        .storage
        .list_folder_journal_since("u@example.com", 0, i64::MAX)
        .await
        .unwrap();
    assert!(
        journal.iter().all(|r| r.op != "folder-update"),
        "an unapplied rename must journal no folder-update"
    );
}

/// A rename of an EAS-visible folder to a reserved system-folder name must be
/// rejected BEFORE the backend is touched, leaving the mapping and journal
/// untouched.
#[tokio::test]
async fn update_folder_rename_to_reserved_name_rejected_before_backend() {
    let (base, calls) = spawn_rename_stub("mb-1").await;
    let state = state_with_mapped_folder(base).await;
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let resp = handle_update_folder(&state, &auth, &update_folder_body("mb-1", "Inbox")).await;
    let text = body_text(resp).await;
    assert!(
        !text.contains("NoError"),
        "a reserved-name rename must be rejected: {text}"
    );
    assert!(
        calls
            .lock()
            .await
            .iter()
            .all(|c| c["method"] != "Mailbox/set"),
        "a reserved-name rename must not reach the backend"
    );
    let row = state
        .storage
        .get_folder("u@example.com", "mb-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.display_name, "Old Name");
}

/// A rename to a name longer than the [MS-ASCMD] §6.13 64-character bound
/// must be rejected before the backend is touched.
#[tokio::test]
async fn update_folder_rename_too_long_rejected_before_backend() {
    let (base, calls) = spawn_rename_stub("mb-1").await;
    let state = state_with_mapped_folder(base).await;
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let long_name = "x".repeat(65);
    let resp = handle_update_folder(&state, &auth, &update_folder_body("mb-1", &long_name)).await;
    let text = body_text(resp).await;
    assert!(
        !text.contains("NoError"),
        "an over-length rename must be rejected: {text}"
    );
    assert!(
        calls
            .lock()
            .await
            .iter()
            .all(|c| c["method"] != "Mailbox/set"),
        "an over-length rename must not reach the backend"
    );
}

/// A rename colliding (case-insensitively) with a sibling under the same
/// parent must be rejected before the backend is touched.
#[tokio::test]
async fn update_folder_rename_sibling_collision_rejected_before_backend() {
    let (base, calls) = spawn_rename_stub("mb-1").await;
    let state = state_with_mapped_folder(base).await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-2",
                parent_id: "0",
                display_name: "Sibling",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-2",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let resp = handle_update_folder(&state, &auth, &update_folder_body("mb-1", "sibling")).await;
    let text = body_text(resp).await;
    assert!(
        !text.contains("NoError"),
        "a sibling-name collision must be rejected: {text}"
    );
    assert!(
        calls
            .lock()
            .await
            .iter()
            .all(|c| c["method"] != "Mailbox/set"),
        "a sibling-name collision must not reach the backend"
    );
}

/// An unmapped mailbox (one EAS never advertised) is renamed freely: the
/// validation applies only to EAS-visible folders.
#[tokio::test]
async fn update_folder_rename_unmapped_mailbox_allows_reserved_name() {
    let (base, calls) = spawn_rename_stub("mb-unmapped").await;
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
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let resp =
        handle_update_folder(&state, &auth, &update_folder_body("mb-unmapped", "Inbox")).await;
    let text = body_text(resp).await;
    assert!(
        text.contains("NoError"),
        "an unmapped mailbox rename must not be constrained by EAS name rules: {text}"
    );
    assert!(
        calls
            .lock()
            .await
            .iter()
            .any(|c| c["method"] == "Mailbox/set"),
        "an unmapped mailbox rename must reach the backend"
    );
}

/// A JMAP stub for `MoveFolder`: `Mailbox/query` reports the destination
/// mailbox (and, when asked for the moved mailbox's own id, its role), and
/// `Mailbox/set` reports the reparent as applied.
async fn spawn_move_stub() -> (String, StdArc<TokioMutex<Vec<Value>>>) {
    use axum::response::Response;
    let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let session_base = base.clone();
    let base_calls = calls.clone();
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
                post(move |body: String| {
                    let calls = base_calls.clone();
                    async move {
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
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let (mname, result) = match name {
                                "Mailbox/query" => (
                                    "Mailbox/query",
                                    json!({"accountId": "a", "ids": ["mb-dest"], "total": 1}),
                                ),
                                // `eas_parent_id_for_mailbox` resolves a system
                                // destination by listing mailboxes and reading the
                                // role; a user destination is resolved by the
                                // folder_map row and never reaches here.
                                "Mailbox/get" => (
                                    "Mailbox/get",
                                    json!({"accountId": "a", "list": [
                                        {"id": "mb-dest", "name": "Destination", "role": "inbox"}
                                    ]}),
                                ),
                                "Mailbox/set" => (
                                    "Mailbox/set",
                                    json!({"accountId": "a", "updated": {"mb-1": Value::Null}}),
                                ),
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp = json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, calls)
}

/// A recursive EAS `FolderDelete` walks the subtree under the per-OWNER
/// tree lock (`Storage::lock_folder_tree`) so a REPARENT cannot slip between
/// a node's membership revalidation and its destroy. The move side must
/// therefore take the SAME lock: while it is held, an EWS `MoveFolder` may
/// not touch the backend or the mirror.
#[tokio::test]
async fn move_folder_waits_for_the_folder_tree_lock() {
    let (base, calls) = spawn_move_stub().await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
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
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let tree = state.storage.lock_folder_tree(owner).await;
    let body = r#"<?xml version="1.0"?><m:MoveFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:FolderId Id="mb-dest"/></m:ToFolderId><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:MoveFolder>"#;
    let moving = {
        let state = state.clone();
        tokio::spawn(async move {
            let auth = AuthContext {
                username: "u@example.com".to_string(),
                password: SecretString::from("pw"),
            };
            handle_move_folder(&state, &auth, body).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !moving.is_finished(),
        "a reparent must wait for the tree lock a recursive delete holds"
    );
    // No MUTATING backend call may have escaped while the lock was held
    // (read-only address resolution before the lock is fine).
    assert!(
        !calls
            .lock()
            .await
            .iter()
            .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Mailbox/set")),
        "the reparent must not reach the backend while the tree lock is held"
    );
    drop(tree);
    let resp = moving.await.expect("move task");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&bytes).contains("NoError"),
        "the move completes once the tree lock is released"
    );
    let row = state.storage.get_folder(owner, "mb-1").await.unwrap();
    assert!(row.is_some(), "the mapping must survive the deferred move");
}

/// An EWS `MoveFolder` reparents the backend mailbox, but the backend move does
/// NOT touch `folder_map`: without a mirror the stored ParentId stays stale, so
/// a later rename's sibling-collision check validates against the wrong parent
/// and EAS keeps the folder under its old parent. The mirror must write the new
/// ParentId and journal a `folder-update`.
#[tokio::test]
async fn move_folder_mirrors_parent_into_eas_folder_map() {
    let (base, _calls) = spawn_move_stub().await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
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
    // The destination is another EAS-visible (mapped) folder, so its EAS
    // ParentId IS its mailbox id.
    storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-dest",
                parent_id: "0",
                display_name: "Archive",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-dest",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:MoveFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:FolderId Id="mb-dest"/></m:ToFolderId><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:MoveFolder>"#;
    let resp = handle_move_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("NoError"), "move must succeed: {text}");
    let row = state
        .storage
        .get_folder(owner, "mb-1")
        .await
        .unwrap()
        .expect("the mapping row must survive the move");
    assert_eq!(
        row.parent_id, "mb-dest",
        "the mirrored ParentId must reflect the new parent"
    );
    assert_eq!(
        row.display_name, "Projects",
        "the move must not touch the display name"
    );
    let journal = state
        .storage
        .list_folder_journal_since(owner, 0, i64::MAX)
        .await
        .unwrap();
    assert!(
        journal
            .iter()
            .any(|r| r.op == "folder-update" && r.server_id == "mb-1"),
        "the reparent must be journaled as folder-update: {:?}",
        journal
            .iter()
            .map(|r| (&r.op, &r.server_id))
            .collect::<Vec<_>>()
    );
}

/// A JMAP stub for `MoveFolder` whose backend move (`Mailbox/set`) succeeds
/// but whose subsequent mailbox-listing lookup (the `Mailbox/get` behind
/// `query_mailboxes`) fails with HTTP 500. This models a transient outage
/// striking between the reparent and the ParentId mirror.
async fn spawn_move_stub_failing_parent_lookup() -> (String, StdArc<TokioMutex<Vec<Value>>>) {
    use axum::response::Response;
    let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let session_base = base.clone();
    let base_calls = calls.clone();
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
                post(move |body: String| {
                    let calls = base_calls.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let method_calls = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        for call in &method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let args = call.get(1).cloned().unwrap_or(Value::Null);
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                        }
                        // The mailbox-listing lookup fails; the move itself does not.
                        if method_calls
                            .iter()
                            .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Mailbox/get"))
                        {
                            return Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("backend down"))
                                .unwrap();
                        }
                        let mut responses = Vec::new();
                        for call in method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            let (mname, result) = match name {
                                "Mailbox/set" => (
                                    "Mailbox/set",
                                    json!({"accountId": "a", "updated": {"mb-1": Value::Null}}),
                                ),
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp = json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, calls)
}

/// A `MoveFolder` whose destination EAS `ParentId` cannot be resolved (the
/// mailbox lookup fails transiently) must NOT be applied at all: proceeding
/// would change the backend parent while the EAS `ParentId` stayed stale, so
/// EAS would keep advertising the folder under its old parent. The
/// destination is resolved BEFORE the backend move, so the failure is
/// answered with a retryable error, the backend is left untouched, and the
/// mapping row is unchanged.
#[tokio::test]
async fn move_folder_parent_lookup_failure_is_not_acknowledged() {
    let (base, calls) = spawn_move_stub_failing_parent_lookup().await;
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .unwrap();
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
    let cfg = crate::config::Config {
        jmap_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
    let auth = AuthContext {
        username: owner.to_string(),
        password: SecretString::from("pw"),
    };
    // The destination is a mailbox EAS never advertised (no `folder_map`
    // row), so resolving its EAS ParentId requires the mailbox listing that
    // fails here.
    let body = r#"<?xml version="1.0"?><m:MoveFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:FolderId Id="mb-foreign"/></m:ToFolderId><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:MoveFolder>"#;
    let resp = handle_move_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    // The destination is resolved BEFORE the backend move, so an unresolved
    // ParentId rejects the move up front: the backend reparent must NOT have
    // run, and the move must be retryable rather than acknowledged with a
    // stale ParentId.
    assert!(
        !calls
            .lock()
            .await
            .iter()
            .any(|c| c.get("method").and_then(|v| v.as_str()) == Some("Mailbox/set")),
        "an unresolved destination must reject the move BEFORE the backend Mailbox/set"
    );
    assert!(
        text.contains("ErrorInternalServerError"),
        "the move must fail with a retryable ErrorInternalServerError: {text}"
    );
    assert!(
        !text.contains("NoError"),
        "an unresolved parent mirror must not be acknowledged: {text}"
    );
    let row = state
        .storage
        .get_folder(owner, "mb-1")
        .await
        .unwrap()
        .expect("the mapping row must survive");
    assert_eq!(
        row.parent_id, "0",
        "a failed parent resolution must not write a stale/incorrect ParentId"
    );
}

/// C3: `CopyFolder` lists the account's mailboxes ONCE for the whole
/// operation — the destination resolution, every source resolution and the
/// recursive copy all read that one listing.
///
/// The request names a distinguished destination plus two sources (one with
/// a child), which the per-level implementation answered with four
/// `Mailbox/query` calls (one role lookup + one listing per recursion
/// level). It must now be exactly one, and the response must still carry
/// one `FolderId` per requested folder in REQUEST order.
#[tokio::test]
async fn copy_folder_lists_mailboxes_once_per_operation() {
    use axum::response::Response;
    use serde_json::{Value, json};

    let mailboxes = vec![
        json!({"id": "mbx-inbox", "name": "Inbox", "parentId": null, "role": "inbox"}),
        json!({"id": "src-1", "name": "Projects", "parentId": null, "role": null}),
        json!({"id": "src-1-child", "name": "Sub", "parentId": "src-1", "role": null}),
        json!({"id": "src-2", "name": "Notes", "parentId": null, "role": null}),
    ];
    let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let created_counter = StdArc::new(std::sync::atomic::AtomicUsize::new(0));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let session_base = base.clone();
    let api_calls = calls.clone();
    let api_mailboxes = mailboxes.clone();
    let api_created = created_counter.clone();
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
                post(move |body: String| {
                    let calls = api_calls.clone();
                    let mailboxes = api_mailboxes.clone();
                    let created = api_created.clone();
                    async move {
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
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let result = match name {
                                "Mailbox/query" => {
                                    let ids: Vec<Value> =
                                        mailboxes.iter().filter_map(|m| m.get("id").cloned()).collect();
                                    json!({"accountId": "a", "ids": ids, "total": ids.len()})
                                }
                                "Mailbox/get" => json!({"accountId": "a", "list": mailboxes}),
                                "Mailbox/set" => {
                                    let mut created_map = serde_json::Map::new();
                                    if let Some(create) = args.get("create").and_then(|v| v.as_object()) {
                                        for key in create.keys() {
                                            let n = created
                                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                            created_map.insert(
                                                key.clone(),
                                                json!({"id": format!("new-{n}")}),
                                            );
                                        }
                                    }
                                    json!({"accountId": "a", "created": created_map})
                                }
                                "Email/query" => json!({"accountId": "a", "ids": [], "total": 0}),
                                "Email/get" => json!({"accountId": "a", "list": []}),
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
                }),
            );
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
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    // Destination: distinguished Inbox. Sources: src-2 FIRST, then src-1
    // (which has a child) — request order must survive.
    let body = r#"<?xml version="1.0"?><m:CopyFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:DistinguishedFolderId Id="inbox"/></m:ToFolderId><m:FolderIds><t:FolderId Id="src-2"/><t:FolderId Id="src-1"/></m:FolderIds></m:CopyFolder>"#;
    let resp = handle_copy_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);

    let calls = calls.lock().await.clone();
    let mailbox_queries = calls
        .iter()
        .filter(|c| c.get("method").and_then(|m| m.as_str()) == Some("Mailbox/query"))
        .count();
    assert_eq!(
        mailbox_queries, 1,
        "the whole CopyFolder must list the mailboxes ONCE: {calls:?}"
    );
    assert!(text.contains("NoError"), "copy must succeed: {text}");

    // One FolderId per requested folder, in request order: the first copy
    // is `src-2` (Notes), the second is `src-1` (Projects).
    let folders_at = text.find("<m:Folders>").expect("Folders element");
    let folders = &text[folders_at..];
    let first = folders.find("new-0").expect("first copy rendered");
    let second = folders.find("new-1").expect("second copy rendered");
    assert!(
        first < second,
        "FolderIds must follow the request order: {folders}"
    );

    // Four mailboxes created: src-2's copy, then src-1's copy + its child.
    let creates: Vec<&Value> = calls
        .iter()
        .filter(|c| c.get("method").and_then(|m| m.as_str()) == Some("Mailbox/set"))
        .collect();
    assert_eq!(creates.len(), 3, "one create per copied folder: {calls:?}");
}

#[tokio::test]
async fn update_folder_without_display_name_is_invalid_property() {
    // A SetFolderField without a DisplayName is a client error, not a
    // panic path: the handler must answer ErrorInvalidProperty.
    let (base, _calls) = spawn_rename_stub("mb-1").await;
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
    let auth = AuthContext {
        username: "u@example.com".to_string(),
        password: SecretString::from("pw"),
    };
    let body = r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="mb-1"/><t:Updates></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#;
    let resp = handle_update_folder(&state, &auth, body).await;
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("ErrorInvalidProperty"),
        "missing DisplayName must be rejected: {text}"
    );
}
