use super::{
    AppState, FolderBackend, FolderMutationResult, FolderRow, FolderSyncKeyVerdict,
    backend_for_type, caldav_collection_for, caldav_components_for_type, create_caldav_folder,
    create_folder, create_mail_folder, delete_folder, folder_is_within_subtree,
    folder_mutation_server_error_response, folder_sync_key_matches, folder_wire_tuple,
    invalid_folder_sync_key_response, is_creatable_folder_type, is_default_folder_type,
    is_system_folder_id, is_unsupported_folder_type, reconcile_deferred_folder_prunes,
    render_create_response, render_status_response, rotate_hierarchy_sync_key,
    sanitize_collection_name, update_folder,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use std::sync::Arc as StdArc;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex as TokioMutex;

/// A stub that answers both the JMAP surface the mail-folder path uses and
/// the CalDAV surface the calendar-family path uses. Every request is
/// recorded so tests can assert on the exact wire calls.
#[derive(Clone)]
struct Ctl {
    base: String,
    jmap_calls: StdArc<TokioMutex<Vec<Value>>>,
    dav_calls: StdArc<TokioMutex<Vec<(String, String)>>>,
    /// Scripts the `Mailbox/set destroy` reply so the outcome mapping can be
    /// exercised: `None` = success, `Some("notfound")` = `notDestroyed`
    /// `notFound`, `Some("refused")` = `notDestroyed` `mailboxHasChild`,
    /// `Some("error")` = a method-level `error` response.
    destroy_mode: Option<String>,
    /// When non-zero, each `Mailbox/set destroy` call increments this counter
    /// and cycles through outcomes [success, refused, error], so concurrent
    /// `delete_folder` calls observe mixed backend outcomes. This exercises
    /// the race where a `Refused` outcome must not clear a pending prune
    /// intent that an earlier in-flight destroy may still need.
    destroy_variety: StdArc<std::sync::atomic::AtomicU16>,
    /// The HTTP status the CalDAV stub answers `MKCALENDAR` with (201 by
    /// default; 405 models a collection that already exists). Atomic so a
    /// test can flip the status between calls to simulate a lost response
    /// (first MKCALENDAR returns 201, the retry sees 405).
    mkcalendar_status: StdArc<std::sync::atomic::AtomicU16>,
    /// Body the CalDAV stub answers `PROPFIND` with (207). `None` keeps the
    /// empty-200 default, which models an empty home.
    propfind_body: Option<String>,
    /// Status the CalDAV stub answers `GET` with. `None` keeps the 200
    /// default (a collection that exists); `Some(404)` models a collection
    /// that vanished between the MKCALENDAR 405 and the verification read.
    get_status: Option<u16>,
    /// When set, the stub closes the storage pool while answering
    /// `MKCALENDAR` (before returning 201), so the caller observes a
    /// committed collection whose mapping write cannot execute. Filled in
    /// after `AppState` exists (the stub is built first).
    pool_closer: Option<StdArc<tokio::sync::OnceCell<StdArc<AppState>>>>,
}

async fn spawn_backend_stub() -> (
    StdArc<AppState>,
    StdArc<TokioMutex<Vec<Value>>>,
    StdArc<TokioMutex<Vec<(String, String)>>>,
) {
    spawn_backend_stub_with(None).await
}

/// As [`spawn_backend_stub_with`] but ENABLES the mixed `Mailbox/set
/// destroy` cycle (success / refused / error) across calls, exercising the
/// concurrent-delete race on pending prune intents.
async fn spawn_backend_stub_varied() -> (
    StdArc<AppState>,
    StdArc<TokioMutex<Vec<Value>>>,
    StdArc<TokioMutex<Vec<(String, String)>>>,
) {
    spawn_backend_stub_full(None, 201, 1).await
}

/// As [`spawn_backend_stub`] but scripts the `Mailbox/set destroy` reply
/// (see [`Ctl::destroy_mode`]).
async fn spawn_backend_stub_with(
    destroy_mode: Option<&str>,
) -> (
    StdArc<AppState>,
    StdArc<TokioMutex<Vec<Value>>>,
    StdArc<TokioMutex<Vec<(String, String)>>>,
) {
    spawn_backend_stub_full(destroy_mode, 201, 0).await
}

/// As [`spawn_backend_stub_with`] but also scripts the `MKCALENDAR` status
/// (405 models a collection that already exists).
async fn spawn_backend_stub_full(
    destroy_mode: Option<&str>,
    mkcalendar_status: u16,
    destroy_variety_start: u16,
) -> (
    StdArc<AppState>,
    StdArc<TokioMutex<Vec<Value>>>,
    StdArc<TokioMutex<Vec<(String, String)>>>,
) {
    spawn_backend_stub_ext(destroy_mode, mkcalendar_status, destroy_variety_start, None).await
}

/// As [`spawn_backend_stub_full`] but also scripts the CalDAV `PROPFIND`
/// multistatus body, so the folder-hierarchy reconciliation can be driven
/// against a real discovered collection list.
async fn spawn_backend_stub_ext(
    destroy_mode: Option<&str>,
    mkcalendar_status: u16,
    destroy_variety_start: u16,
    propfind_body: Option<String>,
) -> (
    StdArc<AppState>,
    StdArc<TokioMutex<Vec<Value>>>,
    StdArc<TokioMutex<Vec<(String, String)>>>,
) {
    spawn_backend_stub_get_status(
        destroy_mode,
        mkcalendar_status,
        destroy_variety_start,
        propfind_body,
        None,
    )
    .await
}

/// As [`spawn_backend_stub_ext`] but also scripts the CalDAV `GET` status
/// (`Some(404)` models a collection that is verifiably absent).
async fn spawn_backend_stub_get_status(
    destroy_mode: Option<&str>,
    mkcalendar_status: u16,
    destroy_variety_start: u16,
    propfind_body: Option<String>,
    get_status: Option<u16>,
) -> (
    StdArc<AppState>,
    StdArc<TokioMutex<Vec<Value>>>,
    StdArc<TokioMutex<Vec<(String, String)>>>,
) {
    spawn_backend_stub_pool_closer(
        destroy_mode,
        mkcalendar_status,
        destroy_variety_start,
        propfind_body,
        get_status,
        None,
    )
    .await
}

/// As [`spawn_backend_stub_get_status`] but optionally hands back the cell
/// the caller fills with the `AppState` so the stub can close the storage
/// pool while answering `MKCALENDAR`.
async fn spawn_backend_stub_pool_closer(
    destroy_mode: Option<&str>,
    mkcalendar_status: u16,
    destroy_variety_start: u16,
    propfind_body: Option<String>,
    get_status: Option<u16>,
    pool_closer: Option<StdArc<tokio::sync::OnceCell<StdArc<AppState>>>>,
) -> (
    StdArc<AppState>,
    StdArc<TokioMutex<Vec<Value>>>,
    StdArc<TokioMutex<Vec<(String, String)>>>,
) {
    use axum::response::Response;
    use axum::routing::{any, get, post};
    use std::sync::atomic::AtomicU16;

    let destroy_mode = destroy_mode.map(str::to_string);
    let jmap_calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let dav_calls: StdArc<TokioMutex<Vec<(String, String)>>> =
        StdArc::new(TokioMutex::new(Vec::new()));
    let destroy_variety = StdArc::new(AtomicU16::new(destroy_variety_start));
    let mkcalendar_status = StdArc::new(AtomicU16::new(mkcalendar_status));

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        axum::Json(json!({
            // apiUrl equal to the configured base keeps the client from
            // rewriting it; the client POSTs to the base origin.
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

    async fn api(axum::Extension(ctl): axum::Extension<Ctl>, body: String) -> Response {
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
            ctl.jmap_calls
                .lock()
                .await
                .push(json!({"method": name, "args": args.clone()}));
            let (mname, result) = match name {
                "Mailbox/query" => {
                    let role = args
                        .get("filter")
                        .and_then(|f| f.get("role"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let ids: Vec<&str> = match role {
                        "inbox" => vec!["mb-inbox"],
                        "sent" => vec!["mb-sent"],
                        "drafts" => vec!["mb-drafts"],
                        "trash" => vec!["mb-trash"],
                        "junk" => vec!["mb-junk"],
                        _ => vec![],
                    };
                    ("Mailbox/query", json!({"accountId": "a", "ids": ids}))
                }
                // RFC 8620 §5.1: a `Mailbox/get` for the ids the query
                // returned. The descendant walk needs a usable `list` (a
                // missing one is a hierarchy read failure), and every
                // mailbox it names is a root-level folder here.
                "Mailbox/get" => {
                    let ids: Vec<String> = args
                        .get("ids")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let list: Vec<Value> = ids
                        .iter()
                        .map(|id| {
                            json!({
                                "id": id,
                                "name": id,
                                "parentId": null,
                                "role": null,
                                "totalEmails": 0,
                                "unreadEmails": 0,
                            })
                        })
                        .collect();
                    (
                        "Mailbox/get",
                        json!({"accountId": "a", "list": list, "state": "s"}),
                    )
                }
                "Mailbox/set" => {
                    if let Some(create) = args.get("create").and_then(|v| v.as_object()) {
                        let created: serde_json::Map<String, Value> = create
                            .keys()
                            .map(|k| (k.clone(), json!({"id": "mb-new"})))
                            .collect();
                        (
                            "Mailbox/set",
                            json!({"accountId": "a", "created": Value::Object(created)}),
                        )
                    } else if let Some(update) = args.get("update").and_then(|v| v.as_object()) {
                        let updated: serde_json::Map<String, Value> =
                            update.keys().map(|k| (k.clone(), json!(null))).collect();
                        (
                            "Mailbox/set",
                            json!({"accountId": "a", "updated": Value::Object(updated)}),
                        )
                    } else if let Some(destroy) = args.get("destroy").and_then(|v| v.as_array()) {
                        // When `destroy_variety` is set, cycle outcomes
                        // [success, refused, error] so concurrent
                        // `delete_folder` calls observe mixed results.
                        if ctl.destroy_variety.load(Ordering::Relaxed) != 0 {
                            let n = ctl.destroy_variety.fetch_add(1, Ordering::Relaxed) % 3;
                            // Record which outcome this call served so a
                            // test can prove the mixed cycle ran.
                            let outcome = match n {
                                0 => "destroyed",
                                1 => "refused",
                                _ => "error",
                            };
                            ctl.jmap_calls.lock().await.push(json!({
                                "method": "stub-destroy-outcome",
                                "args": { "outcome": outcome }
                            }));
                            match n {
                                0 => (
                                    "Mailbox/set",
                                    json!({"accountId": "a", "destroyed": destroy}),
                                ),
                                1 => {
                                    let nd: serde_json::Map<String, Value> = destroy
                                        .iter()
                                        .filter_map(|v| v.as_str())
                                        .map(|id| {
                                            (id.to_string(), json!({"type": "mailboxHasChild"}))
                                        })
                                        .collect();
                                    ("Mailbox/set", json!({"accountId": "a", "notDestroyed": nd}))
                                }
                                _ => (
                                    "error",
                                    json!({"type": "serverFail", "description": "scripted"}),
                                ),
                            }
                        } else {
                            match ctl.destroy_mode.as_deref() {
                                None => (
                                    "Mailbox/set",
                                    json!({"accountId": "a", "destroyed": destroy}),
                                ),
                                Some("notfound") => {
                                    let nd: serde_json::Map<String, Value> = destroy
                                        .iter()
                                        .filter_map(|v| v.as_str())
                                        .map(|id| (id.to_string(), json!({"type": "notFound"})))
                                        .collect();
                                    ("Mailbox/set", json!({"accountId": "a", "notDestroyed": nd}))
                                }
                                Some("refused") => {
                                    let nd: serde_json::Map<String, Value> = destroy
                                        .iter()
                                        .filter_map(|v| v.as_str())
                                        .map(|id| {
                                            (id.to_string(), json!({"type": "mailboxHasChild"}))
                                        })
                                        .collect();
                                    ("Mailbox/set", json!({"accountId": "a", "notDestroyed": nd}))
                                }
                                Some(_) => (
                                    "error",
                                    json!({"type": "serverFail", "description": "scripted"}),
                                ),
                            }
                        }
                    } else {
                        ("Mailbox/set", json!({"accountId": "a"}))
                    }
                }
                _ => (name, json!({"accountId": "a"})),
            };
            responses.push(json!([mname, result, call_id]));
        }
        let resp = json!({"methodResponses": responses, "sessionState": "s"});
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
            .unwrap()
    }

    /// A Depth:0 PROPFIND multistatus for the collection at `path`: a
    /// calendar collection whose display name is the path's last segment
    /// (percent-decoded), i.e. the collection this gateway's own
    /// `MKCALENDAR` would have created for that name.
    fn collection_props_body(path: &str) -> String {
        let segment = path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let name = percent_encoding::percent_decode_str(segment)
            .decode_utf8_lossy()
            .to_string();
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>{path}</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>{name}</D:displayname>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
        )
    }

    /// Catch-all for the CalDAV surface (MKCALENDAR/DELETE/PROPPATCH/PROPFIND).
    async fn dav(
        axum::Extension(ctl): axum::Extension<Ctl>,
        method: axum::http::Method,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
    ) -> Response {
        ctl.dav_calls
            .lock()
            .await
            .push((method.as_str().to_string(), uri.path().to_string()));
        if method.as_str() == "MKCALENDAR"
            && let Some(cell) = ctl.pool_closer.as_ref()
            && let Some(app) = cell.get()
        {
            app.storage.pool().close().await;
        }
        let depth = headers
            .get("depth")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let status = match method.as_str() {
            "MKCALENDAR" => ctl
                .mkcalendar_status
                .load(std::sync::atomic::Ordering::Relaxed),
            // `get_status` scripts the collection-probe outcome: the
            // Depth:0 PROPFIND a lost-response replay issues (`Some(404)`
            // models a collection that vanished between the 405 and the
            // verification read).
            "PROPFIND" => ctl.get_status.unwrap_or(207),
            "GET" => ctl.get_status.unwrap_or(200),
            _ => 200,
        };
        let body = match method.as_str() {
            "PROPFIND" => match ctl.propfind_body.as_deref() {
                Some(xml) => axum::body::Body::from(xml.to_string()),
                // A Depth:1 listing with no scripted body stays empty (an
                // empty home); a Depth:0 probe describes the collection.
                None if depth == "0" => axum::body::Body::from(collection_props_body(uri.path())),
                None => axum::body::Body::empty(),
            },
            _ => axum::body::Body::empty(),
        };
        Response::builder().status(status).body(body).unwrap()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let ctl = Ctl {
        base: base.clone(),
        jmap_calls: jmap_calls.clone(),
        dav_calls: dav_calls.clone(),
        destroy_mode,
        destroy_variety,
        mkcalendar_status,
        propfind_body,
        get_status,
        pool_closer,
    };
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .fallback(any(dav))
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
        caldav_base: base.clone(),
        carddav_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    (state, jmap_calls, dav_calls)
}

/// A `Mailbox/get` failure during the descendant walk must ABORT the
/// destructive command with the retryable Status 6: without the
/// authoritative hierarchy the walk cannot tell a sub-folder that another
/// client moved out of the subtree (destroying it would delete it), so it
/// must not degrade to the stale mirror.
#[tokio::test]
async fn delete_folder_fails_closed_when_hierarchy_read_fails() {
    use axum::response::Response;
    use axum::routing::{get, post};

    let jmap_calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let calls_for_stub = jmap_calls.clone();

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
            "capabilities": {}
        }))
    }

    async fn api(body: String, calls: StdArc<TokioMutex<Vec<Value>>>) -> Response {
        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let mut responses = Vec::new();
        for call in req
            .get("methodCalls")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default()
        {
            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
            let call_id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            calls.lock().await.push(json!({"method": name}));
            let result = match name {
                // Enumerate one mailbox so `Mailbox/get` (which fails) is
                // actually reached.
                "Mailbox/query" => json!({"accountId": "a", "ids": ["mb-x"], "total": 1}),
                "Mailbox/get" => {
                    json!({"accountId": "a", "notFound": ["mb-x"]})
                }
                _ => json!({"accountId": "a"}),
            };
            responses.push(json!([name, result, call_id]));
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
    let base_for_stub = base.clone();
    let app = axum::Router::new()
        .route("/session", get(session))
        .route(
            "/",
            post(move |body: String| api(body, calls_for_stub.clone())),
        )
        .layer(axum::Extension(base_for_stub));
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
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-x",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-x",
            },
            "folder-add",
        )
        .await
        .unwrap();

    let r = delete_folder(&state, "u@example.com", &pw(), "mb-x").await;
    assert_eq!(r.status, 6, "a hierarchy read failure must be retryable");
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-x")
            .await
            .unwrap()
            .is_some(),
        "nothing may be destroyed or pruned when the walk cannot be completed"
    );
    let methods = jmap_methods(&jmap_calls).await;
    assert!(
        !methods.iter().any(|m| m == "Mailbox/set"),
        "no destructive call may be issued: {methods:?}"
    );
}

async fn jmap_methods(calls: &StdArc<TokioMutex<Vec<Value>>>) -> Vec<String> {
    calls
        .lock()
        .await
        .iter()
        .filter_map(|c| c.get("method").and_then(|m| m.as_str()).map(String::from))
        .collect()
}

async fn last_call_args(calls: &StdArc<TokioMutex<Vec<Value>>>, method: &str) -> Value {
    calls
        .lock()
        .await
        .iter()
        .rev()
        .find(|c| c.get("method").and_then(|m| m.as_str()) == Some(method))
        .and_then(|c| c.get("args").cloned())
        .unwrap_or(Value::Null)
}

fn pw() -> SecretString {
    SecretString::from("pw")
}

// ---- pure classification helpers -----------------------------------

#[test]
fn default_folder_types_are_reserved() {
    for t in [2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 19] {
        assert!(is_default_folder_type(t), "type {t} must be a default type");
    }
    for t in [1, 12, 13, 14, 15, 16, 17, 18] {
        assert!(
            !is_default_folder_type(t),
            "type {t} must be user-creatable"
        );
    }
}

#[test]
fn backend_selection_matches_content_family() {
    assert_eq!(backend_for_type(13), FolderBackend::Caldav);
    assert_eq!(backend_for_type(1), FolderBackend::Jmap);
    assert_eq!(backend_for_type(12), FolderBackend::Jmap);
    // Types 14–17 are rejected by `is_unsupported_folder_type` before this
    // mapping is consulted; any value it still sees is a mail folder.
    for t in [14, 15, 16, 17] {
        assert!(
            is_unsupported_folder_type(t),
            "Type {t} must be rejected before backend selection"
        );
    }
}

#[test]
fn caldav_component_sets_are_correct() {
    // Only Type 13 is a creatable CalDAV collection.
    assert_eq!(caldav_components_for_type(13), Some(&["VEVENT"][..]));
    // Contacts (CardDAV) and Tasks/Notes/Journal (gateway-local) are not
    // creatable CalDAV collections, and mail is not a CalDAV collection.
    for t in [12, 14, 15, 16, 17] {
        assert_eq!(
            caldav_components_for_type(t),
            None,
            "Type {t} must not map to a CalDAV component set"
        );
    }
}

#[test]
fn system_folder_ids_are_reserved() {
    for id in ["1", "2", "3", "4", "5", "6", "7", "8", "10", "12"] {
        assert!(is_system_folder_id(id), "{id} must be reserved");
    }
    assert!(!is_system_folder_id("mb-abc"));
    assert!(!is_system_folder_id("9"));
}

#[test]
fn collection_name_sanitizes_path_separators_and_controls() {
    assert_eq!(sanitize_collection_name("My/Folder"), "My_Folder");
    assert_eq!(sanitize_collection_name("a\\b"), "a_b");
    assert_eq!(sanitize_collection_name("  ..hidden..  "), "hidden");
    assert_eq!(sanitize_collection_name("Tab\there"), "Tab_here");
    assert_eq!(sanitize_collection_name("   "), "");
    assert_eq!(sanitize_collection_name("Side Project"), "Side Project");
}

/// `.` and `..` cannot survive the dot-trimming, so they can never form a
/// CalDAV path segment that walks out of the calendar home; both are
/// rejected as an unusable name instead of being joined into an href.
#[test]
fn dot_only_collection_names_are_rejected() {
    for name in [".", "..", "...", " . "] {
        assert_eq!(sanitize_collection_name(name), "", "{name:?}");
        assert!(
            caldav_collection_for("", "u@example.com", name, 13).is_none(),
            "{name:?} must not yield a collection"
        );
    }
}

// ---- wire rendering -------------------------------------------------

#[test]
fn create_response_renders_status_synckey_serverid_in_order() {
    let result = FolderMutationResult::created("mb-new".to_string());
    let xml = render_create_response(&result, "key-1");
    assert!(
        xml.contains("<Status>1</Status><SyncKey>key-1</SyncKey><ServerId>mb-new</ServerId>"),
        "unexpected create response: {xml}"
    );
    assert!(xml.contains(r#"xmlns="FolderHierarchy:""#));
    // A failure omits ServerId entirely.
    let fail = FolderMutationResult::status(6);
    let xml = render_create_response(&fail, "key-1");
    assert!(xml.contains("<Status>6</Status>"));
    assert!(
        !xml.contains("<ServerId>"),
        "failed create must not carry a ServerId: {xml}"
    );
}

#[test]
fn status_response_renders_status_then_synckey() {
    let xml = render_status_response("FolderDelete", &FolderMutationResult::status(1), "k");
    assert!(xml.contains("<FolderDelete"));
    assert!(xml.contains("<Status>1</Status><SyncKey>k</SyncKey>"));
    assert!(xml.contains("</FolderDelete>"));
    // §2.2.3.181.1: a FAILED mutation MUST NOT carry a SyncKey.
    let fail = render_status_response("FolderDelete", &FolderMutationResult::status(6), "k");
    assert!(fail.contains("<Status>6</Status>"), "{fail}");
    assert!(
        !fail.contains("<SyncKey>"),
        "a failed mutation must omit SyncKey: {fail}"
    );
}

#[test]
fn invalid_sync_key_response_omits_synckey() {
    // §2.2.3.181.1: a failed mutation (Status 9) MUST NOT carry a SyncKey.
    let xml = invalid_folder_sync_key_response("FolderUpdate");
    assert!(xml.contains("<Status>9</Status>"), "{xml}");
    assert!(
        !xml.contains("<SyncKey>"),
        "a Status 9 mutation response must omit SyncKey: {xml}"
    );
}

#[test]
fn folder_wire_tuple_carries_serverid_parent_name_type() {
    let row = FolderRow {
        server_id: "mb-x".into(),
        parent_id: "2".into(),
        display_name: "Projects".into(),
        folder_type: 12,
        backend_kind: "jmap".into(),
        backend_id: "mb-x".into(),
    };
    assert_eq!(
        folder_wire_tuple(&row),
        ("mb-x".into(), "2".into(), "Projects".into(), 12)
    );
}

/// The folder-command responses are rooted on the FolderHierarchy code
/// page, so every unqualified child must encode and decode unchanged
/// (AUDIT.md §11 root-page rule) — a bare `<ServerId>` inside a
/// FolderHierarchy document must not fail WBXML encoding.
#[test]
fn folder_responses_roundtrip_through_wbxml() {
    let wbxml = crate::wbxml::Wbxml::new();
    let created = render_create_response(
        &FolderMutationResult::created("mb-12345".to_string()),
        "sync-key-1",
    );
    let encoded = wbxml.encode(&created).expect("create response must encode");
    let decoded = wbxml.decode(&encoded).expect("create response must decode");
    assert!(decoded.contains("<Status>1</Status>"), "{decoded}");
    assert!(
        decoded.contains("<SyncKey>sync-key-1</SyncKey>"),
        "{decoded}"
    );
    assert!(
        decoded.contains("<ServerId>mb-12345</ServerId>"),
        "{decoded}"
    );

    let deleted = render_status_response("FolderDelete", &FolderMutationResult::status(1), "k");
    let encoded = wbxml.encode(&deleted).expect("delete response must encode");
    let decoded = wbxml.decode(&encoded).expect("delete response must decode");
    assert!(decoded.contains("<Status>1</Status>"), "{decoded}");
}

// ---- FolderCreate ---------------------------------------------------

#[tokio::test]
async fn create_rejects_default_type_with_status_10() {
    let (state, calls, _) = spawn_backend_stub().await;
    let r = create_folder(&state, "u@example.com", &pw(), "0", "Inbox2", 2).await;
    assert_eq!(r.status, 10);
    assert!(
        jmap_methods(&calls).await.is_empty(),
        "a malformed create must not touch the backend"
    );
}

#[tokio::test]
async fn create_rejects_control_characters_with_status_10() {
    let (state, calls, _) = spawn_backend_stub().await;
    for name in ["Pro\u{1}jects", "a\u{0}b", "tab\tname", "line\nname"] {
        let r = create_folder(&state, "u@example.com", &pw(), "0", name, 12).await;
        assert_eq!(
            r.status, 10,
            "{name:?} must be rejected as a malformed property"
        );
    }
    assert!(
        jmap_methods(&calls).await.is_empty(),
        "a malformed name must never reach Mailbox/set"
    );
}

#[tokio::test]
async fn create_rejects_system_folder_name_with_status_2() {
    let (state, calls, _) = spawn_backend_stub().await;
    let r = create_folder(&state, "u@example.com", &pw(), "0", "inbox", 12).await;
    assert_eq!(r.status, 2);
    assert!(jmap_methods(&calls).await.is_empty());
}

#[tokio::test]
async fn create_rejects_overlong_display_name() {
    let (state, _, _) = spawn_backend_stub().await;
    let long = "x".repeat(65);
    let r = create_folder(&state, "u@example.com", &pw(), "0", &long, 12).await;
    assert_eq!(r.status, 10);
}

/// Custom Tasks/Notes/Journal folders (Types 15/16/17) map to the gateway's
/// single gateway-local Tasks/Notes collections, which Sync reaches by
/// content class and not by the folder's mapping. Creating them would sync
/// the wrong collection, so FolderCreate rejects them (Status 10) without
/// touching the backend — matching the Type 14 (Contacts) precedent.
#[tokio::test]
async fn create_rejects_custom_task_note_folder_types() {
    for t in [14, 15, 16, 17] {
        let (state, calls, dav_calls) = spawn_backend_stub().await;
        let r = create_folder(&state, "u@example.com", &pw(), "0", "My Folder", t).await;
        assert_eq!(r.status, 10, "Type {t} must be rejected with Status 10");
        assert!(
            jmap_methods(&calls).await.is_empty(),
            "a rejected Type {t} create must not touch the JMAP backend"
        );
        assert!(
            dav_calls.lock().await.is_empty(),
            "a rejected Type {t} create must issue no CalDAV request"
        );
    }
}

/// An unrecognised numeric `<Type>` must be rejected as malformed (Status
/// 10) WITHOUT touching the backend. Before this guard an out-of-range type
/// (18, 100, 0, negative) fell through `backend_for_type` to JMAP and
/// created a mail mailbox the client never asked for.
#[tokio::test]
async fn create_rejects_unrecognised_folder_types() {
    for t in [0, 18, 20, 100, -1] {
        let (state, calls, dav_calls) = spawn_backend_stub().await;
        let r = create_folder(&state, "u@example.com", &pw(), "0", "My Folder", t).await;
        assert_eq!(r.status, 10, "Type {t} must be rejected with Status 10");
        assert!(
            jmap_methods(&calls).await.is_empty(),
            "a rejected Type {t} create must not touch the JMAP backend"
        );
        assert!(
            dav_calls.lock().await.is_empty(),
            "a rejected Type {t} create must issue no CalDAV request"
        );
        assert!(
            state
                .storage
                .list_folders("u@example.com")
                .await
                .unwrap()
                .is_empty(),
            "a rejected Type {t} create must persist no folder row"
        );
    }
}

#[test]
fn creatable_folder_types_match_spec() {
    for t in [1, 12, 13] {
        assert!(is_creatable_folder_type(t), "Type {t} must be creatable");
    }
    // Reserved defaults, explicitly-unsupported and out-of-range values are
    // all NOT creatable.
    for t in [
        0, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 14, 15, 16, 17, 18, 19, 20, 100,
    ] {
        assert!(
            !is_creatable_folder_type(t),
            "Type {t} must not be creatable"
        );
    }
}

#[tokio::test]
async fn create_mail_folder_at_root_calls_mailbox_set_and_persists() {
    let (state, calls, _) = spawn_backend_stub().await;
    let r = create_folder(&state, "u@example.com", &pw(), "0", "Projects", 12).await;
    assert_eq!(r.status, 1);
    assert_eq!(r.server_id.as_deref(), Some("mb-new"));

    let args = last_call_args(&calls, "Mailbox/set").await;
    let create = args.get("create").and_then(|v| v.get("c0")).unwrap();
    assert_eq!(
        create.get("name").and_then(|v| v.as_str()),
        Some("Projects")
    );
    assert!(
        create.get("parentId").is_none(),
        "root create must not set parentId"
    );

    let row = state
        .storage
        .get_folder("u@example.com", "mb-new")
        .await
        .unwrap()
        .expect("folder persisted");
    assert_eq!(row.display_name, "Projects");
    assert_eq!(row.backend_kind, "jmap");
    assert_eq!(row.folder_type, 12);
}

#[tokio::test]
async fn create_mail_folder_under_system_parent_resolves_mailbox_id() {
    let (state, calls, _) = spawn_backend_stub().await;
    let r = create_folder(&state, "u@example.com", &pw(), "2", "Nested", 12).await;
    assert_eq!(r.status, 1);
    let args = last_call_args(&calls, "Mailbox/set").await;
    let create = args.get("create").and_then(|v| v.get("c0")).unwrap();
    assert_eq!(
        create.get("parentId").and_then(|v| v.as_str()),
        Some("mb-inbox"),
        "parent must resolve the Inbox role to its mailbox id"
    );
}

/// Scripts the `Mailbox/query`-by-role reply for the system-parent lookup:
/// `Fail` answers HTTP 500 (a transient backend outage), `Empty` answers a
/// successful query with no matching mailbox.
enum RoleLookup {
    Fail,
    Empty,
}

/// A stub whose session resolves but whose `Mailbox/query` (the role lookup
/// behind a system parent) is scripted by [`RoleLookup`].
async fn spawn_role_lookup_stub(
    mode: RoleLookup,
) -> (StdArc<AppState>, StdArc<TokioMutex<Vec<Value>>>) {
    use axum::response::Response;
    use axum::routing::{get, post};

    let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let session_base = base.clone();
    let base_calls = calls.clone();
    let fail = matches!(mode, RoleLookup::Fail);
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
                            if name == "Mailbox/query" && fail {
                                return Response::builder()
                                    .status(500)
                                    .body(axum::body::Body::from("backend down"))
                                    .unwrap();
                            }
                            let (mname, result) = match name {
                                "Mailbox/query" => (
                                    "Mailbox/query",
                                    json!({"accountId": "a", "ids": []}),
                                ),
                                "Mailbox/set" => (
                                    "Mailbox/set",
                                    json!({"accountId": "a", "created": {"c0": {"id": "mb-new"}}}),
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

    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = crate::config::Config {
        jmap_base: base.clone(),
        caldav_base: base.clone(),
        carddav_base: base,
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
    (state, calls)
}

/// A transient failure resolving a system parent's mailbox is NOT a
/// permanent invalid-parent: it must be answered retryably (Status 6) and
/// must not create a mailbox under an unresolved parent.
#[tokio::test]
async fn create_under_system_parent_lookup_outage_is_retryable_status_6() {
    let (state, calls) = spawn_role_lookup_stub(RoleLookup::Fail).await;
    let r = create_folder(&state, "u@example.com", &pw(), "2", "Nested", 12).await;
    assert_eq!(
        r.status, 6,
        "a transient parent lookup failure must be retryable, not invalid-parent"
    );
    assert!(
        jmap_methods(&calls)
            .await
            .iter()
            .all(|m| m != "Mailbox/set"),
        "a failed parent resolution must not create a mailbox"
    );
}

/// A `FolderUpdate` reparent under a system parent whose mailbox lookup
/// fails transiently is retryable (Status 6), never a permanent
/// invalid-parent (Status 5).
#[tokio::test]
async fn update_reparent_under_system_parent_lookup_outage_is_status_6() {
    let (state, calls) = spawn_role_lookup_stub(RoleLookup::Fail).await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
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
    let r = update_folder(&state, "u@example.com", &pw(), "mb-1", "2", "Projects").await;
    assert_eq!(
        r.status, 6,
        "a transient parent lookup failure must be retryable"
    );
    assert!(
        jmap_methods(&calls)
            .await
            .iter()
            .all(|m| m != "Mailbox/set"),
        "a failed parent resolution must not issue a backend update"
    );
}

/// A successful lookup that returns no mailbox for the system role is an
/// authoritative "invalid parent" (Status 5), distinct from an outage.
#[tokio::test]
async fn create_under_system_parent_absent_mailbox_is_status_5() {
    let (state, calls) = spawn_role_lookup_stub(RoleLookup::Empty).await;
    let r = create_folder(&state, "u@example.com", &pw(), "2", "Nested", 12).await;
    assert_eq!(
        r.status, 5,
        "an absent system parent mailbox is an invalid parent"
    );
    assert!(
        jmap_methods(&calls)
            .await
            .iter()
            .all(|m| m != "Mailbox/set"),
        "an absent parent must not create a mailbox"
    );
}

#[tokio::test]
async fn create_calendar_folder_uses_mkcalendar_and_persists() {
    let (state, _, dav) = spawn_backend_stub().await;
    let r = create_folder(&state, "u@example.com", &pw(), "0", "Side Project", 13).await;
    assert_eq!(r.status, 1);
    assert_eq!(
        r.server_id.as_deref(),
        Some("/cal/u@example.com/Side Project/")
    );
    let calls = dav.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "MKCALENDAR" && p == "/cal/u@example.com/Side%20Project/"),
        "expected MKCALENDAR on the collection URI, got {calls:?}"
    );
    let row = state
        .storage
        .get_folder("u@example.com", "/cal/u@example.com/Side Project/")
        .await
        .unwrap()
        .expect("caldav folder persisted");
    assert_eq!(row.backend_kind, "caldav");
}

/// A 405 from MKCALENDAR means the collection already exists. The gateway
/// cannot tell an orphan from a collection the user created outside EAS, so
/// it never adopts one — a pre-existing collection must stay Status 2.
#[tokio::test]
async fn create_calendar_folder_405_on_preexisting_collection_is_conflict() {
    let (state, _, _) = spawn_backend_stub_full(None, 405, 0).await;
    let r = create_folder(&state, "u@example.com", &pw(), "0", "default", 13).await;
    assert_eq!(
        r.status, 2,
        "a pre-existing unmapped collection must not be silently adopted"
    );
    assert!(
        state
            .storage
            .get_folder("u@example.com", "/cal/u@example.com/default/")
            .await
            .unwrap()
            .is_none(),
        "no mapping may be fabricated for a collection the request did not create"
    );
}

/// A 405 where another folder's mapping already owns the href is likewise
/// Status 2 — the gateway never adopts on 405.
#[tokio::test]
async fn create_calendar_folder_405_with_existing_mapping_is_conflict() {
    let (state, _, _) = spawn_backend_stub_full(None, 405, 0).await;
    // Pre-seed a folder that already owns the target href — but with a
    // different display name and `backend_kind: "jmap"` so neither the
    // duplicate-name check nor the caldav-collision check fires first.
    // The test must reach the 405 mapping branch.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "/cal/u@example.com/Taken/",
                parent_id: "0",
                display_name: "TakenFolder",
                folder_type: 13,
                backend_kind: "jmap",
                backend_id: "/cal/u@example.com/Taken/",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = create_folder(&state, "u@example.com", &pw(), "0", "Taken", 13).await;
    assert_eq!(
        r.status, 2,
        "a mapped href is a real conflict, not an orphan"
    );
}

/// A MKCALENDAR 405 on retry after a lost response is reconciled: the
/// pending intent recorded by the first attempt lets the retry recognize
/// the collection it created, verify it exists on the backend, and upsert
/// its mapping instead of returning Status 2 for an orphan.
#[tokio::test]
async fn create_calendar_folder_405_reconciles_pending_create_after_lost_response() {
    // Simulate a lost-response retry: spawn a stub whose MKCALENDAR returns
    // 405 (collection already exists), but pre-record a pending intent for
    // the same href — exactly the state left by an attempt whose backend
    // response was lost after MKCALENDAR committed. The stub answers the
    // Depth:0 PROPFIND with a calendar collection whose display name is the
    // href's last segment, so the retry confirms the collection and upserts
    // the mapping.
    let (state, _, dav_calls) = spawn_backend_stub_full(None, 405, 0).await;
    state
        .storage
        .record_pending_calendar_create(
            "u@example.com",
            "/cal/u@example.com/Reconcile/",
            "Reconcile",
        )
        .await
        .expect("record pending intent for retry");
    let coll = caldav_collection_for("", "u@example.com", "Reconcile", 13)
        .expect("caldav collection descriptor");
    let r = create_caldav_folder(&state, "u@example.com", &pw(), "Reconcile", 13, coll).await;
    assert_eq!(
        r.status, 1,
        "retry must reconcile pending intent and create mapping on 405"
    );
    assert_eq!(
        r.server_id.as_deref(),
        Some("/cal/u@example.com/Reconcile/"),
        "retry must return the collection href as ServerId"
    );
    let row = state
        .storage
        .get_folder("u@example.com", "/cal/u@example.com/Reconcile/")
        .await
        .unwrap()
        .expect("reconciled mapping must persist");
    assert_eq!(row.backend_kind, "caldav");
    // The intent is RETAINED (window refreshed), not consumed: if THIS
    // response is lost as well, the next retry must reconcile again rather
    // than answer a permanent Status 2 for a collection that exists.
    let intent = state
        .storage
        .get_pending_calendar_create("u@example.com", "/cal/u@example.com/Reconcile/")
        .await
        .unwrap();
    assert!(
        intent.is_some(),
        "a successful reconcile must stay replayable until it expires"
    );
    let coll = caldav_collection_for("", "u@example.com", "Reconcile", 13)
        .expect("caldav collection descriptor");
    let again = create_caldav_folder(&state, "u@example.com", &pw(), "Reconcile", 13, coll).await;
    assert_eq!(
        again.status, 1,
        "a second lost response must still reconcile, not collide"
    );
    let calls = dav_calls.lock().await;
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "MKCALENDAR" && p == "/cal/u@example.com/Reconcile/"),
        "retry must still send MKCALENDAR (gets 405): {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "PROPFIND" && p == "/cal/u@example.com/Reconcile/"),
        "retry must PROPFIND the collection to verify it exists: {calls:?}"
    );
}

/// The ALREADY-MAPPED replay path: a lost-response retry whose mapping was
/// persisted by the first attempt. The 405 replay must still verify the
/// collection with the Depth:0 PROPFIND, then replay the ServerId WITHOUT
/// journaling a second `folder-add` for a folder the client already knows.
#[tokio::test]
async fn create_calendar_folder_405_replays_existing_mapping_without_rejournaling() {
    let (state, _, dav_calls) = spawn_backend_stub_full(None, 405, 0).await;
    state
        .storage
        .record_pending_calendar_create("u@example.com", "/cal/u@example.com/Mapped/", "Mapped")
        .await
        .expect("record pending intent");
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "/cal/u@example.com/Mapped/",
                parent_id: "0",
                display_name: "Mapped",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: "/cal/u@example.com/Mapped/",
            },
            "folder-add",
        )
        .await
        .expect("seed the mapping the first attempt persisted");
    let journal_before = state
        .storage
        .snapshot_folder_sync_data("u@example.com", 0)
        .await
        .unwrap()
        .journal
        .len();

    let coll = caldav_collection_for("", "u@example.com", "Mapped", 13)
        .expect("caldav collection descriptor");
    let r = create_caldav_folder(&state, "u@example.com", &pw(), "Mapped", 13, coll).await;
    assert_eq!(r.status, 1, "the replay must report success");
    assert_eq!(
        r.server_id.as_deref(),
        Some("/cal/u@example.com/Mapped/"),
        "the replay must return the existing collection's ServerId"
    );
    let calls = dav_calls.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "PROPFIND" && p == "/cal/u@example.com/Mapped/"),
        "the replay must PROPFIND the collection before replaying its mapping: {calls:?}"
    );
    let after = state
        .storage
        .snapshot_folder_sync_data("u@example.com", 0)
        .await
        .unwrap();
    let (journal_after, folders) = (after.journal, after.folders);
    assert_eq!(
        journal_after.len(),
        journal_before,
        "replaying an existing mapping must not journal a second folder-add"
    );
    assert_eq!(folders.len(), 1, "exactly one mapping must exist");
}

/// A 405 replay whose Depth:0 PROPFIND reports the href as a NON-calendar
/// resource (or without the intent's display name) must NOT adopt it: the
/// verification identifies the collection by type AND display name.
#[tokio::test]
async fn create_calendar_folder_405_does_not_adopt_a_foreign_resource() {
    let not_a_calendar = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/u@example.com/Foreign/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/></D:resourcetype>
        <D:displayname>Foreign</D:displayname>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let (state, _, _) =
        spawn_backend_stub_ext(None, 405, 0, Some(not_a_calendar.to_string())).await;
    state
        .storage
        .record_pending_calendar_create("u@example.com", "/cal/u@example.com/Foreign/", "Foreign")
        .await
        .expect("record pending intent");
    let coll = caldav_collection_for("", "u@example.com", "Foreign", 13)
        .expect("caldav collection descriptor");
    let r = create_caldav_folder(&state, "u@example.com", &pw(), "Foreign", 13, coll).await;
    assert_eq!(
        r.status, 2,
        "a non-calendar resource must never be adopted as the intent's collection"
    );
    assert!(
        state
            .storage
            .get_folder("u@example.com", "/cal/u@example.com/Foreign/")
            .await
            .unwrap()
            .is_none(),
        "no mapping may be fabricated for a foreign resource"
    );
}

/// A pending create intent for a collection the backend no longer reports
/// must be dropped: keeping it would let a LATER 405 adopt a collection the
/// user created outside EAS with the same display name.
#[tokio::test]
async fn create_calendar_folder_405_clears_stale_intent_when_collection_absent() {
    let (state, _, _) = spawn_backend_stub_get_status(None, 405, 0, None, Some(404)).await;
    state
        .storage
        .record_pending_calendar_create("u@example.com", "/cal/u@example.com/Gone/", "Gone")
        .await
        .expect("record pending intent");
    let coll = caldav_collection_for("", "u@example.com", "Gone", 13)
        .expect("caldav collection descriptor");
    let r = create_caldav_folder(&state, "u@example.com", &pw(), "Gone", 13, coll).await;
    assert_eq!(
        r.status, 2,
        "a 405 whose collection is verifiably absent is a name collision"
    );
    let intent = state
        .storage
        .get_pending_calendar_create("u@example.com", "/cal/u@example.com/Gone/")
        .await
        .unwrap();
    assert!(
        intent.is_none(),
        "an intent for a vanished collection must be dropped, never left to adopt a later collection"
    );
}

/// An unreadable pending-create intent must fail the create CLOSED: treating
/// it as "no intent" would answer a lost-response retry with Status 2 (a
/// permanent name collision) while the collection stays live and unmapped.
#[tokio::test]
async fn create_calendar_folder_fails_closed_when_intent_read_fails() {
    let (state, _, _) = spawn_backend_stub_full(None, 405, 0).await;
    state
        .storage
        .record_pending_calendar_create("u@example.com", "/cal/u@example.com/Retain/", "Retain")
        .await
        .expect("record pending intent");
    // The intent row is durable, but the pool is closed so neither the intent
    // nor the mapping can be read: the create must answer a retryable error,
    // never Status 2.
    state.storage.pool().close().await;
    let coll = caldav_collection_for("", "u@example.com", "Retain", 13)
        .expect("caldav collection descriptor");
    let r = create_caldav_folder(&state, "u@example.com", &pw(), "Retain", 13, coll).await;
    assert_eq!(
        r.status, 6,
        "an unreadable intent must be retryable, not a name collision"
    );
}

/// A retained prune intent must NOT prune a collection the backend still
/// reports, even when the hrefs only match AFTER percent-encoding: the
/// mapping may hold a raw space while the discovered href arrives escaped
/// (`Side%20Project`). Losing that match would drop a live folder's mapping
/// and strand its events.
#[tokio::test]
async fn prune_reconcile_keeps_live_collection_whose_href_needs_escaping() {
    let propfind = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/u%40example.com/Side%20Project/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let (state, _, _) = spawn_backend_stub_ext(None, 201, 0, Some(propfind.to_string())).await;
    // A CalDAV folder's EAS ServerId IS its collection href. Stored RAW (with
    // spaces and a bare `@`); the backend reports the ESCAPED form.
    const HREF: &str = "/cal/u@example.com/Side Project";
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: HREF,
                parent_id: "0",
                display_name: "Side Project",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: HREF,
            },
            "folder-add",
        )
        .await
        .unwrap();
    // Intent left over from a FolderDelete whose backend DELETE had an
    // unknown outcome.
    state
        .storage
        .record_pending_folder_prunes("u@example.com", &[HREF.to_string()])
        .await
        .unwrap();

    reconcile_deferred_folder_prunes(&state, "u@example.com", &pw()).await;

    assert!(
        state
            .storage
            .get_folder("u@example.com", HREF)
            .await
            .unwrap()
            .is_some(),
        "a collection the backend still reports must keep its mapping"
    );
    assert_eq!(
        state
            .storage
            .list_pending_folder_prunes("u@example.com")
            .await
            .unwrap(),
        vec![HREF.to_string()],
        "the unresolved intent must be retained for the next reconcile"
    );
}

/// A pending prune whose mapping row is already gone must be DRAINED by the
/// production reconcile wrapper (not retried on every FolderSync) and must
/// not fabricate a `folder-delete` journal row for a folder the client never
/// had a mapping for.
#[tokio::test]
async fn reconcile_deferred_folder_prunes_drains_unmapped_intents() {
    let (state, jmap_calls, _) = spawn_backend_stub().await;
    state
        .storage
        .record_pending_folder_prunes("u@example.com", &["mb-ghost".to_string()])
        .await
        .unwrap();

    reconcile_deferred_folder_prunes(&state, "u@example.com", &pw()).await;

    assert!(
        state
            .storage
            .list_pending_folder_prunes("u@example.com")
            .await
            .unwrap()
            .is_empty(),
        "an unmapped intent must be drained, not re-read forever"
    );
    assert!(
        state
            .storage
            .list_folder_journal_since("u@example.com", 0, i64::MAX)
            .await
            .unwrap()
            .iter()
            .all(|r| r.op != "folder-delete"),
        "an unmapped intent must not journal a folder-delete"
    );
    assert!(
        jmap_methods(&jmap_calls).await.is_empty(),
        "an unmapped intent needs no backend call"
    );
}

/// A display name that sanitizes to a system collection (`Tasks.` →
/// `Tasks`) must be rejected, not created or adopted: a later FolderDelete
/// would otherwise DELETE the gateway's shared Tasks/Notes collection.
#[tokio::test]
async fn create_calendar_folder_rejects_sanitized_system_collection_name() {
    let (state, _, dav_calls) = spawn_backend_stub_full(None, 201, 0).await;
    for name in ["Tasks.", ".Tasks", "Notes.", "tasks"] {
        let r = create_folder(&state, "u@example.com", &pw(), "0", name, 13).await;
        assert_eq!(r.status, 2, "`{name}` must not map a system collection");
    }
    assert!(
        dav_calls.lock().await.is_empty(),
        "no MKCALENDAR may be attempted for a reserved system collection name"
    );
}

/// When the JMAP mailbox is created but the mapping write fails, the
/// just-created mailbox must be destroyed so a retry is not rejected as a
/// duplicate sibling name with an orphaned backend folder.
#[tokio::test]
async fn create_mail_folder_rolls_back_mailbox_when_mapping_write_fails() {
    let (state, jmap_calls, _) = spawn_backend_stub().await;
    // Close the pool so the mapping write cannot execute; the JMAP calls
    // (account lookup, create, rollback destroy) are HTTP and still work.
    state.storage.pool().close().await;
    let r = create_mail_folder(&state, "u@example.com", &pw(), "0", "Rollback", 12).await;
    assert_eq!(r.status, 6, "a failed mapping write must report failure");
    let args = last_call_args(&jmap_calls, "Mailbox/set").await;
    assert_eq!(
        args.get("destroy").and_then(|v| v.as_array()),
        Some(&vec![json!("mb-new")]),
        "the orphaned mailbox must be destroyed as compensation"
    );
}

/// When the CalDAV collection is created but the mapping write fails, the
/// just-created collection must NOT be deleted as compensation: another
/// client may already have written events into it. The create intent
/// (recorded before the mapping write) is the recovery path — a retry's
/// MKCALENDAR answers 405 and reconciles onto the SAME collection.
#[tokio::test]
async fn create_caldav_folder_never_deletes_collection_when_mapping_write_fails() {
    let pool_closer = StdArc::new(tokio::sync::OnceCell::new());
    let (state, _, dav_calls) =
        spawn_backend_stub_pool_closer(None, 201, 0, None, None, Some(pool_closer.clone())).await;
    // The stub closes the pool while answering MKCALENDAR, so the create is
    // committed on the backend and the mapping write then fails.
    pool_closer.set(state.clone()).ok().expect("cell is empty");
    let coll = caldav_collection_for("", "u@example.com", "Rollback", 13)
        .expect("caldav collection descriptor");
    let r = create_caldav_folder(&state, "u@example.com", &pw(), "Rollback", 13, coll).await;
    assert_eq!(r.status, 6, "a failed mapping write must report failure");
    let calls = dav_calls.lock().await;
    assert!(
        calls.iter().any(|(m, _)| m == "MKCALENDAR"),
        "the collection was created before the mapping write failed: {calls:?}"
    );
    assert!(
        !calls.iter().any(|(m, _)| m == "DELETE"),
        "the created collection must never be deleted as compensation: {calls:?}"
    );
}

/// With the storage unavailable BEFORE any backend work, a CalDAV folder
/// create must not touch the backend at all: a collection whose mapping
/// cannot be written is an orphan, and its intent cannot be recorded either,
/// so no retry could ever reconcile it.
#[tokio::test]
async fn create_caldav_folder_does_not_touch_backend_when_storage_is_down() {
    let (state, _, dav_calls) = spawn_backend_stub_full(None, 201, 0).await;
    state.storage.pool().close().await;
    let coll = caldav_collection_for("", "u@example.com", "Down", 13)
        .expect("caldav collection descriptor");
    let r = create_caldav_folder(&state, "u@example.com", &pw(), "Down", 13, coll).await;
    assert_eq!(r.status, 6, "a storage outage must be retryable");
    assert!(
        dav_calls.lock().await.is_empty(),
        "no backend collection may be created when its mapping cannot be persisted"
    );
}

/// A device that has NEVER primed the hierarchy (no stored FolderSync
/// state) must not receive a nonzero rotated key carrying `seq:0`: its next
/// FolderSync would treat that as an incremental delta and omit every
/// default folder. The prime key `"0"` forces the full-hierarchy branch.
#[tokio::test]
async fn rotate_hierarchy_key_for_never_primed_device_returns_prime_key() {
    let (state, _, _) = spawn_backend_stub().await;
    let key = rotate_hierarchy_sync_key(&state, "u@example.com", "fresh-device", "0").await;
    assert_eq!(
        key, "0",
        "a device with no stored hierarchy state must be told to prime"
    );
    // Nothing is persisted, so the follow-up FolderSync writes a real key.
    let collection_id = crate::eas::scoped_collection_id("folderhierarchy", "fresh-device");
    assert!(
        state
            .storage
            .get_sync_key("u@example.com", &collection_id)
            .await
            .unwrap()
            .is_none(),
        "no hierarchy state may be fabricated for a never-primed device"
    );
}

/// A primed device keeps its acknowledged watermark across a rotation, so
/// its next FolderSync still receives every earlier unseen change.
#[tokio::test]
async fn rotate_hierarchy_key_preserves_primed_watermark() {
    let (state, _, _) = spawn_backend_stub().await;
    let collection_id = crate::eas::scoped_collection_id("folderhierarchy", "dev-1");
    state
        .storage
        .set_sync_key("u@example.com", &collection_id, "old-key", Some("seq:7"))
        .await
        .unwrap();
    let key = rotate_hierarchy_sync_key(&state, "u@example.com", "dev-1", "old-key").await;
    assert_ne!(key, "0", "a primed device gets a real rotated key");
    let (stored_key, token) = state
        .storage
        .get_sync_key("u@example.com", &collection_id)
        .await
        .unwrap()
        .expect("rotated key persisted");
    assert_eq!(stored_key, key);
    assert_eq!(
        token.as_deref(),
        Some("seq:7"),
        "the acknowledged watermark must be preserved across rotation"
    );
}

/// A stored hierarchy key whose token is NULL is not an acknowledged
/// watermark: rotation must force a prime rather than fabricate `seq:0`.
#[tokio::test]
async fn rotate_hierarchy_key_without_token_forces_prime() {
    let (state, _, _) = spawn_backend_stub().await;
    let collection_id = crate::eas::scoped_collection_id("folderhierarchy", "dev-2");
    state
        .storage
        .set_sync_key("u@example.com", &collection_id, "k", None)
        .await
        .unwrap();
    let key = rotate_hierarchy_sync_key(&state, "u@example.com", "dev-2", "k").await;
    assert_eq!(
        key, "0",
        "a key without a watermark is not a valid resume point"
    );
}

#[tokio::test]
async fn create_rejects_duplicate_display_name_under_same_parent() {
    let (state, _, _) = spawn_backend_stub().await;
    let first = create_folder(&state, "u@example.com", &pw(), "0", "Dup", 12).await;
    assert_eq!(first.status, 1);
    let second = create_folder(&state, "u@example.com", &pw(), "0", "dup", 12).await;
    assert_eq!(second.status, 2);
}

/// [MS-ASCMD] §2.2.3.181.1: `"0"` is accepted only for a device with NO
/// stored hierarchy key. A primed device (a stored key exists) that supplies
/// `"0"` is STALE and must be rejected (Status 9) — accepting it would let an
/// out-of-date client mutate the hierarchy.
#[tokio::test]
async fn folder_sync_key_zero_rejected_for_primed_device() {
    let (state, _, _) = spawn_backend_stub().await;
    let owner = "primed@example.com";
    let collection_id = crate::eas::scoped_collection_id("folderhierarchy", "dev-x");

    // Never-primed device: "0" is the valid prime key.
    assert_eq!(
        folder_sync_key_matches(&state, owner, "dev-x", "0").await,
        FolderSyncKeyVerdict::Match,
        "a never-primed device may mutate with the prime key 0"
    );
    // Any non-zero key is unknown for a never-primed device.
    assert_eq!(
        folder_sync_key_matches(&state, owner, "dev-x", "abc").await,
        FolderSyncKeyVerdict::Mismatch,
        "an unknown key for a never-primed device must be rejected"
    );

    // Prime the device (a real key is stored).
    state
        .storage
        .set_sync_key(owner, &collection_id, "key-1", Some("seq:5"))
        .await
        .unwrap();

    assert_eq!(
        folder_sync_key_matches(&state, owner, "dev-x", "key-1").await,
        FolderSyncKeyVerdict::Match,
        "the stored key must match"
    );
    assert_eq!(
        folder_sync_key_matches(&state, owner, "dev-x", "0").await,
        FolderSyncKeyVerdict::Mismatch,
        "a primed device supplying 0 is stale and must be rejected (Status 9)"
    );
    assert_eq!(
        folder_sync_key_matches(&state, owner, "dev-x", "key-2").await,
        FolderSyncKeyVerdict::Mismatch,
        "a different key must be rejected"
    );

    // A storage read failure is NOT a mismatch: Status 9 would tell the
    // client to re-prime and DROP the mutation it just issued.
    state.storage.pool().close().await;
    assert_eq!(
        folder_sync_key_matches(&state, owner, "dev-x", "key-1").await,
        FolderSyncKeyVerdict::Unavailable,
        "an unreadable stored key must be retryable, not a mismatch"
    );
    assert!(
        !invalid_folder_sync_key_response("FolderCreate").contains("SyncKey"),
        "§2.2.3.181.1: a failed command carries no SyncKey element"
    );
    assert!(
        folder_mutation_server_error_response("FolderCreate").contains("<Status>6</Status>"),
        "an unreadable key answers a retryable Status 6"
    );
}

#[tokio::test]
async fn delete_system_folder_is_status_3() {
    let (state, calls, _) = spawn_backend_stub().await;
    let r = delete_folder(&state, "u@example.com", &pw(), "2").await;
    assert_eq!(r.status, 3);
    assert!(jmap_methods(&calls).await.is_empty());
}

#[tokio::test]
async fn delete_unknown_folder_is_status_4() {
    let (state, _, _) = spawn_backend_stub().await;
    let r = delete_folder(&state, "u@example.com", &pw(), "mb-nope").await;
    assert_eq!(r.status, 4);
}

#[tokio::test]
async fn delete_mail_folder_destroys_mailbox_and_removes_row() {
    let (state, calls, _) = spawn_backend_stub().await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-x",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-x",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = delete_folder(&state, "u@example.com", &pw(), "mb-x").await;
    assert_eq!(r.status, 1);
    let args = last_call_args(&calls, "Mailbox/set").await;
    assert_eq!(
        args.get("destroy").and_then(|v| v.as_array()).unwrap(),
        &vec![json!("mb-x")]
    );
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-x")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn delete_caldav_folder_sends_dav_delete() {
    let (state, _, dav) = spawn_backend_stub().await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "/cal/u@example.com/Foo/",
                parent_id: "0",
                display_name: "Foo",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: "/cal/u@example.com/Foo/",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = delete_folder(&state, "u@example.com", &pw(), "/cal/u@example.com/Foo/").await;
    assert_eq!(r.status, 1);
    let calls = dav.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "DELETE" && p == "/cal/u@example.com/Foo/"),
        "expected DAV DELETE, got {calls:?}"
    );
}

#[tokio::test]
async fn delete_removes_nested_descendants() {
    let (state, _, _) = spawn_backend_stub().await;
    for (id, parent) in [("mb-p", "0"), ("mb-c", "mb-p")] {
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner: "u@example.com",
                    server_id: id,
                    parent_id: parent,
                    display_name: id,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: id,
                },
                "folder-add",
            )
            .await
            .unwrap();
    }
    let r = delete_folder(&state, "u@example.com", &pw(), "mb-p").await;
    assert_eq!(r.status, 1);
    assert!(
        state
            .storage
            .list_folders("u@example.com")
            .await
            .unwrap()
            .is_empty(),
        "child folder must be removed with its parent"
    );
}

/// The delete loop revalidates each folder's subtree membership against a
/// FRESH read before destroying it, so a folder reparented OUT of the
/// subtree by a concurrent move is skipped (it is still live). This pins the
/// membership predicate directly: a moved-out folder, a folder under a
/// DIFFERENT root, and a missing row are all "not within".
#[tokio::test]
async fn folder_is_within_subtree_tracks_current_parentage() {
    let (state, _, _) = spawn_backend_stub().await;
    for (id, parent) in [
        ("mb-root", "0"),
        ("mb-child", "mb-root"),
        ("mb-grand", "mb-child"),
        ("mb-moved", "0"),
        ("mb-elsewhere", "mb-other"),
    ] {
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner: "u@example.com",
                    server_id: id,
                    parent_id: parent,
                    display_name: id,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: id,
                },
                "folder-add",
            )
            .await
            .unwrap();
    }
    let owner = "u@example.com";
    assert!(
        folder_is_within_subtree(&state, owner, "mb-root", "mb-grand")
            .await
            .unwrap(),
        "a deep descendant is within the subtree"
    );
    assert!(
        folder_is_within_subtree(&state, owner, "mb-root", "mb-root")
            .await
            .unwrap(),
        "the root is within its own subtree"
    );
    assert!(
        !folder_is_within_subtree(&state, owner, "mb-root", "mb-moved")
            .await
            .unwrap(),
        "a folder under a different parent is not within"
    );
    assert!(
        !folder_is_within_subtree(&state, owner, "mb-root", "mb-absent")
            .await
            .unwrap(),
        "a missing row is not within"
    );

    // Reparent `mb-child` (with its subtree) OUT of the root: the whole
    // moved chain is no longer within.
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner,
                server_id: "mb-child",
                parent_id: "0",
                display_name: "mb-child",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-child",
            },
            "folder-update",
        )
        .await
        .unwrap();
    assert!(
        !folder_is_within_subtree(&state, owner, "mb-root", "mb-child")
            .await
            .unwrap(),
        "a folder moved out of the subtree is no longer within"
    );
    assert!(
        !folder_is_within_subtree(&state, owner, "mb-root", "mb-grand")
            .await
            .unwrap(),
        "a descendant that moved WITH its parent is no longer within"
    );
}

/// A `notFound` destroy reply (RFC 8620 §5.3) means the mailbox is already
/// gone — a completed step, so the delete succeeds and prunes the mirror.
#[tokio::test]
async fn delete_folder_treats_notfound_as_completed() {
    let (state, _, _) = spawn_backend_stub_with(Some("notfound")).await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-x",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-x",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = delete_folder(&state, "u@example.com", &pw(), "mb-x").await;
    assert_eq!(
        r.status, 1,
        "an already-absent mailbox is a completed delete"
    );
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-x")
            .await
            .unwrap()
            .is_none(),
        "the mirror row must be pruned"
    );
}

/// A refusal (`mailboxHasChild`) means the mailbox still exists; pruning the
/// mirror would resurrect it on the next reconcile, so the delete fails with
/// Status 6 and the row survives.
#[tokio::test]
async fn delete_folder_refusal_is_status_6_and_keeps_row() {
    let (state, _, _) = spawn_backend_stub_with(Some("refused")).await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-x",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-x",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = delete_folder(&state, "u@example.com", &pw(), "mb-x").await;
    assert_eq!(r.status, 6);
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-x")
            .await
            .unwrap()
            .is_some(),
        "a refused delete must keep the mirror row"
    );
}

/// A JMAP method-level `error` is a hard failure (Status 6), never a
/// completed delete.
#[tokio::test]
async fn delete_folder_method_error_is_status_6() {
    let (state, _, _) = spawn_backend_stub_with(Some("error")).await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-x",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-x",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = delete_folder(&state, "u@example.com", &pw(), "mb-x").await;
    assert_eq!(r.status, 6);
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-x")
            .await
            .unwrap()
            .is_some()
    );
}

/// Mixed destroy outcomes (success / refused / error), applied one at a
/// time so the assertion is deterministic: a REFUSED destroy and a
/// method-level `error` both leave the mailbox in place, so the mirror row
/// AND its pending prune intent must survive; only a committed destroy
/// prunes the row and clears the intent in the same transaction.
#[tokio::test]
async fn mixed_destroy_outcomes_keep_intent_until_a_destroy_commits() {
    // Start the cycle at 1: the first call is `refused`, the second a
    // method `error`, the third a committed destroy.
    let (state, _, _) = spawn_backend_stub_full(None, 201, 1).await;
    for (id, expect_status, expect_kept) in [
        ("mb-refused", 6u16, true),
        ("mb-error", 6u16, true),
        ("mb-destroyed", 1u16, false),
    ] {
        state
            .storage
            .record_pending_folder_prunes("u@example.com", std::slice::from_ref(&id.to_string()))
            .await
            .expect("seed pending prune intent");
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner: "u@example.com",
                    server_id: id,
                    parent_id: "0",
                    display_name: id,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: id,
                },
                "folder-add",
            )
            .await
            .expect("seed folder mapping");

        let r = delete_folder(&state, "u@example.com", &pw(), id).await;
        assert_eq!(r.status, expect_status, "{id}: unexpected status");
        let row_present = state
            .storage
            .get_folder("u@example.com", id)
            .await
            .expect("folder lookup")
            .is_some();
        let intent_present = state
            .storage
            .list_pending_folder_prunes("u@example.com")
            .await
            .expect("list intents")
            .contains(&id.to_string());
        assert_eq!(row_present, expect_kept, "{id}: mirror row state");
        assert_eq!(intent_present, expect_kept, "{id}: pending intent state");
    }
}

/// Concurrent `delete_folder` calls against the same mailbox with the
/// mixed destroy cycle ENABLED must leave a consistent durable state:
/// either a destroy committed (row pruned, no intent left) or none did
/// (row and intent both retained). The failure mode this guards against is
/// a `Refused` arm clearing the intent while an earlier destroy with an
/// unknown outcome is still in flight.
#[tokio::test]
async fn concurrent_delete_folder_keeps_prune_intent_safe() {
    let (state, calls, _) = spawn_backend_stub_varied().await;
    state
        .storage
        .record_pending_folder_prunes("u@example.com", std::slice::from_ref(&"mb-x".to_string()))
        .await
        .expect("seed pending prune intent");
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-x",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-x",
            },
            "folder-add",
        )
        .await
        .expect("seed folder mapping");

    const CALLERS: usize = 8;
    let mut handles = Vec::new();
    for _ in 0..CALLERS {
        let state = state.clone();
        handles.push(tokio::spawn(async move {
            // Yield briefly to interleave intent-record/destroy steps
            // across callers and widen the race window.
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            delete_folder(&state, "u@example.com", &pw(), "mb-x").await
        }));
    }
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.expect("caller joined"));
    }

    let deleted = state
        .storage
        .get_folder("u@example.com", "mb-x")
        .await
        .expect("folder lookup")
        .is_none();
    let intent = state
        .storage
        .list_pending_folder_prunes("u@example.com")
        .await
        .expect("list intents")
        .contains(&"mb-x".to_string());
    // A folder that was NOT deleted must still carry its prune intent, or
    // the mapping could never be pruned. When the folder WAS deleted, a
    // concurrent caller's intent recorded before its own (refused/unknown)
    // destroy may outlive the winning caller's prune — that residual is
    // harmless and MUST drain cleanly on the next replay instead of
    // keeping the folder in the work list forever.
    if !deleted {
        assert!(
            intent,
            "not-deleted folder must retain its pending prune intent"
        );
    } else if intent {
        state
            .storage
            .reconcile_pending_folder_prunes(
                "u@example.com",
                &["mb-x".to_string()],
                &std::collections::HashSet::new(),
            )
            .await
            .expect("replay the residual intent");
        assert!(
            !state
                .storage
                .list_pending_folder_prunes("u@example.com")
                .await
                .expect("list intents after replay")
                .contains(&"mb-x".to_string()),
            "a residual intent for a pruned folder must drain, not linger"
        );
    }

    // The mixed cycle must actually have run (this is the assertion the
    // previous version lacked: the variety counter was never enabled, so
    // every destroy silently succeeded).
    let outcomes: Vec<String> = calls
        .lock()
        .await
        .iter()
        .filter(|c| c.get("method").and_then(|v| v.as_str()) == Some("stub-destroy-outcome"))
        .filter_map(|c| c["args"]["outcome"].as_str().map(str::to_string))
        .collect();
    assert!(
        !outcomes.is_empty(),
        "the mixed destroy cycle must be exercised"
    );
    // The counter starts at 1, so any TWO recorded destroys are exactly
    // {refused, error}: both failure arms of the destroy cycle are
    // reached, not just the success path.
    if outcomes.len() >= 2 {
        assert!(
            outcomes.iter().any(|o| o == "refused"),
            "the refusal arm must be exercised: {outcomes:?}"
        );
        assert!(
            outcomes.iter().any(|o| o == "error"),
            "the method-error arm must be exercised: {outcomes:?}"
        );
    }

    // Sanity: every caller got a Status response (none crashed).
    assert_eq!(results.len(), CALLERS);
    for r in &results {
        assert!(
            (1..=6).contains(&r.status) || r.status == 111,
            "unexpected status {}",
            r.status
        );
    }
}

// ---- FolderUpdate ---------------------------------------------------

#[tokio::test]
async fn update_system_folder_is_status_2() {
    let (state, calls, _) = spawn_backend_stub().await;
    let r = update_folder(&state, "u@example.com", &pw(), "2", "0", "Renamed").await;
    assert_eq!(r.status, 2);
    assert!(jmap_methods(&calls).await.is_empty());
}

#[tokio::test]
async fn update_rejects_move_into_itself_or_a_descendant() {
    let (state, calls, _) = spawn_backend_stub().await;
    for (id, parent, name) in [
        ("mb-a", "0", "A"),
        ("mb-b", "mb-a", "B"),
        ("mb-c", "mb-b", "C"),
    ] {
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner: "u@example.com",
                    server_id: id,
                    parent_id: parent,
                    display_name: name,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: id,
                },
                "folder-add",
            )
            .await
            .unwrap();
    }
    // Into itself.
    let r = update_folder(&state, "u@example.com", &pw(), "mb-a", "mb-a", "A").await;
    assert_eq!(r.status, 10);
    // Into its own grandchild.
    let r = update_folder(&state, "u@example.com", &pw(), "mb-a", "mb-c", "A").await;
    assert_eq!(r.status, 10);
    // A legitimate reparent still works (and reaches the backend).
    let r = update_folder(&state, "u@example.com", &pw(), "mb-c", "mb-a", "C").await;
    assert_eq!(r.status, 1, "a non-cyclic reparent must succeed");
    assert!(
        jmap_methods(&calls)
            .await
            .iter()
            .any(|m| m == "Mailbox/set"),
        "the legitimate reparent must reach the backend"
    );
}

#[tokio::test]
async fn update_unknown_folder_is_status_4() {
    let (state, _, _) = spawn_backend_stub().await;
    let r = update_folder(&state, "u@example.com", &pw(), "mb-nope", "0", "X").await;
    assert_eq!(r.status, 4);
}

#[tokio::test]
async fn update_mail_folder_renames_via_mailbox_set() {
    let (state, calls, _) = spawn_backend_stub().await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-x",
                parent_id: "0",
                display_name: "Old",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-x",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = update_folder(&state, "u@example.com", &pw(), "mb-x", "0", "New").await;
    assert_eq!(r.status, 1);
    let args = last_call_args(&calls, "Mailbox/set").await;
    let patch = args.get("update").and_then(|v| v.get("mb-x")).unwrap();
    assert_eq!(patch.get("name").and_then(|v| v.as_str()), Some("New"));
    let row = state
        .storage
        .get_folder("u@example.com", "mb-x")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.display_name, "New");
}

#[tokio::test]
async fn update_caldav_folder_renames_via_proppatch() {
    let (state, _, dav) = spawn_backend_stub().await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "/cal/u@example.com/Foo/",
                parent_id: "0",
                display_name: "Foo",
                folder_type: 13,
                backend_kind: "caldav",
                backend_id: "/cal/u@example.com/Foo/",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let r = update_folder(
        &state,
        "u@example.com",
        &pw(),
        "/cal/u@example.com/Foo/",
        "0",
        "Bar",
    )
    .await;
    assert_eq!(r.status, 1);
    let calls = dav.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|(m, p)| m == "PROPPATCH" && p == "/cal/u@example.com/Foo/"),
        "expected PROPPATCH displayname, got {calls:?}"
    );
    let row = state
        .storage
        .get_folder("u@example.com", "/cal/u@example.com/Foo/")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.display_name, "Bar");
}

// ---- hierarchy journal ---------------------------------------------

#[tokio::test]
async fn folder_hierarchy_journal_is_listed_since_watermark() {
    let (state, _, _) = spawn_backend_stub().await;
    for (server_id, display_name) in [("mb-a", "A"), ("mb-b", "B")] {
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner: "u@example.com",
                    server_id,
                    parent_id: "0",
                    display_name,
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: server_id,
                },
                "folder-add",
            )
            .await
            .unwrap();
    }
    let all = state
        .storage
        .list_folder_journal_since("u@example.com", 0, i64::MAX)
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    // A watermark at the first row id yields only the later change.
    let first_id = all[0].id;
    let after = state
        .storage
        .list_folder_journal_since("u@example.com", first_id, i64::MAX)
        .await
        .unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].server_id, "mb-b");
    // An upper bound excludes changes journaled after the head was captured:
    // a row with `id > until` is not part of the rendered window, so the
    // acknowledged watermark can never skip it.
    let bounded = state
        .storage
        .list_folder_journal_since("u@example.com", 0, first_id)
        .await
        .unwrap();
    assert_eq!(bounded.len(), 1);
    assert_eq!(bounded[0].server_id, "mb-a");
}

#[tokio::test]
async fn delete_then_recreate_same_name_preserves_only_the_new_identity() {
    let (state, _, _) = spawn_backend_stub().await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-old",
                parent_id: "0",
                display_name: "Projects",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-old",
            },
            "folder-add",
        )
        .await
        .unwrap();

    let deleted = delete_folder(&state, "u@example.com", &pw(), "mb-old").await;
    assert_eq!(deleted.status, 1);
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-old")
            .await
            .unwrap()
            .is_none()
    );

    let created = create_folder(&state, "u@example.com", &pw(), "0", "Projects", 12).await;
    assert_eq!(created.status, 1);
    assert_eq!(created.server_id.as_deref(), Some("mb-new"));
    let replacement = state
        .storage
        .get_folder("u@example.com", "mb-new")
        .await
        .unwrap()
        .expect("replacement mapping");
    assert_eq!(replacement.display_name, "Projects");
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-old")
            .await
            .unwrap()
            .is_none(),
        "the recreate must not resurrect the deleted identity"
    );
    assert!(
        state
            .storage
            .list_pending_folder_prunes("u@example.com")
            .await
            .unwrap()
            .is_empty()
    );
    let journal = state
        .storage
        .list_folder_journal_since("u@example.com", 0, i64::MAX)
        .await
        .unwrap();
    let tail = &journal[journal.len() - 2..];
    assert_eq!(tail[0].server_id, "mb-old");
    assert_eq!(tail[0].op, "folder-delete");
    assert_eq!(tail[1].server_id, "mb-new");
    assert_eq!(tail[1].op, "folder-add");
}

#[tokio::test]
async fn rename_recreate_and_stale_delete_cannot_remove_the_wrong_folder() {
    let (state, _, _) = spawn_backend_stub().await;
    state
        .storage
        .upsert_folder_journaled(
            crate::storage::FolderUpsertParams {
                owner: "u@example.com",
                server_id: "mb-a",
                parent_id: "0",
                display_name: "Alpha",
                folder_type: 12,
                backend_kind: "jmap",
                backend_id: "mb-a",
            },
            "folder-add",
        )
        .await
        .unwrap();
    let renamed = update_folder(&state, "u@example.com", &pw(), "mb-a", "0", "Beta").await;
    assert_eq!(renamed.status, 1);
    let created = create_folder(&state, "u@example.com", &pw(), "0", "Alpha", 12).await;
    assert_eq!(created.status, 1);
    assert_eq!(created.server_id.as_deref(), Some("mb-new"));

    let stale_name = delete_folder(&state, "u@example.com", &pw(), "Alpha").await;
    assert_eq!(
        stale_name.status, 4,
        "a display name is not a stable EAS deletion identity"
    );
    assert_eq!(
        state
            .storage
            .get_folder("u@example.com", "mb-a")
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Beta"
    );
    assert_eq!(
        state
            .storage
            .get_folder("u@example.com", "mb-new")
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Alpha"
    );

    let deleted = delete_folder(&state, "u@example.com", &pw(), "mb-a").await;
    assert_eq!(deleted.status, 1);
    assert!(
        state
            .storage
            .get_folder("u@example.com", "mb-a")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        state
            .storage
            .get_folder("u@example.com", "mb-new")
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Alpha",
        "deleting the renamed identity must spare the replacement"
    );
}
