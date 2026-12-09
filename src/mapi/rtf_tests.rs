use super::rtf::{
    MAX_RTF_BYTES, RtfError, body_to_rtf, compress, decompress, html_to_rtf, rtf_to_html,
    rtf_to_plain, text_to_rtf,
};

/// Little-endian bytes of the MS-OXRTFCP `COMPRESSED` (`LZFu`) tag.
const COMPRESSED_TAG: [u8; 4] = [0x4C, 0x5A, 0x46, 0x75];
/// Little-endian bytes of the MS-OXRTFCP `UNCOMPRESSED` (`MELA`) tag.
const UNCOMPRESSED_TAG: [u8; 4] = [0x4D, 0x45, 0x4C, 0x41];

fn le_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[test]
fn compress_emits_a_valid_ms_oxrtfcp_header() {
    let raw = "{\\rtf1\\ansi Hello, world!}";
    let blob = compress(raw).expect("compress");
    assert!(blob.len() >= 16);
    let compsize = le_u32(&blob[0..4]) as usize;
    let rawsize = le_u32(&blob[4..8]) as usize;
    let comptype = &blob[8..12];
    assert_eq!(compsize + 4, blob.len(), "COMPSIZE + 4 == total length");
    assert_eq!(rawsize, raw.len(), "RAWSIZE == uncompressed length");
    assert_eq!(comptype, COMPRESSED_TAG, "COMPTYPE == LZFu");
    // Decompression re-validates the CRC over the contents.
    assert_eq!(decompress(&blob).expect("decompress"), raw);
}

#[test]
fn ms_oxrtfcp_spec_example1_roundtrips_byte_exact() {
    // [MS-OXRTFCP] §3.1 "Example 1: Simple Compressed RTF" — the exact
    // compressed bytes and their uncompressed source. Decoding and re-encoding
    // must be byte-identical, proving the codec matches the spec (not just
    // self-consistency).
    const COMPRESSED: &[u8] = &[
        0x2d, 0x00, 0x00, 0x00, 0x2b, 0x00, 0x00, 0x00, 0x4c, 0x5a, 0x46, 0x75, 0xf1, 0xc5, 0xc7,
        0xa7, 0x03, 0x00, 0x0a, 0x00, 0x72, 0x63, 0x70, 0x67, 0x31, 0x32, 0x35, 0x42, 0x32, 0x0a,
        0xf3, 0x20, 0x68, 0x65, 0x6c, 0x09, 0x00, 0x20, 0x62, 0x77, 0x05, 0xb0, 0x6c, 0x64, 0x7d,
        0x0a, 0x80, 0x0f, 0xa0,
    ];
    const RAW: &str = "{\\rtf1\\ansi\\ansicpg1252\\pard hello world}\r\n";
    assert_eq!(decompress(COMPRESSED).expect("decode spec vector"), RAW);
    assert_eq!(compress(RAW).expect("encode spec vector"), COMPRESSED);
}

#[test]
fn empty_and_simple_roundtrip() {
    for raw in ["", "{\\rtf1}", "{\\rtf1\\ansi plain text\\par }"] {
        let blob = compress(raw).expect("compress");
        assert_eq!(decompress(&blob).expect("decompress"), raw);
    }
}

#[test]
fn literal_runs_roundtrip() {
    // A string with no dictionary matches is emitted as literal tokens.
    let raw = "{\\rtf1 xyzqjv}";
    let blob = compress(raw).expect("compress");
    assert_eq!(decompress(&blob).expect("decompress"), raw);
}

#[test]
fn dictionary_reference_runs_shrink_and_roundtrip() {
    // Repetitive input matches the RTF control-word dictionary and compresses
    // below the raw size (i.e. reference tokens are actually emitted).
    let mut raw = String::from("{\\rtf1\\ansi ");
    for _ in 0..200 {
        raw.push_str("\\par \\pard\\plain\\f0 ");
    }
    raw.push('}');
    let blob = compress(&raw).expect("compress");
    assert!(
        blob.len() < raw.len(),
        "reference tokens should shrink repetitive RTF ({} >= {})",
        blob.len(),
        raw.len()
    );
    assert_eq!(decompress(&blob).expect("decompress"), raw);
}

#[test]
fn uncompressed_stream_is_accepted() {
    let raw = b"{\\rtf1 uncompressed body}";
    let mut blob = Vec::with_capacity(16 + raw.len());
    blob.extend_from_slice(&((raw.len() as u32) + 12).to_le_bytes()); // COMPSIZE
    blob.extend_from_slice(&(raw.len() as u32).to_le_bytes()); // RAWSIZE
    blob.extend_from_slice(&UNCOMPRESSED_TAG); // COMPTYPE
    blob.extend_from_slice(&0u32.to_le_bytes()); // CRC
    blob.extend_from_slice(raw);
    assert_eq!(
        decompress(&blob).expect("uncompressed decompress"),
        "{\\rtf1 uncompressed body}"
    );
}

#[test]
fn decompress_rejects_uncompressed_rawsize_past_stream_without_panicking() {
    // Regression: the `compressed-rtf` codec slices `data[16..RAWSIZE+16]`
    // verbatim for an UNCOMPRESSED (`MELA`) stream. A stream that declares a
    // RAWSIZE larger than its contents used to panic inside the codec; the
    // wrapper must reject it as a typed error first.
    let mut blob = Vec::new();
    blob.extend_from_slice(&16u32.to_le_bytes()); // COMPSIZE = 12 + 4 contents
    blob.extend_from_slice(&100u32.to_le_bytes()); // RAWSIZE (lies)
    blob.extend_from_slice(&UNCOMPRESSED_TAG);
    blob.extend_from_slice(&0u32.to_le_bytes()); // CRC (ignored for MELA)
    blob.extend_from_slice(b"abcd"); // only 4 content bytes
    assert!(matches!(decompress(&blob), Err(RtfError::Malformed(_))));
}

#[test]
fn decompress_rejects_short_input() {
    assert!(matches!(decompress(&[0u8; 8]), Err(RtfError::Malformed(_))));
    assert!(matches!(decompress(&[]), Err(RtfError::Malformed(_))));
}

#[test]
fn decompress_rejects_invalid_compression_type() {
    let raw = "{\\rtf1 x}";
    let mut blob = compress(raw).expect("compress");
    blob[8..12].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
    assert!(matches!(decompress(&blob), Err(RtfError::Malformed(_))));
}

#[test]
fn decompress_rejects_crc_mismatch() {
    let raw = "{\\rtf1 crc check body that is long enough}";
    let mut blob = compress(raw).expect("compress");
    // Flip a content byte (past the 16-byte header).
    let last = blob.len() - 1;
    blob[last] ^= 0xFF;
    assert!(matches!(decompress(&blob), Err(RtfError::Malformed(_))));
}

#[test]
fn decompress_rejects_oversized_declared_raw_size() {
    let mut blob = Vec::with_capacity(16);
    blob.extend_from_slice(&12u32.to_le_bytes()); // COMPSIZE
    blob.extend_from_slice(&((MAX_RTF_BYTES as u32) + 1).to_le_bytes()); // RAWSIZE
    blob.extend_from_slice(&COMPRESSED_TAG);
    blob.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(decompress(&blob), Err(RtfError::TooLarge(_))));
}

#[test]
fn html_bold_italic_roundtrips_through_rtf() {
    let html = "<p>Hello <b>bold</b> and <i>italic</i>.</p>";
    let rtf = html_to_rtf(html);
    assert!(rtf.contains("\\b "), "bold control word emitted");
    assert!(rtf.contains("\\i "), "italic control word emitted");
    assert!(rtf.starts_with("{\\rtf1"), "valid RTF prologue");
    // The RTF is a genuine compressed stream.
    let blob = compress(&rtf).expect("compress");
    let back = decompress(&blob).expect("decompress");
    assert_eq!(back, rtf);
    let html_back = rtf_to_html(&back);
    assert!(html_back.contains("<b>bold</b>"), "got {html_back}");
    assert!(html_back.contains("<i>italic</i>"), "got {html_back}");
}

#[test]
fn html_style_and_script_are_dropped() {
    let html = "<style>.x{color:red}</style><script>alert(1)</script><p>Visible</p>";
    let rtf = html_to_rtf(html);
    let plain = rtf_to_plain(&rtf);
    assert_eq!(plain, "Visible");
    assert!(!rtf.contains("color:red"));
    assert!(!rtf.contains("alert"));
}

#[test]
fn html_entities_decode_and_reencode() {
    let rtf = html_to_rtf("<p>a &amp; b &lt; c &#65; &#x42;</p>");
    let plain = rtf_to_plain(&rtf);
    assert_eq!(plain, "a & b < c A B");
}

#[test]
fn unicode_is_escaped_and_recovered() {
    let html = "<p>Grüße 中文 😀</p>";
    let rtf = html_to_rtf(html);
    // The synthesised RTF must be pure ASCII for the codec.
    assert!(rtf.is_ascii(), "RTF must be ASCII: {rtf}");
    assert!(rtf.contains("\\u"), "non-ASCII escaped as \\uN");
    let plain = rtf_to_plain(&rtf);
    assert_eq!(plain, "Grüße 中文 😀");
}

#[test]
fn text_to_rtf_preserves_newlines_as_paragraphs() {
    let rtf = text_to_rtf("line1\nline2\nline3");
    let plain = rtf_to_plain(&rtf);
    assert_eq!(plain, "line1\nline2\nline3");
}

#[test]
fn rtf_to_plain_strips_formatting_and_destinations() {
    let rtf = "{\\rtf1\\ansi{\\fonttbl{\\f0 Arial;}}\\f0 Hello \\b world\\b0 !\\par Second}";
    let plain = rtf_to_plain(rtf);
    // The space terminating `\b0` is a control-word delimiter, not output.
    assert_eq!(plain, "Hello world!\nSecond");
}

#[test]
fn rtf_to_html_emits_tags_and_escapes() {
    let rtf = "{\\rtf1\\ansi \\b bold\\b0  and <not-a-tag>\\par }";
    let html = rtf_to_html(rtf);
    assert!(html.contains("<b>bold</b>"), "got {html}");
    assert!(html.contains("&lt;not-a-tag&gt;"), "got {html}");
    assert!(html.contains("<br>"), "got {html}");
}

#[test]
fn rtf_hex_escapes_and_symbols() {
    // `\'e9` is Latin-1 é; `\emdash` and `\bullet` are named symbols.
    let rtf = "{\\rtf1 caf\\'e9 \\emdash \\bullet }";
    let plain = rtf_to_plain(rtf);
    assert!(plain.contains("café"), "got {plain}");
    assert!(plain.contains('\u{2014}'), "got {plain}");
    assert!(plain.contains('\u{2022}'), "got {plain}");
}

#[test]
fn body_to_rtf_prefers_html_then_text_then_empty() {
    let html = body_to_rtf(Some("<b>H</b>"), Some("T"));
    assert!(rtf_to_plain(&html).contains('H'));
    let text = body_to_rtf(None, Some("only text"));
    assert_eq!(rtf_to_plain(&text), "only text");
    let empty = body_to_rtf(None, None);
    assert!(empty.starts_with("{\\rtf1"));
    assert_eq!(rtf_to_plain(&empty), "");
    // Blank HTML falls back to text.
    let fallback = body_to_rtf(Some("   "), Some("text wins"));
    assert_eq!(rtf_to_plain(&fallback), "text wins");
}

#[test]
fn malformed_rtf_never_panics() {
    // Hostile / truncated inputs must never panic (they are parsed leniently).
    let cases = [
        "{\\rtf1 \\b unterminated",
        "}}}",
        "\\\\\\",
        "{\\rtf1 \\u}",
        "{\\rtf1 \\'zz}",
        "{\\rtf1 \\u99999999999999999999?}",
        "{\\rtf1 {\\*\\unknown huge }",
        "{\\rtf1 \\- \\_ \\~ \\cell \\row}",
        "{\\rtf1 \u{0}\u{1}\u{2}}",
    ];
    for case in cases {
        let _ = rtf_to_plain(case);
        let _ = rtf_to_html(case);
    }
}

#[test]
fn deeply_nested_groups_are_bounded() {
    let mut rtf = String::from("{\\rtf1 ");
    for _ in 0..10_000 {
        rtf.push('{');
    }
    rtf.push_str("deep");
    for _ in 0..10_000 {
        rtf.push('}');
    }
    // Must terminate without stack overflow / panic.
    let _ = rtf_to_plain(&rtf);
}
