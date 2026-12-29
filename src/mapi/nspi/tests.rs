use super::{
    Buf, CELL_FLAG_VALUE, GalEntry, MAPI_MAILUSER, NspiDecodeError, PR_DISPLAY_NAME_ABOOK,
    PR_ENTRYID_ABOOK, PR_OBJECT_TYPE, PR_SMTP_ADDRESS, PropertyValue, Stat, decode_name_blob,
    decode_tag_array, dn_local_part, encode_rowset, encode_scalar, encode_tag_array,
    entry_property, handle_address_book, materialise_row, pack_tag, synth_dn,
};
use crate::auth::AuthVerifier;
use crate::config::Config;
use crate::mapi::data::{PropertyTag, PropertyType};
use crate::mapi::handler::MapiState;
use crate::mapi::transport::{AddressBookRpc, MapiRequest, ResponseCode, RpcKind};

/// Decode a PtypString blob (UTF-16LE, NUL-terminated) — used by the
/// codec round-trip unit test to verify the encoder's byte count + NUL
/// invariant. Test-only: the production build carries no decode path beyond
/// what `handle_resolve_names` needs (which reads name blobs via
/// `decode_name_blob` instead).
fn decode_pstring(bytes: Vec<u8>) -> Option<PropertyValue> {
    let mut trimmed = bytes;
    if trimmed.len() >= 2 && trimmed[trimmed.len() - 2] == 0 && trimmed[trimmed.len() - 1] == 0 {
        trimmed.truncate(trimmed.len() - 2);
    }
    if !trimmed.len().is_multiple_of(2) {
        trimmed.pop();
    }
    let units: Vec<u16> = trimmed
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    Some(PropertyValue::String(String::from_utf16_lossy(&units)))
}

#[test]
fn stat_round_trips() {
    let s = Stat {
        sort_type: 0x00000200,
        container_id: 0,
        current_rec: 5,
        delta: -1,
        num_pos: 5,
        total_recs: 42,
        code_page: 0x4E4,
        template_locale: 0x409,
        sort_locale: 0x409,
    };
    let mut out = Vec::new();
    s.encode(&mut out);
    assert_eq!(out.len(), Stat::WIRE_SIZE);
    let mut cur = Buf::new(&out);
    let s2 = Stat::decode(&mut cur).unwrap();
    assert_eq!(s, s2);
}

#[test]
fn stat_decode_insufficient_is_short_buffer() {
    let bytes = [0u8; 8];
    let mut cur = Buf::new(&bytes);
    assert_eq!(Stat::decode(&mut cur), Err(NspiDecodeError::Insufficient));
}

#[test]
fn tag_array_round_trips() {
    let tags = vec![
        pack_tag(PropertyType::PTYP_STRING, PR_DISPLAY_NAME_ABOOK),
        pack_tag(PropertyType::PTYP_STRING, PR_SMTP_ADDRESS),
        pack_tag(PropertyType::PTYP_INTEGER32, PR_OBJECT_TYPE),
    ];
    let mut out = Vec::new();
    encode_tag_array(&mut out, &tags);
    let mut cur = Buf::new(&out);
    assert_eq!(decode_tag_array(&mut cur).unwrap(), tags);
}

#[test]
fn pack_tag_decodes_in_property_tag_order() {
    // wire layout type-first; the PropertyTag decode reads type then id.
    let ty = PropertyType::PTYP_STRING;
    let id = PR_SMTP_ADDRESS;
    let packed = pack_tag(ty, id);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&packed.to_le_bytes());
    let mut cur = Buf::new(&bytes);
    let tag = PropertyTag::decode(&mut cur).unwrap();
    assert_eq!(tag.property_type, ty);
    assert_eq!(tag.property_id, id);
}

#[test]
fn synth_dn_matches_oab_shape() {
    let dn = synth_dn("Alice@Example.COM");
    assert_eq!(
        dn,
        "/o=Stalwart/ou=Exchange Administrative Group (FYDIBOHF23SPDLT)/cn=Recipients/cn=alice"
    );
    assert_eq!(dn_local_part(&dn).as_deref(), Some("alice"));
}

#[test]
fn string_cell_round_trips() {
    let v = PropertyValue::String("Résumé".to_string());
    let mut out = Vec::new();
    encode_scalar(&mut out, &v);
    // 4-byte count + UTF-16LE + 0x0000 terminator.
    let count = u32::from_le_bytes([out[0], out[1], out[2], out[3]]) as usize;
    assert_eq!(out.len(), 4 + count);
    let bytes = &out[4..].to_vec();
    assert_eq!(decode_pstring(bytes.clone()), Some(v));
}

#[test]
fn entry_property_resolves_smtp_and_entryid() {
    let entry = GalEntry {
        mid: 7,
        display_name: "Alice Example".to_string(),
        email: "alice@example.com".to_string(),
        dn: synth_dn("alice@example.com"),
        title: None,
        company: None,
        department: None,
        phone: None,
    };
    let smtp_tag = pack_tag(PropertyType::PTYP_STRING, PR_SMTP_ADDRESS);
    match entry_property(&entry, smtp_tag) {
        Some(PropertyValue::String(s)) => assert_eq!(s, "alice@example.com"),
        other => panic!("expected String, got {other:?}"),
    }
    let obj_tag = pack_tag(PropertyType::PTYP_INTEGER32, PR_OBJECT_TYPE);
    assert_eq!(
        entry_property(&entry, obj_tag),
        Some(PropertyValue::Integer32(MAPI_MAILUSER as i32))
    );
    let entryid_tag = pack_tag(PropertyType::PTYP_BINARY, PR_ENTRYID_ABOOK);
    match entry_property(&entry, entryid_tag) {
        Some(PropertyValue::Binary(b)) => {
            // trailing byte is the null terminator; the DN is present.
            assert!(b.windows(entry.dn.len()).any(|w| w == entry.dn.as_bytes()));
        }
        other => panic!("expected Binary entry id, got {other:?}"),
    }
}

#[test]
fn encode_rowset_mirrors_column_set() {
    let tags = vec![
        pack_tag(PropertyType::PTYP_STRING, PR_DISPLAY_NAME_ABOOK),
        pack_tag(PropertyType::PTYP_STRING, PR_SMTP_ADDRESS),
    ];
    let entry = GalEntry {
        mid: 1,
        display_name: "Bob".to_string(),
        email: "bob@example.com".to_string(),
        dn: synth_dn("bob@example.com"),
        title: None,
        company: None,
        department: None,
        phone: None,
    };
    let rows = vec![materialise_row(&entry, &tags)];
    let mut out = Vec::new();
    encode_rowset(&mut out, &rows, &tags);
    // RowCount(4) == 1, row Flags (offset 4) == present.
    assert_eq!(u32::from_le_bytes([out[0], out[1], out[2], out[3]]), 1);
    assert_eq!(out[4], CELL_FLAG_VALUE);
    // Both cell payloads (the UTF-16LE + NUL of "Bob" and "bob@example.com")
    // MUST be present in the byte stream. A malformed Null cell (flag 0x0
    // present with zero payload) would have dropped the body entirely, so
    // verifying the text round-trips pins the error-cell-vs-value-cell fix.
    let bob_utf16: Vec<u8> = "Bob"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes().to_vec())
        .collect();
    let email_utf16: Vec<u8> = "bob@example.com"
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes().to_vec())
        .collect();
    assert!(
        out.windows(bob_utf16.len())
            .any(|w| w == bob_utf16.as_slice()),
        "display-name UTF-16LE payload missing from rowset bytes"
    );
    assert!(
        out.windows(email_utf16.len())
            .any(|w| w == email_utf16.as_slice()),
        "smtp-address UTF-16LE payload missing from rowset bytes"
    );
    // The first cell's Flag byte (offset 5) is present, never an empty-payload Null.
    assert_eq!(out[5], CELL_FLAG_VALUE);
}

#[test]
fn unsupported_tag_encodes_as_notfound_error_cell_never_null() {
    // An unknown/unsupported tag MUST serialise as a present cell carrying the
    // MAPI_E_NOT_FOUND HRESULT (Flag 0x0 + 4-byte value), NOT a zero-payload
    // present cell (the malformed `PropertyValue::Null` path flagged in PR #1845).
    const UNSUPPORTED_ID: u16 = 0x6F00;
    let tags = vec![pack_tag(PropertyType::PTYP_INTEGER32, UNSUPPORTED_ID)];
    let entry = GalEntry {
        mid: 1,
        display_name: "Bob".to_string(),
        email: "bob@example.com".to_string(),
        dn: synth_dn("bob@example.com"),
        title: None,
        company: None,
        department: None,
        phone: None,
    };
    let row = materialise_row(&entry, &tags);
    assert!(
        matches!(row[0], PropertyValue::ErrorCode(_)),
        "unsupported tag resolved to {:?}, expected ErrorCode",
        row[0]
    );
    let mut out = Vec::new();
    encode_rowset(&mut out, std::slice::from_ref(&row), &tags);
    // RowCount(4) + row Flags(1) + cell Flag(1) + 4-byte HRESULT = 10.
    assert_eq!(out.len(), 4 + 1 + 1 + 4);
    assert_eq!(out[5], CELL_FLAG_VALUE); // cell present (NOT absent 0x1)
}

#[tokio::test]
async fn address_book_rejects_anonymous_request() {
    // An empty-credentials `/mapi/nspi` Bind must be rejected with the
    // transport `NoPrivilege` (11) code — the directory is never consulted,
    // so recipient PII does not leak to an unauthenticated caller. The
    // auth gate short-circuits on the empty username/password before any
    // network round-trip, so this test requires no Stalwart backend.
    let cfg = Config::test_with_mail_domain("example.com");
    let auth = std::sync::Arc::new(AuthVerifier::new(&cfg));
    let state = MapiState::new(cfg, auth);
    let req = MapiRequest {
        kind: RpcKind::AddressBook(AddressBookRpc::Bind),
        request_id: "{G}:1".into(),
        client_application: None,
        client_info: None,
        username: None,
        password: None,
        cookies: Vec::new(),
        body: Vec::new().into(),
    };
    let resp = handle_address_book(AddressBookRpc::Bind, req, &state).await;
    assert_eq!(resp.code, ResponseCode::NoPrivilege);
}

proptest::proptest! {
    #[test]
    fn name_blob_decode_never_panics(
        bytes in proptest::collection::vec(0u8..=255, 0..256)
    ) {
        let _ = decode_name_blob(&bytes);
    }
}
