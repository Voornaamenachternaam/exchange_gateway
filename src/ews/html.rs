// src/ews/html.rs
//
// A4: HTML allow-list sanitiser and reconstruction budget, modelled on
// Stalwart Mailserver v1.3.2 `exchange-proto::ews::html` (AGPL-3.0-only; this
// is a separate implementation for this crate, not a source copy). Every
// HTML body the gateway serves is attacker-authored: a sender writes it and
// the backend only stores and relays it.
//
// `ammonia` performs the allow-list sanitisation. The budget pass below stops
// the HTML5 tree builder's adoption-agency work from becoming quadratic on a
// deliberately nested formatting-tag bomb; when the reconstruction cost
// exceeds `MAX_RECONSTRUCTION_COST` the input is reduced to escaped text with
// line breaks instead of being reconstructed.

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

pub mod budget;

use ammonia::{Builder, Url};
pub use budget::{MAX_RECONSTRUCTION_COST, reconstruction_cost, text_fallback};
use memchr::memmem;
use std::borrow::Cow;
use std::sync::LazyLock;

const TAGS: &[&str] = &[
    "a",
    "abbr",
    "acronym",
    "address",
    "area",
    "b",
    "bdi",
    "bdo",
    "big",
    "blockquote",
    "br",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "font",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "map",
    "mark",
    "ol",
    "p",
    "pre",
    "q",
    "s",
    "samp",
    "small",
    "span",
    "strike",
    "strong",
    "sub",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "tt",
    "u",
    "ul",
    "var",
    "wbr",
];

/// Elements whose entire subtree is removed, not just the tag. Some of these
/// (`script`, `style`, `iframe`, `object`, `svg`, `math`, `template`, ...) can
/// execute active content or carry a second parser context.
const DROPPED_WITH_CONTENT: &[&str] = &[
    "applet",
    "frameset",
    "iframe",
    "math",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "plaintext",
    "script",
    "select",
    "style",
    "svg",
    "template",
    "textarea",
    "title",
    "xmp",
];

pub(crate) fn is_dropped_with_content(name: &str) -> bool {
    DROPPED_WITH_CONTENT.contains(&name)
}

/// Elements whose content is tokenised as text (raw text or RCDATA). Nested
/// same-named tags inside them are text, not child elements.
pub(crate) fn is_raw_text_element(name: &str) -> bool {
    matches!(
        name,
        "iframe" | "noembed" | "noframes" | "script" | "style" | "textarea" | "title" | "xmp"
    )
}

const GENERIC_ATTRIBUTES: &[&str] = &[
    "align",
    "bgcolor",
    "border",
    "cellpadding",
    "cellspacing",
    "class",
    "color",
    "dir",
    "height",
    "hspace",
    "lang",
    "nowrap",
    "style",
    "title",
    "valign",
    "vspace",
    "width",
];

const TAG_ATTRIBUTES: &[(&str, &[&str])] = &[
    ("a", &["href", "name"]),
    ("area", &["alt", "coords", "href", "shape"]),
    ("col", &["span"]),
    ("colgroup", &["span"]),
    ("font", &["face", "size"]),
    ("img", &["alt", "src"]),
    ("li", &["type", "value"]),
    ("map", &["name"]),
    ("ol", &["start", "type"]),
    ("table", &["summary"]),
    ("td", &["abbr", "colspan", "headers", "rowspan", "scope"]),
    ("th", &["abbr", "colspan", "headers", "rowspan", "scope"]),
    ("ul", &["type"]),
];

const URL_SCHEMES: &[&str] = &["cid", "data", "ftp", "http", "https", "mailto", "tel"];

const STYLE_PROPERTIES: &[&str] = &[
    "background-color",
    "border",
    "border-bottom",
    "border-bottom-color",
    "border-bottom-style",
    "border-bottom-width",
    "border-collapse",
    "border-color",
    "border-left",
    "border-left-color",
    "border-left-style",
    "border-left-width",
    "border-radius",
    "border-right",
    "border-right-color",
    "border-right-style",
    "border-right-width",
    "border-spacing",
    "border-style",
    "border-top",
    "border-top-color",
    "border-top-style",
    "border-top-width",
    "border-width",
    "clear",
    "color",
    "direction",
    "display",
    "float",
    "font",
    "font-family",
    "font-size",
    "font-style",
    "font-variant",
    "font-weight",
    "height",
    "letter-spacing",
    "line-height",
    "list-style-type",
    "margin",
    "margin-bottom",
    "margin-left",
    "margin-right",
    "margin-top",
    "max-height",
    "max-width",
    "min-height",
    "min-width",
    "padding",
    "padding-bottom",
    "padding-left",
    "padding-right",
    "padding-top",
    "table-layout",
    "text-align",
    "text-decoration",
    "text-indent",
    "text-transform",
    "vertical-align",
    "white-space",
    "width",
    "word-spacing",
];

const UNSAFE_STYLE: &[&str] = &["expression", "url(", "\\", "behavior", "binding", "/*"];

pub struct HtmlFilter(Builder<'static>);

impl HtmlFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn filter(&self, html: &str) -> String {
        if reconstruction_cost(html) > MAX_RECONSTRUCTION_COST {
            return text_fallback(html);
        }
        self.0.clean(html).to_string()
    }
}

impl Default for HtmlFilter {
    fn default() -> Self {
        let mut builder = Builder::empty();
        builder
            .tags(TAGS.iter().copied().collect())
            .clean_content_tags(DROPPED_WITH_CONTENT.iter().copied().collect())
            .generic_attributes(GENERIC_ATTRIBUTES.iter().copied().collect())
            .tag_attributes(
                TAG_ATTRIBUTES
                    .iter()
                    .map(|(tag, attributes)| (*tag, attributes.iter().copied().collect()))
                    .collect(),
            )
            .url_schemes(URL_SCHEMES.iter().copied().collect())
            .filter_style_properties(STYLE_PROPERTIES.iter().copied().collect())
            .attribute_filter(filter_attribute);
        HtmlFilter(builder)
    }
}

/// Sanitise one attacker-authored HTML fragment. The builder is constructed
/// once and shared: its configuration is immutable and every filter call
/// builds its own parser/document.
///
/// Output is linear in the input: the serialiser escapes text with entities
/// of at most six bytes and only adds attribute quoting/tag punctuation, so a
/// caller that needs a hard byte ceiling (EWS `ExportItems`) counts the
/// returned string, not the stored body.
pub fn sanitize_html(html: &str) -> String {
    static FILTER: LazyLock<HtmlFilter> = LazyLock::new(HtmlFilter::new);
    FILTER.filter(html)
}

fn filter_attribute<'v>(element: &str, attribute: &str, value: &'v str) -> Option<Cow<'v, str>> {
    match attribute {
        "style" => safe_style(value),
        "href" => accepts_data_url(value, |_| false).then_some(Cow::Borrowed(value)),
        "src" => accepts_data_url(value, |path| element == "img" && is_raster_data(path))
            .then_some(Cow::Borrowed(value)),
        _ => Some(Cow::Borrowed(value)),
    }
}

fn safe_style(value: &str) -> Option<Cow<'_, str>> {
    let is_safe = |declaration: &str| {
        !UNSAFE_STYLE
            .iter()
            .any(|needle| contains_ignore_case(declaration, needle))
            && is_ascii_outside_strings(declaration.as_bytes())
    };
    if is_safe(value) {
        return Some(Cow::Borrowed(value));
    }
    let mut out = String::with_capacity(value.len());
    for declaration in value.split(';').filter(|declaration| is_safe(declaration)) {
        if !out.is_empty() {
            out.push(';');
        }
        out.push_str(declaration);
    }
    (!out.trim().is_empty()).then_some(Cow::Owned(out))
}

/// True when every byte outside quoted strings and CSS comments is ASCII.
/// Text inside strings and comments may contain anything; an unterminated
/// string or comment fails closed.
fn is_ascii_outside_strings(mut rest: &[u8]) -> bool {
    loop {
        let after = match rest {
            [] => return true,
            [quote @ (b'"' | b'\''), tail @ ..] => tail
                .split_inclusive(|byte| byte == quote || matches!(byte, b'\n' | b'\r' | 0x0c))
                .next()
                .filter(|string| string.last() == Some(quote))
                .and_then(|string| tail.get(string.len()..)),
            [b'/', b'*', tail @ ..] => memmem::find(tail, b"*/")
                .and_then(|end| end.checked_add(2))
                .and_then(|end| tail.get(end..)),
            [byte, tail @ ..] if byte.is_ascii() => (!byte.is_ascii_control()
                || matches!(byte, b'\t' | b'\n' | b'\r' | 0x0c))
            .then_some(tail),
            _ => None,
        };
        let Some(after) = after else {
            return false;
        };
        rest = after;
    }
}

fn is_xml_char(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\r'
            | (' '..='\u{D7FF}')
            | ('\u{E000}'..='\u{FFFD}')
            | ('\u{10000}'..='\u{10FFFF}')
    )
}

/// Characters that browsers may ignore while resolving a URL. Rejecting them
/// keeps a value such as `java\u{7f}script:` from surviving as a relative URL
/// that a client later normalises into `javascript:`.
fn is_url_ignored(c: char) -> bool {
    c.is_control()
        || c.is_whitespace()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180B}'..='\u{180F}'
                | '\u{115F}'
                | '\u{1160}'
                | '\u{17B4}'
                | '\u{17B5}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FFA0}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
                | '\u{E0100}'..='\u{E01EF}'
        )
}

fn has_valid_scheme_prefix(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return true;
    };
    let prefix = value.get(..colon).unwrap_or_default();
    if prefix.contains(['/', '?', '#']) {
        return true;
    }
    let mut chars = prefix.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// `data:` URLs are only allowed where the caller opts in; the `accept`
/// predicate sees the URL path (everything after `data:`).
fn accepts_data_url(value: &str, accept: impl Fn(&str) -> bool) -> bool {
    // XML cleanup removes characters outside the XML character range, and
    // URL parsers ignore several valid XML characters. Either transformation
    // can turn `java\x01script:` / `java\x7fscript:` into `javascript:`, so
    // reject any value that either step would change.
    if value.chars().any(is_url_ignored)
        || !value.chars().all(is_xml_char)
        || !has_valid_scheme_prefix(value)
    {
        return false;
    }
    match Url::parse(value) {
        Ok(url) if url.scheme() == "data" => accept(url.path()),
        Ok(url) => URL_SCHEMES.iter().any(|scheme| *scheme == url.scheme()),
        Err(url::ParseError::RelativeUrlWithoutBase) => true,
        Err(_) => false,
    }
}

/// Only raster image media types are allowed in an inline `data:` image. SVG
/// is deliberately excluded: it can carry script.
fn is_raster_data(path: &str) -> bool {
    path.split([';', ',']).next().is_some_and(|media_type| {
        [
            "image/png",
            "image/gif",
            "image/jpeg",
            "image/jpg",
            "image/webp",
            "image/bmp",
        ]
        .iter()
        .any(|allowed| media_type.eq_ignore_ascii_case(allowed))
    })
}

fn contains_ignore_case(value: &str, needle: &str) -> bool {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return true;
    }
    value
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod tests;
