use super::budget::{MAX_ELEMENTS, MAX_RECONSTRUCTION_COST, reconstruction_cost, text_fallback};
use super::sanitize_html;
use proptest::prelude::*;

#[test]
fn strips_script_content_and_event_handlers() {
    let cleaned = sanitize_html(r#"<p onclick="alert(1)">Hi<script>alert(2)</script></p>"#);
    assert_eq!(cleaned, "<p>Hi</p>");
    assert!(!cleaned.contains("script"));
    assert!(!cleaned.contains("onclick"));
}

#[test]
fn drops_embedded_content_tags_and_their_subtrees() {
    let cleaned = sanitize_html(
        "<p>keep</p><iframe>bad</iframe><object>bad2</object><svg><script>x</script></svg><style>p{}</style><textarea>bad3</textarea>",
    );
    assert!(cleaned.contains("keep"), "got {cleaned}");
    for gone in [
        "bad", "bad2", "bad3", "<svg", "<script", "<style", "<iframe",
    ] {
        assert!(!cleaned.contains(gone), "{gone} survived: {cleaned}");
    }
}

#[test]
fn keeps_tables_and_allowed_formatting() {
    let cleaned = sanitize_html(
        r#"<table><tr><td style="color:red;background-color:#fff"><b>cell</b></td></tr></table>"#,
    );
    assert!(cleaned.contains("<table>"), "got {cleaned}");
    assert!(cleaned.contains("<b>cell</b>"), "got {cleaned}");
    assert!(cleaned.contains("color:red"), "got {cleaned}");
}

#[test]
fn removes_unsafe_style_declarations_but_keeps_safe_ones() {
    let cleaned = sanitize_html(
        r#"<span style="color:red; background-image:url(javascript:alert(1))">x</span>"#,
    );
    assert!(cleaned.contains("color:red"), "got {cleaned}");
    assert!(!cleaned.contains("url("), "got {cleaned}");
    assert!(!cleaned.contains("background-image"), "got {cleaned}");
}

#[test]
fn unsafe_style_keywords_are_case_insensitive() {
    for value in [
        "color:red;behavior:url(x)",
        "color:red;BeHaViOr:url(x)",
        "color:red;binding:url(x)",
        "color:red;expression(alert(1))",
        "color:red;expre/**/ssion(alert(1))",
        "color:red;background:u/**/rl(x)",
        "color:red;background:uRl(x)",
    ] {
        let html = format!(r#"<span style="{value}">x</span>"#);
        let cleaned = sanitize_html(&html);
        assert!(cleaned.contains("color:red"), "got {cleaned} for {value}");
        let lower = cleaned.to_ascii_lowercase();
        assert!(!lower.contains("behavior"), "got {cleaned} for {value}");
        assert!(!lower.contains("binding"), "got {cleaned} for {value}");
        assert!(!lower.contains("expression"), "got {cleaned} for {value}");
        assert!(!lower.contains("url("), "got {cleaned} for {value}");
    }
}

#[test]
fn style_with_non_ascii_outside_a_string_fails_closed() {
    let cleaned = sanitize_html(r#"<span style="color:réd">x</span>"#);
    assert!(!cleaned.contains("style"), "got {cleaned}");
}

#[test]
fn style_with_non_ascii_inside_a_string_is_allowed() {
    let cleaned = sanitize_html(r#"<span style="font-family:'Bücher'">x</span>"#);
    assert!(cleaned.contains("Bücher"), "got {cleaned}");
}

#[test]
fn atomic_style_edge_cases() {
    // Unterminated quote / comment fails closed when it is the whole value.
    for value in ["font-family:'x", "/* note"] {
        let html = format!(r#"<span style="{value}">x</span>"#);
        let cleaned = sanitize_html(&html);
        assert!(!cleaned.contains("style"), "got {cleaned} for {value}");
    }

    // A safe declaration is still kept when a later one is dropped.
    let cleaned = sanitize_html(r#"<span style="color:red;font-family:'x">x</span>"#);
    assert!(cleaned.contains("color:red"), "got {cleaned}");
    assert!(!cleaned.contains("font-family"), "got {cleaned}");
}

#[test]
fn allows_inline_raster_data_urls_only() {
    let png = sanitize_html(r#"<img src="data:image/png;base64,iVBORw0KGgo=">"#);
    assert!(png.contains("data:image/png"), "got {png}");

    let html = sanitize_html(r#"<img src="data:text/html;base64,PHNjcmlwdD4=">"#);
    assert!(!html.contains("data:text/html"), "got {html}");

    let link = sanitize_html(r#"<a href="data:text/html,x">x</a>"#);
    assert!(!link.contains("data:"), "got {link}");
}

#[test]
fn dangerous_url_schemes_are_dropped() {
    let cleaned = sanitize_html(r#"<a href="javascript:alert(1)">x</a>"#);
    assert!(!cleaned.contains("javascript"), "got {cleaned}");
    assert!(!cleaned.contains("href"), "got {cleaned}");

    // The XML cleanup strips U+0001, so a control character must not turn
    // `java\x01script:` into a relative URL that survives to the client.
    let cleaned = sanitize_html("<a href=\"java&#1;script:alert(1)\">x</a>");
    assert!(!cleaned.contains("script:"), "got {cleaned}");
    assert!(!cleaned.contains("href"), "got {cleaned}");

    // U+FFFE is also outside the XML character range.
    let cleaned = sanitize_html("<a href=\"java&#xFFFE;script:alert(1)\">x</a>");
    assert!(!cleaned.contains("script:"), "got {cleaned}");
    assert!(!cleaned.contains("href"), "got {cleaned}");

    // Scheme matching is explicit and case-insensitive in the URL parser.
    for value in [
        "JaVaScRiPt:alert(1)",
        "vbscript:msgbox(1)",
        "file:///etc/passwd",
        "blob:https://example.com/x",
    ] {
        let html = format!(r#"<a href="{value}">x</a>"#);
        let cleaned = sanitize_html(&html);
        assert!(!cleaned.contains("href"), "got {cleaned} for {value}");
    }

    // The explicit allow-list still keeps the schemes the gateway supports.
    for value in [
        "https://example.com/",
        "mailto:a@example.com",
        "cid:part1",
        "/relative",
    ] {
        let html = format!(r#"<a href="{value}">x</a>"#);
        let cleaned = sanitize_html(&html);
        assert!(cleaned.contains("href"), "got {cleaned} for {value}");
    }
}

#[test]
fn known_mutation_xss_payloads_are_neutralised() {
    for payload in [
        r#"<math><mtext><table><mglyph><style><!--</style><img title="--><img src=1 onerror=alert(1)>">"#,
        r#"<noscript><p title="</noscript><img src=x onerror=alert(1)>">"#,
        r#"<svg><p><style><img src=x onerror=alert(1)></style></p></svg>"#,
        r#"<form><math><mtext></form><form><mglyph><style></math><img src onerror=alert(1)>"#,
        r#"<svg></p><style><a id="</style><img src=1 onerror=alert(1)>">"#,
    ] {
        let cleaned = sanitize_html(payload);
        let lower = cleaned.to_ascii_lowercase();
        assert!(!lower.contains("onerror"), "got {cleaned} for {payload}");
        assert!(
            !lower.contains("javascript:"),
            "got {cleaned} for {payload}"
        );
    }
}

#[test]
fn url_values_with_ignored_characters_are_dropped() {
    // U+007F is valid XML and survives `sanitize_for_xml`, but URL parsers
    // may discard it while resolving the scheme. The same applies to
    // whitespace and format characters that are invisible in the message.
    for entity in [
        "&#x7F;",
        "&#xA0;",
        "&#xAD;",
        "&#x180E;",
        "&#x2028;",
        "&#x2029;",
        "&#x1BCA0;",
        "&#xE0041;",
        "&#xFE0F;",
        "&#xE0100;",
        "&#xFFFD;",
    ] {
        let html = format!(r#"<a href="java{entity}script:alert(1)">x</a>"#);
        let cleaned = sanitize_html(&html);
        assert!(!cleaned.contains("href"), "got {cleaned} for {entity}");
    }
    for ch in ['\u{85}', '\u{200B}', '\u{200D}', '\u{2060}', '\u{FEFF}'] {
        let html = format!(r#"<a href="java{ch}script:alert(1)">x</a>"#);
        let cleaned = sanitize_html(&html);
        assert!(
            !cleaned.contains("href"),
            "got {cleaned} for U+{:04X}",
            ch as u32
        );
    }
}

#[test]
fn reconstruction_cost_for_simple_formatting_is_linear() {
    // One formatting start tag (charge 1) + one text token (charge 1).
    assert_eq!(reconstruction_cost("<b>hi</b>"), 2);
}

#[test]
fn reconstruction_budget_is_inclusive_at_the_limit() {
    // '<b>' charges 1; each "a<!-- -->" group emits one text token (charge 1)
    // and a comment (no charge), reaching exactly MAX_RECONSTRUCTION_COST.
    let token = "a<!---->";
    let at_limit = format!(
        "<b>{}</b>",
        token.repeat(usize::try_from(MAX_RECONSTRUCTION_COST).expect("fits") - 1)
    );
    assert_eq!(reconstruction_cost(&at_limit), MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&at_limit);
    assert!(
        cleaned.contains("<b>"),
        "exactly at the limit must sanitise"
    );

    // One more text token pushes the cost to MAX + 1: the fallback strips
    // every tag (the mutation `>` -> `>=` would strip the at-limit body too).
    let one_past = format!(
        "<b>{}</b>",
        token.repeat(usize::try_from(MAX_RECONSTRUCTION_COST).expect("fits"))
    );
    assert!(reconstruction_cost(&one_past) > MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&one_past);
    assert!(
        !cleaned.contains("<b>"),
        "over budget must use text fallback"
    );
    assert!(cleaned.contains('a'), "text is preserved");
}

#[test]
fn nested_formatting_bomb_uses_text_fallback() {
    let html = format!("{}hello{}", "<b>".repeat(724), "</b>".repeat(724));
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(
        !cleaned.contains("<b>"),
        "formatting bomb not reconstructed"
    );
    assert_eq!(cleaned, "hello");

    // 722 nested tags cost 722×723/2 = 261,003, plus 722 for "hello",
    // just under the budget.
    let html = format!("{}hello{}", "<b>".repeat(722), "</b>".repeat(722));
    assert!(reconstruction_cost(&html) <= MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(cleaned.contains("<b>"), "under-budget tags are kept");
    assert!(cleaned.contains("hello"));
}

#[test]
fn formatting_end_tags_do_not_erase_block_nesting() {
    // The tree builder keeps the block open and clones the formatting element
    // inside it. Popping the whole stack here would let a run of
    // `<b><div></b>` hide an arbitrarily deep tree from the budget.
    let html = "<b><div></b>".repeat(2_000);
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(!cleaned.contains("<b>"), "budget bypass must fall back");
}

#[test]
fn block_end_tags_do_not_release_active_formatting() {
    // `</div>` pops `<b>` from the open-element stack but leaves it in the
    // active-formatting list, so following text is reconstructed with `<b>`.
    // Dropping the charge here would hide that work.
    let html = "<div><b></div>".repeat(2_000);
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(!cleaned.contains("<b>"), "budget bypass must fall back");
}

#[test]
fn mismatched_end_tags_charge_the_open_formatting_stack() {
    // 700 formatting start tags stay under budget, but every non-formatting
    // end tag forces the tree builder to scan that open stack. Charging the
    // scan makes the body fall back before it reaches ammonia.
    let html = format!("{}hello{}", "<b>".repeat(700), "</div>".repeat(1000));
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(!cleaned.contains("<b>"), "budget bypass must fall back");
    assert!(cleaned.contains("hello"));
}

#[test]
fn active_formatting_end_tag_flood_charges_the_active_list() {
    // Closing the block removes the formatting elements from the open stack
    // but not from the active-formatting list. Adoption still scans that list
    // for every formatting end tag.
    let html = format!("<div>{}</div>{}", "<b>".repeat(700), "</i>".repeat(20_000));
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    assert!(
        !sanitize_html(&html).contains("<b>"),
        "budget bypass must fall back"
    );
}

#[test]
fn reconstructed_active_formatting_raises_the_charged_depth() {
    // One span reconstructs the 700 active `<b>` elements onto the open stack.
    // A later flood of unmatched end tags must charge that reconstructed depth,
    // not just the explicit (now empty) stack.
    let html = format!(
        "<div>{}</div><span></span>{}",
        "<b>".repeat(700),
        "</div>".repeat(20_000)
    );
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    assert!(
        !sanitize_html(&html).contains("<span>"),
        "budget bypass must fall back"
    );
}

#[test]
fn active_formatting_start_tag_flood_charges_the_active_list() {
    // A non-formatting start tag reconstructs the active formatting elements
    // before insertion, so it must charge the active list, not just the stack.
    let html = format!(
        "<div>{}</div>{}",
        "<b>".repeat(700),
        "<span></span>".repeat(10_000)
    );
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    assert!(
        !sanitize_html(&html).contains("<span>"),
        "budget bypass must fall back"
    );
}

#[test]
fn non_formatting_start_tags_charge_the_open_stack() {
    // 700 active formatting elements make every following start tag walk a
    // 700-deep stack. A wide run of closed spans must not hide that work.
    let html = format!("{}x{}", "<b>".repeat(700), "<span></span>".repeat(20_000));
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(!cleaned.contains("<span>"), "budget bypass must fall back");
}

#[test]
fn deep_non_formatting_nesting_uses_text_fallback() {
    let html = "<div>".repeat(2000);
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(!cleaned.contains("<div>"), "deep nesting must fall back");
}

#[test]
fn flat_siblings_do_not_exhaust_the_nesting_cap() {
    // Sibling elements pop as they close and must not be mistaken for a
    // 20,000-deep tree.
    let html = "<div></div>".repeat(20_000);
    assert!(reconstruction_cost(&html) <= MAX_RECONSTRUCTION_COST);
    assert!(sanitize_html(&html).contains("<div>"));
}

#[test]
fn implied_end_tags_keep_flat_paragraphs_under_the_nesting_cap() {
    // `<p>` is auto-closed by the next `<p>`; a long, valid-ish message with
    // omitted end tags must not be converted to escaped text.
    let html = "<p>x".repeat(2_000);
    assert!(reconstruction_cost(&html) <= MAX_RECONSTRUCTION_COST);
    let cleaned = sanitize_html(&html);
    assert!(cleaned.contains("<p>"), "got {cleaned}");
    assert!(cleaned.contains('x'), "got {cleaned}");
}

#[test]
fn element_count_ceiling_uses_text_fallback() {
    let at_limit = "<br>".repeat(usize::try_from(MAX_ELEMENTS).expect("fits"));
    assert!(reconstruction_cost(&at_limit) <= MAX_RECONSTRUCTION_COST);
    let one_past = "<br>".repeat(usize::try_from(MAX_ELEMENTS).expect("fits") + 1);
    assert!(reconstruction_cost(&one_past) > MAX_RECONSTRUCTION_COST);
}

#[test]
fn raw_text_end_tags_do_not_close_formatting_elements() {
    // `</b>` inside <title> is RCDATA text, not a formatting end tag. The
    // budget must not let the active formatting list grow for free.
    let html = "<b><title></b></title>".repeat(1000);
    assert!(reconstruction_cost(&html) > MAX_RECONSTRUCTION_COST);
}

#[test]
fn text_fallback_handles_nested_self_closing_foreign_elements() {
    let text = text_fallback("<svg><svg/></svg><p>after</p>");
    assert!(text.contains("after"), "got {text}");
    assert!(!text.contains("svg"), "got {text}");
}

#[test]
fn self_closing_foreign_dropped_tags_do_not_swallow_following_text() {
    assert_eq!(text_fallback("<svg/>hello"), "hello");
    assert_eq!(text_fallback("<math/>world"), "world");
    assert_eq!(text_fallback("<svg>bad</svg>good"), "good");
}

#[test]
fn text_fallback_treats_raw_text_content_as_text() {
    // The tokenizer alone does not enter raw-text mode, so a tag-shaped string
    // inside <style> must not increase the skip depth.
    assert_eq!(
        text_fallback("<style>/* <style> */</style><p>Important text</p>"),
        "<br>Important text"
    );
    assert_eq!(
        text_fallback("<script>var x = '<script>';</script><p>after</p>"),
        "<br>after"
    );
}

#[test]
fn text_fallback_escapes_and_breaks_blocks() {
    assert_eq!(
        text_fallback("<p>a &lt; b</p><script>alert(1)</script>\nnext"),
        "<br>a &lt; b<br>next"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn arbitrary_input_is_sanitised_without_panicking(input in ".{0,4096}") {
        let cleaned = sanitize_html(&input);
        prop_assert!(!cleaned.to_ascii_lowercase().contains("<script"));
    }
}
