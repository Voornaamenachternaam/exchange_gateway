use super::{
    CaldavClient, CredentialCheck, body_has_multistatus_root, dav_status_code,
    multistatus_delete_confirmed, multistatus_displayname_ok, normalize_etag_to_internal,
    parse_calendar_collection_hrefs, parse_calendar_query_items, parse_etag_from_multistatus,
};

#[test]
fn test_format_etag_for_if_match_plain() {
    // Standard numeric etag from Stalwart PROPFIND (stripped of quotes by parser)
    assert_eq!(
        CaldavClient::format_etag_for_if_match("1419368738"),
        "\"1419368738\""
    );
}

#[test]
fn test_format_etag_for_if_match_hex() {
    // Hex etag as seen in MS-XWDCAL examples
    assert_eq!(
        CaldavClient::format_etag_for_if_match("1c5a707ee8157a47bfce2b746a3dba250000012c30ab"),
        "\"1c5a707ee8157a47bfce2b746a3dba250000012c30ab\""
    );
}

#[test]
fn test_format_etag_for_if_match_already_quoted() {
    // Idempotent: already-quoted strong etag → same output
    assert_eq!(
        CaldavClient::format_etag_for_if_match("\"1419368738\""),
        "\"1419368738\""
    );
}

#[test]
fn test_format_etag_for_if_match_weak_unquoted() {
    // Weak etag stored internally as W/1419368738 (after normalize_etag_to_internal)
    assert_eq!(
        CaldavClient::format_etag_for_if_match("W/1419368738"),
        "W/\"1419368738\""
    );
}

#[test]
fn test_format_etag_for_if_match_weak_already_quoted() {
    // Idempotent: W/"1419368738" (already quoted weak etag) → same output
    // This was the original bug: old code produced W/""1419368738""
    assert_eq!(
        CaldavClient::format_etag_for_if_match("W/\"1419368738\""),
        "W/\"1419368738\""
    );
}

#[test]
fn test_format_etag_for_if_match_empty() {
    // Empty etag (shouldn't happen, but be safe)
    assert_eq!(CaldavClient::format_etag_for_if_match(""), "\"\"");
}

#[test]
fn test_sanitize_base_url_removes_embedded_credentials() {
    let input = "http://user:pass@stalwart:8080/dav/";
    let out = CaldavClient::sanitize_base_url(input);
    assert!(!out.contains('@'), "userinfo must be stripped: {out}");
    assert_eq!(out, "http://stalwart:8080/dav/");
}

#[test]
fn test_sanitize_base_url_without_credentials_is_identity() {
    let input = "http://stalwart:8080/dav";
    assert_eq!(CaldavClient::sanitize_base_url(input), input);
}

#[test]
fn test_normalize_etag_to_internal_strong_quoted() {
    // Server returns: "1419368738"  →  internal: 1419368738
    assert_eq!(normalize_etag_to_internal("\"1419368738\""), "1419368738");
}

#[test]
fn test_normalize_etag_to_internal_strong_unquoted() {
    // Already unquoted: 1419368738  →  internal: 1419368738
    assert_eq!(normalize_etag_to_internal("1419368738"), "1419368738");
}

#[test]
fn test_normalize_etag_to_internal_weak_quoted() {
    // Server returns: W/"123"  →  internal: W/123
    // This was the original bug: trim_matches('"') on W/"123" produced W/"123
    assert_eq!(normalize_etag_to_internal("W/\"123\""), "W/123");
}

#[test]
fn test_normalize_etag_to_internal_weak_unquoted() {
    // Already normalized: W/123  →  internal: W/123
    assert_eq!(normalize_etag_to_internal("W/123"), "W/123");
}

#[test]
fn test_normalize_etag_to_internal_double_quoted() {
    // Edge case: W/""123""  →  internal: W/123
    assert_eq!(normalize_etag_to_internal("W/\"\"123\"\""), "W/123");
}

#[test]
fn test_parse_etag_and_format_roundtrip() {
    // Simulate full roundtrip: PROPFIND XML → parse → format for If-Match
    let propfind_response = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/cal/user/default/event.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"1419368738"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let parsed = parse_etag_from_multistatus(propfind_response).unwrap();
    assert_eq!(parsed, "1419368738"); // Internal: unquoted
    let if_match_value = CaldavClient::format_etag_for_if_match(&parsed);
    assert_eq!(if_match_value, "\"1419368738\""); // If-Match: RFC 7232 quoted
}

#[test]
fn test_parse_etag_with_quotes_and_format_roundtrip() {
    // Stalwart sometimes returns hex etags with inner quotes in PROPFIND
    let propfind_response = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/cal/user/default/event.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"1c5a707ee8157a47bfce2b746a3dba250000012c30ab"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let parsed = parse_etag_from_multistatus(propfind_response).unwrap();
    assert_eq!(parsed, "1c5a707ee8157a47bfce2b746a3dba250000012c30ab");
    let if_match_value = CaldavClient::format_etag_for_if_match(&parsed);
    assert_eq!(
        if_match_value,
        "\"1c5a707ee8157a47bfce2b746a3dba250000012c30ab\""
    );
}

#[test]
fn test_parse_weak_etag_and_format_roundtrip() {
    // Weak etag roundtrip: PROPFIND returns W/"123" → parse → format for If-Match
    let propfind_response = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/cal/user/default/event.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>W/"abc123"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let parsed = parse_etag_from_multistatus(propfind_response).unwrap();
    assert_eq!(parsed, "W/abc123"); // Internal: W/ prefix + bare opaque-tag
    let if_match_value = CaldavClient::format_etag_for_if_match(&parsed);
    assert_eq!(if_match_value, "W/\"abc123\""); // If-Match: RFC 7232 weak format
}

#[test]
fn test_is_synthetic_etag_detects_weak() {
    // Weak etags should be treated as synthetic (not usable in If-Match)
    assert!(CaldavClient::is_synthetic_etag("W/123"));
    assert!(CaldavClient::is_synthetic_etag("W/\"123\""));
}

#[test]
fn test_is_synthetic_etag_detects_gateway_prefix() {
    // Gateway-generated etags should be treated as synthetic
    assert!(CaldavClient::is_synthetic_etag("sgw-abc123"));
}

#[test]
fn test_is_synthetic_etag_allows_strong() {
    // Strong server-issued etags should NOT be treated as synthetic
    assert!(!CaldavClient::is_synthetic_etag("1419368738"));
    assert!(!CaldavClient::is_synthetic_etag(
        "1c5a707ee8157a47bfce2b746a3dba250000012c30ab"
    ));
}

#[test]
fn test_format_etag_idempotency_all_forms() {
    // Regardless of input format, output must be the same (idempotent)
    let expected_strong = "\"1419368738\"";
    assert_eq!(
        CaldavClient::format_etag_for_if_match("1419368738"),
        expected_strong
    );
    assert_eq!(
        CaldavClient::format_etag_for_if_match("\"1419368738\""),
        expected_strong
    );

    let expected_weak = "W/\"1419368738\"";
    assert_eq!(
        CaldavClient::format_etag_for_if_match("W/1419368738"),
        expected_weak
    );
    assert_eq!(
        CaldavClient::format_etag_for_if_match("W/\"1419368738\""),
        expected_weak
    );
}

#[test]
fn parse_calendar_query_decodes_href_xml_references() {
    // A literal `&` in a resource name arrives XML-escaped; the parser
    // must decode it wherever it collects text, or the href no longer
    // matches the mirror's caldav_href and reconcile tombstones the row.
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/u/Tasks/a&amp;b.ics</D:href>
    <D:propstat>
      <D:prop>
        <D:getetag>"e1"</D:getetag>
        <C:calendar-data>BEGIN:VCALENDAR
BEGIN:VTODO
UID:a&amp;b
END:VTODO
END:VCALENDAR
</C:calendar-data>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let items =
        parse_calendar_query_items(body, "http://dav.example.com/cal/u/Tasks/").expect("parse");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].href, "/cal/u/Tasks/a&b.ics");
    assert_eq!(items[0].etag.as_deref(), Some("e1"));
    assert!(items[0].ics.as_deref().unwrap().contains("UID:a&b"));
}

#[test]
fn parse_calendar_query_is_fail_closed_on_malformed_body() {
    // An unescaped `&` is not well-formed XML: the parser must error so a
    // truncated inventory is never mistaken for "the server deleted
    // everything" (which would tombstone the whole mirror).
    let body = "<D:multistatus><D:response><D:href>/cal/u/Tasks/a&b.ics</D:href>\
                    </D:response></D:multistatus>";
    assert!(parse_calendar_query_items(body, "http://dav.example.com/cal/u/Tasks/").is_err());
}

#[test]
fn resolve_resource_url_treats_leading_slash_href_as_absolute_path() {
    // CalDAV reports hrefs as absolute paths (`/dav/cal/u/Tasks/x.ics`).
    // Those must resolve to the same host+path, NOT be re-joined under the
    // collection (which would double the path and PUT a stray resource).
    let client = CaldavClient::new_from_base("http://dav.example.com/dav").expect("client");
    let resolved = client
        .resolve_resource_url("/dav/cal/u/Tasks/", Some("/dav/cal/u/Tasks/x.ics"))
        .expect("resolve");
    assert_eq!(resolved, "http://dav.example.com/dav/cal/u/Tasks/x.ics");

    // A bare collection-relative filename still joins under the collection.
    let joined = client
        .resolve_resource_url("/dav/cal/u/Tasks/", Some("x.ics"))
        .expect("resolve");
    assert_eq!(joined, "http://dav.example.com/dav/cal/u/Tasks/x.ics");

    // An absolute URL on a FOREIGN origin is refused before any credential is
    // attached — discovery may hand one back, but the user's Basic credentials
    // must never leave the configured origin.
    assert!(
        client
            .resolve_resource_url(
                "/dav/cal/u/Tasks/",
                Some("http://other.example.com/cal/y.ics"),
            )
            .is_err(),
        "a foreign-origin absolute href must be refused"
    );

    // A SAME-origin absolute URL passes through unchanged.
    let absolute = client
        .resolve_resource_url(
            "/dav/cal/u/Tasks/",
            Some("http://dav.example.com/cal/y.ics"),
        )
        .expect("resolve");
    assert_eq!(absolute, "http://dav.example.com/cal/y.ics");
}

async fn spawn_propfind_stub(status: axum::http::StatusCode) -> String {
    use axum::response::Response;
    use axum::routing::any;

    let handler = move || async move {
        Response::builder()
            .status(status)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().route("/cal/{user}/", any(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// A stub that answers EVERY path with `status` (so MKCALENDAR targets at
/// `{base}/cal/{user}/{name}/` are matched, not 404'd).
async fn spawn_any_status_stub(status: axum::http::StatusCode) -> String {
    use axum::response::Response;
    use axum::routing::any;

    let handler = move || async move {
        Response::builder()
            .status(status)
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().fallback(any(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// A stub that answers EVERY path with `status` and a fixed `body`, so the
/// multistatus-validation paths can be driven with an arbitrary payload.
async fn spawn_status_body_stub(status: axum::http::StatusCode, body: &'static str) -> String {
    use axum::response::Response;
    use axum::routing::any;

    let handler = move || async move {
        Response::builder()
            .status(status)
            .header("content-type", "application/xml")
            .body(axum::body::Body::from(body))
            .unwrap()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().fallback(any(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    base
}

/// RFC 4791 §5.3.1.1: a MKCALENDAR 207 means the collection was NOT created
/// (one or more DAV:set instructions could not be applied). Reporting it as
/// success would persist a `folder_map` row for a nonexistent collection.
#[tokio::test]
async fn mkcalendar_207_is_a_creation_failure() {
    use axum::http::StatusCode;

    let client =
        CaldavClient::new_from_base(&spawn_any_status_stub(StatusCode::MULTI_STATUS).await)
            .unwrap();
    let result = client
        .create_calendar_collection("u", "pw", "Foo", &["VEVENT"], "Foo")
        .await;
    assert!(
        result.is_err(),
        "a 207 MKCALENDAR must be an error, not Ok(true)"
    );

    // 201 is a real creation.
    let created =
        CaldavClient::new_from_base(&spawn_any_status_stub(StatusCode::CREATED).await).unwrap();
    assert!(
        created
            .create_calendar_collection("u", "pw", "Foo", &["VEVENT"], "Foo")
            .await
            .unwrap(),
        "a 201 MKCALENDAR must be a creation"
    );

    // 405 means it already existed.
    let existing =
        CaldavClient::new_from_base(&spawn_any_status_stub(StatusCode::METHOD_NOT_ALLOWED).await)
            .unwrap();
    assert!(
        !existing
            .create_calendar_collection("u", "pw", "Foo", &["VEVENT"], "Foo")
            .await
            .unwrap(),
        "a 405 MKCALENDAR means the collection already existed"
    );
}

/// RFC 4918 §13: a calendar-query 207 must BE a DAV multistatus. A 207 with an
/// EMPTY body parses as zero items, which the Tasks/Notes reconcile reads as
/// "every mirror row was deleted remotely" and tombstones the whole
/// collection. The main and etag-only REPORT attempts share the validation.
#[tokio::test]
async fn calendar_query_rejects_an_empty_207_body() {
    use axum::http::StatusCode;

    let empty =
        CaldavClient::new_from_base(&spawn_status_body_stub(StatusCode::MULTI_STATUS, "").await)
            .unwrap();
    assert!(
        empty
            .query_calendar_components("/cal/u/Tasks/", "VTODO", "u", "pw")
            .await
            .is_err(),
        "an empty 207 body is not an authoritative empty inventory"
    );
    assert!(
        empty
            .query_calendar_etags("/cal/u/Tasks/", "VTODO", "u", "pw")
            .await
            .is_err(),
        "the etag-only path must validate the multistatus too"
    );

    // A genuinely empty multistatus IS a valid empty inventory.
    let valid = CaldavClient::new_from_base(
        &spawn_status_body_stub(
            StatusCode::MULTI_STATUS,
            r#"<D:multistatus xmlns:D="DAV:"/>"#,
        )
        .await,
    )
    .unwrap();
    let items = valid
        .query_calendar_etags("/cal/u/Tasks/", "VTODO", "u", "pw")
        .await
        .unwrap();
    assert!(items.is_empty(), "an empty multistatus yields zero items");
}

#[tokio::test]
async fn check_credentials_classification_matrix() {
    use axum::http::StatusCode;

    // 200 and 207 (Multi-Status) are both success.
    for ok in [StatusCode::OK, StatusCode::MULTI_STATUS] {
        let client = CaldavClient::new_from_base(&spawn_propfind_stub(ok).await).unwrap();
        assert_eq!(
            client.check_credentials("u", "pw").await,
            CredentialCheck::Valid,
            "{ok} must classify as Valid"
        );
    }

    // 401 is the authoritative rejection.
    let unauthorized =
        CaldavClient::new_from_base(&spawn_propfind_stub(StatusCode::UNAUTHORIZED).await).unwrap();
    assert_eq!(
        unauthorized.check_credentials("u", "pw").await,
        CredentialCheck::Invalid
    );

    // 403 means authenticated-but-forbidden: it must NOT be treated as a
    // bad password (that would 401 a valid credential), nor cached.
    let forbidden =
        CaldavClient::new_from_base(&spawn_propfind_stub(StatusCode::FORBIDDEN).await).unwrap();
    assert!(
        matches!(
            forbidden.check_credentials("u", "pw").await,
            CredentialCheck::BackendError(_)
        ),
        "a 403 must be a non-auth BackendError, never Invalid"
    );

    // 5xx is an outage.
    let outage =
        CaldavClient::new_from_base(&spawn_propfind_stub(StatusCode::SERVICE_UNAVAILABLE).await)
            .unwrap();
    assert!(matches!(
        outage.check_credentials("u", "pw").await,
        CredentialCheck::BackendError(_)
    ));
}

#[test]
fn test_dav_status_code_parses_full_status_line() {
    // RFC 4918 §14.24: the `<D:status>` element carries a complete HTTP
    // status line, not a bare code. A `starts_with('2')` test would reject
    // every real line.
    assert_eq!(dav_status_code("HTTP/1.1 200 OK"), Some(200));
    assert_eq!(dav_status_code("HTTP/1.1 404 Not Found"), Some(404));
    assert_eq!(
        dav_status_code("HTTP/1.1 507 Insufficient Storage"),
        Some(507)
    );
    // A bare code (server omitting the prefix) is still accepted.
    assert_eq!(dav_status_code("200"), Some(200));
    // Malformed / non-numeric tokens are rejected.
    assert_eq!(dav_status_code("HTTP/1.1"), None);
    assert_eq!(dav_status_code("not a status"), None);
    assert_eq!(dav_status_code(""), None);
    // A multi-byte character whose 5th byte is not a UTF-8 boundary must be
    // rejected WITHOUT panicking (a `first[..5]` slice would panic here).
    assert_eq!(dav_status_code("abcdé"), None);
    assert_eq!(dav_status_code("ééé"), None);
}

#[test]
fn test_multistatus_displayname_ok_accepts_real_207() {
    // A real Stalwart PROPPATCH 207: displayname applied, status carries a
    // full HTTP status line.
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/cal/user/default/</D:href>
    <D:propstat>
      <D:prop><D:displayname>Renamed</D:displayname></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    assert!(multistatus_displayname_ok(body));
}

#[test]
fn test_multistatus_displayname_ok_fails_closed() {
    // A rejected displayname (403) is not success.
    let rejected = r#"<D:multistatus xmlns:D="DAV:"><D:response>
          <D:propstat><D:prop><D:displayname>x</D:displayname></D:prop>
          <D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat>
        </D:response></D:multistatus>"#;
    assert!(!multistatus_displayname_ok(rejected));

    // A body with no propstat at all is not success.
    assert!(!multistatus_displayname_ok(
        r#"<D:multistatus xmlns:D="DAV:"></D:multistatus>"#
    ));
    // A propstat that does not name displayname is not success.
    let other = r#"<D:multistatus xmlns:D="DAV:"><D:response>
          <D:propstat><D:prop><D:getetag>"1"</D:getetag></D:prop>
          <D:status>HTTP/1.1 200 OK</D:status></D:propstat>
        </D:response></D:multistatus>"#;
    assert!(!multistatus_displayname_ok(other));
    // Malformed XML and an empty body fail closed.
    assert!(!multistatus_displayname_ok("<D:multistatus"));
    assert!(!multistatus_displayname_ok(""));
}

#[test]
fn test_body_has_multistatus_root_requires_a_closed_root() {
    assert!(body_has_multistatus_root(
        r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:"></D:multistatus>"#
    ));
    assert!(
        body_has_multistatus_root(r#"<D:multistatus xmlns:D="DAV:"/>"#),
        "a closed, empty root is a complete (empty) snapshot"
    );
    // TRUNCATED body: the root never closes, so it is not a snapshot. A
    // caller's deletion sweep must not treat the cut-off events as gone.
    assert!(!body_has_multistatus_root(
        r#"<D:multistatus xmlns:D="DAV:"><D:response><D:href>/a.ics</D:href>"#
    ));
    // A root that CLOSES before EOF is not a complete document either: a
    // truncated body can leave an empty root followed by the cut-off
    // remainder, which must never be read as an authoritative empty
    // snapshot.
    assert!(!body_has_multistatus_root(
        r#"<D:multistatus xmlns:D="DAV:"/><D:response><D:href>/a.ics"#
    ));
    assert!(!body_has_multistatus_root(
        r#"<D:multistatus xmlns:D="DAV:"></D:multistatus><D:response"#
    ));
    assert!(!body_has_multistatus_root(
        r#"<D:multistatus xmlns:D="DAV:"></D:multistatus><html></html>"#
    ));
    assert!(!body_has_multistatus_root(
        r#"<D:multistatus xmlns:D="DAV:"></D:multistatus>trailing"#
    ));
    // Trailing whitespace and comments after a closed root stay accepted.
    assert!(body_has_multistatus_root(
        "<D:multistatus xmlns:D=\"DAV:\"></D:multistatus>\n  <!-- tail -->\n"
    ));
    assert!(!body_has_multistatus_root(
        "<html><body>proxy error</body></html>"
    ));
    assert!(!body_has_multistatus_root(""));
}

#[test]
fn test_calendar_discovery_requires_both_resourcetype_markers() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/dav/cal/user/real/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/cal/user/calendar-only/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/cal/user/failed-propstat/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 403 Forbidden</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let (confirmed, all_seen) =
        parse_calendar_collection_hrefs(body, "https://dav.example.com/dav/cal/user/");
    assert_eq!(
        confirmed,
        vec!["https://dav.example.com/dav/cal/user/real/".to_string()],
        "only a successful propstat carrying BOTH collection and calendar is a calendar"
    );
    assert_eq!(
        all_seen.len(),
        3,
        "every listed href stays visible to absence checks"
    );
}

#[test]
fn test_multistatus_delete_confirmed_matrix() {
    // Every sub-response 2xx (or already-gone 404) confirms the collection
    // deletion.
    let ok = r#"<D:multistatus xmlns:D="DAV:"><D:response>
          <D:href>/dav/cal/user/c/x.ics</D:href>
          <D:status>HTTP/1.1 200 OK</D:status></D:response></D:multistatus>"#;
    assert!(multistatus_delete_confirmed(ok));

    // A locked child (423) means the collection is NOT gone: fail closed.
    let locked = r#"<D:multistatus xmlns:D="DAV:"><D:response>
          <D:href>/dav/cal/user/c/x.ics</D:href>
          <D:status>HTTP/1.1 423 Locked</D:status></D:response></D:multistatus>"#;
    assert!(!multistatus_delete_confirmed(locked));

    // The verdict is over EVERY sub-response, not the first one seen: a
    // failure AFTER a success (and a success after a failure) must both fail
    // closed. Mutation caught: returning the first status (or `break`ing on
    // it) instead of ANDing all of them.
    let ok_then_locked = r#"<D:multistatus xmlns:D="DAV:">
          <D:response><D:href>/dav/cal/user/c/a.ics</D:href>
            <D:status>HTTP/1.1 200 OK</D:status></D:response>
          <D:response><D:href>/dav/cal/user/c/b.ics</D:href>
            <D:status>HTTP/1.1 423 Locked</D:status></D:response></D:multistatus>"#;
    assert!(!multistatus_delete_confirmed(ok_then_locked));
    let locked_then_ok = r#"<D:multistatus xmlns:D="DAV:">
          <D:response><D:href>/dav/cal/user/c/a.ics</D:href>
            <D:status>HTTP/1.1 423 Locked</D:status></D:response>
          <D:response><D:href>/dav/cal/user/c/b.ics</D:href>
            <D:status>HTTP/1.1 200 OK</D:status></D:response></D:multistatus>"#;
    assert!(!multistatus_delete_confirmed(locked_then_ok));
    let ok_then_gone = r#"<D:multistatus xmlns:D="DAV:">
          <D:response><D:href>/dav/cal/user/c/a.ics</D:href>
            <D:status>HTTP/1.1 200 OK</D:status></D:response>
          <D:response><D:href>/dav/cal/user/c/b.ics</D:href>
            <D:status>HTTP/1.1 404 Not Found</D:status></D:response></D:multistatus>"#;
    assert!(multistatus_delete_confirmed(ok_then_gone));

    // No status line at all, and malformed/empty bodies, fail closed.
    assert!(!multistatus_delete_confirmed(
        r#"<D:multistatus xmlns:D="DAV:"></D:multistatus>"#
    ));
    assert!(!multistatus_delete_confirmed("<D:multistatus"));
    assert!(!multistatus_delete_confirmed(""));
}

/// An error page LARGER than the preview cap must still yield its first bytes
/// for the log: `read_body_bounded` would fail on it (empty preview), while
/// `read_body_prefix` keeps the prefix and discards the rest.
#[tokio::test]
async fn oversized_error_page_yields_a_prefix_preview() {
    use axum::routing::any;

    let body: String = "x".repeat(10_000);
    let handler = move || {
        let body = body.clone();
        async move {
            axum::response::Response::builder()
                .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
                .body(axum::body::Body::from(body))
                .unwrap()
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(any(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let resp = reqwest::get(format!("http://127.0.0.1:{port}/"))
        .await
        .unwrap();
    let preview = super::read_body_prefix(resp, 64).await;
    assert_eq!(preview.len(), 64, "the preview is capped, not empty");
    assert!(preview.chars().all(|c| c == 'x'));
}

/// The oversize error is a TYPED marker so `query_calendar_components` can
/// distinguish "this response is too big" from other failures and fall back to
/// the etag-only inventory instead of failing the collection.
#[test]
fn caldav_body_too_large_is_a_typed_downcastable_error() {
    let err = anyhow::Error::new(super::CalDavBodyTooLarge { limit: 32 });
    assert!(
        err.downcast_ref::<super::CalDavBodyTooLarge>().is_some(),
        "the oversize error must be identifiable by type"
    );
    assert!(err.to_string().contains("32-byte ceiling"));
}

/// The etag-only inventory the fallback relies on parses to items with no
/// `calendar-data`, so the caller GETs each resource under the per-resource
/// ceiling.
#[test]
fn etag_only_multistatus_parses_without_calendar_data() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/cal/u/Tasks/a.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"e1"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let items = super::parse_calendar_query_items(xml, "https://dav/cal/u/Tasks/")
        .expect("etag-only multistatus parses");
    assert_eq!(items.len(), 1);
    assert!(items[0].ics.is_none(), "no calendar-data is present");
    assert!(items[0].etag.is_some(), "the etag is retained");
}

/// Every CalDAV request attaches the user's Basic credentials, so an href
/// outside the configured origin must be refused before it is requested.
#[test]
fn absolute_url_rejects_a_foreign_origin() {
    let client = super::CaldavClient::new_from_base("https://dav.example.com/dav/cal").unwrap();
    assert!(
        client
            .absolute_url("https://evil.example.com/dav/cal/u/x.ics")
            .is_err(),
        "an absolute href on another host must be refused"
    );
    assert!(
        client
            .absolute_url("https://dav.example.com:444/dav/cal/u/x.ics")
            .is_err(),
        "a different port is a different origin"
    );
    assert!(
        client
            .absolute_url("https://dav.example.com/dav/cal/u/x.ics")
            .is_ok(),
        "a same-origin absolute href is accepted"
    );
    assert!(
        client.absolute_url("/dav/cal/u/x.ics").is_ok(),
        "a same-origin absolute path is accepted"
    );
    assert!(
        client.absolute_url("x.ics").is_ok(),
        "a relative reference resolves within the base"
    );
}

/// A discovery href on a FOREIGN origin is never adopted (its path could
/// share a stored folder's path, but we must not attach credentials to it),
/// yet it must still count as SEEN so destructive reconciliation treats the
/// folder as ambiguous (retain), never as confirmed-absent (prune).
#[test]
fn rejected_foreign_href_is_seen_but_not_confirmed() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>https://evil.example.com/dav/cal/user/x/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let (confirmed, all_seen) =
        parse_calendar_collection_hrefs(body, "https://dav.example.com/dav/cal/user/");
    assert!(
        confirmed.is_empty(),
        "a foreign-origin href is never confirmed as a calendar"
    );
    assert_eq!(
        all_seen.len(),
        1,
        "but it stays SEEN so reconciliation retains the folder"
    );
}

/// A discovery response can list the SAME normalized collection more than
/// once. Charging it twice makes the caller's row budget see the collection a
/// second time with a zero allowance (spurious `CalendarTableTooLarge`), so
/// the confirmed list is deduplicated by normalized path.
#[test]
fn calendar_discovery_dedups_a_repeated_collection() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/dav/cal/user/cal/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/cal/user/cal/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/><C:calendar/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let (confirmed, _) =
        parse_calendar_collection_hrefs(body, "https://dav.example.com/dav/cal/user/");
    assert_eq!(
        confirmed,
        vec!["https://dav.example.com/dav/cal/user/cal/".to_string()],
        "a repeated collection is confirmed once"
    );
}

/// A `calendar-query` whose aggregate `calendar-data` exceeds the body ceiling
/// must FALL BACK to the etag-only inventory, not fail the collection forever.
/// The stub answers the full report with an oversized 207 and the etag-only
/// report with a small valid multistatus.
#[tokio::test]
async fn oversized_calendar_query_falls_back_to_etag_inventory() {
    use axum::routing::any;

    let huge = "x".repeat(super::MAX_CALDAV_BODY_BYTES + 1);
    let etag_body = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/cal/u/Tasks/t1.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-1"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#;

    // Record the REPORT bodies: without this the test also passes when the
    // client sends ONLY the etag-only report, i.e. when the oversized response
    // and the fallback never run (the etag stub answers regardless).
    let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let handler = {
        let seen = seen.clone();
        move |body: String| {
            let huge = huge.clone();
            let etag_body = etag_body.to_string();
            let seen = seen.clone();
            async move {
                seen.lock().expect("record").push(body.clone());
                let payload = if body.contains("calendar-data") {
                    huge
                } else {
                    etag_body
                };
                axum::response::Response::builder()
                    .status(axum::http::StatusCode::MULTI_STATUS)
                    .header("content-type", "application/xml")
                    .body(axum::body::Body::from(payload))
                    .expect("response")
            }
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let base = format!("http://127.0.0.1:{port}");
    let app = axum::Router::new().fallback(any(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = CaldavClient::new_from_base(&base).expect("client");
    let body = client
        .query_calendar_components("/cal/u/Tasks/", "VTODO", "u", "p")
        .await
        .expect("the fallback must return the etag inventory");
    let reports = seen.lock().expect("reports").clone();
    assert_eq!(
        reports.len(),
        2,
        "the oversized report must be followed by exactly one etag-only report"
    );
    assert!(
        reports[0].contains("calendar-data"),
        "the FIRST report must request calendar-data"
    );
    assert!(
        !reports[1].contains("calendar-data"),
        "the fallback report must request only getetag"
    );
    assert!(
        !body.contains("calendar-data"),
        "the fallback REPORT must request only getetag"
    );
    let items = parse_calendar_query_items(&body, "/cal/u/Tasks/").expect("parse etag inventory");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].etag.as_deref(), Some("etag-1"));
    assert!(items[0].ics.is_none(), "an etag-only item carries no body");
}
