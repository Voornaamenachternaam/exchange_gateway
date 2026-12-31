// src/codec_lint_tests.rs

const DENY_ATTR: &str = "#![deny(\n    clippy::indexing_slicing,\n    clippy::arithmetic_side_effects,\n    clippy::cast_possible_truncation\n)]";

const CODECS: [(&str, &str); 19] = [
    ("src/wbxml.rs", include_str!("wbxml.rs")),
    ("src/oab.rs", include_str!("oab.rs")),
    ("src/util.rs", include_str!("util.rs")),
    ("src/ews/html.rs", include_str!("ews/html.rs")),
    ("src/ews/html/budget.rs", include_str!("ews/html/budget.rs")),
    ("src/mapi/encoding.rs", include_str!("mapi/encoding.rs")),
    ("src/mapi/namedprops.rs", include_str!("mapi/namedprops.rs")),
    ("src/mapi/transport.rs", include_str!("mapi/transport.rs")),
    ("src/mapi/restrict.rs", include_str!("mapi/restrict.rs")),
    ("src/mapi/data.rs", include_str!("mapi/data.rs")),
    ("src/mapi/converters.rs", include_str!("mapi/converters.rs")),
    ("src/mapi/fxics.rs", include_str!("mapi/fxics.rs")),
    (
        "src/mapi/fxics_apply.rs",
        include_str!("mapi/fxics_apply.rs"),
    ),
    ("src/mapi/nspi.rs", include_str!("mapi/nspi.rs")),
    ("src/mapi/rules.rs", include_str!("mapi/rules.rs")),
    ("src/mapi/store.rs", include_str!("mapi/store.rs")),
    ("src/mapi/rtf.rs", include_str!("mapi/rtf.rs")),
    ("src/mapi/tnef.rs", include_str!("mapi/tnef.rs")),
    ("src/mapi/logon.rs", include_str!("mapi/logon.rs")),
];

const LINT_NAMES: [&str; 3] = [
    "clippy::indexing_slicing",
    "clippy::arithmetic_side_effects",
    "clippy::cast_possible_truncation",
];

#[test]
fn codec_modules_carry_the_strict_lint_deny() {
    for (path, source) in CODECS {
        let first_code = source
            .lines()
            .find(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !trimmed.starts_with("//")
            })
            .unwrap_or_default();
        assert_eq!(
            first_code, "#![deny(",
            "{path}: first code line must be the A1 #![deny(...)]"
        );
        assert!(
            source.contains(DENY_ATTR),
            "{path}: A1 deny set must name all three lints in the canonical form"
        );
        assert!(
            !source.contains("#![forbid("),
            "{path}: use #![deny(...)], not #![forbid(...)], so a child cfg(test) module can opt out"
        );
        assert!(
            !source.contains("#![allow(clippy::"),
            "{path}: crate-level clippy allow defeats the A1 deny set"
        );
    }
}

/// Every `allow` naming one of the A1 lints must be a whole attribute
/// (`#[allow(...)]` possibly spanning lines) attached to a `#[cfg(test)]`
/// test module declaration. Scanning line-by-line misses multi-line
/// attributes, which is the form the codec files use; checking only the
/// preceding line would also accept a test-only function, which the policy
/// does not exempt.
#[test]
fn codec_lint_allows_are_test_scoped_only() {
    for (path, source) in CODECS {
        let lines: Vec<&str> = source.lines().collect();
        for (start, end, attribute) in allow_attributes(&lines) {
            if !names_a1(&attribute) {
                continue;
            }
            assert!(
                !attribute.starts_with("#!["),
                "{path}:{}: crate-level allow defeats the A1 deny set",
                start + 1
            );
            let previous = (0..start)
                .rev()
                .map(|idx| lines[idx].trim())
                .find(|line| !line.is_empty());
            assert_eq!(
                previous,
                Some("#[cfg(test)]"),
                "{path}:{}: allow naming an A1 lint must be scoped to a #[cfg(test)] item",
                start + 1
            );
            let next = lines
                .iter()
                .skip(end.saturating_add(1))
                .map(|line| line.trim())
                .find(|line| !line.is_empty());
            assert!(
                next.is_some_and(|line| {
                    line.starts_with("mod ") && (line.ends_with(';') || line.ends_with('{'))
                }),
                "{path}:{}: allow naming an A1 lint must be attached to a test module declaration (`mod tests;`)",
                start + 1
            );
        }
    }
}

/// `#[allow (clippy::indexing_slicing)]` is a valid spelling; the scanner
/// must not skip it just because `(` is not adjacent to `allow`.
#[test]
fn allow_attributes_accepts_space_before_paren() {
    let lines = ["#[allow (clippy::indexing_slicing)]", "mod tests;"];
    let found = allow_attributes(&lines);
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].0, found[0].1), (0, 0));
}

#[test]
fn allow_attributes_flags_inner_allows() {
    let lines = ["#![allow (clippy::indexing_slicing)]"];
    let found = allow_attributes(&lines);
    assert_eq!(found.len(), 1);
    assert!(found[0].2.starts_with("#!["));
}

#[test]
fn allow_attributes_accepts_block_comment_before_paren() {
    let lines = ["#[allow/* why */(clippy::indexing_slicing)]", "mod tests;"];
    let found = allow_attributes(&lines);
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].0, found[0].1), (0, 0));
}

#[test]
fn allow_attributes_accepts_nested_block_comment() {
    let lines = ["#[allow/* a /* b */ c */(clippy::indexing_slicing)]"];
    let found = allow_attributes(&lines);
    assert_eq!(found.len(), 1);
}

#[test]
fn allow_attributes_accepts_line_comment_before_paren() {
    let lines = ["#[allow // why", "(clippy::indexing_slicing)]"];
    let found = allow_attributes(&lines);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].1, 1);
}

#[test]
fn names_a1_ignores_path_whitespace() {
    assert!(names_a1("#[allow(clippy :: indexing_slicing)]"));
    assert!(names_a1("#[allow(clippy :: pedantic)]"));
    assert!(!names_a1("#[allow(clippy::needless_return)]"));
}

#[test]
fn allow_attributes_detects_cfg_attr() {
    let lines = ["#[cfg_attr(not(test), allow(clippy::indexing_slicing))]"];
    let found = allow_attributes(&lines);
    assert_eq!(found.len(), 1);
    assert!(names_a1(&found[0].2));
}

#[test]
fn allow_attributes_detects_midline_attribute() {
    let lines = ["fn a() {} #[allow(clippy::indexing_slicing)]"];
    let found = allow_attributes(&lines);
    assert_eq!(found.len(), 1);
    assert!(names_a1(&found[0].2));
}

/// Return `(start_line, end_line, joined_attribute_text)` for each
/// `#[allow(...)]`, `#![allow(...)]` or `#[cfg_attr(...)]`, joining
/// continuation lines until the closing `)]`.
fn allow_attributes(lines: &[&str]) -> Vec<(usize, usize, String)> {
    let mut found = Vec::new();
    let mut idx = 0;
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if !is_allow_or_cfg_attr(trimmed) {
            idx += 1;
            continue;
        }
        let start = idx;
        let mut attribute = String::with_capacity(lines[start].len());
        loop {
            let current = lines.get(idx).copied().map(str::trim).unwrap_or_default();
            attribute.push_str(current);
            if current.ends_with(")]") {
                break;
            }
            idx = idx.saturating_add(1);
            if idx >= lines.len() {
                break;
            }
        }
        found.push((start, idx, attribute));
        idx = idx.saturating_add(1);
    }
    found
}

/// True when the attribute names an A1 lint (or a whole group that contains
/// one), ignoring whitespace around `::` (a valid Rust path spelling).
fn names_a1(attribute: &str) -> bool {
    let compact: String = attribute.chars().filter(|ch| !ch.is_whitespace()).collect();
    ["clippy::pedantic", "clippy::restriction"]
        .iter()
        .chain(LINT_NAMES.iter())
        .any(|name| compact.contains(name))
}

/// `#[allow(...)]`, `#![allow(...)]` or `#[cfg_attr(..., allow(...))]`,
/// allowing whitespace and comments before the `(` (all valid Rust
/// spellings), including an attribute placed mid-line after another item.
/// `cfg_attr` is included so a conditionally-applied production allow is
/// still subject to the test-scoping guard.
fn is_allow_or_cfg_attr(line: &str) -> bool {
    let normalized = strip_block_comments(line);
    let normalized = match normalized.find("//") {
        Some(comment) => normalized.get(..comment).unwrap_or_default(),
        None => &normalized,
    };
    let normalized = normalized.trim();
    if let Some(rest) = normalized
        .strip_prefix("#![")
        .or_else(|| normalized.strip_prefix("#["))
    {
        return names_allow_or_cfg_attr(rest);
    }
    ["#[allow", "#![allow", "#[cfg_attr", "#![cfg_attr"]
        .iter()
        .any(|needle| normalized.contains(needle))
}

fn names_allow_or_cfg_attr(rest: &str) -> bool {
    let is_allow = rest.strip_prefix("allow").is_some_and(|tail| {
        let tail = tail.trim_start();
        tail.is_empty() || tail.starts_with('(')
    });
    let is_cfg_attr = rest.strip_prefix("cfg_attr").is_some_and(|tail| {
        let tail = tail.trim_start();
        tail.is_empty() || tail.starts_with('(')
    });
    is_allow || is_cfg_attr
}

/// Remove `/* ... */` block comments (which nest in Rust) so a comment
/// between `allow` and `(` does not hide the attribute.
fn strip_block_comments(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    loop {
        let Some(start) = rest.find("/*") else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..start]);
        let mut depth = 1usize;
        let mut tail = &rest[start + 2..];
        while depth > 0 {
            match (tail.find("/*"), tail.find("*/")) {
                (Some(open), Some(close)) if open < close => {
                    depth = depth.saturating_add(1);
                    tail = &tail[open + 2..];
                }
                (_, Some(close)) => {
                    depth = depth.saturating_sub(1);
                    tail = &tail[close + 2..];
                }
                _ => return out,
            }
        }
        rest = tail;
    }
}

const AGENTS_DOC: &str = include_str!("../docs/AGENTS.md");
const PR_TEMPLATE: &str = include_str!("../.github/PULL_REQUEST_TEMPLATE.md");

/// The policy is only durable if the two reviewer-facing documents keep it.
#[test]
fn policy_is_documented_for_reviewers() {
    for needle in [
        "Codec modules — strict lint policy (A1)",
        "clippy::indexing_slicing",
        "clippy::arithmetic_side_effects",
        "clippy::cast_possible_truncation",
        "cargo clippy --all-targets -- -D warnings",
    ] {
        assert!(
            AGENTS_DOC.contains(needle),
            "docs/AGENTS.md lost the A1 policy text: {needle}"
        );
    }
    for needle in [
        "Codec lint policy (A1)",
        "clippy::indexing_slicing",
        "clippy::arithmetic_side_effects",
        "clippy::cast_possible_truncation",
    ] {
        assert!(
            PR_TEMPLATE.contains(needle),
            ".github/PULL_REQUEST_TEMPLATE.md lost the A1 checklist text: {needle}"
        );
    }
}
