use super::{
    AuthOutcome, AuthVerifier, CredentialCheck, Duration, Instant, JmapClient, SecretString,
    jitter_for,
};
use crate::config::Config;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

/// A stub backend that serves JMAP `GET /session` with a mutable status
/// and CalDAV `PROPFIND` with a mutable status, counting each request.
struct BackendStub {
    base: String,
    jmap_status: Arc<AtomicU16>,
    jmap_hits: Arc<AtomicU32>,
    caldav_status: Arc<AtomicU16>,
    caldav_hits: Arc<AtomicU32>,
    /// When armed, the JMAP `/session` handler blocks until `jmap_gate`
    /// is notified. Lets a test hold one in-flight verification open while
    /// a newer request for the same user completes, proving the ordering
    /// guard.
    jmap_hold: Arc<AtomicBool>,
    jmap_gate: Arc<tokio::sync::Notify>,
}

impl BackendStub {
    async fn spawn() -> Self {
        use axum::response::Response;
        use axum::routing::{any, get};

        #[derive(Clone)]
        struct Ctl {
            status: Arc<AtomicU16>,
            hits: Arc<AtomicU32>,
            hold: Option<Arc<AtomicBool>>,
            gate: Option<Arc<tokio::sync::Notify>>,
        }

        async fn handler(
            axum::Extension(ctl): axum::Extension<Ctl>,
            _method: axum::http::Method,
        ) -> Response {
            ctl.hits.fetch_add(1, Ordering::SeqCst);
            if let (Some(hold), Some(gate)) = (&ctl.hold, &ctl.gate)
                && hold.load(Ordering::SeqCst)
            {
                gate.notified().await;
            }
            let status = ctl.status.load(Ordering::SeqCst);
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "apiUrl": "http://stub/api",
                        "downloadUrl": "http://stub/d/{accountId}/{blobId}",
                        "uploadUrl": "http://stub/u/{accountId}",
                        "eventSourceUrl": "http://stub/e",
                        "state": "s",
                        "username": "u",
                        "accounts": {},
                        "primaryAccounts": {},
                        "capabilities": {}
                    }))
                    .unwrap(),
                ))
                .unwrap()
        }

        let jmap_status = Arc::new(AtomicU16::new(200));
        let jmap_hits = Arc::new(AtomicU32::new(0));
        let caldav_status = Arc::new(AtomicU16::new(200));
        let caldav_hits = Arc::new(AtomicU32::new(0));
        let jmap_hold = Arc::new(AtomicBool::new(false));
        let jmap_gate = Arc::new(tokio::sync::Notify::new());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let jctl = Ctl {
            status: jmap_status.clone(),
            hits: jmap_hits.clone(),
            hold: Some(jmap_hold.clone()),
            gate: Some(jmap_gate.clone()),
        };
        let cctl = Ctl {
            status: caldav_status.clone(),
            hits: caldav_hits.clone(),
            hold: None,
            gate: None,
        };
        let app = axum::Router::new()
            .route("/session", get(handler).layer(axum::Extension(jctl)))
            .route("/cal/{user}/", any(handler).layer(axum::Extension(cctl)));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        Self {
            base,
            jmap_status,
            jmap_hits,
            caldav_status,
            caldav_hits,
            jmap_hold,
            jmap_gate,
        }
    }

    fn cfg(&self, negative_ttl_secs: u64) -> Config {
        Config {
            jmap_base: self.base.clone(),
            caldav_base: self.base.clone(),
            auth_cache_negative_ttl_secs: negative_ttl_secs,
            auth_cache_ttl_secs: 300,
            // No inter-probe spacing so the existing timing tests stay fast
            // and deterministic; the §18 warm-path tests set it explicitly.
            auth_probe_min_interval_ms: 0,
            ..Default::default()
        }
    }

    fn cfg_jmap_only(&self, negative_ttl_secs: u64) -> Config {
        Config {
            jmap_base: self.base.clone(),
            caldav_base: String::new(),
            auth_cache_negative_ttl_secs: negative_ttl_secs,
            auth_cache_ttl_secs: 300,
            auth_probe_min_interval_ms: 0,
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn verify_outcome_valid_is_cached_for_positive_ttl() {
    let stub = BackendStub::spawn().await;
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(30));
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), 1);
    // Flip the backend to reject; the still-fresh positive entry must win.
    stub.jmap_status.store(401, Ordering::SeqCst);
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        1,
        "second call must be served from the positive cache"
    );
}

#[tokio::test]
async fn verify_outcome_invalid_is_negatively_cached() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(401, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(30));
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), 1);
    // Even if the password would now be accepted, the negative entry
    // short-circuits within its TTL.
    stub.jmap_status.store(200, Ordering::SeqCst);
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn verify_outcome_backend_error_is_not_cached() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(503, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(30));
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
    // The backend recovers; because the outage was not cached, the very
    // next call succeeds.
    stub.jmap_status.store(200, Ordering::SeqCst);
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn jmap_backend_error_does_not_fall_back_to_caldav() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(500, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(30));
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
    assert_eq!(
        stub.caldav_hits.load(Ordering::SeqCst),
        0,
        "a 5xx from JMAP must not hammer CalDAV (AUDIT.md §17)"
    );
}

#[tokio::test]
async fn jmap_rejection_consults_caldav_for_arbitration() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(401, Ordering::SeqCst);
    stub.caldav_status.store(200, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg(30));
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(stub.caldav_hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn jmap_rejection_with_caldav_backend_error_stays_invalid() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(401, Ordering::SeqCst);
    stub.caldav_status.store(503, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg(30));
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::InvalidCredentials,
        "a CalDAV backend error must not undo JMAP's authoritative rejection"
    );
}

#[tokio::test]
async fn caldav_only_backend_error_is_backend_unavailable() {
    let stub = BackendStub::spawn().await;
    stub.caldav_status.store(500, Ordering::SeqCst);
    let mut cfg = stub.cfg(30);
    cfg.jmap_base = String::new();
    let verifier = AuthVerifier::new(&cfg);
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
}

#[tokio::test]
async fn caldav_only_rejection_is_invalid() {
    let stub = BackendStub::spawn().await;
    stub.caldav_status.store(401, Ordering::SeqCst);
    let mut cfg = stub.cfg(30);
    cfg.jmap_base = String::new();
    let verifier = AuthVerifier::new(&cfg);
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::InvalidCredentials
    );
}

#[tokio::test]
async fn negative_caching_disabled_always_reprobes() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(401, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(0));
    for _ in 0..3 {
        assert_eq!(
            verifier.verify_outcome("u", "pw").await,
            AuthOutcome::InvalidCredentials
        );
    }
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        3,
        "negative TTL 0 must disable negative caching"
    );
}

#[tokio::test]
async fn successful_login_evicts_other_cached_credentials_for_user() {
    let stub = BackendStub::spawn().await;
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(300));

    // Cache "old" as valid.
    assert_eq!(
        verifier.verify_outcome("u", "old").await,
        AuthOutcome::Verified
    );
    let hits_after_old = stub.jmap_hits.load(Ordering::SeqCst);

    // A successful login with the new password must evict the old entry.
    assert_eq!(
        verifier.verify_outcome("u", "new").await,
        AuthOutcome::Verified
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        hits_after_old + 1,
        "the new password is probed once"
    );

    // Now the old password must be re-probed (proving its entry was
    // evicted) rather than served from cache.
    assert_eq!(
        verifier.verify_outcome("u", "old").await,
        AuthOutcome::Verified,
        "old password is re-probed after eviction"
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        hits_after_old + 2,
        "old entry was evicted and re-verified"
    );
}

#[tokio::test]
async fn invalidate_user_clears_positive_and_negative_entries() {
    let stub = BackendStub::spawn().await;
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(300));

    assert_eq!(
        verifier.verify_outcome("u", "good").await,
        AuthOutcome::Verified
    );
    stub.jmap_status.store(401, Ordering::SeqCst);
    assert_eq!(
        verifier.verify_outcome("u", "bad").await,
        AuthOutcome::InvalidCredentials
    );
    let hits = stub.jmap_hits.load(Ordering::SeqCst);

    verifier.invalidate_user("u");

    // Both entries are gone: each credential is re-probed.
    assert_eq!(
        verifier.verify_outcome("u", "good").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(
        verifier.verify_outcome("u", "bad").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), hits + 2);
}

#[tokio::test]
async fn invalidate_user_does_not_touch_other_users() {
    let stub = BackendStub::spawn().await;
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(300));
    assert_eq!(
        verifier.verify_outcome("alice", "pw").await,
        AuthOutcome::Verified
    );
    let hits = stub.jmap_hits.load(Ordering::SeqCst);
    verifier.invalidate_user("bob");
    assert_eq!(
        verifier.verify_outcome("alice", "pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        hits,
        "alice's cached entry must survive bob's invalidation"
    );
}

#[tokio::test]
async fn verify_bool_wrapper_treats_backend_outage_as_false() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(503, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(30));
    assert!(!verifier.verify("u", "pw").await);
}

#[tokio::test]
async fn empty_credentials_are_rejected_without_a_probe() {
    let stub = BackendStub::spawn().await;
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(30));
    assert_eq!(
        verifier.verify_outcome("", "pw").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(
        verifier.verify_outcome("u", "").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        0,
        "empty credentials must not reach the backend"
    );
}

#[tokio::test]
async fn no_backend_configured_is_backend_unavailable() {
    let cfg = Config {
        jmap_base: String::new(),
        caldav_base: String::new(),
        ..Default::default()
    };
    let verifier = AuthVerifier::new(&cfg);
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
}

#[test]
fn jitter_is_deterministic_and_bounded() {
    let span = Duration::from_secs(10);
    let a = jitter_for("user:abc", span);
    let b = jitter_for("user:abc", span);
    assert_eq!(a, b, "jitter must be deterministic per key");
    assert!(a <= span, "jitter must not exceed the span");
    assert!(a < span, "a hash modulo span is below the span");
    assert_eq!(jitter_for("anything", Duration::ZERO), Duration::ZERO);
}

#[test]
fn jitter_spreads_distinct_keys() {
    let span = Duration::from_secs(10);
    let values: std::collections::HashSet<u64> = (0..32)
        .map(|i| jitter_for(&format!("user:{i}"), span).as_millis() as u64)
        .collect();
    assert!(
        values.len() > 1,
        "jitter must vary across keys, got a single value"
    );
}

#[tokio::test]
async fn negative_entry_expires_within_its_short_ttl() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(401, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&stub.cfg_jmap_only(1));
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), 1);
    // Wait out the 1s negative TTL plus its jitter (≤0.25s).
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::InvalidCredentials
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        2,
        "the negative entry must expire and re-probe"
    );
}

/// A slower in-flight verification of an OLD password that *started*
/// before a newer login must not repopulate the cache after the newer
/// login has committed and evicted it.
#[tokio::test]
async fn slow_older_verification_cannot_repopulate_cache_after_newer_login() {
    let stub = BackendStub::spawn().await;
    let verifier = Arc::new(AuthVerifier::new(&stub.cfg_jmap_only(30)));

    // The FIRST (older) request blocks in the backend.
    stub.jmap_hold.store(true, Ordering::SeqCst);
    let old = {
        let verifier = Arc::clone(&verifier);
        tokio::spawn(async move { verifier.verify_outcome("u", "old-pw").await })
    };
    // Wait until it is actually in flight (its probe has started).
    while stub.jmap_hits.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }

    // The SECOND (newer) request starts after, but completes first.
    stub.jmap_hold.store(false, Ordering::SeqCst);
    let new = verifier.verify_outcome("u", "new-pw").await;
    assert_eq!(new, AuthOutcome::Verified);

    // Let the older request finish; it resumed AFTER the newer committed.
    // `notify_one` stores a permit if the waiter has not yet registered, so
    // this cannot be lost to a scheduling window.
    stub.jmap_gate.notify_one();
    let old_result = old.await.unwrap();
    assert_eq!(old_result, AuthOutcome::Verified);

    // The stale positive for the old password must NOT have been
    // re-inserted (the newer login evicted it), so the old password
    // re-probes and is rejected once the backend is set to reject.
    stub.jmap_status.store(401, Ordering::SeqCst);
    let old_hits_before = stub.jmap_hits.load(Ordering::SeqCst);
    assert_eq!(
        verifier.verify_outcome("u", "old-pw").await,
        AuthOutcome::InvalidCredentials,
        "the superseded old-password result must not be cached"
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        old_hits_before + 1,
        "old password must re-probe, proving nothing was cached for it"
    );

    // The newer, winning password is still cached (no extra probe).
    let hits = stub.jmap_hits.load(Ordering::SeqCst);
    assert_eq!(
        verifier.verify_outcome("u", "new-pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), hits);
}

// ---- AUDIT.md §18: warm-path funnel (dedup / rate cap / breaker) ----

fn cfg_warm(base: &str, threshold: u32, backoff_secs: u64, interval_ms: u64) -> Config {
    Config {
        jmap_base: base.to_string(),
        caldav_base: String::new(),
        auth_cache_ttl_secs: 300,
        auth_cache_negative_ttl_secs: 0,
        auth_probe_min_interval_ms: interval_ms,
        auth_backend_failure_threshold: threshold,
        auth_backend_max_backoff_secs: backoff_secs,
        ..Default::default()
    }
}

#[tokio::test]
async fn circuit_breaker_opens_after_threshold_and_skips_backend() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(500, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&cfg_warm(&stub.base, 2, 60, 0));

    // Two consecutive outages reach the backend...
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
    assert!(
        verifier.circuit_open("u"),
        "breaker must open at the threshold"
    );
    let hits = stub.jmap_hits.load(Ordering::SeqCst);
    assert_eq!(hits, 2, "exactly the threshold reached the backend");

    // ...the next request is refused WITHOUT touching the backend.
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        hits,
        "an open circuit must not probe the backend"
    );
}

#[tokio::test]
async fn circuit_breaker_resets_on_authoritative_answer() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(503, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&cfg_warm(&stub.base, 1, 60, 0));

    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::BackendUnavailable
    );
    assert!(verifier.circuit_open("u"));

    // An explicit reset re-enables probing; the backend is now reachable and
    // authoritatively rejects, which closes the circuit.
    verifier.reset_warm_state("u");
    assert!(!verifier.circuit_open("u"));
    stub.jmap_status.store(401, Ordering::SeqCst);
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::InvalidCredentials
    );
    assert!(!verifier.circuit_open("u"), "an answer closes the circuit");
}

#[tokio::test]
async fn zero_backoff_disables_the_breaker() {
    let stub = BackendStub::spawn().await;
    stub.jmap_status.store(500, Ordering::SeqCst);
    // threshold 1, backoff cap 0 → the breaker never opens.
    let verifier = AuthVerifier::new(&cfg_warm(&stub.base, 1, 0, 0));

    for _ in 0..3 {
        assert_eq!(
            verifier.verify_outcome("u", "pw").await,
            AuthOutcome::BackendUnavailable
        );
    }
    assert!(
        !verifier.circuit_open("u"),
        "a zero cap disables the breaker"
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        3,
        "with the breaker disabled every probe still reaches the backend"
    );
}

#[tokio::test]
async fn concurrent_same_credential_burst_probes_backend_once() {
    let stub = BackendStub::spawn().await;
    let verifier = Arc::new(AuthVerifier::new(&cfg_warm(&stub.base, 5, 60, 0)));

    // Hold the single probe open, launch a burst, then release it.
    stub.jmap_hold.store(true, Ordering::SeqCst);
    let mut handles = Vec::new();
    for _ in 0..5 {
        let verifier = Arc::clone(&verifier);
        handles.push(tokio::spawn(async move {
            verifier.verify_outcome("u", "pw").await
        }));
    }
    // Wait for the one probe to be in flight.
    while stub.jmap_hits.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    stub.jmap_gate.notify_waiters();
    for h in handles {
        assert_eq!(h.await.unwrap(), AuthOutcome::Verified);
    }
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        1,
        "a concurrent burst for one credential must cost a single probe"
    );
}

fn inflight_strong_count(verifier: &AuthVerifier, key: &str) -> usize {
    verifier
        .inflight
        .get(key)
        .map(|entry| Arc::strong_count(entry.value()))
        .unwrap_or(0)
}

#[tokio::test]
async fn inflight_slot_is_reclaimed_after_a_probe() {
    let stub = BackendStub::spawn().await;
    let verifier = AuthVerifier::new(&cfg_warm(&stub.base, 5, 60, 0));

    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    assert!(
        verifier.inflight.is_empty(),
        "the per-credential in-flight slot must be reclaimed after the probe"
    );
}

#[tokio::test]
async fn a_holder_release_does_not_prune_an_entry_a_waiter_still_needs() {
    let stub = BackendStub::spawn().await;
    let verifier = Arc::new(AuthVerifier::new(&cfg_warm(&stub.base, 5, 60, 0)));

    let holder = verifier.lock_inflight("cred").await;
    let baseline = inflight_strong_count(&verifier, "cred");
    assert!(baseline >= 2, "map + holder, got {baseline}");

    // A second caller resolves the SAME mutex and blocks on it, holding its
    // own reference for the whole wait.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let waiter = {
        let verifier = Arc::clone(&verifier);
        tokio::spawn(async move {
            let guard = verifier.lock_inflight("cred").await;
            let _ = tx.send(guard);
        })
    };
    for _ in 0..10_000 {
        if inflight_strong_count(&verifier, "cred") > baseline {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        inflight_strong_count(&verifier, "cred") > baseline,
        "the waiter must hold its own reference before the holder releases"
    );

    // Releasing the holder must NOT remove an entry the waiter still needs.
    // The old `remove(key)`-on-release deleted it here, letting a NEWER
    // acquirer install a second mutex and cold-probe concurrently.
    drop(holder);
    assert!(
        verifier.inflight.contains_key("cred"),
        "a holder must not prune an entry a waiter still references"
    );

    // The waiter owns the guard now; its release is the last reference.
    let waiter_guard = rx.await.unwrap();
    drop(waiter_guard);
    waiter.await.unwrap();
    assert!(
        verifier.inflight.is_empty(),
        "the last release reclaims the slot"
    );
}

#[tokio::test]
async fn per_user_rate_cap_spaces_sequential_cold_probes() {
    let stub = BackendStub::spawn().await;
    // Authoritative rejections, negative caching disabled, and a 200ms cap:
    // every call is cold and must be spaced by the cap.
    stub.jmap_status.store(401, Ordering::SeqCst);
    let verifier = AuthVerifier::new(&cfg_warm(&stub.base, 5, 60, 200));

    let start = Instant::now();
    for _ in 0..3 {
        assert_eq!(
            verifier.verify_outcome("u", "pw").await,
            AuthOutcome::InvalidCredentials
        );
    }
    let elapsed = start.elapsed();
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        3,
        "each cold probe reaches the backend exactly once"
    );
    assert!(
        elapsed >= Duration::from_millis(360),
        "the rate cap must space two 200ms waits between three probes, got {elapsed:?}"
    );
}

#[tokio::test]
async fn shared_jmap_client_session_cache_backs_the_verifier() {
    // The verifier consults the shared client's session-auth cache: two
    // verifications of the same credential cost a single backend probe.
    let stub = BackendStub::spawn().await;
    let client = Arc::new(JmapClient::new(&stub.base).unwrap());
    let verifier = AuthVerifier::new_from_topology(&cfg_warm(&stub.base, 5, 60, 0), Some(client));

    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    // Second verification is served from the verifier's own credential
    // cache (a third call cannot be reached without a fresh verifier), so
    // the backend is hit exactly once here.
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(stub.jmap_hits.load(Ordering::SeqCst), 1);

    // An explicit invalidation must purge BOTH the verifier cache and the
    // shared client's session-auth cache, so the next verification really
    // re-probes the backend instead of being shadowed by a stale positive.
    verifier.invalidate_user("u");
    assert_eq!(
        verifier.verify_outcome("u", "pw").await,
        AuthOutcome::Verified
    );
    assert_eq!(
        stub.jmap_hits.load(Ordering::SeqCst),
        2,
        "invalidate_user must purge the shared session-auth cache too"
    );
}
/// A standalone verifier (one that was not handed the application client)
/// must still build exactly ONE JMAP client, not one per probe.
///
/// Proof by socket count: two cold probes for DIFFERENT users both reach
/// the backend, so neither the verifier cache nor the client's
/// per-credential cache can absorb the second one. A client shared across
/// probes reuses its keep-alive connection (1 accept); the old
/// per-probe construction opened one connection per probe (2 accepts).
#[tokio::test]
async fn standalone_verifier_reuses_one_jmap_connection_across_probes() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    let body = serde_json::json!({
        "apiUrl": "http://stub/api",
        "downloadUrl": "http://stub/d/{accountId}/{blobId}",
        "uploadUrl": "http://stub/u/{accountId}",
        "eventSourceUrl": "http://stub/e",
        "state": "s",
        "username": "u",
        "accounts": {},
        "primaryAccounts": {},
        "capabilities": {}
    })
    .to_string();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let counter = accepts.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let body = body.clone();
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
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let base = format!("http://127.0.0.1:{port}");
    let cfg = Config {
        jmap_base: base.clone(),
        caldav_base: String::new(),
        auth_probe_min_interval_ms: 0,
        auth_backend_failure_threshold: 50,
        ..Config::default()
    };

    let verifier = AuthVerifier::new(&cfg);
    assert_eq!(
        verifier.verify_outcome("u1@example.com", "pw1").await,
        AuthOutcome::Verified
    );
    assert_eq!(
        verifier.verify_outcome("u2@example.com", "pw2").await,
        AuthOutcome::Verified
    );
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "one client per verifier must reuse its pooled connection across \
             probes; a per-probe construction opens one per probe"
    );

    // Control: the pre-fix shape — a fresh client per probe — opens its own
    // connection each time, so the counter is genuinely observing sockets.
    for pw in ["pw3", "pw4"] {
        let client = JmapClient::new(&base).unwrap();
        assert_eq!(
            client
                .probe_auth("u3@example.com", &SecretString::from(pw))
                .await,
            CredentialCheck::Valid
        );
    }
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        3,
        "each throwaway client must open its own connection"
    );
}
