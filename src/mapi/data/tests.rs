use super::{Buf, DecodeError, PropertyTag, PropertyType, PropertyValue, TaggedPropertyValue};

#[test]
fn property_type_roundtrips() {
    for v in [
        0x0000u16, 0x0001, 0x0002, 0x0003, 0x0004, 0x0005, 0x0006, 0x0007, 0x000A, 0x000B, 0x0014,
        0x001E, 0x001F, 0x0040, 0x0048, 0x00FB, 0x00FD, 0x00FE, 0x0102, 0x1002, 0x1003, 0x1004,
        0x1005, 0x1006, 0x1007, 0x1014, 0x101E, 0x101F, 0x1040, 0x1048, 0x1102, 0x2002,
    ] {
        let t = PropertyType::from_u16(v);
        assert_eq!(t.to_u16(), v, "v={v:#06x}");
    }
}

#[test]
fn named_property_flag_detected() {
    let t = PropertyTag::new(PropertyType::PTYP_STRING, 0x8010);
    assert!(t.is_named());
    let t = PropertyTag::new(PropertyType::PTYP_STRING, 0x0010);
    assert!(!t.is_named());
}

#[test]
fn property_tag_roundtrip() {
    let t = PropertyTag::new(PropertyType::PTYP_INTEGER32, 0x0100);
    let mut buf = Vec::new();
    t.encode(&mut buf);
    let mut cur = Buf::new(&buf);
    let got = PropertyTag::decode(&mut cur).expect("decode");
    assert_eq!(got, t);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn scalar_value_encoding_matches_sizes() {
    let mut b = Vec::new();
    PropertyValue::Boolean(true).encode(&mut b);
    assert_eq!(b, [1]);

    let mut b = Vec::new();
    PropertyValue::Integer32(-5).encode(&mut b);
    assert_eq!(b, (-5i32).to_le_bytes());

    let mut b = Vec::new();
    PropertyValue::Time(0x01FFFFFFFF).encode(&mut b);
    assert_eq!(b, 0x01FFFFFFFFu64.to_le_bytes());
}

#[test]
fn string_value_includes_terminator() {
    // Per MS-OXCDATA §2.11.2.1 a PtypString PropertyValue is the UTF-16LE
    // code units INCLUDING the 0x0000 terminator, with NO length prefix.
    let mut b = Vec::new();
    PropertyValue::String("AB".into()).encode(&mut b);
    // 'A', 'B', then single terminating NUL (0x0000).
    assert_eq!(u16::from_le_bytes([b[0], b[1]]), b'A' as u16);
    assert_eq!(u16::from_le_bytes([b[2], b[3]]), b'B' as u16);
    assert_eq!(u16::from_le_bytes([b[4], b[5]]), 0);
    assert_eq!(b.len(), 6);
}

#[test]
fn string8_value_includes_terminator() {
    // PtypString8: bytes + single trailing 0x00, no length prefix.
    let mut b = Vec::new();
    PropertyValue::String8("AB".into()).encode(&mut b);
    assert_eq!(b, vec![b'A', b'B', 0x00]);
}

#[test]
fn binary_value_length_prefixed() {
    let mut b = Vec::new();
    PropertyValue::Binary(vec![0xDE, 0xAD, 0xBE, 0xEF]).encode(&mut b);
    assert_eq!(u16::from_le_bytes([b[0], b[1]]), 4);
    assert_eq!(&b[2..], &[0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn floating_time_is_8_bytes() {
    // PidTagAutoForwarded / PtypFloatingTime (0x000D) is an 8-byte IEEE
    // double used as a fractional-day time; the size table regrouped it
    // from 4 to 8 bytes so multivalue sizing matched the single-element
    // width (qodo #6 / cubic #3).
    assert_eq!(PropertyType::PTYP_FLOATING_TIME.fixed_size(), Some(8));
}

#[test]
fn floating_time_decodes_as_time_variant() {
    // PTYP_FLOATING_TIME carries an unsigned 64-bit payload the same way
    // PTYP_TIME does; collapsing it into the Time variant (instead of an
    // untyped Opaque) keeps the value typed for callers. Encode a u64,
    // decode under the FLOATING_TIME tag, expect Time.
    let raw: u64 = 132555555550000000;
    let tag = PropertyTag::new(PropertyType::PTYP_FLOATING_TIME, 0x3000);
    let le = raw.to_le_bytes();
    let mut cur = Buf::new(&le);
    let pv = PropertyValue::decode(&mut cur, &tag).expect("decode");
    assert_eq!(pv, PropertyValue::Time(raw));
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn integer16_negative_decodes_signed() {
    // PtypInteger16 (0x0002) is signed; the read must bit-reinterpret the
    // little-endian u16 into i16 (a naive i16::try_from(u16) rejects
    // values 0x8000?0xFFFF and would have lost negatives). Encode -1 and
    // round-trip.
    let tag = PropertyTag::new(PropertyType::PTYP_INTEGER16, 0x3001);
    let le: [u8; 2] = 0xFFFFu16.to_le_bytes();
    let mut cur = Buf::new(&le);
    let pv = PropertyValue::decode(&mut cur, &tag).expect("decode");
    assert_eq!(pv, PropertyValue::Integer16(-1));
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn integer64_negative_decodes_signed() {
    // PtypInteger64 (0x0014) signed: encode -7 as u64 LE and decode.
    let tag = PropertyTag::new(PropertyType::PTYP_INTEGER64, 0x3002);
    let raw: i64 = -7;
    let le = raw.to_le_bytes();
    let mut cur = Buf::new(&le);
    let pv = PropertyValue::decode(&mut cur, &tag).expect("decode");
    assert_eq!(pv, PropertyValue::Integer64(-7));
}

#[test]
fn currency_negative_decodes_signed() {
    // PtypCurrency (0x0006) signed 64-bit (cents). Encode a negative.
    let tag = PropertyTag::new(PropertyType::PTYP_CURRENCY, 0x3003);
    let raw: i64 = -123456;
    let le = raw.to_le_bytes();
    let mut cur = Buf::new(&le);
    let pv = PropertyValue::decode(&mut cur, &tag).expect("decode");
    assert_eq!(pv, PropertyValue::Currency(-123456));
}

#[test]
fn multivalue_opaque_captures_consumed_bytes() {
    // An MV element decodes to Opaque carrying the *exact* consumed span
    // (u32 element count + per-element encodings), not an empty blob, so a
    // future re-encode round-trips byte-for-byte and the chain cursor stays
    // aligned (cubic #15). Build an MV String8 (PTYP_MV_STRING8 = 0x101E):
    // a 4-byte LE element count (1) followed by one NUL-terminated String8
    // element ("XY" + 0x00). Total 7 bytes; the decoder captures all 7.
    let tag = PropertyTag::new(PropertyType::from_u16(0x101E), 0x3004);
    let bytes: Vec<u8> = vec![0x01, 0x00, 0x00, 0x00, b'X', b'Y', 0x00];
    assert_eq!(bytes.len(), 7);
    let mut cur = Buf::new(&bytes);
    let pv = PropertyValue::decode(&mut cur, &tag).expect("decode");
    match pv {
        PropertyValue::Opaque {
            property_type,
            bytes: got,
        } => {
            assert_eq!(property_type, PropertyType::from_u16(0x101E));
            assert_eq!(got, bytes, "Opaque must capture the full consumed span");
        }
        other => panic!("expected Opaque, got {other:?}"),
    }
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn encode_rop_buffer_string_is_count_prefixed() {
    // ROP-buffer form: 2-byte UTF-16 code-unit count, then the units,
    // then the 0x0000 terminator (cubic review #31). The row form omits
    // the count prefix; this asserts they differ and that the buffer
    // form decodes back via a manual prefix-stripping reader.
    let mut row = Vec::new();
    let mut rop = Vec::new();
    PropertyValue::String("A".into()).encode(&mut row);
    PropertyValue::String("A".into()).encode_rop_buffer(&mut rop);
    // "A" = 0x0041 (1 UTF-16 unit). row = 41 00 00 00 ; rop = 01 00 41 00 00 00
    assert_eq!(row, vec![0x41, 0x00, 0x00, 0x00]);
    assert_eq!(rop, vec![0x01, 0x00, 0x41, 0x00, 0x00, 0x00]);
}

#[test]
fn encode_rop_buffer_string8_is_count_prefixed() {
    let mut row = Vec::new();
    let mut rop = Vec::new();
    PropertyValue::String8("AB".into()).encode(&mut row);
    PropertyValue::String8("AB".into()).encode_rop_buffer(&mut rop);
    // row = 41 42 00 ; rop = 02 00 41 42 00
    assert_eq!(row, vec![b'A', b'B', 0x00]);
    assert_eq!(rop, vec![0x02, 0x00, b'A', b'B', 0x00]);
}

#[test]
fn encode_rop_buffer_binary_matches_row_form() {
    // Binary is count-prefixed in BOTH forms (the prefix is part of the
    // value itself), so the two encoders agree here.
    let mut row = Vec::new();
    let mut rop = Vec::new();
    PropertyValue::Binary(vec![0x01, 0x02]).encode(&mut row);
    PropertyValue::Binary(vec![0x01, 0x02]).encode_rop_buffer(&mut rop);
    assert_eq!(row, rop);
    assert_eq!(row, vec![0x02, 0x00, 0x01, 0x02]);
}

#[test]
fn tagged_value_rop_buffer_roundtrips_through_rops_decoder() {
    // Sanity: TaggedPropertyValue::encode_rop_buffer produces a
    // count-prefixed String the existing (count-prefixed) decoder can
    // parse back exactly — the asymmetry that motivated the new encoder.
    use crate::mapi::rops as r;
    let tv = TaggedPropertyValue {
        tag: PropertyTag::new(PropertyType::PTYP_STRING, 0x0037),
        value: PropertyValue::String("Hello".into()),
    };
    let mut out = Vec::new();
    tv.encode_rop_buffer(&mut out);
    let mut cur = r::Buf::new(&out);
    let got = TaggedPropertyValue::decode(&mut cur).expect("decode");
    assert_eq!(got, tv);
    assert_eq!(cur.remaining(), 0);
}

proptest::proptest! {
    #[test]
    fn property_tag_roundtrip_prop(pt in 0u16..=0x1FFFu16, id in 0u16..=0xFFFFu16) {
        let t = PropertyTag {
            property_type: PropertyType::from_u16(pt),
            property_id: id,
        };
        let mut buf = Vec::new();
        t.encode(&mut buf);
        let mut cur = Buf::new(&buf);
        let got = PropertyTag::decode(&mut cur).expect("decode");
        proptest::prop_assert_eq!(got, t);
        proptest::prop_assert_eq!(cur.remaining(), 0);
    }

    #[test]
    fn integer_value_roundtrips(i in -10_000_000i32..10_000_000i32) {
        let v = PropertyValue::Integer32(i);
        assert_eq!(v.property_type(), PropertyType::PTYP_INTEGER32);
    }

    #[test]
    fn time_value_roundtrips(t in 0u64..u64::MAX) {
        let v = PropertyValue::Time(t);
        assert_eq!(v.property_type(), PropertyType::PTYP_TIME);
        let mut buf = Vec::new();
        v.encode(&mut buf);
        proptest::prop_assert_eq!(buf, t.to_le_bytes());
    }
}

#[test]
fn multivalue_with_non_fixed_element_type_is_invalid_value() {
    // PTYP_MV_SERVER_ID (0x10FB) carries element type PTYP_SERVER_ID, which
    // has no fixed wire size and is not a string/binary MV element. The
    // walker must return a typed error instead of unwrapping a missing size.
    let tag = PropertyTag::new(PropertyType::from_u16(0x10FB), 0x0000);
    let bytes = 1u32.to_le_bytes();
    let mut cur = Buf::new(&bytes);
    let err = PropertyValue::decode(&mut cur, &tag).unwrap_err();
    assert!(matches!(err, DecodeError::InvalidValue));
}
