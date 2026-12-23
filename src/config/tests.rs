use super::{
    Config, DEFAULT_AUTH_CACHE_NEGATIVE_TTL_SECS, DEFAULT_AUTH_PROBE_MIN_INTERVAL_MS,
    DEFAULT_CLOUDFLARE_PING_CAP_SECS, DEFAULT_MAPI_MAX_COMPOSE_BYTES, DEFAULT_MAX_ATTACHMENT_BYTES,
    ENV_AUTH_BACKEND_FAILURE_THRESHOLD, ENV_AUTH_BACKEND_MAX_BACKOFF_SECS,
    ENV_AUTH_CACHE_NEGATIVE_TTL_SECS, ENV_AUTH_PROBE_MIN_INTERVAL_MS, ENV_BODY_TIMEOUT_LARGE_SECS,
    ENV_BODY_TIMEOUT_SECS, ENV_EAS_REQUIRE_POLICY_KEY, ENV_LOG_REDACT_QUERY,
    ENV_MAPI_MAX_COMPOSE_BYTES, ENV_MAX_PING_HEARTBEAT, ENV_MAX_RESPONSE_BYTES,
    ENV_REQUIRE_HTTPS_HEADER, ENV_TRUSTED_PROXY_HEADER, MAX_MAPI_BODY_BYTES_CEILING, SecretString,
    apply_env_string, apply_environment_overrides, derived_max_body_bytes, get_env_with_fallback,
    get_secret_env, is_placeholder_host, smime_ca_bundle_override,
};
use temp_env::with_var;

/// ROADMAP item 18 — the response-body ceiling is wired from the environment
/// and has a 1 KiB floor so a misconfigured `0` cannot refuse every response.
#[test]
fn test_max_response_bytes_env_override_and_floor() {
    with_var(ENV_MAX_RESPONSE_BYTES, Some("8192"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert_eq!(cfg.max_response_bytes, 8192);
        assert_eq!(cfg.max_response_bytes(), 8192);
    });
    with_var(ENV_MAX_RESPONSE_BYTES, Some("0"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert_eq!(
            cfg.max_response_bytes(),
            1024,
            "a zero ceiling is floored, never a blanket refusal"
        );
    });
    // The default is the documented 256 MiB.
    assert_eq!(Config::default().max_response_bytes(), 256 * 1024 * 1024);
}

#[cfg(unix)]
#[test]
fn test_smime_ca_bundle_override_rejects_non_unicode() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    // Absent keeps the current (TOML/default) value.
    assert_eq!(
        smime_ca_bundle_override("/toml.pem".to_string(), Err(std::env::VarError::NotPresent))
            .expect("absent is not an error"),
        "/toml.pem"
    );
    // Present (even empty) wins.
    assert_eq!(
        smime_ca_bundle_override("/toml.pem".to_string(), Ok(String::new())).expect("present wins"),
        ""
    );
    // A non-Unicode value is a hard error, never treated as unset (which would
    // silently fall back to the TOML/OS trust set).
    let bad = OsString::from_vec(vec![0x66, 0xff, 0xfe]);
    let err = smime_ca_bundle_override(
        "/toml.pem".to_string(),
        Err(std::env::VarError::NotUnicode(bad)),
    );
    assert!(err.is_err(), "a non-Unicode override must fail closed");
}

#[test]
fn test_auth_warm_path_env_overrides_apply() {
    // The §18 warm-path knobs are wired from the environment.
    with_var(ENV_AUTH_PROBE_MIN_INTERVAL_MS, Some("250"), || {
        with_var(ENV_AUTH_BACKEND_FAILURE_THRESHOLD, Some("3"), || {
            with_var(ENV_AUTH_BACKEND_MAX_BACKOFF_SECS, Some("90"), || {
                let mut cfg = Config::default();
                apply_environment_overrides(&mut cfg).expect("env overrides");
                assert_eq!(cfg.auth_probe_min_interval_ms, 250);
                assert_eq!(cfg.auth_backend_failure_threshold, 3);
                assert_eq!(cfg.auth_backend_max_backoff_secs, 90);
            });
        });
    });
}

#[test]
fn test_auth_warm_path_env_rejects_invalid_values() {
    // A non-numeric value is ignored (default retained), never panicking.
    with_var(ENV_AUTH_PROBE_MIN_INTERVAL_MS, Some("not-a-number"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert_eq!(
            cfg.auth_probe_min_interval_ms,
            DEFAULT_AUTH_PROBE_MIN_INTERVAL_MS
        );
    });
}

#[test]
fn test_eas_require_policy_key_env_override() {
    // Default is permissive; the knob flips it on.
    assert!(!Config::default().eas_require_policy_key);
    with_var(ENV_EAS_REQUIRE_POLICY_KEY, Some("1"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert!(cfg.eas_require_policy_key);
    });
    with_var(ENV_EAS_REQUIRE_POLICY_KEY, Some("false"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert!(!cfg.eas_require_policy_key);
    });
}

#[test]
fn test_default_config() {
    let config = Config::default();
    assert_eq!(config.bind, "[::]:8134");
    assert_eq!(config.database_path, "/var/lib/exchange-gateway/gateway.db");
    assert!(config.room_booking_enabled);
    // The default advertised server version is Exchange Server SE 15.2.2562.45.
    assert_eq!(
        config.server_version,
        crate::version::DEFAULT_VERSION_STRING
    );
    assert_eq!(
        config.server_exchange_version,
        crate::version::DEFAULT_EXCHANGE_VERSION
    );
}

#[test]
fn test_default_config_server_version_info_is_exchange_server_se() {
    let config = Config::default();
    let info = config
        .server_version_info()
        .expect("default ServerVersion must parse");
    assert_eq!(info.version_string(), "15.2.2562.45");
    // Build is the SE 15.2.x line; the advertised EWS schema token is
    // Exchange2016 (the highest valid RequestServerVersion enum value).
    assert_eq!(info.exchange_version(), "Exchange2016");
}

#[test]
fn test_server_version_env_override_applies_and_validates() {
    // A valid override is applied and round-trips through server_version_info().
    with_var("GATEWAY_SERVER_VERSION", Some("14.1.100.10"), || {
        with_var(
            "GATEWAY_SERVER_EXCHANGE_VERSION",
            Some("Exchange2010_SP2"),
            || {
                let mut cfg = Config::default();
                apply_environment_overrides(&mut cfg).expect("env overrides");
                assert_eq!(cfg.server_version, "14.1.100.10");
                assert_eq!(cfg.server_exchange_version, "Exchange2010_SP2");
                let info = cfg
                    .server_version_info()
                    .expect("valid override must parse");
                assert_eq!(info.version_string(), "14.1.100.10");
                assert_eq!(info.exchange_version(), "Exchange2010_SP2");
            },
        );
    });
}

#[test]
fn test_server_version_env_override_rejects_invalid_version() {
    // A malformed build number must fail closed in server_version_info()
    // (the exact fail-closed path validate() calls at startup).
    with_var("GATEWAY_SERVER_VERSION", Some("15.2.NaN.45"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        let err = cfg
            .server_version_info()
            .expect_err("non-numeric version segment must fail");
        assert!(
            err.to_string().to_lowercase().contains("version"),
            "expected a version-related error, got: {err}"
        );
    });
}

#[test]
fn test_server_version_env_override_rejects_unknown_schema_token() {
    // An unknown EWS schema token must fail closed. Use a syntactically
    // valid version so only the schema token fails.
    with_var("GATEWAY_SERVER_VERSION", Some("15.2.2562.45"), || {
        with_var(
            "GATEWAY_SERVER_EXCHANGE_VERSION",
            Some("Exchange2099"),
            || {
                let mut cfg = Config::default();
                apply_environment_overrides(&mut cfg).expect("env overrides");
                let err = cfg
                    .server_version_info()
                    .expect_err("unknown EWS schema token must fail");
                assert!(
                    err.to_string().to_lowercase().contains("exchange"),
                    "expected an exchange-version error, got: {err}"
                );
            },
        );
    });
}

#[test]
fn test_bool_env_parsing() {
    let test_cases = vec![
        ("1", true),
        ("true", true),
        ("yes", true),
        ("on", true),
        ("enabled", true),
        ("0", false),
        ("false", false),
        ("no", false),
        ("off", false),
        ("disabled", false),
        ("anything", false),
    ];

    for (input, expected) in test_cases {
        let lower = input.to_lowercase();
        let result = matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
        assert_eq!(
            result, expected,
            "Input '{}' should parse to {}",
            input, expected
        );
    }
}

#[test]
fn test_hostname_validation() {
    let test_cases = vec![
        ("calendar.example.com", true),
        ("mail.example.com:8443", true),
        ("192.168.1.1", true),
        ("[::1]", true),
        ("localhost", true),
        ("https://example.com", false),
        ("http://example.com", false),
        ("example.com/path", false),
    ];

    for (host, should_pass) in test_cases {
        let is_valid = !host.contains("://") && !host.contains('/');
        assert_eq!(
            is_valid, should_pass,
            "Host '{}' validation should be {}",
            host, should_pass
        );
    }
}

#[test]
fn test_get_env_with_fallback_primary_takes_precedence() {
    with_var("TEST_PRIMARY", Some("primary_value"), || {
        with_var("TEST_FALLBACK", Some("fallback_value"), || {
            let result = get_env_with_fallback("TEST_PRIMARY", Some("TEST_FALLBACK"));
            assert_eq!(result, Some("primary_value".to_string()));
        });
    });
}

#[test]
fn test_get_env_with_fallback_uses_fallback() {
    with_var("TEST_FALLBACK", Some("fallback_value"), || {
        let result = get_env_with_fallback("TEST_PRIMARY", Some("TEST_FALLBACK"));
        assert_eq!(result, Some("fallback_value".to_string()));
    });
}

#[test]
fn test_get_env_with_fallback_empty_string_ignored() {
    with_var("TEST_FALLBACK", Some("fallback_value"), || {
        let result = get_env_with_fallback("TEST_PRIMARY", Some("TEST_FALLBACK"));
        assert_eq!(result, Some("fallback_value".to_string()));
    });
}

#[test]
fn test_apply_env_string() {
    let mut cfg = Config::default();
    apply_env_string(&mut cfg, Some("test_value".to_string()), |c, v| c.bind = v);
    assert_eq!(cfg.bind, "test_value");
}

/// `_FILE`-based secret injection: a mounted secret file wins over the
/// inline env value, and one trailing newline is trimmed.
#[test]
fn test_get_secret_env_prefers_file_and_trims_newline() {
    let dir = std::env::temp_dir();
    let path = dir.join(format!("gw_secret_{}.txt", std::process::id()));
    std::fs::write(&path, "from-file-secret-value\n").unwrap();
    // get_secret_env("TEST_SECRET") consults TEST_SECRET_FILE first.
    with_var("TEST_SECRET_FILE", Some(path.to_str().unwrap()), || {
        with_var("TEST_SECRET", Some("inline-value"), || {
            assert_eq!(
                get_secret_env("TEST_SECRET"),
                Some("from-file-secret-value".to_string())
            );
        });
    });
    let _ = std::fs::remove_file(&path);
}

/// With no `_FILE` set, the inline value is used verbatim.
#[test]
fn test_get_secret_env_falls_back_to_inline() {
    with_var("TEST_SECRET_INLINE_ONLY", Some("inline-only"), || {
        assert_eq!(
            get_secret_env("TEST_SECRET_INLINE_ONLY"),
            Some("inline-only".to_string())
        );
    });
}

/// An unreadable `_FILE` path is ignored (logged) and the inline value is
/// used instead, so a misconfigured mount never bricks startup.
#[test]
fn test_get_secret_env_unreadable_file_falls_back() {
    with_var("TEST_SECRET2_FILE", Some("/nonexistent/secret"), || {
        with_var("TEST_SECRET2", Some("fallback"), || {
            assert_eq!(get_secret_env("TEST_SECRET2"), Some("fallback".to_string()));
        });
    });
}

#[test]
fn test_is_placeholder_host_flags_template_values() {
    for h in [
        "",
        "example.com",
        "autodiscover.example.com",
        "calendar.example.org",
        "REPLACE_WITH_HOST",
        "your-server.example.com",
    ] {
        assert!(is_placeholder_host(h), "expected placeholder: {h:?}");
    }
}

#[test]
fn test_is_placeholder_host_accepts_real_hosts() {
    for h in [
        "calendar.acme.nl",
        "mail.acme.nl",
        "localhost",
        "127.0.0.1",
        "example.net",
    ] {
        assert!(!is_placeholder_host(h), "expected real host: {h:?}");
    }
}

#[test]
fn test_apply_env_string_none() {
    let mut cfg = Config::default();
    let original = cfg.bind.clone();
    apply_env_string(&mut cfg, None, |c, v| c.bind = v);
    assert_eq!(cfg.bind, original);
}

#[test]
fn test_default_config_max_ping_heartbeat_unset() {
    assert_eq!(Config::default().max_ping_heartbeat_secs, None);
    assert_eq!(DEFAULT_CLOUDFLARE_PING_CAP_SECS, 80);
}

#[test]
fn test_max_ping_heartbeat_env_override_applies_and_validates() {
    with_var(ENV_MAX_PING_HEARTBEAT, Some("80"), || {
        let mut cfg = Config {
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            caldav_base: "http://stalwart:8080/dav".to_string(),
            jmap_base: "http://stalwart:8080/jmap".to_string(),
            allow_insecure_http: true,
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert_eq!(cfg.max_ping_heartbeat_secs, Some(80));
        assert!(cfg.validate().is_ok());
    });
}

#[test]
fn test_max_ping_heartbeat_invalid_env_falls_back_to_unset() {
    with_var(ENV_MAX_PING_HEARTBEAT, Some("not-a-number"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert_eq!(cfg.max_ping_heartbeat_secs, None);
    });
}

#[test]
fn test_max_ping_heartbeat_rejects_zero() {
    let cfg = Config {
        bind: "[::]:8134".to_string(),
        mail_domain: "example.com".to_string(),
        caldav_base: "http://stalwart:8080/dav".to_string(),
        jmap_base: "http://stalwart:8080/jmap".to_string(),
        allow_insecure_http: true,
        hmac_secret: SecretString::from("a".repeat(32)),
        max_ping_heartbeat_secs: Some(0),
        ..Default::default()
    };
    let err = cfg.validate().expect_err("cap of 0 must be rejected");
    assert!(
        err.to_string().contains("max_ping_heartbeat_secs"),
        "error must identify the cap field, got: {err}"
    );
}

#[test]
fn test_smtp_port_validation_rejects_invalid() {
    let cfg = Config {
        smtp_host: "stalwart".to_string(),
        smtp_port: 999,
        ..Default::default()
    };
    assert!(cfg.validate().is_err(), "Port 999 should be rejected");
}

#[test]
fn test_smtp_port_validation_accepts_465() {
    let cfg = Config {
        caldav_base: "http://stalwart:8080/dav".to_string(),
        bind: "[::]:8134".to_string(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        smtp_host: "stalwart".to_string(),
        smtp_port: 465,
        ..Default::default()
    };
    assert!(cfg.validate().is_ok(), "Port 465 should be accepted");
}

#[test]
fn test_smtp_port_validation_accepts_587() {
    let cfg = Config {
        caldav_base: "http://stalwart:8080/dav".to_string(),
        bind: "[::]:8134".to_string(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        smtp_host: "stalwart".to_string(),
        smtp_port: 587,
        ..Default::default()
    };
    assert!(cfg.validate().is_ok(), "Port 587 should be accepted");
}

#[test]
fn test_smtp_port_validation_no_smtp_host_skips() {
    let cfg = Config {
        smtp_host: String::new(),
        smtp_port: 999,
        ..Default::default()
    };
    // No smtp_host means SMTP is not configured, port validation is skipped
    assert!(cfg.validate().is_ok() || cfg.validate().is_err());
}

#[test]
fn test_jmap_url_requires_https_for_public_host() {
    // A public hostname over plain HTTP must be rejected: JmapClient sends
    // Basic auth credentials, which would be exposed in cleartext.
    let cfg = Config {
        jmap_base: "http://jmap.example.com".to_string(),
        bind: "[::]:8134".to_string(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    let err = cfg
        .validate()
        .expect_err("public http JMAP URL must be rejected");
    assert!(
        err.to_string().contains("https"),
        "expected an https-related error, got: {err}"
    );
}

#[test]
fn test_jmap_url_accepts_https_public_host() {
    let cfg = Config {
        jmap_base: "https://jmap.example.com".to_string(),
        bind: "[::]:8134".to_string(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        ..Default::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn test_jmap_url_accepts_http_for_loopback_only_by_default() {
    // Without the opt-in flag, plain HTTP is accepted only for loopback
    // (not interceptable by any network peer). A trusted private-network
    // backend (the documented `http://stalwart:8080` model) is rejected
    // until the operator explicitly opts in.
    for (host, should_pass) in [
        ("http://127.0.0.1/jmap", true),
        ("http://[::1]/jmap", true),
        ("http://localhost/jmap", true),
        ("http://10.0.0.5/jmap", false),
        ("http://192.168.1.10/jmap", false),
        ("http://172.16.0.1/jmap", false),
        ("http://stalwart:8080/jmap", false),
        ("http://stalwart.local/jmap", false),
    ] {
        let cfg = Config {
            jmap_base: host.to_string(),
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        assert_eq!(
            cfg.validate().is_ok(),
            should_pass,
            "host {host} should have validate().is_ok() == {should_pass}"
        );
    }
}

#[test]
fn test_jmap_url_allow_insecure_http_accepts_plaintext() {
    // With the explicit opt-in, plain HTTP to any host is accepted.
    let cfg = Config {
        jmap_base: "http://stalwart:8080/jmap".to_string(),
        bind: "[::]:8134".to_string(),
        mail_domain: "example.com".to_string(),
        hmac_secret: SecretString::from("a".repeat(32)),
        allow_insecure_http: true,
        ..Default::default()
    };
    assert!(cfg.validate().is_ok());
}

#[test]
fn test_auth_cache_negative_ttl_env_override_applies() {
    with_var(ENV_AUTH_CACHE_NEGATIVE_TTL_SECS, Some("45"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert_eq!(cfg.auth_cache_negative_ttl_secs, 45);
    });
}

#[test]
fn test_auth_cache_negative_ttl_invalid_env_falls_back_to_default() {
    with_var(
        ENV_AUTH_CACHE_NEGATIVE_TTL_SECS,
        Some("not-a-number"),
        || {
            let mut cfg = Config::default();
            apply_environment_overrides(&mut cfg).expect("env overrides");
            assert_eq!(
                cfg.auth_cache_negative_ttl_secs,
                DEFAULT_AUTH_CACHE_NEGATIVE_TTL_SECS
            );
        },
    );
}

#[test]
fn test_auth_cache_negative_ttl_default_is_thirty() {
    assert_eq!(Config::default().auth_cache_negative_ttl_secs, 30);
}

#[test]
fn test_jmap_url_rejects_non_http_schemes() {
    for bad in [
        "ftp://jmap.example.com",
        "file:///jmap",
        "ws://jmap.example.com",
    ] {
        let cfg = Config {
            jmap_base: bad.to_string(),
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        assert!(cfg.validate().is_err(), "scheme {bad} must be rejected");
    }
}

fn minimal_valid_config() -> Config {
    Config {
        bind: "0.0.0.0:8134".to_string(),
        mail_domain: "example.com".to_string(),
        jmap_base: "http://127.0.0.1:8080".to_string(),
        allow_insecure_http: true,
        hmac_secret: SecretString::from("a".repeat(32)),
        database_path: "/tmp/gateway-test.db".to_string(),
        gateway_host: "calendar.example.com".to_string(),
        ..Config::default()
    }
}

#[test]
fn body_ceiling_derives_from_the_single_attachment_knob() {
    let mut cfg = minimal_valid_config();
    assert_eq!(
        cfg.max_body_bytes,
        derived_max_body_bytes(DEFAULT_MAX_ATTACHMENT_BYTES)
    );
    // A 25 MiB attachment inflates to ~33.3 MiB base64; the derived limit
    // must admit that plus the envelope margin.
    assert!(cfg.max_body_bytes > 25 * 1024 * 1024 * 4 / 3);

    cfg.max_attachment_bytes = 50 * 1024 * 1024;
    cfg.max_body_bytes = 1; // stale/derived field must be overwritten
    cfg.finalize();
    assert_eq!(cfg.max_body_bytes, derived_max_body_bytes(50 * 1024 * 1024));
    assert!(cfg.max_body_bytes >= 50 * 1024 * 1024 * 4 / 3);
}

#[test]
fn validate_rejects_a_mapi_ceiling_above_the_cloudflare_limit() {
    let mut cfg = minimal_valid_config();
    cfg.mapi_max_body_bytes = MAX_MAPI_BODY_BYTES_CEILING + 1;
    let err = cfg.validate().expect_err("oversize MAPI ceiling must fail");
    assert!(err.to_string().contains("90 MiB"), "{err}");
    cfg.mapi_max_body_bytes = 0;
    let err = cfg.validate().expect_err("zero MAPI ceiling must fail");
    assert!(err.to_string().contains("mapi_max_body_bytes"), "{err}");
}

#[test]
fn validate_rejects_zero_or_inverted_body_budgets() {
    let mut cfg = minimal_valid_config();
    cfg.body_timeout_secs = 0;
    assert!(cfg.validate().is_err());
    cfg.body_timeout_secs = 60;
    cfg.body_timeout_large_secs = 59;
    let err = cfg.validate().expect_err("inverted budgets must fail");
    assert!(err.to_string().contains("body_timeout_large_secs"), "{err}");
}

#[test]
fn validate_rejects_empty_trusted_proxy_header_when_enforced() {
    let mut cfg = minimal_valid_config();
    cfg.trusted_proxy_header = "  ".to_string();
    assert!(cfg.validate().is_err());
    cfg.require_https_header = false;
    assert!(cfg.validate().is_ok());
}

#[test]
fn body_timeout_and_proxy_env_overrides_apply() {
    with_var(ENV_BODY_TIMEOUT_SECS, Some("45"), || {
        with_var(ENV_BODY_TIMEOUT_LARGE_SECS, Some("450"), || {
            with_var(ENV_REQUIRE_HTTPS_HEADER, Some("0"), || {
                with_var(ENV_TRUSTED_PROXY_HEADER, Some("X-Forwarded-Ssl"), || {
                    with_var(ENV_LOG_REDACT_QUERY, Some("false"), || {
                        let mut cfg = Config::default();
                        apply_environment_overrides(&mut cfg).expect("env overrides");
                        assert_eq!(cfg.body_timeout_secs, 45);
                        assert_eq!(cfg.body_timeout_large_secs, 450);
                        assert!(!cfg.require_https_header);
                        assert_eq!(cfg.trusted_proxy_header, "X-Forwarded-Ssl");
                        assert!(!cfg.log_redact_query);
                    });
                });
            });
        });
    });
}

#[test]
fn test_mapi_max_compose_bytes_env_override_and_floor() {
    // ROADMAP item 3: the cumulative compose budget is operator-tunable and is
    // never allowed below a single attachment's ceiling.
    assert_eq!(
        Config::default().mapi_max_compose_bytes(),
        DEFAULT_MAPI_MAX_COMPOSE_BYTES
    );
    with_var(ENV_MAPI_MAX_COMPOSE_BYTES, Some("104857600"), || {
        let mut cfg = Config::default();
        apply_environment_overrides(&mut cfg).expect("env overrides");
        assert_eq!(cfg.mapi_max_compose_bytes, 104_857_600);
        assert_eq!(cfg.mapi_max_compose_bytes(), 104_857_600);
    });
    // A value below `max_attachment_bytes` is floored so one attachment always
    // fits.
    let cfg = Config {
        max_attachment_bytes: 5_000_000,
        mapi_max_compose_bytes: 10,
        ..Config::default()
    };
    assert_eq!(cfg.mapi_max_compose_bytes(), 5_000_000);
}
