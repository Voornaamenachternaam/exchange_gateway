use super::{DecodeError, FxEvent, IcsStreamBuilder, Marker, Tokenizer, is_known_marker_value};

#[test]
fn marker_table_roundtrips() {
    for v in [
        0x40090003u32,
        0x400A0003,
        0x400B0003,
        0x400C0003,
        0x40100003,
        0x400D0003,
        0x40010003,
        0x40020003,
        0x40030003,
        0x40040003,
        0x40000003,
        0x400E0003,
        0x40120003,
        0x407D0003,
        0x40130003,
        0x40140003,
        0x402F0003,
        0x403A0003,
        0x403B0003,
        0x4074000B,
        0x4075000B,
        0x40150003,
        0x407B0102,
        0x40180003,
    ] {
        let m = Marker::from_u32(v);
        assert_eq!(m.value(), v, "v={v:#010x}");
    }
}

#[test]
fn marker_end_pairing() {
    assert_eq!(Marker::StartTopFld.end_marker(), Some(Marker::EndFolder));
    assert_eq!(Marker::StartSubFld.end_marker(), Some(Marker::EndFolder));
    assert_eq!(Marker::StartMessage.end_marker(), Some(Marker::EndMessage));
    assert_eq!(Marker::StartFaiMsg.end_marker(), Some(Marker::EndMessage));
    assert_eq!(Marker::StartEmbed.end_marker(), Some(Marker::EndEmbed));
    assert_eq!(Marker::StartRecip.end_marker(), Some(Marker::EndToRecip));
    assert_eq!(Marker::NewAttach.end_marker(), Some(Marker::EndAttach));
    assert_eq!(
        Marker::IncrSyncStateBegin.end_marker(),
        Some(Marker::IncrSyncStateEnd)
    );
    assert_eq!(Marker::EndFolder.end_marker(), None);
    assert_eq!(Marker::IncrSyncChg.end_marker(), None);
}

#[test]
fn tokenizer_balanced_folder_stream() {
    // StartTopFld, EndFolder.
    let mut buf = Vec::new();
    buf.extend_from_slice(&Marker::StartTopFld.value().to_le_bytes());
    buf.extend_from_slice(&Marker::EndFolder.value().to_le_bytes());
    let mut t = Tokenizer::new(&buf);
    assert!(matches!(
        t.next_event().unwrap(),
        Some(FxEvent::Marker(Marker::StartTopFld))
    ));
    assert!(matches!(
        t.next_event().unwrap(),
        Some(FxEvent::Marker(Marker::EndFolder))
    ));
    assert!(t.next_event().unwrap().is_none());
    assert!(t.open.is_empty());
}

#[test]
fn tokenizer_rejects_unpaired_end() {
    let mut buf = Vec::new();
    buf.extend_from_slice(&Marker::EndMessage.value().to_le_bytes());
    let mut t = Tokenizer::new(&buf);
    assert_eq!(t.next_event().unwrap_err(), DecodeError::InvalidValue);
}

#[test]
fn tokenizer_rejects_mismatched_end() {
    let mut buf = Vec::new();
    buf.extend_from_slice(&Marker::StartMessage.value().to_le_bytes());
    // StartMessage wants EndMessage; send EndEmbed instead.
    buf.extend_from_slice(&Marker::EndEmbed.value().to_le_bytes());
    let mut t = Tokenizer::new(&buf);
    t.next_event().unwrap(); // StartMessage
    assert_eq!(t.next_event().unwrap_err(), DecodeError::InvalidValue);
}

#[test]
fn tokenizer_rejects_open_marker_eof() {
    // StartTopFld then EOF: balance stack still holds an open folder.
    let mut buf = Vec::new();
    buf.extend_from_slice(&Marker::StartTopFld.value().to_le_bytes());
    let mut t = Tokenizer::new(&buf);
    // Consume StartTopFld (push onto open stack), then EOF.
    assert!(matches!(
        t.next_event().unwrap(),
        Some(FxEvent::Marker(Marker::StartTopFld))
    ));
    assert!(t.next_event().unwrap().is_none());
    assert_eq!(
        t.assert_complete().unwrap_err(),
        DecodeError::InvalidValue,
        "truncated stream with an open start marker must fail-closed"
    );
}

#[test]
fn tokenizer_emits_property_for_non_marker() {
    // A 4-byte word that is not a marker: read as a property property-type
    // 0x0003 (Integer32, fixed 4 bytes) with property id 0x0100.
    let tag = 0x0100_0003u32;
    let mut buf = Vec::new();
    buf.extend_from_slice(&tag.to_le_bytes());
    buf.extend_from_slice(&0x42u32.to_le_bytes());
    let mut t = Tokenizer::new(&buf);
    let ev = t.next_event().unwrap().expect("event");
    match ev {
        FxEvent::Property { tag: got, bytes } => {
            assert_eq!(got, tag);
            assert_eq!(bytes, 0x42u32.to_le_bytes());
        }
        _ => panic!("expected Property event"),
    }
}

#[test]
fn ics_builder_finishes_with_end_marker() {
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    b.push_marker(Marker::IncrSyncDel);
    let out = b.finish();
    // Last marker is IncrSyncEnd (0x40140003).
    let tail = &out[out.len() - 4..];
    assert_eq!(tail, 0x40140003u32.to_le_bytes());
}

proptest::proptest! {
    #[test]
    fn marker_roundtrip(v in 0u32..=0xFFFF_FFFFu32) {
        let m = Marker::from_u32(v);
        // From_u32 is total; only known values stay typed.
        if is_known_marker_value(v) {
            proptest::prop_assert!(!matches!(m, Marker::Unknown(_)));
            proptest::prop_assert_eq!(m.value(), v);
        } else {
            proptest::prop_assert!(matches!(m, Marker::Unknown(x) if x == v));
        }
    }

    #[test]
    fn balanced_top_folder_roundtrip(extra in 0u8..=3u8) {
        let mut b = IcsStreamBuilder::new();
        b.push_marker(Marker::StartTopFld);
        b.push_marker(Marker::EndFolder);
        let out = b.finish();
        let mut t = Tokenizer::new(&out);
        let mut depth = 0i32;
        while let Some(ev) = t.next_event().unwrap() {
            if let FxEvent::Marker(m) = ev {
                if m.end_marker().is_some() { depth += 1; }
                else if matches!(m, Marker::EndFolder | Marker::EndMessage | Marker::EndEmbed | Marker::EndToRecip | Marker::EndAttach | Marker::IncrSyncStateEnd) { depth -= 1; }
            }
        }
        // The builder's trailing IncrSyncEnd is a standalone terminator
        // (no matching start), so the net depth is 0.
        let _ = extra;
        proptest::prop_assert_eq!(depth, 0);
        proptest::prop_assert!(t.open.is_empty());
    }

    #[test]
    fn incr_sync_end_is_standalone(out_marker_count in 0u8..=4u8) {
        // A stream that is only IncrSyncEnd markers (no opens) must
        // tokenize without InvalidValue — the terminator is standalone.
        let mut buf = Vec::new();
        for _ in 0..out_marker_count {
            buf.extend_from_slice(&Marker::IncrSyncEnd.value().to_le_bytes());
        }
        let mut t = Tokenizer::new(&buf);
        let mut count = 0;
        while let Some(ev) = t.next_event().unwrap() {
            if matches!(ev, FxEvent::Marker(Marker::IncrSyncEnd)) {
                count += 1;
            }
        }
        proptest::prop_assert_eq!(count, out_marker_count);
        proptest::prop_assert!(t.open.is_empty());
    }
}

/// [MS-OXCFXICS] §2.2.1.1.1/§3.3.5.13: `MetaTagIdsetGiven` is declared
/// PtypInteger32 but its value MUST be handled as PtypBinary, so the state
/// `propValue` carries a 4-byte length before the IDSET bytes. The §4 example
/// (line 14342) shows `03 00 17 40  38 00 00 00  <56 bytes>`.
#[test]
fn idset_given_state_property_is_length_prefixed_as_binary() {
    let payload = [0xAAu8; 56];
    let mut b = IcsStreamBuilder::new();
    b.push_state_property(0x4017_0003, &payload);
    let mut out = b.finish_with(Marker::IncrSyncStateEnd);
    out.truncate(out.len() - 4); // drop the trailing state marker
    assert_eq!(&out[..4], &[0x03, 0x00, 0x17, 0x40], "propDef");
    assert_eq!(
        u32::from_le_bytes(out[4..8].try_into().expect("len")),
        56,
        "Binary value is length-prefixed despite the Int32 tag"
    );
    assert_eq!(&out[8..], &payload);

    // A genuine fixed-size Int32 state property still has NO length lexeme.
    let mut int32 = IcsStreamBuilder::new();
    int32.push_state_property(0x4000_0003, &[1, 2, 3, 4]);
    let mut out = int32.finish_with(Marker::IncrSyncStateEnd);
    out.truncate(out.len() - 4);
    assert_eq!(&out[..8], &[0x03, 0x00, 0x00, 0x40, 1, 2, 3, 4]);
}

/// [MS-OXCFXICS] §2.2.4.1: a split may fall inside a varSizeValue but never
/// inside a fixedSizeValue. A fixed Int32 value must be recorded as an
/// indivisible range so a chunker cannot cut the 4-byte value in half.
#[test]
fn fixed_size_state_value_is_recorded_as_indivisible() {
    let mut b = IcsStreamBuilder::new().with_forbidden();
    b.push_state_property(0x4000_0003, &[1, 2, 3, 4]);
    let (out, forbidden) = b.finish_with_parts(Marker::IncrSyncStateEnd);
    // propDef(4) then the 4-byte fixed value, then the 4-byte state marker.
    let value_start = 4;
    let value_end = value_start + 4;
    assert_eq!(&out[value_start..value_end], &[1, 2, 3, 4]);
    // `legal_transfer_take` forbids a cut at `end` only when s < end < e, so
    // the edges of an indivisible range stay legal. Assert per-offset, not
    // merely that some range covers the value: a range spanning the whole
    // stream would pass the loose check but block the legal edges.
    let legal = |off: usize| !forbidden.iter().any(|(s, e)| *s < off && off < *e);
    assert!(legal(value_start), "a cut before the fixed value is legal");
    assert!(legal(value_end), "a cut after the fixed value is legal");
    for off in (value_start + 1)..value_end {
        assert!(
            !legal(off),
            "a cut inside the fixed value at {off} must be forbidden, got {forbidden:?}"
        );
    }
}

/// Every marker name/value in MS-OXCFXICS §2.2.4.1.4 must match the enum, and
/// every EXPLICIT start/end pair in the table must be the code's `end_marker`.
/// This parses the vendored spec at test time so a typo in a constant is a
/// conformance failure, not merely a builder/inverse round-trip.
#[test]
fn marker_inventory_matches_ms_oxcfxics_section_2_2_4_1_4() {
    use std::collections::HashMap;

    let spec = include_str!("../../../exchange_protocols/[MS-OXCFXICS].txt");
    let start = spec
        .find("\n2.2.4.1.4 Markers \n")
        .expect("§2.2.4.1.4 heading");
    let end = spec[start..]
        .find("\n2.2.4.1.5")
        .map(|off| start + off)
        .unwrap_or(spec.len());
    let section = &spec[start..end];

    let mut table: HashMap<String, u32> = HashMap::new();
    let mut explicit_pairs: Vec<(u32, u32)> = Vec::new();
    for line in section.lines() {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let values: Vec<(usize, u32)> = tokens
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                t.strip_prefix("0x")
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .map(|v| (i, v))
            })
            .collect();
        for (i, value) in &values {
            if let Some(name) = i.checked_sub(1).and_then(|n| tokens.get(n))
                && name.chars().all(|c| c.is_ascii_alphanumeric())
            {
                table.insert((*name).to_string(), *value);
            }
        }
        if values.len() == 2 {
            explicit_pairs.push((values[0].1, values[1].1));
        }
    }

    let expected: &[(&str, Marker)] = &[
        ("StartTopFld", Marker::StartTopFld),
        ("StartSubFld", Marker::StartSubFld),
        ("EndFolder", Marker::EndFolder),
        ("StartMessage", Marker::StartMessage),
        ("StartFAIMsg", Marker::StartFaiMsg),
        ("EndMessage", Marker::EndMessage),
        ("StartEmbed", Marker::StartEmbed),
        ("EndEmbed", Marker::EndEmbed),
        ("StartRecip", Marker::StartRecip),
        ("EndToRecip", Marker::EndToRecip),
        ("NewAttach", Marker::NewAttach),
        ("EndAttach", Marker::EndAttach),
        ("IncrSyncChg", Marker::IncrSyncChg),
        ("IncrSyncChgPartial", Marker::IncrSyncChgPartial),
        ("IncrSyncDel", Marker::IncrSyncDel),
        ("IncrSyncEnd", Marker::IncrSyncEnd),
        ("IncrSyncRead", Marker::IncrSyncRead),
        ("IncrSyncStateBegin", Marker::IncrSyncStateBegin),
        ("IncrSyncStateEnd", Marker::IncrSyncStateEnd),
        ("IncrSyncProgressMode", Marker::IncrSyncProgressMode),
        ("IncrSyncProgressPerMsg", Marker::IncrSyncProgressPerMsg),
        ("IncrSyncMessage", Marker::IncrSyncMessage),
        ("IncrSyncGroupInfo", Marker::IncrSyncGroupInfo),
        ("FXErrorInfo", Marker::FxErrorInfo),
    ];
    assert_eq!(
        table.len(),
        expected.len(),
        "the spec table and the enum must name the same marker set: {table:?}"
    );
    for (name, marker) in expected {
        assert_eq!(
            table.get(*name),
            Some(&marker.value()),
            "marker {name} must match §2.2.4.1.4"
        );
        assert_eq!(Marker::from_u32(marker.value()), *marker);
        // A marker value is property-tag shaped: family 0x40 in the high word.
        assert_eq!(
            (marker.value() >> 24) as u8,
            0x40,
            "marker {name} must carry the 0x40 marker family"
        );
    }
    assert!(
        expected.len() >= 24,
        "the complete §2.2.4.1.4 inventory is covered"
    );

    // Every EXPLICIT pair in the table must be the code's declared pairing.
    for (start_value, end_value) in explicit_pairs {
        assert_eq!(
            Marker::from_u32(start_value).end_marker(),
            Some(Marker::from_u32(end_value)),
            "explicit pair {start_value:#010x}->{end_value:#010x} must match"
        );
    }
    // The table's StartSubFld row omits a repeated EndFolder (it spans the
    // StartTopFld row); §2.2.4.1.4 pairs both with EndFolder.
    assert_eq!(Marker::StartSubFld.end_marker(), Some(Marker::EndFolder));
    // §2.2.3.2.4: an incremental-change message is terminated by EndMessage
    // even though the §2.2.4.1.4 table lists its end marker as "None."
    assert_eq!(
        Marker::IncrSyncMessage.end_marker(),
        Some(Marker::EndMessage)
    );
    // Progress markers are the documented low-word exceptions (0x000B), and
    // IncrSyncGroupInfo is a 0x0102 group header; everything else ends 0x0003.
    assert_eq!(Marker::IncrSyncProgressMode.value() & 0xFFFF, 0x000B);
    assert_eq!(Marker::IncrSyncProgressPerMsg.value() & 0xFFFF, 0x000B);
    assert_eq!(Marker::IncrSyncGroupInfo.value() & 0xFFFF, 0x0102);
}
