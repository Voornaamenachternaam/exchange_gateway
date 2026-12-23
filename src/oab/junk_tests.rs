//! Junk-parameter sweep for the OAB surface (ADDITIONAL_TESTS A7).
//!
//! The Offline Address Book is built from directory data the gateway does not
//! control (display names, SMTP addresses, aliases are attacker/operator
//! authored) and is requested by filename/range values a client supplies. The
//! invariants:
//!   * every parser is total (no panic) on junk;
//!   * the pre-allocation size estimate equals the payload actually built, so
//!     the `MAX_OAB_BYTES` guard bounds the real allocation;
//!   * a hostile record cannot make the builder emit a payload larger than the
//!     size the guard approved.

use super::{
    OAB_VERSION_3, OabError, OabRecordOwned, build_oab_from_records, data_file_version,
    email_local_part, empty_oab, oab_payload_size, parse_single_range, synth_dn,
};

fn junk_strings() -> Vec<String> {
    vec![
        String::new(),
        " ".to_string(),
        "\0".to_string(),
        "\u{feff}".to_string(),
        "\u{fffd}".to_string(),
        "alice@example.com".to_string(),
        "a@b".to_string(),
        "@".to_string(),
        "a@b@c".to_string(),
        "<script>alert(1)</script>".to_string(),
        ";)\r\nX-Evil: 1".to_string(),
        "\u{1}\u{2}\u{3}".to_string(),
        "éèêë".to_string(),
        "🦀".to_string(),
        "A".repeat(4096),
        "a".repeat(64 * 1024),
    ]
}

fn record(rdn: &str, smtp: &str, display: &str, alias: &str) -> OabRecordOwned {
    OabRecordOwned {
        rdn: rdn.to_string(),
        smtp: smtp.to_string(),
        display_name: display.to_string(),
        alias: alias.to_string(),
    }
}

#[test]
fn data_file_version_survives_junk_names() {
    let digest = "a".repeat(64);
    let mut names: Vec<String> = [
        String::new(),
        "oab.oab".to_string(),
        "oab-.oab".to_string(),
        "oab-abc.oab".to_string(),
        "oab-0.oab".to_string(),
        "oab-1.oab".to_string(),
        format!("oab-1-{digest}.oab"),
        format!("oab-18446744073709551615-{digest}.oab"),
        // Overflows u64 -> None.
        format!("oab-18446744073709551616-{digest}.oab"),
        // Digest is missing, short, or not hex -> None.
        "oab-1-.oab".to_string(),
        format!("oab-1-{}.oab", &digest[..63]),
        format!("oab-1-{}.oab", "z".repeat(64)),
        "oab-1.oab.oab".to_string(),
        "OAB-1.OAB".to_string(),
        "oab-1".to_string(),
        "-1.oab".to_string(),
        "oab-1.oab ".to_string(),
        "\0.oab".to_string(),
    ]
    .into_iter()
    .collect();
    names.push(format!("oab-{}-{digest}.oab", "9".repeat(4096)));
    for name in names {
        // Must not panic; the result is either a parsed (version, digest) or
        // `None`.
        let _ = data_file_version(&name);
    }
    assert_eq!(
        data_file_version(&format!("oab-7-{digest}.oab")),
        Some((7, digest.as_str()))
    );
    assert_eq!(
        data_file_version(&format!("oab-18446744073709551616-{digest}.oab")),
        None
    );
    assert_eq!(
        data_file_version(&format!("oab-7-{}.oab", "z".repeat(64))),
        None
    );
}

#[test]
fn parse_single_range_survives_junk() {
    let totals = [0u64, 1, 100, u64::MAX];
    let mut ranges: Vec<String> = [
        "",
        "bytes=",
        "bytes=-",
        "bytes=0-",
        "bytes=-0",
        "bytes=0-0",
        "bytes=0-1,2-3",
        "bytes=abc-def",
        "bytes=18446744073709551615-",
        "bytes=0-18446744073709551615",
        "bytes=999999999999999999999999-",
        "BYTES=0-9",
        "items=0-9",
        "bytes=--1",
        "bytes=1-0",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    ranges.push(format!("bytes={}-{}", "9".repeat(4096), "9".repeat(4096)));
    for total in totals {
        for range in &ranges {
            if let Some((start, end)) = parse_single_range(range, total) {
                assert!(start <= end, "range {range:?} produced start > end");
                if total > 0 {
                    assert!(end < total, "range {range:?} end {end} >= total {total}");
                }
            }
        }
    }
}

#[test]
fn email_helpers_survive_junk() {
    for value in junk_strings() {
        let _ = email_local_part(&value);
        let dn = synth_dn(&value);
        // The DN is always the fixed Exchange shape; a hostile local part is
        // copied verbatim (it is not a markup context) but never panics.
        assert!(dn.starts_with("/o="), "synth_dn lost its shape: {dn}");
    }
}

#[test]
fn build_oab_from_records_is_total_and_bounded_for_hostile_input() {
    let mut records = Vec::new();
    for value in junk_strings() {
        records.push(record(&value, &value, &value, &value));
    }
    // Every record with every field from every junk value (bounded count).
    for a in junk_strings().iter().take(6) {
        for b in junk_strings().iter().take(6) {
            records.push(record(a, b, a, b));
        }
    }

    // The pre-allocation size estimate must equal the built payload exactly.
    let estimated = oab_payload_size(&records).expect("estimate within usize");
    let built = build_oab_from_records(&records).expect("hostile records still fit the ceiling");
    assert_eq!(
        estimated,
        built.len(),
        "oab_payload_size must equal the built payload length"
    );
    // The version header is the documented OAB v3 marker (MS-OXOAB §3.2.2).
    assert_eq!(
        u32::from_le_bytes(built[..4].try_into().expect("4-byte header")),
        OAB_VERSION_3
    );
}

#[test]
fn build_oab_refuses_oversized_input_before_allocating() {
    // Drive the bounded builder directly with a tiny ceiling so the refusal is
    // exercised without allocating a 64 MiB string: the size guard runs BEFORE
    // `Vec::with_capacity`, so a normal record against an 8-byte budget is a
    // typed `SnapshotTooLarge` and no buffer is built.
    let records = vec![record("cn=a", "a@b", "A", "a")];
    assert!(matches!(
        super::build_oab_from_records_bounded(&records, 8),
        Err(OabError::SnapshotTooLarge)
    ));
    // The size estimate itself still succeeds (it is checked arithmetic).
    assert!(oab_payload_size(&records).is_some());
    // A budget at the exact payload size succeeds; one byte under refuses.
    let exact = oab_payload_size(&records).expect("estimate");
    assert!(super::build_oab_from_records_bounded(&records, exact).is_ok());
    assert!(matches!(
        super::build_oab_from_records_bounded(&records, exact - 1),
        Err(OabError::SnapshotTooLarge)
    ));
}

#[test]
fn empty_oab_is_a_valid_v3_header() {
    let bytes = empty_oab();
    assert!(bytes.len() >= 12);
    assert_eq!(
        u32::from_le_bytes(bytes[..4].try_into().expect("4-byte header")),
        OAB_VERSION_3
    );
    assert_eq!(
        u32::from_le_bytes(bytes[8..12].try_into().expect("record count")),
        0
    );
}
