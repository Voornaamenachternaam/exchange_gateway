use super::{
    NAME_TO_TAG, NulPolicy, OPAQUE, Part, SHARED_MIN_LEN, STR_I, Segments, TAG_TO_NAME, Wbxml,
    WbxmlLimits, is_byte_array_element,
};
use base64::Engine as _;

/// MS-ASWBXML ResolveRecipients code page (10) tags.
const CP10: u8 = 10;
const TP_RESPONSE: u8 = 0x06;
const TP_CERTIFICATES: u8 = 0x0C;
const TP_CERTIFICATE: u8 = 0x0D;

#[test]
fn resolve_recipients_certificates_block_roundtrips_wbxml() {
    let xml = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        r#"<ResolveRecipients xmlns="ResolveRecipients:">"#,
        "<Status>1</Status>",
        "<Response><To>alice@example.com</To><Status>1</Status>",
        "<RecipientCount>1</RecipientCount>",
        "<Recipient><Type>1</Type><DisplayName>Alice</DisplayName>",
        "<EmailAddress>alice@example.com</EmailAddress>",
        "<Certificates><Status>1</Status><CertificateCount>1</CertificateCount>",
        "<RecipientCount>1</RecipientCount>",
        "<Certificate>QUJD</Certificate>",
        "</Certificates>",
        "</Recipient></Response></ResolveRecipients>"
    );
    let wb = Wbxml::new().encode(xml).expect("encode must succeed");
    // Header is 4 bytes; find the Certificates token (0x0C|0x40) on
    // code page 10.
    let mut pages = vec![];
    let mut cp = 0u8;
    let mut i = 4usize;
    while i < wb.len() {
        if wb[i] == 0x00 {
            // SWITCH_PAGE
            cp = wb[i + 1];
            i += 2;
            continue;
        }
        let token = wb[i] & !0x40u8;
        pages.push((cp, token));
        if wb[i] & 0x40 != 0 || wb[i] == 0x01 {
            // content/END handling: scan inline strings for simplicity
        }
        if wb[i] == 0x03 {
            // STR_I
            let end = wb[i + 1..].iter().position(|&b| b == 0).unwrap() + i + 1;
            i = end + 1;
            continue;
        }
        i += 1;
    }
    assert!(
        pages.contains(&(CP10, TP_CERTIFICATES)),
        "Certificates must encode on code page 10, tokens: {pages:?}"
    );
    assert!(
        pages.contains(&(CP10, TP_CERTIFICATE)),
        "Certificate must encode on code page 10"
    );
    assert!(pages.contains(&(CP10, TP_RESPONSE)));
    assert!(
        !pages.contains(&(11u8, TP_CERTIFICATES)),
        "must not switch to ValidateCert page"
    );

    // Full decode round-trip preserves the certificate body.
    let decoded = Wbxml::new().decode(&wb).expect("decode");
    assert!(decoded.contains("<Certificates>"), "decoded: {decoded}");
    assert!(decoded.contains("<Certificate>QUJD</Certificate>"));
    assert!(decoded.contains("<CertificateCount>1</CertificateCount>"));
}

#[test]
fn resolve_recipients_certificates_status_only_and_count_only_roundtrip() {
    let xml = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        r#"<ResolveRecipients xmlns="ResolveRecipients:"><Status>1</Status>"#,
        "<Response><To>a@b.c</To><Status>1</Status><RecipientCount>1</RecipientCount>",
        "<Recipient><Type>1</Type><DisplayName>A</DisplayName>",
        "<EmailAddress>a@b.c</EmailAddress>",
        "<Certificates><Status>7</Status></Certificates>",
        "</Recipient></Response></ResolveRecipients>"
    );
    let wb = Wbxml::new().encode(xml).expect("encode");
    let decoded = Wbxml::new().decode(&wb).expect("decode");
    assert!(decoded.contains("<Certificates><Status>7</Status></Certificates>"));
}

/// The document's root code page is its default namespace: root-page
/// tags expand unqualified, SWITCH_PAGE-reached tags keep their prefix
/// ([MS-ASWBXML] §2.1.2.1 — a Sync document rooted on the AirSync page
/// carries `<AirSyncBase:BodyPreference>` inside `<Options>`).
#[test]
fn sync_root_page_expands_unqualified_and_switched_pages_prefixed() {
    let xml = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:">"#,
        r#"<Collections><Collection><SyncKey>1</SyncKey>"#,
        "<Options><AirSyncBase:BodyPreference><AirSyncBase:Type>2</AirSyncBase:Type>",
        "<AirSyncBase:TruncationSize>512</AirSyncBase:TruncationSize>",
        "</AirSyncBase:BodyPreference></Options>",
        "</Collection></Collections></Sync>"
    );
    let wb = Wbxml::new().encode(xml).expect("encode");
    let decoded = Wbxml::new().decode(&wb).expect("decode");
    assert!(
        decoded.contains("<Sync><Collections>"),
        "decoded: {decoded}"
    );
    assert!(decoded.contains("<SyncKey>1</SyncKey>"));
    assert!(
        decoded.contains("<AirSyncBase:BodyPreference>"),
        "decoded: {decoded}"
    );
    assert!(decoded.contains("<AirSyncBase:Type>2</AirSyncBase:Type>"));
    assert!(decoded.contains("<AirSyncBase:TruncationSize>512</AirSyncBase:TruncationSize>"));
    assert!(!decoded.contains("<AirSync:"));
    assert!(!decoded.contains("<Sync:"));
}

/// The decoded document is BYTE-EXACT: the tag/END emission is raw
/// `push_str` pieces and the open-element stack holds the `&'static` names
/// from `TAG_TO_NAME`, so the whole text is pinned here — including the
/// escaped value of a string element and an OPAQUE (base64) byte-array
/// value.
#[test]
fn decode_emits_byte_exact_xml_for_escaped_text_and_opaque() {
    let xml = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:">"#,
        "<Collections><Collection><SyncKey>a&amp;b&lt;x&gt;</SyncKey>",
        "<AirSyncBase:Content>QUJD</AirSyncBase:Content>",
        "</Collection></Collections></Sync>"
    );
    let wb = Wbxml::new().encode(xml).expect("encode");
    assert_eq!(
        Wbxml::new().decode(&wb).expect("decode"),
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
            "<Sync><Collections><Collection><SyncKey>a&amp;b&lt;x&gt;</SyncKey>",
            "<AirSyncBase:Content>QUJD</AirSyncBase:Content>",
            "</Collection></Collections></Sync>"
        )
    );
}

/// The two leniently-accepted tokens keep their exact expansions: `STR_T`
/// indexes the (always empty in this profile) string table, and `ENTITY`
/// becomes the numeric character reference `&#n;` — never the resolved
/// character, which would then be re-escaped on the next encode.
#[test]
fn decode_expands_str_t_and_entity_tokens_verbatim() {
    let body = [
        0x03, 0x01, 0x6A, 0x03, b'h', b'i', 0x00, // header + string table "hi\0"
        0x45, // <Sync> with content (page 0, token 0x05 | 0x40)
        0x83, 0x00, // STR_T offset 0 -> "hi"
        0x02, 0x26, // ENTITY 38 -> "&#38;"
        0x01, // </Sync>
    ];
    assert_eq!(
        Wbxml::new().decode(&body).expect("decode"),
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Sync>hi&#38;</Sync>"
    );
}

// ============ AUDIT.md §11: [MS-ASWBXML] conformance hardening ============
//
// The tests below hold the WBXML codec to the spec text shipped in
// exchange_protocols/: the full code page/token tables are diffed against
// [MS-ASWBXML] v20250520 §2.1.2.1, the per-token protocol-version matrix
// pins which entries are 16.1-capable, the byte-array-typed elements
// ([MS-ASDTYPE] §2.7.1, OPAQUE on the wire) are pinned to their spec
// declarations, and §3's worked example must round-trip byte-exactly.

const MS_ASWBXML_SPEC: &str = include_str!("../../exchange_protocols/[MS-ASWBXML].txt");
const MS_ASCMD_SPEC: &str = include_str!("../../exchange_protocols/[MS-ASCMD].txt");
const MS_ASAIRS_SPEC: &str = include_str!("../../exchange_protocols/[MS-ASAIRS].txt");
const MS_ASCON_SPEC: &str = include_str!("../../exchange_protocols/[MS-ASCON].txt");
const MS_ASEMAIL_SPEC: &str = include_str!("../../exchange_protocols/[MS-ASEMAIL].txt");

/// The [MS-ASWBXML] §2.1.2.1.x code pages that carry tag tables, as
/// (code page, page name). Code page 3 (AirNotify) is obsolete and has no
/// tags, so it is absent from both the spec tables and ours.
const SPEC_PAGES: &[(u8, &str)] = &[
    (0, "AirSync"),
    (1, "Contacts"),
    (2, "Email"),
    (4, "Calendar"),
    (5, "Move"),
    (6, "GetItemEstimate"),
    (7, "FolderHierarchy"),
    (8, "MeetingResponse"),
    (9, "Tasks"),
    (10, "ResolveRecipients"),
    (11, "ValidateCert"),
    (12, "Contacts2"),
    (13, "Ping"),
    (14, "Provision"),
    (15, "Search"),
    (16, "GAL"),
    (17, "AirSyncBase"),
    (18, "Settings"),
    (19, "DocumentLibrary"),
    (20, "ItemOperations"),
    (21, "ComposeMail"),
    (22, "Email2"),
    (23, "Notes"),
    (24, "RightsManagement"),
    (25, "Find"),
];

/// Slice a spec's body section, from its heading line (trimmed equality,
/// which skips the dotted table-of-contents entries) up to the next
/// numbered heading line.
fn spec_section<'a>(spec: &'a str, heading: &str) -> &'a str {
    let mut start = None;
    let mut offset = 0usize;
    for line in spec.split('\n') {
        if line.trim() == heading {
            start = Some(offset);
            break;
        }
        offset += line.len() + 1;
    }
    let start = start.unwrap_or_else(|| panic!("spec heading not found: {heading}"));
    let rest = &spec[start..];
    let mut body_end = rest.len();
    let mut pos = 0usize;
    for (idx, line) in rest.split('\n').enumerate() {
        if idx > 0 && spec_heading_line(line) {
            body_end = pos;
            break;
        }
        pos += line.len() + 1;
    }
    &rest[..body_end]
}

/// A line that opens a new spec body section, e.g. "2.2.2.15 Content" or
/// "2.1.3 Processing Rules" or "2.1.2.1.5 Code Page 4: Calendar": the
/// first token is a dotted section number of at least three parts that
/// ends in a digit.
fn spec_heading_line(line: &str) -> bool {
    let Some(first) = line.split_whitespace().next() else {
        return false;
    };
    first.split('.').filter(|p| !p.is_empty()).count() >= 3
        && first.ends_with(|c: char| c.is_ascii_digit())
        && first.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// Table-of-contents/page-footer noise inside [MS-ASWBXML] page sections.
fn spec_line_is_noise(line: &str) -> bool {
    let s = line.trim();
    if s.is_empty() {
        return true;
    }
    if s.split(" / ").count() == 2 && s.split(" / ").all(|p| p.trim().parse::<u32>().is_ok()) {
        return true;
    }
    s.starts_with("[MS-ASWBXML]")
        || s.starts_with("Exchange ActiveSync")
        || s.starts_with("Copyright")
        || s.starts_with("Release:")
        || s.starts_with("Note ")
        || s == "Tag name Token Protocol versions"
}

/// One [MS-ASWBXML] token-table row: (token, tag name, protocol versions).
/// Version tokens keep their trailing commas so callers can tell whether
/// the cell wraps onto the next line.
fn parse_spec_token_row(line: &str) -> Option<(u8, String, Vec<String>)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let tok_idx = tokens.iter().position(|t| {
        t.len() == 4 && t.starts_with("0x") && t[2..].bytes().all(|b| b.is_ascii_hexdigit())
    })?;
    let name_end = tokens[..tok_idx]
        .iter()
        .position(|t| *t == "\u{2014}" || *t == "\u{2013}")
        .unwrap_or(tok_idx);
    let name = tokens[..name_end].join(" ");
    let versions = tokens[tok_idx + 1..]
        .iter()
        .map(|t| t.to_string())
        .collect();
    Some((
        u8::from_str_radix(&tokens[tok_idx][2..], 16).ok()?,
        name,
        versions,
    ))
}

fn parse_spec_page_rows(section: &str) -> Vec<(u8, String, Vec<String>)> {
    let lines: Vec<&str> = section.split('\n').collect();
    let mut rows = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let s = lines[i].trim();
        i += 1;
        if spec_line_is_noise(s) {
            continue;
        }
        let Some((token, name, mut cell)) = parse_spec_token_row(s) else {
            continue;
        };
        // Join wrapped version cells: a trailing comma continues onto the
        // next non-noise line.
        while cell.last().is_some_and(|v| v.ends_with(',')) {
            while i < lines.len() && spec_line_is_noise(lines[i].trim()) {
                i += 1;
            }
            if i >= lines.len() {
                break;
            }
            if parse_spec_token_row(lines[i].trim()).is_some() {
                // The next row already started: leave it in the queue.
                break;
            }
            cell.extend(lines[i].split_whitespace().map(str::to_string));
            i += 1;
        }
        rows.push((token, name, cell));
    }
    rows
}

fn spec_versions_support_16_1(versions: &[String]) -> bool {
    versions
        .iter()
        .any(|v| matches!(v.trim_end_matches(','), "16.1" | "All"))
}

#[test]
fn wbxml_code_page_tables_match_ms_aswbxml_v20250520() {
    let mut spec_count = 0usize;
    let mut missing = Vec::new();
    let mut mismatched = Vec::new();
    for &(cp, page_name) in SPEC_PAGES {
        let heading = format!("2.1.2.1.{} Code Page {cp}: {page_name}", cp + 1);
        let section = spec_section(MS_ASWBXML_SPEC, &heading);
        for (token, name, _versions) in parse_spec_page_rows(section) {
            spec_count += 1;
            let expected = if cp == 0 {
                name.clone()
            } else {
                format!("{page_name}:{name}")
            };
            match TAG_TO_NAME.get(&[cp, token]) {
                Some(actual) if *actual == expected => {}
                Some(actual) => mismatched.push(format!(
                    "cp {cp} token 0x{token:02X}: spec '{expected}', table '{actual}'"
                )),
                None => missing.push(format!("cp {cp} token 0x{token:02X} {expected}")),
            }
        }
    }
    assert!(
        missing.is_empty(),
        "tags in [MS-ASWBXML] missing from TAG_TO_NAME: {missing:?}"
    );
    assert!(
        mismatched.is_empty(),
        "tag names diverging from [MS-ASWBXML]: {mismatched:?}"
    );
    assert_eq!(
        spec_count,
        TAG_TO_NAME.len(),
        "TAG_TO_NAME holds entries that [MS-ASWBXML] does not define"
    );
    // The encode-direction table must be the exact inverse of the decode
    // table so no tag resolves to a different token on the way out.
    assert_eq!(NAME_TO_TAG.len(), TAG_TO_NAME.len());
    for (&pair, &name) in TAG_TO_NAME.entries() {
        assert_eq!(
            NAME_TO_TAG.get(name),
            Some(&pair),
            "NAME_TO_TAG is not the inverse of TAG_TO_NAME for {name}"
        );
    }
}

#[test]
fn wbxml_token_version_matrix_pins_non_16_1_inventory() {
    // Tokens the spec does not offer at protocol version 16.1 (the only
    // version this gateway serves). They stay in the decode tables as
    // documented legacy inventory but the pinned list forces a conscious
    // decision whenever the tables or the spec revision change.
    const EXPECTED_NON_16_1: &[(u8, u8)] = &[
        (0, 0x19), // Truncation
        (1, 0x09), // Contacts:Body
        (1, 0x0A), // Contacts:BodySize
        (1, 0x0B), // Contacts:BodyTruncated
        (2, 0x05), // Email:Attachment
        (2, 0x06), // Email:Attachments (AirSyncBase:Attachments from 12.0)
        (2, 0x07), // Email:AttName
        (2, 0x08), // Email:AttSize
        (2, 0x09), // Email:Att0id
        (2, 0x0A), // Email:AttMethod
        (2, 0x0C), // Email:Body (AirSyncBase:Body from 12.0)
        (2, 0x0D), // Email:BodySize
        (2, 0x0E), // Email:BodyTruncated
        (2, 0x10), // Email:DisplayName
        (2, 0x21), // Email:Location (AirSyncBase:Location from 16.0)
        (2, 0x34), // Email:GlobalObjId (Calendar:UID from 16.0)
        (2, 0x36), // Email:MIMEData
        (2, 0x37), // Email:MIMETruncated
        (2, 0x38), // Email:MIMESize
        (4, 0x0B), // Calendar:Body
        (4, 0x0C), // Calendar:BodyTruncated
        (4, 0x16), // Calendar:ExceptionStartTime
        (4, 0x17), // Calendar:Location
        (6, 0x09), // GetItemEstimate:Class
        (7, 0x05), // FolderHierarchy:Folders
        (7, 0x06), // FolderHierarchy:Folder
        (9, 0x05), // Tasks:Body
        (9, 0x06), // Tasks:BodySize
        (9, 0x07), // Tasks:BodyTruncated
    ];
    let mut found: Vec<(u8, u8)> = Vec::new();
    for &(cp, page_name) in SPEC_PAGES {
        let heading = format!("2.1.2.1.{} Code Page {cp}: {page_name}", cp + 1);
        for (token, _name, versions) in
            parse_spec_page_rows(spec_section(MS_ASWBXML_SPEC, &heading))
        {
            if !spec_versions_support_16_1(&versions) && TAG_TO_NAME.get(&[cp, token]).is_some() {
                found.push((cp, token));
            }
        }
    }
    found.sort_unstable();
    assert_eq!(
        found, EXPECTED_NON_16_1,
        "the set of non-16.1 tokens in the tables diverges from the pinned inventory"
    );
    // Everything else in the shipped tables is 16.1-capable.
    let mut all_rows = Vec::new();
    for &(cp, page_name) in SPEC_PAGES {
        let heading = format!("2.1.2.1.{} Code Page {cp}: {page_name}", cp + 1);
        for (token, _name, versions) in
            parse_spec_page_rows(spec_section(MS_ASWBXML_SPEC, &heading))
        {
            all_rows.push((cp, token, spec_versions_support_16_1(&versions)));
        }
    }
    let capable = all_rows
        .iter()
        .filter(|(cp, tok, cap)| *cap && TAG_TO_NAME.get(&[*cp, *tok]).is_some())
        .count();
    assert_eq!(capable, TAG_TO_NAME.len() - EXPECTED_NON_16_1.len());
}

#[test]
fn wbxml_conformance_byte_array_inventory_matches_specs() {
    // Every element the EAS specs type as a byte array ([MS-ASDTYPE]
    // §2.7.1 → WBXML OPAQUE on the wire), with the spec section that
    // declares it. Marker is a phrase that must appear inside that
    // section's body.
    let byte_arrays: &[(&str, &str, &str, u8, u8)] = &[
        (
            MS_ASAIRS_SPEC,
            "2.2.2.15 Content",
            "string data type byte array",
            17,
            0x1F,
        ),
        (
            MS_ASCMD_SPEC,
            "2.2.3.39.1 Data (Find)",
            "contains the binary data of the contact photo",
            16,
            0x12,
        ),
        (
            MS_ASCMD_SPEC,
            "2.2.3.39.3 Data (ResolveRecipients)",
            "contains the binary data of the contact photo",
            16,
            0x12,
        ),
        (
            MS_ASCMD_SPEC,
            "2.2.3.39.4 Data (Search)",
            "contains the binary data of the contact photo",
            16,
            0x12,
        ),
        (
            MS_ASCMD_SPEC,
            "2.2.3.109 Mime",
            "transferred as an opaque BLOB within the WBXML tags",
            21,
            0x10,
        ),
        (
            MS_ASCON_SPEC,
            "2.2.2.3.1 ConversationId (ItemOperations)",
            "byte array, as specified in [MS-ASDTYPE] section 2.7.1",
            20,
            0x18,
        ),
        (
            MS_ASCON_SPEC,
            "2.2.2.3.2 ConversationId (Search)",
            "byte array, as specified in [MS-ASDTYPE] section 2.7.1",
            15,
            0x20,
        ),
        (
            MS_ASCON_SPEC,
            "2.2.2.3.3 ConversationId (Sync)",
            "byte array, as specified in [MS-ASDTYPE] section 2.7.1",
            22,
            0x09,
        ),
        (
            MS_ASEMAIL_SPEC,
            "2.2.2.21 ConversationId",
            "byte array data type, as specified in [MS-ASDTYPE] section 2.7.1",
            22,
            0x09,
        ),
        (
            MS_ASCON_SPEC,
            "2.2.2.4 ConversationIndex",
            "byte array, as specified in [MS-ASDTYPE] section 2.7.1",
            22,
            0x0A,
        ),
        (
            MS_ASEMAIL_SPEC,
            "2.2.2.22 ConversationIndex",
            "byte array data type, as specified in [MS-ASDTYPE] section 2.7.1",
            22,
            0x0A,
        ),
    ];
    let mut spec_set: Vec<(u8, u8)> = Vec::new();
    for (spec, heading, marker, cp, token) in byte_arrays {
        let body = spec_section(spec, heading);
        assert!(
            body.contains(marker),
            "[MS-ASWBXML] conformance: {heading} no longer declares its byte array as '{marker}'"
        );
        assert!(
            is_byte_array_element(*cp, *token),
            "{heading} types ({cp}, 0x{token:02X}) as byte array but the codec does not OPAQUE-encode it"
        );
        if !spec_set.contains(&(*cp, *token)) {
            spec_set.push((*cp, *token));
        }
    }
    spec_set.sort_unstable();
    // Email:GlobalObjId is a deliberate extra (raw-binary ABNF carried in
    // an opaque BLOB; see is_byte_array_element).
    let mut expected = spec_set;
    if !expected.contains(&(2, 0x34)) {
        expected.push((2, 0x34));
    }
    expected.sort_unstable();
    let mut actual: Vec<(u8, u8)> = TAG_TO_NAME
        .entries()
        .filter(|(pair, _)| is_byte_array_element(pair[0], pair[1]))
        .map(|(pair, _)| (pair[0], pair[1]))
        .collect();
    actual.sort_unstable();
    assert_eq!(
        actual, expected,
        "byte-array inventory diverged from the spec-declared elements"
    );
}

/// [MS-ASWBXML] §3's worked example: the encoder must reproduce
/// Microsoft's own 106 bytes byte-for-byte from the documented XML (which
/// uses namespace URIs without trailing colons), and a decode → re-encode
/// cycle must be stable.
#[test]
fn ms_aswbxml_section3_example_roundtrips_byte_exact() {
    const SPEC_WBXML: [u8; 106] = [
        0x03, 0x01, 0x6A, 0x00, 0x45, 0x5C, 0x4F, 0x50, 0x03, 0x43, 0x6F, 0x6E, 0x74, 0x61, 0x63,
        0x74, 0x73, 0x00, 0x01, 0x4B, 0x03, 0x32, 0x00, 0x01, 0x52, 0x03, 0x32, 0x00, 0x01, 0x4E,
        0x03, 0x31, 0x00, 0x01, 0x56, 0x47, 0x4D, 0x03, 0x32, 0x3A, 0x31, 0x00, 0x01, 0x5D, 0x00,
        0x11, 0x4A, 0x46, 0x03, 0x31, 0x00, 0x01, 0x4C, 0x03, 0x30, 0x00, 0x01, 0x4D, 0x03, 0x31,
        0x00, 0x01, 0x01, 0x00, 0x01, 0x5E, 0x03, 0x46, 0x75, 0x6E, 0x6B, 0x2C, 0x20, 0x44, 0x6F,
        0x6E, 0x00, 0x01, 0x5F, 0x03, 0x44, 0x6F, 0x6E, 0x00, 0x01, 0x69, 0x03, 0x46, 0x75, 0x6E,
        0x6B, 0x00, 0x01, 0x00, 0x11, 0x56, 0x03, 0x31, 0x00, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01,
    ];
    const SPEC_XML: &str = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        "\n",
        r#"<Sync xmlns="AirSync" xmlns:airsyncbase="AirSyncBase" xmlns:contacts="Contacts">"#,
        "\n",
        " <Collections>\n",
        "  <Collection>\n",
        "   <Class>Contacts</Class>\n",
        "   <SyncKey>2</SyncKey>\n",
        "   <CollectionId>2</CollectionId>\n",
        "   <Status>1</Status>\n",
        "   <Commands>\n",
        "    <Add>\n",
        "     <ServerId>2:1</ServerId>\n",
        "     <ApplicationData>\n",
        "      <airsyncbase:Body>\n",
        "       <airsyncbase:Type>1</airsyncbase:Type>\n",
        "       <airsyncbase:EstimatedDataSize>0</airsyncbase:EstimatedDataSize>\n",
        "       <airsyncbase:Truncated>1</airsyncbase:Truncated>\n",
        "      </airsyncbase:Body>\n",
        "      <contacts:FileAs>Funk, Don</contacts:FileAs>\n",
        "      <contacts:FirstName>Don</contacts:FirstName>\n",
        "      <contacts:LastName>Funk</contacts:LastName>\n",
        "      <airsyncbase:NativeBodyType>1</airsyncbase:NativeBodyType>\n",
        "     </ApplicationData>\n",
        "    </Add>\n",
        "   </Commands>\n",
        "  </Collection>\n",
        " </Collections>\n",
        "</Sync>\n",
    );

    let encoded = Wbxml::new()
        .encode(SPEC_XML)
        .expect("the spec's own XML must encode");
    assert_eq!(
        encoded, SPEC_WBXML,
        "encoder must reproduce [MS-ASWBXML] §3 byte-for-byte"
    );

    let decoded = Wbxml::new()
        .decode(&SPEC_WBXML)
        .expect("the spec's own WBXML must decode");
    assert!(
        decoded.contains("<Sync><Collections>"),
        "decoded: {decoded}"
    );
    assert!(decoded.contains("<ServerId>2:1</ServerId>"));
    assert!(decoded.contains("<AirSyncBase:Body>"));
    assert!(decoded.contains("<AirSyncBase:NativeBodyType>1</AirSyncBase:NativeBodyType>"));
    assert!(decoded.contains("<Contacts:FileAs>Funk, Don</Contacts:FileAs>"));
    assert!(decoded.contains("<Contacts:LastName>Funk</Contacts:LastName>"));

    let reencoded = Wbxml::new().encode(&decoded).expect("re-encode");
    assert_eq!(reencoded, SPEC_WBXML, "decode → encode must be stable");
}

#[test]
fn decode_rejects_forbidden_wbxml_tokens() {
    // [MS-ASWBXML] §2.1.3: no string tables, entities, processing
    // instructions, or attribute encoding. The corresponding global
    // tokens must be rejected, never guessed at.
    for token in [
        0x40u8, 0x41, 0x42, // EXT_I_0/EXT_I_1/EXT_I_2
        0x43, // PI
        0x44, // LITERAL_C
        0x80, 0x81, 0x82, // EXT_T_0/EXT_T_1/EXT_T_2
        0x84, // LITERAL_A
        0xC0, 0xC1, 0xC2, // EXT_0/EXT_1/EXT_2
        0xC4, // LITERAL_AC
    ] {
        let mut doc = vec![0x03, 0x01, 0x6A, 0x00, 0x45];
        doc.push(token);
        let err = Wbxml::new()
            .decode(&doc)
            .expect_err("forbidden token must be rejected");
        assert!(
            err.to_string().contains("[MS-ASWBXML]"),
            "token 0x{token:02x} error should cite the spec: {err}"
        );
    }
}

#[test]
fn decode_rejects_tag_tokens_with_attribute_bit() {
    // 0x85 = tag 0x05 with attribute bit; 0xC5 additionally has the
    // content bit. [MS-ASWBXML] defines no attribute code pages.
    for token in [0x85u8, 0xA5, 0xC5, 0xE5] {
        let doc = [0x03, 0x01, 0x6A, 0x00, token];
        let err = Wbxml::new()
            .decode(&doc)
            .expect_err("attribute-carrying tag must be rejected");
        assert!(
            err.to_string().contains("attributes"),
            "token 0x{token:02x}: {err}"
        );
    }
}

#[test]
fn decode_rejects_unknown_tags_and_unknown_code_pages() {
    // Code page 0 defines no token 0x3F.
    let unknown_tag = [0x03, 0x01, 0x6A, 0x00, 0x45, 0x7F];
    let err = Wbxml::new()
        .decode(&unknown_tag)
        .expect_err("unknown tag must be rejected");
    assert!(err.to_string().contains("unknown tag"), "{err}");

    // Code page 99 does not exist in the profile.
    let unknown_page = [0x03, 0x01, 0x6A, 0x00, 0x00, 99, 0x45];
    let err = Wbxml::new()
        .decode(&unknown_page)
        .expect_err("unknown code page must be rejected");
    assert!(err.to_string().contains("unknown tag"), "{err}");
}

#[test]
fn decode_rejects_structurally_invalid_documents() {
    // No root element at all.
    let no_root = [0x03, 0x01, 0x6A, 0x00];
    assert!(Wbxml::new().decode(&no_root).is_err());

    // END before any element opens.
    let end_only = [0x03, 0x01, 0x6A, 0x00, 0x01];
    let err = Wbxml::new()
        .decode(&end_only)
        .expect_err("END needs an open element");
    assert!(err.to_string().contains("no open element"), "{err}");

    // Truncated: root opened, never closed.
    let truncated = [0x03, 0x01, 0x6A, 0x00, 0x45, 0x03, b'a', 0x00];
    let err = Wbxml::new()
        .decode(&truncated)
        .expect_err("truncated document");
    assert!(err.to_string().contains("Truncated"), "{err}");

    // Data after the root closes.
    let two_roots = [0x03, 0x01, 0x6A, 0x00, 0x05, 0x05];
    let err = Wbxml::new()
        .decode(&two_roots)
        .expect_err("second root must be rejected");
    assert!(err.to_string().contains("after root"), "{err}");

    // A well-formed empty root still decodes.
    let empty_root = [0x03, 0x01, 0x6A, 0x00, 0x05];
    let decoded = Wbxml::new()
        .decode(&empty_root)
        .expect("empty root decodes");
    assert_eq!(
        decoded,
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Sync></Sync>"
    );
}

#[test]
fn byte_array_elements_encode_as_opaque_and_roundtrip() {
    // [MS-ASDTYPE] §2.7.1: byte-array elements travel as OPAQUE raw
    // bytes; base64 lives only in the in-memory XML form.
    let cases: &[(&str, &[u8])] = &[
        // GAL:Data ([MS-ASCMD] §2.2.3.39): SWITCH_PAGE to 16, token 0x52
        // (Data|content bit), then OPAQUE with the raw bytes of "QUJD"
        // (3 bytes: "ABC").
        (
            concat!(
                r#"<Search xmlns="Search" xmlns:GAL="GAL">"#,
                "<Response><Properties>",
                "<GAL:Data>QUJD</GAL:Data>",
                "</Properties></Response></Search>"
            ),
            &[0x00, 0x10, 0x52, 0xC3, 0x03, b'A', b'B', b'C'],
        ),
        // ComposeMail:Mime ([MS-ASCMD] §2.2.3.109), padded base64
        // "QUJDRA==" (4 bytes: "ABCD").
        (
            concat!(
                r#"<SendMail xmlns="ComposeMail">"#,
                "<Mime>QUJDRA==</Mime></SendMail>"
            ),
            &[0x45, 0x50, 0xC3, 0x04, b'A', b'B', b'C', b'D'],
        ),
        // AirSyncBase:Content ([MS-ASAIRS] §2.2.2.15)
        (
            concat!(
                r#"<ItemOperations xmlns="ItemOperations" xmlns:AirSyncBase="AirSyncBase">"#,
                "<Response><Fetch>",
                "<AirSyncBase:Attachments><AirSyncBase:Add>",
                "<AirSyncBase:Content>QUJD</AirSyncBase:Content>",
                "</AirSyncBase:Add></AirSyncBase:Attachments>",
                "</Fetch></Response></ItemOperations>"
            ),
            &[0x00, 0x11, 0x4E, 0x5C, 0x5F, 0xC3, 0x03, b'A', b'B', b'C'],
        ),
        // Email2:ConversationId/ConversationIndex ([MS-ASEMAIL] §2.2.2.21/22)
        (
            concat!(
                r#"<Sync xmlns="AirSync" xmlns:Email2="Email2">"#,
                "<Collections><Collection><ApplicationData>",
                "<Email2:ConversationId>QUJDRA==</Email2:ConversationId>",
                "<Email2:ConversationIndex>SGVsbG8=</Email2:ConversationIndex>",
                "</ApplicationData></Collection></Collections></Sync>"
            ),
            &[
                0x00, 0x16, 0x49, 0xC3, 0x04, b'A', b'B', b'C', b'D', 0x01, 0x4A, 0xC3, 0x05, b'H',
                b'e', b'l', b'l', b'o',
            ],
        ),
        // ItemOperations:ConversationId ([MS-ASCON] §2.2.2.3.1): a child
        // of Move in ItemOperations commands ([MS-ASCMD] §2.2.3.117.1).
        (
            concat!(
                r#"<ItemOperations xmlns="ItemOperations">"#,
                "<Response><Move><ConversationId>QUJD</ConversationId>",
                "</Move></Response></ItemOperations>"
            ),
            &[0x56, 0x58, 0xC3, 0x03, b'A', b'B', b'C'],
        ),
    ];
    for &(xml, opaque_span) in cases {
        let encoded = Wbxml::new().encode(xml).expect("encode");
        let pos = encoded
            .windows(opaque_span.len())
            .position(|w| w == opaque_span)
            .unwrap_or_else(|| {
                panic!("no OPAQUE span {opaque_span:?} in {encoded:02x?} for {xml}")
            });
        assert_eq!(&encoded[pos..pos + opaque_span.len()], opaque_span);
        // Decode materializes the base64 text again.
        let decoded = Wbxml::new().decode(&encoded).expect("decode");
        assert!(decoded.contains("QUJD"), "decoded: {decoded}");
        let reencoded = Wbxml::new().encode(&decoded).expect("re-encode");
        assert_eq!(reencoded, encoded, "round-trip must be stable for {xml}");
    }
}

#[test]
fn base64_bearing_string_elements_stay_inline_strings() {
    // Elements typed "string" ([MS-ASDTYPE] §2.7 → inline strings) even
    // though their content is base64 of binary data.
    let cases: &[&str] = &[
        // ItemOperations:Data ([MS-ASCMD] §2.2.3.39.2: "content of the
        // Data element is a base64 encoding of the binary document,
        // attachment, or body data")
        concat!(
            r#"<ItemOperations xmlns="ItemOperations">"#,
            "<Response><Fetch><Properties>",
            "<Data>QUJD</Data>",
            "</Properties></Fetch></Response></ItemOperations>"
        ),
        // Contacts:Picture ([MS-ASCNTC] §2.2.2.58: "string data type")
        concat!(
            r#"<Sync xmlns="AirSync" xmlns:Contacts="Contacts">"#,
            "<Collections><Collection><ApplicationData>",
            "<Contacts:Picture>QUJD</Contacts:Picture>",
            "</ApplicationData></Collection></Collections></Sync>"
        ),
    ];
    for &xml in cases {
        let encoded = Wbxml::new().encode(xml).expect("encode");
        assert!(
            !encoded.contains(&OPAQUE),
            "string-typed element must not OPAQUE-encode: {xml} -> {encoded:02x?}"
        );
        assert!(
            encoded
                .windows(5)
                .any(|w| w == [0x03, b'Q', b'U', b'J', b'D']),
            "inline string QUJD expected in {encoded:02x?}"
        );
        let decoded = Wbxml::new().decode(&encoded).expect("decode");
        assert!(decoded.contains("QUJD"), "decoded: {decoded}");
    }
}

#[test]
fn cdata_content_is_encoded_and_pi_doctype_are_rejected() {
    let with_cdata = concat!(
        r#"<Sync xmlns="AirSync">"#,
        "<Collections><Collection><SyncKey><![CDATA[7]]></SyncKey>",
        "</Collection></Collections></Sync>"
    );
    let encoded = Wbxml::new()
        .encode(with_cdata)
        .expect("CDATA content encodes");
    assert!(
        encoded.windows(3).any(|w| w == [0x03, b'7', 0x00]),
        "CDATA text must reach the wire: {encoded:02x?}"
    );
    assert!(
        Wbxml::new()
            .decode(&encoded)
            .expect("decode")
            .contains("<SyncKey>7</SyncKey>")
    );

    let with_pi = concat!(
        r#"<Sync xmlns="AirSync">"#,
        "<?debug data?>",
        "<Collections></Collections></Sync>"
    );
    assert!(Wbxml::new().encode(with_pi).is_err());

    let with_doctype = concat!(
        r#"<!DOCTYPE Sync>"#,
        r#"<Sync xmlns="AirSync">"#,
        "<Collections></Collections></Sync>"
    );
    assert!(Wbxml::new().encode(with_doctype).is_err());
}

/// [WBXML1.2] §5.3: the document body is exactly one element, so
/// character-data tokens (STR_I, STR_T, ENTITY, OPAQUE) before the
/// root opens are as malformed as data after it closes — they must be
/// rejected, not emitted as text outside the document element.
#[test]
fn decode_rejects_data_before_root_element() {
    // STR_I before the root.
    let str_i_first = [
        0x03, 0x01, 0x6A, 0x00, 0x03, b'j', b'u', b'n', b'k', 0x00, 0x05,
    ];
    let err = Wbxml::new()
        .decode(&str_i_first)
        .expect_err("data before the root must be rejected");
    assert!(err.to_string().contains("before root"), "{err}");

    // OPAQUE before the root.
    let opaque_first = [0x03, 0x01, 0x6A, 0x00, 0xC3, 0x01, 0xFF, 0x05];
    let err = Wbxml::new()
        .decode(&opaque_first)
        .expect_err("OPAQUE before the root must be rejected");
    assert!(err.to_string().contains("before root"), "{err}");

    // ENTITY before the root.
    let entity_first = [0x03, 0x01, 0x6A, 0x00, 0x02, 0x26, 0x05];
    let err = Wbxml::new()
        .decode(&entity_first)
        .expect_err("ENTITY before the root must be rejected");
    assert!(err.to_string().contains("before root"), "{err}");

    // A SWITCH_PAGE before the root stays legal: a document may root
    // on any code page (the ResolveRecipients fixtures do exactly
    // this with page 10).
    let switch_then_root = [0x03, 0x01, 0x6A, 0x00, 0x00, 0x0A, 0x46, 0x01];
    let decoded = Wbxml::new()
        .decode(&switch_then_root)
        .expect("leading SWITCH_PAGE must stay legal");
    assert!(decoded.contains("<Response"), "{decoded}");
}

/// The truncation error must name the OUTERMOST unclosed element —
/// `xml_stack.first()`, not `.last()` (the innermost) — or a truncated
/// `Sync > Collections > Collection` body would misleadingly report
/// "outermost <Collection>".
#[test]
fn decode_truncation_error_names_outermost_element() {
    // Sync (0x05|0x40=0x45) > Collections (0x06|0x40=0x46) > Collection
    // (0x05|0x40=0x45) on code page 0, never closed.
    let truncated = [0x03, 0x01, 0x6A, 0x00, 0x45, 0x46, 0x45];
    let err = Wbxml::new()
        .decode(&truncated)
        .expect_err("truncated document");
    let msg = err.to_string();
    assert!(msg.contains("3 unclosed elements"), "{msg}");
    assert!(msg.contains("outermost <Sync>"), "{msg}");
    assert!(!msg.contains("<Collection>"), "{msg}");

    // Single unclosed element: the root itself.
    let one = [0x03, 0x01, 0x6A, 0x00, 0x45];
    let err = Wbxml::new().decode(&one).expect_err("truncated root");
    assert!(err.to_string().contains("unclosed element <Sync>"), "{err}");
}

/// A prefix explicitly declared with an unsupported namespace URI is a
/// caller error: it must be rejected, never silently re-encoded under
/// the canonical-prefix or ambient-page fallback (`xmlns:AirSyncBase=
/// "Unknown"` with `<AirSyncBase:Body>` used to encode as AirSyncBase).
#[test]
fn encode_rejects_declared_unknown_namespace_bindings() {
    let unknown_prefix_binding = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="Unknown">"#,
        "<Collections><AirSyncBase:Body>3</AirSyncBase:Body></Collections></Sync>"
    );
    let err = Wbxml::new()
        .encode(unknown_prefix_binding)
        .expect_err("a declared-but-unknown prefix URI must be rejected");
    assert!(err.to_string().contains("prefix 'AirSyncBase'"), "{err}");

    // The default namespace has the same rule: an explicitly
    // declared, unrecognized URI is unrepresentable.
    let unknown_default = concat!(
        r#"<Sync xmlns="Unknown">"#,
        "<Collections></Collections></Sync>"
    );
    let err = Wbxml::new()
        .encode(unknown_default)
        .expect_err("a declared-but-unknown default namespace must be rejected");
    assert!(
        err.to_string().contains("default namespace URI 'Unknown'"),
        "{err}"
    );

    // An unused declaration to an unknown URI is harmless XML scoping
    // noise and must stay encodable.
    let unused_unknown = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:Unused="Unknown">"#,
        "<Collections></Collections></Sync>"
    );
    assert!(
        Wbxml::new().encode(unused_unknown).is_ok(),
        "an unused unknown-URI declaration must not error"
    );

    // The undeclared canonical-prefix fallback is unaffected.
    let canonical_fallback = concat!(
        r#"<Sync xmlns="AirSync:">"#,
        "<Collections><AirSyncBase:Body>3</AirSyncBase:Body></Collections></Sync>"
    );
    assert!(Wbxml::new().encode(canonical_fallback).is_ok());
}

/// Prefix declarations are scoped per element and resolved innermost-first,
/// which the binding list must preserve now that it is a plain slice
/// instead of a `HashMap`: an ancestor's declaration applies to
/// descendants, a re-declaration on a nearer element wins, a declaration to
/// an unknown URI on an ANCESTOR still errors when the prefix is used
/// below it, and more than two declarations on one element all resolve.
#[test]
fn encode_resolves_prefix_scope_across_nesting_and_shadowing() {
    let wbxml = Wbxml::new();

    let nested = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:Email="Email:">"#,
        "<Collections><Collection><Email:From>a@b.c</Email:From>",
        "</Collection></Collections></Sync>"
    );
    let decoded = wbxml
        .decode(&wbxml.encode(nested).expect("ancestor binding resolves"))
        .expect("decode");
    assert!(
        decoded.contains("<Email:From>a@b.c</Email:From>"),
        "{decoded}"
    );

    // The nearer declaration wins over the ancestor's.
    let shadowed = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:Email="AirSync:">"#,
        r#"<Collections xmlns:Email="Email:">"#,
        "<Collection><Email:From>x</Email:From></Collection></Collections></Sync>"
    );
    let decoded = wbxml
        .decode(&wbxml.encode(shadowed).expect("inner binding wins"))
        .expect("decode");
    assert!(decoded.contains("<Email:From>x</Email:From>"), "{decoded}");

    // An ancestor's unknown-URI declaration still fails when used below it.
    let unknown_on_ancestor = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:Email="Unknown">"#,
        "<Collections><Collection><Email:From>x</Email:From>",
        "</Collection></Collections></Sync>"
    );
    let err = wbxml
        .encode(unknown_on_ancestor)
        .expect_err("a declared-but-unknown ancestor prefix must be rejected");
    assert!(err.to_string().contains("prefix 'Email'"), "{err}");

    // Three declarations on one element, two of them used.
    let many = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:Email="Email:" "#,
        r#"xmlns:AirSyncBase="AirSyncBase:" xmlns:FolderHierarchy="FolderHierarchy:">"#,
        "<Collections><Collection><Email:From>y</Email:From>",
        "<AirSyncBase:ContentType>text/plain</AirSyncBase:ContentType>",
        "</Collection></Collections></Sync>"
    );
    let decoded = wbxml
        .decode(
            &wbxml
                .encode(many)
                .expect("multi-declaration element encodes"),
        )
        .expect("decode");
    assert!(decoded.contains("<Email:From>y</Email:From>"), "{decoded}");
    assert!(
        decoded.contains("<AirSyncBase:ContentType>text/plain</AirSyncBase:ContentType>"),
        "{decoded}"
    );
}

/// [MS-ASWBXML] §2.1.3 defines no attribute encoding, so any attribute
/// other than a namespace declaration is a hard error on encode, not
/// silent data loss (`<Sync version="1">` used to drop the attribute).
#[test]
fn encode_rejects_non_namespace_attributes() {
    let versioned = concat!(
        r#"<Sync xmlns="AirSync:" version="1">"#,
        "<Collections></Collections></Sync>"
    );
    let err = Wbxml::new()
        .encode(versioned)
        .expect_err("non-xmlns attributes cannot be represented");
    assert!(err.to_string().contains("version"), "{err}");

    let on_empty = r#"<Sync xmlns="AirSync:" version="1"/>"#;
    let err = Wbxml::new()
        .encode(on_empty)
        .expect_err("attributes on empty elements are rejected too");
    assert!(err.to_string().contains("version"), "{err}");

    // XML well-formedness: duplicate attribute names in one tag.
    let duplicated = concat!(
        r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:" "#,
        r#"xmlns:AirSyncBase="AirSyncBase:">"#,
        "<Collections></Collections></Sync>"
    );
    let err = Wbxml::new()
        .encode(duplicated)
        .expect_err("duplicate attribute names must be rejected");
    assert!(err.to_string().contains("duplicate"), "{err}");

    // Malformed attribute syntax is an error, never silently skipped.
    let malformed = concat!(
        r#"<Sync xmlns="AirSync:" broken="unclosed>"#,
        "<Collections></Collections></Sync>"
    );
    assert!(
        Wbxml::new().encode(malformed).is_err(),
        "malformed attribute syntax must be rejected"
    );
}

/// Character content must be aggregated per element before encoding:
/// a byte-array element's base64 can arrive split across Text, CData,
/// and entity-reference events ([MS-ASDTYPE] §2.7.1), and per-event
/// encoding would emit one OPAQUE (or STR_I) per segment — corrupting
/// the wire — instead of one token carrying the whole value.
#[test]
fn split_element_content_encodes_as_single_wbxml_token() {
    // AirSyncBase:Content is byte-array typed: base64 "QUJD" (=> "ABC")
    // split across a CDATA section and a text node must become exactly
    // one OPAQUE with the three raw bytes, not two partial blobs.
    let split_byte_array = concat!(
        r#"<ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">"#,
        "<Response><Fetch><AirSyncBase:Body>",
        "<AirSyncBase:Type>1</AirSyncBase:Type>",
        "<AirSyncBase:Content><![CDATA[QUJ]]>D</AirSyncBase:Content>",
        "</AirSyncBase:Body></Fetch></Response></ItemOperations>"
    );
    let encoded = Wbxml::new()
        .encode(split_byte_array)
        .expect("split byte-array content must encode");
    // One OPAQUE, length 3, bytes 'A','B','C' — and no second OPAQUE.
    // Tokens per the [MS-ASWBXML] tables: page 20 ItemOperations 0x05,
    // Response 0x0E, Fetch 0x06; page 17 AirSyncBase Body 0x0A,
    // Type 0x06, Content 0x1F (the byte-array entry).
    assert_eq!(
        encoded,
        vec![
            0x03,
            0x01,
            0x6A,
            0x00, // header
            0x00,
            0x14,
            0x45,        // SWITCH_PAGE 20, ItemOperations|content
            0x0E | 0x40, // Response|content
            0x06 | 0x40, // Fetch|content
            0x00,
            0x11,
            0x0A | 0x40, // SWITCH_PAGE 17, AirSyncBase Body|content
            0x06 | 0x40, // AirSyncBase Type|content
            0x03,
            b'1',
            0x00,
            0x01,        // STR_I "1", END Type
            0x1F | 0x40, // AirSyncBase Content|content
            0xC3,
            0x03,
            b'A',
            b'B',
            b'C', // OPAQUE len 3, raw bytes
            0x01,
            0x01,
            0x01,
            0x01,
            0x01, // END x5: Content, Body, Fetch, Response, ItemOperations
        ],
        "split content must be one OPAQUE: {encoded:02x?}"
    );

    // Round-trip stability of the aggregated span.
    let decoded = Wbxml::new()
        .decode(&encoded)
        .expect("decode the encoded form");
    assert!(decoded.contains("QUJD"), "{decoded}");
    assert_eq!(
        Wbxml::new().encode(&decoded).expect("re-encode"),
        encoded,
        "decode output must re-encode byte-identically"
    );

    // xsd:base64Binary tolerates whitespace, so a pretty-printed or
    // line-wrapped value must not break the raw-byte decode.
    let pretty_printed = concat!(
        r#"<ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">"#,
        "<Response><Fetch><AirSyncBase:Body>",
        "<AirSyncBase:Type>1</AirSyncBase:Type>",
        "<AirSyncBase:Content> QUJD\nRA== </AirSyncBase:Content>",
        "</AirSyncBase:Body></Fetch></Response></ItemOperations>"
    );
    let encoded = Wbxml::new()
        .encode(pretty_printed)
        .expect("whitespace inside base64 must be tolerated");
    assert!(
        encoded.ends_with(&[
            0xC3, 0x04, b'A', b'B', b'C', b'D', 0x01, 0x01, 0x01, 0x01, 0x01
        ]),
        "expected one OPAQUE with raw bytes ABCD: {encoded:02x?}"
    );

    // A string element split by an entity reference encodes as ONE
    // STR_I carrying the whole value: quick-xml emits Text("A "),
    // GeneralRef("amp"), Text(" B") for the source, and the
    // aggregation joins them into a single token.
    let split_string = concat!(
        r#"<Sync xmlns="AirSync:">"#,
        "<Collections><Collection><SyncKey>A &amp; B</SyncKey></Collection></Collections></Sync>"
    );
    let encoded = Wbxml::new()
        .encode(split_string)
        .expect("entity-ref-split string content must encode");
    // The reader trims each text segment (trim_text(true) is what lets
    // pretty-printed templates encode without spurious STR_I tokens),
    // so the aggregated value is "A&B" — in exactly ONE STR_I, which is
    // the invariant under test.
    assert!(
        encoded
            .windows(5)
            .any(|w| w == [0x03, b'A', b'&', b'B', 0x00]),
        "one STR_I must carry the aggregated text: {encoded:02x?}"
    );
    assert!(
        encoded[4..].iter().filter(|&&b| b == 0x03).count() == 1,
        "must be a single STR_I token for the whole value: {encoded:02x?}"
    );
}

/// The encode-side mirror of the decode rule: character data outside
/// the document element is malformed, not a sibling token to emit.
#[test]
fn encode_rejects_character_data_outside_document_element() {
    let before_root = "junk<Sync xmlns=\"AirSync:\"></Sync>";
    let err = Wbxml::new()
        .encode(before_root)
        .expect_err("text before the root must be rejected");
    assert!(
        err.to_string().contains("outside the document element"),
        "{err}"
    );

    let after_root = "<Sync xmlns=\"AirSync:\"></Sync>trailing";
    let err = Wbxml::new()
        .encode(after_root)
        .expect_err("text after the root must be rejected");
    assert!(
        err.to_string().contains("outside the document element"),
        "{err}"
    );

    // XML comments and declarations are metadata events, not text;
    // dropping them stays the correct (and previous) behavior.
    let comment_after_root = "<Sync xmlns=\"AirSync:\"><Status>1</Status></Sync><!-- note -->";
    assert!(
        Wbxml::new().encode(comment_after_root).is_ok(),
        "comments outside the root are metadata and must stay encodable"
    );
}

/// [MS-ASAIRS] §2.2.2.7: a Sync `Responses` echo of an added attachment is
/// `ApplicationData/Attachments/Attachment{ClientId, FileReference}`. All four
/// tags must resolve to their AirSyncBase (page 17) tokens so the response
/// encodes; a missing token would 500 every calendar-attachment add.
#[test]
fn sync_responses_attachment_echo_roundtrips_wbxml() {
    let xml = concat!(
        r#"<?xml version="1.0" encoding="utf-8"?>"#,
        r#"<Sync xmlns="AirSync:" xmlns:AirSyncBase="AirSyncBase:">"#,
        "<Collections><Collection><Class>Calendar</Class><SyncKey>k</SyncKey>",
        "<CollectionId>calendar</CollectionId><Status>1</Status><Responses>",
        "<Add><ClientId>item-1</ClientId><ServerId>srv-1</ServerId>",
        "<ApplicationData><AirSyncBase:Attachments><AirSyncBase:Attachment>",
        "<AirSyncBase:ClientId>att-1</AirSyncBase:ClientId>",
        "<AirSyncBase:FileReference>att-ref-1</AirSyncBase:FileReference>",
        "</AirSyncBase:Attachment></AirSyncBase:Attachments></ApplicationData>",
        "<Status>1</Status></Add></Responses><Commands></Commands>",
        "</Collection></Collections></Sync>"
    );
    let wb = Wbxml::new().encode(xml).expect("encode must succeed");
    let decoded = Wbxml::new().decode(&wb).expect("decode");
    assert!(
        decoded.contains(
            "<AirSyncBase:Attachments><AirSyncBase:Attachment><AirSyncBase:ClientId>att-1</AirSyncBase:ClientId><AirSyncBase:FileReference>att-ref-1</AirSyncBase:FileReference></AirSyncBase:Attachment></AirSyncBase:Attachments>"
        ),
        "decoded echo missing: {decoded}"
    );
    // The echo is a RESPONSE, not a Commands item: re-encoding the decoded
    // document must be byte-identical.
    let reencoded = Wbxml::new().encode(&decoded).expect("re-encode");
    assert_eq!(wb, reencoded, "echo must round-trip byte-exactly");
}

/// [WBXML1.2] §8.1.2.1: an mb_u_int32 is at most 5 bytes (32 payload bits).
/// The boundary value is accepted; a 35-bit value and a 6-byte encoding are
/// rejected instead of silently wrapping.
#[test]
fn mb_u_int_accepts_u32_max_and_rejects_overflow() {
    let mut pos = 0;
    let max = Wbxml::read_mb_uint(&[0x8F, 0xFF, 0xFF, 0xFF, 0x7F], &mut pos)
        .expect("u32::MAX is representable");
    assert_eq!(max, u32::MAX);
    assert_eq!(pos, 5);

    let mut pos = 0;
    let err = Wbxml::read_mb_uint(&[0xFF, 0xFF, 0xFF, 0xFF, 0x7F], &mut pos)
        .expect_err("35 payload bits overflow u32");
    assert!(err.to_string().contains("overflow"), "{err}");

    let mut pos = 0;
    let err = Wbxml::read_mb_uint(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80], &mut pos)
        .expect_err("a sixth continuation byte is too long");
    assert!(err.to_string().contains("too large"), "{err}");

    let mut pos = 0;
    let err = Wbxml::read_mb_uint(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x00], &mut pos)
        .expect_err("a sixth terminating byte is also too long");
    assert!(err.to_string().contains("too large"), "{err}");
}

/// The OPAQUE length is attacker-chosen; a u32::MAX length must fail closed
/// (payload bounds), not wrap `pos + len` into an in-bounds slice.
#[test]
fn decode_rejects_opaque_length_beyond_payload() {
    let mut doc = vec![0x03, 0x01, 0x6A, 0x00, 0x45, OPAQUE];
    doc.extend_from_slice(&[0x8F, 0xFF, 0xFF, 0xFF, 0x7F]);
    let err = Wbxml::new()
        .decode(&doc)
        .expect_err("oversized OPAQUE must be rejected");
    assert!(err.to_string().contains("OPAQUE"), "{err}");
}

proptest::proptest! {
    #[test]
    fn decode_never_panics_on_arbitrary_bytes(
        bytes in proptest::collection::vec(0u8..=255, 0..512)
    ) {
        let _ = Wbxml::new().decode(&bytes);
    }

    /// Whatever the value and whatever the ceiling, a VALID body is accepted
    /// exactly when its expansion fits: `max_output_bytes` is a hard bound and
    /// not merely a post-hoc check. Two-sided on purpose — a body refused for
    /// any other reason (or accepted past the limit) fails the property.
    ///
    /// Mutation caught: dropping the check in `XmlOutput::push_str`, which
    /// makes the `Ok` arm return a document larger than the limit.
    #[test]
    fn decode_output_never_exceeds_the_limit(
        value in "[a-zA-Z0-9 .&<>]{0,200}",
        max_output_bytes in 0usize..300,
    ) {
        // <SendMail> carrying one inline string: header, STR_I, value, END.
        let mut body = vec![0x03, 0x01, 0x6A, 0x00, 0x45, 0x03];
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(&[0x00, 0x01]);

        let wbxml = Wbxml::new();
        let full = wbxml.decode(&body).expect("the fixture is a valid body");
        let limits = WbxmlLimits {
            max_output_bytes,
            ..WbxmlLimits::DEFAULT
        };
        match wbxml.decode_with(&limits, &body) {
            Ok(xml) => {
                proptest::prop_assert!(xml.len() <= max_output_bytes);
                proptest::prop_assert_eq!(xml.len(), full.len());
            }
            Err(_) => proptest::prop_assert!(full.len() > max_output_bytes),
        }
    }
}

/// [WBXML1.2] §8.1.2.1: every octet but the last carries the continuation
/// bit. Pin the 127/128 and 0x3FFF/0x4000 byte-count boundaries, where an
/// inverted continuation bit silently corrupts every length-prefixed token.
#[test]
fn write_mb_uint_marks_continuation_bits() {
    for (value, expected) in [
        (0u64, &[0x00u8][..]),
        (127, &[0x7F][..]),
        (128, &[0x81, 0x00][..]),
        (0x3FFF, &[0xFF, 0x7F][..]),
        (0x4000, &[0x81, 0x80, 0x00][..]),
        (u64::from(u32::MAX), &[0x8F, 0xFF, 0xFF, 0xFF, 0x7F][..]),
    ] {
        let mut buf = Vec::new();
        super::write_mb_uint(&mut buf, value);
        assert_eq!(buf, expected, "value={value:#x}");
    }
}

/// A WBXML document whose root and every descendant is `Sync` (code page 0,
/// token 0x05), nested `depth` levels deep.
fn nested_sync(depth: usize) -> Vec<u8> {
    let mut doc = vec![0x03, 0x01, 0x6A, 0x00];
    doc.extend(std::iter::repeat_n(0x45u8, depth));
    doc.extend(std::iter::repeat_n(0x01u8, depth));
    doc
}

/// One element with an inline string value, for the per-value ceilings.
fn string_document(value: &[u8]) -> Vec<u8> {
    let mut doc = vec![0x03, 0x01, 0x6A, 0x00, 0x45, STR_I];
    doc.extend_from_slice(value);
    doc.push(0x00);
    doc.push(0x01);
    doc
}

/// `WbxmlLimits::DEFAULT` must accept every body the EAS ingress can deliver
/// and the ceiling must still bite on a document that only expands.
#[test]
fn decode_limits_bound_depth_elements_and_expansion() {
    let depth_limited = WbxmlLimits {
        max_depth: 4,
        ..WbxmlLimits::DEFAULT
    };
    let decoded = Wbxml::new()
        .decode_with(&depth_limited, &nested_sync(4))
        .expect("depth 4 is within a 4-level limit");
    assert_eq!(decoded.matches("<Sync>").count(), 4);
    let err = Wbxml::new()
        .decode_with(&depth_limited, &nested_sync(5))
        .expect_err("depth 5 must exceed a 4-level limit");
    assert!(err.to_string().contains("4-level depth limit"), "{err}");

    // An EMPTY tag is a level too: the cap is on nesting, not on content.
    let mut empty_leaf = vec![0x03, 0x01, 0x6A, 0x00];
    empty_leaf.extend(std::iter::repeat_n(0x45u8, 3));
    empty_leaf.push(0x05);
    empty_leaf.extend(std::iter::repeat_n(0x01u8, 3));
    assert!(
        Wbxml::new()
            .decode_with(&depth_limited, &empty_leaf)
            .is_ok(),
        "an empty element at depth 4 is within a 4-level limit"
    );
    let mut empty_past = vec![0x03, 0x01, 0x6A, 0x00];
    empty_past.extend(std::iter::repeat_n(0x45u8, 4));
    empty_past.push(0x05);
    empty_past.extend(std::iter::repeat_n(0x01u8, 4));
    let err = Wbxml::new()
        .decode_with(&depth_limited, &empty_past)
        .expect_err("an empty element at depth 5 must exceed a 4-level limit");
    assert!(err.to_string().contains("4-level depth limit"), "{err}");
    let no_depth = WbxmlLimits {
        max_depth: 0,
        ..WbxmlLimits::DEFAULT
    };
    let empty_root = vec![0x03, 0x01, 0x6A, 0x00, 0x05];
    assert!(
        Wbxml::new().decode_with(&no_depth, &empty_root).is_err(),
        "a 0-level limit admits no element at all, empty or not"
    );

    // The nesting ceiling of the default limits also fires on the deepest
    // body the ingress accepts.
    let err = Wbxml::new()
        .decode(&nested_sync(
            WbxmlLimits::DEFAULT.max_depth.saturating_add(1),
        ))
        .expect_err("one level past the default depth limit");
    assert!(err.to_string().contains("depth limit"), "{err}");

    let element_limited = WbxmlLimits {
        max_elements: 3,
        ..WbxmlLimits::DEFAULT
    };
    // One root element plus two empty children.
    let three = vec![0x03, 0x01, 0x6A, 0x00, 0x45, 0x05, 0x05, 0x01];
    assert!(Wbxml::new().decode_with(&element_limited, &three).is_ok());
    let mut four = three.clone();
    four.insert(6, 0x05);
    let err = Wbxml::new()
        .decode_with(&element_limited, &four)
        .expect_err("a fourth element must exceed a 3-element limit");
    assert!(err.to_string().contains("3-element limit"), "{err}");

    // The output ceiling is checked against the expanded XML, not the input:
    // 10 nested tags are 24 input bytes and 170 output bytes.
    let doc = nested_sync(10);
    let full = Wbxml::new().decode(&doc).expect("decode");
    let exact = WbxmlLimits {
        max_output_bytes: full.len(),
        ..WbxmlLimits::DEFAULT
    };
    let at_limit = Wbxml::new()
        .decode_with(&exact, &doc)
        .expect("a document exactly at the output limit decodes");
    assert_eq!(at_limit.len(), full.len());
    let over = WbxmlLimits {
        max_output_bytes: full.len().saturating_sub(1),
        ..WbxmlLimits::DEFAULT
    };
    let err = Wbxml::new()
        .decode_with(&over, &doc)
        .expect_err("one byte past the output limit must fail");
    assert!(err.to_string().contains("output limit"), "{err}");
}

/// The per-token ceilings: one inline string, the header string table, and one
/// OPAQUE value are each rejected exactly one byte past their limit.
#[test]
fn decode_limits_bound_strings_string_table_and_opaque_values() {
    let string_limited = WbxmlLimits {
        max_string_len: 4,
        ..WbxmlLimits::DEFAULT
    };
    assert!(
        Wbxml::new()
            .decode_with(&string_limited, &string_document(b"abcd"))
            .is_ok()
    );
    let err = Wbxml::new()
        .decode_with(&string_limited, &string_document(b"abcde"))
        .expect_err("a 5-byte value must exceed a 4-byte limit");
    assert!(err.to_string().contains("4-byte limit"), "{err}");

    // STR_T reads the same ceiling from the header string table.
    let mut table = vec![0x03, 0x01, 0x6A, 0x05];
    table.extend_from_slice(b"abcde");
    table.extend_from_slice(&[0x45, 0x83, 0x00, 0x01]);
    let err = Wbxml::new()
        .decode_with(&string_limited, &table)
        .expect_err("a 5-byte table entry must exceed a 4-byte limit");
    assert!(err.to_string().contains("4-byte limit"), "{err}");

    let table_limited = WbxmlLimits {
        max_string_table_len: 4,
        ..WbxmlLimits::DEFAULT
    };
    let mut short_table = vec![0x03, 0x01, 0x6A, 0x04];
    short_table.extend_from_slice(b"abcd");
    short_table.push(0x05);
    assert!(
        Wbxml::new()
            .decode_with(&table_limited, &short_table)
            .is_ok()
    );
    let err = Wbxml::new()
        .decode_with(&table_limited, &table)
        .expect_err("a 5-byte string table must exceed a 4-byte limit");
    assert!(err.to_string().contains("string table"), "{err}");

    let opaque_limited = WbxmlLimits {
        max_opaque_len: 4,
        ..WbxmlLimits::DEFAULT
    };
    let opaque_document = |len: u8| {
        let mut doc = vec![0x03, 0x01, 0x6A, 0x00, 0x45, OPAQUE, len];
        doc.extend(std::iter::repeat_n(b'A', usize::from(len)));
        doc.push(0x01);
        doc
    };
    assert!(
        Wbxml::new()
            .decode_with(&opaque_limited, &opaque_document(4))
            .is_ok()
    );
    let err = Wbxml::new()
        .decode_with(&opaque_limited, &opaque_document(5))
        .expect_err("a 5-byte OPAQUE must exceed a 4-byte limit");
    assert!(err.to_string().contains("4-byte limit"), "{err}");
}

/// The ceilings are wired into the public entry point: a document at the EAS
/// ingress cap that would expand to tens of MiB is refused, not expanded.
#[test]
fn decode_default_limits_stop_a_hostile_expanding_body() {
    // A root with 100_001 empty children: 100_002 elements, 100 KB of input.
    let mut many = vec![0x03, 0x01, 0x6A, 0x00, 0x45];
    many.extend(std::iter::repeat_n(
        0x05u8,
        WbxmlLimits::DEFAULT.max_elements.saturating_add(1),
    ));
    many.push(0x01);
    let err = Wbxml::new()
        .decode(&many)
        .expect_err("the default element limit must refuse this body");
    assert!(err.to_string().contains("element limit"), "{err}");
}

/// …and it still accepts a maximal well-formed request: a `SendMail` carrying
/// a 900 KiB MIME blob, the largest body the 1 MiB ingress cap can carry.
#[test]
fn decode_default_limits_accept_a_maximal_send_mail_request() {
    let raw = vec![b'M'; 900 * 1024];
    let base64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    let xml = format!(
        r#"<SendMail xmlns="ComposeMail:"><ClientId>c1</ClientId><Mime>{base64}</Mime></SendMail>"#
    );
    let wb = Wbxml::new().encode(&xml).expect("encode");
    assert!(
        wb.len() < 1_048_576,
        "fixture must fit the EAS ingress cap, got {} bytes",
        wb.len()
    );
    let decoded = Wbxml::new()
        .decode(&wb)
        .expect("the default limits must accept a maximal request");
    assert!(
        decoded.contains(&base64),
        "the MIME blob must survive the round trip"
    );
}

/// A NUL inside a text value cannot be represented — `STR_I` is NUL
/// terminated — so it is stripped rather than written verbatim, which would
/// silently truncate the value on the wire. Both the inline and the shared
/// (≥ `SHARED_MIN_LEN`) paths strip.
#[test]
fn encode_strips_nul_from_inline_strings() {
    let xml = r#"<Sync xmlns="AirSync:"><SyncKey>a&#0;b</SyncKey></Sync>"#;
    let wb = Wbxml::new().encode(xml).expect("encode");
    assert!(
        wb.windows(4).any(|w| w == [STR_I, b'a', b'b', 0x00]),
        "the stripped value must be one STR_I terminated by a single NUL: {wb:02x?}"
    );
    let decoded = Wbxml::new().decode(&wb).expect("decode");
    assert!(decoded.contains("<SyncKey>ab</SyncKey>"), "{decoded}");

    let large = format!(
        "{}&#0;{}",
        "x".repeat(SHARED_MIN_LEN),
        "y".repeat(SHARED_MIN_LEN)
    );
    let xml = format!(r#"<Sync xmlns="AirSync:"><SyncKey>{large}</SyncKey></Sync>"#);
    let wbxml = Wbxml::new();
    let segments = wbxml.encode_segments(&xml).expect("encode");
    assert!(segments.has_shared());
    let bytes = segments.into_vec();
    let decoded = wbxml.decode(&bytes).expect("decode");
    let expected = format!(
        "<SyncKey>{}{}</SyncKey>",
        "x".repeat(SHARED_MIN_LEN),
        "y".repeat(SHARED_MIN_LEN)
    );
    assert!(decoded.contains(&expected), "value was altered");
}

/// `NulPolicy::Reject` refuses the document instead of changing the value.
#[test]
fn encode_reject_policy_refuses_a_nul() {
    let xml = r#"<Sync xmlns="AirSync:"><SyncKey>a&#0;b</SyncKey></Sync>"#;
    let err = Wbxml::new()
        .encode_with(NulPolicy::Reject, xml)
        .expect_err("a NUL must be refused under Reject");
    assert!(err.to_string().contains("NUL"), "{err}");
}

/// OPAQUE values are length-prefixed, so their NUL bytes are payload and must
/// never be touched — even under `NulPolicy::Reject`.
#[test]
fn byte_array_values_keep_their_nuls() {
    let raw = [0x00u8, 0x01, 0x02, 0x00, 0x03];
    let base64 = base64::engine::general_purpose::STANDARD.encode(raw);
    let xml = format!(r#"<SendMail xmlns="ComposeMail:"><Mime>{base64}</Mime></SendMail>"#);
    let wbxml = Wbxml::new();
    let wb = wbxml
        .encode_with(NulPolicy::Reject, &xml)
        .expect("an OPAQUE value may carry NULs");
    assert!(wb.windows(raw.len()).any(|w| w == raw), "raw bytes lost");
    let decoded = wbxml.decode(&wb).expect("decode");
    assert!(decoded.contains(&base64), "{decoded}");
}

/// Values at or above `SHARED_MIN_LEN` are returned as `Bytes` segments, so a
/// large body is never copied into the encoder's inline buffer; every
/// consumer (`parts`, `iter`, `into_parts`, `into_vec`, `into_bytes`) yields
/// the same document `encode` builds.
#[test]
fn large_values_encode_as_shared_segments() {
    let value = "A".repeat(SHARED_MIN_LEN.saturating_mul(2));
    let xml = format!(r#"<Sync xmlns="AirSync:"><SyncKey>{value}</SyncKey></Sync>"#);
    let wbxml = Wbxml::new();
    let expected = wbxml.encode(&xml).expect("encode");

    let segments = wbxml.encode_segments(&xml).expect("encode");
    assert!(segments.has_shared(), "a 8 KiB value must not be copied in");
    assert_eq!(
        segments.parts().len(),
        3,
        "inline, shared, inline: {:?}",
        segments.parts()
    );
    assert!(matches!(
        segments.parts().get(1),
        Some(Part::Shared(bytes)) if bytes == value.as_bytes()
    ));
    let inline_bytes: usize = segments
        .parts()
        .iter()
        .filter_map(|part| match part {
            Part::Inline(range) => Some(range.len()),
            Part::Shared(_) => None,
        })
        .sum();
    assert!(
        inline_bytes < value.len(),
        "the inline buffer must not carry the 8 KiB value: {inline_bytes} bytes"
    );
    assert_eq!(segments.len(), expected.len());
    assert_eq!(
        segments.iter().map(<[u8]>::len).sum::<usize>(),
        expected.len()
    );
    assert_eq!(
        segments
            .clone()
            .into_parts()
            .map(|p| p.len())
            .sum::<usize>(),
        expected.len()
    );
    assert_eq!(segments.clone().into_vec(), expected);
    assert_eq!(segments.into_bytes().as_ref(), expected.as_slice());

    let decoded = wbxml.decode(&expected).expect("decode");
    assert!(decoded.contains(&value), "value lost across segments");
}

/// The boundary is inclusive at `SHARED_MIN_LEN` and the document below it
/// stays one inline segment.
#[test]
fn segment_split_starts_exactly_at_the_shared_minimum() {
    let wbxml = Wbxml::new();
    let at = "A".repeat(SHARED_MIN_LEN);
    let under = "A".repeat(SHARED_MIN_LEN.saturating_sub(1));
    let document =
        |value: &str| format!(r#"<Sync xmlns="AirSync:"><SyncKey>{value}</SyncKey></Sync>"#);

    let shared = wbxml
        .encode_segments(&document(&at))
        .expect("encode at the limit");
    assert!(shared.has_shared(), "SHARED_MIN_LEN itself must be shared");
    assert_eq!(
        shared.into_vec(),
        wbxml.encode(&document(&at)).expect("encode")
    );

    let inline = wbxml
        .encode_segments(&document(&under))
        .expect("encode below the limit");
    assert!(!inline.has_shared(), "one byte below must stay inline");
    assert_eq!(inline.parts().len(), 1);
    assert_eq!(inline.clone().into_vec(), inline.into_bytes().to_vec());
}

/// An OPAQUE value above the threshold is shared too, and a document made only
/// of inline segments is returned without a copy.
#[test]
fn opaque_values_above_the_threshold_are_shared_segments() {
    let raw = vec![b'M'; SHARED_MIN_LEN.saturating_mul(2)];
    let base64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    let xml = format!(r#"<SendMail xmlns="ComposeMail:"><Mime>{base64}</Mime></SendMail>"#);
    let wbxml = Wbxml::new();
    let segments = wbxml.encode_segments(&xml).expect("encode");
    assert!(segments.has_shared());
    assert!(
        segments
            .parts()
            .iter()
            .any(|part| matches!(part, Part::Shared(bytes) if bytes.as_ref() == raw.as_slice())),
        "the decoded MIME bytes must be shared, not copied: {:?}",
        segments.parts()
    );
    let bytes = segments.into_vec();
    assert_eq!(bytes, wbxml.encode(&xml).expect("encode"));
    // The assembled document must DECODE, and back to the same value: a
    // segmented encode that omits or miscomputes the OPAQUE length prefix
    // would still contain the raw bytes as a `Shared` part above.
    let decoded = wbxml
        .decode(&bytes)
        .expect("a segmented document must decode");
    assert!(
        decoded.contains(&base64),
        "the base64 value must survive a decode of the assembled segments"
    );

    let small = wbxml
        .encode_segments(r#"<Sync xmlns="AirSync:"><SyncKey>1</SyncKey></Sync>"#)
        .expect("encode");
    assert_eq!(small.parts().len(), 1);
    assert!(!small.has_shared());
    assert!(matches!(small.parts().first(), Some(Part::Inline(_))));
}

/// An empty document has no segments at all; `Segments` must stay
/// consistent rather than panicking on the empty case.
#[test]
fn empty_segments_are_well_formed() {
    let empty = Segments::default();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.parts().len(), 0);
    assert!(!empty.has_shared());
    assert_eq!(empty.iter().count(), 0);
    assert_eq!(empty.clone().into_vec(), Vec::<u8>::new());
    assert!(empty.into_bytes().is_empty());
}

/// A legitimate `SendMail` attachment is ONE OPAQUE value, and the ingress
/// admits such a body up to 25 MiB * 4/3 + 1 MiB — far past the fixed 8 MiB
/// per-value default. `for_request_body` raises the per-value and output
/// ceilings to the body length; the fixed defaults must refuse the same body,
/// which is exactly why the request path derives its limits.
#[test]
fn request_limits_accept_an_attachment_the_fixed_defaults_refuse() {
    let raw = vec![b'A'; 9 * 1024 * 1024];
    let attachment = base64::engine::general_purpose::STANDARD.encode(&raw);
    let xml = format!(
        r#"<SendMail xmlns="ComposeMail:"><ClientId>c1</ClientId><Mime>{attachment}</Mime></SendMail>"#
    );
    let encoded = Wbxml::new().encode(&xml).expect("encode");
    let err = Wbxml::new()
        .decode(&encoded)
        .expect_err("the fixed 8 MiB per-value default must refuse a 9 MiB attachment");
    assert!(err.to_string().contains("limit"), "{err}");

    let limits = WbxmlLimits::for_request_body(encoded.len());
    let decoded = Wbxml::new()
        .decode_with(&limits, &encoded)
        .expect("the request limits must accept a body the ingress accepted");
    assert!(
        decoded.contains(&attachment),
        "the attachment must survive the round trip"
    );
}

/// The derived limits are never tighter than the defaults, never below the body
/// they were derived from, and never widen the element/depth ceilings — those
/// are what stop a tag bomb, and a large body is no reason to allow more of it.
#[test]
fn request_limits_never_tighten_the_defaults() {
    for body in [0usize, 1, 1024, 1024 * 1024, 34 * 1024 * 1024, usize::MAX] {
        let limits = WbxmlLimits::for_request_body(body);
        assert!(limits.max_string_len >= WbxmlLimits::DEFAULT.max_string_len);
        assert!(limits.max_opaque_len >= WbxmlLimits::DEFAULT.max_opaque_len);
        assert!(limits.max_output_bytes >= WbxmlLimits::DEFAULT.max_output_bytes);
        // The ceiling must cover the worst expansion of an accepted body — 5x
        // for a text value of `&`, capped at 5x the default per-value ceiling
        // because a value larger than that is an attachment, not text — and
        // the base64 form of an attachment body.
        let text = body
            .min(WbxmlLimits::DEFAULT.max_string_len)
            .saturating_mul(5)
            .saturating_add(1024 * 1024);
        let base64 = body
            .div_ceil(3)
            .saturating_mul(4)
            .saturating_add(1024 * 1024);
        assert!(
            limits.max_output_bytes >= text,
            "a {body}-byte body needs room for its escaped text form"
        );
        assert!(
            limits.max_output_bytes >= base64,
            "a {body}-byte body needs room for its base64 form"
        );
        assert_eq!(limits.max_elements, WbxmlLimits::DEFAULT.max_elements);
        assert_eq!(limits.max_depth, WbxmlLimits::DEFAULT.max_depth);
        assert_eq!(
            limits.max_string_table_len,
            WbxmlLimits::DEFAULT.max_string_table_len
        );
    }
}

/// A truncated body must be refused, not silently accepted with the tail of the
/// document missing: a `STR_I` that runs to the end of the payload has no
/// terminator, and an `OPAQUE` length that runs past the payload has no data.
#[test]
fn decode_rejects_a_truncated_body() {
    let codec = Wbxml::new();
    let mut str_i = vec![0x03, 0x01, 0x6A, 0x00, 0x45, STR_I];
    str_i.extend_from_slice(b"unterminated");
    let err = codec
        .decode(&str_i)
        .expect_err("a STR_I without its terminating NUL must be refused");
    assert!(err.to_string().contains("Unterminated"), "{err}");

    let mut opaque = vec![0x03, 0x01, 0x6A, 0x00, 0x45, OPAQUE, 0x10];
    opaque.extend_from_slice(&[0xAA; 4]);
    let err = codec
        .decode(&opaque)
        .expect_err("an OPAQUE length past the payload must be refused");
    assert!(err.to_string().contains("exceeds payload"), "{err}");
}

/// The output ceiling applies to a body that is already plain XML too: the
/// passthrough is bounded like every other path, at the limit and one byte past.
#[test]
fn decode_limits_bound_the_plain_xml_passthrough() {
    let doc = r#"<Sync xmlns="AirSync:"><SyncKey>1</SyncKey></Sync>"#;
    let exact = WbxmlLimits {
        max_output_bytes: doc.len(),
        ..WbxmlLimits::DEFAULT
    };
    let decoded = Wbxml::new()
        .decode_with(&exact, doc.as_bytes())
        .expect("a plain-XML body exactly at the output limit decodes");
    assert_eq!(decoded, doc);

    let over = WbxmlLimits {
        max_output_bytes: doc.len().saturating_sub(1),
        ..WbxmlLimits::DEFAULT
    };
    let err = Wbxml::new()
        .decode_with(&over, doc.as_bytes())
        .expect_err("one byte past the output limit must fail");
    assert!(err.to_string().contains("output limit"), "{err}");
}

/// `Default` is the documented constant, so a caller that writes
/// `WbxmlLimits::default()` gets the same bounds `decode` applies.
#[test]
fn default_limits_are_the_documented_constant() {
    let default = WbxmlLimits::default();
    assert_eq!(default.max_depth, WbxmlLimits::DEFAULT.max_depth);
    assert_eq!(default.max_elements, WbxmlLimits::DEFAULT.max_elements);
    assert_eq!(default.max_string_len, WbxmlLimits::DEFAULT.max_string_len);
    assert_eq!(default.max_opaque_len, WbxmlLimits::DEFAULT.max_opaque_len);
    assert_eq!(
        default.max_string_table_len,
        WbxmlLimits::DEFAULT.max_string_table_len
    );
    assert_eq!(
        default.max_output_bytes,
        WbxmlLimits::DEFAULT.max_output_bytes
    );
}

/// A body the ingress accepted must not be refused for expanding under XML
/// escaping: 4 MiB of `&` is 20 MiB of XML, above the 16 MiB default ceiling.
#[test]
fn request_limits_accept_a_text_body_that_escapes_past_the_default_ceiling() {
    let body = string_document(&vec![b'&'; 4 * 1024 * 1024]);
    assert!(body.len() < WbxmlLimits::DEFAULT.max_output_bytes);
    let err = Wbxml::new()
        .decode(&body)
        .expect_err("the fixed 16 MiB ceiling must refuse a 20 MiB expansion");
    assert!(err.to_string().contains("limit"), "{err}");

    let limits = WbxmlLimits::for_request_body(body.len());
    let decoded = Wbxml::new()
        .decode_with(&limits, &body)
        .expect("the request limits must admit the escaped form of an accepted body");
    assert_eq!(decoded.matches("&amp;").count(), 4 * 1024 * 1024);
}

/// The decoder escapes exactly the way `crate::util::xml_escape_text` does, so
/// the streaming escape cannot drift from the escaper the rest of the gateway
/// uses.
#[test]
fn escaped_values_match_the_xml_escaper() {
    for value in [
        "plain",
        "a&b",
        "<tag>",
        "both & <and>",
        "carriage\rreturn",
        "&<>\r&",
        // `partial_escape` escapes neither quotes nor tab/newline: they must
        // stay literal, exactly as `xml_escape_text` leaves them.
        "quote\" and 'apostrophe'",
        "tab\there\nnewline",
        "\u{fc}n\u{ef}code \u{4e2d}\u{6587} & <x>",
    ] {
        let doc = string_document(value.as_bytes());
        let decoded = Wbxml::new().decode(&doc).expect("decode");
        let expected = crate::util::xml_escape_text(value);
        assert!(
            decoded.contains(expected.as_ref()),
            "{value:?} must escape to {expected:?}, got {decoded:?}"
        );
    }
}

/// A NUL-heavy value must not become one segment — and, through
/// `eas::wbxml_body`, one response frame — per non-NUL run: short runs are
/// copied into the inline buffer, so the handle count stays bounded.
#[test]
fn nul_heavy_shared_values_coalesce_short_runs() {
    let runs = SHARED_MIN_LEN.div_ceil(2);
    let mut value = String::with_capacity(runs.saturating_mul(2));
    for _ in 0..runs {
        value.push('a');
        value.push('\0');
    }
    assert!(value.len() >= SHARED_MIN_LEN, "must take the shared path");
    let xml = format!(r#"<Sync xmlns="AirSync:"><SyncKey>{value}</SyncKey></Sync>"#);
    let segments = Wbxml::new().encode_segments(&xml).expect("encode");
    assert!(
        segments.parts().len() <= 2,
        "2048 one-byte runs must coalesce into the inline buffer, got {} parts",
        segments.parts().len()
    );
    let decoded = Wbxml::new().decode(&segments.into_vec()).expect("decode");
    assert!(
        decoded.contains(&"a".repeat(runs)),
        "every NUL must be stripped and every byte kept"
    );
}

/// An OPAQUE value whose base64 form cannot fit is refused BEFORE the encoding
/// is allocated, not after it overflows the buffer.
#[test]
fn decode_refuses_an_opaque_value_that_cannot_fit_the_ceiling() {
    let mut doc = vec![0x03, 0x01, 0x6A, 0x00, 0x45, OPAQUE, 0x08];
    doc.extend_from_slice(&[0xAA; 8]);
    doc.push(0x01);
    let full = Wbxml::new().decode(&doc).expect("decode");
    // Everything before the 12 base64 characters, so the ceiling admits the
    // prologue and both tags and only the OPAQUE append is refused.
    let before = full
        .len()
        .saturating_sub(12)
        .saturating_sub("</Sync>".len());
    let limits = WbxmlLimits {
        max_output_bytes: before.saturating_add(11),
        ..WbxmlLimits::DEFAULT
    };
    let err = Wbxml::new()
        .decode_with(&limits, &doc)
        .expect_err("12 base64 characters cannot fit in the 11 left");
    assert!(err.to_string().contains("limit"), "{err}");
}

/// A shared value followed by inline content keeps a trailing inline part, so
/// the document stays `Inline(..) + Shared(..) + Inline(..)` rather than
/// losing the tail.
#[test]
fn a_shared_value_followed_by_inline_content_keeps_the_tail() {
    let xml = format!(
        r#"<Sync xmlns="AirSync:"><SyncKey>{}</SyncKey><Status>1</Status></Sync>"#,
        "A".repeat(SHARED_MIN_LEN)
    );
    let segments = Wbxml::new().encode_segments(&xml).expect("encode");
    let parts = segments.parts();
    assert!(segments.has_shared(), "{parts:?}");
    assert!(
        matches!(parts.last(), Some(Part::Inline(_))),
        "the `<Status>1</Status>` tail must stay inline: {parts:?}"
    );
    assert_eq!(
        segments.into_vec(),
        Wbxml::new().encode(&xml).expect("encode")
    );
}

/// A huge body must not buy an unbounded ceiling: the text allowance is capped,
/// so a 34 MiB body of `&` cannot reserve 5x of itself.
#[test]
fn request_limits_bound_the_amplification_of_a_huge_body() {
    let body = 34 * 1024 * 1024;
    let limits = WbxmlLimits::for_request_body(body);
    assert!(limits.max_output_bytes >= body.div_ceil(3) * 4);
    assert!(
        limits.max_output_bytes < body.saturating_mul(5),
        "{} bytes for a {body}-byte body is an unbounded 5x allowance",
        limits.max_output_bytes
    );
}
