use super::{
    DirectoryLookup, JmapDirectory, NullDirectory, Value, create_directory, expand_recipients,
    json, matches_list_address, parse_account_contact,
};

#[test]
fn test_null_directory() {
    let dir = NullDirectory;
    assert!(!dir.is_available());
    let res = dir.search_blocking("test", None).unwrap();
    assert!(res.contacts.is_empty());
}

#[test]
fn test_null_directory_resolve() {
    let dir = NullDirectory;
    assert!(
        dir.resolve_email_blocking("a@example.com")
            .unwrap()
            .is_none()
    );
    assert!(
        dir.expand_dl_blocking("list@example.com")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn test_parse_account_contact_uses_email_address_and_description() {
    let acc = json!({
        "id": "u1",
        "type": "User",
        "name": "alice",
        "emailAddress": "alice@example.com",
        "description": "Alice Example",
    });
    let contact = parse_account_contact(&acc).unwrap();
    assert_eq!(contact.email, "alice@example.com");
    assert_eq!(contact.display_name, "Alice Example");
}

#[test]
fn test_parse_account_contact_falls_back_to_name() {
    let acc = json!({
        "id": "u2",
        "type": "User",
        "name": "bob",
        "emailAddress": "bob@example.com",
    });
    let contact = parse_account_contact(&acc).unwrap();
    assert_eq!(contact.email, "bob@example.com");
    assert_eq!(contact.display_name, "bob");
}

#[test]
fn test_parse_account_contact_none_without_email() {
    let acc = json!({
        "id": "r1",
        "type": "Role",
        "description": "Role without an address",
    });
    assert!(parse_account_contact(&acc).is_none());
}

#[test]
fn test_expand_recipients_maps_addresses_to_contacts() {
    let entry = json!({
        "name": "team",
        "emailAddress": "team@example.com",
        "recipients": {
            "alice@example.com": { "name": "Alice" },
            "bob@example.com": {}
        }
    });
    let members = expand_recipients(&entry);
    assert_eq!(members.len(), 2);
    assert_eq!(members[0].email, "alice@example.com");
    assert_eq!(members[0].display_name, "Alice");
    assert_eq!(members[1].email, "bob@example.com");
    assert_eq!(members[1].display_name, "bob@example.com");
}

#[test]
fn test_matches_list_address_exact_case_insensitive() {
    let entry = json!({ "emailAddress": "Team@Example.com" });
    assert!(matches_list_address(&entry, "team@example.com"));
}

#[test]
fn test_matches_list_address_rejects_different_address() {
    let entry = json!({ "emailAddress": "other@example.com" });
    assert!(!matches_list_address(&entry, "team@example.com"));
}

#[test]
fn test_matches_list_address_rejects_missing_email() {
    let entry = json!({ "name": "team" });
    assert!(!matches_list_address(&entry, "team@example.com"));
}

#[test]
fn test_matches_list_address_rejects_empty_email() {
    let entry = json!({ "emailAddress": "" });
    assert!(!matches_list_address(&entry, "team@example.com"));
}

#[test]
fn test_create_directory_unconfigured_returns_null() {
    let dir = create_directory(None, None, None);
    assert!(!dir.is_available());
    let dir = create_directory(Some("http://stalwart:8080/jmap"), None, None);
    assert!(!dir.is_available());
}

/// `x:Account/get` ids are chunked at the session's advertised
/// `maxObjectsInGet` (here 300, deliberately not the 500 constant), so a
/// whole-directory GAL read (up to `MAX_ACCOUNTS` ids) is issued in
/// conforming batches rather than rejected whole by `maxObjectsInGet`.
#[test]
fn search_chunks_account_get_over_max_objects_in_get() {
    use std::sync::{Arc, Mutex};

    /// Advertised cap used by the stub: not `DEFAULT_MAX_OBJECTS_IN_GET`,
    /// so the test fails unless the chunk size is read from the session.
    const STUB_MAX: usize = 300;

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(serde_json::json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": {},
            "capabilities": {
                crate::jmap::JMAP_CORE_CAPABILITY: {
                    "maxObjectsInGet": STUB_MAX
                }
            }
        }))
    }
    async fn api(
        axum::Extension(recorded): axum::Extension<Arc<Mutex<Vec<usize>>>>,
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
            if name == "x:Account/query" {
                // The whole (bounded) directory: 1200 accounts.
                let ids: Vec<Value> = (0..1200).map(|i| json!(format!("a{i}"))).collect();
                responses.push(json!([name, { "ids": ids, "total": 1200 }, id]));
                continue;
            }
            let ids: Vec<String> = args
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if name == "x:Account/get" {
                recorded.lock().unwrap().push(ids.len());
                // Enforce the advertised cap exactly as Stalwart does: an
                // over-cap explicit-id get is rejected whole, so an
                // unchunked (or wrongly-chunked) read cannot succeed.
                if ids.len() > STUB_MAX {
                    responses.push(json!([
                        "error",
                        { "type": "requestTooLarge", "description": "too many ids" },
                        id
                    ]));
                    continue;
                }
            }
            let list: Vec<Value> = ids
                .iter()
                .map(|i| {
                    json!({
                        "id": i,
                        "type": "User",
                        "name": i,
                        "emailAddress": format!("{i}@example.com"),
                        "description": i,
                    })
                })
                .collect();
            responses.push(json!([name, { "list": list }, id]));
        }
        axum::Json(json!({ "methodResponses": responses }))
    }

    let recorded: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    // A dedicated runtime hosts the stub server; `search_blocking` drives
    // its own runtime internally, so the test itself stays synchronous.
    let server_rt = tokio::runtime::Runtime::new().unwrap();
    let base = server_rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", axum::routing::get(session))
            .route("/", axum::routing::post(api))
            .layer(axum::Extension(recorded.clone()))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    });

    let dir = JmapDirectory::create(&base, Some("admin"), Some("pw")).unwrap();
    let result = dir.search_blocking("*", None).expect("directory search");
    assert_eq!(
        result.contacts.len(),
        1200,
        "every account must be delivered"
    );
    let batches = recorded.lock().unwrap().clone();
    assert_eq!(
        batches,
        vec![300, 300, 300, 300],
        "batches must respect the session-advertised cap, not the 500 constant"
    );
}

/// Dropping the directory inside an async context must not panic.
///
/// `Runtime::drop` waits on its blocking pool, which panics when it runs inside
/// an async context — and `AppState` (which owns the directory) is dropped from
/// `main`'s async context at shutdown and from every async test. Mutation
/// caught: removing the `Drop` impl (the runtime field is then dropped inline
/// and the test panics with "Cannot drop a runtime in a context where blocking
/// is not allowed").
#[tokio::test]
async fn directory_drops_inside_an_async_context_without_panicking() {
    let dir =
        JmapDirectory::create("http://127.0.0.1:1", Some("admin"), Some("pw")).expect("directory");
    drop(dir);
    // A second create/drop proves the first drop left nothing wedged.
    let dir =
        JmapDirectory::create("http://127.0.0.1:1", Some("admin"), Some("pw")).expect("directory");
    assert!(dir.is_available(), "the directory is configured");
    drop(dir);
}
