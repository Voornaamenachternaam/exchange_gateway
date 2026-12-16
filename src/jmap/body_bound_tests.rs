//! Transport bounds on backend response bodies (ROADMAP item 18).
//!
//! Every JMAP/CardDAV response is attacker-influenced backend output. The rule
//! is that the body is bounded BEFORE it is decoded or retained: a domain-level
//! guard afterwards does not protect the allocation. These tests drive a stub
//! that answers with an oversized body on each read path and assert the typed
//! refusal, plus a control proving a normal body still works.

use super::{ApiResponseTooLarge, JmapClient, SecretString, Value, json};

/// Small ceiling so the tests stay fast; the production default is 64 MiB.
const SMALL_CEILING: usize = 4 * 1024;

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

/// Which read path the stub inflates.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// `/session` answers a valid session padded with `pad` whitespace bytes.
    Session,
    /// The API endpoint answers `500` with `pad` bytes of body.
    ApiError,
    /// `/upload/...` answers `200` with `pad` bytes of body.
    UploadAck,
    /// `/download/...` answers `200` with `pad` bytes of body.
    Download,
}

#[derive(Clone)]
struct Ctl {
    base: String,
    mode: Mode,
    pad: usize,
}

/// A body with NO Content-Length (chunked), so the STREAMING ceiling is what
/// must catch it rather than the header short-circuit.
fn chunked_body(pad: usize) -> axum::body::Body {
    use futures_util::stream;
    let chunk = "x".repeat(1024);
    let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = (0..pad.div_ceil(1024))
        .map(|_| Ok(axum::body::Bytes::from(chunk.clone())))
        .collect();
    axum::body::Body::from_stream(stream::iter(chunks))
}

/// Spawn a stub whose selected path answers an oversized body.
async fn spawn_oversize_stub(mode: Mode, pad: usize) -> String {
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> Response {
        if ctl.mode == Mode::Session {
            let mut body = session_json(&ctl.base).to_string();
            body.push_str(&" ".repeat(ctl.pad));
            return body.into_response();
        }
        axum::Json(session_json(&ctl.base)).into_response()
    }
    async fn api(axum::Extension(ctl): axum::Extension<Ctl>) -> Response {
        let mut body = json!({"methodResponses": [], "sessionState": "s"}).to_string();
        body.push_str(&" ".repeat(ctl.pad));
        Response::builder()
            .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
            .body(axum::body::Body::from(body))
            .expect("stub response")
    }
    async fn upload(axum::Extension(ctl): axum::Extension<Ctl>) -> Response {
        chunked_body(ctl.pad).into_response()
    }
    async fn download(axum::Extension(ctl): axum::Extension<Ctl>) -> Response {
        chunked_body(ctl.pad).into_response()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .route("/upload/{account}", post(upload))
        .route("/download/{account}/{blob}", get(download))
        .layer(axum::Extension(Ctl {
            base: base.clone(),
            mode,
            pad,
        }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    base
}

fn small_client(base: &str) -> JmapClient {
    JmapClient::new(base)
        .expect("client")
        .with_max_response_bytes(SMALL_CEILING)
}

/// A session body past the ceiling is refused BEFORE decode. Mutation caught:
/// `Response::json()` (the pre-item-14 code) buffers whatever it is sent.
#[tokio::test]
async fn oversized_session_body_is_refused() {
    let base = spawn_oversize_stub(Mode::Session, SMALL_CEILING * 4).await;
    let client = small_client(&base);
    let err = client
        .get_session("u@example.com", &SecretString::from("pw"))
        .await
        .expect_err("an oversized session body must be refused");
    assert!(
        err.downcast_ref::<ApiResponseTooLarge>().is_some(),
        "expected the typed oversized-response error, got: {err}"
    );
}

/// The error-body preview is bounded: a 1 MiB error page must not be buffered
/// whole into the error message. Mutation caught: `Response::text()`.
#[tokio::test]
async fn error_body_is_bounded_to_a_preview() {
    let base = spawn_oversize_stub(Mode::ApiError, 1024 * 1024).await;
    let client = small_client(&base);
    let err = client
        .api_call(
            &base,
            &["urn:ietf:params:jmap:core"],
            vec![("Mailbox/get", json!({"accountId": "a"}), "c0")],
            "u@example.com",
            &SecretString::from("pw"),
        )
        .await
        .expect_err("a 500 must fail the call");
    let message = err.to_string();
    assert!(
        message.len() < 8 * 1024,
        "the error message must carry a bounded preview, saw {} bytes",
        message.len()
    );
    assert!(
        message.contains("500"),
        "the message must still name the status: {message}"
    );
}

/// The upload acknowledgment body is bounded before its blob id is parsed.
#[tokio::test]
async fn oversized_upload_ack_body_is_refused() {
    let base = spawn_oversize_stub(Mode::UploadAck, SMALL_CEILING * 4).await;
    let client = small_client(&base);
    let err = client
        .upload_blob_bytes(
            "a",
            bytes::Bytes::from_static(b"hello"),
            "u@example.com",
            &SecretString::from("pw"),
        )
        .await
        .expect_err("an oversized upload ack must be refused");
    assert!(
        err.downcast_ref::<ApiResponseTooLarge>().is_some(),
        "expected the typed oversized-response error, got: {err}"
    );
}

/// `download_blob` used to call `Response::bytes()` with no ceiling at all.
#[tokio::test]
async fn oversized_download_body_is_refused() {
    let base = spawn_oversize_stub(Mode::Download, SMALL_CEILING * 4).await;
    let client = small_client(&base);
    let err = client
        .download_blob("a", "blob-1", "u@example.com", &SecretString::from("pw"))
        .await
        .expect_err("an oversized blob download must be refused");
    assert!(
        err.downcast_ref::<ApiResponseTooLarge>().is_some(),
        "expected the typed oversized-response error, got: {err}"
    );
}

/// Control: a body under the ceiling still parses, so the guard is a ceiling
/// and not a blanket refusal.
#[tokio::test]
async fn session_body_within_the_ceiling_still_parses() {
    let base = spawn_oversize_stub(Mode::Download, 0).await;
    let client = small_client(&base);
    let session = client
        .get_session("u@example.com", &SecretString::from("pw"))
        .await
        .expect("a normal session body must parse");
    assert_eq!(session.username, "u");
}

/// An ENDLESS chunked body must be aborted once the accumulated size passes the
/// ceiling. A backend that never ends its response (or a proxy replaying one)
/// must not spin the gateway's read loop forever. Mutation caught: a cap that
/// is only checked against `Content-Length` (absent here) never fires.
#[tokio::test]
async fn endless_chunked_body_is_aborted_at_the_ceiling() {
    use axum::routing::get;
    use futures_util::stream;

    #[derive(Clone)]
    struct Ctl {
        base: String,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        axum::Json(session_json(&ctl.base))
    }
    async fn endless() -> axum::body::Body {
        let chunks = std::iter::repeat_with(|| {
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![b'x'; 1024]))
        });
        axum::body::Body::from_stream(stream::iter(chunks))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/download/{account}/{blob}", get(endless))
        .layer(axum::Extension(Ctl { base: base.clone() }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    let client = small_client(&base);

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        client.download_blob("a", "blob-1", "u@example.com", &SecretString::from("pw")),
    )
    .await
    .expect("an endless body must be aborted at the ceiling, not awaited forever");
    let err = outcome.expect_err("an endless body must be refused");
    assert!(
        err.downcast_ref::<ApiResponseTooLarge>().is_some(),
        "expected the typed oversized-response error, got: {err}"
    );
}

/// A TRUNCATED JSON body (a valid prefix of the session document) is a typed
/// decode error, never a silently defaulted session. Mutation caught: decoding
/// with `unwrap_or_default`/`.ok()`.
#[tokio::test]
async fn truncated_session_json_is_a_typed_error() {
    use axum::routing::get;

    async fn truncated() -> &'static str {
        // Cut mid-document: no closing braces.
        r#"{"apiUrl": "http://127.0.0.1:1", "username": "u""#
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let app = axum::Router::new().route("/session", get(truncated));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    let base = format!("http://127.0.0.1:{port}");
    let client = small_client(&base);

    let err = client
        .get_session("u@example.com", &SecretString::from("pw"))
        .await
        .expect_err("a truncated session document must not decode");
    assert!(
        err.to_string().to_ascii_lowercase().contains("session"),
        "the error must name the session decode: {err}"
    );
}
