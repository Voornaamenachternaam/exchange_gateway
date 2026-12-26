//! Stalwart Mailserver **v1.1.0** wire-contract suite (AUDIT.md §1/§4/§7).
//!
//! Each test drives the real `JmapClient` against a recorded-shape stub and
//! asserts the REQUEST body the gateway sends — the half of the contract that
//! unit tests of response parsing cannot see. These are the shapes the gateway
//! was verified against on Stalwart v1.1.0:
//!
//! | § | Contract |
//! |---|---|
//! | 1 | `EmailSubmission/set` carries `identityId` resolved via `Identity/get` |
//! | 4 | Sieve uses `SieveScript/get|set` with server-assigned ids and `blobId`, never a `script` property |
//! | 3 | OOF uses the `VacationResponse` singleton (`id: "singleton"`) |
//!
//! Live verification against a running container is done by
//! `tests/outlook_cloudflare_smoke.sh`; this suite keeps the contract pinned in
//! CI without a backend.

use exchange_gateway::jmap::{JmapClient, SubmitEmailParams, VacationResponse};
use secrecy::SecretString;
use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Session document pointing every JMAP endpoint at the stub origin (the
/// client requires `apiUrl` to be the same origin it was constructed with).
fn session_body(base: &str) -> Value {
    json!({
        "apiUrl": base,
        "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
        "uploadUrl": format!("{base}/upload/{{accountId}}"),
        "eventSourceUrl": format!("{base}/eventsource"),
        "state": "s",
        "username": "u",
        "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
        "primaryAccounts": {
            "urn:ietf:params:jmap:mail": "a",
            "urn:ietf:params:jmap:submission": "a",
            "urn:ietf:params:jmap:sieve": "a",
            "urn:ietf:params:jmap:vacationresponse": "a"
        },
        "capabilities": {
            "urn:ietf:params:jmap:core": {"maxObjectsInGet": 500},
            "urn:ietf:params:jmap:mail": {},
            "urn:ietf:params:jmap:submission": {},
            "urn:ietf:params:jmap:sieve": {},
            "urn:ietf:params:jmap:vacationresponse": {},
            "urn:ietf:params:jmap:blob": {}
        }
    })
}

async fn spawn_stub() -> MockServer {
    let server = MockServer::start().await;
    let base = server.uri();
    Mock::given(method("GET"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(session_body(&base)))
        .mount(&server)
        .await;
    server
}

fn method_args(body: &str, needle: &str) -> Value {
    let doc: Value = serde_json::from_str(body).expect("JMAP request body is JSON");
    doc.get("methodCalls")
        .and_then(|v| v.as_array())
        .and_then(|calls| {
            calls
                .iter()
                .find(|c| c.get(0).and_then(|n| n.as_str()) == Some(needle))
        })
        .and_then(|c| c.get(1))
        .cloned()
        .unwrap_or_else(|| panic!("request carries no {needle} method: {body}"))
}

async fn bodies_containing(server: &MockServer, needle: &str) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .filter(|b| b.contains(needle))
        .collect()
}

/// AUDIT.md §1: `EmailSubmission/set` MUST carry the caller's `identityId`;
/// without it Stalwart rejects the submission (`notCreated`, RFC 8621 §7.5).
#[tokio::test]
async fn submit_email_carries_identity_id_from_identity_get() {
    let server = spawn_stub().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Mailbox/query\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Mailbox/query", {
                    "accountId": "a",
                    "ids": ["drafts-1", "sent-1"],
                    "total": 2
                }, "mq0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Mailbox/get\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Mailbox/get", {
                    "accountId": "a",
                    "state": "m1",
                    "list": [
                        {"id": "drafts-1", "name": "Drafts", "role": "drafts"},
                        {"id": "sent-1", "name": "Sent", "role": "sent"}
                    ]
                }, "mg0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Identity/get\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Identity/get", {
                    "accountId": "a",
                    "state": "i1",
                    "list": [{
                        "id": "identity-1",
                        "name": "Sender",
                        "email": "u@example.com",
                        "replyTo": null,
                        "bcc": null,
                        "textSignature": "",
                        "htmlSignature": "",
                        "mayDelete": false
                    }]
                }, "ig0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"EmailSubmission/set\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Email/set", {
                    "accountId": "a",
                    "created": {"e0": {"id": "email-1"}}
                }, "ec1"],
                ["EmailSubmission/set", {
                    "accountId": "a",
                    "created": {"s0": {"id": "sub-1"}}
                }, "ess0"]
            ]
        })))
        .mount(&server)
        .await;

    let client = JmapClient::new(&server.uri()).unwrap();
    let password = SecretString::from("pw");
    let to = vec!["recipient@example.com".to_string()];
    let id = client
        .submit_email(SubmitEmailParams {
            account_id: "a",
            from: "u@example.com",
            to: &to,
            cc: &[],
            bcc: &[],
            subject: "contract",
            text_body: "hello",
            html_body: None,
            in_reply_to: None,
            references: None,
            username: "u@example.com",
            password: &password,
        })
        .await
        .expect("submission must succeed against the v1.1.0 contract");
    assert_eq!(id, "email-1");

    let submissions = bodies_containing(&server, "\"EmailSubmission/set\"").await;
    assert_eq!(submissions.len(), 1, "one submission batch expected");
    let args = method_args(&submissions[0], "EmailSubmission/set");
    assert_eq!(
        args.get("create")
            .and_then(|c| c.get("s0"))
            .and_then(|c| c.get("identityId"))
            .and_then(|v| v.as_str()),
        Some("identity-1"),
        "EmailSubmission/set must reference the resolved identity: {args}"
    );
    assert_eq!(args.get("accountId").and_then(|v| v.as_str()), Some("a"));
}

/// AUDIT.md §3/§4: OOF is the `VacationResponse` singleton, patched by id.
#[tokio::test]
async fn vacation_response_set_patches_the_singleton() {
    let server = spawn_stub().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"VacationResponse/set\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["VacationResponse/set", {
                    "accountId": "a",
                    "updated": {"singleton": null}
                }, "vs0"]
            ]
        })))
        .mount(&server)
        .await;

    let client = JmapClient::new(&server.uri()).unwrap();
    let password = SecretString::from("pw");
    let settings = VacationResponse {
        is_enabled: true,
        from_date: Some("2026-01-01T00:00:00Z".to_string()),
        to_date: Some("2026-01-05T00:00:00Z".to_string()),
        subject: Some("Out of Office".to_string()),
        text_body: Some("Away".to_string()),
        html_body: None,
    };
    client
        .set_vacation_response("a", &settings, "u@example.com", &password)
        .await
        .expect("VacationResponse/set must succeed");

    let bodies = bodies_containing(&server, "\"VacationResponse/set\"").await;
    let args = method_args(&bodies[0], "VacationResponse/set");
    let patch = args
        .get("update")
        .and_then(|u| u.get("singleton"))
        .expect("update must target the `singleton` id");
    assert_eq!(patch.get("isEnabled").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        patch.get("subject").and_then(|v| v.as_str()),
        Some("Out of Office")
    );
    assert!(
        args.get("create").is_none(),
        "the singleton must be UPDATED, never created"
    );
}

/// AUDIT.md §4: the Sieve script id is server-assigned, so the gateway must
/// list scripts with `SieveScript/get` (no `ids` argument) and set content via
/// `blobId` — never by treating the username as an id or sending a `script`
/// property.
#[tokio::test]
async fn set_sieve_script_uses_blob_id_and_server_assigned_ids() {
    let server = spawn_stub().await;
    Mock::given(method("POST"))
        .and(path("/upload/a"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "accountId": "a",
            "blobId": "blob-1",
            "type": "application/sieve",
            "size": 24
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"SieveScript/get\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["SieveScript/get", {
                    "accountId": "a",
                    "state": "sg1",
                    "list": [{"id": "scr-1", "name": "user", "isActive": true, "blobId": "blob-0"}]
                }, "sg0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"SieveScript/set\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["SieveScript/set", {"accountId": "a", "updated": {"scr-1": null}}, "ss0"]
            ]
        })))
        .mount(&server)
        .await;

    let client = JmapClient::new(&server.uri()).unwrap();
    let password = SecretString::from("pw");
    client
        .set_sieve_script("require [\"fileinto\"];\n", "u@example.com", &password)
        .await
        .expect("SieveScript/set must succeed");

    let gets = bodies_containing(&server, "\"SieveScript/get\"").await;
    let get_args = method_args(&gets[0], "SieveScript/get");
    assert!(
        get_args.get("ids").is_none(),
        "SieveScript/get must not request ids: script ids are server-assigned: {get_args}"
    );

    let sets = bodies_containing(&server, "\"SieveScript/set\"").await;
    let set_args = method_args(&sets[0], "SieveScript/set");
    assert!(
        set_args.get("script").is_none(),
        "SieveScript/set takes a blobId, not a `script` property: {set_args}"
    );
    assert_eq!(
        set_args
            .get("update")
            .and_then(|u| u.get("scr-1"))
            .and_then(|u| u.get("blobId"))
            .and_then(|v| v.as_str()),
        Some("blob-1"),
        "content must be attached via the uploaded blobId: {set_args}"
    );
    assert_eq!(
        set_args
            .get("onSuccessActivateScript")
            .and_then(|v| v.as_str()),
        Some("scr-1"),
        "the updated script must be activated so Stalwart evaluates it"
    );
}

/// AUDIT.md §4 read path: content comes from `Blob/get` `data:asText`.
#[tokio::test]
async fn get_sieve_script_reads_blob_text() {
    let server = spawn_stub().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"SieveScript/get\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["SieveScript/get", {
                    "accountId": "a",
                    "state": "sg1",
                    "list": [{"id": "scr-1", "name": "user", "isActive": true, "blobId": "blob-0"}]
                }, "sg0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Blob/get\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Blob/get", {
                    "accountId": "a",
                    "list": [{"id": "blob-0", "data:asText": "keep;\n"}]
                }, "bg0"]
            ]
        })))
        .mount(&server)
        .await;

    let client = JmapClient::new(&server.uri()).unwrap();
    let password = SecretString::from("pw");
    let script = client
        .get_sieve_script("u@example.com", &password)
        .await
        .expect("SieveScript/get must succeed");
    assert_eq!(script.as_deref(), Some("keep;\n"));

    let blobs = bodies_containing(&server, "\"Blob/get\"").await;
    let args = method_args(&blobs[0], "Blob/get");
    assert_eq!(
        args.get("ids").and_then(|v| v.as_array()).map(|a| a.len()),
        Some(1),
        "Blob/get must request the active script's blob"
    );
    assert!(
        args.get("properties")
            .and_then(|v| v.as_array())
            .map(|p| p.iter().any(|v| v.as_str() == Some("data:asText")))
            .unwrap_or(false),
        "Blob/get must ask for data:asText: {args}"
    );
    // RFC 9404: `Blob/get` requires the blob capability in `using`; Stalwart
    // rejects a request that omits it ("requires capability
    // urn:ietf:params:jmap:blob which is not present in the using property").
    let blob_request: Value =
        serde_json::from_str(&blobs[0]).expect("Blob/get request body is JSON");
    assert!(
        blob_request
            .get("using")
            .and_then(|v| v.as_array())
            .map(|u| u
                .iter()
                .any(|v| v.as_str() == Some("urn:ietf:params:jmap:blob")))
            .unwrap_or(false),
        "Blob/get must declare the blob capability in `using`: {blob_request}"
    );
}

// ---------------------------------------------------------------------------
// AUDIT.md §7: the gateway gates its batches and its in-flight request count on
// the limits the backend advertises in the JMAP session.
// ---------------------------------------------------------------------------

/// Build a stub whose session advertises custom core limits.
async fn spawn_limited_stub(core_limits: Value) -> MockServer {
    let server = MockServer::start().await;
    let base = server.uri();
    let mut body = session_body(&base);
    body["capabilities"]["urn:ietf:params:jmap:core"] = core_limits;
    Mock::given(method("GET"))
        .and(path("/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn api_call_rejects_a_batch_larger_than_max_method_calls() {
    let server = spawn_limited_stub(json!({"maxMethodCalls": 1})).await;
    let client = JmapClient::new(&server.uri()).unwrap();
    let password = SecretString::from("pw");
    let api_url = client
        .get_session("u@example.com", &password)
        .await
        .expect("session")
        .api_url
        .clone();
    let err = client
        .api_call(
            &api_url,
            &["urn:ietf:params:jmap:core"],
            vec![
                ("Mailbox/get", json!({"accountId": "a"}), "m0"),
                ("Mailbox/get", json!({"accountId": "a"}), "m1"),
            ],
            "u@example.com",
            &password,
        )
        .await
        .expect_err("a 2-call batch must be refused when maxMethodCalls is 1");
    assert!(
        format!("{err}").contains("maxMethodCalls"),
        "the error must name the limit: {err}"
    );
}

#[tokio::test]
async fn api_call_rejects_a_body_larger_than_max_size_request() {
    let server = spawn_limited_stub(json!({"maxSizeRequest": 64})).await;
    let client = JmapClient::new(&server.uri()).unwrap();
    let password = SecretString::from("pw");
    let api_url = client
        .get_session("u@example.com", &password)
        .await
        .expect("session")
        .api_url
        .clone();
    let err = client
        .api_call(
            &api_url,
            &["urn:ietf:params:jmap:core"],
            vec![(
                "Mailbox/get",
                json!({"accountId": "a", "properties": ["x".repeat(200)]}),
                "m0",
            )],
            "u@example.com",
            &password,
        )
        .await
        .expect_err("an oversized body must be refused");
    assert!(
        err.downcast_ref::<exchange_gateway::jmap::MessageTooLarge>()
            .is_some(),
        "the failure must be the typed MessageTooLarge: {err}"
    );
}

/// Arrival timestamps recorded by the concurrency probe responder.
#[derive(Clone, Default)]
struct ArrivalProbe(std::sync::Arc<std::sync::Mutex<Vec<std::time::Instant>>>);

impl ArrivalProbe {
    fn arrivals(&self) -> Vec<std::time::Instant> {
        self.0.lock().unwrap().clone()
    }
}

impl wiremock::Respond for ArrivalProbe {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        self.0.lock().unwrap().push(std::time::Instant::now());
        ResponseTemplate::new(200)
            .set_body_json(json!({
                "methodResponses": [
                    ["Mailbox/get", {"accountId": "a", "state": "m0", "list": []}, "m0"]
                ]
            }))
            .set_delay(std::time::Duration::from_millis(80))
    }
}

#[tokio::test]
async fn api_call_queues_beyond_the_concurrency_limit() {
    let server = spawn_stub().await;
    let probe = ArrivalProbe::default();
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(probe.clone())
        .mount(&server)
        .await;

    let client = JmapClient::new(&server.uri())
        .unwrap()
        .with_concurrency_limit(1);
    let password = SecretString::from("pw");
    let api_url = client
        .get_session("u@example.com", &password)
        .await
        .expect("session")
        .api_url
        .clone();

    let mut tasks = Vec::new();
    for i in 0..4 {
        let client = client.clone();
        let api_url = api_url.clone();
        let password = password.clone();
        tasks.push(tokio::spawn(async move {
            client
                .api_call(
                    &api_url,
                    &["urn:ietf:params:jmap:core"],
                    vec![(
                        "Mailbox/get",
                        json!({"accountId": "a", "properties": [format!("p{i}")]}),
                        "m0",
                    )],
                    "u@example.com",
                    &password,
                )
                .await
                .expect("queued call succeeds");
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }

    let mut arrivals = probe.arrivals();
    arrivals.sort();
    assert_eq!(arrivals.len(), 4, "all four calls must reach the backend");
    let gaps: Vec<u128> = arrivals
        .windows(2)
        .map(|w| w[1].duration_since(w[0]).as_millis())
        .collect();
    assert!(
        gaps.iter().all(|gap| *gap >= 40),
        "with a limit of 1 the stub delay must serialize the requests; gaps were {gaps:?}"
    );
}

// ---------------------------------------------------------------------------
// AUDIT.md §8: attachment/S-MIME sends go through JMAP raw-MIME submission
// (`Blob/upload` → `Email/import` → `EmailSubmission/set`), and a send the
// client did not ask to keep is removed after the server confirms it.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn submit_raw_mime_uses_blob_import_submission_and_drops_unsaved_copy() {
    let server = spawn_stub().await;
    Mock::given(method("POST"))
        .and(path("/upload/a"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "accountId": "a",
            "blobId": "blob-raw",
            "type": "message/rfc822",
            "size": 42
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Identity/get\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Identity/get", {
                    "accountId": "a",
                    "list": [{"id": "identity-1", "email": "u@example.com"}]
                }, "ig0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Mailbox/query\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Mailbox/query", {"accountId": "a", "ids": ["drafts-1", "sent-1"], "total": 2}, "mq0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Mailbox/get\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Mailbox/get", {
                    "accountId": "a",
                    "state": "m1",
                    "list": [
                        {"id": "drafts-1", "name": "Drafts", "role": "drafts"},
                        {"id": "sent-1", "name": "Sent", "role": "sent"}
                    ]
                }, "mg0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"Email/import\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Email/import", {
                    "accountId": "a",
                    "created": {"i0": {"id": "email-raw", "blobId": "blob-raw", "threadId": "t1", "size": 42}}
                }, "ei0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"EmailSubmission/set\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["EmailSubmission/set", {"accountId": "a", "created": {"s0": {"id": "sub-1"}}}, "ess0"]
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("\"destroy\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "methodResponses": [
                ["Email/set", {"accountId": "a", "destroyed": ["email-raw"]}, "es1"]
            ]
        })))
        .mount(&server)
        .await;

    let client = JmapClient::new(&server.uri()).unwrap();
    let password = SecretString::from("pw");
    let id = client
        .submit_raw_mime(
            "a",
            b"From: u@example.com\r\nTo: v@example.com\r\nSubject: s\r\n\r\nbody",
            "u@example.com",
            &["v@example.com".to_string()],
            &[],
            &[],
            false,
            "u@example.com",
            &password,
        )
        .await
        .expect("raw-MIME submission must succeed");
    assert_eq!(id, "email-raw");

    let submissions = bodies_containing(&server, "\"EmailSubmission/set\"").await;
    let args = method_args(&submissions[0], "EmailSubmission/set");
    assert_eq!(
        args.get("create")
            .and_then(|c| c.get("s0"))
            .and_then(|c| c.get("identityId"))
            .and_then(|v| v.as_str()),
        Some("identity-1"),
        "the raw-MIME submission must carry the resolved identity: {args}"
    );
    assert_eq!(
        args.get("create")
            .and_then(|c| c.get("s0"))
            .and_then(|c| c.get("emailId"))
            .and_then(|v| v.as_str()),
        Some("email-raw"),
        "the submission must reference the imported email: {args}"
    );

    let destroys = bodies_containing(&server, "\"destroy\"").await;
    assert_eq!(
        destroys.len(),
        1,
        "a send the client did not ask to keep must be removed exactly once"
    );
    assert!(
        destroys[0].contains("\"email-raw\""),
        "the Sent copy of the unsaved send must be destroyed: {}",
        destroys[0]
    );
}
