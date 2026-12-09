use super::{
    Arc, JmapClient, JmapEmailPushMonitor, NotificationEvent, Ordering, PushMonitorRegistry,
    SecretString, SseEvent, SubscriptionManager, is_email_frame, parse_sse_frames,
    parse_state_change,
};
use serde_json::{Value, json};

/// Stub JMAP backend for `handle_frame`: serves a session and answers
/// `Email/changes` (one created id `e1`, `s1` → `s2`) plus `Email/get`.
/// When `email_get_fails` is set, `Email/get` is answered with a
/// method-level `serverFail` error, which makes `get_emails` return `Err`
/// after the change set has already been drained.
async fn spawn_push_stub(email_get_fails: bool) -> String {
    use axum::routing::{get, post};

    async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
        axum::Json(json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": {},
            "capabilities": {}
        }))
    }
    async fn api(
        axum::Extension(email_get_fails): axum::Extension<bool>,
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
            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
            match name {
                "Email/changes" => responses.push(json!([
                    "Email/changes",
                    {
                        "accountId": "acc1",
                        "oldState": "s1",
                        "newState": "s2",
                        "created": ["e1"],
                        "updated": [],
                        "destroyed": [],
                        "hasMoreChanges": false
                    },
                    id
                ])),
                "Email/get" => {
                    if email_get_fails {
                        responses.push(json!([
                            "error",
                            { "type": "serverFail", "description": "boom" },
                            id
                        ]));
                    } else {
                        responses.push(json!([
                            "Email/get",
                            {
                                "accountId": "acc1",
                                "state": "s2",
                                "list": [ { "id": "e1", "mailboxIds": { "inbox": true } } ],
                                "notFound": []
                            },
                            id
                        ]));
                    }
                }
                _ => responses.push(json!(["error", { "type": "unknownMethod" }, id])),
            }
        }
        axum::Json(json!({ "methodResponses": responses }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(axum::Extension(email_get_fails))
        .layer(axum::Extension(base.clone()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

fn email_state_frame() -> SseEvent {
    SseEvent {
        event: Some("state".to_string()),
        data: Some(r#"{"@type":"StateChange","changed":{"acc1":{"Email":"s2"}}}"#.to_string()),
    }
}

#[tokio::test]
async fn handle_frame_does_not_advance_state_or_publish_when_get_emails_fails() {
    // A failing Email/get must leave `current_state` untouched and publish
    // nothing: advancing the state would resume the next Email/changes
    // after these ids and lose the notifications forever.
    let base = spawn_push_stub(true).await;
    let jmap = Arc::new(JmapClient::new(&base).unwrap());
    let manager = Arc::new(SubscriptionManager::new());
    let mut rx = manager.subscribe_raw();
    let monitor =
        JmapEmailPushMonitor::new(jmap, "u".into(), SecretString::from("pw"), manager.clone());

    let mut state = "s1".to_string();
    monitor
        .handle_frame("acc1", &mut state, &email_state_frame())
        .await;

    assert_eq!(state, "s1", "state must not advance when Email/get fails");
    assert!(
        rx.try_recv().is_err(),
        "no notification may be published when Email/get fails"
    );
}

#[tokio::test]
async fn handle_frame_advances_state_and_publishes_on_success() {
    let base = spawn_push_stub(false).await;
    let jmap = Arc::new(JmapClient::new(&base).unwrap());
    let manager = Arc::new(SubscriptionManager::new());
    let mut rx = manager.subscribe_raw();
    let monitor =
        JmapEmailPushMonitor::new(jmap, "u".into(), SecretString::from("pw"), manager.clone());

    let mut state = "s1".to_string();
    monitor
        .handle_frame("acc1", &mut state, &email_state_frame())
        .await;

    assert_eq!(state, "s2", "state advances only after a successful fetch");
    let event = rx.try_recv().expect("a notification for the created email");
    match event {
        NotificationEvent::NewMail { item_id, .. } => assert_eq!(item_id, "e1"),
        other => panic!("expected NewMail, got {other:?}"),
    }
}

#[test]
fn parse_sse_frames_splits_frames_and_joins_data_lines() {
    let stream = "event: Email\ndata: {\"a\":\ndata: 1}\r\n\r\nretry: 3000\r\n\r\nevent: Ping\r\ndata: x\r\n\r\n";
    let (frames, rest) = parse_sse_frames(stream);
    assert!(rest.is_empty(), "no partial frame expected");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].event.as_deref(), Some("Email"));
    assert_eq!(frames[0].data.as_deref(), Some("{\"a\":\n1}"));
    assert_eq!(frames[1].event.as_deref(), Some("Ping"));
    assert_eq!(frames[1].data.as_deref(), Some("x"));
}

#[test]
fn parse_sse_frames_keeps_partial_frame_as_rest() {
    let (frames, rest) = parse_sse_frames("event: Email\ndata: {\"sta");
    assert!(frames.is_empty());
    assert!(
        rest.contains("event: Email"),
        "partial frame returned as rest"
    );
}

#[test]
fn parse_state_change_extracts_email_type() {
    let data =
        r#"{"@type":"StateChange","changed":{"acc1":{"Email":"s-42","CalendarEvent":"c-9"}}}"#;
    let sc = parse_state_change(data).expect("valid StateChange");
    assert_eq!(sc.account_id, "acc1");
    assert!(
        sc.changed
            .contains(&("Email".to_string(), "s-42".to_string()))
    );
    assert!(
        sc.changed
            .contains(&("CalendarEvent".to_string(), "c-9".to_string()))
    );
}

#[test]
fn parse_state_change_requires_type_marker() {
    assert!(parse_state_change(r#"{"changed":{"acc1":{"Email":"s-1"}}}"#).is_none());
    assert!(parse_state_change(r#"{"@type":"Foo","changed":{"acc1":{"Email":"s-1"}}}"#).is_none());
}

#[test]
fn parse_state_change_skips_non_string_values() {
    let data = r#"{"@type":"StateChange","changed":{"acc1":{"Email":"s-1","Other":3}}}"#;
    let sc = parse_state_change(data).expect("valid StateChange");
    assert_eq!(sc.changed, vec![("Email".to_string(), "s-1".to_string())]);
}

#[test]
fn parse_state_change_rejects_malformed() {
    assert!(parse_state_change("not json").is_none());
    assert!(parse_state_change("{}").is_none());
    assert!(parse_state_change(r#"{"changed":{}}"#).is_none());
}

#[test]
fn is_email_frame_uses_state_event_data() {
    let frame = SseEvent {
        event: Some("state".to_string()),
        data: Some(r#"{"@type":"StateChange","changed":{"acc1":{"Email":"s-99"}}}"#.to_string()),
    };
    assert!(is_email_frame(&frame));

    let non_email = SseEvent {
        event: Some("state".to_string()),
        data: Some(
            r#"{"@type":"StateChange","changed":{"acc1":{"CalendarEvent":"c-1"}}}"#.to_string(),
        ),
    };
    assert!(!is_email_frame(&non_email));
}

#[test]
fn is_email_frame_tolerates_legacy_email_name() {
    let frame = SseEvent {
        event: Some("Email".to_string()),
        data: None,
    };
    assert!(is_email_frame(&frame));
}

#[tokio::test]
async fn registry_deduplicates_and_cancels_when_last_sink_releases() {
    let registry = PushMonitorRegistry::new();
    // The monitor never successfully connects to this unroutable loopback
    // endpoint; the reconnect loop idles, which is exactly the shape needed
    // to exercise the registry refcount logic without network access.
    let jmap = Arc::new(JmapClient::new("http://127.0.0.1:1").expect("client"));
    let manager = Arc::new(SubscriptionManager::new());

    registry.ensure_email_monitor(
        jmap.clone(),
        "user".into(),
        SecretString::from("pw"),
        manager.clone(),
    );
    registry.ensure_email_monitor(
        jmap.clone(),
        "user".into(),
        SecretString::from("pw"),
        manager.clone(),
    );
    assert_eq!(registry.monitors.len(), 1, "deduplicates per mailbox");
    assert_eq!(
        registry
            .monitors
            .get("user")
            .unwrap()
            .sinks
            .load(Ordering::Relaxed),
        2
    );

    registry.release_email_monitor("user");
    assert_eq!(registry.monitors.len(), 1, "first release keeps monitor");
    registry.release_email_monitor("user");
    assert!(registry.monitors.is_empty(), "last release cancels monitor");
    registry.release_email_monitor("user");
    assert!(
        registry.monitors.is_empty(),
        "release of absent mailbox is a no-op"
    );
}

/// AGENTS concurrency rule: a concurrent last-release must not remove a
/// monitor that a simultaneous acquire just incremented. The old
/// `fetch_sub`-then-`remove` sequence had a window where an `ensure` could
/// bump the refcount to 1 and then lose the entry to the release's `remove`,
/// silently stopping NewMail delivery for the new sink. `remove_if` performs
/// the decrement and removal under one shard lock.
///
/// Invariant: while a lease is held, the registry MUST contain its monitor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_acquire_release_never_drops_a_live_monitor() {
    let registry = Arc::new(PushMonitorRegistry::new());
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let registry = Arc::clone(&registry);
        tasks.push(tokio::spawn(async move {
            let jmap = Arc::new(JmapClient::new("http://127.0.0.1:1").unwrap());
            let manager = Arc::new(SubscriptionManager::new());
            for _ in 0..200 {
                let lease = registry.acquire(
                    Arc::clone(&jmap),
                    "u@example.com".to_string(),
                    SecretString::from("pw"),
                    Arc::clone(&manager),
                );
                assert!(
                    registry.monitor_count() >= 1,
                    "a live lease must always be backed by a registry entry"
                );
                drop(lease);
                tokio::task::yield_now().await;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(registry.monitor_count(), 0, "all leases released");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while registry.live_task_count() != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("released monitor tasks must exit");
}
