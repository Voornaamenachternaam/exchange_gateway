//! B2: the memory bound under CONCURRENT large attachments.
//!
//! A backend can answer every attachment download with a body far larger than
//! the per-request budget. The gateway must abort each transfer at its budget
//! (it cannot trust `Content-Length`, and the body is chunked here), so the
//! peak heap of N concurrent downloads is `O(N × budget)`, not `O(N × body)`.
//!
//! This file holds exactly ONE test on purpose: the measurement reads the
//! process's peak resident set size (`/proc/self/status` `VmHWM`), so any other
//! test running in parallel in the same binary would pollute it.
#![cfg(target_os = "linux")]

use std::sync::Arc;

use axum::response::Response;
use axum::routing::get;
use bytes::Bytes;
use exchange_gateway::jmap::JmapClient;
use futures_util::stream;
use secrecy::SecretString;

const CAP: usize = 256 * 1024;
const BODY: usize = 4 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
const CONCURRENCY: usize = 16;
/// How many transfers must overlap at the cap. Streaming blob DOWNLOADS hold no
/// request permit (a slow attachment must not starve sync), so this is the
/// measurement concurrency itself. Every transfer must be in flight at the cap
/// simultaneously, or the peak-RSS assertion would only cover the overlapping
/// subset (4 transfers buffering a whole 4 MiB body each is 16 MiB — below the
/// 32 MiB threshold — so a regressed per-request bound would PASS).
const IN_FLIGHT: usize = CONCURRENCY;
/// `CONCURRENCY × CAP` is 4 MiB; the per-connection HTTP buffers add a few MiB.
/// An unbounded implementation would buffer `CONCURRENCY × BODY` = 64 MiB.
const MAX_PEAK_GROWTH_KIB: u64 = 32 * 1024;

/// Read a `VmXXX:` value (KiB) from `/proc/self/status`.
///
/// `None` when the field cannot be read: a silently-zero sample would let the
/// growth assertion pass without measuring anything.
fn status_kib(field: &str) -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(field))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_capped_downloads_stay_within_the_per_request_bound() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let session_base = base.clone();
    // Every MEASURED transfer must be live simultaneously (see the download
    // route), so the peak-RSS measurement covers their combined buffers.
    let barrier = Arc::new(tokio::sync::Barrier::new(IN_FLIGHT));
    // How many measured transfers actually reached the cap before the barrier
    // released. The warm-up uses a separate path, so a transfer that never
    // overlapped (a permit/bind failure) cannot be hidden by it.
    let arrived = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let arrived_route = arrived.clone();
    let app = axum::Router::new()
        .route(
            "/session",
            get(move || {
                let base = session_base.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "apiUrl": base.clone(),
                        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                        "uploadUrl": format!("{base}/upload/{{accountId}}"),
                        "eventSourceUrl": format!("{base}/eventsource"),
                        "state": "s",
                        "username": "u@example.com",
                        "accounts": {
                            "a": {
                                "name": "u@example.com",
                                "isPersonal": true,
                                "isReadOnly": false,
                                "accountCapabilities": {}
                            }
                        },
                        "primaryAccounts": { "urn:ietf:params:jmap:mail": "a" },
                        "capabilities": { "urn:ietf:params:jmap:core": {} }
                    }))
                }
            }),
        )
        .route(
            "/download/{account}/{blob}",
            get(
                move |axum::extract::Path((_account, blob)): axum::extract::Path<(
                    String,
                    String,
                )>| {
                    let barrier = barrier.clone();
                    let arrived = arrived_route.clone();
                    async move {
                        // Chunked (no Content-Length), so the STREAMING budget is
                        // what must abort the transfer. Every stream serves exactly
                        // CAP bytes, then waits at a barrier until ALL CONCURRENCY
                        // transfers have reached the cap, and only then releases
                        // the over-cap byte. That forces every transfer to hold its
                        // buffer at the same time: a reader that buffers the whole
                        // body must retain CONCURRENCY buffers, while a correct one
                        // aborts on the extra byte. The wait is time-bounded so a
                        // reader that aborts early cannot hang the other streams.
                        //
                        // The WARM-UP request (`warm-…`) is deliberately kept off
                        // the measured barrier and counter: it exists only to
                        // create the connection pool, and letting it take a party
                        // would make the measured overlap depend on it.
                        let warm = blob.starts_with("warm-");
                        let stream = stream::unfold((0usize, barrier), move |(i, barrier)| {
                            let arrived = arrived.clone();
                            async move {
                                let served = i * CHUNK;
                                if served >= BODY {
                                    return None;
                                }
                                if served == CAP && !warm {
                                    // Every transfer that is in flight is at the cap
                                    // before any of them receives the over-cap bytes.
                                    arrived.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    let _ = tokio::time::timeout(
                                        std::time::Duration::from_millis(500),
                                        barrier.wait(),
                                    )
                                    .await;
                                }
                                Some((
                                    Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'x'; CHUNK])),
                                    (i + 1, barrier),
                                ))
                            }
                        });
                        Response::builder()
                            .status(200)
                            .body(axum::body::Body::from_stream(stream))
                            .expect("stub response")
                    }
                },
            ),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });

    let client = Arc::new(
        JmapClient::new(&base)
            .expect("client")
            .with_concurrency_limit(IN_FLIGHT),
    );
    let password = SecretString::from("pw");
    client
        .get_session("u@example.com", &password)
        .await
        .expect("session");
    // Warm one capped download so the connection pool and HTTP buffers exist
    // before the baseline measurement. The stub serves `warm-…` blobs WITHOUT
    // the measured barrier, so the warm-up cannot absorb a party.
    let _ = client
        .download_blob_capped("a", "warm-blob", "u@example.com", &password, CAP)
        .await;

    // Baseline on the HIGH-WATER MARK, not the current RSS: VmHWM never
    // decreases, so a transient spike that happened before this point (for
    // example while the stub body was allocated) must not be attributed to the
    // downloads, and a spike DURING them always shows up.
    let before = status_kib("VmHWM:")
        .expect("VmHWM must be readable: without it the growth assertion measures nothing");
    let mut handles = Vec::new();
    for i in 0..CONCURRENCY {
        let client = client.clone();
        let password = SecretString::from("pw");
        handles.push(tokio::spawn(async move {
            client
                .download_blob_capped("a", &format!("blob-{i}"), "u@example.com", &password, CAP)
                .await
        }));
    }
    for handle in handles {
        let err = handle
            .await
            .expect("task")
            .expect_err("a chunked body past the cap must be refused");
        assert!(
            err.downcast_ref::<exchange_gateway::jmap::BlobTooLarge>()
                .is_some(),
            "expected the typed too-large error, got: {err}"
        );
    }
    let peak = status_kib("VmHWM:")
        .expect("VmHWM must be readable: without it the growth assertion measures nothing");
    let arrivals = arrived.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        arrivals, CONCURRENCY,
        "all {CONCURRENCY} measured transfers must reach the cap before the barrier releases; \
         only {arrivals} did, so the overlap this measurement relies on did not happen"
    );
    let growth = peak.saturating_sub(before);
    assert!(
        growth < MAX_PEAK_GROWTH_KIB,
        "peak RSS grew {growth} KiB for {CONCURRENCY} concurrent {CAP}-byte-capped downloads; \
         an unbounded transfer would buffer {} KiB",
        (CONCURRENCY * BODY) / 1024
    );
}
