use super::{
    AppState, Arc, Config, HeaderValue, Layer, Request, State, StatusCode, Storage, build_router,
    header, health_check, health_smoke, jmap_core_upload_limit, liveness_check, mapi_http_path,
    mapi_notification_wait_chunked, middleware, normalize_protocol_path, protocol_path_rewrite,
    query_map, request_span_target, smtp_readiness_gate, wants_large_body_budget,
};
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
        smtp_readiness_gate(&state).await.is_ok(),
        "a failed SMTP probe must not fail readiness while JMAP submission exists"
    );

    let smtp_only = Config {
        jmap_base: String::new(),
        ..base
    };
    let state = state_with_cfg(smtp_only).await;
    assert!(
        smtp_readiness_gate(&state).await.is_err(),
        "SMTP-only submission must fail readiness when the endpoint is unreachable"
    );

    let no_smtp = Config {
        email_enabled: false,
        smtp_host: String::new(),
        ..Default::default()
    };
    let state = state_with_cfg(no_smtp).await;
    assert!(smtp_readiness_gate(&state).await.is_ok());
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
