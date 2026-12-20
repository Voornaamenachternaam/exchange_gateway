//! Junk-parameter sweep for the NSPI address-book surface (ADDITIONAL_TESTS
//! A7).
//!
//! NSPI is an unauthenticated-until-Bind RPC surface: Outlook sends a request
//! type header plus a binary body that the gateway decodes before it can
//! authenticate. Every body byte is attacker-controlled. The invariants:
//!   * every decoder is total on junk (typed `Err`, never a panic);
//!   * a declared count can never drive an unbounded allocation (a huge tag
//!     count is `ExcessLength`, not `Vec::with_capacity(huge)`);
//!   * the request-type parser never panics on junk headers.

use super::{
    Buf, GalEntry, NspiDecodeError, Stat, decode_name_blob, decode_tag_array, handle_bind,
    handle_compare_mids, handle_dn_to_min_id, handle_get_matches, handle_get_prop_list,
    handle_get_props, handle_get_special_table, handle_query_columns, handle_query_rows,
    handle_resolve_names, handle_seek_entries, handle_unbind, handle_update_stat,
};
use crate::mapi::transport::{AddressBookRpc, MapiRequest, RpcKind};

fn junk_bodies() -> Vec<Vec<u8>> {
    let mut bodies = vec![
        Vec::new(),
        vec![0x00],
        vec![0xFF],
        vec![0x00; 35], // one byte short of a STAT
        vec![0x00; 36],
        vec![0xFF; 36],
        vec![0x80, 0x00, 0x00, 0x00], // count = 2^31
        vec![0xFF, 0xFF, 0xFF, 0xFF], // count = u32::MAX
        (0u8..=255).collect(),
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for len in [1usize, 7, 36, 37, 128, 1024] {
        let mut body = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            body.push((state >> 33) as u8);
        }
        bodies.push(body);
    }
    bodies
}

#[test]
fn address_book_rpc_parse_survives_junk_headers() {
    let mut junk = vec![
        String::new(),
        " ".to_string(),
        "\0".to_string(),
        "Bind".to_string(),
        "bind".to_string(),
        "DNToMId".to_string(),
        "DnToMId".to_string(),
        "CompareMIDs".to_string(),
        "<script>".to_string(),
        "A".repeat(64 * 1024),
    ];
    let mut state = 0x0123_4567_89ab_cdefu64;
    for _ in 0..256 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        junk.push(
            char::from_u32((state >> 33) as u32 % 0x80)
                .map(|c| c.to_string())
                .unwrap_or_default(),
        );
    }
    for raw in junk {
        // Total parse: a known spelling maps, anything else is `None`.
        let _ = AddressBookRpc::parse(&raw);
    }
    // Exact (case-sensitive) spellings resolve to their canonical RPC.
    assert_eq!(AddressBookRpc::parse("Bind"), Some(AddressBookRpc::Bind));
    assert_eq!(AddressBookRpc::parse("bind"), None);
    assert_eq!(
        AddressBookRpc::parse("CompareMIDs"),
        Some(AddressBookRpc::CompareMIds)
    );
}

#[test]
fn stat_decode_survives_junk_bodies() {
    for body in junk_bodies() {
        let mut cur = Buf::new(&body);
        match Stat::decode(&mut cur) {
            Ok(stat) => {
                // A successful decode consumes exactly one STAT.
                assert_eq!(cur.remaining(), body.len() - Stat::WIRE_SIZE);
                // The row-window math must never panic on hostile fields.
                let _ = stat.query_window(i32::MIN);
                let _ = stat.query_window(i32::MAX);
                let _ = stat.query_window(0);
            }
            Err(NspiDecodeError::Insufficient) => {
                assert!(body.len() < Stat::WIRE_SIZE);
            }
            Err(other) => panic!("unexpected STAT decode error {other:?}"),
        }
    }
}

#[test]
fn tag_array_decode_refuses_a_hostile_count() {
    // A huge declared count is refused with `ExcessLength` BEFORE allocating.
    let mut body = u32::MAX.to_le_bytes().to_vec();
    body.extend_from_slice(&[0u8; 8]);
    let mut cur = Buf::new(&body);
    assert!(matches!(
        decode_tag_array(&mut cur),
        Err(NspiDecodeError::ExcessLength)
    ));

    // A plausible count with a short body is `Insufficient`, not an over-read.
    let mut body = 4u32.to_le_bytes().to_vec();
    body.extend_from_slice(&[0u8; 4]);
    let mut cur = Buf::new(&body);
    assert!(decode_tag_array(&mut cur).is_err());
}

#[test]
fn tag_array_decode_survives_junk_bodies() {
    for body in junk_bodies() {
        let mut cur = Buf::new(&body);
        if let Ok(tags) = decode_tag_array(&mut cur) {
            assert!(tags.len() <= 4096, "tag count exceeded the cap");
        }
    }
}

#[test]
fn name_blob_decode_survives_junk_bytes() {
    // The PRODUCTION decoder `ResolveNames` uses (not the cfg(test) helper), so
    // a panic in the deployed path fails this sweep.
    for body in junk_bodies() {
        let _ = decode_name_blob(&body);
    }
    // Odd lengths and embedded NULs are handled without an out-of-bounds read.
    for len in 0..64 {
        let bytes = vec![0xFFu8; len];
        let _ = decode_name_blob(&bytes);
    }
    // A zero-length blob is empty, not a panic.
    assert_eq!(decode_name_blob(&[]), "");
    // Trailing NUL and odd tail are both trimmed.
    assert_eq!(decode_name_blob(&[b'A', 0, b'N', 0, 0, 0]), "AN");
}

/// The tag-count cap is `>`, not `>=`: a COMPLETE 4096-tag array decodes and a
/// complete 4097-tag array is `ExcessLength`. A truncated body would make both
/// cases `Insufficient`, so the arrays must be complete to distinguish cap
/// rejection from truncation.
#[test]
fn tag_array_decode_boundary_is_exact() {
    let body_of = |n: u32| {
        let mut body = n.to_le_bytes().to_vec();
        body.extend(std::iter::repeat_n(0u8, n as usize * 4));
        body
    };

    let at_cap = body_of(4096);
    let mut cur = Buf::new(&at_cap);
    let tags = decode_tag_array(&mut cur).expect("4096 tags is at the cap");
    assert_eq!(tags.len(), 4096);
    assert_eq!(cur.remaining(), 0, "the whole array was consumed");

    let over_cap = body_of(4097);
    let mut cur = Buf::new(&over_cap);
    assert!(matches!(
        decode_tag_array(&mut cur),
        Err(NspiDecodeError::ExcessLength)
    ));
}

#[test]
fn buf_take_operations_survive_junk() {
    for body in junk_bodies() {
        let mut cur = Buf::new(&body);
        let _ = cur.take_u8();
        let _ = cur.take_u16_le();
        let _ = cur.take_u32_le();
        let _ = cur.take_u64_le();
        let _ = cur.take_bytes(usize::MAX);
        let _ = cur.take_bytes(0);
        assert!(cur.pos() <= body.len());
    }
}

/// Every NSPI request handler is a PURE function of the request body and the
/// GAL snapshot, so the whole dispatcher can be swept with junk bodies without
/// an authenticated session. Each handler must answer a typed response (never
/// panic) for every junk body, including a hostile declared count, a
/// length-prefixed DN whose length runs past the body, and an oversized DN.
///
/// This is the handler-level half of the A7 sweep: the decoder tests above
/// cover `Stat`/tag-array/name-blob in isolation, this drives the real
/// `handle_*` entry points (the DN loop in `handle_dn_to_min_id`, the
/// restriction walk in `handle_get_matches`, the row renderers, ...).
#[test]
fn every_nspi_handler_survives_junk_bodies() {
    fn gal() -> Vec<GalEntry> {
        vec![GalEntry {
            mid: 1,
            display_name: "Ada".to_string(),
            email: "ada@example.com".to_string(),
            dn: "/o=Example/ou=Exchange Administrative Group/cn=Recipients/cn=ada".to_string(),
            title: None,
            company: None,
            department: None,
            phone: None,
        }]
    }
    type Handler = fn(&MapiRequest, &[GalEntry]) -> super::MapiResponse;
    let handlers: [(&str, Handler); 12] = [
        ("Bind", handle_bind),
        ("Unbind", handle_unbind),
        ("UpdateStat", handle_update_stat),
        ("QueryRows", handle_query_rows),
        ("DnToMinId", handle_dn_to_min_id),
        ("ResolveNames", handle_resolve_names),
        ("GetMatches", handle_get_matches),
        ("GetProps", handle_get_props),
        ("GetPropList", handle_get_prop_list),
        ("GetSpecialTable", handle_get_special_table),
        ("SeekEntries", handle_seek_entries),
        ("QueryColumns", handle_query_columns),
    ];
    // A hostile DN list: count 1, a DN length that runs past the body, then a
    // DN length above MAX_DN.
    let mut hostile_dn = Vec::new();
    hostile_dn.extend_from_slice(&0u32.to_le_bytes()); // flags
    hostile_dn.extend_from_slice(&1u32.to_le_bytes()); // dn_count
    hostile_dn.extend_from_slice(&1024u32.to_le_bytes()); // n, but no bytes
    let mut oversized_dn = Vec::new();
    oversized_dn.extend_from_slice(&0u32.to_le_bytes());
    oversized_dn.extend_from_slice(&1u32.to_le_bytes());
    oversized_dn.extend_from_slice(&(16 * 1024u32).to_le_bytes());
    oversized_dn.extend_from_slice(&[b'a'; 32]);

    let mut bodies = junk_bodies();
    bodies.push(hostile_dn);
    bodies.push(oversized_dn);

    for body in bodies {
        for (rt, handler) in handlers {
            let req = MapiRequest {
                kind: RpcKind::AddressBook(AddressBookRpc::Bind),
                request_id: format!("{{G}}:1:{rt}"),
                client_application: None,
                client_info: None,
                cookies: Vec::new(),
                username: None,
                password: None,
                body: body.clone().into(),
            };
            // Empty GAL and a populated one: the container-dependent loops
            // (matching, row rendering) must be total in both.
            let empty: Vec<GalEntry> = Vec::new();
            let _ = handler(&req, &empty);
            let _ = handler(&req, &gal());
        }
    }
    // CompareMIds has a different arity in the dispatch table above only
    // because it reads two MIds; sweep it the same way.
    for body in [Vec::new(), vec![0xFF; 8], vec![0x00; 4]] {
        let req = MapiRequest {
            kind: RpcKind::AddressBook(AddressBookRpc::CompareMIds),
            request_id: "{G}:1:CompareMIds".to_string(),
            client_application: None,
            client_info: None,
            cookies: Vec::new(),
            username: None,
            password: None,
            body: body.into(),
        };
        let _ = handle_compare_mids(&req, &gal());
    }
}
