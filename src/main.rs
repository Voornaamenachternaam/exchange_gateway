// src/main.rs
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::{
    Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use exchange_gateway::{
    autodiscover, config::Config, eas, ecp, ews, logging, metrics::REGISTRY, metrics::record_http,
    models::AppState, oab, rate_limit::check_rate_limit, storage::Storage, util,
    validation::validate_request,
};
use prometheus::{Encoder, TextEncoder};
use tokio::net::TcpListener;
use tokio::signal;
use tower::Layer;
use tower_http::{
    catch_panic::CatchPanicLayer, compression::CompressionLayer, limit::RequestBodyLimitLayer,
    sensitive_headers::SetSensitiveRequestHeadersLayer, set_header::SetResponseHeaderLayer,
    timeout::DeadlineBody, trace::TraceLayer,
};
use tracing::{Level, debug, info, warn};

#[cfg(test)]
mod http_wire_tests;
#[cfg(test)]
mod panic_guard_tests;

const REQUEST_BODY_LIMIT_MARGIN: usize = 1024;

/// AUDIT.md §25: predicate that only compresses responses with a known
/// content length >= `n`. Small responses (Ping Status 1/2 bodies ~100–200
/// bytes) flush immediately without the Content-Length → chunked round-trip
/// that `CompressionLayer` otherwise forces.
#[derive(Clone, Copy, Debug, Default)]
struct MinCompressionLen(usize);

impl tower_http::compression::Predicate for MinCompressionLen {
    fn should_compress<B>(&self, response: &http::Response<B>) -> bool
    where
        B: http_body::Body,
    {
        let Some(len) = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
        else {
            return false;
        };
        len >= self.0
    }
}

/// AUDIT.md §13 — decide whether a request belongs under the LARGE body-read
/// budget. EAS multiplexes every command on one path, so the decision reads
/// `Cmd`; EWS multiplexes every operation in the SOAP body, so it reads the
/// `SOAPAction` header (an absent header defaults to LARGE: an unrecognised
/// upload must not be cut short).
fn wants_large_body_budget(uri: &Uri, headers: &axum::http::HeaderMap) -> bool {
    let path = uri.path().trim_end_matches('/').to_ascii_lowercase();
    if path == "/microsoft-server-activesync" {
        return uri.query().is_some_and(|query| {
            query.split('&').any(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                key.eq_ignore_ascii_case("Cmd")
                    && matches!(
                        value.to_ascii_lowercase().as_str(),
                        "sendmail" | "smartreply" | "smartforward"
                    )
            })
        });
    }
    if path.starts_with("/ews/") {
        return match headers
            .get("soapaction")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().trim_matches('"'))
        {
            Some(action) => {
                let operation = action.rsplit('/').next().unwrap_or(action);
                matches!(
                    operation.to_ascii_lowercase().as_str(),
                    "createitem" | "senditem" | "updateitem"
                )
            }
            None => true,
        };
    }
    path.starts_with("/mapi/")
}

/// AUDIT.md §13 — apply the per-command body-read budget. `DeadlineBody`
/// bounds the total time to read the body (unlike an idle timeout, a slow but
/// steady 20 MiB upload on a 2 Mbit/s link would never trip an idle timer).
async fn body_read_deadline(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let budget = if wants_large_body_budget(&parts.uri, &parts.headers) {
        Duration::from_secs(state.cfg.body_timeout_large_secs)
    } else {
        Duration::from_secs(state.cfg.body_timeout_secs)
    };
    let request = Request::from_parts(parts, Body::new(DeadlineBody::new(budget, body)));
    next.run(request).await
}

/// AUDIT.md §24 — request span that never carries the query string at
/// INFO/DEBUG unless the operator opted out. EAS puts `User=<email>` and
/// `DeviceId=` in the query, which the default `TraceLayer` span emitted in
/// full.
#[derive(Clone)]
struct RedactedRequestSpan {
    include_query: bool,
}

/// The value a request span logs: the path alone (default) or the full URI
/// when the operator opted out of redaction.
fn request_span_target(uri: &http::Uri, include_query: bool) -> String {
    if include_query {
        uri.to_string()
    } else {
        uri.path().to_string()
    }
}

impl<B> tower_http::trace::MakeSpan<B> for RedactedRequestSpan {
    fn make_span(&mut self, request: &http::Request<B>) -> tracing::Span {
        if self.include_query {
            tracing::span!(
                Level::DEBUG,
                "request",
                method = %request.method(),
                uri = %request_span_target(request.uri(), true),
                version = ?request.version(),
            )
        } else {
            tracing::span!(
                Level::DEBUG,
                "request",
                method = %request.method(),
                path = %request_span_target(request.uri(), false),
                version = ?request.version(),
            )
        }
    }
}

/// If `path` is a non-canonical spelling (different casing or a trailing slash)
/// of a known protocol endpoint, return the canonical path to rewrite it to.
/// Returns `None` when the path is already canonical or is not a protocol
/// endpoint, so the middleware never rewrites (or allocates) on the hot path.
///
/// IIS — the real Exchange front end — matches these paths case-insensitively
/// and tolerates a trailing slash, and the target clients/proxies probe
/// several spellings (AUDIT.md §17/§19/§20). Only the exact protocol literals
/// are rewritten; `/OAB/{guid}/{file}` and EWS sub-resources such as
/// `/EWS/Services.wsdl` are case-sensitive by contract and pass through
/// untouched. The V2-JSON email tail is preserved verbatim (only the fixed
/// prefix is canonicalised).
fn protocol_path_rewrite(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    const EXACT: &[&str] = &[
        "/Microsoft-Server-ActiveSync",
        "/EWS/Exchange.asmx",
        "/mapi/emsmdb",
        "/mapi/nspi",
        "/autodiscover/autodiscover.xml",
        "/autodiscover/autodiscover.svc",
        "/autodiscover/autodiscover.json",
    ];
    for canonical in EXACT {
        if trimmed == *canonical {
            // Already canonical: rewrite only to strip a trailing slash.
            return (trimmed.len() != path.len()).then(|| (*canonical).to_string());
        }
        if trimmed.eq_ignore_ascii_case(canonical) {
            return Some((*canonical).to_string());
        }
    }
    // [MS-OXWSPHOTO] §3.1.5.1.1 — the REST `GetUserPhoto` resource lives under
    // the EWS virtual directory, and IIS (the real Exchange front end) matches
    // it case-insensitively. Only this one sub-resource is case-folded:
    // `/EWS/Services.wsdl` and friends stay case-sensitive by contract.
    const PHOTO_PATH: &str = "/EWS/Exchange.asmx/s/GetUserPhoto";
    if trimmed.eq_ignore_ascii_case(PHOTO_PATH) {
        // Rewrite when the spelling differs OR a trailing slash must be
        // stripped; an already-canonical path passes through untouched.
        return (trimmed != PHOTO_PATH || trimmed.len() != path.len())
            .then(|| PHOTO_PATH.to_string());
    }
    const V2_PREFIX: &str = "/autodiscover/autodiscover.json/v1.0/";
    if let Some(head) = trimmed.get(..V2_PREFIX.len())
        && head.eq_ignore_ascii_case(V2_PREFIX)
    {
        let email = &trimmed[V2_PREFIX.len()..];
        if email.is_empty() {
            return None;
        }
        if head == V2_PREFIX && trimmed.len() == path.len() {
            return None; // canonical prefix, no trailing slash: nothing to do
        }
        return Some(format!("{V2_PREFIX}{email}"));
    }
    None
}

/// Pre-routing middleware that applies [`protocol_path_rewrite`] so every
/// registered protocol route sees the canonical spelling. Wrapping the router
/// (not a per-route layer) is required: axum matches the path before route
/// layers run, so a rewrite has to happen before dispatch.
async fn normalize_protocol_path(mut request: Request, next: Next) -> Response {
    if let Some(canonical) = protocol_path_rewrite(request.uri().path()) {
        let path_and_query = match request.uri().query() {
            Some(query) => format!("{canonical}?{query}"),
            None => canonical,
        };
        if let Ok(pq) = path_and_query.parse::<http::uri::PathAndQuery>() {
            let mut parts = request.uri().clone().into_parts();
            parts.path_and_query = Some(pq);
            if let Ok(uri) = Uri::from_parts(parts) {
                *request.uri_mut() = uri;
            }
        }
    }
    next.run(request).await
}

/// Serve `router` with [`normalize_protocol_path`] applied ahead of routing.
/// Shared by the production listener and the HTTP test harnesses so the wire
/// tests exercise the same path handling clients hit.
async fn serve_normalized<F>(
    listener: TcpListener,
    router: Router,
    shutdown: F,
) -> std::io::Result<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let service = middleware::from_fn(normalize_protocol_path).layer(router);
    axum::serve(
        listener,
        axum::ServiceExt::<Request>::into_make_service(service),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

/// AUDIT.md §20 — IIS matches the EAS path case-insensitively and tolerates a
/// trailing slash. Canonical spellings are registered as routes; every other
/// casing lands here and is dispatched to the same handler. This fallback is a
/// safety net for a router served without [`normalize_protocol_path`] (e.g. a
/// unit test that mounts `build_router` directly); the production listener
/// normalises the path before dispatch.
async fn eas_path_fallback(State(state): State<Arc<AppState>>, request: Request) -> Response {
    if !request
        .uri()
        .path()
        .trim_end_matches('/')
        .eq_ignore_ascii_case("/Microsoft-Server-ActiveSync")
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (parts, body) = request.into_parts();
    let limit = state
        .cfg
        .max_mime_data_bytes()
        .saturating_add(REQUEST_BODY_LIMIT_MARGIN);
    let body = match axum::body::to_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (StatusCode::PAYLOAD_TOO_LARGE, "Request body too large").into_response();
        }
    };
    let query = query_map(parts.uri.query().unwrap_or(""));
    eas::handle(
        State(state),
        parts.method,
        Query(query),
        parts.headers,
        body,
    )
    .await
}

fn query_map(query: &str) -> HashMap<String, String> {
    // Mirror axum's `Query` decoding so the case/trailing-slash fallback sees
    // the same `User`/`DeviceId` values as the canonical routes.
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

/// Build the authentication advertisement the Autodiscover Outlook response
/// renders in its EXCH/EXPR `<Protocol>` blocks. When MAPI/HTTP HMA is
/// configured (`GATEWAY_MAPI_HMA_ENABLED` with a populated
/// `GATEWAY_MAPI_OIDC_ISSUER`) the gateway advertises Modern Auth
/// (`OAuth2/CertificateBased` + `<OauthUrl>` + `<CompactDomain>`) so Classic
/// Outlook for Windows provisions the account via Modern Auth; otherwise it
/// advertises Basic auth (backwards-compatible).
fn autodiscover_auth_advert(cfg: &Config) -> autodiscover::AuthAdvert {
    if cfg.mapi_hma_enabled && !cfg.mapi_oidc_issuer.is_empty() {
        autodiscover::AuthAdvert::Modern {
            oauth_url: cfg.mapi_oidc_issuer.clone(),
        }
    } else {
        autodiscover::AuthAdvert::Basic
    }
}

async fn autodiscover_xml(
    State(state): State<Arc<AppState>>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    body: String,
) -> Response {
    use secrecy::ExposeSecret;
    let start = std::time::Instant::now();
    let host = &state.cfg.gateway_host;

    // For GET requests (redirect discovery per MS-OXDISCO §3.1.5.4),
    // use email from query parameter or fall back to empty string.
    // For POST requests, parse email from the XML body.
    let email = if method == axum::http::Method::GET {
        params
            .iter()
            .find(|(k, _)| {
                k.eq_ignore_ascii_case("emailaddress") || k.eq_ignore_ascii_case("email")
            })
            .map(|(_, v)| exchange_gateway::util::nfc(v.trim()))
            .unwrap_or_default()
    } else {
        autodiscover::extract_email_from_body_xml(&body).unwrap_or_default()
    };

    // Extract Accept-Language header for culture in mobilesync response
    let accept_language = headers
        .get(axum::http::header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok());

    debug!(
        target: "http",
        method = %method,
        path = "/autodiscover/autodiscover.xml",
        body_len = body.len(),
        email = %util::redact_email(&email),
        "Autodiscover XML request received"
    );

    // Resolve the mobilesync <User>/<DisplayName> (MS-ASCMD §2.2.3.49.1) for
    // ActiveSync / Outlook Android provisioning. Per MS-ASCMD the element is
    // "the user's display name in the directory service", so when a directory
    // service is configured we resolve the account's real name; otherwise we
    // fall back to a name derived from the request email (never the gateway
    // product brand, which would be presented as the account owner's
    // identity). Three gating rules avoid wasted/unsafe work:
    //
    //  1. Schema: `mobilesync_display_name` is consumed ONLY by the mobilesync
    //     response branch; Outlook-desktop requests never read it. Detect the
    //     schema first and skip the whole resolution for Outlook requests.
    //  2. Blocking work: `derive_display_name` (the no-directory fallback) is
    //     pure string manipulation — never offload it to `spawn_blocking`.
    //     Only the directory `resolve_email_blocking` path needs a blocking
    //     thread (the trait contract is blocking).
    //  3. Security: a directory lookup for an arbitrary client-supplied email
    //     discloses that account's real display name (PII) and enables
    //     directory-name enumeration by anonymous callers or by callers who
    //     supply *another* user's email. So the directory is only consulted
    //     when the request carries Basic credentials that authenticate against
    //     Stalwart AND the authenticated principal's canonical email matches
    //     the requested email. Anonymous or mismatched callers get only the
    //     disclosure-free `derive_display_name` fallback (built solely from
    //     the email they themselves supplied).
    let display_name = if !autodiscover::is_mobilesync_schema(&body) {
        // Outlook-desktop path does not use mobilesync_display_name at all.
        String::new()
    } else if state.directory.is_none() {
        // No directory configured → pure derivation, no blocking thread.
        autodiscover::derive_display_name(&email)
    } else {
        // Directory present → only let it disclose a name to the account's
        // own authenticated owner. Decode Basic creds, then short-circuit on
        // the principal match BEFORE the backend auth round-trip (so a caller
        // supplying *another* user's email never triggers a Stalwart
        // verifyCredentials call — a DoS-amplification guard). Verify the
        // CANONICAL username (matching the gateway's other authenticated
        // paths), and hold the password in a zeroized `SecretString` for the
        // lifetime of this check rather than a bare `String`.
        let dir_eligible = match decode_basic_auth(&headers) {
            Some((user, pass)) => {
                let auth_user = util::canonicalize_username(&user, &state.cfg.mail_domain);
                let request_canonical = util::canonicalize_username(&email, &state.cfg.mail_domain);
                let secret_pass = secrecy::SecretString::from(pass);
                !auth_user.is_empty()
                    && auth_user == request_canonical
                    && state
                        .auth_verifier
                        .verify(&auth_user, secret_pass.expose_secret())
                        .await
            }
            None => false,
        };
        if dir_eligible {
            let email_for_resolve = email.clone();
            let dir = state.directory.clone();
            let handle = tokio::task::spawn_blocking(move || {
                autodiscover::resolve_user_display_name(dir.as_ref(), &email_for_resolve)
            });
            match handle.await {
                Ok(name) => name,
                Err(err) => {
                    // JoinError (panic / cancellation / pool exhaustion) —
                    // never silently drop it. Log with the redacted email so
                    // runtime instability is diagnosable, then fall back to
                    // the disclosure-free derive so the response still carries
                    // a name instead of being silently emptied.
                    warn!(
                        target: "http",
                        email = %util::redact_email(&email),
                        error = %err,
                        "spawn_blocking display-name resolution failed; \
                         falling back to derived name"
                    );
                    autodiscover::derive_display_name(&email)
                }
            }
        } else {
            // Anonymous / unauthenticated / principal mismatch → do NOT
            // consult the directory; derive solely from the supplied email.
            autodiscover::derive_display_name(&email)
        }
    };

    let auth_advert = autodiscover_auth_advert(&state.cfg);
    let req = autodiscover::AutodiscoverXmlRequest {
        host: host.as_str(),
        body: &body,
        email: &email,
        accept_language,
        mail_host: &state.cfg.mail_host,
        include_imap_smtp: state.smtp_client.is_some(),
        // AUDIT3 #17: advertise mapiHttp whenever the MAPI/HTTP surface is
        // enabled. The shipped compose (MAPI on, HMA off) deliberately
        // advertises it: the endpoint accepts Basic credentials without HMA
        // (mapi/logon.rs verifies Basic via the AuthVerifier; the HMA
        // bearer gate is an additional path, not a requirement), and Classic
        // Outlook for Windows uses MAPI/HTTP rather than EWS for the
        // mailbox, so omitting the block would leave Basic-capable clients
        // without the only working transport (there is no Outlook Anywhere
        // route). The block is omitted only when MAPI is fully disabled.
        include_mapi_http: state.cfg.mapi_enabled,
        auth_advert: &auth_advert,
        mobilesync_display_name: &display_name,
    };
    let (status, hdrs, body_out) = autodiscover::handle_autodiscover_xml(&req);

    let elapsed_ms = start.elapsed().as_millis();
    let success = status.is_success();

    if success {
        info!(
            target: "http",
            method = %method,
            path = "/autodiscover/autodiscover.xml",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            response_len = body_out.len(),
            email = %util::redact_email(&email),
            "Autodiscover XML completed"
        );
    } else {
        warn!(
            target: "http",
            method = %method,
            path = "/autodiscover/autodiscover.xml",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            email = %util::redact_email(&email),
            "Autodiscover XML failed"
        );
    }

    build_response(status, &hdrs, body_out)
}

async fn autodiscover_soap(State(state): State<Arc<AppState>>, body: String) -> Response {
    let start = std::time::Instant::now();
    let host = &state.cfg.gateway_host;

    debug!(
        target: "http",
        method = "POST",
        path = "/autodiscover/autodiscover.svc",
        body_len = body.len(),
        "Autodiscover SOAP request received"
    );

    let (status, hdrs, body_out) = autodiscover::handle_autodiscover_soap(host, &body);

    let elapsed_ms = start.elapsed().as_millis();
    let success = status.is_success();

    if success {
        info!(
            target: "http",
            method = "POST",
            path = "/autodiscover/autodiscover.svc",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            response_len = body_out.len(),
            "Autodiscover SOAP completed"
        );
    } else {
        warn!(
            target: "http",
            method = "POST",
            path = "/autodiscover/autodiscover.svc",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            "Autodiscover SOAP failed"
        );
    }

    build_response(status, &hdrs, body_out)
}

/// Autodiscover V2 JSON request body. AutoDetect clients that POST the V2
/// request send `{"Emails":["user@example.com"],"Protocol":"ActiveSync"}`; an
/// `Email` string is also accepted.
#[derive(Debug, serde::Deserialize)]
struct AutodiscoverJsonBody {
    #[serde(rename = "Protocol", alias = "protocol")]
    protocol: Option<String>,
    #[serde(rename = "Emails", alias = "emails")]
    emails: Option<Vec<String>>,
    #[serde(rename = "Email", alias = "email")]
    email: Option<String>,
}

/// Merge the V2 JSON query parameters with a POST body (if any). The query
/// string is authoritative; the body only fills the gaps.
fn autodiscover_json_inputs(
    params: &autodiscover::AutodiscoverJsonParams,
    body: &[u8],
) -> (Option<String>, Option<String>) {
    let mut protocol = params.protocol.clone();
    let mut email = params.email.clone();
    if !body.is_empty()
        && let Ok(parsed) = serde_json::from_slice::<AutodiscoverJsonBody>(body)
    {
        protocol = protocol.or(parsed.protocol);
        email = email
            .or(parsed.email)
            .or_else(|| parsed.emails.and_then(|emails| emails.into_iter().next()));
    }
    (protocol, email)
}

async fn autodiscover_json(
    State(state): State<Arc<AppState>>,
    method: axum::http::Method,
    Query(params): Query<autodiscover::AutodiscoverJsonParams>,
    body: axum::body::Bytes,
) -> Response {
    let start = std::time::Instant::now();
    let host = &state.cfg.gateway_host;
    let (protocol, email) = autodiscover_json_inputs(&params, &body);

    debug!(
        target: "http",
        method = %method,
        path = "/autodiscover/autodiscover.json",
        protocol = ?protocol,
        email = ?email.as_deref().map(util::redact_email),
        "Autodiscover JSON request received"
    );

    let (status, hdrs, body_out) =
        autodiscover::handle_autodiscover_json(host, protocol.as_deref(), email.as_deref());

    let elapsed_ms = start.elapsed().as_millis();
    let success = status.is_success();

    if success {
        info!(
            target: "http",
            method = %method,
            path = "/autodiscover/autodiscover.json",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            response_len = body_out.len(),
            protocol = ?protocol,
            "Autodiscover JSON completed"
        );
    } else {
        warn!(
            target: "http",
            method = %method,
            path = "/autodiscover/autodiscover.json",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            protocol = ?protocol,
            "Autodiscover JSON failed"
        );
    }

    build_response(status, &hdrs, body_out)
}

/// Autodiscover V2 JSON handler with email in URL path.
///
/// Some Outlook versions use the path format
/// `/autodiscover/autodiscover.json/v1.0/{email}` instead of query parameters.
/// This handler extracts the email from the path and the protocol from
/// query parameters, then delegates to the standard JSON handler.
async fn autodiscover_json_v1(
    State(state): State<Arc<AppState>>,
    method: axum::http::Method,
    Path(email): Path<String>,
    Query(params): Query<autodiscover::AutodiscoverJsonParams>,
    body: axum::body::Bytes,
) -> Response {
    let start = std::time::Instant::now();
    let host = &state.cfg.gateway_host;
    let (protocol, _) = autodiscover_json_inputs(&params, &body);

    debug!(
        target: "http",
        method = %method,
        path = "/autodiscover/autodiscover.json/v1.0/{email}",
        protocol = ?protocol,
        email = %util::redact_email(&email),
        "Autodiscover JSON V2 path request received"
    );

    let (status, hdrs, body_out) =
        autodiscover::handle_autodiscover_json(host, protocol.as_deref(), Some(email.as_str()));

    let elapsed_ms = start.elapsed().as_millis();
    let success = status.is_success();

    if success {
        info!(
            target: "http",
            method = %method,
            path = "/autodiscover/autodiscover.json/v1.0/{email}",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            response_len = body_out.len(),
            protocol = ?protocol,
            "Autodiscover JSON V2 path completed"
        );
    } else {
        warn!(
            target: "http",
            method = %method,
            path = "/autodiscover/autodiscover.json/v1.0/{email}",
            status = status.as_u16(),
            elapsed_ms = elapsed_ms,
            protocol = ?protocol,
            "Autodiscover JSON V2 path failed"
        );
    }

    build_response(status, &hdrs, body_out)
}

/// Offline Address Book (OAB) download handler — MS-OXOAB / MS-OXWOAB.
///
/// Serves the OAB virtual directory advertised by `autodiscover::oab_url` so
/// Outlook for Windows can download a directory-backed offline address book
/// instead of hitting a 404 (audit gap §1.1). Delegates to [`oab::handle_oab`]
/// which authenticates via Basic auth against the shared [`AuthVerifier`],
/// serves the `oab.xml` manifest and a real OAB v3 details binary generated
/// from the operator-configured directory. See `src/oab.rs` for the format
/// and security details.
async fn oab_download(
    State(state): State<Arc<AppState>>,
    Path((guid, file)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> Response {
    oab::handle_oab(State(state), guid, file, headers).await
}

/// ECP (Exchange Control Panel) landing page (no trailing path). Delegates to
/// `ecp::handle_ecp` with `path = None` so the bare `/ecp` and `/ecp/` routes
/// render the same authenticated landing page as a deep-linked path.
async fn ecp_root(State(state): State<Arc<AppState>>, headers: axum::http::HeaderMap) -> Response {
    ecp::handle_ecp(State(state), None, headers).await
}

/// ECP deep-link handler: Classic Outlook appends path segments + query strings
/// to the advertised `<EcpUrl>` base, producing requests like `/ecp/Options/`
/// or `/ecp/?rfr=ool&exsc=1`. The trailing-path capture is opaque to the
/// gateway; it is recorded as page context so the panel never 404s.
async fn ecp_path(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    ecp::handle_ecp(State(state), Some(path), headers).await
}

fn build_response(
    status: StatusCode,
    hdrs: &[(&'static str, &'static str)],
    body: String,
) -> Response {
    let mut resp = (status, body).into_response();
    for (k, v) in hdrs {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(k.as_bytes()),
            header::HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(name, value);
        }
    }
    resp
}

/// MAPI/HTTP (MS-OXCMAPIHTTP) route handler. Two endpoints share this
/// handler: `/mapi/emsmdb` (mailbox RPCs) and `/mapi/nspi` (address-book
/// RPCs). When `GATEWAY_MAPI_ENABLED=false`, `AppState.mapi` is `None` and
/// the handler returns 404 so the surface is invisible unless opted in.
///
/// The `endpoint` argument identifies which physical path the request
/// landed on so that mailbox ROPs (Connect/Execute/Disconnect) sent to
/// `/mapi/nspi`, or address-book RPCs (Bind/QueryRows/ResolveNames) sent to
/// `/mapi/emsmdb`, are rejected with `InvalidRequestType` (code 5) rather
/// than being silently processed against the wrong RPC family — per
/// MS-OXCMAPIHTTP §2.2.5 the emsmdb endpoint serves the mailbox RPC set and
/// the nspi endpoint serves the NSPI RPC set.
///
/// Phase 0 wires the transport parse → orchestrator → render pipeline.
/// The orchestrator (`mapi::handler::handle`) currently implements
/// Connect/Disconnect/Execute-skeleton; deeper ROPs land in Phase 1.
async fn mapi_http_path(
    endpoint: &'static str,
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let start = std::time::Instant::now();
    let mapi_state = match state.mapi.as_ref() {
        Some(s) => s.clone(),
        None => {
            // Endpoint not enabled — return 404 so the route is invisible
            // to clients that did not receive a MAPI <Protocol> block from
            // Autodiscover.
            return StatusCode::NOT_FOUND.into_response();
        }
    };

    let enabled = state.cfg.mapi_enabled;
    // Decode both the Basic-auth username and password once so the address-book
    // (NSPI) dispatcher can authenticate `/mapi/nspi` requests against the
    // same `AuthVerifier` the mailbox path uses, and so it can synthesise the
    // caller's own mailbox entry in a directory-less minimal-GAL stub. The
    // mailbox path only consumes the password; the username is read off the
    // same shared decoder (`decode_basic_auth`) so the credential shape stays
    // identical across every endpoint.
    let (basic_username, basic_password) = decode_basic_auth(&headers)
        .map(|(u, p)| (Some(u), Some(p)))
        .unwrap_or((None, None));

    // [MS-OXCMAPIHTTP] §2.2.2: the server departs from "200 OK" ONLY for
    // authentication failures (401 + challenge), redirects, or exceptional
    // conditions. A 200 carrying a ROP-level logon error is treated by
    // Outlook as a permanent protocol error and the credential prompt never
    // appears, so Classic Outlook for Windows cannot authenticate (AUDIT.md §5).
    // Probe once here, before any ROP work:
    //   absent/unparseable creds  → 401 + WWW-Authenticate
    //   authoritative rejection   → 401 + WWW-Authenticate
    //   backend unavailable       → 503 + Retry-After (never 401: that would
    //                               make Outlook discard the password)
    let (basic_username, basic_password) = match (basic_username, basic_password) {
        (Some(user), Some(pass)) if !user.trim().is_empty() => {
            let canonical =
                exchange_gateway::util::canonicalize_username(&user, &state.cfg.mail_domain);
            match state.auth_verifier.verify_outcome(&canonical, &pass).await {
                exchange_gateway::auth::AuthOutcome::Verified => (Some(canonical), Some(pass)),
                exchange_gateway::auth::AuthOutcome::InvalidCredentials => {
                    return mapi_auth_challenge();
                }
                exchange_gateway::auth::AuthOutcome::BackendUnavailable => {
                    return mapi_backend_unavailable();
                }
            }
        }
        _ => return mapi_auth_challenge(),
    };
    let mut req = match exchange_gateway::mapi::transport::parse_request_with_limit(
        &headers,
        body,
        enabled,
        state.cfg.max_mapi_body_bytes(),
    ) {
        Ok(r) => r,
        Err(hdr_err) => {
            let code = hdr_err.to_response_code();
            let request_id = headers
                .get("x-requestid")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let resp = exchange_gateway::mapi::transport::MapiResponse::error(code, request_id);
            let (status, hdrs_out, ct, body_out) = resp.render();
            info!(
                target: "http",
                path = "/mapi/...",
                response_code = code.as_u8(),
                elapsed_ms = start.elapsed().as_millis(),
                "MAPI/HTTP transport header-reject"
            );
            return render_mapi(status, hdrs_out, ct, body_out);
        }
    };
    req.password = basic_password;
    req.username = basic_username;

    // Reject RPC-family/endpoint mismatches (MS-OXCMAPIHTTP §2.2.5):
    // mailbox RPCs (Connect/Execute/Disconnect/NotificationPoll +
    // already-recognised address-book verbs) must hit `/mapi/emsmdb`, and
    // NSPI RPCs must hit `/mapi/nspi`. Outlook never sends mailbox RPCs to
    // `/mapi/nspi` but a misconfigured proxy or attacker might; guard here
    // with the transport-layer `InvalidRequestType` (code 5).
    if let Err(resp) = check_endpoint_rpc_family(endpoint, &req) {
        let response_code = resp.code.as_u8();
        let (status, hdrs_out, ct, body_out) = resp.render();
        info!(
            target: "http",
            path = endpoint,
            response_code,
            elapsed_ms = start.elapsed().as_millis(),
            "MAPI/HTTP RPC-family mismatch"
        );
        return render_mapi(status, hdrs_out, ct, body_out);
    }

    // AUDIT.md §6 / [MS-OXCMAPIHTTP] §3.2.5.2/§3.2.5.5: NotificationWait must
    // answer with a CHUNKED stream — an immediate `PROCESSING` meta-tag,
    // `PENDING` keep-alives every X-PendingPeriod, then `DONE` with the body —
    // so the poll can outlive Cloudflare's ~100 s edge timeout (HTTP 524).
    if matches!(
        req.kind,
        exchange_gateway::mapi::transport::RpcKind::Mailbox(
            exchange_gateway::mapi::transport::MapiRequestType::NotificationWait
        )
    ) {
        return mapi_notification_wait_chunked(req, mapi_state);
    }

    let resp = exchange_gateway::mapi::handler::handle(req, &mapi_state).await;
    let response_code = resp.code.as_u8();
    let (status, hdrs_out, ct, body_out) = resp.render();
    info!(
        target: "http",
        path = "/mapi/...",
        response_code = response_code,
        elapsed_ms = start.elapsed().as_millis(),
        "MAPI/HTTP request completed"
    );
    render_mapi(status, hdrs_out, ct, body_out)
}

/// 401 + Basic challenge for the MAPI/HTTP surface ([MS-OXCMAPIHTTP] §2.2.2).
/// An empty body is deliberate: Outlook only prompts for credentials when the
/// origin answers 401 with `WWW-Authenticate`.
fn mapi_auth_challenge() -> Response {
    let mut resp = StatusCode::UNAUTHORIZED.into_response();
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"exchange-gateway\""),
    );
    resp
}

/// 503 + `Retry-After` for a backend outage on the MAPI/HTTP surface.
/// The tri-state auth probe keeps an outage from being answered as a 401, so a
/// transient Stalwart failure never makes Outlook discard the password
/// (AUDIT.md §5/§17).
fn mapi_backend_unavailable() -> Response {
    let mut resp = (StatusCode::SERVICE_UNAVAILABLE, "").into_response();
    if let Ok(v) =
        HeaderValue::from_str(&exchange_gateway::eas::AUTH_BACKEND_RETRY_AFTER_SECS.to_string())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// Serve a MAPI/HTTP `NotificationWait` as the spec's CHUNKED response
/// ([MS-OXCMAPIHTTP] §3.2.5.2/§3.2.5.5): `PROCESSING` immediately, `PENDING`
/// every `X-PendingPeriod` while the poll is held, then `DONE` with the real
/// body. A single buffered response cannot outlive an edge proxy's idle
/// timeout (Cloudflare answers 524 after ~100 s) (AUDIT.md §6).
fn mapi_notification_wait_chunked(
    req: exchange_gateway::mapi::transport::MapiRequest,
    mapi_state: std::sync::Arc<exchange_gateway::mapi::handler::MapiState>,
) -> Response {
    use bytes::Bytes;
    let pending_ms = mapi_state.cfg.mapi_pending_period_ms.max(1000);
    let request_id = req.request_id.clone();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);

    tokio::spawn(async move {
        let _ = tx.send(Ok(Bytes::from_static(b"PROCESSING\r\n"))).await;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(pending_ms));
        // The first tick fires immediately; consume it so the first PENDING is
        // one full period after PROCESSING.
        interval.tick().await;
        let fut = exchange_gateway::mapi::handler::handle(req, &mapi_state);
        tokio::pin!(fut);
        loop {
            tokio::select! {
                resp = &mut fut => {
                    let code = resp.code.as_u8();
                    let (_status, _hdrs, _ct, body) = resp.render();
                    let mut chunk = Vec::with_capacity(body.len() + 64);
                    chunk.extend_from_slice(b"DONE\r\n");
                    chunk.extend_from_slice(format!("X-ResponseCode: {code}\r\n").as_bytes());
                    chunk.extend_from_slice(b"\r\n");
                    chunk.extend_from_slice(&body);
                    let _ = tx.send(Ok(Bytes::from(chunk))).await;
                    return;
                }
                _ = interval.tick() => {
                    if tx
                        .send(Ok(Bytes::from_static(b"PENDING\r\n")))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    });

    let body = axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/mapi-http"),
    );
    h.insert(
        header::HeaderName::from_static("x-pendingperiod"),
        HeaderValue::from_str(&pending_ms.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("15000")),
    );
    h.insert(
        header::HeaderName::from_static("x-requesttype"),
        HeaderValue::from_static("NotificationWait"),
    );
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        h.insert(header::HeaderName::from_static("x-requestid"), v);
    }
    h.insert(
        header::HeaderName::from_static("x-responsecode"),
        HeaderValue::from_static("0"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

/// Render a MAPI/HTTP response tuple (status, headers, content-type, body)
/// into an axum `Response`. The content-type is `application/mapi-http` per
/// MS-OXCMAPIHTTP §2.2.3.2.2.
fn render_mapi(
    status: StatusCode,
    hdrs: axum::http::HeaderMap,
    content_type: &'static str,
    body: Vec<u8>,
) -> Response {
    let mut resp = (status, body).into_response();
    resp.headers_mut().extend(hdrs);
    if let Ok(ct) = HeaderValue::from_str(content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    resp
}

/// Shared decoder for an `Authorization: Basic <b64>` header that returns BOTH
/// the username (verbatim, up to the first `:`) and the password. This is the
/// single source of truth for the Basic-credential decode shape (scheme
/// stripping, base64 STANDARD, UTF-8, `user:pass` split — RFC 7617) so the
/// MAPI mailbox path, the MAPI address-book (NSPI) path, and the Autodiscover
/// auth-gating path cannot drift apart in malformed-header handling. Returns
/// `None` for absent, malformed, non-Basic, invalid base64/UTF-8, or a missing
/// password separator. The password is returned as a **plain** `String`;
/// callers that need defense-in-depth MUST wrap it in
/// `secrecy::SecretString` (zeroized on drop) — the established pattern in
/// `auth.rs` / `mapi/handler.rs`.
fn decode_basic_auth(headers: &axum::http::HeaderMap) -> Option<(String, String)> {
    use base64::Engine;
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let rest = strip_auth_scheme_basic(raw)?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(rest)
        .ok()?;
    let plain = String::from_utf8(decoded).ok()?;
    let (user, pass) = plain.split_once(':')?;
    if pass.is_empty() {
        None
    } else {
        Some((user.to_string(), pass.to_string()))
    }
}

/// Strip a case-insensitive `Basic ` auth-scheme prefix from the
/// `Authorization` header value, returning the credential remainder.
fn strip_auth_scheme_basic(raw: &str) -> Option<&str> {
    let scheme_end = raw.find([' ', '\t']).filter(|&i| i > 0)?;
    let (scheme, rest) = raw.split_at(scheme_end);
    if !scheme.eq_ignore_ascii_case("Basic") {
        return None;
    }
    // Skip the single separating SP/HT; treat the rest as the credential.
    let rest = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('\t'))?;
    Some(rest)
}

/// Reject RPC-family/endpoint mismatches (MS-OXCMAPIHTTP §2.2.5): mailbox
/// ROP verbs (Connect/Execute/Disconnect/NotificationWait/PING) only belong
/// on `/mapi/emsmdb`, and address-book RPCs only belong on `/mapi/nspi`.
/// Returns `Err(MapiResponse)` with `InvalidRequestType` (code 5) when a
/// verb is sent to the wrong endpoint, so the dispatcher never processes a
/// mailbox ROP against the address-book surface or vice-versa.
fn check_endpoint_rpc_family(
    endpoint: &str,
    req: &exchange_gateway::mapi::transport::MapiRequest,
) -> Result<(), exchange_gateway::mapi::transport::MapiResponse> {
    use exchange_gateway::mapi::transport::{MapiResponse, ResponseCode, RpcKind};
    let is_emsmdb = endpoint == "/mapi/emsmdb";
    match req.kind {
        RpcKind::Mailbox(_) => {
            if is_emsmdb {
                Ok(())
            } else {
                Err(MapiResponse::error(
                    ResponseCode::InvalidRequestType,
                    req.request_id.clone(),
                ))
            }
        }
        RpcKind::AddressBook(_) => {
            if is_emsmdb {
                Err(MapiResponse::error(
                    ResponseCode::InvalidRequestType,
                    req.request_id.clone(),
                ))
            } else {
                Ok(())
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize advanced logging system with fallback to basic logging on error
    if let Err(e) = logging::init_logging() {
        eprintln!(
            "Failed to initialize logging: {}, falling back to basic stderr logging",
            e
        );
        // Fall back to simple stderr logging with RUST_LOG level
        let level = std::env::var("GATEWAY_LOG_LEVEL")
            .or_else(|_| std::env::var("RUST_LOG"))
            .unwrap_or_else(|_| "info".to_string());
        let filter = tracing_subscriber::EnvFilter::try_new(&level)
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    // Log escaped panics through the tracing pipeline before the default hook
    // prints them. Observability only — `CatchPanicLayer` answers the client
    // with a 500, but nothing here makes panicking acceptable.
    install_panic_hook();

    let config_path = std::env::var("GATEWAY_CONFIG")
        .unwrap_or_else(|_| "/etc/exchange-gateway/config.toml".to_string());

    let config = match Config::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "CRITICAL: Failed to load config from {}: {}",
                config_path, e
            );
            return Err(e);
        }
    };

    // Install the process-wide advertised Exchange server version (already
    // validated in `Config::load`). All EWS/Autodiscover version stamps render
    // from this single source of truth (`version::current()`).
    let server_version = config.server_version_info()?;
    exchange_gateway::version::init(server_version.clone());

    // Build the process-wide Prometheus collectors once, before any request
    // path can touch them. A duplicate or colliding metric name is logged and
    // skipped inside `init_metrics`, so a pre-registered metric can never abort
    // startup; only a genuinely malformed descriptor is returned here.
    exchange_gateway::metrics::init_metrics()?;

    tracing::info!(
        "Advertising Exchange server version {} ({}) — product: {}",
        server_version.version_string(),
        server_version.exchange_version(),
        exchange_gateway::version::PRODUCT_NAME,
    );

    tracing::info!(
        "Exchange Gateway starting. bind={} gateway_host={}",
        config.bind,
        config.gateway_host,
    );

    // A placeholder hostname means the operator left the compose template
    // unedited. Autodiscover would advertise a URL the clients cannot resolve,
    // so surface it as a loud, actionable warning rather than failing startup
    // (a dev run against localhost is legitimate). The full pairing check
    // (GATEWAY_HOST vs GATEWAY_MAIL_DOMAIN vs GATEWAY_MAIL_HOST) lives in
    // `validate_host_pairing` (AUDIT4 items 1-2).
    for problem in exchange_gateway::config::validate_host_pairing(&config) {
        tracing::warn!(problem = %problem, "Deployment hostname pairing check");
    }
    // Item 17: `GATEWAY_ALLOW_INSECURE_HTTP=1` is a global switch that
    // disables the HTTPS check for *all* JMAP/CalDAV/CardDAV backends. Warn
    // loudly when any base URL's host is outside the bridge-network service
    // name (`stalwart`), `localhost`, or an RFC1918 address, so a typo that
    // points the backend at a public host is visible at startup.
    if config.allow_insecure_http {
        for (field, url) in [
            ("jmap_base", config.jmap_base.as_str()),
            ("caldav_base", config.caldav_base.as_str()),
            ("carddav_base", config.carddav_base.as_str()),
        ] {
            if url.is_empty() {
                continue;
            }
            let host = url::Url::parse(url)
                .ok()
                .and_then(|u| u.host().map(|h| h.to_string()))
                .unwrap_or_default();
            let host_lower = host.trim().to_ascii_lowercase();
            let private = host_lower == "stalwart"
                || host_lower == "localhost"
                || host_lower.starts_with("10.")
                || host_lower.starts_with("192.168.")
                || host_lower
                    .split('.')
                    .next()
                    .and_then(|o| o.parse::<u8>().ok())
                    .is_some_and(|o| {
                        (172..=191).contains(&o) && host_lower.split('.').count() == 4
                    });
            if !private {
                tracing::warn!(
                    field = %field,
                    host = %host,
                    url = %url,
                    "GATEWAY_ALLOW_INSECURE_HTTP=1 with a non-bridge backend host; Basic credentials would be sent in cleartext"
                );
            }
        }
    }
    if config.allow_insecure_http {
        tracing::warn!(
            host = %config.gateway_host,
            "GATEWAY_ALLOW_INSECURE_HTTP=1 is set; plain http backends are permitted for all JMAP/CalDAV/CardDAV bases"
        );
    }

    tracing::info!(
        eas_require_policy_key = config.eas_require_policy_key,
        "EAS Provision PolicyKey enforcement {}",
        if config.eas_require_policy_key {
            "ENABLED (stale keys answered with Status 142)"
        } else {
            "disabled (permissive; advertised policy is a no-op)"
        }
    );

    let storage =
        Arc::new(Storage::new(&format!("sqlite://{}?mode=rwc", config.database_path)).await?);
    storage.init_schema().await?;

    // Seed the gateway-local GAL S/MIME certificate store from the optional
    // operator-maintained directory of DER/PEM certificates (audit item 9).
    if !config.smime_cert_store_dir.is_empty() {
        match exchange_gateway::smime::import_cert_dir(
            &storage,
            std::path::Path::new(&config.smime_cert_store_dir),
        )
        .await
        {
            Ok(n) => tracing::info!(
                dir = %config.smime_cert_store_dir,
                certificates = n,
                "S/MIME GAL certificate store seeded"
            ),
            Err(e) => {
                tracing::error!(
                    dir = %config.smime_cert_store_dir,
                    error = %e,
                    "S/MIME GAL certificate store seeding failed"
                );
                return Err(e);
            }
        }
    }

    let app_state = Arc::new(AppState::new(config.clone(), storage));

    // Startup auth/session warm path (AUDIT.md §18). Pre-fetch the JMAP session
    // for the deployed topology so the first authenticated request after a
    // container restart does not pay a cold session round-trip, and so the
    // shared HTTP connection pool is primed. This never fails startup: a cold
    // backend is reported and the lazy path still warms on first request.
    warm_backend_session(&app_state).await;

    // Deploy-time verification of the JMAP Calendars capability
    // (`urn:ietf:params:jmap:calendars`) against the configured Stalwart
    // backend (audit item 5). Controlled by
    // `GATEWAY_CALENDAR_CAPABILITY_CHECK`:
    //   - "off"     — skip the check entirely;
    //   - "warn"    — log findings, never fail startup (default);
    //   - "enforce" — fail startup unless verification is fully clean.
    verify_calendar_capability_at_startup(&app_state).await;

    // AUDIT.md §9: with no admin credentials the directory-backed surfaces
    // (GAL autocomplete, NSPI address book, OAB) degrade to the self-only
    // stub. OOF and rules are NOT affected — they use the user's own
    // credentials. Say so once, explicitly, instead of leaving the operator
    // to discover it.
    warn_degraded_directory_surfaces(&app_state);

    // Change-journal maintenance: the journal is an append-only SQLite table
    // whose seq ids are the Ping/Sync watermarks. It survives container
    // restarts (by design — restart replay keeps `seq:` watermarks valid), so
    // prune rows hourly at/below the lowest live watermark of each owner;
    // those are unreadable by any device. AUTOINCREMENT keeps ids monotonic,
    // so deleting old rows never makes a watermark ambiguous afterwards.
    {
        let storage = app_state.storage.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                interval.tick().await;
                match storage.prune_change_journals().await {
                    Ok(0) => {}
                    Ok(removed) => {
                        info!(removed, "pruned consumed change-journal rows");
                    }
                    Err(e) => {
                        warn!(error = %e, "change-journal pruning failed");
                    }
                }
            }
        });
    }

    // Idle-session sweeper (#3593666961): if MAPI/HTTP is enabled, run
    // `SessionManager::sweep_idle` at the configured/idle-TTL cadence so
    // abandoned Connect+Execute sessions (e.g. a soft-kill of the Outlook
    // client, lost laptop, etc.) actually expire rather than leaking
    // forever. Falls out of scope when `mapi` is `None` (disabled).
    if let Some(mapi_state) = app_state.mapi.as_ref() {
        let sessions = mapi_state.sessions.clone();
        let idle_secs = exchange_gateway::mapi::session::SessionManager::default_idle_secs();
        tokio::spawn(async move {
            // Run at the same cadence as the idle TTL so a sweep lands
            // roughly one TTL after a session goes quiet.
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(idle_secs));
            interval.tick().await; // first immediate tick - skip.
            loop {
                interval.tick().await;
                let removed = sessions.sweep_idle();
                if removed > 0 {
                    debug!(target: "mapi", removed, "idle sessions swept");
                }
            }
        });
    }

    let app = build_router(app_state.clone());

    let addr: SocketAddr = config.bind.parse()?;

    serve_plain(addr, app).await?;

    tracing::info!("Server shutdown complete");
    Ok(())
}

fn build_router(app_state: Arc<AppState>) -> Router {
    let max_body_bytes = app_state.cfg.max_body_bytes;
    let max_mapi_body_bytes = app_state.cfg.max_mapi_body_bytes();
    let router = Router::new()
        // §20: liveness/readiness split. `/health/live` answers whether the
        // gateway PROCESS is up (router reachable, event loop responsive);
        // `/health/ready` reports whether the gateway can actually serve
        // clients — SQLite + the configured Stalwart backend (JMAP preferred,
        // CalDAV fallback). `/health` is kept as the readiness alias so
        // existing Docker tooling keeps backend-aware semantics.
        .route("/health", get(health_check))
        .route("/health/live", get(liveness_check))
        .route("/health/ready", get(health_check))
        .route("/metrics", get(metrics_handler))
        .route("/health/smoke", get(health_smoke))
        .route(
            "/EWS/Exchange.asmx",
            post(ews::handle).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        // AUDIT.md §17: IIS tolerates a trailing slash on the EWS virtual
        // directory; other casings are normalised ahead of routing.
        .route(
            "/EWS/Exchange.asmx/",
            post(ews::handle).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        // [MS-OXWSPHOTO] §3.1.5.1.1 — the REST form of `GetUserPhoto`, the
        // target of Autodiscover's `InternalPhotosUrl`/`ExternalPhotosUrl`.
        // Other casings and a trailing slash are canonicalised by
        // `normalize_protocol_path` before routing.
        .route(
            "/EWS/Exchange.asmx/s/GetUserPhoto",
            get(ews::handle_user_photo_http),
        )
        .route(
            "/EWS/{*path}",
            post(ews::handle).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        .route(
            "/Microsoft-Server-ActiveSync",
            any(eas::handle).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        // AUDIT.md §20: IIS tolerates a trailing slash; every other casing
        // lands on `eas_path_fallback` (registered as the router fallback).
        .route(
            "/Microsoft-Server-ActiveSync/",
            any(eas::handle).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        // AUDIT.md §18: MAPI/HTTP keeps its own ceiling, capped below
        // Cloudflare's 100 MB request limit. It is applied per-route, not
        // globally, so the smaller EWS/EAS/Autodiscover cap never blocks a
        // large ROP batch before `mapi::transport::parse_request` runs.
        .route(
            "/mapi/emsmdb",
            post(|st, h, b| mapi_http_path("/mapi/emsmdb", st, h, b))
                .layer(RequestBodyLimitLayer::new(max_mapi_body_bytes)),
        )
        // AUDIT.md §17/§19: [MS-OXCMAPIHTTP] §2.2.1.1 prints the example URL
        // with a trailing slash; register both spellings so a client (or a
        // proxy) that appends `/` does not get a 404 and abandon MAPI/HTTP.
        // The endpoint label stays canonical so the RPC-family guard is
        // unaffected. The advertised form keeps no slash.
        .route(
            "/mapi/emsmdb/",
            post(|st, h, b| mapi_http_path("/mapi/emsmdb", st, h, b))
                .layer(RequestBodyLimitLayer::new(max_mapi_body_bytes)),
        )
        .route(
            "/mapi/nspi",
            post(|st, h, b| mapi_http_path("/mapi/nspi", st, h, b))
                .layer(RequestBodyLimitLayer::new(max_mapi_body_bytes)),
        )
        .route(
            "/mapi/nspi/",
            post(|st, h, b| mapi_http_path("/mapi/nspi", st, h, b))
                .layer(RequestBodyLimitLayer::new(max_mapi_body_bytes)),
        )
        .route(
            "/autodiscover/autodiscover.xml",
            any(autodiscover_xml).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        .route(
            "/Autodiscover/Autodiscover.xml",
            any(autodiscover_xml).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        .route(
            "/autodiscover/autodiscover.svc",
            post(autodiscover_soap).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        .route(
            "/Autodiscover/Autodiscover.svc",
            post(autodiscover_soap).layer(RequestBodyLimitLayer::new(max_body_bytes)),
        )
        // AUDIT.md §17: the V2 JSON endpoint is probed with GET *and* POST
        // (some AutoDetect clients POST the JSON request); both methods reach
        // the same handler, which reads Protocol/Email from the query or body.
        .route(
            "/autodiscover/autodiscover.json",
            get(autodiscover_json).post(autodiscover_json),
        )
        .route(
            "/Autodiscover/autodiscover.json",
            get(autodiscover_json).post(autodiscover_json),
        )
        .route(
            "/autodiscover/autodiscover.json/v1.0/{email}",
            get(autodiscover_json_v1).post(autodiscover_json_v1),
        )
        .route(
            "/Autodiscover/autodiscover.json/v1.0/{email}",
            get(autodiscover_json_v1).post(autodiscover_json_v1),
        )
        // Offline Address Book (MS-OXOAB / MS-OXWOAB) download endpoint.
        // Serves the OAB virtual directory advertised by Autodiscover under
        // `/OAB/{OAB_SERVER_GUID}/` — both the `oab.xml` manifest and the
        // generated OAB v3 details binary land on this single route since the
        // file name is the trailing path segment. The body limit matches the
        // cap used by MAPI/HTTP so a large GAL serialisation is never clipped
        // by the route itself.
        .route("/OAB/{guid}/{file}", get(oab_download))
        // Exchange Control Panel (ECP) settings surface — closes audit gap
        // §1.3 ("No `<EcpUrl>` real value`"). Autodiscover advertises
        // `<EcpUrl>{gateway}/ecp/</EcpUrl>` (see `autodiscover::ecp_url`) and
        // `ecp::handle_ecp` serves the backing virtual directory so the
        // Out-of-Office / OptIn / Regional deep-links Outlook constructs by
        // appending to that base resolve to a real authenticated page
        // instead of the EWS SOAP endpoint. The body limit matches the
        // other small-payload endpoints; the page is static HTML.
        .route("/ecp", get(ecp_root))
        .route("/ecp/", get(ecp_root))
        .route("/ecp/{*path}", get(ecp_path))
        // AUDIT.md §20: case-insensitive / trailing-slash-tolerant EAS path.
        .fallback(eas_path_fallback)
        .with_state(app_state.clone());

    #[cfg(test)]
    let router = router.route("/__panic_probe", get(panic_probe));

    router
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            record_http,
        ))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            validate_request,
        ))
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            check_rate_limit,
        ))
        .layer(SetSensitiveRequestHeadersLayer::new([
            header::AUTHORIZATION,
        ]))
        .layer(
            TraceLayer::new_for_http().make_span_with(RedactedRequestSpan {
                include_query: !app_state.cfg.log_redact_query,
            }),
        )
        // AUDIT.md §13: the per-command body-read budget is applied inside
        // this middleware (control vs MIME), replacing the single 60 s gate.
        .layer(middleware::from_fn_with_state(
            app_state.clone(),
            body_read_deadline,
        ))
        // AUDIT.md §25: avoid compressing tiny responses (Ping Status 1/2
        // bodies are ~100–200 bytes) so they flush immediately without the
        // Content-Length → chunked round-trip that CompressionLayer forces.
        // Only compress responses whose content length is known and >= 1024.
        .layer(CompressionLayer::new().compress_when(MinCompressionLen(1024)))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::HeaderName::from_static("x-frame-options"),
            HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("strict-origin-when-cross-origin"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; sandbox"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store, no-cache, max-age=0"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::HeaderName::from_static("strict-transport-security"),
            HeaderValue::from_static("max-age=63072000; includeSubDomains"),
        ))
        // Last-resort net, NOT a licence to panic: any escaped panic in a
        // handler or middleware becomes a 500 instead of tearing down the
        // connection. It cannot restore session/mailbox state — the no-panic
        // rules in AGENTS.md still apply to every code path.
        .layer(CatchPanicLayer::new())
}

/// Test-only handler that panics, used to prove `CatchPanicLayer` is wired
/// into the production router shape. Only compiled into the bin test harness.
#[cfg(test)]
async fn panic_probe() -> StatusCode {
    panic!("catch-panic probe: intentional handler panic")
}

/// Install the process-wide panic hook exactly once.
///
/// The hook logs the panic message and source location through `tracing`, then
/// delegates to the previously installed hook so the default stderr line (and
/// any `RUST_BACKTRACE` output) is preserved. It is observability only: the
/// `CatchPanicLayer` below converts an escaped panic into a 500, but neither
/// mechanism can restore in-memory session/mailbox state, so the no-panic rules
/// in AGENTS.md still apply to every code path.
pub(crate) fn install_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log_panic(info);
            previous(info);
        }));
    });
}

/// Log one panic record. Split from the hook closure so the logging path is
/// unit-testable (a `PanicHookInfo` cannot be constructed by hand).
pub(crate) fn log_panic(info: &std::panic::PanicHookInfo<'_>) {
    let message = panic_payload_message(info.payload());
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    tracing::error!(
        target: "exchange_gateway::panic",
        "PANIC: {} at {}",
        message,
        location
    );
}

/// Best-effort extraction of a panic payload's message. Panic payloads are
/// usually `&'static str` (a literal `panic!`) or `String` (formatted).
pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

async fn serve_plain(addr: SocketAddr, app: Router) -> anyhow::Result<()> {
    // AUDIT.md §10: a container whose netns has IPv6 disabled (Docker's
    // default bridge in many configurations sets `disable_ipv6=1`) cannot
    // bind an IPv6 address and fails with EADDRNOTAVAIL. Retry once on the
    // IPv4 wildcard with the same port so the container still starts and is
    // reachable over the published IPv4 mapping.
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if addr.is_ipv6() && e.kind() == std::io::ErrorKind::AddrNotAvailable => {
            let v4 = SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), addr.port());
            tracing::warn!(
                bind = %addr,
                fallback = %v4,
                error = %e,
                "IPv6 bind failed (EADDRNOTAVAIL); retrying on IPv4"
            );
            TcpListener::bind(v4).await?
        }
        Err(e) => return Err(e.into()),
    };
    let bound = listener.local_addr().unwrap_or(addr);
    tracing::info!("Listening on {} (HTTP)", bound);
    // AUDIT.md §17/§19/§20: normalise known protocol paths to their canonical
    // spelling before routing so a trailing slash or a different casing never
    // 404s the client.
    serve_normalized(listener, app, shutdown_signal()).await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        match signal::ctrl_c().await {
            Ok(()) => {}
            Err(err) => {
                tracing::error!("Failed to listen for Ctrl+C: {err}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::error!("Failed to install signal handler: {e}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = async { std::future::pending::<()>() };

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Shutdown signal received");
}

/// Liveness: the gateway process is up and its event loop answers requests.
/// Deliberately touches NO dependency — a wedged or unreachable backend is a
/// readiness failure, not a reason to restart the process (AUDIT.md §20).
async fn liveness_check() -> Response {
    (StatusCode::OK, "alive").into_response()
}

/// AUDIT.md §25 — unauthenticated build identity endpoint. Reports the crate
/// version and the git commit the binary was built from (never a manual
/// literal), and is explicitly `no-store`.
async fn health_smoke() -> Response {
    let body = format!(
        r#"{{"status":"ok","version":"{}","git":"{}","protocol":"16.1"}}"#,
        env!("CARGO_PKG_VERSION"),
        env!("GATEWAY_GIT_SHA")
    );
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// Directory surfaces degraded when no admin credentials are configured
/// (AUDIT.md §9). Empty when the directory is fully wired.
fn degraded_directory_surfaces(cfg: &Config) -> &'static [&'static str] {
    if cfg.admin_username.is_empty() || cfg.admin_password.is_empty() {
        &["gal", "nspi", "oab"]
    } else {
        &[]
    }
}

fn warn_degraded_directory_surfaces(state: &Arc<AppState>) {
    let surfaces = degraded_directory_surfaces(&state.cfg);
    if surfaces.is_empty() {
        return;
    }
    warn!(
        target: "startup",
        surfaces = ?surfaces,
        "GATEWAY_ADMIN_USERNAME/GATEWAY_ADMIN_PASSWORD are empty: GAL autocomplete, the NSPI \
         address book and OAB downloads degrade to the self-only stub. OOF and inbox rules are \
         unaffected (they use the user's own credentials). Create a Stalwart admin account \
         (Settings → Account → role `admin`) to enable them."
    );
}

/// Build the readiness success response. The body stays the plain `OK` that
/// load balancers and the container HEALTHCHECK already rely on; degraded
/// surfaces travel as a header so an operator can see them without a restart
/// (AUDIT.md §9).
fn readiness_ok(state: &Arc<AppState>) -> Response {
    let mut resp = (StatusCode::OK, "OK").into_response();
    let surfaces = degraded_directory_surfaces(&state.cfg);
    if !surfaces.is_empty() {
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-degraded-surfaces"),
            HeaderValue::from_str(&surfaces.join(","))
                .unwrap_or_else(|_| HeaderValue::from_static("directory")),
        );
    }
    resp
}

async fn health_check(State(state): State<Arc<AppState>>) -> Response {
    let start = std::time::Instant::now();

    debug!(
        target: "health",
        jmap_configured = !state.cfg.jmap_base.is_empty(),
        caldav_configured = !state.cfg.caldav_base.is_empty(),
        "Health check started"
    );

    // First check database connectivity
    if let Err(e) = state.storage.get_latest_change_seq().await {
        let elapsed_ms = start.elapsed().as_millis();
        warn!(
            target: "health",
            status = "unhealthy",
            check = "database",
            elapsed_ms = elapsed_ms,
            error = %e,
            "Health check failed - database unavailable"
        );
        return (StatusCode::SERVICE_UNAVAILABLE, "Database unavailable").into_response();
    }

    // SMTP is a submission dependency (AUDIT.md §9/§2). Never fatal in a JMAP
    // deployment (submission is JMAP-first and SMTP only a fallback); REQUIRED
    // when SMTP is the only submission path.
    if let Err(e) = smtp_readiness_gate(&state).await {
        let elapsed_ms = start.elapsed().as_millis();
        warn!(
            target: "health",
            status = "unhealthy",
            check = "smtp",
            elapsed_ms = elapsed_ms,
            error = %e,
            "Health check failed - SMTP backend unavailable"
        );
        return (StatusCode::SERVICE_UNAVAILABLE, "SMTP backend unavailable").into_response();
    }

    // Readiness mirrors the arbiter choice of AuthVerifier::verify_backend
    // (AUDIT.md §17): when JMAP is configured it is the sole arbiter and a
    // JMAP probe failure makes every front door answer 503 — CalDAV is NOT a
    // fallback for a JMAP outage, so readiness must not hide behind a
    // "degraded" CalDAV success either. CalDAV is the sole arbiter only in a
    // CalDAV-only deployment. With no backend configured authentication can
    // never succeed, so the gateway is not ready.
    let jmap_configured = !state.cfg.jmap_base.is_empty();
    let caldav_configured = !state.cfg.caldav_base.is_empty();

    if jmap_configured {
        match verify_jmap_health(&state).await {
            Ok(_) => {
                let elapsed_ms = start.elapsed().as_millis();
                info!(
                    target: "health",
                    status = "healthy",
                    check = "jmap",
                    elapsed_ms = elapsed_ms,
                    "Health check passed (JMAP)"
                );
                readiness_ok(&state)
            }
            Err(e) => {
                let elapsed_ms = start.elapsed().as_millis();
                let body = if caldav_configured {
                    "JMAP backend unavailable (CalDAV is not an auth fallback)"
                } else {
                    "JMAP backend unavailable"
                };
                warn!(
                    target: "health",
                    status = "unhealthy",
                    check = "jmap",
                    elapsed_ms = elapsed_ms,
                    error = %e,
                    "Health check failed - JMAP backend unavailable"
                );
                (StatusCode::SERVICE_UNAVAILABLE, body).into_response()
            }
        }
    } else if caldav_configured {
        match verify_caldav_health(&state).await {
            Ok(_) => {
                let elapsed_ms = start.elapsed().as_millis();
                info!(
                    target: "health",
                    status = "healthy",
                    check = "caldav",
                    elapsed_ms = elapsed_ms,
                    "Health check passed (CalDAV)"
                );
                readiness_ok(&state)
            }
            Err(e) => {
                let elapsed_ms = start.elapsed().as_millis();
                warn!(
                    target: "health",
                    status = "unhealthy",
                    check = "caldav",
                    elapsed_ms = elapsed_ms,
                    error = %e,
                    "Health check failed - CalDAV backend unavailable"
                );
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "CalDAV backend unavailable",
                )
                    .into_response()
            }
        }
    } else {
        let elapsed_ms = start.elapsed().as_millis();
        warn!(
            target: "health",
            status = "unhealthy",
            elapsed_ms = elapsed_ms,
            "Health check failed - no authentication backend configured"
        );
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "No authentication backend configured",
        )
            .into_response()
    }
}

/// Prometheus metrics endpoint.
async fn metrics_handler() -> impl IntoResponse {
    let encoder = TextEncoder::new();
    let metric_families = REGISTRY.gather();
    let mut buffer = Vec::new();
    if encoder.encode(&metric_families, &mut buffer).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to encode metrics",
        )
            .into_response();
    }
    let metrics_text =
        String::from_utf8(buffer).unwrap_or_else(|_| "Failed to decode metrics".to_string());
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        metrics_text,
    )
        .into_response()
}

/// `maxSizeUpload` from the JMAP core capability (RFC 8620 §2). The session
/// may legitimately omit it; `None` means "no declared limit".
fn jmap_core_upload_limit(
    capabilities: &std::collections::HashMap<String, serde_json::Value>,
) -> Option<u64> {
    capabilities
        .get("urn:ietf:params:jmap:core")?
        .get("maxSizeUpload")?
        .as_u64()
}

/// Startup warm path for the authentication/session stack (AUDIT.md §18).
///
/// On a cold start the shared JMAP client's session cache is empty, so the
/// first authenticated request (a GAL lookup, an OOF call, or the first EAS/EWS
/// request from either client) would otherwise pay a session round-trip. This
/// pre-fetches and caches the administrator session and best-effort warms the
/// connection pool, so the cold-cache burst that fronts EAS/EWS is not the
/// first thing to touch Stalwart.
///
/// Startup is never failed by a cold backend: a failure is logged and the lazy
/// warm path on the first request repopulates once Stalwart is reachable.
async fn warm_backend_session(state: &Arc<AppState>) {
    let Some(jmap) = state.jmap_client.as_ref() else {
        return;
    };
    if state.cfg.admin_username.is_empty() || state.cfg.admin_password.is_empty() {
        debug!(
            target: "startup",
            "No admin credentials configured; skipping JMAP session warm path"
        );
        return;
    }
    let password = secrecy::SecretString::from(state.cfg.admin_password.clone());
    match jmap
        .warm_session(&state.cfg.admin_username, &password)
        .await
    {
        Ok(session) => {
            info!(
                target: "startup",
                api_url = %session.api_url,
                "Warmed JMAP session cache against Stalwart backend"
            );
            if let Some(upload_limit) = jmap_core_upload_limit(&session.capabilities) {
                info!(
                    target: "startup",
                    backend_max_size_upload = upload_limit,
                    max_attachment_bytes = state.cfg.max_attachment_bytes,
                    derived_body_ceiling = state.cfg.max_body_bytes,
                    "Effective attachment/body ceilings (AUDIT.MD §18)"
                );
                if upload_limit < state.cfg.max_attachment_bytes as u64 {
                    warn!(
                        target: "startup",
                        backend_max_size_upload = upload_limit,
                        max_attachment_bytes = state.cfg.max_attachment_bytes,
                        "GATEWAY_MAX_ATTACHMENT_BYTES exceeds Stalwart's maxSizeUpload; \
                         oversize uploads will be rejected by the backend. Lower the knob \
                         or raise Stalwart's maxSizeUpload."
                    );
                }
            }
        }
        Err(e) => warn!(
            target: "startup",
            error = %e,
            "JMAP session warm path failed; the first authenticated request will warm lazily"
        ),
    }
}

/// Deploy-time JMAP Calendars capability verification (audit item 5).
///
/// Probes the configured Stalwart backend with the administrator credentials
/// and reports whether `urn:ietf:params:jmap:calendars` is fully usable
/// (session capability + `Calendar/get` + `CalendarEvent/query` + write
/// round-trip probes in an isolated probe calendar). In "enforce" mode an
/// unhealthy report aborts startup. In "warn" mode a report proving the
/// backend discards `iCalendar` payloads additionally disables the JMAP
/// calendar write path for the process lifetime so create/update traffic
/// falls back to CalDAV instead of silently losing data.
async fn verify_calendar_capability_at_startup(state: &Arc<AppState>) {
    use exchange_gateway::jmap::JmapClient;

    let mode = std::env::var("GATEWAY_CALENDAR_CAPABILITY_CHECK")
        .unwrap_or_else(|_| "warn".to_string())
        .to_ascii_lowercase();
    if mode == "off" {
        info!(target: "startup", "JMAP calendar capability check disabled (GATEWAY_CALENDAR_CAPABILITY_CHECK=off)");
        return;
    }
    let enforce = mode == "enforce";
    if mode != "warn" && !enforce {
        warn!(
            target: "startup",
            mode = %mode,
            "Unknown GATEWAY_CALENDAR_CAPABILITY_CHECK value; expected off|warn|enforce — treating as warn"
        );
    }

    if state.cfg.force_caldav_calendar {
        info!(
            target: "startup",
            "GATEWAY_FORCE_CALDAV_CALENDAR is set — JMAP is not used for calendars; skipping capability check"
        );
        return;
    }

    if state.cfg.jmap_base.is_empty() {
        let msg = "jmap_base is not configured; cannot verify JMAP calendars capability";
        if enforce {
            tracing::error!(target: "startup", "{}", msg);
            std::process::exit(1);
        }
        warn!(target: "startup", "{}", msg);
        return;
    }
    if state.cfg.admin_username.is_empty() || state.cfg.admin_password.is_empty() {
        let msg = "GATEWAY_ADMIN_USERNAME/GATEWAY_ADMIN_PASSWORD not set; skipping the deploy-time JMAP calendars capability check. \
                   JMAP calendar WRITES remain protected at runtime: every create/update reads its own result back and, if the \
                   backend stored an empty event, the write fails closed, JMAP calendar writes are disabled for the process, and \
                   the request falls back to CalDAV. Set the admin credentials to run the full check at startup.";
        if enforce {
            tracing::error!(target: "startup", "{}", msg);
            std::process::exit(1);
        }
        warn!(target: "startup", "{}", msg);
        return;
    }

    let jmap = match JmapClient::new(&state.cfg.jmap_base) {
        Ok(j) => j,
        Err(e) => {
            let msg = format!("failed to construct JMAP client: {}", e);
            if enforce {
                tracing::error!(target: "startup", "{}", msg);
                std::process::exit(1);
            }
            warn!(target: "startup", "{}", msg);
            return;
        }
    };
    let password = secrecy::SecretString::from(state.cfg.admin_password.clone());

    match jmap
        .verify_calendar_capability_deploy(&state.cfg.admin_username, &password)
        .await
    {
        Ok(report) => {
            if report.is_healthy() {
                if report.warnings.is_empty() {
                    info!(
                        target: "startup",
                        account_id = ?report.account_id,
                        may_create_calendar = ?report.may_create_calendar,
                        max_participants_per_event = ?report.max_participants_per_event,
                        max_calendars_per_event = ?report.max_calendars_per_event,
                        min_date_time = ?report.min_date_time,
                        max_date_time = ?report.max_date_time,
                        max_expanded_query_duration = ?report.max_expanded_query_duration,
                        "JMAP calendars capability verified against Stalwart backend"
                    );
                } else {
                    // The functional probes passed; the backend simply does
                    // not advertise every §1.5.1 metadata field (Stalwart
                    // v1.1.0 advertises `{}`). This is not a failure.
                    info!(
                        target: "startup",
                        account_id = ?report.account_id,
                        warnings = ?report.warnings,
                        "JMAP calendars capability verified against Stalwart backend \
                         (capability metadata gaps are informational only)"
                    );
                }
            } else {
                let msg = format!(
                    "JMAP calendars capability check found issues: capability_present={} calendar_get_ok={} calendar_event_query_ok={} structured_recurrence_ok={} ics_round_trip_ok={} issues={:?}",
                    report.capability_present,
                    report.calendar_get_ok,
                    report.calendar_event_query_ok,
                    report.structured_recurrence_ok,
                    report.ics_round_trip_ok,
                    report.issues,
                );
                if enforce {
                    tracing::error!(target: "startup", "{}", msg);
                    std::process::exit(1);
                }
                warn!(target: "startup", "{}", msg);
                // warn-mode must not leave the gateway exposed to a backend
                // that provably discards `iCalendar` payloads: without this
                // gate every JMAP event create/update would keep going
                // through `set_calendar_event` and silently lose data.
                if !report.ics_round_trip_ok {
                    state.disable_jmap_calendar_writes();
                    warn!(
                        target: "startup",
                        "JMAP calendar writes disabled for this process lifetime: the backend \
                         did not round-trip an iCalendar payload, so event create/update falls \
                         back to CalDAV. Set GATEWAY_CALENDAR_CAPABILITY_CHECK=enforce to abort \
                         startup on this condition instead."
                    );
                }
            }
        }
        Err(e) => {
            let msg = format!("JMAP calendars capability check failed: {}", e);
            if enforce {
                tracing::error!(target: "startup", "{}", msg);
                std::process::exit(1);
            }
            warn!(target: "startup", "{}", msg);
        }
    }
}

/// SMTP readiness probe (AUDIT.md §9).
///
/// A TCP connect is enough: the gateway only needs to know the submission
/// endpoint accepts connections, not that a particular credential works.
/// Advisory (logged, `Ok`) when JMAP submission is configured; required
/// (`Err`) when SMTP is the only submission path, because then the gateway
/// cannot send mail without it.
async fn smtp_readiness_gate(state: &Arc<AppState>) -> Result<()> {
    if !state.cfg.email_enabled || state.cfg.smtp_host.trim().is_empty() {
        return Ok(());
    }
    let target = format!("{}:{}", state.cfg.smtp_host, state.cfg.smtp_port);
    let probe = tokio::time::timeout(
        std::time::Duration::from_millis(750),
        tokio::net::TcpStream::connect(&target),
    )
    .await;
    if matches!(probe, Ok(Ok(_))) {
        return Ok(());
    }
    if state.cfg.jmap_base.is_empty() {
        return Err(anyhow::anyhow!("SMTP endpoint {target} unreachable"));
    }
    warn!(
        target: "health",
        status = "degraded",
        check = "smtp",
        endpoint = %target,
        "SMTP probe failed; JMAP submission is the primary path so readiness is unaffected"
    );
    Ok(())
}

async fn verify_jmap_health(state: &Arc<AppState>) -> Result<()> {
    // Reuse the auth verifier's shared client (one HTTP pool) instead of
    // building a throwaway client per probe (AUDIT.md §18/§20).
    if let Some(jmap) = state.auth_verifier.shared_jmap_client() {
        return jmap.health_check().await;
    }
    use exchange_gateway::jmap::JmapClient;
    let jmap = JmapClient::new(&state.cfg.jmap_base)?;
    jmap.health_check().await
}

async fn verify_caldav_health(state: &Arc<AppState>) -> Result<()> {
    let caldav = state
        .caldav()
        .map_err(|e| anyhow::anyhow!("CalDAV client unavailable: {e}"))?;
    // Use a lightweight OPTIONS request to the CalDAV base URL with dummy
    // Basic auth. This avoids two Stalwart log-noise problems:
    //   (1) "Missing Authorization header" — caused by unauthenticated requests
    //   (2) "invalid credentials" — caused by hitting user-specific paths like
    //       /dav/cal/{username}/ with non-existent users
    // By sending OPTIONS (not PROPFIND) to the base /dav/ path (not a user
    // path) with dummy auth, Stalwart processes it as an authenticated request
    // even though the credentials are invalid, avoiding the "Missing Authorization
    // header" log entry entirely. The base path also avoids user-lookup noise.
    let base_url = state.cfg.caldav_base.trim_end_matches('/').to_string();

    let resp = caldav
        .client()
        .request(reqwest::Method::OPTIONS, &base_url)
        .basic_auth("gateway-health", Some("ping"))
        .send()
        .await?;

    let status = resp.status();
    // Accept any 2xx or 401/403/404/405 as "server is reachable"
    // 401 = server is up, credentials rejected (expected)
    // 405 = OPTIONS not allowed but server is reachable
    // 403/404 = server is up, path not found/forbidden
    if status.is_success()
        || status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN
        || status == StatusCode::NOT_FOUND
        || status == StatusCode::METHOD_NOT_ALLOWED
    {
        Ok(())
    } else {
        // A 5xx (or any other unexpected status) means the server is
        // unhealthy. We do NOT fall back to a GET request because:
        // (1) The same server returning 5xx on OPTIONS will almost
        //     certainly return 5xx on GET too, doubling latency for
        //     the same failure outcome.
        // (2) If GET somehow returned 2xx after OPTIONS returned 5xx,
        //     that would mask a genuinely unhealthy CalDAV server.
        // Fail fast with a clear message instead.
        warn!(
            target: "health",
            status = status.as_u16(),
            "CalDAV server returned unexpected status on OPTIONS"
        );
        Err(anyhow::anyhow!(
            "CalDAV server returned unexpected status: {}",
            status
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}

// ========================================================================
// Recorded-client contract tests (recommendation 2)
// These replace the shallow string-containment fixtures in
// tests/protocol_fixtures.rs. They drive the real production handlers
// through `build_router` against wiremock backends emulating Stalwart.
// ========================================================================

#[cfg(test)]
mod recorded_client_contract;
