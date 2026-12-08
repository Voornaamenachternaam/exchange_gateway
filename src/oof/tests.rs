use super::{
    ExternalAudience, NullOofManager, OofManager, OofSettings, SecretString, Utc,
    build_sieve_script, oof_settings_from_vacation, parse_vacation_replies, parse_vacation_window,
    vacation_from_oof,
};
use chrono::{Duration, Timelike};

#[tokio::test]
async fn test_null_oof_manager() {
    let manager = NullOofManager;
    let password = SecretString::from("pw".to_string());
    let settings = manager
        .get_oof_settings("user@example.com", &password)
        .await
        .unwrap();
    assert!(!settings.enabled);
    assert!(
        !manager
            .is_oof_active("user@example.com", &password)
            .await
            .unwrap()
    );
}

#[test]
fn vacation_round_trips_oof_settings() {
    let settings = OofSettings {
        enabled: true,
        external_audience: ExternalAudience::All,
        internal_reply: Some("I am away".to_string()),
        external_reply: Some("External only".to_string()),
        internal_body_type: 1,
        external_body_type: 1,
        start_time: Some(
            chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
                .unwrap()
                .with_timezone(&Utc),
        ),
        end_time: Some(
            chrono::DateTime::parse_from_rfc3339("2026-01-09T03:04:05Z")
                .unwrap()
                .with_timezone(&Utc),
        ),
    };
    let vr = vacation_from_oof(&settings);
    assert!(vr.is_enabled);
    // The internal reply wins when both are present.
    assert_eq!(vr.text_body.as_deref(), Some("I am away"));
    assert_eq!(vr.from_date.as_deref(), Some("2026-01-02T03:04:05Z"));
    assert_eq!(vr.to_date.as_deref(), Some("2026-01-09T03:04:05Z"));
    let back = oof_settings_from_vacation(vr);
    assert!(back.enabled);
    assert_eq!(back.internal_reply.as_deref(), Some("I am away"));
    assert_eq!(back.external_reply.as_deref(), Some("I am away"));
    assert_eq!(back.start_time, settings.start_time);
    assert_eq!(back.end_time, settings.end_time);
}

#[test]
fn vacation_disable_clears_schedule() {
    let settings = OofSettings {
        enabled: false,
        external_audience: ExternalAudience::All,
        internal_reply: None,
        external_reply: None,
        internal_body_type: 1,
        external_body_type: 1,
        start_time: None,
        end_time: None,
    };
    let vr = vacation_from_oof(&settings);
    assert!(!vr.is_enabled);
    assert!(vr.text_body.is_none());
    assert!(vr.from_date.is_none());
    assert!(vr.to_date.is_none());
}

#[test]
fn test_build_sieve_script_enabled() {
    let internal_reply = Some("Internal");
    let external_reply = Some("External");
    let start_time = Some(Utc::now());
    let end_time = Some(Utc::now() + Duration::days(7));
    let script = build_sieve_script(
        "example.com",
        internal_reply,
        external_reply,
        ExternalAudience::All,
        start_time,
        end_time,
    )
    .unwrap();
    assert!(script.contains("vacation"));
    assert!(script.contains("example.com"));
}

#[test]
fn test_build_sieve_script_disabled() {
    let internal_reply = None;
    let external_reply = None;
    let start_time = None;
    let end_time = None;
    let script = build_sieve_script(
        "example.com",
        internal_reply,
        external_reply,
        ExternalAudience::All,
        start_time,
        end_time,
    )
    .unwrap();
    assert!(!script.contains("vacation"));
    assert!(script.is_empty());
}

#[test]
fn test_build_sieve_script_audience_mismatch_returns_empty() {
    // `External` audience with only an internal reply produces no vacation
    // action; the script must be empty (disable OOF), not a `require`-only
    // script that would falsely report OOF as enabled.
    let script = build_sieve_script(
        "example.com",
        Some("Internal only"),
        None,
        ExternalAudience::External,
        None,
        None,
    )
    .unwrap();
    assert!(script.is_empty());
}

#[test]
fn test_build_sieve_script_date_range_uses_currentdate_and_relational() {
    let start = Utc::now();
    let end = start + Duration::days(1);
    let script = build_sieve_script(
        "example.com",
        Some("Internal"),
        Some("External"),
        ExternalAudience::All,
        Some(start),
        Some(end),
    )
    .unwrap();
    assert!(
        script.contains("\"relational\""),
        "relational capability required by :value"
    );
    assert!(
        script.contains("\"date\""),
        "date capability required by currentdate"
    );
    assert!(
        script.contains("currentdate :value \"ge\" \"iso8601\""),
        "lower bound uses currentdate"
    );
    assert!(
        script.contains("currentdate :value \"le\" \"iso8601\""),
        "upper bound uses currentdate"
    );
    // Timestamps must be ISO 8601 (`T` separator), not a space-separated form.
    assert!(script.contains('T'));
}

/// A rule NAME rendered inside the MAPI rules block can contain a
/// `currentdate :value …` clause. The window parser must stop at the block
/// boundary, so a rule name can never fabricate a scheduled absence.
#[test]
fn test_parse_vacation_window_ignores_rule_names_in_the_rules_block() {
    let script = format!(
        "require [\"vacation\"];\n\
             vacation :days 1 :subject \"Away\" \"body\";\n\
             {begin}\n\
             # rule 1: currentdate :value \"ge\" \"iso8601\" \"2026-01-01T00:00:00+0000\" currentdate :value \"le\" \"iso8601\" \"2026-01-05T00:00:00+0000\"\n\
             {end}\n",
        begin = crate::mapi::rules::BLOCK_BEGIN,
        end = "# MAPI-RULES-END",
    );
    assert_eq!(
        parse_vacation_window(&script),
        (None, None),
        "a rule name must never be reported as a scheduled OOF window"
    );
}

/// A genuine scheduled window in the OOF section still parses when the rules
/// block is appended after it.
#[test]
fn test_parse_vacation_window_still_parses_before_the_rules_block() {
    // The script carries whole seconds, so a sub-second `now()` would not
    // round-trip.
    let start = Utc::now()
        .with_nanosecond(0)
        .expect("nanosecond truncation");
    let end = start + Duration::days(2);
    let mut script = build_sieve_script(
        "example.com",
        Some("Internal"),
        Some("External"),
        ExternalAudience::All,
        Some(start),
        Some(end),
    )
    .unwrap();
    script.push('\n');
    script.push_str(crate::mapi::rules::BLOCK_BEGIN);
    script.push_str(
        "\n# rule 1: currentdate :value \"ge\" \"iso8601\" \"2001-01-01T00:00:00+0000\"\n",
    );
    script.push_str("# MAPI-RULES-END\n");
    let (parsed_start, parsed_end) = parse_vacation_window(&script);
    assert_eq!(
        parsed_start.map(|d| d.timestamp()),
        Some(start.timestamp()),
        "the OOF section's lower bound must still parse"
    );
    assert_eq!(
        parsed_end.map(|d| d.timestamp()),
        Some(end.timestamp()),
        "the OOF section's upper bound must still parse"
    );
}

/// The emitted bounds are UTC with a trailing `Z` (unambiguous for both
/// RFC 3339 and ISO 8601 parsers), and a script stored in the older
/// `+0000` form still parses to the same instant.
#[test]
fn test_vacation_window_bounds_are_utc_and_legacy_offsets_still_parse() {
    let start = chrono::DateTime::parse_from_rfc3339("2026-03-01T08:30:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let end = chrono::DateTime::parse_from_rfc3339("2026-03-03T17:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let script = build_sieve_script(
        "example.com",
        Some("Internal"),
        None,
        ExternalAudience::None,
        Some(start),
        Some(end),
    )
    .unwrap();
    assert!(
        script.contains("\"2026-03-01T08:30:00Z\"") && script.contains("\"2026-03-03T17:00:00Z\""),
        "bounds must be Z-suffixed UTC: {script}"
    );
    assert_eq!(parse_vacation_window(&script), (Some(start), Some(end)));

    let legacy = "if allof (currentdate :value \"ge\" \"iso8601\" \"2026-03-01T08:30:00+0000\",                       currentdate :value \"le\" \"iso8601\" \"2026-03-03T17:00:00+0000\") {\n}\n";
    assert_eq!(
        parse_vacation_window(legacy),
        (Some(start), Some(end)),
        "a previously stored +0000 window still parses"
    );
}

#[test]
fn test_parse_vacation_replies_maps_audiences() {
    let script = build_sieve_script(
        "example.com",
        Some("Internal body"),
        Some("External body"),
        ExternalAudience::All,
        None,
        None,
    )
    .unwrap();
    let (internal, external) = parse_vacation_replies(&script);
    assert_eq!(internal.as_deref(), Some("Internal body"));
    assert_eq!(external.as_deref(), Some("External body"));
}

#[test]
fn test_parse_vacation_replies_skips_require_capability() {
    // The `"vacation"` capability string inside `require [ ... ]` must not be
    // mistaken for a command; only the real command's body is recovered.
    let script = "require [\"vacation\", \"envelope\"];\nif allof (envelope :domain \"from\" \"example.com\") {\n  vacation :days 1 :subject \"Out of Office\" \"Only body\";\n}\n";
    let (internal, external) = parse_vacation_replies(script);
    assert_eq!(internal.as_deref(), Some("Only body"));
    assert_eq!(external, None);
}

#[test]
fn test_parse_vacation_replies_external_only() {
    let script = build_sieve_script(
        "example.com",
        None,
        Some("External only"),
        ExternalAudience::External,
        None,
        None,
    )
    .unwrap();
    let (internal, external) = parse_vacation_replies(&script);
    assert_eq!(internal, None);
    assert_eq!(external.as_deref(), Some("External only"));
}

#[test]
fn test_parse_vacation_replies_unescapes_sieve() {
    // `escape_sieve` turns `"` into `\"` (and folds newlines to spaces); the
    // parser must reverse the `\"` escape so the body round-trips.
    let script = build_sieve_script(
        "example.com",
        Some("Say \"hi\" now"),
        None,
        ExternalAudience::All,
        None,
        None,
    )
    .unwrap();
    let (internal, _external) = parse_vacation_replies(&script);
    assert_eq!(internal.as_deref(), Some("Say \"hi\" now"));
}

#[test]
fn test_parse_vacation_replies_no_vacation_returns_none() {
    assert_eq!(
        parse_vacation_replies("require [\"envelope\"];\n"),
        (None, None)
    );
    assert_eq!(parse_vacation_replies(""), (None, None));
}

#[test]
fn html_reply_is_stored_in_both_vacation_representations() {
    let settings = OofSettings {
        enabled: true,
        external_audience: ExternalAudience::All,
        internal_reply: Some("<p>I am <b>away</b></p>".to_string()),
        external_reply: None,
        internal_body_type: 2,
        external_body_type: 1,
        start_time: None,
        end_time: None,
    };
    let vr = vacation_from_oof(&settings);
    assert_eq!(vr.html_body.as_deref(), Some("<p>I am <b>away</b></p>"));
    assert_eq!(vr.text_body.as_deref(), Some("I am away"));
}

#[test]
fn vacation_html_reads_back_as_body_type_two_for_eas() {
    let vr = crate::jmap::VacationResponse {
        is_enabled: true,
        from_date: None,
        to_date: None,
        subject: None,
        text_body: Some("I am away".to_string()),
        html_body: Some("<p>I am <b>away</b></p>".to_string()),
    };
    let settings = oof_settings_from_vacation(vr);
    assert_eq!(settings.internal_body_type, 2);
    assert_eq!(settings.external_body_type, 2);
    assert_eq!(
        settings.internal_reply.as_deref(),
        Some("<p>I am <b>away</b></p>")
    );
}
