use super::{DEFAULT_VERSION_STRING, SUPPORTED_SCHEMAS, ServerVersion, current};

#[test]
fn default_is_exchange_server_se_15_2_2562_45() {
    let v = ServerVersion::default();
    assert_eq!(v.major(), 15);
    assert_eq!(v.minor(), 2);
    assert_eq!(v.build(), 2562);
    assert_eq!(v.minor_build(), 45);
    // Build is the Exchange Server SE line (15.2.x); the advertised EWS
    // schema token is Exchange2016 (see DEFAULT_EXCHANGE_VERSION docs).
    assert_eq!(v.exchange_version(), "Exchange2016");
    assert_eq!(v.version_string(), "15.2.2562.45");
}

#[test]
fn default_version_string_constant_matches_default() {
    assert_eq!(
        ServerVersion::default().version_string(),
        DEFAULT_VERSION_STRING
    );
}

#[test]
fn try_new_rejects_zero_major_or_build() {
    assert!(ServerVersion::try_new(0, 2, 2562, 45, "Exchange2016").is_err());
    assert!(ServerVersion::try_new(15, 2, 0, 45, "Exchange2016").is_err());
}

#[test]
fn try_new_rejects_unknown_exchange_version_token() {
    // "ExchangeServerSE" and "Exchange2019_SP1" were never published enum
    // members and must be rejected; an empty token is rejected too.
    assert!(ServerVersion::try_new(15, 2, 2562, 45, "ExchangeServerSE").is_err());
    assert!(ServerVersion::try_new(15, 2, 2562, 45, "Exchange2019_SP1").is_err());
    assert!(ServerVersion::try_new(15, 2, 2562, 45, "").is_err());
}

#[test]
fn try_new_rejects_exchange2019_token() {
    // Exchange2019 is NOT a valid RequestServerVersion enum member: real
    // 15.2.x servers reject it with ErrorInvalidRequest. The gateway must
    // fail closed if an operator tries to pin it.
    assert!(ServerVersion::try_new(15, 2, 2562, 45, "Exchange2019").is_err());
}

#[test]
fn try_new_canonicalises_case_insensitive_token() {
    let v = ServerVersion::try_new(15, 2, 2562, 45, "exchange2016").unwrap();
    assert_eq!(v.exchange_version(), "Exchange2016");
}

#[test]
fn parse_version_string_roundtrip() {
    let (maj, min, bld, mb) = ServerVersion::parse_version_string("15.2.2562.45").unwrap();
    assert_eq!((maj, min, bld, mb), (15, 2, 2562, 45));
}

#[test]
fn parse_version_string_rejects_wrong_arity_and_non_numeric() {
    assert!(ServerVersion::parse_version_string("15.2.2562").is_err());
    assert!(ServerVersion::parse_version_string("15.2.2562.45.1").is_err());
    assert!(ServerVersion::parse_version_string("15.x.2562.45").is_err());
}

#[test]
fn from_strings_builds_valid_version() {
    let v = ServerVersion::from_strings("15.2.2562.45", "Exchange2016").unwrap();
    assert_eq!(v.exchange_version(), "Exchange2016");
    assert_eq!(v.version_string(), "15.2.2562.45");
}

#[test]
fn from_strings_propagates_errors() {
    assert!(ServerVersion::from_strings("15.2.2562", "Exchange2016").is_err());
    assert!(ServerVersion::from_strings("15.2.2562.45", "Bogus").is_err());
    // Exchange2019 is not a valid enum token and must fail closed.
    assert!(ServerVersion::from_strings("15.2.2562.45", "Exchange2019").is_err());
}

#[test]
fn render_ews_header_has_all_components() {
    let v = ServerVersion::default();
    let ns = "http://schemas.microsoft.com/exchange/services/2006/types";
    let header = v.render_ews_header(ns);
    assert!(header.contains(r#"MajorVersion="15""#), "{}", header);
    assert!(header.contains(r#"MinorVersion="2""#), "{}", header);
    assert!(header.contains(r#"MajorBuildNumber="2562""#), "{}", header);
    assert!(header.contains(r#"MinorBuildNumber="45""#), "{}", header);
    assert!(header.contains(r#"Version="Exchange2016""#), "{}", header);
    assert!(
        header.contains(&format!(r#"xmlns:t="{}""#, ns)),
        "{}",
        header
    );
    // No line-continuation artifact leaks into emitted XML.
    assert!(!header.contains('\\'), "{}", header);
    assert!(header.ends_with("/>"), "{}", header);
}

#[test]
fn render_autodiscover_soap_header_has_no_xmlns() {
    let v = ServerVersion::default();
    let header = v.render_autodiscover_soap_header();
    assert!(header.contains(r#"Version="Exchange2016""#));
    assert!(header.contains(r#"MajorBuildNumber="2562""#));
    assert!(!header.contains("xmlns:t"), "{}", header);
    assert!(!header.contains('\\'), "{}", header);
}

#[test]
fn render_server_version_element_is_dot_string() {
    assert_eq!(
        ServerVersion::default().render_server_version_element(),
        "15.2.2562.45"
    );
}

#[test]
fn supported_schemas_csv_is_ordered_and_terminates_with_2016() {
    let csv = ServerVersion::default().supported_schemas_csv();
    let entries: Vec<&str> = csv.split(',').collect();
    assert_eq!(entries, SUPPORTED_SCHEMAS);
    assert_eq!(entries.last().copied(), Some("Exchange2016"));
}

#[test]
fn supported_schemas_csv_truncates_at_pinned_token() {
    // A pinned older build must not advertise schemas newer than itself.
    let v = ServerVersion::try_new(15, 0, 847, 32, "Exchange2013_SP1").unwrap();
    let csv = v.supported_schemas_csv();
    let entries: Vec<&str> = csv.split(',').collect();
    assert_eq!(
        entries,
        &[
            "Exchange2007",
            "Exchange2007_SP1",
            "Exchange2010",
            "Exchange2010_SP1",
            "Exchange2010_SP2",
            "Exchange2013",
            "Exchange2013_SP1",
        ]
    );
    // The pinned-2016 default still returns the full list.
    let full = ServerVersion::default().supported_schemas_csv();
    assert!(full.ends_with("Exchange2016"));
}

#[test]
fn current_defaults_to_se_when_uninitialised() {
    // `current()` lazily seeds the default; this assertion holds regardless
    // of test execution order because the default is deterministic.
    let v = current();
    assert_eq!(v.version_string(), "15.2.2562.45");
    assert_eq!(v.exchange_version(), "Exchange2016");
}
