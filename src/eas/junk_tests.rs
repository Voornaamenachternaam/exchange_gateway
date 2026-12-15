//! Junk-parameter sweep for the EAS front door (ROADMAP P2).
//!
//! Every command the dispatcher serves is driven through the real
//! [`handle`] entry point with malformed bodies, hostile query parameters and
//! junk field values. The invariant is the AGENTS.md "never crash" contract:
//! a command must always answer with a typed status (never panic), and any
//! body it returns must be a well-formed XML/WBXML document.

use super::{
    BASE64, Engine, Wbxml, command_grammar, handle, parse_find_request, parse_inclusive_range,
};

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use secrecy::SecretString;
use serde_json::{Value, json};

use crate::config::Config;
use crate::models::AppState;
use crate::storage::Storage;

const USER: &str = "junk@example.com";
const PASS: &str = "junk-password";

/// Every command arm of the EAS dispatcher (`handle`). `command_grammar` is
/// the other authority; `every_eas_command_is_covered` asserts the two agree.
const COMMANDS: &[&str] = &[
    "FolderSync",
    "Provision",
    "Sync",
    "Ping",
    "Settings",
    "ItemOperations",
    "Search",
    "MeetingResponse",
    "ResolveRecipients",
    "ValidateCert",
    "GetItemEstimate",
    "MoveItems",
    "FolderCreate",
    "FolderDelete",
    "FolderUpdate",
    "GetHierarchy",
    "GetAttachment",
    "Find",
    "SendMail",
    "SmartReply",
    "SmartForward",
];

fn json_response(value: Value) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&value).expect("serialize stub response"),
        ))
        .expect("stub response")
}

async fn session() -> Response {
    // `JmapClient::get_session` overrides `apiUrl` with the configured base,
    // so the stub never needs to know its own bound port.
    json_response(json!({
        "apiUrl": "http://stub.invalid",
        "downloadUrl": "http://stub.invalid/download/{accountId}/{blobId}",
        "uploadUrl": "http://stub.invalid/upload/{accountId}",
        "eventSourceUrl": "",
        "state": "junk",
        "username": "u",
        "accounts": {
            "a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}
        },
        "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
        "capabilities": {}
    }))
}

async fn api(body: String) -> Response {
    let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let mut responses = Vec::new();
    for call in request
        .get("methodCalls")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let name = call
            .get(0)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = call
            .get(2)
            .and_then(Value::as_str)
            .unwrap_or("c0")
            .to_string();
        responses.push(json!([name, {"accountId": "a"}, id]));
    }
    json_response(json!({"methodResponses": responses, "sessionState": "junk"}))
}

async fn spawn_backend() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub backend");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("stub backend address")
    );
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    base
}

async fn junk_state() -> Arc<AppState> {
    let base = spawn_backend().await;
    let storage = Arc::new(
        Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage"),
    );
    storage.init_schema().await.expect("schema init");
    let cfg = Config {
        jmap_base: base,
        caldav_base: String::new(),
        email_enabled: true,
        mail_domain: "example.com".to_string(),
        mail_host: "mail.example.com".to_string(),
        smtp_host: "127.0.0.1".to_string(),
        smtp_port: 1,
        hmac_secret: SecretString::from("a".repeat(32)),
        auth_probe_min_interval_ms: 0,
        max_ping_heartbeat_secs: Some(1),
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, storage))
}

fn headers(content_type: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let encoded = BASE64.encode(format!("{USER}:{PASS}"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {encoded}")).expect("basic auth header"),
    );
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).expect("content type"),
    );
    headers
}

fn junk_query(command: &str, variant: usize) -> HashMap<String, String> {
    let mut query = HashMap::new();
    query.insert("Cmd".to_string(), command.to_string());
    query.insert(
        "DeviceId".to_string(),
        match variant % 3 {
            0 => String::new(),
            1 => "../../dev/../x".to_string(),
            _ => "d".repeat(1024),
        },
    );
    query.insert("SyncKey".to_string(), "not-a-sync-key".to_string());
    query.insert("AttachmentName".to_string(), "../../etc/passwd".to_string());
    query
}

/// A single hostile document that carries junk values for every field the
/// per-command parsers read. Tags a command does not consume are ignored.
fn deep_junk_body(command: &str) -> String {
    let namespace = command_grammar(&command.to_ascii_lowercase())
        .map(|grammar| grammar.namespace)
        .unwrap_or_default();
    let mut inner = String::new();
    inner.push_str("<SyncKey>not-a-key</SyncKey>");
    inner.push_str("<CollectionId>../../etc/passwd</CollectionId>");
    inner.push_str("<ServerId>nul</ServerId>");
    inner.push_str("<ParentId>..</ParentId>");
    inner.push_str("<DisplayName>");
    inner.push_str(&"J".repeat(4096));
    inner.push_str("</DisplayName>");
    inner.push_str("<Type>not-a-number</Type>");
    inner.push_str("<WindowSize>999999999999999999999999</WindowSize>");
    inner.push_str("<FilterType>999</FilterType>");
    inner.push_str("<DeletesAsMoves>junk</DeletesAsMoves>");
    inner.push_str("<GetChanges>junk</GetChanges>");
    inner.push_str("<ConversationMode>junk</ConversationMode>");
    inner.push_str("<MIMESupport>junk</MIMESupport>");
    inner.push_str("<MIMETruncation>junk</MIMETruncation>");
    inner.push_str("<HeartbeatInterval>junk</HeartbeatInterval>");
    inner.push_str("<MaxFolders>junk</MaxFolders>");
    inner.push_str("<UserResponse>junk</UserResponse>");
    inner.push_str("<RequestId>junk</RequestId>");
    inner.push_str("<InstanceId>junk</InstanceId>");
    inner.push_str("<SendResponse>junk</SendResponse>");
    inner.push_str("<MaxCertificates>junk</MaxCertificates>");
    inner.push_str("<MaxAmbiguousRecipients>junk</MaxAmbiguousRecipients>");
    inner.push_str("<SaveInSentItems>junk</SaveInSentItems>");
    inner.push_str("<ClientId>junk</ClientId>");
    inner.push_str("<SourceMessageId>junk</SourceMessageId>");
    inner.push_str("<SourceFolderId>junk</SourceFolderId>");
    inner.push_str("<MIMEData>junk</MIMEData>");
    inner.push_str("<Range>junk</Range>");
    inner.push_str("<SearchScope>junk</SearchScope>");
    inner.push_str("<GALSuffix>junk</GALSuffix>");
    inner.push_str("<GALLimit>junk</GALLimit>");
    inner.push_str("<GALSearchCriterion>junk</GALSearchCriterion>");
    inner.push_str("<GallerySearchCriterion>junk</GallerySearchCriterion>");
    // Sync: the validator requires a Collection inside Collections, and the
    // mutation parser must tolerate junk field values.
    inner.push_str(
        "<Collections><Collection>\
           <SyncKey>junk</SyncKey>\
           <CollectionId>../../etc</CollectionId>\
           <Class>Email</Class>\
           <Options>\
             <FilterType>junk</FilterType>\
             <MIMETruncation>junk</MIMETruncation>\
             <BodyPreference><Type>99</Type><Truncation>junk</Truncation><AllOrNone>junk</AllOrNone></BodyPreference>\
           </Options>\
           <Commands>\
             <Add><ServerId>x</ServerId><ClientId>c</ClientId><ApplicationData><Read>junk</Read></ApplicationData></Add>\
             <Change><ServerId>y</ServerId><ApplicationData><Flag><Status>99</Status></Flag></ApplicationData></Change>\
             <Delete><ServerId>z</ServerId></Delete>\
           </Commands>\
         </Collection></Collections>",
    );
    // Ping: a junk folder entry must not be mistaken for a valid one.
    inner.push_str("<Folders><Folder><Id>junk</Id><Class>junk</Class></Folder></Folders>");
    // ItemOperations: a junk Fetch must answer a typed per-item status.
    inner.push_str(
        "<Fetch><Store>Mailbox</Store><CollectionId>junk</CollectionId><ServerId>junk</ServerId>\
           <Options><MIMETruncation>junk</MIMETruncation></Options></Fetch>",
    );
    // MoveItems.
    inner.push_str(
        "<Move><SrcMsgId>junk</SrcMsgId><SrcFldId>junk</SrcFldId><DstFldId>junk</DstFldId></Move>",
    );
    // GetItemEstimate.
    inner.push_str(
        "<Collections><Collection><SyncKey>junk</SyncKey><CollectionId>junk</CollectionId>\
           <Class>Email</Class></Collection></Collections>",
    );
    // Search / Find.
    inner.push_str(
        "<Store><Name>Mailbox</Name><Query>junk</Query>\
           <Options><Range>junk</Range></Options></Store>\
         <Find><SearchScope>junk</SearchScope><Range>junk</Range></Find>",
    );
    // Settings.
    inner.push_str(
        "<UserInformation><Get><UserSettings/></Get></UserInformation>\
         <Oof><Get><BodyType>junk</BodyType></Get></Oof>\
         <DeviceInformation><Set><Model>junk</Model><IMEI>junk</IMEI></Set></DeviceInformation>",
    );
    // Provision.
    inner.push_str(
        "<Policies><Policy><PolicyType>junk</PolicyType><Data>junk</Data></Policy></Policies>",
    );
    // ResolveRecipients / ValidateCert.
    inner.push_str(
        "<To><Mailbox>junk</Mailbox></To>\
         <Certificates><Certificate>junk</Certificate></Certificates>",
    );
    // A bounded nesting probe: parsers must not recurse without a limit.
    for _ in 0..256 {
        inner.push_str("<Nested>");
    }
    inner.push('x');
    for _ in 0..256 {
        inner.push_str("</Nested>");
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><{command} xmlns=\"{namespace}\">{inner}</{command}>"
    )
}

fn junk_bodies(command: &str) -> Vec<(&'static str, Vec<u8>)> {
    let namespace = command_grammar(&command.to_ascii_lowercase())
        .map(|grammar| grammar.namespace)
        .unwrap_or_default();
    vec![
        ("empty", Vec::new()),
        ("lone-angle", b"<".to_vec()),
        (
            "wrong-root",
            b"<?xml version=\"1.0\"?><NotARealCommand/>".to_vec(),
        ),
        ("binary", vec![0x03, 0xFF, 0x00, 0x6A, 0x80, 0xC3, 0x01]),
        (
            "malformed",
            format!("<?xml version=\"1.0\"?><{command} xmlns=\"{namespace}\">junk & <unclosed")
                .into_bytes(),
        ),
        ("deep-junk", deep_junk_body(command).into_bytes()),
    ]
}

async fn assert_typed_response(response: Response, context: &str) -> StatusCode {
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert_ne!(
        status,
        StatusCode::UNAUTHORIZED,
        "{context}: auth must not fail"
    );
    assert!(
        matches!(
            status,
            StatusCode::OK
                | StatusCode::BAD_REQUEST
                | StatusCode::INTERNAL_SERVER_ERROR
                | StatusCode::SERVICE_UNAVAILABLE
        ),
        "{context}: unexpected typed status {status}"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap_or_else(|error| panic!("{context}: response body must be readable: {error}"));
    if bytes.is_empty() {
        return status;
    }
    if content_type.contains("wbxml") {
        let decoded = Wbxml::new()
            .decode(&bytes)
            .unwrap_or_else(|error| panic!("{context}: WBXML response must decode: {error}"));
        assert!(
            !decoded.trim().is_empty(),
            "{context}: WBXML response must not be empty"
        );
    } else if content_type.contains("xml") {
        let text = String::from_utf8(bytes.to_vec())
            .unwrap_or_else(|error| panic!("{context}: XML response must be UTF-8: {error}"));
        roxmltree::Document::parse(&text)
            .unwrap_or_else(|error| panic!("{context}: XML response must be well formed: {error}"));
    } else if content_type.contains("octet-stream") {
        // GetAttachment success: the response body is the raw attachment.
    } else if content_type.contains("text/plain") {
        // WBXML encode failure path; the status assertion above covers it.
    } else {
        panic!("{context}: unexpected response content type {content_type}");
    }
    status
}

/// Regression: a Find `<Range>` with a hostile end (or an end before the start)
/// must never overflow and must be clamped to `MAX_FIND_WINDOW`.
#[test]
fn find_range_never_overflows_on_hostile_values() {
    assert_eq!(
        parse_inclusive_range(&format!("0-{}", usize::MAX)),
        Some((0, usize::MAX))
    );
    assert_eq!(parse_inclusive_range("10-5"), None);

    // A Range whose end is far above the spec's 999 limit is a protocol error
    // (no silent clamp); the raw parser still never overflows.
    let hostile_end = format!(
        r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><Range>0-{}</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#,
        usize::MAX
    );
    assert_eq!(
        parse_find_request(&hostile_end),
        Err(super::FindParseError::Invalid),
        "a Range above the spec limit is a protocol error, never a clamp"
    );

    // A hostile START is likewise rejected (>999), and the gate still refuses a
    // non-zero start with no known SearchId (defense in depth).
    let hostile_start = format!(
        r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><Range>{}-{}</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#,
        usize::MAX - 1,
        usize::MAX
    );
    assert_eq!(
        parse_find_request(&hostile_start),
        Err(super::FindParseError::Invalid)
    );
    assert!(
        !super::find_range_start_allowed(usize::MAX - 1, false),
        "a non-zero start with no known SearchId must be rejected (status 4)"
    );

    // A PRESENT inverted range is a protocol error (not a silent default).
    let inverted = r#"<Find xmlns="Find:"><ExecuteSearch><MailBoxSearchCriterion><Query><FreeText>x</FreeText></Query><Options><Range>10-5</Range></Options></MailBoxSearchCriterion></ExecuteSearch></Find>"#;
    assert_eq!(
        parse_find_request(inverted),
        Err(super::FindParseError::Invalid)
    );
}

#[test]
fn every_eas_command_is_covered() {
    assert_eq!(COMMANDS.len(), 21, "dispatcher command count changed");
    for command in COMMANDS {
        assert!(
            command_grammar(&command.to_ascii_lowercase()).is_some(),
            "{command} is dispatched but has no command grammar"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_eas_command_survives_junk_parameters() {
    let state = junk_state().await;
    let mut saw_ok = false;
    for command in COMMANDS {
        for (variant, (label, body)) in junk_bodies(command).into_iter().enumerate() {
            let context = format!("EAS {command} / {label}");
            let content_type = if variant % 2 == 0 {
                "application/vnd.ms-sync.wbxml"
            } else {
                "application/xml; charset=utf-8"
            };
            let request = handle(
                State(state.clone()),
                Method::POST,
                Query(junk_query(command, variant)),
                headers(content_type),
                Bytes::from(body),
            );
            let response = tokio::time::timeout(Duration::from_secs(10), request)
                .await
                .unwrap_or_else(|_| panic!("{context}: handler did not answer within 10s"));
            if assert_typed_response(response, &context).await == StatusCode::OK {
                saw_ok = true;
            }
        }
    }
    assert!(
        saw_ok,
        "the sweep never reached a handler (all requests were rejected early)"
    );
}

/// A WBXML body whose ROOT names a different command than `Cmd` must be
/// routed by the root element (the existing wire contract), never panic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_element_overrides_a_mismatched_query_command() {
    let state = junk_state().await;
    let body = Wbxml::new()
        .encode(
            r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><SyncKey>0</SyncKey></FolderSync>"#,
        )
        .expect("encode FolderSync");
    let response = handle(
        State(state),
        Method::POST,
        Query(junk_query("Ping", 1)),
        headers("application/vnd.ms-sync.wbxml"),
        Bytes::from(body),
    )
    .await;
    assert_typed_response(response, "EAS root-override").await;
}
