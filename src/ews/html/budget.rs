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

use super::is_dropped_with_content;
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

fn is_raw_text(name: &str) -> bool {
    matches!(
        name,
        "iframe" | "noembed" | "noframes" | "script" | "style" | "textarea" | "title" | "xmp"
    )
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
}

const MAX_OPEN_ELEMENTS: usize = 1024;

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
        let depth = u64::try_from(self.stack.borrow().len()).unwrap_or(u64::MAX);
        self.cost.set(self.cost.get().saturating_add(depth));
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

    fn pop_open(&self, name: &LocalName) -> bool {
        let mut stack = self.stack.borrow_mut();
        if let Some(index) = stack.iter().rposition(|open| open == name) {
            stack.truncate(index);
            true
        } else {
            false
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
        match token {
            Token::TagToken(tag) => {
                let open = formatting_index(&tag.name).and_then(|index| self.open.get(index));
                match (tag.kind, open) {
                    (TagKind::StartTag, Some(open)) => {
                        open.set(open.get().saturating_add(1));
                        self.total.set(self.total.get().saturating_add(1));
                        if opens_element(&tag.name, tag.self_closing) {
                            self.push_open(tag.name.clone());
                        }
                        self.charge();
                        if is_raw_text(&tag.name) && !self.in_foreign() {
                            self.raw_text.replace(Some(tag.name));
                        }
                    }
                    (TagKind::StartTag, None) => {
                        if opens_element(&tag.name, tag.self_closing) {
                            self.push_open(tag.name.clone());
                        }
                        self.charge_depth();
                        if is_raw_text(&tag.name) && !self.in_foreign() {
                            self.raw_text.replace(Some(tag.name));
                        }
                    }
                    (TagKind::EndTag, Some(open)) if open.get() > 0 => {
                        open.set(open.get().saturating_sub(1));
                        self.total.set(self.total.get().saturating_sub(1));
                        if !self.pop_open(&tag.name) {
                            self.charge_depth();
                        }
                    }
                    (TagKind::EndTag, _) => {
                        if !self.pop_open(&tag.name) && !self.stack.borrow().is_empty() {
                            self.charge_depth();
                        }
                    }
                }
            }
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
                    if is_raw_text(name) {
                        // In raw-text/RCDATA content, a same-named start tag is
                        // text; only the matching end tag leaves the subtree.
                        if matches!(tag.kind, TagKind::EndTag) {
                            *skipping = None;
                        }
                    } else {
                        match (tag.kind, depth.checked_sub(1)) {
                            (TagKind::StartTag, _) => *depth = depth.saturating_add(1),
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
