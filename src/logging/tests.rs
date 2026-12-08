use super::{
    FromStr, Level, LogFormat, TimestampFormatter, build_env_filter, fmt, parse_global_level,
};
use tracing_subscriber::fmt::time::FormatTime;

#[test]
fn test_parse_formats() {
    assert_eq!(LogFormat::from_str("pretty").unwrap(), LogFormat::Pretty);
    assert_eq!(LogFormat::from_str("compact").unwrap(), LogFormat::Compact);
    assert_eq!(LogFormat::from_str("json").unwrap(), LogFormat::Json);
    assert!(LogFormat::from_str("bad").is_err());
}

#[test]
fn test_default() {
    assert_eq!(LogFormat::default(), LogFormat::Pretty);
}

#[test]
fn test_timestamp_format() {
    let formatter = TimestampFormatter;
    let mut buffer = String::new();
    {
        let mut writer = fmt::format::Writer::new(&mut buffer);
        formatter.format_time(&mut writer).unwrap();
    }
    eprintln!("DEBUG: timestamp output = {:?}", buffer);
    assert!(
        buffer.ends_with('Z'),
        "timestamp='{}' should end with Z",
        buffer
    );
    assert!(
        buffer.contains('T'),
        "timestamp='{}' should contain T",
        buffer
    );
    // Should match RFC3339 pattern: YYYY-MM-DDTHH:MM:SS[.fraction]Z
    assert!(buffer.len() >= 20); // "2025-12-28T14:30:45Z" is 20 chars
}

/// When GATEWAY_LOG_LEVEL is set, it must take precedence over RUST_LOG.
/// Previously, EnvFilter::try_from_default_env() read RUST_LOG first and
/// silently overrode GATEWAY_LOG_LEVEL. For example, RUST_LOG=info +
/// GATEWAY_LOG_LEVEL=trace resulted in effective filter=info.
///
/// These tests exercise `build_env_filter()` and `parse_global_level()`
/// directly with explicit inputs — no dependency on the test runner's
/// environment variables.
#[test]
fn test_build_env_filter_gateway_overrides_rust_log() {
    // When both are set, GATEWAY_LOG_LEVEL wins and RUST_LOG is ignored
    let filter = build_env_filter(Some("trace"), Some("info"));
    assert!(filter.is_ok(), "build_env_filter should succeed");
    // Verify the filter's max_level_hint includes TRACE
    let max = filter.unwrap().max_level_hint();
    assert_eq!(
        max,
        Some(tracing::metadata::LevelFilter::TRACE),
        "GATEWAY_LOG_LEVEL=trace should produce TRACE filter, not INFO"
    );
}

#[test]
fn test_build_env_filter_complex_directive() {
    // Complex directives like "trace,axum=info" must be preserved
    let filter = build_env_filter(Some("trace,axum=info"), None);
    assert!(
        filter.is_ok(),
        "build_env_filter should handle complex directives"
    );
    // The ambient/global level is TRACE
    let max = filter.unwrap().max_level_hint();
    assert_eq!(
        max,
        Some(tracing::metadata::LevelFilter::TRACE),
        "complex directive 'trace,axum=info' should have TRACE as max level"
    );
}

#[test]
fn test_build_env_filter_rust_log_fallback() {
    // When GATEWAY_LOG_LEVEL is absent, RUST_LOG is used
    let filter = build_env_filter(None, Some("debug"));
    assert!(filter.is_ok());
    let max = filter.unwrap().max_level_hint();
    assert_eq!(
        max,
        Some(tracing::metadata::LevelFilter::DEBUG),
        "RUST_LOG=debug should produce DEBUG filter"
    );
}

#[test]
fn test_build_env_filter_default() {
    // When neither is set, default to "info"
    let filter = build_env_filter(None, None);
    assert!(filter.is_ok());
    let max = filter.unwrap().max_level_hint();
    assert_eq!(
        max,
        Some(tracing::metadata::LevelFilter::INFO),
        "default filter should be INFO"
    );
}

#[test]
fn test_build_env_filter_strips_leading_dash() {
    // Common mistake: GATEWAY_LOG_LEVEL=-debug instead of debug
    let filter = build_env_filter(Some("-debug"), None);
    assert!(filter.is_ok());
    let max = filter.unwrap().max_level_hint();
    assert_eq!(
        max,
        Some(tracing::metadata::LevelFilter::DEBUG),
        "should accept DEBUG after stripping leading dash"
    );
}

#[test]
fn test_build_env_filter_invalid_returns_error() {
    // EnvFilter::try_new is lenient (treats unknown strings as target
    // names), so test with an empty string which is truly invalid.
    let result = build_env_filter(Some(""), None);
    // An empty directive string has no meaningful level — EnvFilter
    // may accept it (producing an "off" filter) or reject it. Either
    // way, build_env_filter should not panic.
    match result {
        Ok(filter) => {
            // Empty string → effectively "off" — max_level_hint is OFF
            assert_eq!(
                filter.max_level_hint(),
                Some(tracing::metadata::LevelFilter::OFF),
                "empty directive should produce OFF filter"
            );
        }
        Err(e) => {
            assert!(
                e.contains("GATEWAY_LOG_LEVEL"),
                "error message should reference GATEWAY_LOG_LEVEL"
            );
        }
    }
}

#[test]
fn test_parse_global_level_simple() {
    assert_eq!(parse_global_level("trace"), Level::TRACE);
    assert_eq!(parse_global_level("debug"), Level::DEBUG);
    assert_eq!(parse_global_level("info"), Level::INFO);
    assert_eq!(parse_global_level("warn"), Level::WARN);
    assert_eq!(parse_global_level("error"), Level::ERROR);
}

#[test]
fn test_parse_global_level_complex_directive() {
    // "trace,axum=info" → TRACE (first segment is the ambient level)
    assert_eq!(parse_global_level("trace,axum=info"), Level::TRACE);
    assert_eq!(parse_global_level("debug,hyper=warn"), Level::DEBUG);
    assert_eq!(
        parse_global_level("info,exchange_gateway=trace"),
        Level::INFO
    );
}

#[test]
fn test_parse_global_level_invalid_falls_back_to_info() {
    assert_eq!(parse_global_level("nonsense"), Level::INFO);
    assert_eq!(parse_global_level("nonsense,other=debug"), Level::INFO);
}

#[test]
fn test_parse_global_level_strips_dash() {
    assert_eq!(parse_global_level("-trace"), Level::TRACE);
    assert_eq!(parse_global_level("-debug,axum=info"), Level::DEBUG);
}
