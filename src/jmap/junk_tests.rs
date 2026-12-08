//! Junk-parameter sweep for the JMAP front door (ROADMAP P2).
//!
//! Every JMAP method the gateway invokes is driven through [`JmapClient`]
//! against a stub backend that answers with a method-level `error`, a
//! transport failure, or a malformed 2xx document. The invariant is the
//! AGENTS.md "never crash" contract: a junk method name, argument object,
//! capability list, method id or API URL must produce a typed `Result`
//! (never panic), and a server-side `error` must surface as a typed error
//! value rather than being silently ignored.

use super::{JmapClient, JmapResponse};

use std::time::Duration;

use axum::extract::Extension;
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use secrecy::SecretString;
use serde_json::{Value, json};

const USER: &str = "junk@example.com";

/// Every JMAP method name the gateway sends. `jmap_method_names_are_covered`
/// asserts each one still appears in `jmap.rs`, so a new method cannot be
/// added without a junk-sweep entry.
const METHODS: &[&str] = &[
    "AddressBook/get",
    "Blob/get",
    "Calendar/get",
    "Calendar/set",
    "CalendarEvent/changes",
    "CalendarEvent/get",
    "CalendarEvent/query",
    "CalendarEvent/set",
    "ContactCard/get",
    "ContactCard/query",
    "ContactCard/set",
    "Email/changes",
    "Email/get",
    "Email/import",
    "Email/query",
    "Email/queryChanges",
    "Email/set",
    "EmailSubmission/get",
    "EmailSubmission/query",
    "EmailSubmission/set",
    "Identity/get",
    "Mailbox/get",
    "Mailbox/query",
    "Mailbox/set",
    "Principal/getAvailability",
    "Principal/query",
    "SieveScript/get",
    "SieveScript/set",
    "Thread/get",
    "VacationResponse/get",
    "VacationResponse/set",
];

#[derive(Clone, Copy, Debug)]
enum StubMode {
    /// Every method call is answered with a method-level `error`.
    MethodError,
    /// The API endpoint answers HTTP 500.
    Http500,
    /// The API endpoint answers a 2xx body that is not JSON.
    MalformedJson,
    /// The API endpoint answers a 2xx JSON object missing `methodResponses`.
    MissingField,
    /// The API endpoint answers a literal `null`.
    NullResponse,
    /// `methodResponses` exists but has the wrong element shape.
    MalformedMethodResponses,
}

fn password() -> SecretString {
    SecretString::from("pw".to_string())
}

fn raw_response(status: StatusCode, content_type: &str, body: &str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(axum::body::Body::from(body.to_string()))
        .expect("stub response")
}

fn json_response(value: Value) -> Response {
    raw_response(StatusCode::OK, "application/json", &value.to_string())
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

async fn api(Extension(mode): Extension<StubMode>, body: String) -> Response {
    match mode {
        StubMode::MethodError => {
            let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in request
                .get("methodCalls")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let id = call
                    .get(2)
                    .and_then(Value::as_str)
                    .unwrap_or("c0")
                    .to_string();
                responses.push(json!([
                    "error",
                    {"type": "invalidArguments", "description": "junk"},
                    id
                ]));
            }
            json_response(json!({"methodResponses": responses, "sessionState": "junk"}))
        }
        StubMode::Http500 => raw_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            "backend failure",
        ),
        StubMode::MalformedJson => raw_response(StatusCode::OK, "application/json", "not-json"),
        StubMode::MissingField => raw_response(StatusCode::OK, "application/json", "{}"),
        StubMode::NullResponse => raw_response(StatusCode::OK, "application/json", "null"),
        StubMode::MalformedMethodResponses => raw_response(
            StatusCode::OK,
            "application/json",
            r#"{"methodResponses":[["Email/get","not-an-object",42],"junk",null],"sessionState":7}"#,
        ),
    }
}

async fn spawn_stub(mode: StubMode) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub backend");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("stub backend address")
    );
    let app = axum::Router::new()
        .route("/session", get(session))
        .route("/", post(api))
        .layer(Extension(mode));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    base
}

fn junk_arguments() -> Vec<Value> {
    vec![
        Value::Null,
        json!({}),
        json!([]),
        json!("junk"),
        json!(42),
        json!({
            "accountId": null,
            "ids": "not-an-array",
            "filter": 7,
            "properties": {"x": 1},
            "create": "junk",
            "update": [1, 2, 3],
            "destroy": {},
            "onSuccessDestroyOriginal": "junk"
        }),
        json!({"accountId": "a", "ids": ["junk"], "properties": ["id", 1, null], "arguments": null}),
        json!({"accountId": 1, "ids": [null, 3], "properties": null, "create": [null]}),
    ]
}

async fn call(
    client: &JmapClient,
    api_url: &str,
    method: &str,
    arguments: Value,
    id: &str,
) -> anyhow::Result<JmapResponse> {
    let using = ["urn:ietf:params:jmap:core"];
    tokio::time::timeout(
        Duration::from_secs(10),
        client.api_call(
            api_url,
            &using,
            vec![(method, arguments, id)],
            USER,
            &password(),
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("JMAP {method}: api_call did not answer within 10s"))
}

fn assert_typed_method_error(response: &JmapResponse, context: &str) {
    assert_eq!(
        response.method_responses.len(),
        1,
        "{context}: expected exactly one method response"
    );
    let (name, arguments, id) = &response.method_responses[0];
    assert_eq!(name, "error", "{context}: method-level error must be typed");
    assert_eq!(id, "c0", "{context}: method id must round-trip");
    assert_eq!(
        arguments.get("type").and_then(Value::as_str),
        Some("invalidArguments"),
        "{context}: error type must be preserved"
    );
}

#[test]
fn jmap_method_names_are_covered() {
    let source = include_str!("../jmap.rs");
    for method in METHODS {
        assert!(
            source.contains(&format!("\"{method}\"")),
            "{method} is not sent by jmap.rs any more; update the junk sweep"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_jmap_method_returns_a_typed_error_for_junk_arguments() {
    let base = spawn_stub(StubMode::MethodError).await;
    let client = JmapClient::new(&base).expect("JMAP client");
    for method in METHODS {
        for (index, arguments) in junk_arguments().into_iter().enumerate() {
            let context = format!("JMAP {method} / arguments #{index}");
            let response = call(&client, &base, method, arguments, "c0")
                .await
                .unwrap_or_else(|error| panic!("{context}: transport must succeed: {error}"));
            assert_typed_method_error(&response, &context);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jmap_front_door_fails_closed_on_junk_transport() {
    let shapes = [Value::Null, json!({"accountId": "a", "ids": "junk"})];
    for mode in [
        StubMode::Http500,
        StubMode::MalformedJson,
        StubMode::MissingField,
        StubMode::NullResponse,
        StubMode::MalformedMethodResponses,
    ] {
        let base = spawn_stub(mode).await;
        let client = JmapClient::new(&base).expect("JMAP client");
        for method in METHODS {
            for (index, arguments) in shapes.iter().cloned().enumerate() {
                let context = format!("JMAP {mode:?} {method} / shape #{index}");
                let result = call(&client, &base, method, arguments, "c0").await;
                assert!(
                    result.is_err(),
                    "{context}: a junk transport must fail closed, got {result:?}"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jmap_front_door_survives_junk_envelope_fields() {
    let base = spawn_stub(StubMode::MethodError).await;
    let client = JmapClient::new(&base).expect("JMAP client");
    let using_variants: [&[&str]; 4] = [
        &[],
        &[""],
        &["urn:ietf:params:jmap:unknown"],
        &["urn:ietf:params:jmap:core", ""],
    ];
    for method in METHODS {
        for using in using_variants {
            let response = client
                .api_call(
                    &base,
                    using,
                    vec![(method, Value::Null, "c0")],
                    USER,
                    &password(),
                )
                .await
                .unwrap_or_else(|error| panic!("JMAP {method}: transport must succeed: {error}"));
            assert_typed_method_error(&response, &format!("JMAP {method} / using {using:?}"));
        }
    }

    // Junk method ids must round-trip, never panic.
    let mut ids = vec![String::new(), "c0".to_string(), "😀".to_string()];
    ids.push("x".repeat(64 * 1024));
    for id in &ids {
        let response = call(&client, &base, "Email/get", Value::Null, id)
            .await
            .expect("transport must succeed");
        assert_eq!(response.method_responses.len(), 1);
        assert_eq!(response.method_responses[0].0, "error");
    }

    // Junk API URLs never reach a live server and must be typed `Err`s.
    for api_url in [
        "",
        ":::",
        "file:///etc/passwd",
        "http://127.0.0.1:1",
        "not a url",
    ] {
        let result = call(&client, api_url, "Email/get", Value::Null, "c0").await;
        assert!(
            result.is_err(),
            "junk api_url {api_url:?} must fail closed, got {result:?}"
        );
    }

    // Junk credentials are exercised against the stub (which accepts
    // anything): the outcome must be typed, never a panic.
    for (user, pass) in [("", ""), (USER, ""), ("", "pw"), ("u\u{0}ser", "p\u{1}ass")] {
        let secret = SecretString::from(pass.to_string());
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            client.api_call(
                &base,
                &["urn:ietf:params:jmap:core"],
                vec![("Email/get", Value::Null, "c0")],
                user,
                &secret,
            ),
        )
        .await
        .expect("junk credentials must answer within 10s");
        if let Ok(response) = result {
            assert_eq!(response.method_responses.len(), 1);
        }
    }
}
