//! Per-user cache reclamation (ROADMAP item 14).
//!
//! The JMAP session and identity caches used to be plain `DashMap`s whose
//! entries were only ever REPLACED: an expired entry stayed in the map until
//! the same user authenticated again, so a high-cardinality user churn grew
//! both maps without bound. They are now `moka` caches whose TTL and capacity
//! actually reclaim entries. These tests drive the churn and assert the counts.

use super::{JmapClient, SecretString, Value, json};
use std::time::Duration;

fn session_json(base: &str) -> Value {
    json!({
        "apiUrl": base,
        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
        "uploadUrl": format!("{base}/upload/{{accountId}}"),
        "eventSourceUrl": format!("{base}/eventsource"),
        "state": "s",
        "username": "u",
        "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
        "primaryAccounts": {},
        "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
    })
}

/// Stub serving `/session` plus the JMAP API endpoint (the session's `apiUrl`
/// is the base origin, so the POST lands on `/`). Every `Identity/get`
/// answers one identity for the requested account.
async fn spawn_cache_stub() -> String {
    use axum::routing::{get, post};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(session_json(&base))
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
            let args = call.get(1).cloned().unwrap_or(Value::Null);
            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
            let account = args
                .get("accountId")
                .and_then(|v| v.as_str())
                .unwrap_or("a");
            let result = match name {
                "Identity/get" => json!({
                    "accountId": account,
                    "list": [{"id": "i1", "name": "U", "email": "u@example.com"}],
                }),
                _ => json!({"accountId": account}),
            };
            responses.push(json!([name, result, cid]));
        }
        axum::Json(json!({"methodResponses": responses, "sessionState": "s"}))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    base
}

fn client_with_limits(base: &str, ttl: Duration, max_entries: u64) -> JmapClient {
    JmapClient::new(base)
        .expect("client")
        .with_cache_limits(ttl, ttl, max_entries)
}

/// The invariant: an expired per-user session is RECLAIMED, not merely ignored.
/// Mutation caught: drop the TTL from the cache builder (the old behaviour) and
/// the count stays at 64 forever.
#[tokio::test]
async fn session_cache_entries_are_reclaimed_after_expiry() {
    let base = spawn_cache_stub().await;
    let client = client_with_limits(&base, Duration::from_millis(120), 10_000);
    let pw = SecretString::from("pw");

    for i in 0..64 {
        client
            .get_session(&format!("user{i}@example.com"), &pw)
            .await
            .expect("session");
    }
    // `>= 1` rather than `== 64`: the TTL runs on the wall clock, so a runner
    // stalled for more than the TTL mid-population may legitimately expire the
    // earliest entries. The invariant under test is RECLAMATION, which the
    // post-expiry assertion below pins; the lower bound still catches a cache
    // that never stores anything.
    let live = client.session_cache_entries();
    assert!(
        (1..=64).contains(&live),
        "fetched sessions must be cached while live, saw {live}"
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        client.session_cache_entries(),
        0,
        "expired per-user sessions must be reclaimed from the map"
    );
}

/// A TTL alone is not a memory bound: a burst of distinct users inside one TTL
/// window would still pin one session each. The capacity must cap the map.
#[tokio::test]
async fn session_cache_is_capacity_bounded() {
    let base = spawn_cache_stub().await;
    let client = client_with_limits(&base, Duration::from_secs(300), 8);
    let pw = SecretString::from("pw");

    for i in 0..64 {
        client
            .get_session(&format!("user{i}@example.com"), &pw)
            .await
            .expect("session");
    }
    let entries = client.session_cache_entries();
    assert!(
        entries <= 8,
        "session cache must stay within its capacity, saw {entries}"
    );
}

/// The identity cache had the same leak: keyed `username:accountId`, entries
/// were checked against a TTL but never removed.
#[tokio::test]
async fn identity_cache_entries_are_reclaimed_after_expiry() {
    let base = spawn_cache_stub().await;
    let client = client_with_limits(&base, Duration::from_millis(120), 10_000);
    let pw = SecretString::from("pw");

    for i in 0..32 {
        let list = client
            .get_identities(&format!("acct{i}"), "u@example.com", &pw)
            .await
            .expect("identities");
        assert_eq!(list.len(), 1);
    }
    // See the session-cache test: a wall-clock TTL can expire the earliest
    // entries during a slow population, so only the RECLAMATION is exact.
    let live = client.identity_cache_entries();
    assert!(
        (1..=32).contains(&live),
        "fetched identities must be cached while live, saw {live}"
    );

    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        client.identity_cache_entries(),
        0,
        "expired per-account identities must be reclaimed from the map"
    );
}

#[tokio::test]
async fn identity_cache_is_capacity_bounded() {
    let base = spawn_cache_stub().await;
    let client = client_with_limits(&base, Duration::from_secs(300), 4);
    let pw = SecretString::from("pw");

    for i in 0..32 {
        client
            .get_identities(&format!("acct{i}"), "u@example.com", &pw)
            .await
            .expect("identities");
    }
    let entries = client.identity_cache_entries();
    assert!(
        entries <= 4,
        "identity cache must stay within its capacity, saw {entries}"
    );
}

/// A live session is still served from the cache (the reclamation must not turn
/// the cache into a pass-through): one backend fetch for two lookups.
#[tokio::test]
async fn live_session_is_still_shared_from_the_cache() {
    let base = spawn_cache_stub().await;
    let client = client_with_limits(&base, Duration::from_secs(300), 16);
    let pw = SecretString::from("pw");

    let first = client
        .get_session("u@example.com", &pw)
        .await
        .expect("first");
    let second = client
        .get_session("u@example.com", &pw)
        .await
        .expect("second");
    assert!(
        std::sync::Arc::ptr_eq(&first, &second),
        "a live session must be shared by handle"
    );
    assert_eq!(client.session_cache_entries(), 1);
}
