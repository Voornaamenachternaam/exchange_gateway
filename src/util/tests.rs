use super::{
    UnicodeNormalization, canonicalize_username, escape_ical_text, format_ews_datetime,
    normalize_email, normalize_username, redact_email, sanitize_path_segment, truncate_string,
    xml_escape, xml_escape_text,
};

#[test]
fn test_xml_escape() {
    assert_eq!(
        xml_escape("a<b>c&d\"e'f"),
        "a&lt;b&gt;c&amp;d&quot;e&apos;f"
    );
}

#[test]
fn test_xml_escape_text() {
    assert_eq!(xml_escape_text("a<b>c&d"), "a&lt;b&gt;c&amp;d");
}

#[test]
fn test_sanitize_path_segment() {
    assert_eq!(sanitize_path_segment("hello world"), "hello_world");
    assert_eq!(sanitize_path_segment("test/file:name"), "test_file_name");
}

#[test]
fn test_truncate_string() {
    assert_eq!(truncate_string("hello", 10), "hello");
    assert_eq!(truncate_string("hello world", 8), "hello...");
}
#[test]
fn test_nfc_normalization() {
    let nfc_e: String = "\u{00e9}".nfc().collect();
    let nfd_e: String = "\u{0065}\u{0301}".nfd().collect();
    assert_eq!(nfc_e.len(), 2);
    assert_eq!(nfd_e.len(), 3);
    assert_eq!(super::nfc(&nfd_e), nfc_e);
}

#[test]
fn test_normalize_email() {
    assert_eq!(normalize_email("User@Example.COM"), "user@example.com");
    assert_eq!(
        normalize_email("mailto:User@Example.COM"),
        "user@example.com"
    );
    assert_eq!(
        normalize_email("MAILTO:User@Example.COM"),
        "user@example.com"
    );
    let nfd_email = "user@\u{0065}\u{0301}xample.com";
    assert_eq!(normalize_email(nfd_email), "user@\u{00e9}xample.com");
    assert_eq!(normalize_email("alice@example.com"), "alice@example.com");
    // ASCII fast path: already-normalised input is borrowed, not rebuilt.
    assert!(matches!(
        normalize_email("alice@example.com"),
        std::borrow::Cow::Borrowed(_)
    ));
    assert!(matches!(
        normalize_email("Alice@Example.com"),
        std::borrow::Cow::Owned(_)
    ));
    assert!(matches!(
        normalize_email("mailto:alice@example.com"),
        std::borrow::Cow::Borrowed(_)
    ));
}

#[test]
fn test_normalize_username() {
    assert_eq!(normalize_username("user"), "user");
    assert_eq!(normalize_username("DOMAIN\\user"), "user");
    assert_eq!(normalize_username("EXAMPLE\\john.doe"), "john.doe");
    assert_eq!(normalize_username("user@example.com"), "user@example.com");
    assert_eq!(normalize_username("\\user"), "user"); // backslash at start
    assert_eq!(normalize_username("user\\"), "user"); // backslash at end
    assert_eq!(normalize_username("DOMAIN\\user\\extra"), "extra"); // multiple backslashes - last wins
}
#[test]
fn test_canonicalize_username() {
    // Domain replacement: non-canonical domain → canonical
    assert_eq!(
        canonicalize_username("contact@exchange.com", "example.com"),
        "contact@example.com"
    );
    // Already canonical: no change
    assert_eq!(
        canonicalize_username("contact@example.com", "example.com"),
        "contact@example.com"
    );
    // Plain username: append domain
    assert_eq!(
        canonicalize_username("alice", "example.com"),
        "alice@example.com"
    );
    // Trailing @: append domain
    assert_eq!(
        canonicalize_username("carol@", "example.com"),
        "carol@example.com"
    );
    // Subdomain: still replaced
    assert_eq!(
        canonicalize_username("bob@sub.example.com", "example.com"),
        "bob@example.com"
    );
    // Local part with dots preserved
    assert_eq!(
        canonicalize_username("first.last@other.org", "example.com"),
        "first.last@example.com"
    );
}

#[test]
fn test_format_ews_datetime() {
    use chrono::{TimeZone, Utc};
    let dt = Utc.with_ymd_and_hms(2026, 6, 15, 11, 0, 0).unwrap();
    assert_eq!(format_ews_datetime(&dt), "2026-06-15T11:00:00Z");

    // Check that no offset is appended
    let dt2 = Utc.with_ymd_and_hms(2025, 12, 31, 23, 59, 59).unwrap();
    let formatted = format_ews_datetime(&dt2);
    assert!(!formatted.contains('+'));
    assert!(formatted.ends_with('Z'));
}

#[test]
fn test_escape_ical_text() {
    assert_eq!(escape_ical_text("hello;world"), "hello\\;world");
    assert_eq!(escape_ical_text("a,b\\c"), "a\\,b\\\\c");
    assert_eq!(escape_ical_text("line1\nline2"), "line1\\nline2");
    assert_eq!(escape_ical_text("cr\r\nlf"), "cr\\nlf");
}

#[test]
fn test_redact_email() {
    assert_eq!(redact_email(""), "");
    // Standard address: local-part preserved, domain fully masked.
    assert_eq!(redact_email("alice@example.com"), "alice@***");
    assert_eq!(redact_email("first.last@sub.example.org"), "first.last@***");
    // Bare username (no '@'): first char kept, rest masked (len >= 2).
    assert_eq!(redact_email("bob"), "b***");
    assert_eq!(redact_email("zz"), "z***");
    // Single-char username: too short for the prefix, fully masked.
    assert_eq!(redact_email("a"), "***");
    // Multi-byte first char does not panic and is preserved.
    assert_eq!(redact_email("ñuser"), "ñ***");
}
