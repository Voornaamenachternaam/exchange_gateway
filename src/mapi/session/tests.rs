use super::{
    Duration, FolderKind, Handle, HandleKind, MapiNotificationSink, NT_NEW_MAIL, NT_OBJECT_CREATED,
    NT_OBJECT_MODIFIED, NT_OBJECT_MOVED, NotificationEvent, NotificationScope, SessionManager,
    SessionPrincipal, Uuid, broadcast,
};

fn principal(email: &str) -> SessionPrincipal {
    SessionPrincipal {
        email: email.into(),
        basic_auth: true,
    }
}

fn table_handle() -> Handle {
    Handle::Table {
        kind: FolderKind::Mail,
        is_hierarchy: false,
        is_contents: true,
        parent_handle: -1,
        parent_backend_id: String::new(),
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
    }
}

#[test]
fn set_logon_id_roundtrips() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    assert!(mgr.set_logon_id(&id, 7));
    let snap = mgr.get(&id).expect("session");
    assert_eq!(snap.logon_id, Some(7));
    // Setting again on a vanished session reports false.
    let stray = Uuid::new_v4();
    assert!(!mgr.set_logon_id(&stray, 1));
}

/// A receive-folder table read is the SLOW half of a `SetReceiveFolder`: a
/// snapshot that started before a mutation must not be adopted afterwards, or
/// the session would revert to the previous folder id the store no longer
/// holds.
#[test]
fn stale_receive_folder_snapshot_is_not_adopted_after_a_mutation() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    // The concurrent mutation: SetReceiveFolder("IPM.Note", 42) committed and
    // mirrored while the read was in flight.
    mgr.with_session_mut(&id, |s| s.set_receive_folder("IPM.Note", 42, 7))
        .expect("session");
    let adopted = mgr
        .with_session_mut(&id, |s| {
            s.replace_receive_folders_if_unchanged(
                generation,
                1,
                vec![("ipm.note".to_string(), "IPM.Note".to_string(), 9, 1)],
            )
        })
        .expect("session");
    assert!(!adopted, "the older snapshot must be refused");
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM.Note"))
        .flatten();
    assert_eq!(
        row.map(|(fid, _)| fid),
        Some(42),
        "the newer registration survives"
    );
    // A snapshot read from the CURRENT generation is adopted normally.
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let adopted = mgr
        .with_session_mut(&id, |s| {
            s.replace_receive_folders_if_unchanged(
                generation,
                2,
                vec![("ipm.note".to_string(), "IPM.Note".to_string(), 9, 1)],
            )
        })
        .expect("session");
    assert!(adopted);
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM.Note"))
        .flatten();
    assert_eq!(row.map(|(fid, _)| fid), Some(9));
}

/// §3.3.5.6 spooler locks are per MAILBOX: two accounts may use the same
/// message id, and one account's lock must never block the other's.
#[test]
fn spooler_locks_are_scoped_to_the_mailbox() {
    let mgr = SessionManager::new();
    let a = mgr.create(principal("a@example.com"));
    let b = mgr.create(principal("b@example.com"));
    let a2 = mgr.create(principal("A@Example.com "));
    assert!(mgr.lock_message(a, 7));
    assert!(
        mgr.lock_message(b, 7),
        "another mailbox's identical message id is not blocked"
    );
    assert!(
        !mgr.lock_message(a2, 7),
        "a second session on the SAME mailbox is refused"
    );
    assert!(
        mgr.lock_message(a, 7),
        "re-locking by the holder is a no-op success"
    );
    assert_eq!(mgr.message_lock_owner("a@example.com", 7), Some(a));
    assert_eq!(mgr.message_lock_owner("b@example.com", 7), Some(b));
    assert!(mgr.unlock_message(a, 7));
    assert!(
        mgr.lock_message(a2, 7),
        "the same mailbox can take the lock once released"
    );
    assert_eq!(mgr.message_lock_owner("a@example.com", 7), Some(a2));
}

#[test]
fn with_session_mut_alloc_and_free_handle() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let idx = mgr
        .with_session_mut(&id, |s| {
            s.alloc_handle(Handle::Folder {
                backend_id: "inbox".into(),
                kind: FolderKind::Mail,
            })
        })
        .expect("session");
    assert_eq!(idx, Some(0));
    let snap = mgr.get(&id).expect("session");
    assert!(snap.handles.contains_key(&0));
    // free it
    let freed = mgr
        .with_session_mut(&id, |s| s.free_handle(0))
        .expect("session");
    assert!(freed);
    let snap = mgr.get(&id).expect("session");
    assert!(!snap.handles.contains_key(&0));
}

#[test]
fn with_session_mut_updates_table_column_set_and_cursor() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    // Install a table handle at client-chosen index 5.
    mgr.with_session_mut(&id, |s| {
        s.set_handle(5, table_handle());
    })
    .expect("session");
    // Replace the column set and advance the cursor atomically.
    mgr.with_session_mut(&id, |s| {
        if let Some(Handle::Table {
            column_set, cursor, ..
        }) = s.handle_mut(5)
        {
            column_set.push(crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_STRING,
                0x0037,
            ));
            *cursor = 3;
        }
    })
    .expect("session");
    // Verify via the read-snapshot.
    let snap = mgr.get(&id).expect("session");
    let Handle::Table {
        column_set, cursor, ..
    } = snap.handles.get(&5).unwrap()
    else {
        panic!("expected table handle");
    };
    assert_eq!(column_set.len(), 1);
    assert_eq!(*cursor, 3);
}

#[test]
fn with_handle_records_handle_kind() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    mgr.with_session_mut(&id, |s| {
        s.set_handle(
            2,
            Handle::Message {
                backend_id: "M-123".into(),
                mailbox_id: "I".into(),
                kind: FolderKind::Mail,
                is_new: false,
            },
        );
    })
    .expect("session");
    let kind = mgr
        .with_handle(&id, 2, |h| h.kind())
        .expect("handle present");
    assert_eq!(kind, HandleKind::Message);
    // A handle that was never installed returns None despite the session existing.
    assert!(mgr.with_handle(&id, 9, |_| ()).is_none());
}

#[test]
fn alloc_handle_fills_lowest_free_index() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let a = mgr
        .with_session_mut(&id, |s| s.alloc_handle(table_handle()))
        .unwrap()
        .unwrap();
    let b = mgr
        .with_session_mut(&id, |s| s.alloc_handle(table_handle()))
        .unwrap()
        .unwrap();
    let c = mgr
        .with_session_mut(&id, |s| s.alloc_handle(table_handle()))
        .unwrap()
        .unwrap();
    assert_eq!([a, b, c], [0u8, 1, 2]);
    // Free index 1, the next alloc reuses 1.
    mgr.with_session_mut(&id, |s| s.free_handle(1)).unwrap();
    let d = mgr
        .with_session_mut(&id, |s| s.alloc_handle(table_handle()))
        .unwrap()
        .unwrap();
    assert_eq!(d, 1u8);
}

#[test]
fn create_and_get_roundtrip() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    assert_eq!(mgr.len(), 1);
    let snap = mgr.get(&id).expect("session present");
    assert_eq!(snap.principal.email, "u@example.com");
}

#[test]
fn remove_zeroizes_principal() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("secret@example.com"));
    assert!(mgr.remove(&id));
    assert!(mgr.get(&id).is_none());
    assert!(mgr.is_empty());
}

#[test]
fn get_missing_returns_none() {
    let mgr = SessionManager::new();
    let id = Uuid::new_v4();
    assert!(mgr.get(&id).is_none());
}

#[test]
fn sweep_idle_removes_old_sessions() {
    let mgr = SessionManager::with_ttl(Duration::from_millis(1));
    let id = mgr.create(principal("u@example.com"));
    std::thread::sleep(Duration::from_millis(5));
    let removed = mgr.sweep_idle();
    assert_eq!(removed, 1);
    assert!(mgr.get(&id).is_none());
}

#[test]
fn sweep_idle_keeps_active_sessions() {
    let mgr = SessionManager::with_ttl(Duration::from_secs(60));
    let _id = mgr.create(principal("u@example.com"));
    assert_eq!(mgr.sweep_idle(), 0);
    assert_eq!(mgr.len(), 1);
}

fn feed() -> (
    std::sync::Arc<crate::notifications::SubscriptionManager>,
    broadcast::Receiver<NotificationEvent>,
) {
    let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
    let rx = mgr.subscribe_raw();
    (mgr, rx)
}

#[tokio::test]
async fn notification_sink_accepts_owner_types_folder() {
    let (mgr, _rx) = feed();
    let sink = MapiNotificationSink::new(
        "u@example.com".into(),
        NT_NEW_MAIL | NT_OBJECT_CREATED,
        NotificationScope::WholeStore,
        3,
        mgr.subscribe_raw(),
    );
    let ev = NotificationEvent::NewMail {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-1".into(),
        change_key: String::new(),
    };
    assert!(sink.accepts(&ev));
}

#[tokio::test]
async fn notification_sink_rejects_other_owner() {
    let (mgr, _rx) = feed();
    let sink = MapiNotificationSink::new(
        "u@example.com".into(),
        NT_NEW_MAIL,
        NotificationScope::WholeStore,
        0,
        mgr.subscribe_raw(),
    );
    let ev = NotificationEvent::NewMail {
        owner: "other@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-1".into(),
        change_key: String::new(),
    };
    assert!(!sink.accepts(&ev));
}

#[tokio::test]
async fn notification_sink_rejects_unrequested_type() {
    let (mgr, _rx) = feed();
    let sink = MapiNotificationSink::new(
        "u@example.com".into(),
        NT_OBJECT_CREATED, // only Created requested
        NotificationScope::WholeStore,
        0,
        mgr.subscribe_raw(),
    );
    let ev = NotificationEvent::NewMail {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-1".into(),
        change_key: String::new(),
    };
    assert!(!sink.accepts(&ev), "NewMail not in the requested bitmask");
}

#[tokio::test]
async fn notification_sink_folder_scope_filters_match() {
    let (mgr, _rx) = feed();
    // Option 2 scope: the client-requested row id (not a backend id), so the
    // sink matches even if no folder handle is open at registration time.
    let inbox_row = crate::mapi::store::folder_id_from_backend("inbox");
    let sink = MapiNotificationSink::new(
        "u@example.com".into(),
        NT_OBJECT_CREATED,
        NotificationScope::Folder(inbox_row),
        0,
        mgr.subscribe_raw(),
    );
    let inbox_ev = NotificationEvent::ItemCreated {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-1".into(),
        change_key: String::new(),
    };
    let other_ev = NotificationEvent::ItemCreated {
        owner: "u@example.com".into(),
        folder_id: "sent".into(),
        item_id: "M-2".into(),
        change_key: String::new(),
    };
    assert!(sink.accepts(&inbox_ev));
    assert!(!sink.accepts(&other_ev));
}

#[tokio::test]
async fn notification_sink_folder_scope_matches_move_source_or_dest() {
    // Option 2: a Moved/Copied event matches the requested folder when it is
    // EITHER the destination or the source, mirroring EWS folder-filter
    // semantics, AND the comparison is by row id (no open handle needed).
    let (mgr, _rx) = feed();
    let inbox_row = crate::mapi::store::folder_id_from_backend("inbox");
    let sink = MapiNotificationSink::new(
        "u@example.com".into(),
        NT_OBJECT_MOVED,
        NotificationScope::Folder(inbox_row),
        0,
        mgr.subscribe_raw(),
    );
    // inbox is the destination of an inbox<-trash move: matches.
    let moved_to_inbox = NotificationEvent::ItemMoved {
        owner: "u@example.com".into(),
        new_folder_id: "inbox".into(),
        new_item_id: "M-1".into(),
        old_folder_id: "trash".into(),
        old_item_id: "M-1".into(),
        change_key: String::new(),
    };
    // inbox is the source of an inbox->trash move: also matches.
    let moved_from_inbox = NotificationEvent::ItemMoved {
        owner: "u@example.com".into(),
        new_folder_id: "trash".into(),
        new_item_id: "M-2".into(),
        old_folder_id: "inbox".into(),
        old_item_id: "M-2".into(),
        change_key: String::new(),
    };
    let moved_elsewhere = NotificationEvent::ItemMoved {
        owner: "u@example.com".into(),
        new_folder_id: "sent".into(),
        new_item_id: "M-3".into(),
        old_folder_id: "trash".into(),
        old_item_id: "M-3".into(),
        change_key: String::new(),
    };
    assert!(
        sink.accepts(&moved_to_inbox),
        "move into the requested folder matches"
    );
    assert!(
        sink.accepts(&moved_from_inbox),
        "move out of the requested folder matches"
    );
    assert!(
        !sink.accepts(&moved_elsewhere),
        "move not involving the requested folder does not match"
    );
}

#[tokio::test]
async fn notification_sink_owner_match_is_case_insensitive() {
    // The sink owner (session principal email) and the event owner
    // (publish_event caller) must compare equal regardless of case/whitespace
    // so a divergence never drops a notification.
    let (mgr, _rx) = feed();
    let sink = MapiNotificationSink::new(
        "  U@Example.COM ".into(),
        NT_NEW_MAIL,
        NotificationScope::WholeStore,
        0,
        mgr.subscribe_raw(),
    );
    let ev = NotificationEvent::NewMail {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-1".into(),
        change_key: String::new(),
    };
    assert!(
        sink.accepts(&ev),
        "case/whitespace-divergent owners still match after canonicalisation"
    );
}

#[tokio::test]
async fn notification_sink_pump_buffers_and_drain_one_consumes() {
    let (mgr, _rx) = feed();
    let mut sink = MapiNotificationSink::new(
        "u@example.com".into(),
        NT_NEW_MAIL,
        NotificationScope::WholeStore,
        0,
        mgr.subscribe_raw(),
    );
    mgr.publish(NotificationEvent::NewMail {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-1".into(),
        change_key: String::new(),
    });
    mgr.publish(NotificationEvent::NewMail {
        owner: "other@example.com".into(), // filtered (wrong owner)
        folder_id: "inbox".into(),
        item_id: "M-2".into(),
        change_key: String::new(),
    });
    assert_eq!(sink.pump(), 1);
    assert!(sink.has_pending());
    let drained = sink.drain_one().expect("pending event");
    assert_eq!(drained.owner(), "u@example.com");
    assert!(sink.drain_one().is_none());
    assert!(!sink.has_pending());
}

#[tokio::test]
async fn notification_sink_lagged_resync_does_not_panic() {
    // Reach the `Lagged` branch directly: a capacity-2 broadcast channel,
    // over-published before any receive, overwrites the oldest slots so the
    // next `try_recv` returns `TryRecvError::Lagged`. The sink must resync
    // (keep the un-overwritten tail) and never panic. (SubscriptionManager's
    // own channel capacity is 8192, so it can never trigger Lagged from a
    // test that publishes only a handful of events.)
    let (tx, rx) = broadcast::channel::<NotificationEvent>(2);
    let mut sink = MapiNotificationSink::new(
        "u@example.com".into(),
        NT_NEW_MAIL,
        NotificationScope::WholeStore,
        0,
        rx,
    );
    for i in 0..5 {
        let _ = tx.send(NotificationEvent::NewMail {
            owner: "u@example.com".into(),
            folder_id: "inbox".into(),
            item_id: format!("M-{i}"),
            change_key: String::new(),
        });
    }
    // The receiver lagged: only the last 2 sent values are still buffered;
    // `pump` resyncs off the `Lagged` arm and admits exactly that tail.
    assert_eq!(
        sink.pump(),
        2,
        "only the un-overwritten tail survives the lag"
    );
    assert_eq!(sink.pending_len(), 2);
}

#[tokio::test]
async fn notification_registry_register_unregister_clear() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    mgr.notifications().register(
        id,
        5,
        MapiNotificationSink::new(
            "u@example.com".into(),
            NT_NEW_MAIL,
            NotificationScope::WholeStore,
            0,
            feed.subscribe_raw(),
        ),
    );
    assert_eq!(mgr.notifications().len(), 1);
    assert!(mgr.notifications().unregister(&id, 5));
    assert!(!mgr.notifications().unregister(&id, 5));
    assert_eq!(mgr.notifications().len(), 0);
}

#[tokio::test]
async fn notification_registry_remove_session_clears_sinks() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    mgr.notifications().register(
        id,
        2,
        MapiNotificationSink::new(
            "u@example.com".into(),
            NT_NEW_MAIL,
            NotificationScope::WholeStore,
            0,
            feed.subscribe_raw(),
        ),
    );
    assert_eq!(mgr.notifications().len(), 1);
    assert!(mgr.remove(&id));
    assert_eq!(mgr.notifications().len(), 0, "sinks cleared on remove");
}

#[tokio::test]
async fn notification_registry_pump_and_drain_for_execute() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    let sinks = feed.clone();
    mgr.notifications().register(
        id,
        7,
        MapiNotificationSink::new(
            "u@example.com".into(),
            NT_NEW_MAIL | NT_OBJECT_MODIFIED,
            NotificationScope::WholeStore,
            9,
            sinks.subscribe_raw(),
        ),
    );
    feed.publish(NotificationEvent::NewMail {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-1".into(),
        change_key: String::new(),
    });
    feed.publish(NotificationEvent::ItemModified {
        owner: "u@example.com".into(),
        folder_id: "inbox".into(),
        item_id: "M-2".into(),
        change_key: String::new(),
    });
    // pump reports pending, without consuming.
    assert!(mgr.notifications().pump_and_has_pending(&id));
    let drained = mgr.notifications().drain_for_execute(&id, 32);
    assert_eq!(drained.len(), 2);
    assert_eq!(drained[0].0, 7, "handle index echoed");
    assert_eq!(drained[0].1, 9, "logon id echoed");
    // Second drain yields nothing.
    let again = mgr.notifications().drain_for_execute(&id, 32);
    assert!(again.is_empty());
}

#[tokio::test]
async fn notification_registry_drain_caps_at_max() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    let sinks = feed.clone();
    mgr.notifications().register(
        id,
        1,
        MapiNotificationSink::new(
            "u@example.com".into(),
            NT_NEW_MAIL,
            NotificationScope::WholeStore,
            0,
            sinks.subscribe_raw(),
        ),
    );
    for i in 0..5 {
        feed.publish(NotificationEvent::NewMail {
            owner: "u@example.com".into(),
            folder_id: "inbox".into(),
            item_id: format!("M-{i}"),
            change_key: String::new(),
        });
    }
    let drained = mgr.notifications().drain_for_execute(&id, 2);
    assert_eq!(drained.len(), 2, "respect the max cap");
    // Events remaining past the cap stay queued; the caller emits RopPending.
    assert!(mgr.notifications().any_pending(&id));
    // Drain the rest.
    let rest = mgr.notifications().drain_for_execute(&id, 32);
    assert_eq!(rest.len(), 3);
}

// ---------------------------------------------------------------------------
// P0 background-task leak (ROADMAP item 9): a notification sink that requested
// NewMail holds an RAII lease on the mailbox's JMAP push monitor. Every sink
// drop path must release that lease, so an abandoned session can never leak the
// EventSource monitor or its credentials.
// ---------------------------------------------------------------------------

fn acquire_lease(
    registry: &std::sync::Arc<crate::jmap_push::PushMonitorRegistry>,
    owner: &str,
) -> crate::jmap_push::MonitorLease {
    // Unroutable loopback: the monitor's connection attempt fails fast and its
    // task exits, but the REGISTRY entry (the leak under test) survives until a
    // lease is released. Tests assert on `monitor_count`, which is exactly the
    // per-mailbox registration, independent of the task's own connect result.
    let jmap = std::sync::Arc::new(
        crate::jmap::JmapClient::new("http://127.0.0.1:1").expect("jmap client"),
    );
    let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
    registry.acquire(
        jmap,
        owner.to_string(),
        secrecy::SecretString::from("pw"),
        mgr,
    )
}

fn newmail_sink_with_lease(
    owner: &str,
    lease: crate::jmap_push::MonitorLease,
    feed: &crate::notifications::SubscriptionManager,
) -> MapiNotificationSink {
    MapiNotificationSink::new(
        owner.into(),
        NT_NEW_MAIL,
        NotificationScope::WholeStore,
        0,
        feed.subscribe_raw(),
    )
    .with_monitor_lease(Some(lease))
}

#[tokio::test]
async fn rop_release_unregister_releases_push_monitor_lease() {
    let registry = std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new());
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    let lease = acquire_lease(&registry, "u@example.com");
    mgr.notifications().register(
        id,
        5,
        newmail_sink_with_lease("u@example.com", lease, &feed),
    );
    assert_eq!(registry.monitor_count(), 1);
    assert!(mgr.notifications().unregister(&id, 5));
    assert_eq!(
        registry.monitor_count(),
        0,
        "unregister (the RopRelease path) must release the monitor"
    );
    // The background task must actually exit after cancellation (which drops
    // the monitor's SecretString credential), not merely be detached.
    tokio::time::timeout(Duration::from_secs(5), async {
        while registry.live_task_count() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the released monitor task must exit");
    assert_eq!(registry.live_task_count(), 0);
}

#[tokio::test]
async fn session_remove_releases_push_monitor_lease() {
    // `SessionManager::remove` is the Disconnect path.
    let registry = std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new());
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    let lease = acquire_lease(&registry, "u@example.com");
    mgr.notifications().register(
        id,
        2,
        newmail_sink_with_lease("u@example.com", lease, &feed),
    );
    assert_eq!(registry.monitor_count(), 1);
    assert!(mgr.remove(&id));
    assert_eq!(
        registry.monitor_count(),
        0,
        "session removal (Disconnect) must release the monitor"
    );
}

#[tokio::test]
async fn idle_sweep_releases_push_monitor_lease() {
    let registry = std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new());
    // Zero TTL: any elapsed time makes the session idle.
    let mgr = SessionManager::with_ttl(Duration::ZERO);
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    let lease = acquire_lease(&registry, "u@example.com");
    mgr.notifications().register(
        id,
        3,
        newmail_sink_with_lease("u@example.com", lease, &feed),
    );
    assert_eq!(registry.monitor_count(), 1);
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(mgr.sweep_idle(), 1);
    assert_eq!(
        registry.monitor_count(),
        0,
        "idle expiry must release the monitor"
    );
}

#[tokio::test]
async fn replacing_a_sink_releases_the_prior_monitor_lease() {
    let registry = std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new());
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let (feed, _rx) = feed();
    let first = acquire_lease(&registry, "u@example.com");
    mgr.notifications().register(
        id,
        4,
        newmail_sink_with_lease("u@example.com", first, &feed),
    );
    assert_eq!(registry.monitor_count(), 1);
    // Re-registering the same handle index acquires a second ref then drops
    // the first sink; the monitor must survive (refcount 2 -> 1), not cancel.
    let second = acquire_lease(&registry, "u@example.com");
    mgr.notifications().register(
        id,
        4,
        newmail_sink_with_lease("u@example.com", second, &feed),
    );
    assert_eq!(
        registry.monitor_count(),
        1,
        "replacement keeps the shared monitor alive"
    );
    assert!(mgr.notifications().unregister(&id, 4));
    assert_eq!(registry.monitor_count(), 0);
}

/// When two refreshes capture the SAME mutation generation, ordering is by
/// the START ticket alone (adoption does not bump the generation). The
/// later-STARTED refresh must win in BOTH completion orders: finishing first
/// it is adopted and the earlier one refused; finishing last it still
/// overwrites the earlier one's snapshot.
#[test]
fn a_later_started_refresh_wins_in_both_completion_orders() {
    for later_first in [true, false] {
        let mgr = SessionManager::new();
        let id = mgr.create(principal("u@example.com"));
        let generation = mgr
            .with_session_mut(&id, |s| s.receive_folders_generation())
            .expect("session");
        let earlier = |mgr: &SessionManager| {
            mgr.with_session_mut(&id, |s| {
                s.replace_receive_folders_if_unchanged(
                    generation,
                    1,
                    vec![("ipm".to_string(), "IPM".to_string(), 11, 1)],
                )
            })
            .expect("session")
        };
        let later = |mgr: &SessionManager| {
            mgr.with_session_mut(&id, |s| {
                s.replace_receive_folders_if_unchanged(
                    generation,
                    2,
                    vec![("ipm".to_string(), "IPM".to_string(), 22, 1)],
                )
            })
            .expect("session")
        };
        if later_first {
            assert!(later(&mgr), "later-started refresh adopts first");
            assert!(!earlier(&mgr), "earlier-started refresh is refused");
        } else {
            assert!(earlier(&mgr), "earlier-started refresh adopts first");
            assert!(
                later(&mgr),
                "later-started refresh still adopts and overwrites the earlier one"
            );
        }
        let row = mgr
            .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
            .flatten();
        assert_eq!(
            row.map(|(fid, _)| fid),
            Some(22),
            "the later-started refresh's data must win (later_first={later_first})"
        );
    }
}

/// Completion order must not matter: a refresh that STARTED later wins even
/// when it finishes first, and the earlier-started one is then refused.
#[test]
fn an_older_started_receive_folder_refresh_never_overwrites_a_newer_one() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let later = mgr
        .with_session_mut(&id, |s| {
            s.replace_receive_folders_if_unchanged(
                generation,
                2,
                vec![("ipm".to_string(), "IPM".to_string(), 22, 1)],
            )
        })
        .expect("session");
    assert!(later, "the later-started refresh adopts first");
    let earlier = mgr
        .with_session_mut(&id, |s| {
            s.replace_receive_folders_if_unchanged(
                generation,
                1,
                vec![("ipm".to_string(), "IPM".to_string(), 11, 1)],
            )
        })
        .expect("session");
    assert!(
        !earlier,
        "an older-started read completing late must not overwrite the newer one"
    );
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
        .flatten();
    assert_eq!(row.map(|(fid, _)| fid), Some(22));
}

/// A seed that captured its generation BEFORE its insert-if-absent read must
/// not overwrite a refresh that STARTED later and already adopted a newer
/// registration (the generation is unchanged by adoption, so only the START
/// ticket can order them).
#[test]
fn a_seed_does_not_overwrite_a_refresh_that_started_later() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let seed_ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    // A refresh starts LATER (higher ticket) and adopts a newer registration.
    let refresh_ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(refresh_ticket > seed_ticket);
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.replace_receive_folders_if_unchanged(
                generation,
                refresh_ticket,
                vec![("ipm".to_string(), "IPM".to_string(), 222, 1)],
            )
        })
        .expect("session")
    );
    // The stale seed now tries to adopt its older insert-if-absent value.
    assert!(
        !mgr.with_session_mut(&id, |s| {
            s.set_receive_folder_if_unchanged(generation, seed_ticket, "IPM", 111, 1)
        })
        .expect("session"),
        "a seed that started before the adopted refresh must be refused"
    );
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
        .flatten();
    assert_eq!(
        row.map(|(fid, _)| fid),
        Some(222),
        "the later-started refresh's value survives the stale seed"
    );
}

/// A seed that STARTED before a full refresh which adopted the table WITHOUT
/// its class (the row was deleted) must not resurrect it. A seed started AFTER
/// the refresh may still fill the absent default.
#[test]
fn a_seed_does_not_resurrect_a_class_a_newer_refresh_omitted() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let seed_ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    let refresh_ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(refresh_ticket > seed_ticket);
    // The later refresh adopts an EMPTY table: "IPC" was deleted.
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.replace_receive_folders_if_unchanged(
                generation,
                refresh_ticket,
                Vec::<(String, String, u64, u64)>::new(),
            )
        })
        .expect("session")
    );
    assert!(
        !mgr.with_session_mut(&id, |s| {
            s.set_receive_folder_if_unchanged(generation, seed_ticket, "IPC", 111, 1)
        })
        .expect("session"),
        "a stale seed must not resurrect a class the newer refresh omitted"
    );
    assert!(
        mgr.with_session_mut(&id, |s| s.receive_folder_exact("IPC"))
            .flatten()
            .is_none()
    );
    // A seed that STARTED AFTER the refresh fills the absent default.
    let fresh_ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.set_receive_folder_if_unchanged(generation, fresh_ticket, "IPC", 111, 1)
        })
        .expect("session"),
        "a seed started after the refresh fills an absent default"
    );
    assert_eq!(
        mgr.with_session_mut(&id, |s| s.receive_folder_exact("IPC"))
            .flatten()
            .map(|(f, _)| f),
        Some(111)
    );
}

/// Adopting a seed must NOT bump the mutation generation: otherwise an
/// earlier seed would invalidate a LATER-STARTED refresh that read newer
/// storage data. The generation tracks CLIENT mutations only.
#[test]
fn a_seed_adoption_does_not_invalidate_a_later_refresh() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let seed_ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.set_receive_folder_if_unchanged(generation, seed_ticket, "IPM", 111, 1)
        })
        .expect("session"),
        "the first seed adopts"
    );
    let gen_after = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    assert_eq!(
        gen_after, generation,
        "a seed adoption is not a client mutation and must not bump the generation"
    );
    // A refresh that STARTED later still adopts (its newer snapshot wins).
    let refresh_ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.replace_receive_folders_if_unchanged(
                generation,
                refresh_ticket,
                vec![("ipm".to_string(), "IPM".to_string(), 222, 1)],
            )
        })
        .expect("session"),
        "the later-started refresh must still adopt after a seed"
    );
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
        .flatten();
    assert_eq!(row.map(|(fid, _)| fid), Some(222));
}

/// Seeds for the SAME class are ordered by START ticket: a later-started seed
/// replaces an earlier one, but a seed never overwrites a CLIENT registration
/// (which owns its class until the client changes it).
#[test]
fn a_later_seed_replaces_an_earlier_seed_but_not_a_client_row() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let t1 = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.set_receive_folder_if_unchanged(generation, t1, "IPM", 111, 1)
        })
        .expect("session")
    );
    let t2 = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.set_receive_folder_if_unchanged(generation, t2, "IPM", 222, 1)
        })
        .expect("session"),
        "a later-started seed replaces an earlier seed"
    );
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
        .flatten();
    assert_eq!(row.map(|(fid, _)| fid), Some(222));

    // A client registration owns its class: a later seed must not overwrite it.
    mgr.with_session_mut(&id, |s| s.set_receive_folder("IPM", 333, 2))
        .expect("session");
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let t3 = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        !mgr.with_session_mut(&id, |s| {
            s.set_receive_folder_if_unchanged(generation, t3, "IPM", 444, 3)
        })
        .expect("session"),
        "a seed must not overwrite a client registration"
    );
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
        .flatten();
    assert_eq!(row.map(|(fid, _)| fid), Some(333));
}

/// A legacy-layout replacement overwrites a legacy row but never a resolvable
/// one a refresh already adopted (that row is newer).
#[test]
fn a_legacy_replacement_overwrites_a_legacy_row_but_not_a_valid_one() {
    let mgr = SessionManager::new();
    let id = mgr.create(principal("u@example.com"));
    let legacy = 0x1111_0000_0000_0000u64; // ReplicaId in the high half
    mgr.with_session_mut(&id, |s| s.set_receive_folder("IPM", legacy, 1))
        .expect("session");
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        mgr.with_session_mut(&id, |s| {
            s.replace_legacy_receive_folder_if_unchanged(generation, ticket, "IPM", 7, 2)
        })
        .expect("session"),
        "a legacy row is replaced"
    );
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
        .flatten();
    assert_eq!(row.map(|(fid, _)| fid), Some(7));

    // A resolvable row (current layout) must NOT be regressed by a stale
    // replacement.
    let valid = crate::mapi::store::folder_id_from_backend("mbx");
    mgr.with_session_mut(&id, |s| s.set_receive_folder("IPM", valid, 3))
        .expect("session");
    let generation = mgr
        .with_session_mut(&id, |s| s.receive_folders_generation())
        .expect("session");
    let ticket = mgr
        .with_session_mut(&id, |s| s.begin_receive_folder_refresh())
        .expect("session");
    assert!(
        !mgr.with_session_mut(&id, |s| {
            s.replace_legacy_receive_folder_if_unchanged(generation, ticket, "IPM", 9, 4)
        })
        .expect("session"),
        "a valid row is not overwritten"
    );
    let row = mgr
        .with_session_mut(&id, |s| s.receive_folder_exact("IPM"))
        .flatten();
    assert_eq!(row.map(|(fid, _)| fid), Some(valid));
}
