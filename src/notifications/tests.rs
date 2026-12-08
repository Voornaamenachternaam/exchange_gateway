use super::{
    Arc, Duration, HashSet, MAX_CLIENT_WATERMARK, NotificationEvent, PushConfig, PushDelivery,
    PushDeliveryStatus, PushNotifier, SubscriptionKind, SubscriptionManager,
};

fn mk(owner: &str, folder: &str, item: &str) -> NotificationEvent {
    NotificationEvent::ItemCreated {
        owner: owner.to_string(),
        folder_id: folder.to_string(),
        item_id: item.to_string(),
        change_key: "1".to_string(),
    }
}

#[tokio::test]
async fn test_subscribe_pull_and_unsubscribe() {
    let mgr = SubscriptionManager::new();
    let sub_id = mgr
        .subscribe("alice", SubscriptionKind::Pull, None, None, Some(1))
        .await;
    assert_eq!(mgr.active_count().await, 1);
    assert!(mgr.subscription_kind(&sub_id, "alice").await.is_some());
    assert!(mgr.subscription_kind(&sub_id, "mallory").await.is_none());
    assert!(mgr.unsubscribe(&sub_id, "alice").await);
    assert_eq!(mgr.active_count().await, 0);
}

#[tokio::test]
async fn test_pull_drains_filtered_events() {
    let mgr = SubscriptionManager::new();
    let sub_id = mgr
        .subscribe(
            "alice",
            SubscriptionKind::Pull,
            Some(HashSet::from(["inbox".to_string()])),
            Some(HashSet::from(["CreatedEvent".to_string()])),
            Some(1),
        )
        .await;
    mgr.publish(mk("alice", "inbox", "i1"));
    mgr.publish(mk("alice", "calendar", "i2")); // folder filter: dropped
    mgr.publish(NotificationEvent::ItemModified {
        owner: "alice".to_string(),
        folder_id: "inbox".to_string(),
        item_id: "i3".to_string(),
        change_key: "1".to_string(),
    }); // type filter: dropped
    mgr.publish(mk("bob", "inbox", "i4")); // owner filter: dropped

    let (events, prev, last, more) = mgr.pull_events(&sub_id, "alice").await.unwrap();
    assert_eq!(prev, 0);
    assert_eq!(last, 1);
    assert!(!more);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], NotificationEvent::ItemCreated { .. }));

    // Second pull returns nothing new.
    let (events2, prev2, last2, more2) = mgr.pull_events(&sub_id, "alice").await.unwrap();
    assert!(events2.is_empty());
    assert_eq!(prev2, last);
    assert_eq!(last2, last);
    assert!(!more2);

    assert!(mgr.unsubscribe(&sub_id, "alice").await);
}

#[tokio::test]
async fn test_pull_unknown_subscription() {
    let mgr = SubscriptionManager::new();
    assert!(mgr.pull_events("nope", "alice").await.is_none());
}

#[tokio::test]
async fn test_streaming_recv_one() {
    let mgr = SubscriptionManager::new();
    let sub_id = mgr
        .subscribe("alice", SubscriptionKind::Streaming, None, None, None)
        .await;
    mgr.publish(mk("alice", "inbox", "i1"));
    let got = mgr
        .recv_one_streaming(&sub_id, "alice", Duration::from_millis(50))
        .await
        .unwrap();
    assert!(got.is_some());
    let idle = mgr
        .recv_one_streaming(&sub_id, "alice", Duration::from_millis(50))
        .await
        .unwrap();
    assert!(idle.is_none());
    assert!(mgr.unsubscribe(&sub_id, "alice").await);
}

#[tokio::test]
async fn test_publish_to_no_subscribers_is_safe() {
    let mgr = SubscriptionManager::new();
    mgr.publish(mk("alice", "inbox", "i1"));
    assert_eq!(mgr.active_count().await, 0);
}

/// IDOR guard: a caller who merely knows a subscription id but is not its
/// owner must not be able to delete it (the subscription must survive).
#[tokio::test]
async fn test_unsubscribe_is_owner_scoped_no_idor() {
    let mgr = SubscriptionManager::new();
    let alice_sub = mgr
        .subscribe("alice", SubscriptionKind::Pull, None, None, Some(5))
        .await;
    let bob_sub = mgr
        .subscribe("bob", SubscriptionKind::Pull, None, None, Some(5))
        .await;
    assert_eq!(mgr.active_count().await, 2);

    // Mallory (an attacker) knows alice's subscription id and tries to
    // unsubscribe it. The call must return false AND leave alice's
    // subscription intact.
    assert!(!mgr.unsubscribe(&alice_sub, "mallory").await);
    assert_eq!(
        mgr.subscription_kind(&alice_sub, "alice").await,
        Some(SubscriptionKind::Pull),
        "alice's subscription must survive an attacker's unsubscribe"
    );
    assert_eq!(mgr.active_count().await, 2, "no subscription was deleted");

    // Bob cannot unsubscribe alice's subscription either.
    assert!(!mgr.unsubscribe(&alice_sub, "bob").await);
    assert_eq!(
        mgr.subscription_kind(&alice_sub, "alice").await,
        Some(SubscriptionKind::Pull)
    );

    // Only alice can remove her own.
    assert!(mgr.unsubscribe(&alice_sub, "alice").await);
    assert_eq!(mgr.active_count().await, 1);
    assert_eq!(mgr.subscription_kind(&alice_sub, "alice").await, None);

    // bob's sub is unaffected.
    assert_eq!(
        mgr.subscription_kind(&bob_sub, "bob").await,
        Some(SubscriptionKind::Pull)
    );
    assert!(mgr.unsubscribe(&bob_sub, "bob").await);
}

/// Watermark reconciliation advances the internal cursor to the client's
/// higher watermark so newly-emitted events never collide with sequences
/// the client already consumed (avoids duplicate/skipped after a restart).
#[tokio::test]
async fn test_pull_events_from_advances_watermark_to_client() {
    let mgr = SubscriptionManager::new();
    let sub_id = mgr
        .subscribe("alice", SubscriptionKind::Pull, None, None, Some(5))
        .await;

    // Client claims to have already consumed up to watermark 50 (e.g. via a
    // prior server incarnation). With no events buffered, the first pull
    // must reconcile prev -> 50 and emit nothing new.
    let (events, prev, last, more) = mgr
        .pull_events_from(&sub_id, "alice", Some(50))
        .await
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(prev, 50, "internal watermark advanced to client cursor");
    assert_eq!(last, 50);
    assert!(!more);

    // Now publish two matching events; they must carry watermarks 51 and 52
    // (strictly greater than the client's 50 — no collision with prior 1..50).
    mgr.publish(mk("alice", "inbox", "i1"));
    mgr.publish(mk("alice", "inbox", "i2"));
    let (events, prev, last, _more) = mgr.pull_events(&sub_id, "alice").await.unwrap();
    assert_eq!(prev, 50);
    assert_eq!(events.len(), 2);
    assert_eq!(last, 52);

    assert!(mgr.unsubscribe(&sub_id, "alice").await);
}

/// Reconciliation never moves the cursor backwards: a client that reports a
/// *lower* watermark (replay/stale echo) is ignored so already-delivered
/// events are not re-emitted.
#[tokio::test]
async fn test_pull_events_from_never_regresses_watermark() {
    let mgr = SubscriptionManager::new();
    let sub_id = mgr
        .subscribe("alice", SubscriptionKind::Pull, None, None, Some(5))
        .await;
    mgr.publish(mk("alice", "inbox", "i1"));
    let (events, _prev, last, _) = mgr.pull_events(&sub_id, "alice").await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(last, 1);

    // Client echoes a stale watermark 0 (smaller than our internal 1).
    // No events buffered; the watermark must stay at 1, not regress to 0.
    let (events, prev, last2, _) = mgr
        .pull_events_from(&sub_id, "alice", Some(0))
        .await
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(prev, 1, "watermark must not regress");
    assert_eq!(last2, 1);

    assert!(mgr.unsubscribe(&sub_id, "alice").await);
}

/// An absurd client watermark (near u64::MAX) is clamped so the per-event
/// `+ 1` increments never overflow `u64` (and thus never panic a debug
/// build); it is otherwise accepted as a high cursor.
#[tokio::test]
async fn test_pull_events_from_clamps_absurd_watermark_without_overflow() {
    let mgr = SubscriptionManager::new();
    let sub_id = mgr
        .subscribe("alice", SubscriptionKind::Pull, None, None, Some(5))
        .await;
    // Claim up to u64::MAX; must not panic, and one new event gets a
    // watermark that is MAX_CLIENT_WATERMARK + 1 (no overflow).
    let client = u64::MAX;
    let (events, prev, last, _) = mgr
        .pull_events_from(&sub_id, "alice", Some(client))
        .await
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(prev, MAX_CLIENT_WATERMARK);
    assert_eq!(last, MAX_CLIENT_WATERMARK);

    mgr.publish(mk("alice", "inbox", "i1"));
    let (events, _prev, last, _) = mgr.pull_events(&sub_id, "alice").await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(last, MAX_CLIENT_WATERMARK + 1);

    assert!(mgr.unsubscribe(&sub_id, "alice").await);
}

/// A filtered event arriving during the streaming receive wait must NOT end
/// the turn early — the wait continues for the remaining budget, and only a
/// genuine idle (no events at all within `timeout`) yields `Ok(None)`.
/// Without this, a busy mailbox would trigger a keep-alive storm.
#[tokio::test]
async fn test_streaming_filtered_event_does_not_end_turn_early() {
    let mgr = SubscriptionManager::new();
    // Subscribe to a single folder so the other folder's events are filtered.
    let sub_id = mgr
        .subscribe(
            "alice",
            SubscriptionKind::Streaming,
            Some(HashSet::from(["inbox".to_string()])),
            None,
            None,
        )
        .await;

    let timeout = Duration::from_millis(300);
    // Nothing published at all → genuine idle → Ok(None) after ~timeout.
    let t0 = std::time::Instant::now();
    let idle = mgr
        .recv_one_streaming(&sub_id, "alice", timeout)
        .await
        .unwrap();
    let elapsed_idle = t0.elapsed();
    assert!(idle.is_none(), "no events at all => idle None");
    assert!(
        elapsed_idle >= Duration::from_millis(250),
        "genuine idle must wait the full timeout, elapsed {:?}",
        elapsed_idle
    );

    // Now publish several events that are FILTERED OUT (wrong owner) close
    // together within the turn. The receiver must keep waiting for the
    // remaining budget and NOT return Ok(None) the instant the first
    // filtered event arrives. Then publish a MATCHING event and confirm it
    // is delivered.
    let mgr2 = mgr.clone();
    let sub_id2 = sub_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        // filtered: belongs to bob, not alice
        mgr2.publish(mk("bob", "inbox", "noise-1"));
        mgr2.publish(mk("bob", "inbox", "noise-2"));
        mgr2.publish(mk("bob", "inbox", "noise-3"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        // matching: alice + inbox
        mgr2.publish(mk("alice", "inbox", "real-1"));
    });

    let t1 = std::time::Instant::now();
    let got = mgr
        .recv_one_streaming(&sub_id, "alice", Duration::from_millis(500))
        .await
        .unwrap();
    let elapsed = t1.elapsed();
    assert!(
        got.is_some(),
        "a matching event must be delivered despite preceding filtered events"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "should return on the matching event, not idle-time-out (elapsed {:?})",
        elapsed
    );
    // The next event must be "noise" events already drained/dropped; a
    // fresh idle returns None after the full timeout (no premature return).
    let _ = sub_id2;

    assert!(mgr.unsubscribe(&sub_id, "alice").await);
}

/// In-memory push notifier that appends every delivered `PushDelivery` to a
/// shared buffer, so tests can assert delivery contents without a real HTTP
/// callback endpoint.
struct RecordingNotifier {
    deliveries: Arc<tokio::sync::Mutex<Vec<PushDelivery>>>,
}

#[async_trait::async_trait]
impl PushNotifier for RecordingNotifier {
    async fn deliver(&self, delivery: PushDelivery) -> Result<PushDeliveryStatus, ()> {
        self.deliveries.lock().await.push(delivery);
        Ok(PushDeliveryStatus::Delivered)
    }
}

/// Push notifier that always reports `Unsubscribed` (the client asked to stop).
struct RecordingUnsubscribingNotifier;

#[async_trait::async_trait]
impl PushNotifier for RecordingUnsubscribingNotifier {
    async fn deliver(&self, _delivery: PushDelivery) -> Result<PushDeliveryStatus, ()> {
        Ok(PushDeliveryStatus::Unsubscribed)
    }
}

fn push_config(url: &str) -> PushConfig {
    PushConfig {
        url: url.to_string(),
        status_frequency_minutes: 60,
        caller_data: None,
    }
}

#[tokio::test]
async fn test_push_without_notifier_returns_none() {
    let mgr = SubscriptionManager::new();
    let sub_id = mgr
        .subscribe_push(
            "alice",
            None,
            None,
            push_config("http://127.0.0.1:9/callback"),
        )
        .await;
    assert!(sub_id.is_none(), "push requires an installed notifier");
    assert_eq!(mgr.active_count().await, 0);
}

#[tokio::test]
async fn test_push_delivers_matching_events_to_notifier() {
    let deliveries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let notifier: Arc<dyn PushNotifier> = Arc::new(RecordingNotifier {
        deliveries: deliveries.clone(),
    });
    let mgr = SubscriptionManager::new().with_push_notifier(notifier);

    let sub_id = mgr
        .subscribe_push(
            "alice",
            Some(HashSet::from(["inbox".to_string()])),
            Some(HashSet::from(["CreatedEvent".to_string()])),
            push_config("http://127.0.0.1:9/callback"),
        )
        .await
        .expect("push with notifier must succeed");

    // Publish: one matching, one wrong-folder, one wrong-owner, one wrong-type.
    mgr.publish(mk("alice", "inbox", "i1"));
    mgr.publish(mk("alice", "calendar", "i2"));
    mgr.publish(mk("bob", "inbox", "i3"));
    mgr.publish(NotificationEvent::ItemModified {
        owner: "alice".to_string(),
        folder_id: "inbox".to_string(),
        item_id: "i4".to_string(),
        change_key: "1".to_string(),
    });

    // The delivery task runs concurrently; poll until the expected single
    // delivery arrives.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let d = deliveries.lock().await;
        if !d.is_empty() {
            break;
        }
        drop(d);
        if tokio::time::Instant::now() > deadline {
            panic!("push delivery not observed within timeout");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let d = deliveries.lock().await;
    // Exactly one item event batch is expected (filters drop the other three).
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].subscription_id, sub_id);
    assert_eq!(d[0].url, "http://127.0.0.1:9/callback");
    assert_eq!(d[0].events.len(), 1);
    assert!(matches!(
        d[0].events[0].0,
        NotificationEvent::ItemCreated { .. }
    ));
    drop(d);

    assert!(mgr.unsubscribe(&sub_id, "alice").await);
}

#[tokio::test]
async fn test_push_unsubscribe_stops_delivery_task() {
    let deliveries = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let notifier: Arc<dyn PushNotifier> = Arc::new(RecordingNotifier {
        deliveries: deliveries.clone(),
    });
    let mgr = SubscriptionManager::new().with_push_notifier(notifier);

    let sub_id = mgr
        .subscribe_push(
            "alice",
            None,
            None,
            push_config("http://127.0.0.1:9/callback"),
        )
        .await
        .expect("push with notifier must succeed");
    assert_eq!(mgr.active_count().await, 1);

    // A single matching event should be delivered.
    mgr.publish(mk("alice", "inbox", "i1"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if !deliveries.lock().await.is_empty() {
            break;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("push delivery not observed within timeout");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Unsubscribe must signal the delivery task to stop; verify the
    // subscription is gone after the cancel signal propagates.
    assert!(mgr.unsubscribe(&sub_id, "alice").await);
    assert_eq!(mgr.active_count().await, 0);

    // Let the cancel signal propagate so the delivery task observes it and
    // exits before we publish a further event. (Publishing concurrently
    // with unsubscribe races the task's `select!`, so we settle first.)
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The cancel signal must actually stop the delivery task: a further
    // matching event produces no new delivery.
    let before = deliveries.lock().await.len();
    mgr.publish(mk("alice", "inbox", "i2"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        deliveries.lock().await.len(),
        before,
        "no delivery may follow unsubscribe"
    );
}

/// A client callback that answers `SubscriptionStatus=Unsubscribe` must
/// terminate the delivery task, mirroring how a real EWS client stops a push
/// subscription it no longer wants.
#[tokio::test]
async fn test_push_client_unsubscribe_response_stops_task() {
    let unsub_notifier: Arc<dyn PushNotifier> = Arc::new(RecordingUnsubscribingNotifier);
    let mgr = SubscriptionManager::new().with_push_notifier(unsub_notifier);

    mgr.subscribe_push(
        "alice",
        None,
        None,
        push_config("http://127.0.0.1:9/callback"),
    )
    .await
    .expect("push with notifier must succeed");
    assert_eq!(mgr.active_count().await, 1);

    // A single event triggers delivery of the Unsubscribe response; the delivery
    // task then removes the subscription itself, so `active_count` drops to
    // zero without waiting for the reaper's 60s sweep.
    mgr.publish(mk("alice", "inbox", "i1"));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while mgr.active_count().await != 0 {
        if tokio::time::Instant::now() > deadline {
            panic!("push subscription was not removed after client unsubscribe");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
