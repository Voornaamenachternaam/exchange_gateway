use super::{
    combine_with_in_mailbox, ews_aqs_to_jmap_filter, ews_has_restriction,
    ews_restriction_to_jmap_filter, json,
};

#[test]
fn test_aqs_single_bare_term() {
    let f = ews_aqs_to_jmap_filter("report").unwrap();
    assert_eq!(f, json!({ "text": "report" }));
}

#[test]
fn test_aqs_subject_keyword() {
    let f = ews_aqs_to_jmap_filter("subject:report").unwrap();
    assert_eq!(f, json!({ "subject": "report" }));
}

#[test]
fn test_aqs_from_keyword() {
    let f = ews_aqs_to_jmap_filter("from:alice@example.com").unwrap();
    assert_eq!(f, json!({ "from": "alice@example.com" }));
}

#[test]
fn test_aqs_implicit_and() {
    let f = ews_aqs_to_jmap_filter("subject:report from:alice").unwrap();
    assert_eq!(
        f,
        json!({ "operator": "AND", "conditions": [
            { "subject": "report" },
            { "from": "alice" }
        ]})
    );
}

#[test]
fn test_aqs_explicit_or() {
    let f = ews_aqs_to_jmap_filter("from:alice OR from:bob").unwrap();
    assert_eq!(
        f,
        json!({ "operator": "OR", "conditions": [
            { "from": "alice" },
            { "from": "bob" }
        ]})
    );
}

#[test]
fn test_aqs_has_attachment_true() {
    let f = ews_aqs_to_jmap_filter("hasattachment:true").unwrap();
    assert_eq!(f, json!({ "hasAttachment": true }));
}

#[test]
fn test_aqs_has_attachment_false() {
    let f = ews_aqs_to_jmap_filter("hasattachment:false").unwrap();
    assert_eq!(f, json!({ "hasAttachment": false }));
}

#[test]
fn test_aqs_quoted_phrase() {
    let f = ews_aqs_to_jmap_filter("\"quarterly report\"").unwrap();
    assert_eq!(f, json!({ "text": "quarterly report" }));
}

#[test]
fn test_aqs_negation() {
    let f = ews_aqs_to_jmap_filter("NOT subject:meeting").unwrap();
    assert_eq!(
        f,
        json!({ "operator": "NOT", "conditions": [{ "subject": "meeting" }] })
    );
}

#[test]
fn test_aqs_grouping() {
    let f = ews_aqs_to_jmap_filter("(from:alice OR from:bob) subject:report").unwrap();
    assert_eq!(
        f,
        json!({ "operator": "AND", "conditions": [
            { "operator": "OR", "conditions": [
                { "from": "alice" },
                { "from": "bob" }
            ]},
            { "subject": "report" }
        ]})
    );
}

#[test]
fn test_aqs_empty_returns_none() {
    assert!(ews_aqs_to_jmap_filter("   ").is_none());
    assert!(ews_aqs_to_jmap_filter("").is_none());
}

#[test]
fn test_aqs_unknown_keyword_is_rejected() {
    // "importance" has no JMAP equivalent; the query must be rejected
    // (unsupported) rather than dropping the keyword or searching the
    // value as free text.
    assert!(ews_aqs_to_jmap_filter("importance:high").is_none());
}

#[test]
fn test_aqs_quoted_field_value() {
    // A quoted value immediately following `keyword:` keeps the field
    // binding instead of being split into a bare term + phrase.
    assert_eq!(
        ews_aqs_to_jmap_filter("subject:\"quarterly report\"").unwrap(),
        json!({ "subject": "quarterly report" })
    );
    assert_eq!(
        ews_aqs_to_jmap_filter("from:'alice smith'").unwrap(),
        json!({ "from": "alice smith" })
    );
}

#[test]
fn test_aqs_hyphen_inside_term_is_literal() {
    // `-`/`!` are NOT only when they begin a term; inside a word they stay
    // literal (e.g. hyphenated identifiers, `!` in a value is rare but must
    // not be silently turned into negation).
    assert_eq!(
        ews_aqs_to_jmap_filter("foo-bar").unwrap(),
        json!({ "text": "foo-bar" })
    );
    assert_eq!(
        ews_aqs_to_jmap_filter("subject:foo-bar").unwrap(),
        json!({ "subject": "foo-bar" })
    );
}

#[test]
fn test_aqs_not_at_term_start() {
    assert_eq!(
        ews_aqs_to_jmap_filter("-subject:meeting").unwrap(),
        json!({ "operator": "NOT", "conditions": [{ "subject": "meeting" }] })
    );
}

#[test]
fn test_aqs_isunread_false_and_hasflag_false() {
    assert_eq!(
        ews_aqs_to_jmap_filter("isunread:false").unwrap(),
        json!({ "hasKeyword": "$seen" })
    );
    assert_eq!(
        ews_aqs_to_jmap_filter("isunread:true").unwrap(),
        json!({ "notKeyword": "$seen" })
    );
    assert_eq!(
        ews_aqs_to_jmap_filter("hasflag:false").unwrap(),
        json!({ "notKeyword": "$flagged" })
    );
    assert_eq!(
        ews_aqs_to_jmap_filter("hasflag:true").unwrap(),
        json!({ "hasKeyword": "$flagged" })
    );
}

#[test]
fn test_aqs_trailing_garbage_is_rejected() {
    // A stray closing parenthesis is not consumed, so the whole query is
    // rejected rather than partially applied.
    assert!(ews_aqs_to_jmap_filter("subject:report ) from:alice").is_none());
}

const TNS: &str = "http://schemas.microsoft.com/exchange/services/2006/types";

#[test]
fn test_restriction_contains_subject() {
    let xml = r#"<t:Restriction xmlns:t="TNS"><t:Contains><t:FieldURI FieldURI="item:Subject"/><t:Constant Value="report"/></t:Contains></t:Restriction>"#
            .replace("TNS", TNS);
    assert_eq!(
        ews_restriction_to_jmap_filter(&xml).unwrap(),
        json!({ "subject": "report" })
    );
}

#[test]
fn test_restriction_contains_from() {
    let xml = r#"<t:Restriction xmlns:t="TNS"><t:Contains><t:FieldURI FieldURI="message:From"/><t:Constant Value="alice"/></t:Contains></t:Restriction>"#
            .replace("TNS", TNS);
    assert_eq!(
        ews_restriction_to_jmap_filter(&xml).unwrap(),
        json!({ "from": "alice" })
    );
}

#[test]
fn test_restriction_and() {
    let xml = r#"<t:Restriction xmlns:t="TNS"><t:And>
            <t:Contains><t:FieldURI FieldURI="item:Subject"/><t:Constant Value="report"/></t:Contains>
            <t:Contains><t:FieldURI FieldURI="message:From"/><t:Constant Value="alice"/></t:Contains>
        </t:And></t:Restriction>"#
            .replace("TNS", TNS);
    assert_eq!(
        ews_restriction_to_jmap_filter(&xml).unwrap(),
        json!({ "operator": "AND", "conditions": [
            { "subject": "report" },
            { "from": "alice" }
        ]})
    );
}

#[test]
fn test_restriction_or() {
    let xml = r#"<t:Restriction xmlns:t="TNS"><t:Or>
            <t:Contains><t:FieldURI FieldURI="message:From"/><t:Constant Value="alice"/></t:Contains>
            <t:Contains><t:FieldURI FieldURI="message:From"/><t:Constant Value="bob"/></t:Contains>
        </t:Or></t:Restriction>"#
            .replace("TNS", TNS);
    assert_eq!(
        ews_restriction_to_jmap_filter(&xml).unwrap(),
        json!({ "operator": "OR", "conditions": [
            { "from": "alice" },
            { "from": "bob" }
        ]})
    );
}

#[test]
fn test_restriction_not() {
    let xml = r#"<t:Restriction xmlns:t="TNS"><t:Not><t:Contains><t:FieldURI FieldURI="item:Subject"/><t:Constant Value="meeting"/></t:Contains></t:Not></t:Restriction>"#
            .replace("TNS", TNS);
    assert_eq!(
        ews_restriction_to_jmap_filter(&xml).unwrap(),
        json!({ "operator": "NOT", "conditions": [{ "subject": "meeting" }] })
    );
}

#[test]
fn test_restriction_invalid_returns_none() {
    assert!(ews_restriction_to_jmap_filter("not xml <").is_none());
}

#[test]
fn test_restriction_isequalto_unsupported() {
    // `IsEqualTo` has no exact-equality JMAP string filter, so it must not
    // be mapped to a substring filter (which would over-match).
    let xml = r#"<t:Restriction xmlns:t="TNS"><t:IsEqualTo><t:FieldURI FieldURI="item:Subject"/><t:Constant Value="foo"/></t:IsEqualTo></t:Restriction>"#
            .replace("TNS", TNS);
    assert!(ews_restriction_to_jmap_filter(&xml).is_none());
}

#[test]
fn test_has_restriction_detection() {
    let xml = r#"<t:Restriction xmlns:t="TNS"><t:Contains><t:FieldURI FieldURI="item:Subject"/><t:Constant Value="x"/></t:Contains></t:Restriction>"#
            .replace("TNS", TNS);
    assert!(ews_has_restriction(&xml));
    assert!(!ews_has_restriction("<m:FindItem/>"));
}

#[test]
fn test_combine_in_mailbox_and_search() {
    let search = ews_aqs_to_jmap_filter("subject:report").unwrap();
    let combined = combine_with_in_mailbox("mbx-1", Some(search)).unwrap();
    assert_eq!(
        combined,
        json!({ "operator": "AND", "conditions": [
            { "inMailbox": "mbx-1" },
            { "subject": "report" }
        ]})
    );
}

#[test]
fn test_combine_in_mailbox_only_returns_none() {
    assert!(combine_with_in_mailbox("mbx-1", None).is_none());
}

#[test]
fn test_combine_in_mailbox_empty_id_returns_search_unchanged() {
    let search = json!({ "subject": "report" });
    assert_eq!(
        combine_with_in_mailbox("", Some(search.clone())),
        Some(search)
    );
    assert_eq!(combine_with_in_mailbox("", None), None);
}
