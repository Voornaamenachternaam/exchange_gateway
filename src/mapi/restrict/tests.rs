use super::{
    BitMaskRelOp, Buf, CellForMatcher, DecodeError, FuzzyLevel, MAX_RESTRICTION_DEPTH, PropertyTag,
    PropertyValue, RelOp, RestrictionType, SRestriction, SizeRelOp,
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
        relop: SizeRelOp(0),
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
        fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_SUBSTRING | 0x2000),
        content_tag: tag(0x0037, 0x001F),
        property_tag: tag(0x0037, 0x001F),
        value: PropertyValue::String("WORLD".into()),
    };
    assert!(sub.matches(&row));
    let nope = SRestriction::Content {
        fuzzy_level: FuzzyLevel::from_u16(FuzzyLevel::FL_SUBSTRING | 0x2000),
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
