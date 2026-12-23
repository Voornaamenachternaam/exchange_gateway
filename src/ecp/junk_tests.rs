//! Junk-parameter sweep for the ECP settings surface (ADDITIONAL_TESTS A7).
//!
//! ECP renders an authenticated HTML page from three attacker/operator
//! controlled strings (host, email, and the deep-link path Classic Outlook
//! appends). The invariants:
//!   * a rendered page is always a resource-free, well-formed HTML document
//!     (no `<script>`, `<style>`, `<link>`, `<img>`, or `<form>` — the global
//!     CSP is `default-src 'none'; sandbox`, so any such element would be a
//!     broken or dangerous page);
//!   * every interpolated value is HTML-escaped, so a hostile value cannot
//!     open a tag or attribute;
//!   * the output stays bounded by the input (`html_escape` expands a byte to
//!     at most 6 ASCII bytes, so the page is O(input)), never an unbounded
//!     allocation driven by a long path.

use super::{html_escape, parse_basic_auth, render_ecp_page};
use crate::util::redact_email;
use axum::http::{HeaderMap, HeaderValue, header};

fn junk_corpus() -> Vec<String> {
    let mut corpus = vec![
        String::new(),
        " ".to_string(),
        "\0".to_string(),
        "\u{feff}".to_string(),
        "\u{fffd}".to_string(),
        "<script>alert(1)</script>".to_string(),
        "<img src=x onerror=alert(1)>".to_string(),
        "javascript:alert(1)".to_string(),
        "\" onload=\"alert(1)".to_string(),
        "'; DROP TABLE x; --".to_string(),
        "&amp;&lt;&gt;".to_string(),
        "Options/?rfr=ool&exsc=1".to_string(),
        format!("<{}>", "a".repeat(2048)),
        "A".repeat(64 * 1024),
        "\u{1}\u{2}\u{3}".to_string(),
    ];
    let mut state = 0x0bad_c0de_f00d_1234u64;
    let mut noise = String::with_capacity(2048);
    for _ in 0..2048 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        noise.push(char::from_u32((state >> 33) as u32 % 0x110000).unwrap_or('\u{fffd}'));
    }
    corpus.push(noise);
    corpus
}

fn assert_resource_free(html: &str) {
    assert!(html.starts_with("<!DOCTYPE html>"), "not an HTML5 document");
    for forbidden in ["<script", "<style", "<link", "<img", "<form"] {
        assert!(
            !html.contains(forbidden),
            "ECP page contains {forbidden:?} (CSP-unsafe): {html}"
        );
    }
}

#[test]
fn html_escape_output_is_bounded_and_metacharacter_free() {
    for value in junk_corpus() {
        let escaped = html_escape(&value);
        // Worst case is `&quot;` (6 bytes) per input byte.
        assert!(
            escaped.len() <= value.len() * 6,
            "escape expanded {} bytes to {} (over 6x)",
            value.len(),
            escaped.len()
        );
        // No raw markup metacharacter survives.
        for c in ['<', '>', '"', '\''] {
            assert!(!escaped.contains(c), "escape left {c:?} raw in {escaped:?}");
        }
        // Every `&` must be escaped, not just one: unescaping the output
        // must restore the input EXACTLY. A "contains a recognized entity"
        // check is too weak — `&amp;&lt;&gt;` with only the first `&` escaped
        // (`&amp;amp;&lt;&gt;`) still contains valid entities and would pass.
        // Only the round-trip catches a partial escape.
        let decoded = escaped
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&");
        assert_eq!(
            decoded, value,
            "escape is not a faithful round-trip (a partial escape leaves the input changed): {escaped:?}"
        );
    }
}

#[test]
fn render_ecp_page_stays_resource_free_and_bounded_for_junk() {
    // Quote-heavy values drive the worst case: `html_escape` expands `"` to
    // `&quot;` (6x), and the host is rendered THREE times (server text once,
    // the EWS URL twice), so its coefficient is 18.
    for host in [
        "mail.example.com",
        "",
        "<x>",
        &"h".repeat(8192),
        &"\"".repeat(8192),
    ] {
        for email in [
            "user@example.com",
            "",
            "<x>",
            &"e".repeat(8192),
            &"\"".repeat(8192),
        ] {
            for deep in [None, Some(""), Some("<script>"), Some("a/b/c?x=1&y=2")] {
                let deep_len = deep.map_or(0, str::len);
                let html = render_ecp_page(host, email, deep);
                assert_resource_free(&html);
                // The page is the template plus three escaped values. The host
                // is interpolated THREE times — once as server text and twice
                // through `ews_url` (href + link text) — so its worst-case
                // coefficient is 18, not 12.
                let bound = 32 * 1024 + 18 * host.len() + 6 * email.len() + 6 * deep_len;
                assert!(
                    html.len() <= bound,
                    "ECP page {} bytes exceeds bound {bound}",
                    html.len()
                );
                // A hostile value never reaches the output unescaped.
                assert!(!html.contains("<script>alert(1)</script>"));
            }
        }
    }
}

#[test]
fn deep_link_is_escaped_not_injected() {
    let html = render_ecp_page(
        "mail.example.com",
        "user@example.com",
        Some("\"><script>alert(1)</script>"),
    );
    assert_resource_free(&html);
    assert!(!html.contains("<script>alert(1)</script>"));
    assert!(html.contains("&lt;script&gt;") || html.contains("&quot;&gt;"));
}

#[test]
fn parse_basic_auth_survives_junk_headers() {
    let mut values: Vec<String> = vec![
        String::new(),
        "Basic".to_string(),
        "Basic ".to_string(),
        "Basic !!!not-base64!!!".to_string(),
        "Bearer abc".to_string(),
        "Basic YTpi".to_string(), // valid base64 for "a:b"
        "Basic Og==".to_string(), // valid base64 for ":"
        "Basic YTpiOmM=".to_string(),
        format!("Basic {}", "A".repeat(4096)),
    ];
    values.push(format!("Basic {}", "A".repeat(64 * 1024)));
    for raw in values {
        let mut headers = HeaderMap::new();
        if let Ok(value) = HeaderValue::from_str(&raw) {
            headers.insert(header::AUTHORIZATION, value);
        }
        // Must not panic; a malformed value simply yields `None`.
        if let Some((user, pass)) = parse_basic_auth(&headers) {
            let _ = (user, pass);
        }
    }
}

#[test]
fn redact_email_survives_junk() {
    for value in junk_corpus() {
        let redacted = redact_email(&value);
        // Redaction never grows the value unboundedly.
        assert!(
            redacted.len() <= value.len() + 8,
            "redact expanded {} to {}",
            value.len(),
            redacted.len()
        );
    }
}
