// src/mapi/rtf.rs
//
// RTF body handling for the MAPI surface (MS-OXRTFCP + MS-OXBBODY).
//
// `PidTagRtfCompressed` (`PR_RTF_COMPRESSED`, 0x1009) MUST carry a genuine
// MS-OXRTFCP `RTFCOMPRESSED` stream — never the HTML body bytes under the RTF
// property tag. Stalwart/JMAP stores text and HTML bodies, so this module:
//
//   * compresses/decompresses MS-OXRTFCP streams through the maintained
//     `compressed-rtf` codec, with explicit size bounds so a hostile compose
//     stream can never panic or exhaust memory;
//   * synthesises valid RTF from the best available body for the read path
//     (HTML formatting is preserved where practical, plain text otherwise);
//   * converts a client-written RTF body back into text/HTML for the JMAP
//     write path, so classic rich-text compose round-trips its content.
//
// Everything here is pure and synchronous; the caller owns the I/O and the
// size budget. No `unwrap`/`expect`/indexing on untrusted input.

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use thiserror::Error;

/// Upper bound on an RTF stream the gateway will accept or produce. A body is
/// bounded by the compose budget in practice; this is a final guard against a
/// hostile `RAWSIZE` field or run stream.
pub const MAX_RTF_BYTES: usize = 32 * 1024 * 1024;

/// The RTF prologue shared by every synthesised document. It declares the
/// ANSI code page and a single default font so Outlook renders it faithfully.
const RTF_HEADER: &str =
    "{\\rtf1\\ansi\\ansicpg1252\\deff0{\\fonttbl{\\f0\\fswiss Calibri;}}\\fs22 ";

/// `COMPTYPE` value for an uncompressed (`MELA`) stream ([MS-OXRTFCP]
/// §2.1.3.1.1), stored little-endian as the bytes `4D 45 4C 41`.
const COMPTYPE_UNCOMPRESSED: u32 = 0x414C_454D;

#[derive(Debug, Error)]
pub enum RtfError {
    #[error("RTF stream too large ({0} bytes)")]
    TooLarge(usize),
    #[error("malformed compressed RTF: {0}")]
    Malformed(String),
}

/// Compress raw RTF text into an MS-OXRTFCP `RTFCOMPRESSED` blob.
pub fn compress(raw_rtf: &str) -> Result<Vec<u8>, RtfError> {
    if raw_rtf.len() > MAX_RTF_BYTES {
        return Err(RtfError::TooLarge(raw_rtf.len()));
    }
    compressed_rtf::compress_rtf(raw_rtf).map_err(|e| RtfError::Malformed(e.to_string()))
}

/// Decompress an MS-OXRTFCP `RTFCOMPRESSED` blob back to raw RTF text.
///
/// The header is validated before the codec runs (length, declared `RAWSIZE`,
/// `COMPTYPE`) and the decoded length is checked afterwards, so a malformed or
/// oversized stream is a typed error rather than an allocation or a panic.
pub fn decompress(compressed: &[u8]) -> Result<String, RtfError> {
    if compressed.len() < 16 {
        return Err(RtfError::Malformed(
            "shorter than the 16-byte header".into(),
        ));
    }
    if compressed.len() > MAX_RTF_BYTES {
        return Err(RtfError::TooLarge(compressed.len()));
    }
    // Header layout (MS-OXRTFCP §2.1.3.1.1): COMPSIZE, RAWSIZE, COMPTYPE, CRC.
    let field = |range: std::ops::Range<usize>| -> Result<u32, RtfError> {
        compressed
            .get(range)
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
            .map(u32::from_le_bytes)
            .ok_or_else(|| RtfError::Malformed("truncated header".into()))
    };
    let raw_size = usize::try_from(field(4..8)?).unwrap_or(usize::MAX);
    if raw_size > MAX_RTF_BYTES {
        return Err(RtfError::TooLarge(raw_size));
    }
    // The codec slices `data[16..RAWSIZE+16]` verbatim for an UNCOMPRESSED
    // (`MELA`) stream, so a declared RAWSIZE past the actual contents would
    // panic; reject it here before the codec runs. A COMPRESSED (`LZFu`)
    // stream legitimately expands far beyond its input, so no such bound.
    if field(8..12)? == COMPTYPE_UNCOMPRESSED && raw_size > compressed.len().saturating_sub(16) {
        return Err(RtfError::Malformed(
            "UNCOMPRESSED RAWSIZE exceeds the stream".into(),
        ));
    }
    let text = compressed_rtf::decompress_rtf(compressed)
        .map_err(|e| RtfError::Malformed(e.to_string()))?;
    if text.len() > MAX_RTF_BYTES {
        return Err(RtfError::TooLarge(text.len()));
    }
    Ok(text)
}

/// Synthesise a valid RTF document from the best available body. HTML wins
/// when it carries content (formatting preserved); otherwise the plain text is
/// wrapped. An empty message yields a minimal but valid RTF document.
pub fn body_to_rtf(html: Option<&str>, text: Option<&str>) -> String {
    match (html, text) {
        (Some(h), _) if !h.trim().is_empty() => html_to_rtf(h),
        (_, Some(t)) if !t.is_empty() => text_to_rtf(t),
        _ => format!("{RTF_HEADER}}}"),
    }
}

/// Convert HTML into RTF, preserving the common formatting an email body uses
/// (bold/italic/underline/strike, paragraphs, line breaks, lists, links as
/// text). `<style>`/`<script>`/`<head>`/`<title>` content is dropped.
pub fn html_to_rtf(html: &str) -> String {
    let mut out = String::with_capacity(html.len().saturating_add(64));
    out.push_str(RTF_HEADER);
    let mut bold = 0i32;
    let mut italic = 0i32;
    let mut underline = 0i32;
    let mut strike = 0i32;
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'<' {
            if let Some(rel) = html.get(i..).and_then(|s| s.find('>')) {
                let tag = &html[i.saturating_add(1)..i.saturating_add(rel)];
                let next = i.saturating_add(rel).saturating_add(1);
                let (name, closing, self_closing) = parse_tag(tag);
                if !closing
                    && !self_closing
                    && matches!(name.as_str(), "style" | "script" | "head" | "title")
                {
                    i = skip_html_element(html, next, &name);
                    continue;
                }
                apply_html_tag(
                    &name,
                    closing,
                    &mut out,
                    &mut bold,
                    &mut italic,
                    &mut underline,
                    &mut strike,
                );
                i = next;
            } else {
                push_rtf_text(&mut out, html.get(i..).unwrap_or_default());
                break;
            }
        } else if b == b'&' {
            if let Some(rel) = html.get(i..).and_then(|s| s.find(';')) {
                if let Some(ch) = decode_entity(&html[i.saturating_add(1)..i.saturating_add(rel)]) {
                    push_rtf_char(&mut out, ch);
                    i = i.saturating_add(rel).saturating_add(1);
                } else {
                    push_rtf_char(&mut out, '&');
                    i = i.saturating_add(1);
                }
            } else {
                push_rtf_char(&mut out, '&');
                i = i.saturating_add(1);
            }
        } else {
            let ch = html.get(i..).and_then(|s| s.chars().next()).unwrap_or(' ');
            push_rtf_char(&mut out, ch);
            i = i.saturating_add(ch.len_utf8());
        }
    }
    if bold > 0 {
        out.push_str("\\b0 ");
    }
    if italic > 0 {
        out.push_str("\\i0 ");
    }
    if underline > 0 {
        out.push_str("\\ulnone ");
    }
    if strike > 0 {
        out.push_str("\\strike0 ");
    }
    out.push('}');
    out
}

/// Convert plain text into RTF (newlines become `\par`).
pub fn text_to_rtf(text: &str) -> String {
    let mut out = String::with_capacity(text.len().saturating_add(64));
    out.push_str(RTF_HEADER);
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' => out.push_str("\\par "),
            c => push_rtf_char(&mut out, c),
        }
    }
    out.push('}');
    out
}

/// Extract plain text from raw RTF, dropping formatting and destinations.
pub fn rtf_to_plain(rtf: &str) -> String {
    let mut out = String::new();
    for piece in parse_rtf(rtf) {
        match piece {
            Piece::Text(_, t) => out.push_str(&t),
            Piece::Break => out.push('\n'),
            Piece::Tab => out.push('\t'),
        }
    }
    out.trim().to_string()
}

/// Convert raw RTF into simple HTML (`<b>/<i>/<u>/<s>`, `<br>` for paragraphs).
pub fn rtf_to_html(rtf: &str) -> String {
    let mut out = String::new();
    let mut open = Style::default();
    for piece in parse_rtf(rtf) {
        match piece {
            Piece::Text(style, t) => {
                reconcile(&mut out, &mut open, style);
                push_html_escaped(&mut out, &t);
            }
            Piece::Break => {
                reconcile(&mut out, &mut open, Style::default());
                out.push_str("<br>");
            }
            Piece::Tab => out.push('\t'),
        }
    }
    reconcile(&mut out, &mut open, Style::default());
    out
}

// ---------------------------------------------------------------------------
// HTML → RTF helpers
// ---------------------------------------------------------------------------

fn parse_tag(tag: &str) -> (String, bool, bool) {
    let tag = tag.trim();
    let closing = tag.starts_with('/');
    let self_closing = tag.ends_with('/');
    let body = tag.trim_start_matches('/');
    let name_end = body
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(body.len());
    let name = body[..name_end].to_ascii_lowercase();
    (name, closing, self_closing)
}

fn apply_html_tag(
    name: &str,
    closing: bool,
    out: &mut String,
    bold: &mut i32,
    italic: &mut i32,
    underline: &mut i32,
    strike: &mut i32,
) {
    match name {
        "b" | "strong" => toggle(bold, !closing, out, "\\b ", "\\b0 "),
        "i" | "em" => toggle(italic, !closing, out, "\\i ", "\\i0 "),
        "u" => toggle(underline, !closing, out, "\\ul ", "\\ulnone "),
        "s" | "strike" | "del" => toggle(strike, !closing, out, "\\strike ", "\\strike0 "),
        "br" => out.push_str("\\line "),
        "li" if !closing => out.push_str("\\par \\u8226? "),
        "p" | "div" | "tr" | "blockquote" | "pre" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            if closing =>
        {
            out.push_str("\\par ");
        }
        "td" | "th" if closing => out.push_str("\\tab "),
        _ => {}
    }
}

fn toggle(counter: &mut i32, on: bool, out: &mut String, on_word: &str, off_word: &str) {
    if on {
        if *counter == 0 {
            out.push_str(on_word);
        }
        *counter = counter.saturating_add(1);
    } else if *counter > 0 {
        *counter = counter.saturating_sub(1);
        if *counter == 0 {
            out.push_str(off_word);
        }
    }
}

/// Skip the content of a `<style>`/`<script>`/`<head>`/`<title>` element,
/// returning the byte index just past its closing tag.
fn skip_html_element(html: &str, from: usize, name: &str) -> usize {
    let Some(rest) = html.get(from..) else {
        return html.len();
    };
    let close = format!("</{name}");
    let lower = rest.to_ascii_lowercase();
    let Some(pos) = lower.find(&close) else {
        return html.len();
    };
    let after = from.saturating_add(pos);
    match html.get(after..).and_then(|s| s.find('>')) {
        Some(gt) => after.saturating_add(gt).saturating_add(1),
        None => html.len(),
    }
}

fn decode_entity(ent: &str) -> Option<char> {
    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
    } else if let Some(dec) = ent.strip_prefix('#') {
        dec.parse::<u32>().ok().and_then(char::from_u32)
    } else {
        match ent.to_ascii_lowercase().as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{00A0}'),
            "copy" => Some('\u{00A9}'),
            "reg" => Some('\u{00AE}'),
            "trade" => Some('\u{2122}'),
            "hellip" => Some('\u{2026}'),
            "mdash" => Some('\u{2014}'),
            "ndash" => Some('\u{2013}'),
            "lsquo" => Some('\u{2018}'),
            "rsquo" => Some('\u{2019}'),
            "ldquo" => Some('\u{201C}'),
            "rdquo" => Some('\u{201D}'),
            _ => None,
        }
    }
}

fn push_rtf_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        push_rtf_char(out, ch);
    }
}

fn push_rtf_char(out: &mut String, ch: char) {
    match ch {
        '\\' => out.push_str("\\\\"),
        '{' => out.push_str("\\{"),
        '}' => out.push_str("\\}"),
        '\t' => out.push_str("\\tab "),
        '\r' | '\n' => out.push(' '),
        c if (c as u32) < 0x20 => {}
        c if c.is_ascii() => out.push(c),
        c => {
            let cp = c as u32;
            if cp <= 0xFFFF {
                // RTF `\uN` carries a signed 16-bit value.
                out.push_str("\\u");
                let signed = u16::try_from(cp).unwrap_or_default().cast_signed();
                out.push_str(&i32::from(signed).to_string());
                out.push('?');
            } else {
                let v = cp.saturating_sub(0x10000);
                let hi = 0xD800u32.saturating_add((v >> 10) & 0x3FF);
                let lo = 0xDC00u32.saturating_add(v & 0x3FF);
                for unit in [hi, lo] {
                    out.push_str("\\u");
                    let signed = u16::try_from(unit).unwrap_or_default().cast_signed();
                    out.push_str(&i32::from(signed).to_string());
                    out.push('?');
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// RTF → text/HTML parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Style {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}

enum Piece {
    Text(Style, String),
    Break,
    Tab,
}

fn push_piece(pieces: &mut Vec<Piece>, style: Style, ch: char) {
    if let Some(Piece::Text(s, text)) = pieces.last_mut()
        && *s == style
    {
        text.push(ch);
        return;
    }
    pieces.push(Piece::Text(style, ch.to_string()));
}

fn parse_rtf(rtf: &str) -> Vec<Piece> {
    let chars: Vec<char> = rtf.chars().collect();
    let len = chars.len();
    let mut pieces: Vec<Piece> = Vec::new();
    let mut style = Style::default();
    let mut stack: Vec<Style> = Vec::new();
    let mut pending_high: Option<u16> = None;
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        match c {
            '{' => {
                if is_destination_group(&chars, i.saturating_add(1)) {
                    i = skip_group(&chars, i);
                } else {
                    stack.push(style);
                    i = i.saturating_add(1);
                }
            }
            '}' => {
                if let Some(prev) = stack.pop() {
                    style = prev;
                }
                i = i.saturating_add(1);
            }
            '\\' => {
                i = i.saturating_add(1);
                let Some(&n) = chars.get(i) else { break };
                match n {
                    '\\' | '{' | '}' => {
                        push_piece(&mut pieces, style, n);
                        i = i.saturating_add(1);
                    }
                    '\'' => {
                        let hi = chars.get(i.saturating_add(1)).and_then(|c| c.to_digit(16));
                        let lo = chars.get(i.saturating_add(2)).and_then(|c| c.to_digit(16));
                        if let (Some(a), Some(b)) = (hi, lo) {
                            let byte = u8::try_from((a << 4) | b).unwrap_or_default();
                            push_piece(&mut pieces, style, char::from(byte));
                            i = i.saturating_add(3);
                        } else {
                            i = i.saturating_add(1);
                        }
                    }
                    '*' => {
                        i = skip_after_star(&chars, i.saturating_add(1));
                    }
                    c if c.is_ascii_alphabetic() => {
                        let (word, param, mut next) = read_control_word(&chars, i);
                        if word == "u" {
                            if let Some(n) = param {
                                let unit = (n as i64 & 0xFFFF) as u16;
                                if (0xD800..=0xDBFF).contains(&unit) {
                                    pending_high = Some(unit);
                                } else if (0xDC00..=0xDFFF).contains(&unit) {
                                    if let Some(hi) = pending_high.take() {
                                        let cp = 0x1_0000u32
                                            .saturating_add(
                                                u32::from(hi).saturating_sub(0xD800) << 10,
                                            )
                                            .saturating_add(u32::from(unit).saturating_sub(0xDC00));
                                        if let Some(ch) = char::from_u32(cp) {
                                            push_piece(&mut pieces, style, ch);
                                        }
                                    }
                                } else if let Some(ch) = char::from_u32(u32::from(unit)) {
                                    push_piece(&mut pieces, style, ch);
                                }
                            }
                            // Skip the fallback character that follows `\uN`.
                            if let Some(&next_ch) = chars.get(next) {
                                match next_ch {
                                    '{' | '}' => {}
                                    '\\' if chars.get(next.saturating_add(1)) == Some(&'\'') => {
                                        next = next.saturating_add(4).min(len);
                                    }
                                    '\\' => {}
                                    _ => next = next.saturating_add(1),
                                }
                            }
                        } else {
                            apply_control_word(&word, param, &mut style, &mut pieces);
                        }
                        i = next;
                    }
                    '\r' | '\n' => i = i.saturating_add(1),
                    _ => i = i.saturating_add(1),
                }
            }
            '\r' | '\n' => i = i.saturating_add(1),
            c => {
                push_piece(&mut pieces, style, c);
                i = i.saturating_add(1);
            }
        }
    }
    pieces
}

fn apply_control_word(word: &str, param: Option<i32>, style: &mut Style, pieces: &mut Vec<Piece>) {
    let flag = |p: Option<i32>| p.map(|v| v != 0).unwrap_or(true);
    match word {
        "b" => style.bold = flag(param),
        "i" => style.italic = flag(param),
        "ul" => style.underline = flag(param),
        "ulnone" => style.underline = false,
        "strike" | "striked" => style.strike = flag(param),
        "plain" => *style = Style::default(),
        "par" | "line" | "row" => pieces.push(Piece::Break),
        "tab" | "cell" => pieces.push(Piece::Tab),
        "bullet" => push_piece(pieces, *style, '\u{2022}'),
        "emdash" => push_piece(pieces, *style, '\u{2014}'),
        "endash" => push_piece(pieces, *style, '\u{2013}'),
        "lquote" => push_piece(pieces, *style, '\u{2018}'),
        "rquote" => push_piece(pieces, *style, '\u{2019}'),
        "ldblquote" => push_piece(pieces, *style, '\u{201C}'),
        "rdblquote" => push_piece(pieces, *style, '\u{201D}'),
        "~" => push_piece(pieces, *style, '\u{00A0}'),
        "_" => push_piece(pieces, *style, '\u{2011}'),
        _ => {}
    }
}

fn read_control_word(chars: &[char], start: usize) -> (String, Option<i32>, usize) {
    let mut i = start;
    let mut word = String::new();
    while let Some(&c) = chars.get(i) {
        if !c.is_ascii_alphabetic() {
            break;
        }
        word.push(c.to_ascii_lowercase());
        i = i.saturating_add(1);
    }
    let mut j = i;
    let neg = chars.get(j) == Some(&'-');
    if neg {
        j = j.saturating_add(1);
    }
    let digits_start = j;
    let mut val: i64 = 0;
    while let Some(&c) = chars.get(j) {
        let Some(digit) = c.to_digit(10) else { break };
        val = val.saturating_mul(10).saturating_add(i64::from(digit));
        if val > i64::from(i32::MAX) {
            val = i64::from(i32::MAX);
        }
        j = j.saturating_add(1);
    }
    let param = if j > digits_start {
        i = j;
        let signed = if neg { val.saturating_neg() } else { val };
        Some(i32::try_from(signed).unwrap_or(if neg { i32::MIN } else { i32::MAX }))
    } else {
        None
    };
    // A single trailing space terminates the control word and is not output.
    if chars.get(i) == Some(&' ') {
        i = i.saturating_add(1);
    }
    (word, param, i)
}

fn is_destination_group(chars: &[char], mut i: usize) -> bool {
    while let Some(&c) = chars.get(i) {
        if !matches!(c, ' ' | '\t' | '\r' | '\n') {
            break;
        }
        i = i.saturating_add(1);
    }
    if chars.get(i) != Some(&'\\') {
        return false;
    }
    i = i.saturating_add(1);
    if chars.get(i) == Some(&'*') {
        return true;
    }
    let start = i;
    while let Some(&c) = chars.get(i) {
        if !c.is_ascii_alphabetic() {
            break;
        }
        i = i.saturating_add(1);
    }
    if start == i {
        return false;
    }
    let word: String = chars
        .get(start..i)
        .unwrap_or_default()
        .iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    matches!(
        word.as_str(),
        "fonttbl"
            | "colortbl"
            | "stylesheet"
            | "info"
            | "pict"
            | "object"
            | "header"
            | "headerl"
            | "headerr"
            | "headerf"
            | "footer"
            | "footerl"
            | "footerr"
            | "footerf"
            | "footnote"
            | "fldinst"
            | "xmlnstbl"
            | "listtable"
            | "listoverridetable"
            | "rsidtbl"
            | "generator"
            | "themedata"
            | "colorschememapping"
            | "latentstyles"
            | "datastore"
            | "mmathpr"
            | "filetbl"
            | "revtbl"
            | "pnseclvl"
            | "listtext"
            | "shpinst"
            | "shprslt"
            | "bkmkstart"
            | "bkmkend"
    )
}

/// Skip a whole group starting at `open_index` (which must be `{`), returning
/// the index just past its matching `}`.
fn skip_group(chars: &[char], open_index: usize) -> usize {
    let mut depth = 0i32;
    let mut i = open_index;
    while let Some(&c) = chars.get(i) {
        match c {
            '\\' => {
                i = i.saturating_add(2);
                continue;
            }
            '{' => depth = depth.saturating_add(1),
            '}' => {
                depth = depth.saturating_sub(1);
                if depth <= 0 {
                    return i.saturating_add(1);
                }
            }
            _ => {}
        }
        i = i.saturating_add(1);
    }
    chars.len()
}

/// Skip to the `}` that closes the CURRENT group, starting just after `\*`.
fn skip_after_star(chars: &[char], start: usize) -> usize {
    let mut depth = 0i32;
    let mut i = start;
    while let Some(&c) = chars.get(i) {
        match c {
            '\\' => {
                i = i.saturating_add(2);
                continue;
            }
            '{' => depth = depth.saturating_add(1),
            '}' => {
                if depth == 0 {
                    return i.saturating_add(1);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
        i = i.saturating_add(1);
    }
    chars.len()
}

fn reconcile(out: &mut String, open: &mut Style, want: Style) {
    if open.strike && !want.strike {
        out.push_str("</s>");
        open.strike = false;
    }
    if open.underline && !want.underline {
        out.push_str("</u>");
        open.underline = false;
    }
    if open.italic && !want.italic {
        out.push_str("</i>");
        open.italic = false;
    }
    if open.bold && !want.bold {
        out.push_str("</b>");
        open.bold = false;
    }
    if want.bold && !open.bold {
        out.push_str("<b>");
        open.bold = true;
    }
    if want.italic && !open.italic {
        out.push_str("<i>");
        open.italic = true;
    }
    if want.underline && !open.underline {
        out.push_str("<u>");
        open.underline = true;
    }
    if want.strike && !open.strike {
        out.push_str("<s>");
        open.strike = true;
    }
}

fn push_html_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("<br>"),
            c => out.push(c),
        }
    }
}
