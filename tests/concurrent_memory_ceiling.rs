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
/// `CONCURRENCY × CAP` is 4 MiB; the per-connection HTTP buffers add a few MiB.
/// An unbounded implementation would buffer `CONCURRENCY × BODY` = 64 MiB.
const MAX_PEAK_GROWTH_KIB: u64 = 32 * 1024;

/// Read a `VmXXX:` value (KiB) from `/proc/self/status`.
fn status_kib(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(field))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_capped_downloads_stay_within_the_per_request_bound() {
    // The shared body is allocated BEFORE the baseline, and every served chunk
    // is a zero-copy `Bytes` slice of it, so the stub adds no per-request body
    // memory of its own.
    let shared = Bytes::from(vec![b'x'; BODY]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let session_base = base.clone();
    let route_body = shared.clone();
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
            get(move || {
                let body = route_body.clone();
                async move {
                    // Chunked (no Content-Length), so the STREAMING budget is
                    // what must abort the transfer.
                    let chunks: Vec<Result<Bytes, std::io::Error>> = (0..body.len() / CHUNK)
                        .map(|i| Ok(body.slice(i * CHUNK..(i + 1) * CHUNK)))
                        .collect();
                    Response::builder()
                        .status(200)
                        .body(axum::body::Body::from_stream(stream::iter(chunks)))
                        .expect("stub response")
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });

    let client = Arc::new(JmapClient::new(&base).expect("client"));
    let password = SecretString::from("pw");
    client
        .get_session("u@example.com", &password)
        .await
        .expect("session");
    // Warm one capped download so the connection pool and HTTP buffers exist
    // before the baseline measurement.
    let _ = client
        .download_blob_capped("a", "blob-warm", "u@example.com", &password, CAP)
        .await;

    // Baseline on the HIGH-WATER MARK, not the current RSS: VmHWM never
    // decreases, so a transient spike that happened before this point (for
    // example while the stub body was allocated) must not be attributed to the
    // downloads, and a spike DURING them always shows up.
    let before = status_kib("VmHWM:");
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
    let peak = status_kib("VmHWM:");
    let growth = peak.saturating_sub(before);
    assert!(
        growth < MAX_PEAK_GROWTH_KIB,
        "peak RSS grew {growth} KiB for {CONCURRENCY} concurrent {CAP}-byte-capped downloads; \
         an unbounded transfer would buffer {} KiB",
        (CONCURRENCY * BODY) / 1024
    );
}
