use super::{
    BASE64, Engine, HeaderMap, header, html_escape, parse_basic_auth, redact_email, render_ecp_page,
};
// Exercises the real autodiscover::ecp_url rather than a local
// re-implementation, so the test cannot silently drift from the
// advertised value.
use crate::autodiscover::ecp_url as ecp_url_pub;

#[test]
fn test_ecp_url_helper_format() {
    // The EcpUrl is a virtual-directory base URL: it MUST end with a
    // trailing slash because clients append relative path segments and
    // query strings to it directly.
    let url = ecp_url_pub("mail.example.com");
    assert!(url.starts_with("https://mail.example.com/ecp/"));
    assert!(url.ends_with('/'));
    assert_eq!(url, "https://mail.example.com/ecp/");
}

#[test]
fn test_html_escape_neutralises_metacharacters() {
    assert_eq!(html_escape(""), "");
    assert_eq!(html_escape("plain text"), "plain text");
    // Each of the five markup metacharacters escapes to its named entity.
    assert_eq!(html_escape("&"), "&amp;");
    assert_eq!(html_escape("<"), "&lt;");
    assert_eq!(html_escape(">"), "&gt;");
    assert_eq!(html_escape("\""), "&quot;");
    assert_eq!(html_escape("'"), "&#39;");
    // Round-trip of a sentence with an ampersand.
    assert_eq!(html_escape("a & b"), "a &amp; b");
    assert_eq!(html_escape("<script>"), "&lt;script&gt;");
    // Compound injection attempt is fully escaped: no raw '<' survives.
    let evil = "<img src=x onerror=\"alert('x')\">";
    assert!(!html_escape(evil).contains('<'));
    assert!(html_escape(evil).contains("&lt;img"));
}

#[test]
fn test_render_ecp_page_basic_shape() {
    let html = render_ecp_page("mail.example.com", "user@example.com", None);
    assert!(html.starts_with("<!DOCTYPE html>"));
    assert!(html.contains("Settings</h1>"));
    assert!(html.contains("user@example.com"));
    assert!(html.contains("mail.example.com"));
    assert!(html.contains("/EWS/Exchange.asmx"));
    // No inline scripts / styles / external resources: CSP-clean.
    assert!(!html.contains("<script"));
    assert!(!html.contains("<style"));
    assert!(!html.contains("<link"));
    assert!(!html.contains("<img"));
    assert!(!html.contains("<form"));
    // No deep-link section on the bare landing page.
    assert!(!html.contains("Requested settings area"));
    // The static "<EcpUrl>" literal in the Notes section is rendered as
    // escaped text ("&lt;EcpUrl&gt;), NOT as a live unknown
    // HTML element, so the page stays well-formed and the literal never
    // opens a stray tag.
    assert!(html.contains("&lt;EcpUrl&gt;"));
    assert!(!html.contains("<EcpUrl>"));
}

#[test]
fn test_render_ecp_page_with_deep_link_context() {
    let html = render_ecp_page(
        "mail.example.com",
        "user@example.com",
        Some("Options/?rfr=ool&exsc=1"),
    );
    assert!(html.contains("Requested settings area"));
    // The raw ampersand in the deep link must be escaped to &amp;.
    assert!(html.contains("Options/?rfr=ool&amp;exsc=1"));
    // The raw, unescaped "&exsc" sequence must NOT appear in the page.
    assert!(!html.contains("rfr=ool&exsc"));
    assert!(!html.contains("Options/?rfr=ool&exsc=1</code>"));
}

#[test]
fn test_render_ecp_page_escapes_injectable_fields() {
    // The deep-link and email fields are the only user-controllable inputs
    // interpolated into the page, so they must be HTML-escaped. The real
    // security property is that no *live* markup survives: the raw '<' of
    // an injected tag is escaped to "&gt;" and the '"' that would quote an
    // injected `onerror="..."` attribute is escaped to "&quot;", so the
    // browser renders the attacker's payload as inert text instead of
    // executing it.
    let evil_mail = "<script>alert(1)</script>@evil";
    let evil_deep = "\"><img src=x onerror=alert(1)>";
    let html = render_ecp_page("mail.example.com", evil_mail, Some(evil_deep));
    // No raw, live script tag renders: the '<' is escaped, so the raw
    // "<script>alert(1)" substring (which would form a live tag) is absent.
    assert!(!html.contains("<script>alert(1)"));
    // No live injected <img> element: the raw "<img src=x" tag never
    // appears unescaped; it survives only as escaped text ("&gt;img" or
    // "<img" depending on which side was quoted by the injection).
    assert!(!html.contains("<img src=x"));
    // The attacker's attribute-quote '"' is escaped to "&quot;", so the
    // payload that would have formed `onerror="alert(1)"` as a live
    // attribute is neutralised. The escaped quote must be present,
    // confirming neutralisation rather than a live attribute.
    assert!(html.contains("&quot;"));
}

#[test]
fn test_parse_basic_auth_rejects_non_basic() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        header::HeaderValue::from_static("Bearer abc.def.ghi"),
    );
    assert!(parse_basic_auth(&headers).is_none());

    // Missing header.
    let empty = HeaderMap::new();
    assert!(parse_basic_auth(&empty).is_none());
}

#[test]
fn test_parse_basic_auth_decodes_basic() {
    // "user@example.com:s3cr3t"
    let enc = BASE64.encode("user@example.com:s3cr3t".as_bytes());
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        header::HeaderValue::from_str(&format!("Basic {}", enc)).unwrap(),
    );
    let (user, pass) = parse_basic_auth(&headers).expect("valid basic header");
    assert_eq!(user, "user@example.com");
    assert_eq!(pass, "s3cr3t");
}

#[test]
fn test_redact_email_masks_domain() {
    assert_eq!(redact_email(""), "");
    assert_eq!(redact_email("user@example.com"), "user@***");
    assert_eq!(redact_email("u"), "***");
    assert_eq!(redact_email("ku"), "k***");
}
