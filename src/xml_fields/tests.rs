use super::{RequestFields, first_outer_text, first_tag_text, trim_owned};

/// Documents that exercise every shape the per-tag helper distinguishes:
/// plain text, nested same-name elements, child elements, references,
/// CDATA, comments, self-closing elements, prefixes and attributes.
const CORPUS: &[&str] = &[
    "<SyncKey>5</SyncKey>",
    "<Sync><Collections><Collection><SyncKey>7</SyncKey><CollectionId>1</CollectionId></Collection></Collections></Sync>",
    "<A>x<A>y</A>z</A>",
    "<A>x<B>y</B>z</A>",
    "<A>R &amp; D</A>",
    "<A>R &#68; D</A>",
    "<A><![CDATA[a<b&c]]></A>",
    "<A>a<![CDATA[b]]>c</A>",
    "<A><!--c-->text</A>",
    "<A><B/>tail</A>",
    "<A/>",
    "<A></A>",
    "<A>  spaced  </A>",
    "<A>\n  multi\n  line\n</A>",
    "<AirSyncBase:Body><Data>abc</Data></AirSyncBase:Body>",
    "<a:A xmlns:a=\"x\">v</a:A>",
    "<A>unclosed",
    "<A>x</B>",
    "<A>1</A><A>2</A>",
    "<A><B>1</B></A><A>2</A>",
    "<A attr=\"v\">text</A>",
    "not xml at all",
    "",
];

const TAGS: &[&[u8]] = &[b"A", b"B", b"SyncKey", b"CollectionId", b"Body", b"Data"];

#[test]
fn indexed_lookups_match_the_per_tag_helper() {
    for doc in CORPUS {
        let fields = RequestFields::parse(doc);
        for tag in TAGS {
            assert_eq!(
                fields.first(tag),
                first_tag_text(doc, tag),
                "first({:?}) diverged on {doc:?}",
                std::str::from_utf8(tag).unwrap()
            );
            let local = std::str::from_utf8(tag).unwrap();
            assert_eq!(
                fields.first_outer(local),
                first_outer_text(doc, local),
                "first_outer({local:?}) diverged on {doc:?}"
            );
        }
    }
}

#[test]
fn nested_same_name_takes_the_inner_value_but_outer_takes_the_outer() {
    let doc = "<A>x<A>y</A>z</A>";
    let fields = RequestFields::parse(doc);
    assert_eq!(fields.first(b"A").as_deref(), Some("y"));
    assert_eq!(fields.first_outer("A").as_deref(), Some("xyz"));
    // The reference helpers agree with the index, not with each other.
    assert_eq!(first_tag_text(doc, b"A").as_deref(), Some("y"));
    assert_eq!(first_outer_text(doc, "A").as_deref(), Some("xyz"));
}

#[test]
fn reference_keeps_the_spaces_around_it() {
    let fields = RequestFields::parse("<A>R &amp; D</A>");
    assert_eq!(fields.first(b"A").as_deref(), Some("R & D"));
    // The outer rule does not trim, so the value is returned as-is.
    assert_eq!(
        RequestFields::parse("<A> R &amp; D </A>")
            .first_outer("A")
            .as_deref(),
        Some(" R & D ")
    );
}

#[test]
fn self_closing_and_absent_elements_are_not_values() {
    let fields = RequestFields::parse("<A><B/></A>");
    assert_eq!(fields.first(b"B"), None);
    assert_eq!(fields.first_outer("B"), None);
    assert_eq!(fields.first(b"A").as_deref(), Some(""));
    assert_eq!(fields.first(b"Missing"), None);
}

#[test]
fn prefixed_and_unprefixed_names_are_the_same_field() {
    let fields = RequestFields::parse("<AirSyncBase:Body><Data>abc</Data></AirSyncBase:Body>");
    assert_eq!(fields.first(b"Body").as_deref(), Some("abc"));
    assert_eq!(fields.first(b"Data").as_deref(), Some("abc"));
    assert_eq!(
        RequestFields::parse("<a:Body xmlns:a=\"x\">v</a:Body>")
            .first(b"Body")
            .as_deref(),
        Some("v")
    );
}

#[test]
fn malformed_document_falls_back_to_the_helper() {
    for doc in ["<A>unclosed", "<A>x</B>", "not xml at all", ""] {
        let fields = RequestFields::parse(doc);
        for tag in TAGS {
            assert_eq!(
                fields.first(tag),
                first_tag_text(doc, tag),
                "fallback diverged on {doc:?}"
            );
        }
    }
}

/// A pure-text element is answered from the body span, so a large value is
/// never copied during the pass — only the value that is asked for.
#[test]
fn large_plain_element_is_materialised_only_when_read() {
    let blob = "A".repeat(2 * 1024 * 1024);
    let doc = format!(
        "<SendMail><ClientId>c1</ClientId><Mime>{blob}</Mime><SaveInSentItems/></SendMail>"
    );
    let fields = RequestFields::parse(&doc);
    assert_eq!(fields.first(b"ClientId").as_deref(), Some("c1"));
    assert_eq!(fields.first(b"Mime").map(|v| v.len()), Some(blob.len()));
    assert_eq!(fields.first(b"CollectionId"), None);
    assert_eq!(fields.first(b"ItemId"), None);
}

#[test]
fn trim_owned_keeps_interior_whitespace() {
    assert_eq!(trim_owned("  a b  ".to_string()), "a b");
    assert_eq!(trim_owned("\n\ta\n".to_string()), "a");
    assert_eq!(trim_owned("   ".to_string()), "");
    assert_eq!(trim_owned(String::new()), "");
}
