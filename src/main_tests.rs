use super::{
    AppState, Arc, Config, HeaderValue, Layer, Request, State, StatusCode, Storage, build_router,
    header, health_check, health_smoke, jmap_core_upload_limit, liveness_check, mapi_http_path,
    mapi_notification_wait_chunked, middleware, normalize_protocol_path, protocol_path_rewrite,
    query_map, request_span_target, smtp_readiness_gate, wants_large_body_budget,
};
use axum::response::Response;
use exchange_gateway::metrics::REGISTRY;
use secrecy::SecretString;

async fn state_with_backends(jmap_base: &str, caldav_base: &str) -> Arc<AppState> {
    let storage = Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = Config {
        jmap_base: jmap_base.to_string(),
        caldav_base: caldav_base.to_string(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// [MS-OXWSPHOTO] §3.1.5.1.1 — the REST `GetUserPhoto` resource is part of
/// the EWS virtual directory, which IIS matches case-insensitively and
/// with a tolerated trailing slash. Other EWS sub-resources stay
/// case-sensitive by contract.
#[test]
fn photo_path_is_canonicalised_case_insensitively() {
    assert_eq!(
        protocol_path_rewrite("/EWS/Exchange.asmx/s/GetUserPhoto").as_deref(),
        None,
        "the canonical spelling is not rewritten"
    );
    assert_eq!(
        protocol_path_rewrite("/ews/exchange.asmx/s/getuserphoto").as_deref(),
        Some("/EWS/Exchange.asmx/s/GetUserPhoto")
    );
    assert_eq!(
        protocol_path_rewrite("/EWS/Exchange.asmx/s/GetUserPhoto/").as_deref(),
        Some("/EWS/Exchange.asmx/s/GetUserPhoto")
    );
    assert_eq!(
        protocol_path_rewrite("/EWS/Services.wsdl").as_deref(),
        None,
        "the WSDL sub-resource is case-sensitive by contract"
    );
}

/// The REST photo route must exist on GET: an unauthenticated request is
/// answered 401 (not 404/405), and the lowercase spelling Autodiscover
/// clients may follow reaches it through the path normaliser.
#[tokio::test]
async fn photo_rest_route_answers_401_without_credentials() {
    use tower::ServiceExt;

    let state = state_with_backends("http://127.0.0.1:1", "").await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));
    for path in [
        "/EWS/Exchange.asmx/s/GetUserPhoto?email=user@example.com&size=HR48x48",
        "/ews/exchange.asmx/s/getuserphoto?email=user@example.com",
    ] {
        let request = Request::builder()
            .method("GET")
            .uri(path)
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = service.clone().oneshot(request).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "GET {path} must reach the photo handler"
        );
    }
}

/// Liveness is process-only: it MUST answer 200 regardless of any
/// dependency state and must never probe the backend.
#[tokio::test]
async fn liveness_always_alive() {
    let resp = liveness_check().await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// In-process stub backend answering every request 401, which both
/// `JmapClient::health_check` (2xx/401/403) and `verify_caldav_health`
/// (401) treat as "reachable".
async fn http_stub() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .await;
            });
        }
    });
    format!("http://{}", addr)
}

/// With no backend configured, authentication can never succeed
/// (verify_backend reports BackendUnavailable), so readiness must fail.
#[tokio::test]
async fn readiness_fails_without_backends() {
    let state = state_with_backends("", "").await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// The whole point of §20: an unreachable JMAP backend must fail the
/// readiness probe (503) even though the process itself is fine.
#[tokio::test]
async fn readiness_fails_when_jmap_unreachable() {
    let state = state_with_backends("http://127.0.0.1:1", "").await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// Reachable JMAP backend -> ready.
#[tokio::test]
async fn readiness_healthy_when_jmap_probe_answers() {
    let jmap = http_stub().await;
    let state = state_with_backends(&jmap, "").await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

/// §17 alignment: when JMAP is configured it is the SOLE auth arbiter —
/// a JMAP outage answers every front door 503, so CalDAV answering must
/// NOT flip readiness to 200 "degraded".
#[tokio::test]
async fn readiness_fails_when_jmap_down_even_if_caldav_up() {
    let caldav = http_stub().await;
    let state = state_with_backends("http://127.0.0.1:1", &caldav).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// A CalDAV-only deployment uses CalDAV as its sole arbiter: reachable
/// CalDAV -> ready, unreachable CalDAV -> 503.
#[tokio::test]
async fn readiness_follows_caldav_in_caldav_only_deployment() {
    let caldav = http_stub().await;
    let state = state_with_backends("", &caldav).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let state = state_with_backends("", "http://127.0.0.1:1").await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// §20 + §18 wiring: the readiness JMAP probe must go through the auth
/// verifier's shared, capacity-bounded client. The shared client's probe
/// counter makes the reuse OBSERVABLE: if verify_jmap_health ever
/// regresses to a throwaway client, the counter stops moving and this
/// test fails.
#[tokio::test]
async fn readiness_jmap_probe_uses_shared_client() {
    let state = state_with_backends("http://127.0.0.1:1", "").await;
    let shared = state
        .auth_verifier
        .shared_jmap_client()
        .expect("shared JMAP client must exist so /health/ready reuses one pool")
        .clone();
    let before = shared.health_probe_count();
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        shared.health_probe_count(),
        before + 1,
        "readiness probe must be handled by the shared client"
    );
}

async fn state_with_cfg(cfg: Config) -> Arc<AppState> {
    let storage = Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// AUDIT.md §9: SMTP is advisory when JMAP submission is configured (a
/// JMAP deployment can send without it) and REQUIRED when SMTP is the only
/// submission path.
#[tokio::test]
async fn smtp_gate_advisory_with_jmap_and_required_without() {
    let base = Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        smtp_host: "127.0.0.1".to_string(),
        smtp_port: 1,
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_with_cfg(base.clone()).await;
    assert!(
        smtp_readiness_gate(&state, std::time::Duration::from_millis(750))
            .await
            .is_ok(),
        "a failed SMTP probe must not fail readiness while JMAP submission exists"
    );

    let smtp_only = Config {
        jmap_base: String::new(),
        ..base
    };
    let state = state_with_cfg(smtp_only).await;
    assert!(
        smtp_readiness_gate(&state, std::time::Duration::from_millis(750))
            .await
            .is_err(),
        "SMTP-only submission must fail readiness when the endpoint is unreachable"
    );

    let no_smtp = Config {
        email_enabled: false,
        smtp_host: String::new(),
        ..Default::default()
    };
    let state = state_with_cfg(no_smtp).await;
    assert!(
        smtp_readiness_gate(&state, std::time::Duration::from_millis(750))
            .await
            .is_ok()
    );
}

/// AUDIT.md §5: a MAPI request without Basic credentials must get a 401
/// challenge, never a 200 carrying a ROP-level logon error (which Outlook
/// treats as fatal and never prompts for a password again).
#[tokio::test]
async fn mapi_without_credentials_challenges_with_401() {
    let cfg = Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mapi_enabled: true,
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_with_cfg(cfg).await;
    let resp = mapi_http_path(
        "/mapi/emsmdb",
        State(state),
        axum::http::HeaderMap::new(),
        axum::body::Bytes::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let challenge = resp
        .headers()
        .get(header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        challenge.eq_ignore_ascii_case("Basic realm=\"Exchange Gateway\"")
            || challenge.to_ascii_lowercase().starts_with("basic"),
        "unexpected challenge: {challenge:?}"
    );
}

/// AUDIT.md §5: an unreachable auth backend answers 503 + Retry-After, not
/// a 401 — a 401 would make Outlook discard an otherwise valid password.
#[tokio::test]
async fn mapi_backend_outage_answers_503_with_retry_after() {
    use base64::Engine as _;
    let cfg = Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mapi_enabled: true,
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let state = state_with_cfg(cfg).await;
    let mut headers = axum::http::HeaderMap::new();
    let creds = base64::engine::general_purpose::STANDARD.encode("user@example.com:pw");
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {creds}")).unwrap(),
    );
    let resp = mapi_http_path(
        "/mapi/emsmdb",
        State(state),
        headers,
        axum::body::Bytes::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(resp.headers().get(header::RETRY_AFTER).is_some());
    assert!(resp.headers().get(header::WWW_AUTHENTICATE).is_none());
}

/// AUDIT.md §6: NotificationWait must stream chunks (immediate PROCESSING,
/// then DONE with the response body) instead of blocking one HTTP response
/// past Cloudflare's ~100 s edge timeout.
#[tokio::test]
async fn mapi_notification_wait_is_chunked() {
    let cfg = Config {
        jmap_base: "http://127.0.0.1:1".to_string(),
        email_enabled: true,
        mapi_enabled: true,
        mapi_notification_wait_secs: 1,
        mapi_pending_period_ms: 1000,
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let mapi_state = std::sync::Arc::new(exchange_gateway::mapi::handler::MapiState::new(
        cfg.clone(),
        std::sync::Arc::new(exchange_gateway::auth::AuthVerifier::new(&cfg)),
    ));
    let req = exchange_gateway::mapi::transport::MapiRequest {
        kind: exchange_gateway::mapi::transport::RpcKind::Mailbox(
            exchange_gateway::mapi::transport::MapiRequestType::NotificationWait,
        ),
        request_id: "req-1".to_string(),
        client_application: None,
        client_info: None,
        cookies: Vec::new(),
        password: None,
        username: None,
        body: Vec::new().into(),
    };
    let resp = mapi_notification_wait_chunked(req, mapi_state);
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-pendingperiod")
            .and_then(|v| v.to_str().ok()),
        Some("1000")
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("chunked body");
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.starts_with("PROCESSING\r\n"),
        "first chunk must be PROCESSING, got: {text:?}"
    );
    let done = text.find("DONE\r\n").expect("DONE chunk");
    assert!(
        text[done..].contains("X-ResponseCode: "),
        "DONE must carry the response code: {text:?}"
    );
}

fn request(uri: &str, soap_action: Option<&str>) -> axum::http::Request<()> {
    let mut builder = axum::http::Request::builder().uri(uri);
    if let Some(action) = soap_action {
        builder = builder.header("soapaction", format!("\"{action}\""));
    }
    builder.body(()).unwrap()
}

#[test]
fn large_body_budget_selected_for_mime_carrying_commands_only() {
    let large = |uri: &str, action: Option<&str>| {
        let req = request(uri, action);
        wants_large_body_budget(req.uri(), req.headers())
    };
    // EAS multiplexes on `Cmd`.
    assert!(large(
        "/Microsoft-Server-ActiveSync?Cmd=SendMail&User=a%40example.com",
        None
    ));
    assert!(large("/microsoft-server-activesync/?Cmd=SmartReply", None));
    assert!(large("/Microsoft-Server-ActiveSync?Cmd=SmartForward", None));
    assert!(!large("/Microsoft-Server-ActiveSync?Cmd=Sync", None));
    assert!(!large("/Microsoft-Server-ActiveSync?Cmd=Ping", None));
    // EWS multiplexes on SOAPAction.
    assert!(large(
        "/EWS/Exchange.asmx",
        Some("http://schemas.microsoft.com/exchange/services/2006/messages/CreateItem")
    ));
    assert!(large(
        "/EWS/Exchange.asmx",
        Some("http://schemas.microsoft.com/exchange/services/2006/messages/SendItem")
    ));
    assert!(!large(
        "/EWS/Exchange.asmx",
        Some("http://schemas.microsoft.com/exchange/services/2006/messages/FindItem")
    ));
    // An absent SOAPAction is treated as an upload (never cut it short).
    assert!(large("/EWS/Exchange.asmx", None));
    // MAPI Execute carries ROP payloads on every request.
    assert!(large("/mapi/emsmdb", None));
    // Control-only surfaces stay on the short budget.
    assert!(!large("/autodiscover/autodiscover.xml", None));
    assert!(!large("/health/live", None));
}

#[test]
fn query_map_parses_eas_parameters() {
    let map = query_map("Cmd=Sync&User=u%40example.com&DeviceId=A%2Bb+C&Empty=");
    assert_eq!(map.get("Cmd").map(String::as_str), Some("Sync"));
    assert_eq!(map.get("User").map(String::as_str), Some("u@example.com"));
    assert_eq!(map.get("DeviceId").map(String::as_str), Some("A+b C"));
    assert!(map.contains_key("Empty"));
    assert!(query_map("").is_empty());
}

/// AUDIT.md §17/§19/§20: the pre-routing normaliser rewrites only
/// non-canonical spellings of the known protocol literals (case-insensitive,
/// trailing-slash tolerant). Already-canonical paths and case-sensitive
/// resources return `None` so the middleware is a no-op (and allocation-free)
/// on the hot path.
#[test]
fn protocol_path_rewrite_rewrites_known_variants_only() {
    for (input, expected) in [
        (
            "/microsoft-server-activesync/",
            "/Microsoft-Server-ActiveSync",
        ),
        (
            "/Microsoft-Server-ActiveSync/",
            "/Microsoft-Server-ActiveSync",
        ),
        ("/ews/exchange.asmx/", "/EWS/Exchange.asmx"),
        ("/EWS/exchange.asmx", "/EWS/Exchange.asmx"),
        ("/MAPI/EMSMDB/", "/mapi/emsmdb"),
        ("/mapi/nspi/", "/mapi/nspi"),
        (
            "/Autodiscover/Autodiscover.xml/",
            "/autodiscover/autodiscover.xml",
        ),
        (
            "/AUTODISCOVER/AUTODISCOVER.JSON",
            "/autodiscover/autodiscover.json",
        ),
        (
            "/AUTODISCOVER/AUTODISCOVER.JSON/V1.0/User@Example.com",
            "/autodiscover/autodiscover.json/v1.0/User@Example.com",
        ),
        (
            "/autodiscover/autodiscover.json/v1.0/User@Example.com/",
            "/autodiscover/autodiscover.json/v1.0/User@Example.com",
        ),
    ] {
        assert_eq!(
            protocol_path_rewrite(input).as_deref(),
            Some(expected),
            "{input}"
        );
    }
    // Canonical spellings (no rewrite needed), `/OAB/{guid}/{file}`, EWS
    // sub-resources (case-sensitive by contract), unrelated paths and an
    // empty v1.0 tail all stay unchanged.
    for unchanged in [
        "/Microsoft-Server-ActiveSync",
        "/EWS/Exchange.asmx",
        "/mapi/emsmdb",
        "/mapi/nspi",
        "/autodiscover/autodiscover.xml",
        "/autodiscover/autodiscover.svc",
        "/autodiscover/autodiscover.json",
        "/autodiscover/autodiscover.json/v1.0/User@Example.com",
        "/OAB/abc/def.lzx",
        "/EWS/Services.wsdl",
        "/health/live",
        "/ecp/",
        "/autodiscover/autodiscover.json/v1.0/",
        "/",
    ] {
        assert_eq!(protocol_path_rewrite(unchanged), None, "{unchanged}");
    }
}

#[test]
fn jmap_core_upload_limit_reads_the_session_capability() {
    let caps: std::collections::HashMap<String, serde_json::Value> = serde_json::json!({
        "urn:ietf:params:jmap:core": { "maxSizeUpload": 50_000_000u64 }
    })
    .as_object()
    .expect("object")
    .iter()
    .map(|(k, v)| (k.clone(), v.clone()))
    .collect();
    assert_eq!(jmap_core_upload_limit(&caps), Some(50_000_000));
    assert_eq!(
        jmap_core_upload_limit(&std::collections::HashMap::new()),
        None
    );
}

#[tokio::test]
async fn health_smoke_reports_version_and_git_with_no_store() {
    let response = health_smoke().await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("no-store")),
        "AUDIT.md §25: /health/smoke must never be cached"
    );
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .expect("smoke body");
    let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        value["git"].as_str().is_some_and(|sha| !sha.is_empty()),
        "git sha must be present: {value}"
    );
    assert_eq!(value["protocol"], "16.1");
}

#[test]
fn redacted_span_omits_query_but_keeps_path() {
    let uri: http::Uri =
        "/microsoft-server-activesync?Cmd=Sync&User=secret%40example.com&DeviceId=XYZ"
            .parse()
            .expect("uri");
    let redacted = request_span_target(&uri, false);
    assert_eq!(redacted, "/microsoft-server-activesync");
    assert!(!redacted.contains("secret%40example.com"));
    assert!(!redacted.contains("DeviceId"));
    // The operator opt-out keeps the full URI for protocol debugging.
    assert!(request_span_target(&uri, true).contains("User=secret%40example.com"));
}

// --- ROADMAP item 18: response-body ceiling ---

async fn state_with_response_cap(cap: usize) -> Arc<AppState> {
    let storage = Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let cfg = Config {
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        max_response_bytes: cap,
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// A response whose declared length is past the ceiling is refused, never
/// streamed. Mutation caught: dropping the middleware (or inverting the
/// comparison) lets the oversized body through.
#[tokio::test]
async fn response_body_past_the_ceiling_is_refused() {
    use tower::ServiceExt;

    let state = state_with_response_cap(2048).await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));
    let request = Request::builder()
        .method("GET")
        .uri("/__response_size_probe?n=4096")
        .body(axum::body::Body::empty())
        .expect("request");
    let resp = service.oneshot(request).await.expect("response");
    assert_eq!(
        resp.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "an over-ceiling response must be refused"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    assert!(
        body.len() < 1024,
        "the refused response must not carry the oversized payload, saw {} bytes",
        body.len()
    );
}

/// One byte past the ceiling is refused. The large-oversize case above would
/// also pass a `len > limit + 1` guard, so this pins the exact boundary.
#[tokio::test]
async fn response_body_one_byte_past_the_ceiling_is_refused() {
    use tower::ServiceExt;

    let state = state_with_response_cap(2048).await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));
    let request = Request::builder()
        .method("GET")
        .uri("/__response_size_probe?n=2049")
        .body(axum::body::Body::empty())
        .expect("request");
    let resp = service.oneshot(request).await.expect("response");
    assert_eq!(
        resp.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "a response one byte past the ceiling must be refused"
    );
}

/// Exactly at the ceiling is allowed: the guard is `>`, not `>=`, so a
/// legitimate maximum-sized response is not refused.
#[tokio::test]
async fn response_body_at_the_ceiling_is_served() {
    use tower::ServiceExt;

    let state = state_with_response_cap(2048).await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));
    let request = Request::builder()
        .method("GET")
        .uri("/__response_size_probe?n=2048")
        .body(axum::body::Body::empty())
        .expect("request");
    let resp = service.oneshot(request).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(body.len(), 2048);
}

/// The documented limitation, asserted so it stays a stated contract: a
/// STREAMED response has no declared length, so the middleware cannot bound it
/// and passes it through untouched (the per-surface render guards cover it).
#[tokio::test]
async fn streaming_response_without_content_length_passes_through() {
    use tower::ServiceExt;

    let state = state_with_response_cap(1024).await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));
    let request = Request::builder()
        .method("GET")
        .uri("/__streaming_response_probe")
        .body(axum::body::Body::empty())
        .expect("request");
    let resp = service.oneshot(request).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get(header::CONTENT_LENGTH).is_none(),
        "the probe must not declare a length, or this test proves nothing"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(body.len(), 8192);
}

// --- ADDITIONAL_TESTS.md B4: readiness / degraded surfaces -------------------

/// Spawn a JMAP stub that answers `/session` with a REAL session document so
/// the calendar-capability probe can read `capabilities`. `advertise_calendars`
/// controls whether `urn:ietf:params:jmap:calendars` is present.
async fn jmap_session_stub(advertise_calendars: bool) -> String {
    use axum::routing::get;
    use serde_json::{Value, json};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        advertise: bool,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        let mut capabilities = json!({
            "urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}
        });
        if ctl.advertise {
            capabilities["urn:ietf:params:jmap:calendars"] = json!({});
        }
        axum::Json(json!({
            "apiUrl": ctl.base,
            "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
            "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
            "eventSourceUrl": format!("{}/eventsource", ctl.base),
            "state": "s",
            "username": "admin",
            "accounts": {"a": {"name": "admin", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": capabilities
        }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .layer(axum::Extension(Ctl {
            base: base.clone(),
            advertise: advertise_calendars,
        }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    base
}

fn degraded_header(resp: &Response) -> Option<String> {
    resp.headers()
        .get("x-degraded-surfaces")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string())
}

async fn response_body(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("response body");
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn readiness_state(
    jmap_base: &str,
    caldav_base: &str,
    admin: Option<(&str, &str)>,
) -> Arc<AppState> {
    readiness_state_with_calendar(jmap_base, caldav_base, admin, true, true).await
}

async fn readiness_state_with_calendar(
    jmap_base: &str,
    caldav_base: &str,
    admin: Option<(&str, &str)>,
    email_enabled: bool,
    prefer_jmap_calendar: bool,
) -> Arc<AppState> {
    let storage = Storage::new("sqlite::memory:")
        .await
        .expect("in-memory storage");
    storage.init_schema().await.expect("schema init");
    let (admin_username, admin_password) = match admin {
        Some((u, p)) => (u.to_string(), p.to_string()),
        None => (String::default(), String::default()),
    };
    let cfg = Config {
        jmap_base: jmap_base.to_string(),
        caldav_base: caldav_base.to_string(),
        email_enabled,
        prefer_jmap_calendar,
        mail_domain: "example.com".to_string(),
        admin_username,
        admin_password,
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, Arc::new(storage)))
}

/// B4: with no admin credentials the directory surfaces (GAL autocomplete,
/// NSPI, OAB) degrade to the self-only stub — readiness must still be 200
/// (an outage is different) but NAME them, so an operator sees the degradation
/// without a restart. Mutation caught: dropping the header hides it silently.
#[tokio::test]
async fn readiness_names_degraded_directory_surfaces_without_admin_credentials() {
    let jmap = http_stub().await;
    let state = readiness_state(&jmap, "", None).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        degraded_header(&resp).as_deref(),
        Some("gal,nspi,oab"),
        "the directory surfaces must be reported"
    );
}

/// B4: a wired directory (admin credentials present) reports NOTHING — the
/// header must not be sent at all, so a client cannot mistake a healthy
/// gateway for a degraded one.
#[tokio::test]
async fn readiness_reports_no_degraded_surface_when_the_directory_is_wired() {
    let jmap = jmap_session_stub(true).await;
    let state = readiness_state(&jmap, "", Some(("admin", "pw"))).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        degraded_header(&resp),
        None,
        "no degraded surface to report"
    );
}

/// B4: calendar capability is checked at runtime. A JMAP backend that does
/// NOT advertise `urn:ietf:params:jmap:calendars` with no CalDAV fallback can
/// serve no calendar at all — readiness names `calendar`. Mutation caught:
/// dropping the probe (or the surface) hides a backend that cannot do
/// calendars.
#[tokio::test]
async fn readiness_names_calendar_when_the_backend_advertises_none() {
    let jmap = jmap_session_stub(false).await;
    let state = readiness_state(&jmap, "", Some(("admin", "pw"))).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(degraded_header(&resp).as_deref(), Some("calendar"));
}

/// B4: the same backend WITH the calendars capability is fully wired.
#[tokio::test]
async fn readiness_does_not_name_calendar_when_the_capability_is_advertised() {
    let jmap = jmap_session_stub(true).await;
    let state = readiness_state(&jmap, "", Some(("admin", "pw"))).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(degraded_header(&resp), None);
}

/// B4: CalDAV is the calendar fallback, so a JMAP backend without the
/// calendars capability is NOT degraded when CalDAV is configured.
#[tokio::test]
async fn readiness_does_not_name_calendar_when_caldav_is_configured() {
    let jmap = jmap_session_stub(false).await;
    let caldav = http_stub().await;
    let state = readiness_state(&jmap, &caldav, Some(("admin", "pw"))).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(degraded_header(&resp), None);
}

/// A delayed `/session` stub: the first request sleeps `first_delay` and
/// answers a valid session, every later one sleeps `later_delay` and answers
/// the same document. Lets a test make the status probe slow and the
/// capability probe slower, WITHOUT a live backend.
async fn delayed_session_stub(
    first_delay: std::time::Duration,
    later_delay: std::time::Duration,
) -> String {
    use axum::routing::get;
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct Ctl {
        base: String,
        calls: Arc<AtomicUsize>,
        first: std::time::Duration,
        later: std::time::Duration,
    }

    async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
        let n = ctl.calls.fetch_add(1, Ordering::SeqCst);
        let delay = if n == 0 { ctl.first } else { ctl.later };
        tokio::time::sleep(delay).await;
        axum::Json(json!({
            "apiUrl": ctl.base,
            "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
            "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
            "eventSourceUrl": format!("{}/eventsource", ctl.base),
            "state": "s",
            "username": "admin",
            "accounts": {"a": {"name": "admin", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
            "capabilities": {
                "urn:ietf:params:jmap:core": {"maxObjectsInGet": 500},
                "urn:ietf:params:jmap:calendars": {}
            }
        }))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new()
        .route("/session", get(session))
        .layer(axum::Extension(Ctl {
            base: base.clone(),
            calls: Arc::new(AtomicUsize::new(0)),
            first: first_delay,
            later: later_delay,
        }));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    base
}

/// Readiness must answer within ONE overall budget, not one budget per phase.
///
/// Mutation caught: bounding the status probe only by its own 5s HTTP timeout
/// lets a 3.5s status probe succeed and then spend up to another 2s in the
/// capability lookup — 5.5s total, past the shipped 5s healthcheck, so a
/// healthy container is marked unhealthy.
#[tokio::test]
async fn readiness_shares_one_deadline_across_both_probes() {
    let jmap = delayed_session_stub(
        std::time::Duration::from_millis(3500),
        std::time::Duration::from_secs(10),
    )
    .await;
    let state = readiness_state(&jmap, "", Some(("admin", "pw"))).await;
    let started = std::time::Instant::now();
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        health_check(State(state)),
    )
    .await
    .expect("readiness must not hang past its deadline");
    let elapsed = started.elapsed();
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a capability probe that cannot answer inside the remaining budget is unhealthy"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the whole answer ({elapsed:?}) must stay inside the 5s healthcheck budget"
    );
}

/// A status probe that alone exceeds the overall budget is unhealthy and the
/// capability probe is never attempted (its own 2s cap would otherwise stack on
/// top of a slow arbiter probe).
#[tokio::test]
async fn readiness_status_probe_is_bounded_by_the_overall_budget() {
    let jmap = delayed_session_stub(
        std::time::Duration::from_secs(10),
        std::time::Duration::from_secs(10),
    )
    .await;
    let state = readiness_state(&jmap, "", Some(("admin", "pw"))).await;
    let started = std::time::Instant::now();
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        health_check(State(state)),
    )
    .await
    .expect("readiness must not hang past its deadline");
    let elapsed = started.elapsed();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the status probe alone ({elapsed:?}) must not outlast the healthcheck budget"
    );
}

/// B4: the calendar handlers only take the JMAP path when the preference is
/// set, so a deployment with `prefer_jmap_calendar=false` and no CalDAV has NO
/// calendar backend even though the session advertises the capability.
/// Mutation caught: reporting on the capability alone.
#[tokio::test]
async fn readiness_names_calendar_when_jmap_calendar_is_not_preferred() {
    let jmap = jmap_session_stub(true).await;
    let state = readiness_state_with_calendar(&jmap, "", Some(("admin", "pw")), true, false).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(degraded_header(&resp).as_deref(), Some("calendar"));
}

/// B4: with `email_enabled=false` the state has no JMAP email client (only the
/// shared auth client), so every calendar read falls through to CalDAV. With no
/// CalDAV there is no calendar path even though the session advertises the
/// capability. Mutation caught: probing the auth client instead of the client
/// the calendar operations actually use.
#[tokio::test]
async fn readiness_names_calendar_when_the_email_client_is_disabled() {
    let jmap = jmap_session_stub(true).await;
    let state = readiness_state_with_calendar(&jmap, "", Some(("admin", "pw")), false, true).await;
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(degraded_header(&resp).as_deref(), Some("calendar"));
}

/// The runtime JMAP calendar WRITE gate is part of the calendar surface: with
/// no CalDAV and the write path disabled (deploy-time verification proved it
/// lossy), the EWS create/update handlers have no backend, so readiness must
/// name `calendar` even though the session advertises the capability.
/// Mutation caught: reporting on the capability alone and ignoring the gate.
#[tokio::test]
async fn readiness_names_calendar_when_the_jmap_write_gate_is_disabled() {
    let jmap = jmap_session_stub(true).await;
    let state = readiness_state(&jmap, "", Some(("admin", "pw"))).await;
    state.disable_jmap_calendar_writes();
    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(degraded_header(&resp).as_deref(), Some("calendar"));
}

/// B4: a session body that stalls past the readiness deadline is an explicit
/// readiness FAILURE (503), not a slow 200 the shipped 5-second healthcheck
/// turns into a timeout and not a fabricated "calendar missing" degradation.
#[tokio::test]
async fn readiness_fails_when_the_capability_lookup_stalls_past_the_deadline() {
    use axum::response::IntoResponse;
    use axum::routing::get;
    use futures_util::{StreamExt, stream};

    async fn stalled() -> axum::response::Response {
        // Headers + one chunk go out immediately, then the body never ends: the
        // status-only arbiter probe succeeds, and only the capability lookup
        // can hang.
        let chunks = stream::once(async {
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{\"capabilities\":{"))
        })
        .chain(stream::pending());
        axum::body::Body::from_stream(chunks).into_response()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let app = axum::Router::new().route("/session", get(stalled));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    let base = format!("http://127.0.0.1:{port}");
    let state = readiness_state(&base, "", Some(("admin", "pw"))).await;

    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        health_check(State(state)),
    )
    .await
    .expect("readiness must answer within the deadline, not await the body forever");
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a stalled capability lookup is an explicit readiness failure"
    );
    assert_eq!(
        degraded_header(&resp),
        None,
        "a lookup timeout is a failure, not a degraded surface"
    );
    assert_eq!(
        response_body(resp).await,
        "Calendar capability lookup timed out",
        "a deadline expiry must be reported as a timeout"
    );
}

/// A 2xx `/session` whose body is not a JMAP session object is a BACKEND
/// OUTAGE (`CredentialCheck::BackendError`), not a slow lookup. Readiness must
/// still answer 503, but the message must say the lookup FAILED rather than
/// that it timed out: the operator remedy (a dead backend) is different from a
/// deadline one, and the old `Err(())` conflated them. Mutation caught:
/// mapping every probe failure to "timed out".
#[tokio::test]
async fn readiness_reports_a_backend_failure_distinctly_from_a_timeout() {
    use axum::routing::get;

    async fn not_a_session() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({"not": "a jmap session"}))
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let app = axum::Router::new().route("/session", get(not_a_session));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    let base = format!("http://127.0.0.1:{port}");
    let state = readiness_state(&base, "", Some(("admin", "pw"))).await;

    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        health_check(State(state)),
    )
    .await
    .expect("readiness must answer");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(degraded_header(&resp), None);
    assert_eq!(
        response_body(resp).await,
        "Calendar capability lookup failed",
        "a backend error must not be reported as a timeout"
    );
}

// --- ADDITIONAL_TESTS.md B5: metrics exposure -------------------------------

/// B5: `/metrics` is an operator surface on an EXACT route. It must not be
/// reachable through the protocol fallback (which dispatches anything that
/// looks like the EAS virtual directory) nor through a trailing-slash or
/// case-variant path, or an unauthenticated client could read the gateway's
/// internals.
#[tokio::test]
async fn metrics_is_not_reachable_through_the_protocol_fallback() {
    use tower::ServiceExt;

    let state = state_with_backends("http://127.0.0.1:1", "").await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));
    for (method, path) in [
        ("POST", "/METRICS"),
        ("POST", "/Microsoft-Server-ActiveSync/metrics"),
        ("GET", "/metrics/"),
        ("GET", "/Metrics"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(axum::body::Body::empty())
            .expect("request");
        let resp = service.clone().oneshot(request).await.expect("response");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "{method} {path} must not reach the metrics handler"
        );
    }
}

/// B5: the exact route still serves Prometheus text, and the ops endpoints
/// keep their documented semantics: liveness 200 without touching a backend,
/// readiness 503 with no backend configured, and a protocol route still
/// demanding credentials (401) instead of answering data.
#[tokio::test]
async fn exact_ops_routes_and_protocol_auth_still_work() {
    use tower::ServiceExt;

    let state = state_with_backends("", "").await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));

    let resp = service
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/metrics")
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );

    let resp = service
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/health/live")
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = service
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/health/ready")
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "no backend configured is not ready"
    );

    let resp = service
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/Microsoft-Server-ActiveSync?Cmd=FolderSync&User=u&DeviceId=d")
                .body(axum::body::Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "the protocol route must still challenge for credentials"
    );
}

/// The metrics layer must sit OUTSIDE the response-size guard, so a refused
/// (over-ceiling) response is counted as the 500 the client received, not as
/// the handler's 200. Mutation caught: putting `record_http` inside
/// `guard_response_size` (the pre-fix order) counts a success.
#[tokio::test]
async fn over_ceiling_response_is_recorded_as_500_not_200() {
    use prometheus::Encoder;
    use tower::ServiceExt;

    fn probe_count(status: &str) -> f64 {
        let mut buf = Vec::new();
        prometheus::TextEncoder::new()
            .encode(&REGISTRY.gather(), &mut buf)
            .expect("encode metrics");
        let text = String::from_utf8(buf).expect("metrics are utf-8");
        text.lines()
            .filter(|line| {
                line.starts_with("http_requests_total{")
                    && line.contains("path=\"/oversz\"")
                    && line.contains(&format!("status=\"{status}\""))
            })
            .filter_map(|line| line.rsplit(' ').next().and_then(|v| v.parse::<f64>().ok()))
            .sum()
    }

    let state = state_with_response_cap(2048).await;
    let service = middleware::from_fn(normalize_protocol_path).layer(build_router(state));
    let request = Request::builder()
        .method("GET")
        .uri("/oversz?n=4096")
        .body(axum::body::Body::empty())
        .expect("request");
    let resp = service.oneshot(request).await.expect("response");
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        probe_count("500") >= 1.0,
        "the refused response must be counted as 500"
    );
    assert_eq!(
        probe_count("200"),
        0.0,
        "the refused response must NOT be counted as a success"
    );
}

/// B4: a JMAP backend that answers `/session` with a 2xx whose body is NOT a
/// session object breaks every JMAP call, so readiness must answer 503 — the
/// status-only arbiter probe cannot detect it, and a 200 would route traffic to
/// a gateway that cannot serve a single request. Mutation caught: treating a
/// capability-probe error as "not degraded" (the pre-fix `Ok(false)`).
#[tokio::test]
async fn readiness_fails_when_the_capability_probe_body_is_malformed() {
    use axum::routing::get;

    async fn garbage() -> &'static str {
        "{\"this\":\"is not a JMAP session\""
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let app = axum::Router::new().route("/session", get(garbage));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    let base = format!("http://127.0.0.1:{port}");
    let state = readiness_state(&base, "", Some(("admin", "pw"))).await;

    let resp = health_check(State(state)).await;
    assert_eq!(
        resp.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unparseable session body is an outage, not a healthy gateway"
    );
    assert_eq!(
        degraded_header(&resp),
        None,
        "an outage is a failure, not a degraded surface"
    );
}

/// B4: an admin credential the backend REJECTS is not an outage — mail still
/// works — so readiness stays 200 and names the calendar surface it could not
/// verify. Mutation caught: mapping the rejection to 503 (which would take a
/// working gateway out of rotation over a config typo).
#[tokio::test]
async fn readiness_stays_ready_but_names_calendar_when_admin_auth_is_rejected() {
    use axum::routing::get;

    async fn unauthorized() -> (StatusCode, &'static str) {
        (StatusCode::UNAUTHORIZED, "no")
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let app = axum::Router::new().route("/session", get(unauthorized));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });
    let base = format!("http://127.0.0.1:{port}");
    let state = readiness_state(&base, "", Some(("admin", "pw"))).await;

    let resp = health_check(State(state)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(degraded_header(&resp).as_deref(), Some("calendar"));
}
