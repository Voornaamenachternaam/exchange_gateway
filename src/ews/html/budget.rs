#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

// src/ews/html/budget.rs
//
// A4 reconstruction budget: bound the HTML5 tree builder's adoption-agency
// work on attacker-authored HTML before handing it to `ammonia`. The cost is
// the sum of the number of currently open formatting elements over every
// token. Formatting elements are the ones the adoption-agency algorithm
// re-processes, so a deeply nested chain of them is what makes reconstruction
// quadratic. When the cost exceeds `MAX_RECONSTRUCTION_COST`, the caller uses
// `text_fallback`: tokenize once more, keep text only, and escape it.

use super::{is_dropped_with_content, is_raw_text_element};
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::{LocalName, TokenizerResult};
use std::cell::{Cell, RefCell};

/// `1 << 18` token-cost units. The cost of `n` nested formatting start tags is
/// `n(n + 1) / 2`, so this rejects a chain of about 724 formatting elements
/// while leaving normal mail bodies untouched.
pub const MAX_RECONSTRUCTION_COST: u64 = 1 << 18;

/// Upper bound on start tags. The nesting cap below stops deep trees, but a
/// flat document with millions of sibling elements still costs O(n) parser
/// work; reject it before ammonia builds the tree.
pub(super) const MAX_ELEMENTS: u64 = 1 << 16;

const FORMATTING_TAGS: usize = 14;

fn formatting_index(name: &str) -> Option<usize> {
    match name {
        "a" => Some(0),
        "b" => Some(1),
        "big" => Some(2),
        "code" => Some(3),
        "em" => Some(4),
        "font" => Some(5),
        "i" => Some(6),
        "nobr" => Some(7),
        "s" => Some(8),
        "small" => Some(9),
        "strike" => Some(10),
        "strong" => Some(11),
        "tt" => Some(12),
        "u" => Some(13),
        _ => None,
    }
}

fn is_line_break(name: &str) -> bool {
    matches!(
        name,
        "blockquote"
            | "br"
            | "div"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "p"
            | "pre"
            | "table"
            | "tr"
    )
}

pub fn reconstruction_cost(html: &str) -> u64 {
    tokenize(html, FormattingCost::default()).cost.get()
}

/// Escaped text rendition used when reconstruction is too expensive. Block
/// elements become `<br>`, dropped-with-content subtrees contribute no text,
/// and the five HTML metacharacters are escaped.
pub fn text_fallback(html: &str) -> String {
    let text = tokenize(html, TextContent::default()).text.into_inner();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br>"),
            ch => out.push(ch),
        }
    }
    out
}

fn tokenize<S: TokenSink>(html: &str, sink: S) -> S {
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(StrTendril::from_slice(html));
    while matches!(tokenizer.feed(&queue), TokenizerResult::Script(_)) {}
    tokenizer.end();
    tokenizer.sink
}

#[derive(Default)]
struct FormattingCost {
    open: [Cell<u32>; FORMATTING_TAGS],
    total: Cell<u64>,
    cost: Cell<u64>,
    stack: RefCell<Vec<LocalName>>,
    exhausted: Cell<bool>,
    raw_text: RefCell<Option<LocalName>>,
    elements: Cell<u64>,
}

const MAX_OPEN_ELEMENTS: usize = 1024;

const BUTTON_SCOPE: &[&str] = &[
    "applet", "button", "html", "marquee", "object", "table", "td", "th", "template",
];
const LIST_SCOPE: &[&str] = &["html", "ol", "template", "ul"];
const DL_SCOPE: &[&str] = &["dl", "html", "template"];
const TABLE_SCOPE: &[&str] = &["html", "table", "template"];
const CELL_SCOPE: &[&str] = &["html", "table", "template", "tr"];
const HEADINGS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];

fn closes_paragraph(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "center"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "li"
            | "listing"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "plaintext"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "ul"
            | "xmp"
    )
}

fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn opens_element(name: &str, self_closing: bool) -> bool {
    !is_void(name) && !(self_closing && matches!(name, "svg" | "math"))
}

impl FormattingCost {
    fn charge(&self) {
        self.cost
            .set(self.cost.get().saturating_add(self.total.get()));
    }

    fn charge_depth(&self) {
        // Active-formatting elements may be reconstructed onto the open stack
        // by a later start tag even when they are not on it now. Charge both
        // the explicit stack and the active list so an end-tag flood after
        // such a reconstruction cannot hide the real depth.
        let stack = u64::try_from(self.stack.borrow().len()).unwrap_or(u64::MAX);
        self.cost.set(
            self.cost
                .get()
                .saturating_add(stack.saturating_add(self.total.get())),
        );
    }

    fn count_start(&self) {
        self.elements.set(self.elements.get().saturating_add(1));
        if self.elements.get() > MAX_ELEMENTS {
            self.cost.set(u64::MAX);
            self.exhausted.set(true);
        }
    }

    fn close_in_scope(&self, targets: &[&str], markers: &[&str]) -> bool {
        let mut stack = self.stack.borrow_mut();
        let mut found = None;
        for (index, name) in stack.iter().enumerate().rev() {
            let name = name.as_ref();
            if targets.contains(&name) {
                found = Some(index);
                break;
            }
            if markers.contains(&name) {
                break;
            }
        }
        let Some(index) = found else {
            return false;
        };
        let _ = stack.split_off(index);
        true
    }

    fn close_top(&self, targets: &[&str]) -> bool {
        let mut stack = self.stack.borrow_mut();
        if stack
            .last()
            .is_some_and(|name| targets.contains(&name.as_ref()))
        {
            stack.pop();
            true
        } else {
            false
        }
    }

    /// Apply the tree builder's common implied-end-tag rules so a flat run of
    /// paragraphs, list items, table rows or options does not accumulate an
    /// artificial nesting depth.
    fn auto_close(&self, name: &str) {
        match name {
            "li" => {
                self.close_in_scope(&["li"], LIST_SCOPE);
                self.close_in_scope(&["p"], BUTTON_SCOPE);
            }
            "dd" | "dt" => {
                self.close_in_scope(&["dd", "dt"], DL_SCOPE);
                self.close_in_scope(&["p"], BUTTON_SCOPE);
            }
            "tr" => {
                self.close_in_scope(&["tr"], TABLE_SCOPE);
            }
            "td" | "th" => {
                self.close_in_scope(&["td", "th"], CELL_SCOPE);
            }
            "option" => {
                self.close_top(&["option"]);
            }
            "optgroup" => {
                self.close_top(&["option"]);
                self.close_top(&["optgroup"]);
            }
            _ if HEADINGS.contains(&name) => {
                self.close_top(HEADINGS);
                self.close_in_scope(&["p"], BUTTON_SCOPE);
            }
            _ if closes_paragraph(name) => {
                self.close_in_scope(&["p"], BUTTON_SCOPE);
            }
            _ => {}
        }
    }

    fn push_open(&self, name: LocalName) {
        if self.exhausted.get() || self.cost.get() == u64::MAX {
            return;
        }
        let mut stack = self.stack.borrow_mut();
        if stack.len() >= MAX_OPEN_ELEMENTS {
            self.cost.set(u64::MAX);
            self.exhausted.set(true);
            return;
        }
        stack.push(name);
    }

    fn find_open(&self, name: &LocalName) -> Option<usize> {
        self.stack.borrow().iter().rposition(|open| open == name)
    }

    fn remove_at(&self, index: usize) -> Option<LocalName> {
        let mut stack = self.stack.borrow_mut();
        (index < stack.len()).then(|| stack.remove(index))
    }

    fn truncate_from(&self, index: usize) {
        let mut stack = self.stack.borrow_mut();
        stack.truncate(index);
    }

    fn release_formatting(&self, removed: &[LocalName]) {
        for name in removed {
            if let Some(open) = formatting_index(name).and_then(|index| self.open.get(index)) {
                open.set(open.get().saturating_sub(1));
                self.total.set(self.total.get().saturating_sub(1));
            }
        }
    }

    fn in_foreign(&self) -> bool {
        self.stack
            .borrow()
            .iter()
            .any(|name| matches!(name.as_ref(), "svg" | "math"))
    }
}

impl TokenSink for FormattingCost {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        if self.cost.get() == u64::MAX {
            return TokenSinkResult::Continue;
        }
        let raw_name = self.raw_text.borrow().clone();
        if let Some(raw) = raw_name {
            let closes = matches!(
                &token,
                Token::TagToken(tag)
                    if matches!(tag.kind, TagKind::EndTag) && tag.name == raw
            );
            if !closes {
                return TokenSinkResult::Continue;
            }
            self.raw_text.replace(None);
        }
        if let Token::TagToken(tag) = &token
            && matches!(tag.kind, TagKind::StartTag)
        {
            self.count_start();
        }
        match token {
            Token::TagToken(tag) => match tag.kind {
                TagKind::StartTag => {
                    if let Some(open) =
                        formatting_index(&tag.name).and_then(|index| self.open.get(index))
                    {
                        open.set(open.get().saturating_add(1));
                        self.total.set(self.total.get().saturating_add(1));
                        if opens_element(&tag.name, tag.self_closing) {
                            self.push_open(tag.name.clone());
                        }
                        self.charge();
                    } else {
                        self.auto_close(&tag.name);
                        if opens_element(&tag.name, tag.self_closing) {
                            self.push_open(tag.name.clone());
                        }
                        // A non-formatting start tag reconstructs the active
                        // formatting elements before insertion, and the tree
                        // builder also walks the open stack. Charge both so a
                        // wide run cannot hide either walk.
                        self.charge();
                        self.charge_depth();
                    }
                    if is_raw_text_element(&tag.name) && !self.in_foreign() {
                        self.raw_text.replace(Some(tag.name));
                    }
                }
                TagKind::EndTag => {
                    let is_formatting = formatting_index(&tag.name).is_some();
                    let Some(index) = self.find_open(&tag.name) else {
                        // Adoption still scans the active-formatting list when
                        // the element is no longer on the open stack, so a
                        // flood of `</i>` after a block close must charge it.
                        if is_formatting {
                            self.charge();
                        }
                        self.charge_depth();
                        return TokenSinkResult::Continue;
                    };
                    if formatting_index(&tag.name).is_some() {
                        // Adoption agency: when a block element sits above the
                        // formatting element, the block stays open and the
                        // formatting element is cloned inside it. Keep the
                        // block on the stack and leave the formatting charge in
                        // place; otherwise a run of `<b><div></b>` would erase
                        // the nesting depth and the active-formatting count.
                        if index.saturating_add(1) == self.stack.borrow().len() {
                            if let Some(removed) = self.remove_at(index) {
                                self.release_formatting(std::slice::from_ref(&removed));
                            }
                        } else {
                            let _ = self.remove_at(index);
                            self.charge();
                            self.charge_depth();
                        }
                    } else {
                        // Closing a block pops formatting elements from the
                        // stack, but they stay in the active-formatting list
                        // and are reconstructed for following text. Keep the
                        // charge; only an explicit formatting end tag removes
                        // it (and only when no block sits above it).
                        self.truncate_from(index);
                    }
                }
            },
            Token::CharacterTokens(_) | Token::NullCharacterToken => self.charge(),
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

#[derive(Default)]
struct TextContent {
    text: RefCell<String>,
    skipping: RefCell<Option<(LocalName, u32)>>,
}

impl TokenSink for TextContent {
    type Handle = ();

    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<()> {
        let mut skipping = self.skipping.borrow_mut();
        match token {
            Token::TagToken(tag) => {
                if skipping.is_none() {
                    if matches!(tag.kind, TagKind::StartTag) {
                        // Self-closing foreign elements (`<svg/>`, `<math/>`) do
                        // not emit an end tag; treating them as an open dropped
                        // subtree would swallow the rest of the document.
                        let self_closing_foreign =
                            tag.self_closing && matches!(tag.name.as_ref(), "svg" | "math");
                        if is_dropped_with_content(&tag.name) && !self_closing_foreign {
                            *skipping = Some((tag.name, 0));
                        } else if is_line_break(&tag.name) {
                            self.text.borrow_mut().push('\n');
                        }
                    }
                } else if let Some((name, depth)) = skipping.as_mut()
                    && *name == tag.name
                {
                    if is_raw_text_element(name) {
                        // In raw-text/RCDATA content, a same-named start tag is
                        // text; only the matching end tag leaves the subtree.
                        if matches!(tag.kind, TagKind::EndTag) {
                            *skipping = None;
                        }
                    } else {
                        match (tag.kind, depth.checked_sub(1)) {
                            (TagKind::StartTag, _)
                                if !(tag.self_closing
                                    && matches!(tag.name.as_ref(), "svg" | "math")) =>
                            {
                                *depth = depth.saturating_add(1)
                            }
                            (TagKind::StartTag, _) => {}
                            (TagKind::EndTag, Some(left)) => *depth = left,
                            (TagKind::EndTag, None) => *skipping = None,
                        }
                    }
                }
            }
            Token::CharacterTokens(text) if skipping.is_none() => {
                self.text.borrow_mut().push_str(&text);
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}
