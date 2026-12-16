//! Junk-parameter sweep for the Autodiscover surface (ADDITIONAL_TESTS A7).
//!
//! Autodiscover is unauthenticated in every real deployment: the client POSTs
//! a request body, a host, and an email before any credential is checked. Every
//! byte of that input is attacker-controlled. The invariant is the AGENTS.md
//! "never crash" contract plus one wire-shape rule: a successful XML answer
//! MUST be a well-formed document (so a strict client never sees a torn
//! response) and a JSON answer MUST be valid JSON.
//!
//! The sweep drives the *pure* handlers directly (no network), so it is cheap
//! and deterministic.

use super::{
    AuthAdvert, AutodiscoverXmlRequest, ResponseSchema, detect_response_schema,
    extract_email_from_body_xml, handle_autodiscover_json, handle_autodiscover_soap,
    handle_autodiscover_xml, is_mobilesync_schema,
};

/// A deterministic corpus of hostile strings: empty, whitespace, control
/// characters, NUL, XML metacharacters, entity/DTD tricks, deep nesting,
/// truncation, and large blobs.
fn junk_corpus() -> Vec<String> {
    let mut corpus = vec![
        String::new(),
        " ".to_string(),
        "\0".to_string(),
        "\0\0\0".to_string(),
        "\u{feff}".to_string(),
        "\u{fffd}".to_string(),
        "not xml at all".to_string(),
        "<".to_string(),
        ">".to_string(),
        "</".to_string(),
        "<Autodiscover>".to_string(),
        "<Autodiscover></Autodiscover>".to_string(),
        "<Autodiscover><Request><EMailAddress>a@b</EMailAddress></Request></Autodiscover>"
            .to_string(),
        "<!DOCTYPE x [<!ENTITY a \"aaaa\">]><x>&a;&a;&a;</x>".to_string(),
        "<?xml version=\"1.0\"?><a><![CDATA[<script>]]></a>".to_string(),
        "<a b=\"".to_string(),
        "\u{1}\u{2}\u{3}\u{4}\u{5}".to_string(),
        "<EMailAddress>no-at-sign</EMailAddress>".to_string(),
        "<EMailAddress>@</EMailAddress>".to_string(),
        "<EMailAddress>a@b@c</EMailAddress>".to_string(),
        format!("<a>{}</a>", "<b>".repeat(512)),
        format!("<a>{}</a>", "</b>".repeat(512)),
        "A".repeat(64 * 1024),
        format!("<a b=\"{}\"/>", "c".repeat(64 * 1024)),
        "<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>".to_string(),
        "<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>".to_string(),
    ];
    // A deterministic pseudo-random byte stream rendered lossily, so the
    // handlers see arbitrary scalar values without the test needing bytes.
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut noise = String::with_capacity(4096);
    for _ in 0..4096 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        noise.push(char::from_u32((state >> 33) as u32 % 0x110000).unwrap_or('\u{fffd}'));
    }
    corpus.push(noise);
    corpus
}

fn assert_xml_document(body: &str) {
    roxmltree::Document::parse(body)
        .unwrap_or_else(|e| panic!("autodiscover answered malformed XML ({e}): {body:?}"));
}

#[test]
fn detect_response_schema_survives_junk() {
    for body in junk_corpus() {
        let schema = detect_response_schema(&body);
        assert!(matches!(
            schema,
            ResponseSchema::Outlook | ResponseSchema::MobileSync
        ));
        // `is_mobilesync_schema` must agree with the dispatcher's decision.
        assert_eq!(
            is_mobilesync_schema(&body),
            schema == ResponseSchema::MobileSync
        );
    }
}

#[test]
fn extract_email_from_junk_only_returns_addresses_with_at_sign() {
    for body in junk_corpus() {
        if let Some(email) = extract_email_from_body_xml(&body) {
            assert!(
                email.contains('@'),
                "extracted an email without '@' from {body:?}: {email:?}"
            );
        }
    }
}

#[test]
fn xml_handler_always_answers_a_well_formed_document() {
    let hosts = [
        "mail.example.com",
        "",
        " ",
        "a b",
        "evil.example.com/<script>",
        &"h".repeat(4096),
    ];
    for host in hosts {
        for body in junk_corpus() {
            let req = AutodiscoverXmlRequest {
                host,
                body: &body,
                email: "user@example.com",
                accept_language: None,
                mail_host: host,
                include_imap_smtp: true,
                include_mapi_http: true,
                auth_advert: &AuthAdvert::Basic,
                mobilesync_display_name: "User",
            };
            let (_status, _headers, rendered) = handle_autodiscover_xml(&req);
            assert_xml_document(&rendered);
        }
    }
}

#[test]
fn soap_handler_always_answers_a_well_formed_document() {
    for host in ["mail.example.com", "", "<x>", &"h".repeat(4096)] {
        for body in junk_corpus() {
            let (_status, _headers, rendered) = handle_autodiscover_soap(host, &body);
            assert_xml_document(&rendered);
        }
    }
}

#[test]
fn json_handler_always_answers_valid_json() {
    let protocols = [
        None,
        Some(""),
        Some("ActiveSync"),
        Some("Ews"),
        Some("AutodiscoverV1"),
        Some("Rest"),
        Some("<script>"),
        Some(&"p".repeat(4096)),
    ];
    for host in ["mail.example.com", "", "<x>"] {
        for protocol in protocols {
            for email in [None, Some(""), Some("a@b"), Some("<x>")] {
                let (status, _headers, body) = handle_autodiscover_json(host, protocol, email);
                assert!(
                    status.is_success() || status.is_client_error(),
                    "unexpected status {status} for protocol {protocol:?}"
                );
                let parsed: serde_json::Value = serde_json::from_str(&body)
                    .unwrap_or_else(|e| panic!("autodiscover JSON malformed ({e}): {body:?}"));
                assert!(parsed.is_object(), "JSON answer is not an object: {body:?}");
            }
        }
    }
}

#[test]
fn mobilesync_display_name_is_escaped_not_injected() {
    // A hostile display name must never break out of its element.
    let body = "<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/mobilesync/responseschema/2006</AcceptableResponseSchema>";
    let req = AutodiscoverXmlRequest {
        host: "mail.example.com",
        body,
        email: "user@example.com",
        accept_language: Some("<script>"),
        mail_host: "mail.example.com",
        include_imap_smtp: true,
        include_mapi_http: true,
        auth_advert: &AuthAdvert::Basic,
        mobilesync_display_name: "</DisplayName><script>alert(1)</script>",
    };
    let (_status, _headers, rendered) = handle_autodiscover_xml(&req);
    assert_xml_document(&rendered);
    assert!(
        !rendered.contains("<script>"),
        "display name escaped the element: {rendered}"
    );
}
