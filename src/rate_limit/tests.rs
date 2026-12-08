use super::{GLOBAL_KEY, header, is_unmetered_path, rate_limit_key};
use axum::http::HeaderMap;

/// §20: every health/metrics path container tooling can hit must skip
/// rate limiting; protocol surfaces stay metered.
#[test]
fn health_paths_are_unmetered() {
    for path in [
        "/health",
        "/health/live",
        "/health/ready",
        "/health/smoke",
        "/metrics",
    ] {
        assert!(is_unmetered_path(path), "{path} must skip rate limiting");
    }
    assert!(
        !is_unmetered_path("/healthprobe"),
        "prefix collisions must stay metered"
    );
    assert!(
        !is_unmetered_path("/Microsoft-Server-ActiveSync"),
        "protocol surface must stay metered"
    );
}

#[test]
fn key_prefers_cf_connecting_ip() {
    let mut headers = HeaderMap::new();
    headers.insert("cf-connecting-ip", "203.0.113.7".parse().unwrap());
    headers.insert("x-forwarded-for", "198.51.100.3, 10.0.0.1".parse().unwrap());
    assert_eq!(rate_limit_key(&headers), ("ip:203.0.113.7".into(), "ip"));
}

#[test]
fn key_falls_back_to_rfc7239_forwarded() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::FORWARDED,
        "for=\"198.51.100.9\";proto=https".parse().unwrap(),
    );
    assert_eq!(rate_limit_key(&headers), ("ip:198.51.100.9".into(), "ip"));
}

#[test]
fn key_falls_back_to_first_x_forwarded_for() {
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", "198.51.100.3, 10.0.0.1".parse().unwrap());
    assert_eq!(rate_limit_key(&headers), ("ip:198.51.100.3".into(), "ip"));
}

#[test]
fn key_is_global_without_identity() {
    let headers = HeaderMap::new();
    assert_eq!(rate_limit_key(&headers), (GLOBAL_KEY.into(), "global"));
}

#[test]
fn authorization_header_does_not_select_bucket() {
    let mut headers = HeaderMap::new();
    // "alice:secret" — must not influence keying before verification.
    headers.insert(
        header::AUTHORIZATION,
        "Basic YWxpY2U6c2VjcmV0".parse().unwrap(),
    );
    assert_eq!(rate_limit_key(&headers), (GLOBAL_KEY.into(), "global"));
}

#[test]
fn empty_ip_values_are_ignored() {
    let mut headers = HeaderMap::new();
    headers.insert("cf-connecting-ip", "".parse().unwrap());
    assert_eq!(rate_limit_key(&headers), (GLOBAL_KEY.into(), "global"));
}
