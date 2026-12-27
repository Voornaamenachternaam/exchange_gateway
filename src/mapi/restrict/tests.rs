use super::{
    BitMaskRelOp, Buf, CellForMatcher, DecodeError, FuzzyLevel, MAX_RESTRICTION_DEPTH, PropertyTag,
    PropertyValue, RelOp, RestrictionType, SRestriction, SizeRelOp, bitmask_match,
};

fn tag(id: u16, ty: u16) -> PropertyTag {
    PropertyTag::new(crate::mapi::data::PropertyType::from_u16(ty), id)
}

#[test]
fn roundtrip_exist() {
    let r = SRestriction::Exist {
        tag: tag(0x0E07, 0x0003),
    };
    let mut buf = Vec::new();
    r.encode(&mut buf);
    let mut cur = Buf::new(&buf);
    let got = SRestriction::decode(&mut cur).unwrap();
    assert_eq!(got, r);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn roundtrip_property_scalar() {
    let r = SRestriction::Property {
        relop: RelOp::EQ,
        tag: tag(0x0037, 0x001F),
        value: PropertyValue::String("hello".to_string()),
    };
    let mut buf = Vec::new();
    r.encode(&mut buf);
    let mut cur = Buf::new(&buf);
    let got = SRestriction::decode(&mut cur).unwrap();
    assert_eq!(got, r);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn roundtrip_and_or_not() {
    let r = SRestriction::And(vec![
        SRestriction::Or(vec![
            SRestriction::Exist {
                tag: tag(0x0E07, 0x0003),
            },
            SRestriction::Not(Box::new(SRestriction::Exist {
                tag: tag(0x0017, 0x0003),
            })),
        ]),
        SRestriction::Property {
            relop: RelOp::GE,
            tag: tag(0x0E08, 0x0003),
            value: PropertyValue::Integer32(100),
        },
    ]);
    let mut buf = Vec::new();
    r.encode(&mut buf);
    let mut cur = Buf::new(&buf);
    let got = SRestriction::decode(&mut cur).unwrap();
    assert_eq!(got, r);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn roundtrip_bitmask_size_count() {
    let r = SRestriction::And(vec![
        SRestriction::BitMask {
            rel_op: BitMaskRelOp::NonZero,
            tag: tag(0x0E07, 0x0003),
            mask: 0x00000001,
        },
        SRestriction::Size {
            relop: SizeRelOp(1),
            tag: tag(0x0E08, 0x0003),
            size: 2048,
        },
        SRestriction::Count { count: 5 },
    ]);
    let mut buf = Vec::new();
    r.encode(&mut buf);
    let mut cur = Buf::new(&buf);
    let got = SRestriction::decode(&mut cur).unwrap();
    assert_eq!(got, r);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn roundtrip_content_and_subrestrict_and_comment() {
    let r = SRestriction::And(vec![
        SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_SUBSTRING),
            content_tag: tag(0x0037, 0x001F),
            property_tag: tag(0x0037, 0x001F),
            value: PropertyValue::String("foo".to_string()),
        },
        SRestriction::SubRestriction {
            sub_object: 0,
            tag: tag(0x0E21, 0x0003),
            child: Box::new(SRestriction::Exist {
                // PidTagAttachDataBinary (PR_ATTACH_DATA_BIN).
                tag: tag(0x3701, 0x0102),
            }),
        },
        SRestriction::Comment {
            children: vec![SRestriction::Exist {
                tag: tag(0x3001, 0x001F),
            }],
        },
    ]);
    let mut buf = Vec::new();
    r.encode(&mut buf);
    let mut cur = Buf::new(&buf);
    let got = SRestriction::decode(&mut cur).unwrap();
    assert_eq!(got, r);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rejects_unknown_restriction_type() {
    let buf = [0xFFu8];
    let mut cur = Buf::new(&buf);
    assert_eq!(
        SRestriction::decode(&mut cur).unwrap_err(),
        DecodeError::InvalidValue
    );
}

#[test]
fn rejects_excessive_nesting_budget() {
    // Build a deeply nested NOT tree beyond the recursion budget and confirm
    // the decoder fails closed rather than recursing to overflow.
    let mut buf = Vec::new();
    let mut depth = 0u16;
    while depth <= u16::from(MAX_RESTRICTION_DEPTH) + 5 {
        buf.push(RestrictionType::Not.to_u8());
        buf.extend_from_slice(&1u16.to_le_bytes());
        depth += 1;
    }
    // Terminating leaf: an Exist arm.
    buf.push(RestrictionType::Exist.to_u8());
    buf.push(0u8);
    buf.push(0u8);
    let t = tag(0x0E07, 0x0003);
    let mut leaf = Vec::new();
    t.encode(&mut leaf);
    buf.extend_from_slice(&leaf);
    let mut cur = Buf::new(&buf);
    assert_eq!(
        SRestriction::decode(&mut cur).unwrap_err(),
        DecodeError::InvalidValue,
        "deeply nested restriction must hit the recursion budget"
    );
}

#[test]
fn rejects_truncated_and_count() {
    // And arm declaring 2 children but supplying zero bytes.
    let buf = [RestrictionType::And.to_u8(), 0x02, 0x00];
    let mut cur = Buf::new(&buf);
    assert_eq!(
        SRestriction::decode(&mut cur).unwrap_err(),
        DecodeError::Insufficient
    );
}

// ---- restriction matcher -----------------------------------------------

fn cell(tag_id: u16, ty: u16, v: PropertyValue) -> CellForMatcher {
    CellForMatcher::new(
        PropertyTag::new(crate::mapi::data::PropertyType::from_u16(ty), tag_id),
        v,
    )
}

/// A streamed attachment payload arrives as `PtypErrorCode`
/// (`NotEnoughMemory`), which is a SERIALIZATION error, not the value: a
/// `Size` restriction must treat its size as UNKNOWN rather than matching
/// the four bytes of the error code (a 10 KiB photo would satisfy
/// `Size EQ 4`).
#[test]
fn matcher_size_ignores_the_error_code_of_a_streamed_payload() {
    let row: Vec<CellForMatcher> =
        vec![cell(0x3701, 0x000A, PropertyValue::ErrorCode(0x8007_000E))];
    for relop in 0..=5u8 {
        let r = SRestriction::Size {
            relop: SizeRelOp(relop),
            tag: tag(0x3701, 0x0102),
            size: 4,
        };
        assert!(
            !r.matches(&row),
            "relop {relop} must not size-match a serialization error"
        );
    }
    // A REAL binary value still size-matches.
    let sized: Vec<CellForMatcher> = vec![cell(
        0x3701,
        0x0102,
        PropertyValue::Binary(vec![0u8; 10240]),
    )];
    let r = SRestriction::Size {
        relop: SizeRelOp(RelOp::GE.to_u8()),
        tag: tag(0x3701, 0x0102),
        size: 1024,
    };
    assert!(r.matches(&sized), "a 10 KiB payload is at least 1 KiB");
}

/// A named property (id >= 0x8000) is a DIFFERENT property from a fixed
/// `PidTag*` whose low 15 bits happen to match: the 0x8000 bit is part of
/// the id ([MS-OXPROPS] §1.3). `PidLidHasPicture` (0x8015) must never
/// answer a restriction over the unrelated 0x0015, in either direction.
#[test]
fn matcher_treats_named_and_fixed_property_ids_as_distinct() {
    let named: Vec<CellForMatcher> = vec![cell(0x8015, 0x000B, PropertyValue::Boolean(true))];
    let fixed: Vec<CellForMatcher> = vec![cell(0x0015, 0x0003, PropertyValue::Integer32(7))];
    // 0x0000 is `PtypUnspecified`, the type an `Exist` restriction carries.
    let exist_named = SRestriction::Exist {
        tag: tag(0x8015, 0x0000),
    };
    let exist_fixed = SRestriction::Exist {
        tag: tag(0x0015, 0x0000),
    };
    assert!(exist_named.matches(&named));
    assert!(!exist_named.matches(&fixed));
    assert!(exist_fixed.matches(&fixed));
    assert!(!exist_fixed.matches(&named));
    // The same exact-id rule governs Property/Content/BitMask/Size, so a
    // relational restriction cannot read a same-low-bits named cell.
    let property_named = SRestriction::Property {
        relop: RelOp::EQ,
        tag: tag(0x8015, 0x000B),
        value: PropertyValue::Boolean(false),
    };
    assert!(!property_named.matches(&named));
}

#[test]
fn matcher_exist_matches_when_cell_present_non_null() {
    // PR_SUBJECT present as a string -> Exist is true.
    let row: Vec<CellForMatcher> = vec![cell(0x0037, 0x001F, PropertyValue::String("x".into()))];
    let r = SRestriction::Exist {
        tag: tag(0x0037, 0x001F),
    };
    assert!(r.matches(&row));
    // PR_SUBJECT absent (cell for another tag only) -> false.
    let row2: Vec<CellForMatcher> = vec![cell(0x0E07, 0x0003, PropertyValue::Integer32(0))];
    assert!(!r.matches(&row2));
    // A materialised typed NULL is the row builder's ABSENT marker: the
    // union column set always carries the restriction's own tag, so the
    // tag alone must not satisfy Exist.
    let row3: Vec<CellForMatcher> = vec![cell(0x0037, 0x001F, PropertyValue::Null)];
    assert!(
        !r.matches(&row3),
        "a typed-NULL cell means the property is absent"
    );
}

#[test]
fn matcher_exist_distinguishes_shared_id_by_type() {
    // PR_ATTACH_DATA_BIN (0x3701 PtypBinary) present as a contact photo.
    let row: Vec<CellForMatcher> = vec![cell(0x3701, 0x0102, PropertyValue::Binary(vec![1, 2, 3]))];
    // An embedded-object existence query (0x3701 PtypObject) shares id
    // 0x3701 but must NOT match the binary photo.
    let obj = SRestriction::Exist {
        tag: tag(0x3701, 0x000D),
    };
    assert!(
        !obj.matches(&row),
        "PtypObject Exist must not match a PtypBinary cell"
    );
    // The matching explicit type and a type-less (PtypUnspecified) query
    // both match.
    let bin = SRestriction::Exist {
        tag: tag(0x3701, 0x0102),
    };
    assert!(bin.matches(&row));
    let any = SRestriction::Exist {
        tag: tag(0x3701, 0x0000),
    };
    assert!(any.matches(&row), "PtypUnspecified Exist matches any type");
}

#[test]
fn matcher_exist_treats_string_and_string8_as_the_same_property() {
    // PR_ATTACH_LONG_FILENAME projected as PtypString8 (SetColumns chose
    // ANSI). An Exist testing the SAME property as PtypString must match:
    // the projected column TYPE must not decide existence.
    let row: Vec<CellForMatcher> = vec![cell(
        0x3704,
        0x001E,
        PropertyValue::String8("ContactPicture.jpg".into()),
    )];
    let uni = SRestriction::Exist {
        tag: tag(0x3704, 0x001F),
    };
    assert!(
        uni.matches(&row),
        "PtypString Exist must match a PtypString8 cell"
    );
    // And the reverse: a Unicode cell answers a PtypString8 Exist.
    let row_uni: Vec<CellForMatcher> =
        vec![cell(0x3704, 0x001F, PropertyValue::String("x".into()))];
    let ansi = SRestriction::Exist {
        tag: tag(0x3704, 0x001E),
    };
    assert!(
        ansi.matches(&row_uni),
        "PtypString8 Exist must match a PtypString cell"
    );
    // A different shared-id type is still distinct.
    assert!(
        !tag(0x3704, 0x0003).exist_compatible(&tag(0x3704, 0x001F)),
        "a non-string type is not interchangeable with a string"
    );
}

#[test]
fn matcher_property_relop_int32() {
    // PR_MESSAGE_SIZE >= 100 and < 50 (the latter false).
    let row: Vec<CellForMatcher> = vec![cell(0x0E08, 0x0003, PropertyValue::Integer32(200))];
    let ge = SRestriction::Property {
        relop: RelOp::GE,
        tag: tag(0x0E08, 0x0003),
        value: PropertyValue::Integer32(100),
    };
    let lt = SRestriction::Property {
        relop: RelOp::LT,
        tag: tag(0x0E08, 0x0003),
        value: PropertyValue::Integer32(50),
    };
    assert!(ge.matches(&row));
    assert!(!lt.matches(&row));
}

#[test]
fn matcher_content_case_insensitive_substring() {
    // Substring content on PR_SUBJECT ignoring case.
    let row: Vec<CellForMatcher> = vec![cell(
        0x0037,
        0x001F,
        PropertyValue::String("Hello World".into()),
    )];
    let sub = SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_SUBSTRING, FuzzyLevel::FL_IGNORECASE),
        content_tag: tag(0x0037, 0x001F),
        property_tag: tag(0x0037, 0x001F),
        value: PropertyValue::String("WORLD".into()),
    };
    assert!(sub.matches(&row));
    let nope = SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_SUBSTRING, FuzzyLevel::FL_IGNORECASE),
        content_tag: tag(0x0037, 0x001F),
        property_tag: tag(0x0037, 0x001F),
        value: PropertyValue::String("missing".into()),
    };
    assert!(!nope.matches(&row));
}

#[test]
fn matcher_bitmask_and_and_or_not() {
    // PR_MESSAGE_FLAGS & 0x00000010 (MSGFLAG_UNREAD bit).
    let unread_row: Vec<CellForMatcher> =
        vec![cell(0x0E07, 0x0003, PropertyValue::Integer32(0x10))];
    let read_row: Vec<CellForMatcher> = vec![cell(0x0E07, 0x0003, PropertyValue::Integer32(0))];
    let unread_bmr = SRestriction::BitMask {
        rel_op: BitMaskRelOp::NonZero,
        tag: tag(0x0E07, 0x0003),
        mask: 0x00000010,
    };
    assert!(unread_bmr.matches(&unread_row));
    assert!(!unread_bmr.matches(&read_row));
    // AND(OR(unread, big), NOT(read)) with a row that is unread+small.
    let small_unread: Vec<CellForMatcher> =
        vec![cell(0x0E07, 0x0003, PropertyValue::Integer32(0x10))];
    let big = SRestriction::Property {
        relop: RelOp::GE,
        tag: tag(0x0E08, 0x0003),
        value: PropertyValue::Integer32(10_000),
    };
    let and = SRestriction::And(vec![
        SRestriction::Or(vec![unread_bmr.clone(), big]),
        SRestriction::Not(Box::new(unread_bmr.clone())),
    ]);
    // unread OR big = true; NOT unread = false -> AND false.
    assert!(!and.matches(&small_unread));
}

/// [MS-OXCDATA] §2.12.3.3: the RelOp wire values are
/// LT=0, LE=1, GT=2, GE=3, EQ=4, NE=5.
#[test]
fn relop_values_match_the_spec_table() {
    assert_eq!(RelOp::LT.to_u8(), 0x00);
    assert_eq!(RelOp::LE.to_u8(), 0x01);
    assert_eq!(RelOp::GT.to_u8(), 0x02);
    assert_eq!(RelOp::GE.to_u8(), 0x03);
    assert_eq!(RelOp::EQ.to_u8(), 0x04);
    assert_eq!(RelOp::NE.to_u8(), 0x05);
}

/// The PropertyRestriction wire is `RestrictType(1 byte, value 0x04) · RelOp ·
/// PropTag · TaggedValue(PropTag · Value)` ([MS-OXCDATA] §2.12.5.1). The second tag
/// is mandatory: omitting it makes the client's next field parse as a tag.
#[test]
fn property_restriction_wire_carries_the_tagged_value_tag() {
    let r = SRestriction::Property {
        relop: RelOp::EQ,
        tag: tag(0x0017, 0x0003),
        value: PropertyValue::Integer32(5),
    };
    let mut buf = Vec::new();
    r.encode(&mut buf);
    assert_eq!(
        buf,
        vec![
            0x04, // resProperty
            0x04, // RelOp = EQ
            0x03, 0x00, 0x17, 0x00, // PropTag PtypInteger32 0x0017
            0x03, 0x00, 0x17, 0x00, // TaggedValue tag
            0x05, 0x00, 0x00, 0x00, // value 5
        ]
    );
}

/// The ContentRestriction wire carries FuzzyLevelLow AND FuzzyLevelHigh
/// before the two tags ([MS-OXCDATA] §2.12.4.2).
#[test]
fn content_restriction_reads_both_fuzzy_words() {
    let r = SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_PREFIX, FuzzyLevel::FL_IGNORECASE),
        content_tag: tag(0x0037, 0x001F),
        property_tag: tag(0x0037, 0x001F),
        value: PropertyValue::String("foo".to_string()),
    };
    let mut buf = Vec::new();
    r.encode(&mut buf);
    assert_eq!(&buf[0..3], &[0x03, 0x02, 0x00]); // resContent, low=FL_PREFIX
    assert_eq!(&buf[3..5], &[0x01, 0x00]); // high=FL_IGNORECASE
    let mut cur = Buf::new(&buf);
    let got = SRestriction::decode(&mut cur).unwrap();
    assert_eq!(got, r);
    assert_eq!(cur.remaining(), 0);
}

/// [MS-OXCDATA] §2.12.4.1: `FuzzyLevelLow` applies to BINARY properties too
/// ("applies to both binary and string properties"), so a Content restriction
/// over a binary column compares bytes — equality, prefix, substring. Before
/// this, every Binary/Binary pair fell through to "no match".
#[test]
fn content_restriction_matches_binary_values() {
    let binary_tag = tag(0x3701, 0x0102); // PR_ATTACH_DATA_BIN
    let cases = [
        (FuzzyLevel::FL_FULLSTRING, b"abcd".as_slice(), true),
        (FuzzyLevel::FL_FULLSTRING, b"abc".as_slice(), false),
        (FuzzyLevel::FL_FULLSTRING, b"".as_slice(), false),
        (FuzzyLevel::FL_PREFIX, b"ab".as_slice(), true),
        (FuzzyLevel::FL_PREFIX, b"bc".as_slice(), false),
        (FuzzyLevel::FL_PREFIX, b"abcdef".as_slice(), false),
        (FuzzyLevel::FL_SUBSTRING, b"bc".as_slice(), true),
        (FuzzyLevel::FL_SUBSTRING, b"abcd".as_slice(), true),
        (FuzzyLevel::FL_SUBSTRING, b"".as_slice(), true),
        (FuzzyLevel::FL_SUBSTRING, b"ae".as_slice(), false),
        (FuzzyLevel::FL_SUBSTRING, b"abcdef".as_slice(), false),
    ];
    let row: Vec<CellForMatcher> = vec![cell(
        0x3701,
        0x0102,
        PropertyValue::Binary(b"abcd".to_vec()),
    )];
    for (low, needle, expected) in cases {
        let r = SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_wire(low, 0),
            content_tag: binary_tag,
            property_tag: binary_tag,
            value: PropertyValue::Binary(needle.to_vec()),
        };
        assert_eq!(
            r.matches(&row),
            expected,
            "low={low:#06x} needle={needle:?}"
        );
    }
}

/// A Content restriction mixes PtypString and PtypString8 freely (the row cell
/// and the restriction value need not share an encoding), and the LEFT operand
/// is always the row cell: a PREFIX match must test "row starts with value",
/// never the reverse.
#[test]
fn mixed_string_encodings_keep_the_operand_order() {
    let value_tag = tag(0x0037, 0x001F); // PtypString
    let prefix = |row_value: PropertyValue, needle: &str| {
        let row: Vec<CellForMatcher> = vec![cell(0x0037, 0x001E, row_value)];
        SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_PREFIX, 0),
            content_tag: value_tag,
            property_tag: value_tag,
            value: PropertyValue::String(needle.to_string()),
        }
        .matches(&row)
    };
    // Row is String8, the restriction value is String.
    assert!(prefix(PropertyValue::String8("abc".to_string()), "ab"));
    assert!(!prefix(PropertyValue::String8("ab".to_string()), "abc"));
    // Row is String, the restriction value is String8.
    let row: Vec<CellForMatcher> = vec![cell(
        0x0037,
        0x001F,
        PropertyValue::String("abc".to_string()),
    )];
    let r = SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_PREFIX, 0),
        content_tag: value_tag,
        property_tag: value_tag,
        value: PropertyValue::String8("ab".to_string()),
    };
    assert!(r.matches(&row));
}

/// The binary SUBSTRING match must handle self-overlap, near-miss, and
/// longer-needle-than-haystack shapes correctly.
#[test]
fn binary_substring_scan_handles_overlaps_and_misses() {
    let binary_tag = tag(0x3701, 0x0102);
    let contains = |haystack: &[u8], needle: &[u8]| {
        let row: Vec<CellForMatcher> = vec![cell(
            0x3701,
            0x0102,
            PropertyValue::Binary(haystack.to_vec()),
        )];
        SRestriction::Content {
            fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_SUBSTRING, 0),
            content_tag: binary_tag,
            property_tag: binary_tag,
            value: PropertyValue::Binary(needle.to_vec()),
        }
        .matches(&row)
    };
    assert!(contains(b"aaaaab", b"aaab"));
    assert!(contains(b"abcabcabd", b"abcabd"));
    assert!(contains(b"ababac", b"abac"));
    assert!(!contains(b"abcabcabc", b"abcabd"));
    assert!(!contains(b"a", b"aa"));
    assert!(contains(b"aa", b"aa"));
}

/// The matcher must honour the spec's RelOp order (0=LT … 5=NE), not the
/// historical GE/GT/EQ/NE/LE/LT table.
#[test]
fn matcher_relop_order_matches_the_spec() {
    let row: Vec<CellForMatcher> = vec![cell(0x0E08, 0x0003, PropertyValue::Integer32(10))];
    let cases = [
        (RelOp::LT, 20, true),
        (RelOp::LT, 10, false),
        (RelOp::LE, 10, true),
        (RelOp::LE, 9, false),
        (RelOp::GT, 9, true),
        (RelOp::GT, 10, false),
        (RelOp::GE, 10, true),
        (RelOp::GE, 11, false),
        (RelOp::EQ, 10, true),
        (RelOp::EQ, 11, false),
        (RelOp::NE, 11, true),
        (RelOp::NE, 10, false),
    ];
    for (relop, value, expected) in cases {
        let r = SRestriction::Property {
            relop,
            tag: tag(0x0E08, 0x0003),
            value: PropertyValue::Integer32(value),
        };
        assert_eq!(r.matches(&row), expected, "relop={relop:?} value={value}");
    }
}

/// SizeRestriction uses the same RelOp order (§2.12.3.7.1).
#[test]
fn size_relop_order_matches_the_spec() {
    let row: Vec<CellForMatcher> = vec![cell(0x0E08, 0x0003, PropertyValue::Integer32(10))];
    let wire_size = 4u32; // PtypInteger32
    let cases = [
        (SizeRelOp(0), wire_size + 1, true), // LT
        (SizeRelOp(0), wire_size, false),    // LT
        (SizeRelOp(1), wire_size, true),     // LE
        (SizeRelOp(2), wire_size - 1, true), // GT
        (SizeRelOp(2), wire_size, false),    // GT
        (SizeRelOp(3), wire_size, true),     // GE
        (SizeRelOp(4), wire_size, true),     // EQ
        (SizeRelOp(5), wire_size + 1, true), // NE
    ];
    for (relop, size, expected) in cases {
        let r = SRestriction::Size {
            relop,
            tag: tag(0x0E08, 0x0003),
            size,
        };
        assert_eq!(
            r.matches(&row),
            expected,
            "size relop={relop:?} size={size}"
        );
    }
}

/// [MS-OXCROPS] §2.2.4.5.1: `UseUnicode` selects PtypString vs PtypString8 for
/// the returned `RestrictionData`. The re-encoder must rewrite BOTH the
/// property tag type and the value encoding, so a Unicode-captured criteria
/// answered with `UseUnicode=0` is a well-formed ASCII restriction.
#[test]
fn encode_in_encoding_rewrites_string_tags_and_values() {
    let r = SRestriction::Property {
        relop: RelOp::EQ,
        tag: tag(0x0037, 0x001F), // PR_SUBJECT, PtypString
        value: PropertyValue::String("A".to_string()),
    };

    let mut unicode = Vec::new();
    r.encode_in_encoding(&mut unicode, true).expect("encode");
    // RestrictionType(1) RelOp(1) Tag(4): the tag starts at index 2.
    assert_eq!(&unicode[2..6], &[0x1F, 0x00, 0x37, 0x00]);
    assert_eq!(unicode.last().copied(), Some(0));

    let mut ascii = Vec::new();
    r.encode_in_encoding(&mut ascii, false).expect("encode");
    // RestrictionType(1) RelOp(1) Tag(4): the tag type is PtypString8 (0x1E).
    assert_eq!(&ascii[2..6], &[0x1E, 0x00, 0x37, 0x00]);
    // The TaggedValue repeats the tag with the same PtypString8 type.
    assert_eq!(&ascii[6..10], &[0x1E, 0x00, 0x37, 0x00]);
    // Value: PtypString8 is NUL-terminated with NO length prefix
    // ([MS-OXCDATA] §2.11.2.1), so the bytes are just 'A', NUL.
    assert_eq!(&ascii[10..], &[b'A', 0x00]);

    // Decoding the ASCII form and re-encoding as Unicode restores the original.
    let mut cur = Buf::new(&ascii);
    let decoded = SRestriction::decode(&mut cur).expect("ascii restriction");
    let mut back = Vec::new();
    decoded.encode_in_encoding(&mut back, true).expect("encode");
    assert_eq!(back, unicode);
}

/// [MS-OXCROPS] §2.2.4.5.1: `UseUnicode = 0` requires ASCII strings. A
/// Unicode predicate that is not ASCII cannot be represented, so the
/// re-encoder must refuse it instead of emitting UTF-8 bytes labelled as ASCII.
#[test]
fn encode_in_encoding_rejects_non_ascii_when_ascii_is_requested() {
    let r = SRestriction::Property {
        relop: RelOp::EQ,
        tag: tag(0x0037, 0x001F),
        value: PropertyValue::String("caf\u{e9}".to_string()),
    };
    let mut out = Vec::new();
    assert!(r.encode_in_encoding(&mut out, false).is_err());
    assert!(out.is_empty(), "nothing is emitted on refusal");
    // The Unicode form still round-trips.
    let mut unicode = Vec::new();
    assert!(r.encode_in_encoding(&mut unicode, true).is_ok());
}

/// [MS-OXCDATA] §2.12.5.1: only the TaggedValue tag's TYPE is used, and it
/// MUST equal the outer type with the MultivalueFlag masked off. A PtypString
/// (0x001F) outer tag beside a PtypString8 (0x001E) TaggedValue used to be
/// accepted, then re-encoded as PtypString + PtypString + string bytes.
#[test]
fn property_restriction_rejects_a_mismatched_tagged_value() {
    let mut buf = vec![
        0x04, // resProperty
        0x04, // RelOp = EQ
    ];
    tag(0x0037, 0x001F).encode(&mut buf); // outer PtypString (0x001F)
    tag(0x0037, 0x001E).encode(&mut buf); // inner PtypString8 (0x001E)
    let mut cur = Buf::new(&buf);
    assert_eq!(
        SRestriction::decode(&mut cur),
        Err(DecodeError::InvalidValue)
    );
}

/// A multivalue outer tag (0x1003) with the scalar base as its TaggedValue
/// (0x0003) is legal; the encoder must write the SCALAR tag, not repeat the
/// multivalue one (which made the client read an array count as the value).
#[test]
fn multivalue_property_encodes_the_scalar_tagged_value_tag() {
    let r = SRestriction::Property {
        relop: RelOp::EQ,
        tag: tag(0x0037, 0x1003),
        value: PropertyValue::Integer32(5),
    };
    let mut buf = Vec::new();
    r.encode(&mut buf);
    assert_eq!(&buf[2..6], &[0x03, 0x10, 0x37, 0x00], "outer stays 0x1003");
    assert_eq!(&buf[6..10], &[0x03, 0x00, 0x37, 0x00], "inner is scalar");
    let mut cur = Buf::new(&buf);
    assert_eq!(SRestriction::decode(&mut cur), Ok(r));
}

/// [MS-OXCDATA] §2.12.5.1: a MULTI-VALUED TaggedValue is not a supported
/// operand. Accepting it left the array count where the scalar value begins, so
/// the client read the count as the value and never consumed the elements.
#[test]
fn property_restriction_rejects_a_multivalued_tagged_value() {
    let mut buf = vec![
        0x04, // resProperty
        0x04, // RelOp = EQ
    ];
    tag(0x0037, 0x1003).encode(&mut buf); // outer PtypInteger32 | MV
    tag(0x0037, 0x1003).encode(&mut buf); // inner multivalue (unsupported)
    let mut cur = Buf::new(&buf);
    assert_eq!(
        SRestriction::decode(&mut cur),
        Err(DecodeError::InvalidValue)
    );
}

/// `encode_in_encoding` must convert a MULTIVALUE string tag too, preserving
/// the 0x1000 flag; converting only the scalar form left an 0x101E outer tag
/// beside a Unicode value.
#[test]
fn multivalue_string_tag_switches_encoding_without_dropping_the_flag() {
    let r = SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_SUBSTRING),
        content_tag: tag(0x0037, 0x101E),
        property_tag: tag(0x0037, 0x001E),
        value: PropertyValue::String8("foo".to_string()),
    };
    let mut buf = Vec::new();
    r.encode_in_encoding(&mut buf, true).expect("encode");
    let mut cur = Buf::new(&buf);
    let got = SRestriction::decode(&mut cur).expect("decode");
    match got {
        SRestriction::Content {
            content_tag,
            property_tag,
            value,
            ..
        } => {
            assert_eq!(content_tag.property_type.to_u16(), 0x101F);
            assert_eq!(property_tag.property_type.to_u16(), 0x001F);
            assert_eq!(value, PropertyValue::String("foo".to_string()));
        }
        other => panic!("expected Content, got {other:?}"),
    }
}

/// [MS-OXCDATA] §2.12.4.1: `FuzzyLevelLow` is an enum (FULLSTRING=0,
/// SUBSTRING=1, PREFIX=2). An undefined value must be REJECTED at decode,
/// never silently treated as FULLSTRING (which would select a different set
/// than the client asked for).
#[test]
fn content_restriction_rejects_an_undefined_fuzzy_low_word() {
    let r = SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_wire(FuzzyLevel::FL_FULLSTRING, 0),
        content_tag: tag(0x0037, 0x001F),
        property_tag: tag(0x0037, 0x001F),
        value: PropertyValue::String("x".to_string()),
    };
    let mut buf = Vec::new();
    r.encode(&mut buf);
    // The low FuzzyLevel word is bytes 1..3 (resContent is byte 0).
    buf[1] = 4;
    buf[2] = 0;
    let mut cur = Buf::new(&buf);
    assert!(
        matches!(
            SRestriction::decode(&mut cur),
            Err(DecodeError::InvalidValue)
        ),
        "an undefined FuzzyLevelLow must be a decode error"
    );
}

/// [MS-OXCDATA] §2.12.5.1: a Property restriction compares the ROW cell (the
/// LEFT operand) to the restriction value (the RIGHT). When the row cell is
/// PtypString8 and the value PtypString, `LT` must mean "cell < value", never
/// the reverse (a combined match arm swapped the operands for LT/LE/GT/GE).
#[test]
fn property_restriction_lt_keeps_the_row_on_the_left_for_string8() {
    let value_tag = tag(0x0037, 0x001F);
    let lt = |row_value: PropertyValue, needle: &str| {
        let row: Vec<CellForMatcher> = vec![cell(0x0037, 0x001E, row_value)];
        SRestriction::Property {
            relop: RelOp::LT,
            tag: value_tag,
            value: PropertyValue::String(needle.to_string()),
        }
        .matches(&row)
    };
    assert!(lt(PropertyValue::String8("a".into()), "b"), "a < b");
    assert!(
        !lt(PropertyValue::String8("b".into()), "a"),
        "b < a is false"
    );
    assert!(lt(PropertyValue::String("a".into()), "b"), "String a < b");
}

/// [MS-OXCDATA] §2.12.5.1 forbids the `MV_INSTANCE` (0x2000) marker on either
/// tag of a Property restriction. Two `0x2003` tags (base Integer32) are
/// otherwise "compatible" (the compat check masks only the 0x1000 MV_FLAG), so
/// the 0x2000 guard must reject them explicitly rather than let the value
/// decoder consume an array as an Opaque scalar.
#[test]
fn property_restriction_rejects_mv_instance_tag() {
    let mut buf = Vec::new();
    buf.push(0x04); // RestrictionType::Property
    buf.push(0x04); // RelOp::EQ
    // outer tag: type 0x2003 (Integer32 | MV_INSTANCE), id 0x0037
    buf.extend_from_slice(&0x2003u16.to_le_bytes());
    buf.extend_from_slice(&0x0037u16.to_le_bytes());
    // inner (TaggedValue) tag: type 0x2003, id 0x0037
    buf.extend_from_slice(&0x2003u16.to_le_bytes());
    buf.extend_from_slice(&0x0037u16.to_le_bytes());
    buf.extend_from_slice(&4i32.to_le_bytes());
    let mut cur = Buf::new(&buf);
    assert!(
        matches!(
            SRestriction::decode(&mut cur),
            Err(DecodeError::InvalidValue)
        ),
        "an MV_INSTANCE (0x2000) tag must be a decode error"
    );
}

#[test]
fn bitmask_match_sign_extends_integer16() {
    // `-1i16 as u32` is 0xFFFF_FFFF, so a high mask bit must match.
    assert!(bitmask_match(
        BitMaskRelOp::NonZero,
        &PropertyValue::Integer16(-1),
        0x0001_0000
    ));
    assert!(!bitmask_match(
        BitMaskRelOp::NonZero,
        &PropertyValue::Integer16(0x00FF),
        0x0001_0000
    ));
}
