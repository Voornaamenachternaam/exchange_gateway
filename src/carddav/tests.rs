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
        CarddavClient::from_caldav_base("http://stalwart:8080/dav/", 4096).expect("carddav client");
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
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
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
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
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
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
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

/// ROADMAP item 18: a CardDAV listing is backend-authored and can carry every
/// vCard (inline photos included), so it is bounded BEFORE decode. The
/// pre-item-14 code called `Response::text()`, which buffers whatever the
/// server sends.
///
/// The ceiling is per BODY, and an oversized `addressbook-query` REPORT now
/// degrades to the per-resource fallback (every individual card may still fit
/// its own, larger single-resource ceiling), so the typed refusal is pinned on
/// the PROPFIND the fallback reads: the listing cannot be read past the cap and
/// then parsed.
#[tokio::test]
async fn oversized_listing_body_is_refused_before_parse() {
    use wiremock::matchers::method;

    const CAP: usize = 512;
    let server = wiremock::MockServer::start().await;
    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: CAP,
    };
    // The multiget REPORT is unsupported, forcing the PROPFIND fallback.
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    // Valid XML, but past the ceiling: the refusal must come from the size
    // guard, not from a parse error, or the guard is not what protects the
    // allocation.
    let mut body = String::from("<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">");
    body.push_str(&" ".repeat(CAP + 1));
    body.push_str("</D:multistatus>");
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(body))
        .mount(&server)
        .await;

    let err = client
        .list_contacts("u", "p", None)
        .await
        .expect_err("an oversized multistatus must be refused");
    // The refusal is the TYPED bound (shared with CalDAV), not a generic error,
    // so a caller can tell a ceiling from a transport failure by downcasting.
    let typed = err
        .downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
        .expect("the refusal must be the typed CalDavBodyTooLarge");
    assert_eq!(typed.limit, CAP);
    let message = format!("{err:#}");
    assert!(
        message.contains("ceiling"),
        "expected the size-guard error, got: {message}"
    );
}

/// Control: a normal multistatus still parses, so the ceiling is a bound and
/// not a blanket refusal.
#[tokio::test]
async fn carddav_body_within_the_ceiling_still_parses() {
    let server = wiremock::MockServer::start().await;
    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let body = "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:carddav\">\
        <D:response><D:href>/dav/card/u/a.vcf</D:href>\
        <D:propstat><D:prop><D:getetag>\"1\"</D:getetag>\
        <C:address-data>BEGIN:VCARD&#13;&#10;FN:A&#13;&#10;END:VCARD</C:address-data>\
        </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>";
    wiremock::Mock::given(wiremock::matchers::method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(body))
        .mount(&server)
        .await;

    let (contacts, _token) = client
        .list_contacts("u@example.com", "p", None)
        .await
        .expect("a normal multistatus must parse");
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].href, "/dav/card/u/a.vcf");
}

/// The reader's ceiling is `>`, not `>=`, and the same boundary holds for a
/// CHUNKED body (no `Content-Length`, so the streaming accumulator is the only
/// guard). Mutation caught: `>=`, or a partial final chunk rounded up.
#[tokio::test]
async fn carddav_reader_boundary_is_exact_for_declared_and_chunked_bodies() {
    use axum::routing::get;

    const LIMIT: usize = 32;

    async fn declared(
        axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    ) -> String {
        "x".repeat(q.get("n").and_then(|v| v.parse().ok()).unwrap_or(0))
    }

    async fn chunked(
        axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let n: usize = q.get("n").and_then(|v| v.parse().ok()).unwrap_or(0);
        let chunks = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
            axum::body::Bytes::from(vec![b'x'; n]),
        )]);
        axum::body::Body::from_stream(chunks).into_response()
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let port = listener.local_addr().expect("addr").port();
    let app = axum::Router::new()
        .route("/declared", get(declared))
        .route("/chunked", get(chunked));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stub");
    });

    for path in ["/declared", "/chunked"] {
        for (size, served) in [(LIMIT, true), (LIMIT + 1, false)] {
            let resp = reqwest::Client::new()
                .get(format!("http://127.0.0.1:{port}{path}?n={size}"))
                .send()
                .await
                .expect("stub response");
            let outcome = super::read_body_capped_to(resp, LIMIT).await;
            if served {
                assert_eq!(
                    outcome.expect("a body at the ceiling must be read").len(),
                    LIMIT,
                    "{path}: a body at the ceiling must be read whole"
                );
            } else {
                let err = outcome.expect_err("one byte past the ceiling must be refused");
                assert!(
                    err.downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
                        .is_some(),
                    "{path}: expected the typed CalDavBodyTooLarge, got: {err}"
                );
            }
        }
    }
}

/// The per-resource GET fallback must FAIL CLOSED when one vCard's body cannot
/// be read: a successful listing that omits the contact makes the EAS diff
/// report it as deleted. Mutation caught: the old
/// `read_body_capped(resp).await.ok()` that silently dropped the contact.
#[tokio::test]
async fn fallback_listing_propagates_an_unreadable_vcard_body() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    // PROPFIND lists two resources (the fallback path is forced by making the
    // multiget REPORT unsupported).
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat></D:response>
        <D:response><D:href>b.vcf</D:href><D:propstat><D:prop><D:getetag>"2"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_string("BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n"),
        )
        .mount(&server)
        .await;
    // The second vCard is past the SINGLE-RESOURCE ceiling, which is far below
    // the 32 MiB listing ceiling. Mutation caught: reading the GET under the
    // listing reader would accept this body (a supported 25 MiB photo needs
    // more than 32 MiB once base64-inflated and folded).
    const RESOURCE_CAP: usize = 64;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/b.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_string("x".repeat(RESOURCE_CAP + 1)),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: RESOURCE_CAP,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let err = client
        .list_contacts("u", "p", None)
        .await
        .expect_err("an unreadable vCard must fail the whole listing, not omit the contact");
    let typed = err
        .downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
        .expect("the typed bound must survive the context wrapper");
    assert_eq!(
        typed.limit, RESOURCE_CAP,
        "the GET must be read under the single-resource cap"
    );
}

/// Control: the same fallback listing succeeds when every vCard is readable, so
/// the fail-closed rule is not a blanket refusal.
#[tokio::test]
async fn fallback_listing_succeeds_when_every_vcard_is_readable() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_string("BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n"),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let (contacts, _token) = client
        .list_contacts("u", "p", None)
        .await
        .expect("a readable fallback listing must succeed");
    assert_eq!(contacts.len(), 1);
    assert!(contacts[0].vcard.contains("FN:A"));
}

/// A secondary multiget REPORT that omits one member's `<address-data>` must
/// NOT drop that member from a successful listing: the missing href is fetched
/// individually, and its body is paired with the ETag from that SAME GET (not
/// the earlier PROPFIND ETag). Mutation caught: returning the multiget's
/// contacts without reconciling against the PROPFIND inventory, which makes the
/// EAS diff report a live contact as deleted; and reusing the PROPFIND ETag
/// beside a GET body, which lets the next diff suppress a real change.
#[tokio::test]
async fn fallback_listing_fetches_members_the_multiget_report_omits() {
    use wiremock::matchers::{body_string_contains, method, path};

    let server = wiremock::MockServer::start().await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"propfind-a"</D:getetag></D:prop></D:propstat></D:response>
        <D:response><D:href>b.vcf</D:href><D:propstat><D:prop><D:getetag>"propfind-b"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    // The SECONDARY multiget REPORT (has the empty <C:filter/>) serves ONLY
    // a.vcf — b.vcf's <address-data> is omitted.
    let multiget = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"report-a"</D:getetag><C:address-data xmlns:C="urn:ietf:params:xml:ns:carddav">BEGIN:VCARD
FN:A
END:VCARD
</C:address-data></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("REPORT"))
        .and(body_string_contains("<C:filter/>"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(multiget))
        .mount(&server)
        .await;
    // The PRIMARY REPORT (no empty filter) is unsupported -> fallback.
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    // b.vcf is fetched individually and reports its OWN ETag.
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/b.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("ETag", "\"get-b\"")
                .set_body_string("BEGIN:VCARD\r\nFN:B\r\nEND:VCARD\r\n"),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let (contacts, _token) = client
        .list_contacts("u", "p", None)
        .await
        .expect("a fallback listing must not drop a member the multiget omitted");
    assert_eq!(
        contacts.len(),
        2,
        "every PROPFIND member must survive a partial multiget"
    );
    let b = contacts
        .iter()
        .find(|c| c.href == "b.vcf")
        .expect("the omitted member must be fetched individually");
    assert!(b.vcard.contains("FN:B"));
    assert_eq!(
        b.etag.as_deref(),
        Some("\"get-b\""),
        "the GET body must be paired with the GET's own ETag, not the PROPFIND one"
    );
}

/// The ceiling is `>`, not `>=`, and it is enforced on BOTH paths: the
/// `Content-Length` short-circuit and the streaming running total (a chunked
/// response carries no length). Removing either guard leaves a case red.
#[tokio::test]
async fn body_cap_boundary_is_exact_and_the_streaming_guard_is_live() {
    use axum::body::Body;
    use axum::routing::get;

    const LIMIT: usize = 1024;
    let exact = "x".repeat(LIMIT);
    let over = "y".repeat(LIMIT + 1);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new()
        .route(
            "/exact",
            get({
                let exact = exact.clone();
                move || {
                    let exact = exact.clone();
                    async move { exact }
                }
            }),
        )
        .route(
            "/over",
            get({
                let over = over.clone();
                move || {
                    let over = over.clone();
                    async move { over }
                }
            }),
        )
        .route(
            "/stream",
            get(move || async move {
                // No Content-Length: hyper frames this as chunked, so only the
                // streaming guard can refuse it.
                let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
                    vec![Ok(vec![b'z'; LIMIT / 2]), Ok(vec![b'z'; LIMIT / 2 + 1])];
                Body::from_stream(futures_util::stream::iter(chunks))
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let http = reqwest::Client::new();
    let ok = http
        .get(format!("{base}/exact"))
        .send()
        .await
        .expect("exact response");
    let body = super::read_body_capped_to(ok, LIMIT)
        .await
        .expect("exactly the ceiling is accepted");
    assert_eq!(body.len(), LIMIT);

    for path in ["/over", "/stream"] {
        let resp = http
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("response");
        let err = super::read_body_capped_to(resp, LIMIT)
            .await
            .expect_err("one byte past the ceiling must be refused");
        let typed = err
            .downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
            .expect("the refusal must be the typed CalDavBodyTooLarge");
        assert_eq!(typed.limit, LIMIT);
    }
}

/// The REPORT path's individual-GET fallback must FAIL CLOSED: a member whose
/// single-resource body is past the ceiling is not "absent". Dropping it would
/// make the EAS Contacts diff report a still-existing contact as deleted.
/// This drives `list_contacts` (the REPORT branch): the REPORT omits
/// `<address-data>` for `b.vcf`, forcing the per-resource GET for that member.
#[tokio::test]
async fn report_listing_propagates_an_oversized_individual_vcard() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    let report = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag>
        <C:address-data>BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A\r\nEND:VCARD\r\n</C:address-data>
        </D:prop></D:propstat></D:response>
        <D:response><D:href>b.vcf</D:href><D:propstat><D:prop><D:getetag>"2"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(report))
        .mount(&server)
        .await;
    const RESOURCE_CAP: usize = 64;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/b.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_string("x".repeat(RESOURCE_CAP + 1)),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: RESOURCE_CAP,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let err = client
        .list_contacts("u", "p", None)
        .await
        .expect_err("an oversized member GET must fail the listing, not omit the contact");
    let typed = err
        .downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
        .expect("the typed bound must survive the context wrapper");
    assert_eq!(
        typed.limit, RESOURCE_CAP,
        "the member GET must be read under the single-resource cap"
    );
}

/// A 2xx GET with a BLANK body is a backend fault, not "the contact is
/// absent". Treating it as absent let `list_contacts_fallback` silently drop a
/// listed member from a SUCCESSFUL listing, which the EAS diff then reports as
/// a deletion. Mutation caught: the old `if vcard.trim().is_empty() { continue; }`.
#[tokio::test]
async fn fallback_listing_fails_on_a_blank_vcard_body() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    // The multiget REPORT is unsupported, forcing the per-resource GET path.
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(
            "  
",
        ))
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let err = client
        .list_contacts("u", "p", None)
        .await
        .expect_err("a blank vCard must fail the listing, not omit the contact");
    let message = format!("{err:#}");
    assert!(
        message.contains("empty vCard"),
        "the failure must name the blank body: {message}"
    );
}

/// The REPORT branch's per-member GET has the same rule: a blank body is not
/// "absent". Mutation caught: `Ok(Some((vcard, _))) if vcard.trim().is_empty()
/// => continue`, which reported a live contact as deleted.
#[tokio::test]
async fn report_listing_fails_on_a_blank_member_vcard() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    let report = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(report))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(""))
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let err = client
        .list_contacts("u", "p", None)
        .await
        .expect_err("a blank member vCard must fail the listing, not omit the contact");
    let message = format!("{err:#}");
    assert!(message.contains("empty vCard"), "{message}");
}

/// A SUCCESSFUL `addressbook-query` REPORT whose aggregate body exceeds the
/// listing ceiling must DEGRADE to PROPFIND + per-resource GETs, not fail the
/// collection forever while the backend keeps sending the same listing. Each
/// individual card is bounded by its own (larger) single-resource ceiling.
/// Mutation caught: propagating the typed refusal instead of falling back.
#[tokio::test]
async fn oversized_report_falls_back_to_per_resource_gets() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    const LISTING_CAP: usize = 256;
    // The aggregate listing is past the ceiling: one member plus padding.
    let oversized_report = format!(
        r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav"><D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat></D:response>{}</D:multistatus>"#,
        " ".repeat(LISTING_CAP)
    );
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(oversized_report))
        .mount(&server)
        .await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_string("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A\r\nEND:VCARD\r\n"),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: super::MAX_CARDDAV_BODY_BYTES,
        listing_body_cap: LISTING_CAP,
    };
    let (contacts, _token) = client
        .list_contacts("u", "p", None)
        .await
        .expect("an oversized aggregate REPORT must fall back, not fail the listing");
    assert_eq!(contacts.len(), 1);
    assert!(contacts[0].vcard.contains("FN:A"));
}

/// The declared-length guard must fire BEFORE the body arrives. Mutation
/// caught: removing the `Content-Length` short-circuit leaves a complete
/// oversized body to the running-total check, so a test that only serves a
/// complete body cannot see the guard go away. Here the response DECLARES a
/// length past the ceiling and then never sends its body: only the early guard
/// can answer, and it must do so within the deadline.
#[tokio::test]
async fn declared_over_cap_body_is_refused_before_the_body_arrives() {
    use axum::body::Body;
    use axum::routing::get;
    use futures_util::StreamExt;

    const LIMIT: usize = 64;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = axum::Router::new().route(
        "/stall",
        get(|| async {
            // Declares more than the ceiling, sends one byte, then stalls
            // forever: the running-total guard can never complete.
            let chunks: Vec<Result<Vec<u8>, std::io::Error>> = vec![Ok(vec![b'x'])];
            axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header(axum::http::header::CONTENT_LENGTH, (LIMIT + 1).to_string())
                .body(Body::from_stream(
                    futures_util::stream::iter(chunks).chain(futures_util::stream::pending()),
                ))
                .expect("stub response")
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::Client::new()
        .get(format!("{base}/stall"))
        .send()
        .await
        .expect("headers arrive");
    assert_eq!(
        resp.content_length(),
        Some(LIMIT as u64 + 1),
        "the stub must declare the oversized length"
    );
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        super::read_body_capped_to(resp, LIMIT),
    )
    .await
    .expect("the declared length must be refused without awaiting the body")
    .expect_err("a declared length past the ceiling is refused");
    let typed = err
        .downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
        .expect("the refusal must be the typed CalDavBodyTooLarge");
    assert_eq!(typed.limit, LIMIT);
}

/// A single-resource GET boundary is EXACT: a body of exactly the resource cap
/// is served, one byte past is refused with that cap. Mutation caught: reading
/// the GET under the listing ceiling (`>=`, or the wrong limit), which would
/// both accept an over-cap resource and report the wrong ceiling.
#[tokio::test]
async fn single_resource_get_boundary_is_exact() {
    use wiremock::matchers::{method, path};

    const RESOURCE_CAP: usize = 64;
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/exact.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_string("x".repeat(RESOURCE_CAP)),
        )
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/over.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_string("x".repeat(RESOURCE_CAP + 1)),
        )
        .mount(&server)
        .await;
    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: RESOURCE_CAP,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };

    let (exact, _etag) = client
        .get_contact("u", "p", "exact.vcf")
        .await
        .expect("a body at the resource cap is served");
    assert_eq!(exact.len(), RESOURCE_CAP);

    let err = client
        .get_contact("u", "p", "over.vcf")
        .await
        .expect_err("one byte past the resource cap is refused");
    let typed = err
        .downcast_ref::<crate::caldav::CalDavBodyTooLarge>()
        .expect("the typed bound is preserved");
    assert_eq!(typed.limit, RESOURCE_CAP);
}

/// The fallback's per-resource GET must resolve the REPORT/PROPFIND href the
/// way RFC 4918 §9.1 allows: a ROOT-RELATIVE path is absolute on the same
/// host, not a leaf appended to the addressbook home. Mutation caught: plain
/// concatenation (`{home}{href}`) requests `<home>/dav/card/u/a.vcf`, gets a
/// 404 and silently omits a live contact — which the EAS diff reports as
/// deleted on the device.
#[tokio::test]
async fn fallback_listing_resolves_a_root_relative_href() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>/dav/card/u/a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    // ONLY the resolved path is served; a concatenated path would 404.
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_string("BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n"),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: 4096,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let (contacts, _token) = client
        .list_contacts("u", "p", None)
        .await
        .expect("a root-relative href must resolve, not 404");
    assert_eq!(
        contacts.len(),
        1,
        "the live contact must not be dropped: {contacts:?}"
    );
    assert!(contacts[0].vcard.contains("FN:A"));
}

/// A PROPFIND multistatus that reports a per-member error (the collection-level
/// 507 of a TRUNCATED multistatus, RFC 6352 §8.6.2) must FAIL the fallback
/// listing: the individual GETs are driven by this inventory, so a silently
/// omitted member would vanish from a SUCCESSFUL listing and the EAS diff would
/// report it as deleted. Mutation caught: parsing only the responses that carry
/// `href`+`getetag`, which turns a backend failure into a shrunken listing.
#[tokio::test]
async fn fallback_listing_fails_closed_on_a_truncated_propfind() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
        <D:response><D:href>/dav/card/u/</D:href><D:status>HTTP/1.1 507 Insufficient Storage</D:status></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_string("BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n"),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: 4096,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let err = client
        .list_contacts("u", "p", None)
        .await
        .expect_err("a truncated PROPFIND inventory must fail the listing, not shrink it");
    assert!(
        format!("{err:#}").contains("incomplete"),
        "the refusal must name the incomplete inventory, got: {err:#}"
    );
}

/// Control for the truncated-inventory rule: a PROPFIND whose ONLY non-2xx
/// status is a resource-level 404 (the member vanished, RFC 9110 §15.5.5) is a
/// complete inventory of the survivors, so the listing succeeds.
#[tokio::test]
async fn fallback_listing_skips_a_resource_level_gone_member() {
    use wiremock::matchers::{method, path};

    let server = wiremock::MockServer::start().await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
        <D:response><D:href>gone.vcf</D:href><D:status>HTTP/1.1 404 Not Found</D:status></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_string("BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n"),
        )
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: 4096,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let (contacts, _token) = client
        .list_contacts("u", "p", None)
        .await
        .expect("a resource-level 404 is a complete inventory of the survivors");
    assert_eq!(contacts.len(), 1, "only the live member is listed");
    assert_eq!(contacts[0].href, "a.vcf");
}

/// The multiget REPORT and the PROPFIND may spell ONE resource differently
/// (`a.vcf` vs `/dav/card/u/a.vcf`, RFC 4918 §9.1). The fallback must recognise
/// them as the same member: otherwise it fetches the contact a second time and
/// returns it twice, and `contacts::contact_server_id` (a hash of the href)
/// hands the client two ServerIds for one contact. Mutation caught: comparing
/// raw href strings in `served`.
#[tokio::test]
async fn fallback_listing_matches_a_report_href_to_its_propfind_spelling() {
    use wiremock::matchers::{body_string_contains, method, path};

    let server = wiremock::MockServer::start().await;
    let propfind = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>a.vcf</D:href><D:propstat><D:prop><D:getetag>"propfind-a"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("PROPFIND"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(propfind))
        .mount(&server)
        .await;
    // The SECONDARY multiget serves the SAME resource under its absolute path.
    let multiget = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
        <D:response><D:href>/dav/card/u/a.vcf</D:href><D:propstat><D:prop><D:getetag>"report-a"</D:getetag><C:address-data xmlns:C="urn:ietf:params:xml:ns:carddav">BEGIN:VCARD
FN:A
END:VCARD
</C:address-data></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
        </D:multistatus>"#;
    wiremock::Mock::given(method("REPORT"))
        .and(body_string_contains("<C:filter/>"))
        .respond_with(wiremock::ResponseTemplate::new(207).set_body_string(multiget))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("REPORT"))
        .respond_with(wiremock::ResponseTemplate::new(400))
        .mount(&server)
        .await;
    // The individual GET must NOT happen: the member was already served.
    wiremock::Mock::given(method("GET"))
        .and(path("/dav/card/u/a.vcf"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let client = CarddavClient {
        base: format!("{}/dav/card", server.uri()),
        client: Client::new(),
        vcard_body_cap: 4096,
        listing_body_cap: super::MAX_CARDDAV_BODY_BYTES,
    };
    let (contacts, _token) = client
        .list_contacts("u", "p", None)
        .await
        .expect("the two spellings are ONE member");
    assert_eq!(
        contacts.len(),
        1,
        "one resource must not be listed twice: {contacts:?}"
    );
    assert_eq!(
        contacts[0].href, "/dav/card/u/a.vcf",
        "the REPORT's own spelling is preserved"
    );
}
