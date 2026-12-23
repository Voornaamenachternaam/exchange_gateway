use std::sync::Arc;
use std::time::Duration;

use exchange_gateway::Config;
use exchange_gateway::models::AppState;
use exchange_gateway::notifications::NotificationEvent;
use exchange_gateway::storage::{Storage, TaskFields};
use exchange_gateway::wbxml::Wbxml;
use reqwest::{StatusCode, header};
use roxmltree::Document;
use secrecy::SecretString;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::build_router;

const OWNER: &str = "u@example.com";
const PASSWORD: &str = "wire-test-password";

struct WireGateway {
    base: String,
    device_id: String,
    client: reqwest::Client,
    backend: MockServer,
    state: Arc<AppState>,
    server_task: tokio::task::JoinHandle<()>,
}

impl Drop for WireGateway {
    fn drop(&mut self) {
        self.server_task.abort();
    }
}

impl WireGateway {
    async fn spawn() -> Self {
        Self::spawn_with(false).await
    }

    /// Like [`spawn`] but with the MAPI/HTTP surface enabled so the routing
    /// matrix can assert the `/mapi/...` paths reach the handler.
    async fn spawn_mapi() -> Self {
        Self::spawn_with(true).await
    }

    async fn spawn_with(mapi_enabled: bool) -> Self {
        let backend = MockServer::start().await;
        let backend_base = backend.uri();
        Mock::given(method("GET"))
            .and(path("/session"))
            .respond_with(ResponseTemplate::new(200).set_body_json(session_json(&backend_base)))
            .mount(&backend)
            .await;

        let storage = Arc::new(Storage::new("sqlite::memory:").await.unwrap());
        storage.init_schema().await.unwrap();
        let state = Arc::new(AppState::new(
            Config {
                jmap_base: backend_base,
                caldav_base: String::new(),
                email_enabled: true,
                mail_domain: "example.com".to_string(),
                mail_host: "mail.example.com".to_string(),
                gateway_host: "gateway.example.com".to_string(),
                hmac_secret: SecretString::from("a".repeat(32)),
                max_ping_heartbeat_secs: Some(5),
                mapi_enabled,
                ..Config::default()
            },
            storage,
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        let server_task = tokio::spawn(async move {
            super::serve_normalized(listener, router, std::future::pending())
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            base: format!("http://{address}"),
            device_id: format!("wire-{}", uuid::Uuid::new_v4().simple()),
            client,
            backend,
            state,
            server_task,
        }
    }

    async fn eas(&self, command: &str, xml: &str) -> EasWireResponse {
        post_eas(&self.client, &self.base, &self.device_id, command, xml).await
    }

    async fn assert_backend_used(&self) {
        let requests = self
            .backend
            .received_requests()
            .await
            .expect("wiremock request journal");
        assert!(
            requests
                .iter()
                .any(|request| request.url.path() == "/session"),
            "the real HTTP requests must authenticate through the backend"
        );
    }
}

struct EasWireResponse {
    status: StatusCode,
    content_type: String,
    nosniff: bool,
    xml: String,
}

fn session_json(base: &str) -> Value {
    json!({
        "apiUrl": base,
        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
        "uploadUrl": format!("{base}/upload/{{accountId}}"),
        "eventSourceUrl": format!("{base}/eventsource"),
        "state": "wire-tests",
        "username": OWNER,
        "accounts": {
            "a": {
                "name": OWNER,
                "isPersonal": true,
                "isReadOnly": false,
                "accountCapabilities": {}
            }
        },
        "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
        "capabilities": {}
    })
}

/// Post RAW XML (not WBXML) — the form a client uses when it does not encode,
/// which is where the entry-point namespace validation runs on the document as
/// written.
async fn post_eas_xml(
    client: &reqwest::Client,
    base: &str,
    device_id: &str,
    command: &str,
    xml: &str,
) -> EasWireResponse {
    let response = client
        .post(format!(
            "{base}/Microsoft-Server-ActiveSync?Cmd={command}&User={OWNER}&DeviceId={device_id}&DeviceType=Outlook"
        ))
        .basic_auth(OWNER, Some(PASSWORD))
        .header(header::CONTENT_TYPE, "text/xml")
        .header("MS-ASProtocolVersion", "16.1")
        .body(xml.to_string())
        .send()
        .await
        .expect("gateway HTTP request must complete");
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let nosniff = response
        .headers()
        .get("x-content-type-options")
        .and_then(|value| value.to_str().ok())
        == Some("nosniff");
    let body = response.text().await.unwrap_or_default();
    EasWireResponse {
        status,
        content_type,
        nosniff,
        xml: body,
    }
}

async fn post_eas(
    client: &reqwest::Client,
    base: &str,
    device_id: &str,
    command: &str,
    xml: &str,
) -> EasWireResponse {
    let codec = Wbxml::new();
    let body = codec.encode(xml).expect("request fixture must encode");
    let response = client
        .post(format!(
            "{base}/Microsoft-Server-ActiveSync?Cmd={command}&User={OWNER}&DeviceId={device_id}&DeviceType=Outlook"
        ))
        .basic_auth(OWNER, Some(PASSWORD))
        .header(header::CONTENT_TYPE, "application/vnd.ms-sync.wbxml")
        .header("MS-ASProtocolVersion", "16.1")
        .body(body)
        .send()
        .await
        .expect("gateway HTTP request must complete");
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let nosniff = response
        .headers()
        .get("x-content-type-options")
        .and_then(|value| value.to_str().ok())
        == Some("nosniff");
    let bytes = response.bytes().await.unwrap();
    let xml = if bytes.is_empty() {
        String::new()
    } else {
        decode_wbxml_response(&codec, &bytes)
    };
    EasWireResponse {
        status,
        content_type,
        nosniff,
        xml,
    }
}

/// A WBXML body must be BINARY. `Wbxml::decode` also passes raw UTF-8 straight
/// through, so a response served as raw XML under the WBXML Content-Type would
/// satisfy every decoded-XML assertion (and pass the WBXML header check). The
/// version byte ([MS-ASWBXML] §2.1.1: `0x03` = 1.3) is asserted before decoding.
fn decode_wbxml_response(codec: &Wbxml, bytes: &[u8]) -> String {
    assert_eq!(
        bytes.first().copied(),
        Some(0x03),
        "a WBXML response must start with the version-1.3 byte, got {:02x?}",
        &bytes[..bytes.len().min(8)]
    );
    codec
        .decode(bytes)
        .expect("WBXML response must decode at the HTTP boundary")
}

fn tag_text(xml: &str, name: &str) -> Option<String> {
    Document::parse(xml).ok()?.descendants().find_map(|node| {
        (node.is_element() && node.tag_name().name() == name)
            .then(|| node.text().unwrap_or_default().to_string())
    })
}

fn tasks_sync(sync_key: &str) -> String {
    format!(
        "<Sync xmlns=\"AirSync:\"><Collections><Collection><Class>Tasks</Class><SyncKey>{sync_key}</SyncKey><CollectionId>7</CollectionId><GetChanges>1</GetChanges><WindowSize>25</WindowSize></Collection></Collections></Sync>"
    )
}

fn ping_request() -> &'static str {
    "<Ping xmlns=\"Ping:\"><HeartbeatInterval>60</HeartbeatInterval><Folders><Folder><Id>7</Id><Class>Tasks</Class></Folder></Folders></Ping>"
}

fn mixed_ping_request() -> &'static str {
    "<Ping xmlns=\"Ping:\"><HeartbeatInterval>60</HeartbeatInterval><Folders><Folder><Id>7</Id><Class>Tasks</Class></Folder><Folder><Id>2</Id><Class>Email</Class></Folder></Folders></Ping>"
}

#[tokio::test]
async fn eas_wbxml_sync_runs_prime_delta_invalid_key_and_clean_reprime_over_http() {
    let gateway = WireGateway::spawn().await;

    let prime = gateway.eas("Sync", &tasks_sync("0")).await;
    assert_eq!(prime.status, StatusCode::OK);
    assert_eq!(prime.content_type, "application/vnd.ms-sync.wbxml");
    assert!(prime.nosniff, "router middleware must add nosniff");
    assert_eq!(tag_text(&prime.xml, "Status").as_deref(), Some("1"));
    assert_eq!(tag_text(&prime.xml, "CollectionId").as_deref(), Some("7"));
    let prime_key = tag_text(&prime.xml, "SyncKey").expect("prime key");
    assert_ne!(prime_key, "0");

    let delta = gateway.eas("Sync", &tasks_sync(&prime_key)).await;
    assert_eq!(delta.status, StatusCode::OK);
    assert_eq!(tag_text(&delta.xml, "Status").as_deref(), Some("1"));
    let delta_key = tag_text(&delta.xml, "SyncKey").expect("delta key");
    assert_ne!(delta_key, prime_key, "successful deltas rotate the key");
    // A rotated key the client could not resume from (empty, or the literal
    // "0" that means "prime from scratch") is a failed delta, not a success.
    assert!(
        !delta_key.is_empty() && delta_key != "0",
        "the rotated delta key must be usable, got {delta_key:?}"
    );

    let rejected = gateway.eas("Sync", &tasks_sync("never-issued")).await;
    assert_eq!(rejected.status, StatusCode::OK);
    assert_eq!(tag_text(&rejected.xml, "Status").as_deref(), Some("3"));
    assert_eq!(tag_text(&rejected.xml, "SyncKey").as_deref(), Some("0"));

    let reprime = gateway.eas("Sync", &tasks_sync("0")).await;
    assert_eq!(reprime.status, StatusCode::OK);
    assert_eq!(tag_text(&reprime.xml, "Status").as_deref(), Some("1"));
    // A re-prime must hand back a USABLE key: an absent or empty SyncKey leaves
    // the client unable to resume, which the old `assert_ne!(.., Some("0"))`
    // accepted because `None != Some("0")`.
    let reprime_key = tag_text(&reprime.xml, "SyncKey");
    assert!(
        matches!(reprime_key.as_deref(), Some(key) if !key.is_empty() && key != "0"),
        "re-prime must return a usable SyncKey, got {reprime_key:?}"
    );
    gateway.assert_backend_used().await;
}

#[tokio::test]
async fn eas_ping_times_out_cleanly_and_wakes_for_a_real_journaled_change() {
    let gateway = WireGateway::spawn().await;
    let prime = gateway.eas("Sync", &tasks_sync("0")).await;
    assert_eq!(tag_text(&prime.xml, "Status").as_deref(), Some("1"));

    let quiet = gateway.eas("Ping", ping_request()).await;
    assert_eq!(quiet.status, StatusCode::OK);
    assert_eq!(quiet.content_type, "application/vnd.ms-sync.wbxml");
    assert_eq!(tag_text(&quiet.xml, "Status").as_deref(), Some("1"));

    let client = gateway.client.clone();
    let base = gateway.base.clone();
    let device_id = gateway.device_id.clone();
    // Measure from BEFORE the Ping is sent: the server's heartbeat clock starts
    // no earlier than the send, so a Status 2 observed well inside that window
    // cannot have come from the heartbeat expiring.
    let started = std::time::Instant::now();
    let waiting = tokio::spawn(async move {
        post_eas(&client, &base, &device_id, "Ping", mixed_ping_request()).await
    });
    // Wait for the OBSERVABLE subscription signal: the Ping registers a raw
    // receiver on the notification feed before it starts waiting, so a nonzero
    // count proves the wake cannot be missed. (A fixed sleep only hoped the
    // Ping had reached its wait loop.)
    let subscribed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if gateway.state.subscription_manager.receiver_count() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        subscribed.is_ok(),
        "the waiting Ping must register a notification subscription"
    );
    gateway
        .state
        .storage
        .upsert_task(
            OWNER,
            "task-wire-wake",
            &TaskFields {
                subject: Some("Wake the waiting Ping"),
                ..TaskFields::default()
            },
        )
        .await
        .unwrap();
    gateway
        .state
        .subscription_manager
        .publish(NotificationEvent::ItemCreated {
            owner: OWNER.to_string(),
            folder_id: "7".to_string(),
            item_id: "task-wire-wake".to_string(),
            change_key: "1".to_string(),
        });
    let woken = tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .expect("Ping must wake before its heartbeat")
        .unwrap();
    assert_eq!(woken.status, StatusCode::OK);
    assert_eq!(tag_text(&woken.xml, "Status").as_deref(), Some("2"));
    // `mixed_ping_request` asks for a 60 s heartbeat, so a Status 2 measured
    // from BEFORE the send can only be the subscription wake — a heartbeat
    // expiry would take a minute.
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the Status 2 wake must arrive long before the sixty-second heartbeat"
    );
    assert_eq!(tag_text(&woken.xml, "Folder").as_deref(), Some("7"));
}

#[tokio::test]
async fn ews_syncfolderitems_returns_a_real_soap_operation_error_over_http() {
    let gateway = WireGateway::spawn().await;
    let request = r#"<?xml version="1.0" encoding="utf-8"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages" xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
  <s:Body><m:SyncFolderItems><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape></m:ItemShape><m:SyncFolderId><t:DistinguishedFolderId Id="calendar"/></m:SyncFolderId><m:SyncState>not-a-gateway-cursor</m:SyncState><m:MaxChangesReturned>10</m:MaxChangesReturned></m:SyncFolderItems></s:Body>
</s:Envelope>"#;
    let response = gateway
        .client
        .post(format!("{}/EWS/Exchange.asmx", gateway.base))
        .basic_auth(OWNER, Some(PASSWORD))
        .header(header::CONTENT_TYPE, "text/xml; charset=utf-8")
        .body(request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/xml; charset=utf-8")
    );
    let body = response.text().await.unwrap();
    let document = Document::parse(&body).expect("valid SOAP XML");
    assert!(document.descendants().any(|node| {
        node.is_element() && node.tag_name().name() == "SyncFolderItemsResponseMessage"
    }));
    assert!(body.contains("ResponseClass=\"Error\""));
    assert!(body.contains("<m:ResponseCode>ErrorInvalidSyncStateData</m:ResponseCode>"));
    gateway.assert_backend_used().await;
}

#[tokio::test]
async fn autodiscover_xml_completes_the_full_http_request_response_cycle() {
    let gateway = WireGateway::spawn().await;
    let request = r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006"><Request><EMailAddress>u@example.com</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema></Request></Autodiscover>"#;
    let response = gateway
        .client
        .post(format!("{}/autodiscover/autodiscover.xml", gateway.base))
        .header(header::CONTENT_TYPE, "application/xml")
        .body(request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key(header::CONTENT_TYPE));
    let body = response.text().await.unwrap();
    Document::parse(&body).expect("Autodiscover must return well-formed XML");
    assert!(body.contains("u@example.com"));
    assert!(body.contains("gateway.example.com"));
    assert!(body.contains("/EWS/Exchange.asmx"));
}

#[tokio::test]
async fn eas_composemail_namespaced_sendmail_reaches_submission_over_http() {
    // [MS-ASCMD] §2.2.1.14: the SendMail request element lives on the shared
    // ComposeMail code page, so a conformant client sends
    // `<ComposeMail:SendMail xmlns:ComposeMail="ComposeMail:">`. The entry-point
    // namespace check must accept it (previously it answered HTTP 400 "Invalid
    // namespace" before the parser ran).
    let gw = WireGateway::spawn().await;
    let mime = "From: u@example.com\r\nTo: v@example.com\r\nSubject: hi\r\n\r\nbody\r\n";
    let xml = format!(
        "<ComposeMail:SendMail xmlns:ComposeMail=\"ComposeMail:\"><ComposeMail:ClientId>wire-cid</ComposeMail:ClientId><ComposeMail:SaveInSentItems>1</ComposeMail:SaveInSentItems><ComposeMail:MIMEData>{}</ComposeMail:MIMEData></ComposeMail:SendMail>",
        mime.replace('<', "&lt;").replace('>', "&gt;")
    );
    let response = post_eas_xml(&gw.client, &gw.base, &gw.device_id, "SendMail", &xml).await;
    assert_eq!(
        response.status,
        StatusCode::OK,
        "a ComposeMail-namespaced SendMail must reach mail submission, not be rejected: {}",
        response.xml
    );
    assert!(
        !response.xml.contains("Invalid namespace"),
        "the entry point must accept the ComposeMail namespace: {}",
        response.xml
    );
    assert!(
        response.xml.contains("<Status") || response.xml.contains(":Status"),
        "the response must be a ComposeMail Status document: {}",
        response.xml
    );
}

#[tokio::test]
async fn eas_path_is_case_insensitive_and_trailing_slash_tolerant() {
    // AUDIT.md §20: IIS matches the EAS path case-insensitively and accepts a
    // trailing slash. Both spellings must reach the EAS handler (OPTIONS needs
    // no credentials and returns the Allow header set).
    let gw = WireGateway::spawn().await;
    for path in [
        "/microsoft-server-activesync/",
        "/MICROSOFT-SERVER-ACTIVESYNC",
        "/Microsoft-Server-ActiveSync/",
    ] {
        let response = gw
            .client
            .request(reqwest::Method::OPTIONS, format!("{}{path}", gw.base))
            .send()
            .await
            .expect("request");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{path} must be dispatched to EAS"
        );
        assert!(
            response.headers().contains_key("ms-asprotocolversions"),
            "{path} must answer the EAS OPTIONS handshake"
        );
    }
    // A different resource stays a 404 through the fallback.
    let response = gw
        .client
        .request(
            reqwest::Method::OPTIONS,
            format!("{}/Not-The-Eas-Path", gw.base),
        )
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ews_and_mapi_paths_tolerate_case_and_trailing_slash() {
    // AUDIT.md §17/§19: IIS is case-insensitive and tolerates a trailing slash
    // on the EWS and MAPI virtual directories. A routed request without
    // credentials answers 401; an unmatched path would answer 404.
    let gw = WireGateway::spawn_mapi().await;
    for path in [
        "/EWS/Exchange.asmx",
        "/EWS/Exchange.asmx/",
        "/ews/exchange.asmx",
        "/ews/exchange.asmx/",
        "/mapi/emsmdb",
        "/mapi/emsmdb/",
        "/MAPI/EMSMDB",
        "/mapi/nspi",
        "/mapi/nspi/",
        "/MAPI/NSPI/",
    ] {
        let response = gw
            .client
            .post(format!("{}{path}", gw.base))
            .send()
            .await
            .expect("request");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{path} must reach the handler (401 without credentials), not 404"
        );
    }
    // A path outside the allow-list stays a 404 through the fallback.
    let response = gw
        .client
        .post(format!("{}/EWSx/Exchange.asmx", gw.base))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn autodiscover_paths_tolerate_case_trailing_slash_and_post_json() {
    // AUDIT.md §17: Autodiscover is probed in several spellings and the V2
    // JSON endpoint is used with GET *and* POST.
    let gw = WireGateway::spawn().await;
    let outlook_request = r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006"><Request><EMailAddress>u@example.com</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema></Request></Autodiscover>"#;
    for path in [
        "/autodiscover/autodiscover.xml",
        "/autodiscover/autodiscover.xml/",
        "/Autodiscover/Autodiscover.xml",
        "/AUTODISCOVER/AUTODISCOVER.XML",
    ] {
        let response = gw
            .client
            .post(format!("{}{path}", gw.base))
            .header(header::CONTENT_TYPE, "application/xml")
            .body(outlook_request)
            .send()
            .await
            .expect("request");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = response.text().await.unwrap();
        assert!(body.contains("/EWS/Exchange.asmx"), "{path}: {body}");
    }

    // V2 JSON GET with query parameters, mixed-case path.
    let response = gw
        .client
        .get(format!(
            "{}/AUTODISCOVER/AUTODISCOVER.JSON?Protocol=ActiveSync&Email=u@example.com",
            gw.base
        ))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains(r#""Protocol":"ActiveSync""#), "{body}");
    assert!(
        body.contains("https://gateway.example.com/Microsoft-Server-ActiveSync"),
        "{body}"
    );

    // V2 JSON POST carrying the request in the JSON body (no query params).
    let response = gw
        .client
        .post(format!("{}/autodiscover/autodiscover.json", gw.base))
        .header(header::CONTENT_TYPE, "application/json")
        .body(r#"{"Emails":["u@example.com"],"Protocol":"ActiveSync"}"#)
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains(r#""Protocol":"ActiveSync""#), "{body}");
    assert!(
        body.contains("https://gateway.example.com/Microsoft-Server-ActiveSync"),
        "{body}"
    );

    // V2 JSON POST to the v1.0 path with the protocol in the body.
    let response = gw
        .client
        .post(format!(
            "{}/autodiscover/autodiscover.json/v1.0/u@example.com",
            gw.base
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body(r#"{"Protocol":"Ews"}"#)
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(body.contains(r#""Protocol":"Ews""#), "{body}");

    // §17: the mobilesync response must point at GATEWAY_HOST.
    let mobilesync_request = r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/mobilesync/requestschema/2006"><Request><EMailAddress>u@example.com</EMailAddress><AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema></Request></Autodiscover>"#;
    let response = gw
        .client
        .post(format!("{}/autodiscover/autodiscover.xml", gw.base))
        .header(header::CONTENT_TYPE, "application/xml")
        .body(mobilesync_request)
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.unwrap();
    assert!(
        body.contains("<Url>https://gateway.example.com/Microsoft-Server-ActiveSync</Url>"),
        "mobilesync must advertise GATEWAY_HOST: {body}"
    );
}

#[tokio::test]
async fn health_smoke_reports_build_identity_and_no_store() {
    // AUDIT.md §25: unauthenticated build identity, never cached.
    let gw = WireGateway::spawn().await;
    let response = gw
        .client
        .get(format!("{}/health/smoke", gw.base))
        .send()
        .await
        .expect("smoke request");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("no-store")),
        "AUDIT.md §25: /health/smoke must never be cached"
    );
    let body: Value = response.json().await.expect("json body");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert!(body["git"].as_str().is_some_and(|sha| !sha.is_empty()));
    assert_eq!(body["protocol"], "16.1");
}

/// P0 (metrics): a metric pre-registered into the process-global registry must
/// not abort startup, and readiness must still report.
#[tokio::test]
async fn pre_registered_metric_does_not_block_startup_or_readiness() {
    use std::collections::HashMap;

    let duplicate = prometheus::CounterVec::new(
        prometheus::Opts::new(
            exchange_gateway::metrics::REQUEST_COUNT,
            "Total number of HTTP requests processed",
        )
        .const_labels(HashMap::from([(
            "service".to_string(),
            "exchange_gateway".to_string(),
        )])),
        &["method", "path", "status"],
    )
    .expect("build a duplicate requests counter");
    // A second metric is pre-registered with a COLLIDING descriptor (same
    // name, different help and const-label value) so both registration
    // failure modes are exercised: AlreadyReg and the consistency error.
    let colliding = prometheus::CounterVec::new(
        prometheus::Opts::new(
            exchange_gateway::metrics::REJECTION_COUNT,
            "a colliding help string",
        )
        .const_labels(HashMap::from([(
            "service".to_string(),
            "collision".to_string(),
        )])),
        &["reason", "scope"],
    )
    .expect("build a colliding rejections counter");

    // Either these registrations win (and the gateway construction below has
    // to skip them) or the gateway already registered them (and these calls
    // are the duplicates). Both directions must stay panic-free.
    let _ = exchange_gateway::metrics::REGISTRY.register(Box::new(duplicate));
    let _ = exchange_gateway::metrics::REGISTRY.register(Box::new(colliding));

    assert!(exchange_gateway::metrics::init_metrics().is_ok());

    let gw = WireGateway::spawn().await;
    let response = gw
        .client
        .get(format!("{}/health/ready", gw.base))
        .send()
        .await
        .expect("readiness request");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "readiness must still report after a metric was pre-registered"
    );

    let response = gw
        .client
        .get(format!("{}/metrics", gw.base))
        .send()
        .await
        .expect("metrics request");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.text().await.expect("metrics body");
    // Plain (non-vector) metrics always appear once registered; vector metrics
    // only emit after their first labelled series is created.
    assert!(body.contains("active_subscriptions"), "{body}");
    assert!(body.contains("subscriptions_created_total"), "{body}");
}

/// Every mailbox surface must authenticate at the HANDLER, before any backend
/// call. An anonymous request gets 401 (not a backend probe, not a 200) on
/// EWS, EAS, both MAPI endpoints, the OAB directory, ECP and the REST photo
/// endpoint. Autodiscover and the health probes are deliberately public and
/// are excluded.
#[tokio::test]
async fn protected_surfaces_reject_anonymous_requests_before_the_backend() {
    let gateway = WireGateway::spawn_mapi().await;
    let oab_path = format!(
        "/OAB/{}/oab.xml",
        exchange_gateway::autodiscover::OAB_SERVER_GUID
    );
    let probes = [
        ("/EWS/Exchange.asmx", reqwest::Method::POST, None),
        ("/Microsoft-Server-ActiveSync", reqwest::Method::POST, None),
        ("/mapi/emsmdb", reqwest::Method::POST, None),
        ("/mapi/nspi", reqwest::Method::POST, None),
        (&oab_path, reqwest::Method::GET, None),
        ("/ecp/", reqwest::Method::GET, None),
        (
            "/EWS/Exchange.asmx/s/GetUserPhoto?email=u%40example.com",
            reqwest::Method::GET,
            Some(("x-forwarded-proto", "https")),
        ),
    ];
    for (path, method, header) in probes {
        let mut request = gateway
            .client
            .request(method, format!("{}{path}", gateway.base));
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        let response = request.body("").send().await.expect("request");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{path} must answer 401 for an anonymous request, got {}",
            response.status()
        );
    }

    let requests = gateway
        .backend
        .received_requests()
        .await
        .expect("wiremock request journal");
    assert!(
        requests.is_empty(),
        "anonymous requests must be rejected before the auth backend is probed: {requests:?}"
    );
}
