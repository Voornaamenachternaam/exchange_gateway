//! Junk-parameter sweep for the EWS front door (ROADMAP P2).
//!
//! Every SOAP action `detect_action` recognises is driven through the real
//! [`handle`] entry point with malformed envelopes, junk element values and
//! hostile nesting. The invariant is the AGENTS.md "never crash" contract:
//! a request must always answer with a typed status (never panic), and any
//! XML body it returns must be well formed.

use super::{Engine, STANDARD, detect_action, handle, roxmltree};

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use secrecy::SecretString;
use serde_json::{Value, json};

use crate::config::Config;
use crate::models::AppState;
use crate::storage::Storage;

const USER: &str = "junk@example.com";
const PASS: &str = "junk-password";

/// Every element name `detect_action` maps to an [`EwsAction`], in the exact
/// spelling the dispatcher matches. `every_ews_action_is_covered` compares
/// this list with the mapping table in `ews.rs`.
const ACTION_ELEMENTS: &[&str] = &[
    "GetFolder",
    "FindFolder",
    "FindItem",
    "GetItem",
    "GetUserAvailabilityRequest",
    "SyncFolderItems",
    "SyncFolderHierarchy",
    "Subscribe",
    "Unsubscribe",
    "GetEvents",
    "GetStreamingEvents",
    "CreateItem",
    "UpdateItem",
    "DeleteItem",
    "SendItem",
    "MoveItem",
    "CopyItem",
    "ResolveNames",
    "GetUserOofSettingsRequest",
    "SetUserOofSettingsRequest",
    "GetServiceConfiguration",
    "GetServerTimeZones",
    "GetFolderInfo",
    "GetMailTips",
    "FindPeople",
    "GetConversationItems",
    "ConvertId",
    "GetRoomLists",
    "GetRooms",
    "GetDelegate",
    "AddDelegate",
    "RemoveDelegate",
    "UpdateDelegate",
    "GetUserPhoto",
    "SetUserPhoto",
    "MarkAsJunk",
    "GetAppManifests",
    "GetAppMarketplaceUrl",
    "InstallApp",
    "UninstallApp",
    "GetClientAccessToken",
    "GetReminders",
    "PerformReminderAction",
    "GetPersona",
    "CreateAttachment",
    "GetAttachment",
    "DeleteAttachment",
    "GetUserConfiguration",
    "CreateFolder",
    "UpdateFolder",
    "MoveFolder",
    "CopyFolder",
    "DeleteFolder",
    "EmptyFolder",
    "MarkAllItemsAsRead",
    "FindConversation",
    "ExpandDL",
    "GetUserRetentionPolicyTags",
    "GetSearchableMailboxes",
    "GetSharingMetadata",
    "GetSharingFolder",
    "RefreshSharingFolder",
    "GetMessageTrackingReport",
    "SetUserConfiguration",
    "UpdateUserConfiguration",
    "DeleteUserConfiguration",
    "UploadItems",
    "ExportItems",
];

const EWS_MSG: &str = "http://schemas.microsoft.com/exchange/services/2006/messages";
const EWS_TYPES: &str = "http://schemas.microsoft.com/exchange/services/2006/types";
const SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";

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
        ..Default::default()
    };
    Arc::new(AppState::new(cfg, storage))
}

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    let encoded = STANDARD.encode(format!("{USER}:{PASS}"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Basic {encoded}")).expect("basic auth header"),
    );
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/xml; charset=utf-8"),
    );
    headers
}

/// Junk values for every element the EWS handlers commonly read.
fn junk_payload() -> String {
    let mut payload = String::new();
    payload.push_str("<t:DistinguishedFolderId Id=\"junk\"/>");
    payload.push_str("<t:FolderId Id=\"junk\" ChangeKey=\"junk\"/>");
    payload.push_str("<t:ItemId Id=\"junk\" ChangeKey=\"junk\"/>");
    payload.push_str("<t:ParentFolderId Id=\"junk\"/>");
    payload.push_str("<t:SyncState>junk</t:SyncState>");
    payload.push_str("<t:MaxChangesReturned>junk</t:MaxChangesReturned>");
    payload.push_str("<t:MaxEntriesReturned>junk</t:MaxEntriesReturned>");
    payload.push_str(
        "<t:IndexedPageItemView MaxEntriesReturned=\"junk\" Offset=\"junk\" BasePoint=\"junk\"/>",
    );
    payload.push_str(
        "<t:CalendarView StartDate=\"junk\" EndDate=\"junk\" MaxEntriesReturned=\"junk\"/>",
    );
    payload.push_str("<t:ItemShape><t:BaseShape>junk</t:BaseShape></t:ItemShape>");
    payload.push_str("<t:SubscriptionId>junk</t:SubscriptionId>");
    payload.push_str("<t:Timeout>junk</t:Timeout>");
    payload.push_str("<t:ConnectionTimeout>junk</t:ConnectionTimeout>");
    payload.push_str("<t:Mailbox><t:EmailAddress>junk</t:EmailAddress></t:Mailbox>");
    payload.push_str(
        "<t:ToRecipients><t:Mailbox><t:EmailAddress>not-an-email</t:EmailAddress></t:Mailbox></t:ToRecipients>",
    );
    payload.push_str("<t:Subject>junk</t:Subject>");
    payload.push_str("<t:Body BodyType=\"junk\">junk</t:Body>");
    payload.push_str(
        "<t:Message><t:Subject>junk</t:Subject><t:Body BodyType=\"junk\">junk</t:Body></t:Message>",
    );
    payload.push_str("<t:Updates><t:Update><t:ItemId Id=\"junk\"/></t:Update></t:Updates>");
    payload.push_str("<t:ItemIds><t:ItemId Id=\"junk\"/></t:ItemIds>");
    payload.push_str("<t:FolderIds><t:FolderId Id=\"junk\"/></t:FolderIds>");
    payload.push_str("<t:DisposalType>junk</t:DisposalType>");
    payload.push_str("<t:ConflictResolution>junk</t:ConflictResolution>");
    payload.push_str("<t:DeleteType>junk</t:DeleteType>");
    payload.push_str("<t:OofSettings>junk</t:OofSettings>");
    payload.push_str("<t:UserOofSettings>junk</t:UserOofSettings>");
    payload.push_str("<t:TimeZone>junk</t:TimeZone>");
    payload.push_str("<t:StartTimeZone Id=\"junk\"/>");
    payload.push_str("<t:EndTimeZone Id=\"junk\"/>");
    payload.push_str("<t:Item><t:Subject>junk</t:Subject></t:Item>");
    payload.push_str("<t:FieldURI FieldURI=\"junk\"/>");
    payload.push_str("<t:Path>junk</t:Path>");
    payload.push_str("<t:UserConfigurationName Name=\"junk\"/>");
    payload.push_str("<t:Data>junk</t:Data>");
    payload.push_str("<t:QueryString>junk</t:QueryString>");
    payload.push_str("<t:FreeBusyViewOptions><t:TimeWindow><t:StartTime>junk</t:StartTime><t:EndTime>junk</t:EndTime></t:TimeWindow></t:FreeBusyViewOptions>");
    payload.push_str("<t:ParentFolderIds><t:FolderId Id=\"junk\"/></t:ParentFolderIds>");
    payload
}

fn soap_envelope(element: &str, inner: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"{SOAP}\" xmlns:m=\"{EWS_MSG}\" xmlns:t=\"{EWS_TYPES}\">\
         <s:Header><t:RequestServerVersion Version=\"junk\"/></s:Header>\
         <s:Body><m:{element}>{inner}</m:{element}></s:Body></s:Envelope>"
    )
}

fn junk_bodies(element: &str) -> Vec<(&'static str, String)> {
    let mut deep = String::new();
    for _ in 0..256 {
        deep.push_str("<t:Nested>");
    }
    deep.push('x');
    for _ in 0..256 {
        deep.push_str("</t:Nested>");
    }
    let huge = format!(
        "{}<t:Subject>{}</t:Subject>",
        junk_payload(),
        "J".repeat(64 * 1024)
    );
    vec![
        ("empty-action", soap_envelope(element, "")),
        ("deep-junk", soap_envelope(element, &junk_payload())),
        ("huge", soap_envelope(element, &huge)),
        ("nested", soap_envelope(element, &deep)),
        (
            "malformed",
            format!(
                "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"{SOAP}\" xmlns:m=\"{EWS_MSG}\">\
                 <s:Body><m:{element}>junk & <unclosed</s:Body></s:Envelope>"
            ),
        ),
        (
            "wrong-namespace",
            format!(
                "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"{SOAP}\"><s:Body><{element}>junk</{element}></s:Body></s:Envelope>"
            ),
        ),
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
                | StatusCode::FORBIDDEN
                | StatusCode::NOT_FOUND
                | StatusCode::PRECONDITION_FAILED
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
    if content_type.contains("xml") {
        let text = String::from_utf8(bytes.to_vec())
            .unwrap_or_else(|error| panic!("{context}: XML response must be UTF-8: {error}"));
        roxmltree::Document::parse(&text)
            .unwrap_or_else(|error| panic!("{context}: XML response must be well formed: {error}"));
    } else if content_type.contains("octet-stream")
        || content_type.starts_with("image/")
        || content_type.contains("text/plain")
    {
        // Binary success paths (attachments/photos) or a plain-text error.
    } else {
        panic!("{context}: unexpected response content type {content_type}");
    }
    status
}

#[test]
fn every_ews_action_is_covered() {
    let mapping_arms = include_str!("../ews.rs").matches("=> EwsAction::").count();
    assert_eq!(
        ACTION_ELEMENTS.len(),
        mapping_arms,
        "detect_action gained or lost an action without a junk-sweep entry"
    );
    for element in ACTION_ELEMENTS {
        let probe = format!("<{element}></{element}>");
        assert!(
            detect_action(&probe).is_some(),
            "{element} is listed but detect_action does not recognise it"
        );
        // The SAME element written self-closed is what a .NET SOAP client
        // emits for an operation with no children; quick-xml reports it as
        // `Event::Empty`, so a Start-only dispatcher answers
        // ErrorInvalidRequest before any handler runs.
        let self_closed = format!("<{element}/>");
        assert!(
            detect_action(&self_closed).is_some(),
            "{element} is listed but detect_action does not recognise its self-closed form"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_ews_action_survives_junk_parameters() {
    let state = junk_state().await;
    let mut saw_ok = false;
    for element in ACTION_ELEMENTS {
        for (label, body) in junk_bodies(element) {
            let context = format!("EWS {element} / {label}");
            let request = handle(State(state.clone()), headers(), body);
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
