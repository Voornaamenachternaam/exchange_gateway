use super::{
    MAX_SIEVE_SCRIPT_BYTES, PropertyTag, PropertyType, PropertyValue, RIGHTS_CREATE,
    RIGHTS_FOLDER_OWNER, RIGHTS_FOLDER_VISIBLE, RIGHTS_READ_ANY, RuleAction, ST_ENABLED, ST_ERROR,
    ST_EXIT_LEVEL, StoredRule, decode_rule_actions, jmap_rights_to_mapi, mapi_rights_to_jmap,
    parse_rules, render_script, rules_to_block, strip_rules_block, truncate_script_to_headers,
};
use crate::mapi::restrict::FuzzyLevel;

fn sample_rule() -> StoredRule {
    StoredRule {
        id: 0x1122_3344_5566_7788,
        name: "move alice".to_string(),
        sequence: 1,
        state: ST_ENABLED | ST_EXIT_LEVEL,
        level: 0,
        user_flags: 7,
        provider: "MSFT: Exchange Rules".to_string(),
        provider_data: vec![1, 2, 3],
        // resContent: subject contains "foo"
        condition: {
            let rst = crate::mapi::restrict::SRestriction::Content {
                fuzzy_level: crate::mapi::restrict::FuzzyLevel::from_u16(
                    crate::mapi::restrict::FuzzyLevel::FL_SUBSTRING,
                ),
                content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
                property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
                value: PropertyValue::String("foo".into()),
            };
            let mut c = Vec::new();
            rst.encode(&mut c);
            c
        },
        // 1 action: OP_MOVE to folder id 0x0102030405060708, in this store.
        actions: {
            let mut a = Vec::new();
            a.extend_from_slice(&1u16.to_le_bytes());
            let mut block = Vec::new();
            block.push(0x01); // OP_MOVE
            block.extend_from_slice(&0u32.to_le_bytes()); // flavor
            block.extend_from_slice(&0u32.to_le_bytes()); // flags
            block.push(1); // in this store
            block.extend_from_slice(&0u16.to_le_bytes()); // store eid len
            block.extend_from_slice(&8u16.to_le_bytes()); // folder eid len
            block.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
            let len = u16::try_from(block.len()).unwrap();
            a.extend_from_slice(&len.to_le_bytes());
            a.extend_from_slice(&block);
            a
        },
    }
}

#[test]
fn block_round_trip() {
    let rules = vec![sample_rule()];
    let block = rules_to_block(&rules).join("\n");
    let script = format!("vacation \"hi\";\n{block}\n# MAPI-RULES-END");
    let parsed = parse_rules(&script);
    assert_eq!(parsed, rules);
}

#[test]
fn strip_preserves_other_content() {
    let script = "require [\"vacation\"];\nvacation \"away\";\n# MAPI-RULES-BEGIN v1\n# ff\n# MAPI-RULES-END\n";
    let stripped = strip_rules_block(script);
    assert!(stripped.contains("vacation \"away\";"));
    assert!(!stripped.contains("MAPI-RULES"));
}

#[test]
fn render_generates_fileinto_and_stop() {
    let (script, rules) = render_script("vacation \"away\";\n", &[sample_rule()], &|id| {
        (id == 0x0102_0304_0506_0708).then(|| "mbox-42".to_string())
    });
    assert!(script.contains("vacation \"away\";"));
    assert!(script.contains("header :contains :comparator \"i;octet\" \"Subject\" \"foo\""));
    assert!(script.contains("fileinto \"mbox-42\";"));
    assert!(script.contains("stop;"));
    assert_eq!(rules[0].state & ST_ERROR, 0);
    // The rendered script re-parses to the same rules.
    let reparsed = parse_rules(&script);
    assert_eq!(reparsed.len(), 1);
    assert_eq!(reparsed[0].name, "move alice");
}

#[test]
fn unresolvable_destination_marks_st_error() {
    let (script, rules) = render_script("", &[sample_rule()], &|_| None);
    assert!(rules[0].state & ST_ERROR != 0);
    assert!(script.contains("not server-executable"));
    assert!(!script.contains("fileinto"));
}

#[test]
fn actions_decode_move() {
    let rule = sample_rule();
    let actions = decode_rule_actions(&rule.actions).expect("decode");
    assert_eq!(
        actions,
        vec![RuleAction::Move {
            dest_folder_id: 0x0102_0304_0506_0708
        }]
    );
}

#[test]
fn rights_mapping_roundtrip_subset() {
    let jmap = mapi_rights_to_jmap(RIGHTS_READ_ANY | RIGHTS_CREATE | RIGHTS_FOLDER_OWNER);
    assert_eq!(jmap["mayReadItems"], serde_json::json!(true));
    assert_eq!(jmap["mayDelete"], serde_json::json!(true));
    let back = jmap_rights_to_mapi(&jmap);
    assert!(back & RIGHTS_READ_ANY != 0);
    assert!(back & RIGHTS_CREATE != 0);
    assert!(back & RIGHTS_FOLDER_OWNER != 0);
    assert!(back & RIGHTS_FOLDER_VISIBLE != 0);
}

/// A FULLSTRING body restriction is an exact-body test, not a substring
/// search: translating it to `body :contains` fired on every message that
/// merely mentioned the phrase.
#[test]
fn body_filter_fullstring_is_not_a_substring_match() {
    let r = crate::mapi::restrict::SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_FULLSTRING),
        content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
        property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
        value: PropertyValue::String("needle".into()),
    };
    let expr = super::sieve_test(&r, &mut Vec::new()).expect("translatable");
    assert!(expr.starts_with("body :is"), "{expr}");
    assert!(!expr.contains(":contains"), "{expr}");
}

/// A prefix body test must escape the `:matches` glob metacharacters before
/// appending the wildcard, or `a*b` becomes a wildcard of its own.
#[test]
fn body_filter_prefix_escapes_glob_metacharacters() {
    let r = crate::mapi::restrict::SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_PREFIX),
        content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
        property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
        value: PropertyValue::String("a*b?c".into()),
    };
    let expr = super::sieve_test(&r, &mut Vec::new()).expect("translatable");
    assert!(expr.starts_with("body :matches"), "{expr}");
    assert!(expr.contains(r"a\\*b\\?c*"), "{expr}");
}

/// `FuzzyLevelLow` is only defined for 0/1/2 ([MS-OXCDATA] §2.12.4.1). A value
/// like 3 has both the substring and prefix bits set; rendering it as a
/// prefix/substring filter would fire on mail MAPI does not select, so the
/// rule must become ST_ERROR instead.
#[test]
fn undefined_fuzzy_precision_becomes_st_error() {
    for tag in [0x0037u16, 0x1000u16] {
        let r = crate::mapi::restrict::SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_u16(0x0003),
            content_tag: PropertyTag::new(PropertyType::PTYP_STRING, tag),
            property_tag: PropertyTag::new(PropertyType::PTYP_STRING, tag),
            value: PropertyValue::String("needle".into()),
        };
        assert!(
            super::sieve_test(&r, &mut Vec::new()).is_none(),
            "undefined FuzzyLevelLow=3 must not render (tag {tag:#06x})"
        );
    }
}

/// A `body` test without `require "body"` makes the backend reject the WHOLE
/// script (RFC 5228 §3.2), so every rule would stop running — including the
/// ones with no body condition. The rendered script must declare it.
#[test]
fn body_condition_requires_the_body_extension() {
    let mut rule = sample_rule();
    // MarkAsRead (not Move): a body condition paired with Move is refused (see
    // `move_rule_with_body_condition_is_refused`), so render the body test with
    // an action that does not discard or misfile.
    rule.actions = {
        let mut a = Vec::new();
        a.extend_from_slice(&1u16.to_le_bytes());
        let mut block = Vec::new();
        block.push(0x0B); // OP_MARK_AS_READ
        block.extend_from_slice(&0u32.to_le_bytes()); // flavor
        block.extend_from_slice(&0u32.to_le_bytes()); // flags
        a.extend_from_slice(&u16::try_from(block.len()).unwrap().to_le_bytes());
        a.extend_from_slice(&block);
        a
    };
    rule.condition = {
        let rst = crate::mapi::restrict::SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_FULLSTRING),
            content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
            property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
            value: PropertyValue::String("needle".into()),
        };
        let mut c = Vec::new();
        rst.encode(&mut c);
        c
    };
    let (script, rules) = render_script("", &[rule], &|_| Some("Archive".to_string()));
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].state & ST_ERROR, 0, "rule must stay executable");
    let require_line = script
        .lines()
        .find(|l| l.starts_with("require ["))
        .expect("a require line");
    assert!(
        require_line.contains("\"body\""),
        "the body test needs its extension declared: {require_line}\n{script}"
    );
    assert!(script.contains("body :is"), "{script}");
}

/// RFC 5173 §5: Sieve's default `:text` transform on `body` matches EVERY
/// text part, while MAPI's PR_BODY is a single value. A Delete rule whose body
/// condition matches a secondary part could discard a message MAPI keeps, so
/// such a rule is refused (ST_ERROR) rather than rendered as `discard`.
#[test]
fn delete_rule_with_body_condition_is_refused() {
    let mut rule = sample_rule();
    rule.condition = {
        let rst = crate::mapi::restrict::SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_FULLSTRING),
            content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
            property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
            value: PropertyValue::String("needle".into()),
        };
        let mut c = Vec::new();
        rst.encode(&mut c);
        c
    };
    rule.actions = {
        let mut a = Vec::new();
        a.extend_from_slice(&1u16.to_le_bytes());
        let mut block = Vec::new();
        block.push(0x0A); // OP_DELETE
        block.extend_from_slice(&0u32.to_le_bytes());
        block.extend_from_slice(&0u32.to_le_bytes());
        a.extend_from_slice(&u16::try_from(block.len()).unwrap().to_le_bytes());
        a.extend_from_slice(&block);
        a
    };
    let (script, rules) = render_script("", &[rule], &|_| None);
    assert_eq!(rules.len(), 1);
    assert_ne!(
        rules[0].state & ST_ERROR,
        0,
        "a discarding rule with a body condition is not server-executable"
    );
    assert!(
        !script.contains("discard"),
        "must not render a discard:\n{script}"
    );
    assert!(
        !script.contains("body :is"),
        "must not render the body test:\n{script}"
    );
}

/// A Move rule with an inexact body condition would `fileinto` a message whose
/// PR_BODY does not match (a secondary text part matched), so it is refused
/// (ST_ERROR) rather than misfiling mail MAPI would leave in place.
#[test]
fn move_rule_with_body_condition_is_refused() {
    let mut rule = sample_rule(); // Move action (fileinto)
    rule.condition = {
        let rst = crate::mapi::restrict::SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_FULLSTRING),
            content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
            property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x1000),
            value: PropertyValue::String("needle".into()),
        };
        let mut c = Vec::new();
        rst.encode(&mut c);
        c
    };
    let (script, rules) = render_script("", &[rule], &|_| Some("Archive".to_string()));
    assert_eq!(rules.len(), 1);
    assert_ne!(
        rules[0].state & ST_ERROR,
        0,
        "a Move rule with a body condition is not server-executable"
    );
    assert!(
        !script.contains("fileinto"),
        "must not render a fileinto:\n{script}"
    );
}

/// A `require`-looking line inside a multi-line string is vacation reply DATA,
/// not a top-level declaration: stripping it would corrupt the reply body, and
/// the real top-level `require` must still be extracted.
/// A quoted word in a trailing `#` comment on a `require` line is DATA, not a
/// Sieve capability: only the operand list is extracted.
#[test]
fn require_operands_ignore_a_trailing_comment() {
    let base = "require [\"body\"]; # \"vacation\" is just a comment\nkeep;\n";
    let (kept, exts) = super::take_require_extensions(base);
    assert_eq!(
        exts,
        vec!["body".to_string()],
        "only the operand list counts"
    );
    assert!(kept.contains("keep;"), "the base command survives: {kept}");
}

#[test]
fn require_inside_a_multiline_string_is_preserved() {
    let base = "require [\"vacation\"];\nvacation text:\nA note:\nrequire [\"body\"];\n.\n";
    let (script, _rules) = render_script(base, &[sample_rule()], &|_| Some("Archive".to_string()));
    let require_line = script
        .lines()
        .find(|l| l.starts_with("require ["))
        .expect("a require line");
    assert!(
        !require_line.contains("\"body\""),
        "a require inside the text: string must not be treated as a declaration: {require_line}"
    );
    assert!(
        script.contains("require [\"body\"];"),
        "the in-body line is preserved verbatim:\n{script}"
    );
}

/// A `require`-looking line inside a bracketed comment is a comment, not a
/// declaration; it must be preserved and not merged into the top-level
/// `require`.
#[test]
fn require_inside_a_block_comment_is_preserved() {
    let base = "/*\nrequire [\"body\"];\n*/\nrequire [\"vacation\"];\nvacation \"away\";\n";
    let (script, _rules) = render_script(base, &[], &|_| None);
    let require_line = script
        .lines()
        .find(|l| l.starts_with("require ["))
        .expect("a require line");
    assert!(
        !require_line.contains("\"body\""),
        "a require inside a comment must not be extracted: {require_line}"
    );
    assert!(
        script.contains("require [\"body\"];"),
        "the commented line is preserved:\n{script}"
    );
}

/// A base script that already contains a command (e.g. a `vacation` action)
/// must not end up with the generated `require` AFTER it: RFC 5228 §3.2
/// requires every `require` to precede all executable commands. The gateway's
/// extensions are merged with the base's and hoisted to the top.
#[test]
fn generated_require_precedes_retained_base_commands() {
    let base = "require [\"vacation\"];\nvacation \"away\";\n";
    let (script, _rules) = render_script(base, &[sample_rule()], &|id| {
        (id == 0x0102_0304_0506_0708).then(|| "mbox-42".to_string())
    });
    let req_pos = script.find("require [").expect("a require line");
    let cmd_pos = script
        .find("vacation \"away\";")
        .expect("the base command is retained");
    assert!(
        req_pos < cmd_pos,
        "require must precede the retained command:\n{script}"
    );
    let require_line = script
        .lines()
        .find(|l| l.starts_with("require ["))
        .expect("require line");
    assert!(
        require_line.contains("\"vacation\""),
        "the base's own extension survives the merge: {require_line}"
    );
    assert!(
        require_line.contains("\"fileinto\""),
        "the gateway's extension is merged in: {require_line}"
    );
    // Re-rendering the output must not duplicate the require line.
    let (script2, _) = render_script(&script, &[sample_rule()], &|id| {
        (id == 0x0102_0304_0506_0708).then(|| "mbox-42".to_string())
    });
    assert_eq!(
        script2.matches("require [").count(),
        1,
        "exactly one require after a re-render:\n{script2}"
    );
}

/// FL_IGNORENONSPACE folds combining marks (`café` matches `cafe`); no Sieve
/// comparator does that, so the rule must become ST_ERROR rather than an octet
/// test that silently selects a different set of messages.
/// Encode a `Subject` content restriction with the given fuzzy level and value.
fn subject_content_condition(fuzzy_level: FuzzyLevel, value: &str) -> Vec<u8> {
    let rst = crate::mapi::restrict::SRestriction::Content {
        fuzzy_level,
        content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
        property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
        value: PropertyValue::String(value.into()),
    };
    let mut c = Vec::new();
    rst.encode(&mut c);
    c
}

#[test]
fn nonspace_fuzzy_modifier_is_not_falsely_translated() {
    // The action resolves, so ST_ERROR can only come from the CONDITION — a
    // failing action no longer masks a removed guard.
    let resolve = |_: u64| Some("Inbox".to_string());

    // Control: the SAME predicate without FL_IGNORENONSPACE is faithfully
    // translatable (case-sensitive `i;octet` handles the non-ASCII value), so
    // it must emit a header test and leave ST_ERROR clear.
    let mut control = sample_rule();
    control.condition =
        subject_content_condition(FuzzyLevel::from_u16(FuzzyLevel::FL_FULLSTRING), "café");
    let (script, rules) = render_script("", &[control], &resolve);
    assert_eq!(rules.len(), 1);
    assert_eq!(
        rules[0].state & ST_ERROR,
        0,
        "the control predicate must translate cleanly:\n{script}"
    );
    assert!(
        script.contains("header :is"),
        "the control emits a header test:\n{script}"
    );

    // Guard: adding FL_IGNORENONSPACE makes the predicate unrepresentable, so
    // the rule becomes ST_ERROR even though its action resolves.
    let mut rule = sample_rule();
    rule.condition = subject_content_condition(
        FuzzyLevel::from_wire(FuzzyLevel::FL_FULLSTRING, FuzzyLevel::FL_IGNORENONSPACE),
        "café",
    );
    let (script, rules) = render_script("", &[rule], &resolve);
    assert_eq!(rules.len(), 1);
    assert!(
        rules[0].state & ST_ERROR != 0,
        "an unrepresentable fuzzy modifier must set ST_ERROR"
    );
    assert!(
        !script.contains("header :is"),
        "no header test may be emitted for an unrepresentable modifier:\n{script}"
    );
}

/// Without FL_IGNORECASE a MAPI header test is case-SENSITIVE; Sieve's default
/// comparator folds ASCII case, so the octet comparator must be pinned.
#[test]
fn case_sensitive_header_filter_uses_the_octet_comparator() {
    let r = crate::mapi::restrict::SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_SUBSTRING),
        content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
        property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
        value: PropertyValue::String("Foo".into()),
    };
    let expr = super::sieve_test(&r, &mut Vec::new()).expect("translatable");
    assert!(expr.contains(r#":comparator "i;octet""#), "{expr}");
}

/// FL_IGNORECASE keeps the default (case-insensitive) comparator.
#[test]
fn case_insensitive_header_filter_uses_the_default_comparator() {
    let r = crate::mapi::restrict::SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_SUBSTRING, FuzzyLevel::FL_IGNORECASE),
        content_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
        property_tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
        value: PropertyValue::String("Foo".into()),
    };
    let expr = super::sieve_test(&r, &mut Vec::new()).expect("translatable");
    assert!(!expr.contains(":comparator"), "{expr}");
}

/// MAPI FL_IGNORECASE folds Unicode case, but Sieve's default
/// `i;ascii-casemap` folds only ASCII, so a non-ASCII ignore-case value would
/// select a different set of messages and must become ST_ERROR.
#[test]
fn non_ascii_ignore_case_is_refused() {
    let resolve = |_: u64| Some("Inbox".to_string());
    let mut rule = sample_rule();
    rule.condition = subject_content_condition(
        FuzzyLevel::from_wire(FuzzyLevel::FL_FULLSTRING, FuzzyLevel::FL_IGNORECASE),
        "café",
    );
    let (script, rules) = render_script("", &[rule], &resolve);
    assert!(
        rules[0].state & ST_ERROR != 0,
        "a non-ASCII ignore-case predicate must set ST_ERROR:\n{script}"
    );
    assert!(!script.contains("header :is"));

    // Control: the SAME ignore-case value in ASCII translates cleanly.
    let mut ok = sample_rule();
    ok.condition = subject_content_condition(
        FuzzyLevel::from_wire(FuzzyLevel::FL_FULLSTRING, FuzzyLevel::FL_IGNORECASE),
        "cafe",
    );
    let (script, rules) = render_script("", &[ok], &resolve);
    assert_eq!(
        rules[0].state & ST_ERROR,
        0,
        "ASCII ignore-case translates:\n{script}"
    );
    assert!(script.contains("header :is"));
}

#[test]
fn truncate_script_to_headers_keeps_a_fitting_script_verbatim() {
    let script = "require [\"fileinto\"];\nkeep;\n";
    assert_eq!(truncate_script_to_headers(script, 1024), script);
}

#[test]
fn truncate_script_to_headers_keeps_only_the_require_block() {
    // Stalwart v1.2.2+ refuses an oversized SieveScript blob outright; the
    // gateway must still write a valid script (its `require` header).
    let script = concat!(
        "require [\"fileinto\",\"imap4flags\"];\n",
        "if header :contains \"subject\" \"a\" { fileinto \"A\"; }\n",
        "if header :contains \"subject\" \"b\" { fileinto \"B\"; }\n"
    );
    let capped = truncate_script_to_headers(script, 40);
    assert!(capped.len() <= 40, "capped script too large: {capped:?}");
    assert!(capped.starts_with("require ["));
    assert!(!capped.contains("fileinto \"A\";"));
    assert!(capped.ends_with('\n'));
}

#[test]
fn truncate_script_to_headers_handles_a_multi_line_require() {
    let script = concat!(
        "require [\n",
        "  \"fileinto\",\n",
        "  \"imap4flags\"\n",
        "];\n",
        "keep;\n"
    );
    let capped = truncate_script_to_headers(script, 40);
    assert_eq!(
        capped, "require [\n  \"fileinto\",\n  \"imap4flags\"\n];\n",
        "the require block is kept whole even past the cap"
    );
    assert!(!capped.contains("keep;"));
}

#[test]
fn max_sieve_script_bytes_is_far_above_a_realistic_rule_set() {
    // A realistic Outlook rule set renders to a few KiB; the cap only has to
    // catch a pathological one, so it must not be tight.
    let realistic = render_script("", &[sample_rule()], &|_| Some("Archive".to_string()));
    assert!(
        realistic.0.len() * 8 < MAX_SIEVE_SCRIPT_BYTES,
        "cap {} is too tight for a {} byte script",
        MAX_SIEVE_SCRIPT_BYTES,
        realistic.0.len()
    );
}

#[test]
fn truncate_script_bound_is_exact_at_the_ceiling() {
    // `<= max_bytes` keeps the script untouched: exactly at the cap is NOT a
    // truncation (a `>=` mutation would silently drop every rule here).
    let script = "require [\"fileinto\"];\nkeep;\n";
    let exact = script.len();
    assert_eq!(truncate_script_to_headers(script, exact), script);
    assert_ne!(
        truncate_script_to_headers(script, exact - 1),
        script,
        "one byte below the cap must truncate"
    );
}
