use super::{AppState, Arc, Config};
use secrecy::SecretString;

async fn state_for(cfg: Config) -> Arc<AppState> {
    let storage = crate::storage::Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// AUDIT.md §18: when `jmap_base` is set the verifier must authenticate
/// through a *shared* JMAP client even if the email feature is disabled, so
/// credential probes reuse one connection pool and one session-auth cache
/// instead of building a throwaway client per probe. The email accessor
/// must still honor `email_enabled`.
#[tokio::test]
async fn auth_verifier_shares_jmap_client_when_email_disabled() {
    let cfg = Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: false,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg).await;
    assert!(
        state.auth_verifier.shared_jmap_client().is_some(),
        "verifier must share a JMAP client whenever jmap_base is set"
    );
    assert!(
        state.jmap_client.is_none(),
        "email accessor must stay None while email is disabled"
    );
    assert!(!state.can_read_email());
    assert!(!state.email_available());
}

/// With email enabled the shared client is additionally exposed as the
/// email client, preserving the pre-§18 behavior.
#[tokio::test]
async fn auth_verifier_shares_jmap_client_when_email_enabled() {
    let cfg = Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg).await;
    assert!(state.auth_verifier.shared_jmap_client().is_some());
    assert!(state.jmap_client.is_some());
    assert!(state.can_read_email());
}

/// P0-2: the CalDAV client is built ONCE for the whole process. Every
/// calendar/task/notes path used to construct its own per request, so each
/// calendar Sync opened a fresh TCP+TLS connection and dropped the pool
/// afterwards. Two `AppState::caldav()` calls must hand back the SAME
/// `Arc`, which is only possible if the client is a process-wide field.
#[tokio::test]
async fn caldav_client_is_shared_across_the_process() {
    let cfg = Config {
        caldav_base: "http://127.0.0.1:1/dav/cal".to_string(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg).await;
    let first = state.caldav().expect("caldav client must build");
    let second = state.caldav().expect("caldav client must build");
    assert!(
        Arc::ptr_eq(first, second),
        "every caller must share one CalDAV client (one connection pool)"
    );
    assert!(
        state.caldav_client.is_some(),
        "the shared client must be exposed on the state"
    );
}

/// P0-1/P0-2: the MAPI surface reuses the SAME clients `AppState` built —
/// `Execute` used to build a throwaway `JmapClient` per RPC (dropping the
/// connection pool, the session cache and the credential-probe cache), and
/// the calendar contents table built a throwaway `CaldavClient`.
#[tokio::test]
async fn mapi_state_shares_the_process_wide_backend_clients() {
    let cfg = Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        caldav_base: "http://127.0.0.1:1/dav/cal".to_string(),
        carddav_base: "http://127.0.0.1:1/dav/card".to_string(),
        email_enabled: false,
        mapi_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg).await;
    let mapi = state.mapi.as_ref().expect("mapi state must be built");

    let shared_jmap = state
        .auth_verifier
        .shared_jmap_client()
        .expect("ungated JMAP client");
    let mapi_jmap = mapi.jmap.as_ref().expect("MAPI must carry a JMAP client");
    assert!(
        Arc::ptr_eq(mapi_jmap, shared_jmap),
        "MAPI must reuse the process-wide JMAP client, not build its own"
    );

    let shared_caldav = state.caldav().expect("caldav client must build");
    let mapi_caldav = mapi
        .caldav
        .as_ref()
        .expect("MAPI must carry the shared CalDAV client");
    assert!(
        Arc::ptr_eq(mapi_caldav, shared_caldav),
        "MAPI must reuse the process-wide CalDAV client"
    );

    let shared_carddav = state
        .carddav_client
        .as_ref()
        .expect("carddav client must build when a base is configured");
    let mapi_carddav = mapi
        .carddav
        .as_ref()
        .expect("MAPI must carry the shared CardDAV client");
    assert!(
        Arc::ptr_eq(mapi_carddav, shared_carddav),
        "MAPI must reuse the process-wide CardDAV client, not build one \
             per contacts read"
    );
}

/// A deployment with no CalDAV configured still gets a client object (the
/// previous per-request construction behaved the same way); call sites that
/// need "not configured" test `caldav_base` explicitly.
#[tokio::test]
async fn caldav_client_exists_without_a_configured_base() {
    let cfg = Config {
        caldav_base: String::new(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg).await;
    assert!(state.caldav().is_ok());
}

/// P0-2, measured on the wire: a shared `CaldavClient` reuses ONE TCP
/// connection for consecutive requests (its `reqwest::Client` pool is the
/// only state it carries), while two separately-constructed clients open
/// two. This is the cost the per-request construction paid on every
/// calendar request: a fresh TCP (and, against an `https` backend, TLS)
/// handshake to Stalwart plus a discarded pool.
///
/// The stub counts accepted TCP connections, so the assertion is about
/// actual sockets, not about request counts (which a fresh client would
/// produce identically).
#[tokio::test]
async fn shared_caldav_client_reuses_one_tcp_connection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Minimal HTTP/1.1 keep-alive responder that counts accepted sockets.
    async fn counting_stub() -> (String, Arc<AtomicUsize>) {
        fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack.windows(needle.len()).position(|w| w == needle)
        }
        fn content_length(head: &str) -> usize {
            head.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let counter = accepts.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = find(&buf, b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            let total = end + 4 + content_length(&head);
                            if buf.len() < total {
                                break;
                            }
                            buf.drain(..total);
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                            if sock.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (format!("http://{addr}/dav/cal"), accepts)
    }

    let (base, accepts) = counting_stub().await;
    let cfg = Config {
        caldav_base: base.clone(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg.clone()).await;

    let caldav = state.caldav().expect("caldav client must build");
    for _ in 0..2 {
        let _ = caldav.check_credentials("u@example.com", "pw").await;
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "the shared client must reuse its pooled TCP connection"
    );

    // Control: two throwaway clients (the pre-fix shape) each open their
    // own connection, so the counter is genuinely observing sockets.
    for _ in 0..2 {
        let fresh = crate::caldav::CaldavClient::new(&cfg).unwrap();
        let _ = fresh.check_credentials("u@example.com", "pw").await;
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        3,
        "a per-request client opens a new connection per request"
    );
}

/// No `jmap_base` means no JMAP auth and no email client, regardless of the
/// email flag.
#[tokio::test]
async fn no_shared_client_without_jmap_base() {
    let cfg = Config {
        jmap_base: String::new(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg).await;
    assert!(state.auth_verifier.shared_jmap_client().is_none());
    assert!(state.jmap_client.is_none());
    assert!(!state.can_read_email());
}

#[tokio::test]
async fn zero_rate_limit_configuration_does_not_panic() {
    // A zero requests/minute + zero concurrency config must still build a
    // limiter (NonZero fallbacks) rather than panicking at startup.
    let cfg = Config {
        rate_limit_enabled: true,
        rate_limit_requests_per_minute: 0,
        rate_limit_max_concurrent: 0,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_for(cfg).await;
    assert!(state.rate_limiter.is_some(), "rate limiting stays enabled");
}

// PR #2124 round-4 (finding #7): the trust-anchor retry gate must be exercised
// at the boundary with a controlled clock, not only through the loader's return
// value. These pure helpers carry the cache's timing decisions.
#[test]
fn smime_retry_gate_skips_just_before_and_retries_at_the_deadline() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let backoff = Duration::from_secs(30);
    // 29s ago → still inside the backoff → skip the reload.
    let t29 = now.checked_sub(Duration::from_secs(29)).expect("instant");
    assert!(super::smime_backoff_active(Some(t29), now, backoff));
    // Exactly 30s ago → the backoff has elapsed → retry.
    let t30 = now.checked_sub(Duration::from_secs(30)).expect("instant");
    assert!(!super::smime_backoff_active(Some(t30), now, backoff));
    // No prior failure → not active.
    assert!(!super::smime_backoff_active(None, now, backoff));
}

#[test]
fn smime_partial_load_is_reloaded_after_the_deadline() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let retry = Duration::from_secs(300);
    // 299s ago → still fresh → serve the cached partial set.
    let t299 = now.checked_sub(Duration::from_secs(299)).expect("instant");
    assert!(!super::smime_partial_stale(Some(t299), now, retry));
    // At the 300s deadline → stale → reload so a recovered store can supply the
    // missing root.
    let t300 = now.checked_sub(Duration::from_secs(300)).expect("instant");
    assert!(super::smime_partial_stale(Some(t300), now, retry));
    // A complete load (no partial marker) is never stale.
    assert!(!super::smime_partial_stale(None, now, retry));
}

// --- ROADMAP item 14: EWS delta lock identity, cancellation and reclamation ---

/// Competing FIRST acquisitions of an ABSENT key must resolve to ONE mutex.
/// The test above seeds the entry with `holder` before the contenders start, so
/// a non-atomic lookup-then-insert would pass it; here the key is absent when
/// every task is released together, so two callers that each create their own
/// mutex would surface as more than one distinct pointer. `DashMap::entry`
/// (used by `ews_delta_mutex`) is a single atomic get-or-insert.
///
/// The tasks call the get-or-insert DIRECTLY rather than `lock_ews_delta`: a
/// guard prunes its entry as soon as its last reference drops, so a task that
/// acquired and released its guard before a later task registered would
/// legitimately create a fresh mutex — comparing pointer identities across
/// such an interleaving would fail on CORRECT code. Without the async lock the
/// registrations overlap for the whole test (every task holds its `Arc`), which
/// is exactly the epoch whose identity this asserts.
/// Mutation caught: replacing the atomic entry with a lookup-then-insert.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_acquisitions_of_an_absent_key_share_one_mutex() {
    use std::collections::HashSet;

    const TASKS: usize = 8;
    let state = state_for(Config::default()).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(TASKS));

    let mut tasks = Vec::new();
    for _ in 0..TASKS {
        let state = state.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let mutex = state.ews_delta_mutex("fresh@example.com:inbox");
            let ptr = Arc::as_ptr(&mutex) as usize;
            tokio::task::yield_now().await;
            // Keep the reference alive until the task ends so the map entry
            // cannot be pruned mid-comparison.
            (ptr, mutex)
        }));
    }

    let mut pointers = HashSet::new();
    let mut held = Vec::new();
    for task in tasks {
        let (ptr, mutex) = task.await.expect("task");
        pointers.insert(ptr);
        held.push(mutex);
    }
    assert_eq!(
        pointers.len(),
        1,
        "every first acquirer of an absent key must share ONE mutex"
    );
    assert_eq!(
        state.ews_delta_locks.len(),
        1,
        "one key has exactly one map entry"
    );
}

/// High-cardinality `(owner, folder)` churn must not grow `ews_delta_locks`:
/// the guard prunes its entry once nothing references the mutex.
/// Mutation caught: leaving entries in place (the pre-item-14 behaviour) makes
/// the map hold all 500 keys.
#[tokio::test]
async fn ews_delta_locks_are_reclaimed_after_release() {
    let state = state_for(Config::default()).await;
    for i in 0..500 {
        let guard = state
            .lock_ews_delta(&format!("user{i}@example.com"), &format!("mb-{i}"))
            .await;
        assert!(guard.mutex_ptr().is_some());
    }
    assert_eq!(
        state.ews_delta_locks.len(),
        0,
        "a released delta lock must not pin its map entry"
    );
}

/// CONCURRENT high-cardinality churn: many tasks acquire distinct
/// `(owner, folder)` keys in parallel and release them. Every entry must be
/// reclaimed once the last holder for that key drops, so the map returns to
/// zero even though hundreds of keys were live at different instants.
/// Mutation caught: a prune that only runs on the single-threaded path (or a
/// prune skipped when another shard is busy) leaves residual entries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_high_cardinality_delta_lock_churn_reclaims_every_entry() {
    const TASKS: usize = 16;
    const PER_TASK: usize = 50;

    let state = state_for(Config::default()).await;
    let barrier = Arc::new(tokio::sync::Barrier::new(TASKS));
    let mut tasks = Vec::new();
    for task in 0..TASKS {
        let state = state.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            for i in 0..PER_TASK {
                let owner = format!("user-{task}-{i}@example.com");
                let folder = format!("mb-{task}-{i}");
                let guard = state.lock_ews_delta(&owner, &folder).await;
                assert!(guard.mutex_ptr().is_some());
                tokio::task::yield_now().await;
            }
        }));
    }
    for task in tasks {
        task.await.expect("task");
    }
    assert_eq!(
        state.ews_delta_locks.len(),
        0,
        "every distinct churned key must be reclaimed after its guard drops"
    );
}

/// Concurrent requests on the SAME live folder share ONE mutex and are
/// serialized. Mutation caught: a non-atomic get-or-insert (two mutexes for one
/// key) lets the overlap counter exceed 1.
#[tokio::test]
async fn concurrent_delta_locks_share_one_mutex_and_serialize() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let state = state_for(Config::default()).await;
    let inside = Arc::new(AtomicUsize::new(0));
    let max_inside = Arc::new(AtomicUsize::new(0));

    let holder = state.lock_ews_delta("owner@example.com", "inbox").await;
    let held = holder.mutex_ptr().expect("holder mutex");

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let state = state.clone();
        let inside = inside.clone();
        let max_inside = max_inside.clone();
        tasks.push(tokio::spawn(async move {
            let guard = state.lock_ews_delta("owner@example.com", "inbox").await;
            let mutex = guard.mutex_ptr().expect("mutex");
            let now_inside = inside.fetch_add(1, Ordering::SeqCst) + 1;
            max_inside.fetch_max(now_inside, Ordering::SeqCst);
            tokio::task::yield_now().await;
            inside.fetch_sub(1, Ordering::SeqCst);
            mutex
        }));
    }

    // Let every task reach the lock wait; the map must still hold ONE entry
    // whose mutex is the holder's.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        state.ews_delta_locks.len(),
        1,
        "one live folder must map to one lock entry"
    );
    let mapped = state
        .ews_delta_locks
        .get("owner@example.com:inbox")
        .map(|e| Arc::as_ptr(e.value()) as usize)
        .expect("the live lock entry must still exist");
    assert_eq!(
        mapped, held,
        "waiters must wait on the holder's mutex, not a second one"
    );

    drop(holder);
    for task in tasks {
        let ptr = task.await.expect("task");
        assert_eq!(
            ptr, held,
            "every waiter must acquire the same mutex identity"
        );
    }
    assert_eq!(
        max_inside.load(Ordering::SeqCst),
        1,
        "the delta lock must serialize its holders"
    );
    assert_eq!(
        state.ews_delta_locks.len(),
        0,
        "the last released delta lock must prune its map entry"
    );
}

/// A CANCELLED waiter must neither pin the entry nor cause a second mutex to be
/// minted for the same key while a holder is live; after the holder releases,
/// the entry is pruned and the next acquisition starts a fresh lock.
#[tokio::test]
async fn cancelled_delta_lock_waiter_never_pins_or_duplicates_the_mutex() {
    let state = state_for(Config::default()).await;
    let holder = state.lock_ews_delta("owner@example.com", "sentitems").await;
    let held_ptr = holder.mutex_ptr().expect("holder mutex");

    let state2 = state.clone();
    let waiter = tokio::spawn(async move {
        let _guard = state2
            .lock_ews_delta("owner@example.com", "sentitems")
            .await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    waiter.abort();
    let _ = waiter.await;
    assert_eq!(
        state.ews_delta_locks.len(),
        1,
        "a cancelled waiter must leave the holder's entry in place"
    );
    // The entry is still the holder's mutex and is still LOCKED: a new caller
    // must block rather than mint a second lock.
    let mapped = state
        .ews_delta_locks
        .get("owner@example.com:sentitems")
        .map(|e| Arc::as_ptr(e.value()) as usize)
        .expect("entry must survive the cancelled waiter");
    assert_eq!(mapped, held_ptr);
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            state.lock_ews_delta("owner@example.com", "sentitems")
        )
        .await
        .is_err(),
        "the holder's lock must still be held after the waiter is cancelled"
    );

    drop(holder);
    assert_eq!(
        state.ews_delta_locks.len(),
        0,
        "releasing the last reference must prune the entry"
    );

    // A later acquisition is a fresh lock, not a stale one, and completes.
    let again = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        state.lock_ews_delta("owner@example.com", "sentitems"),
    )
    .await
    .expect("a fresh acquisition must not block");
    // Address reuse after a free is expected, so identity is asserted through
    // the map: the pruned entry is gone and the fresh acquisition registers its
    // own, which is reclaimed in turn.
    assert!(again.mutex_ptr().is_some());
    assert_eq!(
        state.ews_delta_locks.len(),
        1,
        "the fresh acquisition must register its own entry"
    );
    drop(again);
    assert_eq!(
        state.ews_delta_locks.len(),
        0,
        "the fresh entry must be reclaimed like any other"
    );
}
