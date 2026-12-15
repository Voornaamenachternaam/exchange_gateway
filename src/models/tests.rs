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
