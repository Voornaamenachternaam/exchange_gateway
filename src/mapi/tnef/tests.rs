use super::{
    Cur, Dtr, NamedPropSpec, TNEF_SIGNATURE, TNEF_VERSION_DATA, TnefAddress, TnefAttachment,
    TnefError, TnefMessage, TnefProperty, TnefPropertyValue, build, checksum,
    meeting_property_guid, parse, read_attr_body_after_id, read_one_mv_element,
    tnef_correlation_property,
};

fn sample_message() -> TnefMessage {
    TnefMessage {
        message_class: "IPM.Note".to_string(),
        subject: "Hello".to_string(),
        body: Some("hello world".to_string()),
        sender: Some(TnefAddress {
            display_name: "Alice".to_string(),
            address_type: "SMTP".to_string(),
            email: "alice@example.com".to_string(),
        }),
        priority: Some(2),
        attachments: vec![TnefAttachment {
            filename: "file.bin".to_string(),
            transport_filename: "file.bin".to_string(),
            render_position: -1,
            data: vec![0xDE, 0xAD, 0xBE, 0xEF],
            props: Vec::new(),
        }],
        ..Default::default()
    }
}

#[test]
fn round_trip_core_attributes() {
    let msg = sample_message();
    let bytes = build(&msg);
    // The stream must open with the TNEF signature.
    assert_eq!(&bytes[..4], &TNEF_SIGNATURE.to_le_bytes());
    let parsed = parse(&bytes).expect("round-trip parse");
    assert_eq!(parsed.message_class, "IPM.Note");
    assert_eq!(parsed.subject, "Hello");
    assert_eq!(parsed.body.as_deref(), Some("hello world"));
    assert_eq!(parsed.priority, Some(2));
    let from = parsed.sender.expect("sender round-trips");
    assert_eq!(from.display_name, "Alice");
    assert_eq!(from.email, "alice@example.com");
    // Attachment round-trips its binary payload + filename.
    assert_eq!(parsed.attachments.len(), 1);
    assert_eq!(parsed.attachments[0].filename, "file.bin");
    assert_eq!(parsed.attachments[0].data, vec![0xDE, 0xAD, 0xBE, 0xEF]);
}

#[test]
fn oversized_att_from_fields_stay_in_sync() {
    // The TRP header carries 16-bit field lengths; a display name above
    // 65535 bytes must be truncated to the header budget so the email field
    // that follows is not mis-sliced (CodeAnt length-header-desync finding).
    let email = "alice@example.com".to_string();
    let mut msg = sample_message();
    msg.sender = Some(TnefAddress {
        display_name: "D".repeat(70_000),
        address_type: "SMTP".to_string(),
        email: email.clone(),
    });
    let bytes = build(&msg);
    let parsed = parse(&bytes).expect("oversized attFrom still parses");
    let from = parsed.sender.expect("sender present");
    assert_eq!(from.email, email, "email field must not be shifted");
    assert!(from.display_name.chars().count() <= 65_519);
    assert_eq!(parsed.subject, "Hello");
    assert_eq!(parsed.body.as_deref(), Some("hello world"));
}

#[test]
fn rejects_bad_signature() {
    let mut bytes = build(&sample_message());
    bytes[0] = 0x00;
    assert!(parse(&bytes).is_err());
}

#[test]
fn rejects_truncated_stream() {
    let bytes = build(&sample_message());
    let truncated = &bytes[..bytes.len() / 2];
    assert!(parse(truncated).is_err());
}

#[test]
fn checksum_is_modulo_65536() {
    // 258 bytes of 0xFF sum to 258 * 255 = 65790, which wraps the mod-65536
    // checksum to 254 — exercising the actual modulo (a sum ≤ 65535 would
    // not, so this proves the `& 0xFFFF` mask is non-trivial).
    let data = vec![0xFFu8; 258];
    assert_eq!(super::checksum(&data), (258 * 255 % 65536) as u16);
    assert_eq!(258 * 255 % 65536, 254);
}

#[test]
fn named_string_property_round_trips() {
    let guid = meeting_property_guid();
    let prop = TnefProperty {
        tag: crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING,
            0x8003,
        ),
        named: Some(NamedPropSpec::String {
            guid,
            name: "voting".to_string(),
        }),
        value: TnefPropertyValue::String("yes".to_string()),
    };
    let msg = TnefMessage {
        props: vec![prop.clone()],
        ..Default::default()
    };
    let parsed = parse(&build(&msg)).expect("named-prop round-trip");
    let got = parsed
        .props
        .first()
        .expect("encapsulated prop survives the round trip");
    assert!(got.named.is_some());
    assert_eq!(got.value, prop.value);
}

#[test]
fn integer_and_binary_props_round_trip() {
    let props = vec![
        TnefProperty {
            tag: crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_INTEGER32,
                0x0017, // PR_IMPORTANCE
            ),
            named: None,
            value: TnefPropertyValue::Integer32(2),
        },
        TnefProperty {
            tag: crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_BINARY,
                0x007F,
            ),
            named: None,
            value: TnefPropertyValue::Binary(vec![0x01, 0x02, 0x03]),
        },
    ];
    let msg = TnefMessage {
        props: props.clone(),
        ..Default::default()
    };
    let parsed = parse(&build(&msg)).expect("scalar round-trip");
    assert_eq!(parsed.props[0].value, props[0].value);
    assert_eq!(parsed.props[1].value, props[1].value);
}

#[test]
fn correlation_property_carries_value() {
    let p = tnef_correlation_property(&[0xAB, 0xCD]);
    assert!(matches!(p.value, TnefPropertyValue::Binary(_)));
    if let TnefPropertyValue::Binary(b) = &p.value {
        assert_eq!(b, &vec![0xAB, 0xCD]);
    }
}

#[test]
fn empty_message_still_valid_stream() {
    let bytes = build(&TnefMessage::default());
    assert!(parse(&bytes).is_ok());
}

#[test]
fn dtr_round_trips() {
    let dt = Dtr {
        year: 2025,
        month: 1,
        day: 2,
        hour: 3,
        minute: 4,
        second: 5,
        day_of_week: 1,
    };
    let msg = TnefMessage {
        date_sent: Some(dt),
        ..Default::default()
    };
    let parsed = parse(&build(&msg)).expect("dtr round-trip");
    assert_eq!(parsed.date_sent, Some(dt));
}

#[test]
fn signature_and_version_match_spec_wire_bytes() {
    // [MS-OXTNEF] section 2.1.3.2/2.1.3.3.1: signature is the 4-byte LE
    // value 0x223E9F78 (bytes 78 9F 3E 22) and attTnefVersion data is
    // 00 00 01 00. Round-trip tests do NOT catch a wrong constant (build
    // and parse both reference it), so assert the on-the-wire bytes.
    let bytes = build(&TnefMessage::default());
    assert_eq!(&bytes[..4], &[0x78, 0x9F, 0x3E, 0x22], "TNEF signature");
    assert_eq!(TNEF_SIGNATURE, 0x223E_9F78);
    assert_eq!(TNEF_VERSION_DATA, [0x00, 0x00, 0x01, 0x00]);
}

#[test]
fn reader_rejects_non_canonical_version_data() {
    // The reader MUST reject attTnefVersion data other than 00 00 01 00.
    let mut bytes = build(&TnefMessage::default());
    // Layout: signature(4) + legacy_key(2) + [lvl(1)+id(4)+len(4)+data(4)+
    // checksum(2)] for attTnefVersion. The 4 data bytes + trailing 16-bit
    // checksum are patched together so the patched packet's checksum still
    // validates and the parser reaches the version-data comparison
    // (otherwise it would fail earlier with BadChecksum).
    let off = 4 + 2 + 1 + 4 + 4;
    assert_eq!(&bytes[off..off + 4], &[0x00, 0x00, 0x01, 0x00]);
    bytes[off + 3] = 0x02;
    let calc = checksum(&bytes[off..off + 4]);
    bytes[off + 4] = (calc & 0xFF) as u8;
    bytes[off + 5] = ((calc >> 8) & 0xFF) as u8;
    let err = parse(&bytes).expect_err("non-canonical version rejected");
    assert!(matches!(err, TnefError::BadVersion), "{err:?}");
}

#[test]
fn boolean_scalar_round_trips_and_keeps_alignment() {
    // [MS-OXTNEF] encodes a Boolean scalar as a 2-byte WORD padded to 4
    // bytes. A following second property in the SAME message-props list
    // asserts the reader consumed all 4 bytes — proving alignment is not
    // off-by-2 (the old 1-byte reader misaligned every Boolean).
    let props = vec![
        TnefProperty {
            tag: crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_BOOLEAN,
                0x0FFF, // arbitrary 0x000B-typed prop id for the alignment test
            ),
            named: None,
            value: TnefPropertyValue::Boolean(true),
        },
        TnefProperty {
            tag: crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_INTEGER32,
                0x0017, // PR_IMPORTANCE
            ),
            named: None,
            value: TnefPropertyValue::Integer32(5),
        },
    ];
    let msg = TnefMessage {
        props,
        ..Default::default()
    };
    let parsed = parse(&build(&msg)).expect("boolean+int round-trip");
    assert_eq!(parsed.props.len(), 2);
    assert_eq!(parsed.props[0].value, TnefPropertyValue::Boolean(true));
    assert_eq!(parsed.props[1].value, TnefPropertyValue::Integer32(5));
}

#[test]
fn mv_binary_property_round_trips() {
    // MV_BINARY (0x1102): the element type MUST be 0x0102 after stripping
    // the 0x1000 MV flag (`ptype & 0x0FFF`), and the variable elements
    // must round-trip with EXACTLY ONE per-element size prefix each (no
    // double-prefix on re-encode). Two unequal payloads exercise framing.
    use crate::mapi::data::{PropertyTag, PropertyType};
    let props = vec![TnefProperty {
        tag: PropertyTag::new(PropertyType(0x1102), 0x1004),
        named: None,
        value: TnefPropertyValue::Multi {
            element_type: 0x0102,
            elements: vec![vec![0xAA, 0xBB], vec![0x01, 0x02, 0x03, 0x04]],
        },
    }];
    let msg = TnefMessage {
        props,
        ..Default::default()
    };
    let built = build(&msg);
    let parsed = parse(&built).expect("MV_BINARY round-trip");
    assert_eq!(parsed.props.len(), 1);
    match &parsed.props[0].value {
        TnefPropertyValue::Multi {
            element_type,
            elements,
        } => {
            assert_eq!(*element_type, 0x0102, "MV flag stripped to base type");
            assert_eq!(elements.len(), 2);
            assert_eq!(elements[0], vec![0xAA, 0xBB]);
            assert_eq!(elements[1], vec![0x01, 0x02, 0x03, 0x04]);
        }
        other => panic!("expected Multi, got {other:?}"),
    }
}

#[test]
fn attachment_render_position_round_trips() {
    // ATTACH_REND_DATA decoding preserves a nonzero AttachPosition so a
    // parse->build round-trip does not reset placement to 0.
    let att = TnefAttachment {
        filename: "img.png".to_string(),
        transport_filename: "img.png".to_string(),
        render_position: 12345,
        data: vec![0x01, 0x02, 0x03],
        props: Vec::new(),
    };
    let msg = TnefMessage {
        attachments: vec![att],
        ..Default::default()
    };
    let parsed = parse(&build(&msg)).expect("rend-data round-trip");
    assert_eq!(parsed.attachments.len(), 1);
    assert_eq!(parsed.attachments[0].render_position, 12345);
}

#[test]
fn cp1252_string_attribute_round_trips_without_mojibake() {
    // Non-ASCII attribute strings are emitted as Windows-1252 (the header
    // advertises code page 1252); a round-trip preserves the glyphs that
    // 1252 can represent so Outlook does not display mojibake.
    let subject = "Café — student € rate"; // contains é, em-dash, euro
    let msg = TnefMessage {
        subject: subject.to_string(),
        ..Default::default()
    };
    let bytes = build(&msg);
    // Subject is an ANSI string attribute (Windows-1252 bytes). The string
    // 'é' is 0xE9 in 1252, '€' is 0x80, em-dash is 0x97 — NOT their UTF-8
    // multibyte forms.
    assert!(
        bytes
            .windows(subject.len().min(8))
            .any(|w| w.contains(&0xE9))
    );
    assert!(bytes.contains(&0x80), "euro sign encoded as 0x80");
    assert!(bytes.contains(&0x97), "em-dash encoded as 0x97");
    let parsed = parse(&bytes).expect("cp1252 subject round-trip");
    assert_eq!(parsed.subject, subject);
}

#[test]
fn meeting_property_guid_is_psetid_meeting() {
    // The named-property namespace for meeting/voting props must be the
    // canonical PSETID_Meeting GUID {6ED8DA90-450B-101B-98DA-00AA003F1305}.
    let g = meeting_property_guid();
    assert_eq!(
        g,
        [
            0x90, 0xda, 0xd8, 0x6e, 0x0b, 0x45, 0x1b, 0x10, 0x98, 0xda, 0x00, 0xaa, 0x00, 0x3f,
            0x13, 0x05
        ]
    );
}

#[test]
fn mv_element_with_unsupported_type_is_rejected() {
    // PTYP_SERVER_ID has no fixed size and is not a string/binary MV
    // element; the reader must return a typed error rather than unwrap.
    let mut cur = Cur::new(&[0u8; 4]);
    let err = read_one_mv_element(&mut cur, 0x00FB).unwrap_err();
    assert!(matches!(err, TnefError::BadPropType(0x00FB)));
}

#[test]
fn cursor_take_rejects_overflowing_length_without_panic() {
    let mut cur = Cur::new(&[]);
    let err = cur.take(usize::MAX).expect_err("overflowing length");
    assert!(matches!(err, TnefError::Truncated(_)), "{err:?}");
}

#[test]
fn attribute_length_cap_rejects_u32_max_before_allocating() {
    let raw = u32::MAX.to_le_bytes();
    let mut cur = Cur::new(&raw);
    let err = read_attr_body_after_id(&mut cur).expect_err("length cap");
    assert!(matches!(err, TnefError::ExcessLength { .. }), "{err:?}");
}

proptest::proptest! {
    #[test]
    fn parse_never_panics_on_arbitrary_bytes(
        bytes in proptest::collection::vec(0u8..=255, 0..512)
    ) {
        let _ = parse(&bytes);
    }
}
