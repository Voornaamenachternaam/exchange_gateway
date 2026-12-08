use super::{CarddavClient, Client};

#[test]
fn test_sanitize_base_url_removes_creds() {
    let input = "http://user:pass@example.com/dav/card/";
    let out = CarddavClient::sanitize_base_url(input);
    assert!(!out.contains("@"));
    assert!(out.starts_with("http://example.com/"));
}

#[test]
fn derive_base_from_caldav_maps_dav_root_to_dav_card() {
    assert_eq!(
        CarddavClient::derive_base_from_caldav("http://stalwart:8080/dav"),
        "http://stalwart:8080/dav/card"
    );
    assert_eq!(
        CarddavClient::derive_base_from_caldav("http://stalwart:8080/dav/"),
        "http://stalwart:8080/dav/card"
    );
}

#[test]
fn derive_base_from_caldav_strips_calendar_subpath() {
    assert_eq!(
        CarddavClient::derive_base_from_caldav("http://stalwart:8080/dav/cal"),
        "http://stalwart:8080/dav/card"
    );
}

#[test]
fn derive_base_from_caldav_ignores_host_containing_dav() {
    // A host literally named `dav…` must not be mistaken for the DAV root.
    assert_eq!(
        CarddavClient::derive_base_from_caldav("https://dav.example.com/caldav"),
        "https://dav.example.com/caldav/card"
    );
    assert_eq!(
        CarddavClient::derive_base_from_caldav("https://dav.example.com/dav"),
        "https://dav.example.com/dav/card"
    );
}

#[test]
fn from_caldav_base_sets_dav_card_root() {
    let client =
        CarddavClient::from_caldav_base("http://stalwart:8080/dav/").expect("carddav client");
    assert_eq!(client.base, "http://stalwart:8080/dav/card");
}

/// A per-member error must NOT be reported as a clean listing (the caller
/// would answer "no photo"): the whole listing is unusable, while a member
/// the server reports GONE is legitimately dropped.
#[tokio::test]
async fn list_contact_hrefs_fails_closed_on_member_errors() {
    // A member whose PROPSTAT carries the status (a property outcome).
    let member = |href: &str, status: &str| {
        format!(
            "<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:getetag>\"1\"</D:getetag></D:prop><D:status>HTTP/1.1 {status}</D:status></D:propstat></D:response>"
        )
    };
    // A member whose RESOURCE status is a direct child of <response>
    // (RFC 4918 §13.1.2 — the resource itself is gone).
    let resource = |href: &str, status: &str| {
        format!(
            "<D:response><D:href>{href}</D:href><D:status>HTTP/1.1 {status}</D:status></D:response>"
        )
    };
    let listing = |members: &[String]| {
        format!(
            "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">{}</D:multistatus>",
            members.join("")
        )
    };
    let server = wiremock::MockServer::start().await;
    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
    };

    // Healthy listing with: a live member, a RESOURCE-level GONE member
    // (dropped), and a member whose getetag PROPSTAT is 404 (a missing
    // property, NOT a gone contact — its href must survive).
    wiremock::Mock::given(wiremock::matchers::method("REPORT"))
        .and(wiremock::matchers::body_string_contains("<C:filter/>"))
        .respond_with(
            wiremock::ResponseTemplate::new(207).set_body_string(listing(&[
                member("/dav/card/u/a.vcf", "200 OK"),
                resource("/dav/card/u/gone.vcf", "404 Not Found"),
                member("/dav/card/u/no-etag.vcf", "404 Not Found"),
            ])),
        )
        .mount(&server)
        .await;
    assert_eq!(
        client
            .list_contact_hrefs("u@example.com", "p")
            .await
            .unwrap(),
        Some(vec![
            "/dav/card/u/a.vcf".to_string(),
            "/dav/card/u/no-etag.vcf".to_string(),
        ]),
        "a propstat 404 is a missing property, not resource absence"
    );

    // A member the server could not answer makes the listing unusable.
    server.reset().await;
    wiremock::Mock::given(wiremock::matchers::method("REPORT"))
        .respond_with(
            wiremock::ResponseTemplate::new(207).set_body_string(listing(&[
                member("/dav/card/u/a.vcf", "200 OK"),
                member("/dav/card/u/b.vcf", "503 Service Unavailable"),
            ])),
        )
        .mount(&server)
        .await;
    assert_eq!(
        client
            .list_contact_hrefs("u@example.com", "p")
            .await
            .unwrap(),
        None,
        "a member error must not read as a clean listing"
    );

    // A COLLECTION-level error (RFC 6352 §8.6.2 truncated multistatus, the
    // href ending in '/') must also make the listing unusable: skipping the
    // collection href before checking its status would report the partial
    // member list as complete.
    server.reset().await;
    wiremock::Mock::given(wiremock::matchers::method("REPORT"))
        .respond_with(
            wiremock::ResponseTemplate::new(207).set_body_string(listing(&[
                member("/dav/card/u/", "507 Insufficient Storage"),
                member("/dav/card/u/a.vcf", "200 OK"),
            ])),
        )
        .mount(&server)
        .await;
    assert_eq!(
        client
            .list_contact_hrefs("u@example.com", "p")
            .await
            .unwrap(),
        None,
        "a collection-level error must not read as a complete listing"
    );
}

#[test]
fn addressbook_home_matches_stalwart_layout() {
    let client = CarddavClient {
        base: "http://stalwart:8080/dav/card".to_string(),
        client: Client::new(),
    };
    assert_eq!(
        client.addressbook_home("testuser@redacted.com"),
        "http://stalwart:8080/dav/card/testuser@redacted.com/"
    );
}

/// A backend-supplied href is resolved and then carries the user's Basic
/// credentials, so only relative paths and same-origin absolute references
/// may be followed; an off-origin reference (or embedded userinfo) is
/// rejected before any request is made.
#[tokio::test]
async fn get_contact_rejects_off_origin_hrefs() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("BEGIN:VCARD"))
        .mount(&server)
        .await;
    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
    };

    let (body, _) = client
        .get_contact("u@example.com", "p", "/dav/card/u/a.vcf")
        .await
        .expect("relative href resolves on-origin");
    assert_eq!(body, "BEGIN:VCARD");

    let absolute = format!("{}/dav/card/u/a.vcf", server.uri());
    client
        .get_contact("u@example.com", "p", &absolute)
        .await
        .expect("same-origin absolute href is allowed");

    for href in [
        "http://evil.example/dav/card/u/a.vcf",
        "https://evil.example/dav/card/u/a.vcf",
        "http://user:pass@evil.example/dav/card/u/a.vcf",
    ] {
        assert!(
            client
                .get_contact("u@example.com", "p", href)
                .await
                .is_err(),
            "off-origin href {href} must be rejected"
        );
    }
}
