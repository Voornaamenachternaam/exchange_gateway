use super::{
    parse_ical_duration_minutes, parse_ical_duration_parts, parse_ical_param, unescape_ical_text,
    unfold_ical_content,
};

#[test]
fn test_unescape_ical_text() {
    assert_eq!(unescape_ical_text("Hello\\nWorld"), "Hello\nWorld");
    assert_eq!(unescape_ical_text("Test\\, comma"), "Test, comma");
    assert_eq!(unescape_ical_text("Back\\\\slash"), "Back\\slash");
}

#[test]
fn test_parse_ical_param() {
    let key = "DTSTART;TZID=America/New_York;VALUE=DATE";
    assert_eq!(
        parse_ical_param(key, "TZID"),
        Some("America/New_York".to_string())
    );
    assert_eq!(parse_ical_param(key, "VALUE"), Some("DATE".to_string()));
    assert_eq!(parse_ical_param(key, "NONEXISTENT"), None);
}

/// RFC 5545 §3.3.6 components are integers. `IsoDuration` stores them in
/// `f32`, which cannot represent every integer second — the exact scanner
/// must be used so a long duration is not truncated by a second, and a
/// doubled sign must never flip the direction.
#[test]
fn duration_parts_are_exact_for_large_integer_seconds() {
    let parts = parse_ical_duration_parts("PT16777217S").unwrap();
    assert_eq!(parts.total_seconds(), Some(16_777_217));
    let neg = parse_ical_duration_parts("-PT1H").unwrap();
    assert_eq!(neg.total_seconds(), Some(-3_600));
    let mixed = parse_ical_duration_parts("P1DT2H30M15S").unwrap();
    assert_eq!(mixed.total_seconds(), Some(86_400 + 9_015));
    let week = parse_ical_duration_parts("P2W").unwrap();
    assert_eq!(week.total_seconds(), Some(14 * 86_400));
    assert!(parse_ical_duration_parts("P").is_err());
    assert!(parse_ical_duration_parts("PT").is_err());
    assert!(parse_ical_duration_parts("P1D1D").is_err());
    assert!(parse_ical_duration_parts("PT1M1H").is_err());
    assert!(parse_ical_duration_parts("P1W1D").is_err());
    assert!(parse_ical_duration_minutes("--PT1H").is_err());
    assert!(parse_ical_duration_parts("--PT1H").is_err());
}

#[test]
fn test_parse_ical_duration_minutes() {
    assert_eq!(parse_ical_duration_minutes("-PT15M").unwrap(), -15);
    assert_eq!(parse_ical_duration_minutes("PT1H").unwrap(), 60);
    assert_eq!(parse_ical_duration_minutes("-PT1H30M").unwrap(), -90);
}

#[test]
fn test_unfold_ical_content() {
    let input = "DESCRIPTION:This is a long\r\n description that spans\r\n multiple lines";
    let unfolded = unfold_ical_content(input);
    assert_eq!(
        unfolded,
        "DESCRIPTION:This is a longdescription that spansmultiple lines"
    );
}
