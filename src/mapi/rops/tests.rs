use super::{
    Buf, DecodeError, LogonFlags, NotificationData, OpenFlags, PropertyTag,
    READ_STREAM_EXTENDED_BYTECOUNT, RopAbortSuccess, RopCommitStreamRequest,
    RopCommitStreamResponse, RopCopyFolderRequest, RopCopyToRequest, RopCreateAttachmentRequest,
    RopCreateAttachmentSuccess, RopCreateBookmarkRequest, RopCreateBookmarkResponse,
    RopCreateFolderSuccess, RopCreateMessageSuccess, RopDeleteAttachmentRequest,
    RopDeleteAttachmentResponse, RopDeletePropertiesRequest, RopErrorCode, RopErrorResponse,
    RopFastTransferDestinationConfigureRequest, RopFastTransferDestinationPutBufferRequest,
    RopFastTransferDestinationPutBufferResponse, RopFastTransferSourceCopyMessagesRequest,
    RopFastTransferSourceCopyToRequest, RopFastTransferSourceGetBufferRequest,
    RopFastTransferSourceGetBufferSuccess, RopFastTransferSourceOpenResponse, RopFindRowRequest,
    RopFreeBookmarkRequest, RopFreeBookmarkResponse, RopGetAddressTypesSuccess,
    RopGetAttachmentTableRequest, RopGetAttachmentTableSuccess, RopGetLocalReplicaIdsSuccess,
    RopGetOwningServersSuccess, RopGetPerUserLongTermIdsRequest, RopGetPerUserLongTermIdsSuccess,
    RopGetReceiveFolderTableSuccess, RopGetStoreStateSuccess, RopGetStreamSizeRequest,
    RopGetStreamSizeSuccess, RopGetTransportFolderSuccess, RopGetValidAttachmentsRequest,
    RopGetValidAttachmentsSuccess, RopHeader, RopId, RopLogonRequest, RopLogonSuccess,
    RopNotifyResponse, RopOpenAttachmentRequest, RopOpenAttachmentSuccess, RopOpenMessageSuccess,
    RopOpenStreamRequest, RopOpenStreamSuccess, RopOptionsDataRequest, RopOptionsDataSuccess,
    RopPendingResponse, RopPropertyTagListSuccess, RopPropertyWriteSuccess,
    RopQueryPositionRequest, RopQueryPositionResponse, RopReadRecipientsSuccess,
    RopReadStreamRequest, RopReadStreamSuccess, RopReloadCachedInformationSuccess,
    RopResetTableRequest, RopResetTableResponse, RopRestrictRequest,
    RopSaveChangesAttachmentRequest, RopSaveChangesAttachmentResponse,
    RopSaveChangesMessageSuccess, RopSeekRowBookmarkRequest, RopSeekRowBookmarkResponse,
    RopSeekRowFractionalRequest, RopSeekRowFractionalResponse, RopSeekRowRequest,
    RopSeekStreamRequest, RopSeekStreamSuccess, RopSetMessageReadFlagSuccess,
    RopSetPropertiesRequest, RopSetStreamSizeRequest, RopSetStreamSizeResponse,
    RopSortTableRequest, RopSynchronizationAckResponse, RopSynchronizationConfigureRequest,
    RopTellVersionRequest, RopWriteStreamRequest, RopWriteStreamSuccess, decode_every_rop_body,
};

/// MS-OXCROPS §2.2.4.8.1: the CopyFolder request is
/// `LogonId · SourceHandleIndex · DestHandleIndex · WantAsynchronous ·
/// WantRecursive · UseUnicode · FolderId(8) · NewFolderName(NUL)`. The
/// decoder is fed the buffer AFTER the RopId byte. A trailing ROP byte
/// proves the name terminator, not a fixed length, bounds the read.
#[test]
fn rop_copy_folder_request_decodes_ansi_name_and_leaves_next_rop() {
    let mut buf = vec![
        0x01, // LogonId
        0x02, // SourceHandleIndex
        0x03, // DestHandleIndex
        0x00, // WantAsynchronous
        0x01, // WantRecursive
        0x00, // UseUnicode (multibyte name)
    ];
    buf.extend(0x1122_3344_5566_7788u64.to_le_bytes()); // FolderId
    buf.extend(b"Copy of Inbox\0");
    buf.push(0x01); // the NEXT ROP's RopId (RopRelease)
    let mut cur = Buf::new(&buf);
    let req = RopCopyFolderRequest::decode(&mut cur).unwrap();
    assert_eq!(req.logon_id, 0x01);
    assert_eq!(req.source_handle_index, 0x02);
    assert_eq!(req.dest_handle_index, 0x03);
    assert_eq!(req.want_asynchronous, 0x00);
    assert_eq!(req.want_recursive, 0x01);
    assert_eq!(req.use_unicode, 0x00);
    assert_eq!(req.folder_id, 0x1122_3344_5566_7788);
    assert_eq!(req.new_folder_name, "Copy of Inbox");
    assert_eq!(cur.take_u8().unwrap(), 0x01, "the next ROP must survive");
}

#[test]
fn rop_copy_folder_request_decodes_utf16_name() {
    let mut buf = vec![0x01, 0x02, 0x03, 0x00, 0x00, 0x01];
    buf.extend(7u64.to_le_bytes());
    for unit in "Kopie".encode_utf16() {
        buf.extend(unit.to_le_bytes());
    }
    buf.extend(0u16.to_le_bytes());
    let mut cur = Buf::new(&buf);
    let req = RopCopyFolderRequest::decode(&mut cur).unwrap();
    assert!(req.use_unicode != 0);
    assert_eq!(req.folder_id, 7);
    assert_eq!(req.new_folder_name, "Kopie");
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn ropid_roundtrips_known_ids() {
    // Every assigned id decodes and re-encodes. Spot-check the Phase 0
    // set plus a representative sample across the id space.
    for b in [
        0x01u8, 0x02, 0x04, 0x05, 0x06, 0x07, 0x08, 0x0C, 0x11, 0x12, 0x15, 0x16, 0x1E, 0x1F, 0x29,
        0x2A, 0x2B, 0x33, 0x4B, 0x5E, 0x66, 0x70, 0x82, 0x90, 0xF9, 0xFE, 0xFF,
    ] {
        let id = RopId::from_u8(b);
        assert_eq!(id.to_u8(), b, "round-trip failed for 0x{b:02X}");
    }
}

#[test]
fn ropid_unknown_preserved() {
    // 0x88 is reserved; the newtype carries it through verbatim.
    let id = RopId::from_u8(0x88);
    assert_eq!(id.0, 0x88);
    assert_eq!(id.to_u8(), 0x88);
}

#[test]
fn rop_error_code_roundtrips() {
    for v in [
        0u32, 0x80070005, 0x80070057, 0x8007000E, 0x80040109, 0x80040115, 0x80040108, 0x8004010F,
        0x12345678,
    ] {
        assert_eq!(RopErrorCode::from_u32(v).to_u32(), v, "v={v:#x}");
    }
}

fn build_logon_request() -> RopLogonRequest {
    RopLogonRequest {
        logon_id: 7,
        output_handle_index: 0,
        logon_flags: LogonFlags(0x01),
        open_flags: OpenFlags(0x0000_0002),
        store_state: 0,
        essdn: "/o=Example/ou=First Administrative Group/cn=Recipients/cn=user".to_string(),
    }
}

#[test]
fn roplogon_request_roundtrip() {
    let req = build_logon_request();
    let mut buf = Vec::new();
    req.encode(&mut buf);
    let mut cur = Buf::new(&buf);
    let got = RopLogonRequest::decode(&mut cur).expect("decode");
    assert_eq!(got, req);
}

#[test]
fn roplogon_rejects_bad_store_state() {
    // Hand-build a buffer with store_state != 0. The byte layout is:
    // RopId, logon id, output handle index, logon flags (4 bytes),
    // open flags (4 LE), store state (4 LE), essdn size incl nul (2 LE),
    // essdn payload.
    let buf: Vec<u8> = vec![
        RopId::ROP_LOGON.to_u8(),
        0,    // logon id
        0,    // output handle index
        0x01, // logon flags
        0x02,
        0x00,
        0x00,
        0x00, // open flags = 2
        0x01,
        0x00,
        0x00,
        0x00, // store state = 1 (invalid)
        0x03,
        0x00, // essdn size incl nul = 3
        b'a',
        b'b',
        0x00, // essdn "ab\0"
    ];
    let mut cur = Buf::new(&buf);
    let err = RopLogonRequest::decode(&mut cur).unwrap_err();
    assert_eq!(err, DecodeError::InvalidValue);
}

#[test]
fn roplogon_rejects_reserved_logon_flags() {
    let lf = LogonFlags::parse(0x20);
    assert_eq!(lf.unwrap_err(), DecodeError::InvalidValue);
    assert!(LogonFlags::parse(0x1F).is_ok());
}

// ---- RopSetProperties / RopDeleteProperties / RopCopyTo codec round-trips ----
// These exercise the new property-write ROP codecs (audit gap 2a). The
// request decoders read the count-prefixed bodies; the success envelope
// (`RopPropertyWriteSuccess`) encodes the problem array.

fn tag(t: crate::mapi::data::PropertyType, id: u16) -> crate::mapi::data::PropertyTag {
    crate::mapi::data::PropertyTag::new(t, id)
}

/// Encode a `TaggedPropertyValue` for a *ROP buffer* context
/// (RopSetProperties request body, MS-OXCDATA 2.11.1.1 / 2.11.2.1). This
/// differs from `PropertyValue::encode`, which targets the
/// no-length-prefix *property-row* form: in a ROP buffer a PtypString is
/// a 2-byte code-unit count + units + 0x0000, and PtypString8 is a
/// 2-byte char count + chars + 0x00. PtypInteger32 is identical in both
/// forms (4 LE bytes). We hand-build the scalar forms the decoder reads
/// so the test exercises the real wire shape rather than the asymmetric
/// row encoder.
fn tv_bytes_rop(tv: &crate::mapi::data::TaggedPropertyValue) -> Vec<u8> {
    use crate::mapi::data::PropertyValue;
    let mut out = Vec::new();
    tv.tag.encode(&mut out);
    match &tv.value {
        PropertyValue::String(s) => {
            let units: Vec<u16> = s.encode_utf16().collect();
            let n = u16::try_from(units.len()).unwrap_or(u16::MAX);
            out.extend_from_slice(&n.to_le_bytes());
            for u in &units {
                out.extend_from_slice(&u.to_le_bytes());
            }
            out.extend_from_slice(&0u16.to_le_bytes());
        }
        PropertyValue::String8(s) => {
            let n = u16::try_from(s.len()).unwrap_or(u16::MAX);
            out.extend_from_slice(&n.to_le_bytes());
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        PropertyValue::Integer32(i) => out.extend_from_slice(&i.to_le_bytes()),
        PropertyValue::Integer16(i) => out.extend_from_slice(&i.to_le_bytes()),
        PropertyValue::Null => {}
        PropertyValue::Opaque { bytes, .. } => out.extend_from_slice(bytes),
        other => {
            // For any other scalar, fall back to the row encoder (the
            // decoder reads the same fixed/length-prefixed form for
            // Boolean/Time/Binary/Guid as the row encoder writes, so the
            // two only diverge for String/String8).
            other.encode(&mut out);
        }
    }
    out
}

fn encode_set_properties_body(values: &[crate::mapi::data::TaggedPropertyValue]) -> Vec<u8> {
    let mut payload = Vec::new();
    for tv in values {
        payload.extend_from_slice(&tv_bytes_rop(tv));
    }
    let size = u16::try_from(2 + payload.len()).unwrap_or(u16::MAX);
    let count = u16::try_from(values.len()).unwrap_or(u16::MAX);
    let mut out = Vec::new();
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

#[test]
fn rop_set_properties_decodes_subject_and_importance() {
    // PR_SUBJECT (PtypString, 0x0037) = "Hi" and PR_IMPORTANCE
    // (PtypInteger32, 0x0017) = 2 (High). Both are translatable compose
    // props the Outlook write path sends.
    use crate::mapi::data::{PropertyType, PropertyValue, TaggedPropertyValue};
    let values = vec![
        TaggedPropertyValue {
            tag: tag(PropertyType::PTYP_STRING, 0x0037),
            value: PropertyValue::String("Hi".to_string()),
        },
        TaggedPropertyValue {
            tag: tag(PropertyType::PTYP_INTEGER32, 0x0017),
            value: PropertyValue::Integer32(2),
        },
    ];
    let body = encode_set_properties_body(&values);
    let mut cur = Buf::new(&body);
    let req = RopSetPropertiesRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.property_values.len(), 2);
    assert_eq!(req.property_values[0].tag, values[0].tag);
    assert_eq!(req.property_values[1].tag, values[1].tag);
    // The scalar subject round-trips through the count-prefixed wire
    // form the ROP buffer uses.
    assert_eq!(
        req.property_values[0].value,
        PropertyValue::String("Hi".to_string())
    );
    assert_eq!(req.property_values[1].value, PropertyValue::Integer32(2));
    // Cursor must be fully consumed (no chain desync).
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_set_properties_rejects_size_count_mismatch() {
    // Declare a PropertyValueSize that swallows fewer bytes than the
    // declared count actually encodes -> the codec must fail closed
    // rather than desynchronising the chain.
    use crate::mapi::data::{PropertyType, PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: tag(PropertyType::PTYP_INTEGER32, 0x0017),
        value: PropertyValue::Integer32(1),
    }];
    let mut body = encode_set_properties_body(&values);
    // Corrupt the size field to 2 (only the count word) so the payload
    // is declared empty while count=1.
    body[0] = 2;
    body[1] = 0;
    let mut cur = Buf::new(&body);
    assert!(RopSetPropertiesRequest::decode(&mut cur).is_err());
}

#[test]
fn rop_set_properties_tolerates_mv_value() {
    // A PtypMultipleString8 value (type 0x101E) in the ROP-buffer form:
    // a 32-bit element count + NUL-terminated String8 elements. The
    // decoder sizes-and-skips it so the following scalar entry still
    // decodes and the chain cursor stays aligned (audit 2a).
    use crate::mapi::data::{PropertyType, PropertyValue, TaggedPropertyValue};
    let mut mv_payload: Vec<u8> = Vec::new();
    mv_payload.extend_from_slice(&1u32.to_le_bytes()); // 1 element
    // one String8 element "x" with a terminating 0x00 (no count prefix
    // for MV elements per MS-OXCDATA 2.11.1.1).
    mv_payload.push(b'x');
    mv_payload.push(0);
    let mv_tv = TaggedPropertyValue {
        tag: tag(PropertyType::from_u16(0x101E), 0x8001),
        value: PropertyValue::Opaque {
            property_type: PropertyType::from_u16(0x101E),
            bytes: mv_payload,
        },
    };
    let scalar_tv = TaggedPropertyValue {
        tag: tag(PropertyType::PTYP_INTEGER32, 0x0017),
        value: PropertyValue::Integer32(0),
    };
    let values = vec![mv_tv, scalar_tv];
    let body = encode_set_properties_body(&values);
    let mut cur = Buf::new(&body);
    let req = RopSetPropertiesRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.property_values.len(), 2);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_delete_properties_decodes_tag_array() {
    use crate::mapi::data::PropertyType;
    let mut body = Vec::new();
    let tags = [
        tag(PropertyType::PTYP_STRING, 0x0037),
        tag(PropertyType::PTYP_INTEGER32, 0x0017),
    ];
    body.extend_from_slice(&u16::try_from(tags.len()).unwrap().to_le_bytes());
    for t in &tags {
        t.encode(&mut body);
    }
    let mut cur = Buf::new(&body);
    let req = RopDeletePropertiesRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.property_tags.len(), 2);
    assert_eq!(req.property_tags[0], tags[0]);
    assert_eq!(req.property_tags[1], tags[1]);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_copy_to_decodes_handles_and_flags() {
    // SourceHandleIndex=3, DestHandleIndex=4, WantAsynchronous=1,
    // WantSubObjects=0, CopyFlags=0, two excluded tags.
    use crate::mapi::data::PropertyType;
    let excluded = [
        tag(PropertyType::PTYP_BINARY, 0x0E20),
        tag(PropertyType::PTYP_INTEGER32, 0x0E08),
    ];
    let mut body: Vec<u8> = vec![3, 4, 1, 0, 0];
    // head bytes: source handle, dest handle, want async, want sub
    // objects, copy flags (the two excluded tags are appended below).
    body.extend_from_slice(&u16::try_from(excluded.len()).unwrap().to_le_bytes());
    for t in &excluded {
        t.encode(&mut body);
    }
    let mut cur = Buf::new(&body);
    let req = RopCopyToRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.source_handle_index, 3);
    assert_eq!(req.dest_handle_index, 4);
    assert_eq!(req.want_asynchronous, 1);
    assert_eq!(req.want_sub_objects, 0);
    assert_eq!(req.copy_flags, 0);
    assert_eq!(req.excluded_tags.len(), 2);
    assert_eq!(req.excluded_tags[0], excluded[0]);
    assert_eq!(req.excluded_tags[1], excluded[1]);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_property_write_success_envelope_encodes_problems() {
    // RopId + HandleIndex + ReturnValue(4 LE) + ProblemCount(2 LE) +
    // problems[index(2 LE) + tag(4) + code(4 LE)].
    use crate::mapi::data::{PropertyProblem, PropertyType};
    let problems = vec![PropertyProblem {
        index: 2,
        tag: tag(PropertyType::PTYP_STRING, 0x1000), // PR_BODY -> NO_SUPPORT
        error_code: 0x8004_0102,
    }];
    let resp = RopPropertyWriteSuccess {
        rop_id: RopId::ROP_SET_PROPERTIES,
        handle_index: 7,
        return_value: RopErrorCode::Success,
        problems,
    };
    let mut buf = Vec::new();
    resp.encode(&mut buf);
    assert_eq!(buf[0], RopId::ROP_SET_PROPERTIES.to_u8());
    assert_eq!(buf[1], 7);
    let rv = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
    assert_eq!(rv, RopErrorCode::Success.to_u32());
    let count = u16::from_le_bytes([buf[6], buf[7]]);
    assert_eq!(count, 1);
    let idx = u16::from_le_bytes([buf[8], buf[9]]);
    assert_eq!(idx, 2);
    let code = u32::from_le_bytes([buf[14], buf[15], buf[16], buf[17]]);
    assert_eq!(code, 0x8004_0102);
}

#[test]
fn rop_property_write_success_empty_problems() {
    let resp = RopPropertyWriteSuccess {
        rop_id: RopId::ROP_COPY_TO,
        handle_index: 9,
        return_value: RopErrorCode::Success,
        problems: Vec::new(),
    };
    let mut buf = Vec::new();
    resp.encode(&mut buf);
    // 1 + 1 + 4 + 2 = 8 bytes, count=0.
    assert_eq!(buf.len(), 8);
    assert_eq!(buf[0], RopId::ROP_COPY_TO.to_u8());
    assert_eq!(buf[1], 9);
    assert_eq!(u16::from_le_bytes([buf[6], buf[7]]), 0);
}

#[test]
fn rop_property_write_failure_envelope_omits_problems() {
    // A non-Success ReturnValue MUST emit the 6-byte failure envelope
    // (RopId + HandleIndex + ReturnValue) with NO PropertyProblemCount or
    // PropertyProblem array. The prior impl appended a zero-filled count
    // on failure, corrupting the chain cursor (Qodo #2, cubic #25).
    // Construct with a non-empty `problems`; the encoder must STILL drop
    // them on failure (the caller carries them only for diagnostics).
    let resp = RopPropertyWriteSuccess {
        rop_id: RopId::ROP_SET_PROPERTIES,
        handle_index: 4,
        return_value: RopErrorCode::DiskError,
        problems: vec![crate::mapi::data::PropertyProblem {
            index: 0,
            tag: crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_STRING,
                0x0037,
            ),
            error_code: 0x8004_0102,
        }],
    };
    let mut buf = Vec::new();
    resp.encode(&mut buf);
    assert_eq!(buf.len(), 6, "failure envelope must be exactly 6 bytes");
    assert_eq!(buf[0], RopId::ROP_SET_PROPERTIES.to_u8());
    assert_eq!(buf[1], 4);
    let rv = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
    assert_eq!(rv, RopErrorCode::DiskError.to_u32());
}

#[test]
fn rop_delete_properties_failure_envelope_omits_problems() {
    // Same 6-byte failure envelope shape for the DeleteProperties arm
    // (shares RopPropertyWriteSuccess::encode).
    let resp = RopPropertyWriteSuccess {
        rop_id: RopId::ROP_DELETE_PROPERTIES,
        handle_index: 2,
        return_value: RopErrorCode::AccessDenied,
        problems: Vec::new(),
    };
    let mut buf = Vec::new();
    resp.encode(&mut buf);
    assert_eq!(buf.len(), 6);
    assert_eq!(buf[0], RopId::ROP_DELETE_PROPERTIES.to_u8());
    assert_eq!(buf[1], 2);
    let rv = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
    assert_eq!(rv, RopErrorCode::AccessDenied.to_u32());
}

#[test]
fn rop_copy_to_success_includes_excluded_tag_problems() {
    // CopyTo success with a populated problem array: the spec
    // (2.2.8.12.4) reports per-property issues on success. This covers
    // the new `RopCopyToSuccess` wire shape used when ExcludedTags are
    // honoured (Qodo #4/#8, cubic #12).
    let problems = vec![
        crate::mapi::data::PropertyProblem {
            index: 0,
            tag: crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_STRING,
                0x0037,
            ), // PR_SUBJECT
            error_code: 0x8004_0102,
        },
        crate::mapi::data::PropertyProblem {
            index: 1,
            tag: crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_INTEGER32,
                0x0017,
            ), // PR_IMPORTANCE
            error_code: 0x8004_0102,
        },
    ];
    let resp = crate::mapi::rops::RopCopyToSuccess {
        rop_id: RopId::ROP_COPY_TO,
        handle_index: 3,
        return_value: RopErrorCode::Success,
        problems,
    };
    let mut buf = Vec::new();
    resp.encode(&mut buf);
    assert_eq!(buf[0], RopId::ROP_COPY_TO.to_u8());
    assert_eq!(buf[1], 3);
    let rv = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
    assert_eq!(rv, RopErrorCode::Success.to_u32());
    let count = u16::from_le_bytes([buf[6], buf[7]]);
    assert_eq!(count, 2);
}

proptest::proptest! {
    #[test]
    fn rop_header_roundtrip(rop_id in 0u8..=255u8, logon_id in 0u8..=255u8, handle in 0u8..=255u8) {
        let h = RopHeader {
            rop_id: RopId::from_u8(rop_id),
            logon_id,
            handle_index: handle,
        };
        let mut buf = Vec::new();
        h.encode(&mut buf);
        let mut cur = Buf::new(&buf);
        let got = RopHeader::decode(&mut cur).expect("decode");
        proptest::prop_assert_eq!(got, h);
        proptest::prop_assert_eq!(cur.remaining(), 0);
    }

    #[test]
    fn roplogon_response_envelope_roundtrip(
        handle in 0u8..=255u8,
        code in 0u32..=0xFFFF_FFFFu32,
        flags in 0u8..=255u8,
    ) {
        let body = RopLogonSuccess {
            output_handle_index: handle,
            return_value: RopErrorCode::from_u32(code),
            logon_flags: LogonFlags(flags & LogonFlags::DEFINED_MASK),
            folder_ids: [0u64; 13],
            response_flags: flags & 0x03,
            mailbox_guid: [0u8; 16],
            repl_id: 1,
            repl_guid: [0u8; 16],
            logon_time: [0u8; 8],
            gwart_time: 1,
            store_state: 0,
        };
        let mut buf = Vec::new();
        body.encode(&mut buf);
        // Verify the RopId and return-value are at the expected offsets.
        proptest::prop_assert_eq!(buf[0], RopId::ROP_LOGON.to_u8());
        proptest::prop_assert_eq!(buf[1], handle);
        let rv = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
        proptest::prop_assert_eq!(rv, RopErrorCode::from_u32(code).to_u32());
        // §2.2.3.1.2: 6-byte envelope + LogonFlags(1) + FolderIds(104) +
        // ResponseFlags(1) + MailboxGuid(16) + ReplId(2) + ReplGuid(16) +
        // LogonTime(8) + GwartTime(8) + StoreState(4) = 166 bytes.
        proptest::prop_assert_eq!(buf.len(), 166);
    }

    #[test]
    fn rop_error_response_roundtrip(handle in 0u8..=255u8, code in 0u32..=0xFFFF_FFFFu32) {
        let r = RopErrorResponse {
            rop_id: RopId::ROP_LOGON,
            output_handle_index: handle,
            return_value: RopErrorCode::from_u32(code),
        };
        let mut buf = Vec::new();
        r.encode(&mut buf);
        proptest::prop_assert_eq!(buf.len(), 1 + 1 + 4);
        proptest::prop_assert_eq!(buf[0], 0xFE);
        proptest::prop_assert_eq!(buf[1], handle);
        let rv = u32::from_le_bytes([buf[2], buf[3], buf[4], buf[5]]);
        proptest::prop_assert_eq!(rv, RopErrorCode::from_u32(code).to_u32());
    }
}

// ---- Stream ROP codec round-trips ---------------------------------------

fn body_tag() -> crate::mapi::data::PropertyTag {
    crate::mapi::data::PropertyTag::new(
        crate::mapi::data::PropertyType::PTYP_STRING8,
        crate::mapi::store::PR_BODY,
    )
}

#[test]
fn rop_open_stream_roundtrip() {
    let tag = body_tag();
    // decode_body takes Input/Output as parameters and reads only the
    // PropertyTag + OpenModeFlags from the cursor, so the body bytes are
    // exactly the tag + flags (no LogonId/Input/Output prefix).
    let mut body = Vec::new();
    tag.encode(&mut body);
    body.push(0x00);
    let mut cur = Buf::new(&body);
    let req = RopOpenStreamRequest::decode_body(&mut cur, 3, 7).expect("decode");
    assert_eq!(req.input_handle_index, 3);
    assert_eq!(req.output_handle_index, 7);
    assert_eq!(req.property_tag, tag);
    assert_eq!(req.open_mode_flags, 0x00);
    assert_eq!(cur.remaining(), 0);

    // Success response round-trip.
    let mut out = Vec::new();
    RopOpenStreamSuccess {
        output_handle_index: 7,
        return_value: RopErrorCode::Success,
        stream_size: 0x100,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x2B);
    assert_eq!(out[1], 7);
    assert_eq!(
        RopErrorCode::from_u32(u32::from_le_bytes([out[2], out[3], out[4], out[5]])),
        RopErrorCode::Success
    );
    assert_eq!(u32::from_le_bytes([out[6], out[7], out[8], out[9]]), 0x100);
}

#[test]
fn rop_read_stream_decodes_bytecount_and_extended() {
    // Plain ByteCount (no MaximumByteCount).
    let body: Vec<u8> = vec![4, 0xFF, 0xFF];
    let mut cur = Buf::new(&body);
    let req = RopReadStreamRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 4);
    assert_eq!(req.byte_count, 0xFFFF);
    assert!(req.maximum_byte_count.is_none());
    assert_eq!(req.max_bytes().unwrap(), 0xFFFF);

    // Extended form: ByteCount == 0xBABE then a 4-byte MaximumByteCount.
    // u32 LE bytes for 0x00100000 are [0x00, 0x00, 0x10, 0x00].
    let body: Vec<u8> = vec![4, 0xBE, 0xBA, 0x00, 0x00, 0x10, 0x00];
    let mut cur = Buf::new(&body);
    let req = RopReadStreamRequest::decode_after_ropid(&mut cur).expect("decode ext");
    assert_eq!(req.byte_count, READ_STREAM_EXTENDED_BYTECOUNT);
    assert_eq!(req.maximum_byte_count, Some(0x00100000));
    assert_eq!(req.max_bytes().unwrap(), 0x00100000);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_read_stream_rejects_oversize_maximum() {
    // MaximumByteCount > 0x80000000 must fail (spec SHOULD-return 0x000004B6).
    let body: Vec<u8> = vec![4, 0xBE, 0xBA, 0x01, 0x00, 0x00, 0x80];
    let mut cur = Buf::new(&body);
    let req = RopReadStreamRequest::decode_after_ropid(&mut cur).expect("decode");
    assert!(req.max_bytes().is_err());
}

#[test]
fn rop_read_stream_success_truncates_data_to_u16() {
    // DataSize is a 2-byte count; a Data slice longer than u16::MAX is
    // truncated to u16::MAX bytes on the wire (the encoder saturates).
    let mut out = Vec::new();
    RopReadStreamSuccess {
        input_handle_index: 4,
        return_value: RopErrorCode::Success,
        data: vec![0xAB; (u16::MAX as usize) + 10],
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x2C);
    let data_size = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(data_size, u16::MAX);
    // Total length = header(6) + DataSize(2) + u16::MAX bytes.
    assert_eq!(out.len(), 6 + 2 + u16::MAX as usize);
}

#[test]
fn rop_write_stream_roundtrip() {
    let payload = b"hello body".to_vec();
    let mut body = Vec::new();
    body.push(2); // input handle
    body.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    body.extend_from_slice(&payload);
    let mut cur = Buf::new(&body);
    let req = RopWriteStreamRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 2);
    assert_eq!(req.data, payload);
    assert_eq!(cur.remaining(), 0);

    let mut out = Vec::new();
    RopWriteStreamSuccess {
        input_handle_index: 2,
        return_value: RopErrorCode::Success,
        written_size: 10,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x2D);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 10);
}

#[test]
fn rop_write_stream_rejects_declared_but_absent_payload() {
    // A DataSize declared larger than the buffer the client supplied is
    // rejected with `Insufficient` so a truncated trailing ROP does not
    // leave the chain cursor misaligned.
    let mut body = Vec::new();
    body.push(2);
    body.extend_from_slice(&100u16.to_le_bytes()); // declares 100 bytes
    body.extend_from_slice(b"only five"); // supplies 9
    let mut cur = Buf::new(&body);
    assert!(RopWriteStreamRequest::decode_after_ropid(&mut cur).is_err());
}

#[test]
fn rop_seek_stream_resolve_clamps_and_origins() {
    // Beginning, positive offset.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x00,
        offset: 5,
    };
    assert_eq!(req.resolve(0, 100).unwrap(), 5);
    // Beginning, negative offset clamps to 0.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x00,
        offset: -5,
    };
    assert_eq!(req.resolve(0, 100).unwrap(), 0);
    // Current origin moves relative to the cursor.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x01,
        offset: 3,
    };
    assert_eq!(req.resolve(10, 100).unwrap(), 13);
    // Current origin clamps to [0, len] when it runs off the end.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x01,
        offset: 50,
    };
    assert_eq!(req.resolve(60, 100).unwrap(), 100);
    // End origin is relative to len.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x02,
        offset: -10,
    };
    assert_eq!(req.resolve(0, 100).unwrap(), 90);
    // Unknown origin is InvalidValue.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x09,
        offset: 0,
    };
    assert!(req.resolve(0, 100).is_err());
    // Positive overflow on a relative (current) seek clamps to len, not a
    // wrapped/garbage position: cursor near u64::MAX + a large offset.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x01,
        offset: i64::MAX,
    };
    assert_eq!(req.resolve(u64::MAX - 10, 100).unwrap(), 100);
    // Negative overflow on a relative seek clamps to 0.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x01,
        offset: i64::MIN,
    };
    assert_eq!(req.resolve(10, 100).unwrap(), 0);
    // End origin with positive overflow clamps to len.
    let req = RopSeekStreamRequest {
        input_handle_index: 1,
        origin: 0x02,
        offset: i64::MAX,
    };
    assert_eq!(req.resolve(0, 100).unwrap(), 100);
}

#[test]
fn rop_seek_stream_success_encodes_new_position() {
    let mut out = Vec::new();
    RopSeekStreamSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        new_position: 0x0123_4567_89AB_CDEF,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x2E);
    assert_eq!(
        u64::from_le_bytes([
            out[6], out[7], out[8], out[9], out[10], out[11], out[12], out[13]
        ]),
        0x0123_4567_89AB_CDEF
    );
}

#[test]
fn rop_set_stream_size_roundtrip() {
    let mut body = Vec::new();
    body.push(5);
    body.extend_from_slice(&0x400u64.to_le_bytes());
    let mut cur = Buf::new(&body);
    let req = RopSetStreamSizeRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 5);
    assert_eq!(req.stream_size, 0x400);

    let mut out = Vec::new();
    RopSetStreamSizeResponse {
        input_handle_index: 5,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x2F);
    assert_eq!(out.len(), 6);
}

#[test]
fn rop_get_stream_size_roundtrip() {
    let body: Vec<u8> = vec![6];
    let mut cur = Buf::new(&body);
    let req = RopGetStreamSizeRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 6);

    let mut out = Vec::new();
    RopGetStreamSizeSuccess {
        input_handle_index: 6,
        return_value: RopErrorCode::Success,
        stream_size: 0x1000,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x5E);
    assert_eq!(u32::from_le_bytes([out[6], out[7], out[8], out[9]]), 0x1000);
}

#[test]
fn rop_commit_stream_roundtrip() {
    let body: Vec<u8> = vec![8];
    let mut cur = Buf::new(&body);
    let req = RopCommitStreamRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 8);

    let mut out = Vec::new();
    RopCommitStreamResponse {
        input_handle_index: 8,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x5D);
    assert_eq!(out.len(), 6);
}

// ---- Attachment ROP codec round-trips (MS-OXCROPS §2.2.6) ----

#[test]
fn rop_get_attachment_table_roundtrip() {
    // Body after RopHeader4 = TableFlags(1). The caller supplied the
    // Input/Output indices; the body cursor holds only the flag.
    let body: Vec<u8> = vec![0x00]; // TableFlags
    let mut cur = Buf::new(&body);
    let req = RopGetAttachmentTableRequest::decode_body(&mut cur, 4, 9).expect("decode");
    assert_eq!(req.input_handle_index, 4);
    assert_eq!(req.output_handle_index, 9);
    assert_eq!(req.table_flags, 0x00);
    assert_eq!(cur.remaining(), 0);

    // Success response: RopId · OutputHandleIndex · ReturnValue(4).
    let mut out = Vec::new();
    RopGetAttachmentTableSuccess {
        output_handle_index: 9,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x21);
    assert_eq!(out[1], 9);
    assert_eq!(out.len(), 6);
}

#[test]
fn rop_open_attachment_roundtrip() {
    // Body after RopHeader4 = OpenAttachmentFlags(1) · AttachmentID(4 LE).
    let mut body = Vec::new();
    body.push(0x00); // OpenAttachmentFlags
    body.extend_from_slice(&3u32.to_le_bytes()); // AttachmentID = 3
    let mut cur = Buf::new(&body);
    let req = RopOpenAttachmentRequest::decode_body(&mut cur, 2, 5).expect("decode");
    assert_eq!(req.input_handle_index, 2);
    assert_eq!(req.output_handle_index, 5);
    assert_eq!(req.open_attachment_flags, 0x00);
    assert_eq!(req.attachment_id, 3);
    assert_eq!(cur.remaining(), 0);

    // Response: RopId · OutputHandleIndex · ReturnValue(4).
    let mut out = Vec::new();
    RopOpenAttachmentSuccess {
        output_handle_index: 5,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x22);
    assert_eq!(out[1], 5);
    assert_eq!(out.len(), 6);
}

#[test]
fn rop_create_attachment_roundtrip() {
    // The request is header-only (no body), so the codec only carries the
    // resolved Input/Output indices; the dispatcher reads them via
    // RopHeader4::decode_after_ropid. Verify the struct round-trips as a
    // plain value.
    let req = RopCreateAttachmentRequest {
        input_handle_index: 1,
        output_handle_index: 6,
    };
    assert_eq!(req.input_handle_index, 1);
    assert_eq!(req.output_handle_index, 6);

    // Success response: RopId · OutputHandleIndex · ReturnValue(4)
    // · AttachmentID(4 LE).
    let mut out = Vec::new();
    RopCreateAttachmentSuccess {
        output_handle_index: 6,
        return_value: RopErrorCode::Success,
        attachment_id: 0,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x23);
    assert_eq!(out[1], 6);
    assert_eq!(out.len(), 10);

    // A failure response carries no AttachmentID (MS-OXCROPS §2.2.6.2.2).
    let mut out = Vec::new();
    RopCreateAttachmentSuccess {
        output_handle_index: 6,
        return_value: RopErrorCode::NoSupport,
        attachment_id: 0,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6);
}

#[test]
fn rop_delete_attachment_roundtrip() {
    // Body after RopId+LogonId = InputHandleIndex · AttachmentID(4 LE).
    let mut body = Vec::new();
    body.push(2); // InputHandleIndex
    body.extend_from_slice(&7u32.to_le_bytes()); // AttachmentID = 7
    let mut cur = Buf::new(&body);
    let req = RopDeleteAttachmentRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 2);
    assert_eq!(req.attachment_id, 7);
    assert_eq!(cur.remaining(), 0);

    // Response: RopId · InputHandleIndex · ReturnValue(4).
    let mut out = Vec::new();
    RopDeleteAttachmentResponse {
        input_handle_index: 2,
        return_value: RopErrorCode::NoSupport,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x24);
    assert_eq!(out[1], 2);
    assert_eq!(out.len(), 6);
}

#[test]
fn rop_save_changes_attachment_roundtrip() {
    // Body after RopId+LogonId = ResponseHandleIndex · InputHandleIndex
    // · SaveFlags(1).
    let body: Vec<u8> = vec![8, 1, 0x01];
    let mut cur = Buf::new(&body);
    let req = RopSaveChangesAttachmentRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.response_handle_index, 8);
    assert_eq!(req.input_handle_index, 1);
    assert_eq!(req.save_flags, 0x01);
    assert_eq!(cur.remaining(), 0);

    // Response: RopId · ResponseHandleIndex · ReturnValue(4).
    let mut out = Vec::new();
    RopSaveChangesAttachmentResponse {
        response_handle_index: 8,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x25);
    assert_eq!(out[1], 8);
    assert_eq!(out.len(), 6);
}

#[test]
fn rop_get_valid_attachments_roundtrip() {
    // Body after RopId+LogonId = InputHandleIndex.
    let body: Vec<u8> = vec![3];
    let mut cur = Buf::new(&body);
    let req = RopGetValidAttachmentsRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 3);
    assert_eq!(cur.remaining(), 0);

    // Success response: RopId · InputHandleIndex · ReturnValue(4)
    // · Count(2 LE) · Array(count×4 LE).
    let mut out = Vec::new();
    RopGetValidAttachmentsSuccess {
        input_handle_index: 3,
        return_value: RopErrorCode::Success,
        attachment_ids: vec![0, 1, 2],
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x52);
    assert_eq!(out[1], 3);
    let count = u16::from_le_bytes([out[6], out[7]]);
    assert_eq!(count, 3);
    // attachment_id[0] = 0, [1] = 1, [2] = 2 (the vec we supplied).
    assert_eq!(u32::from_le_bytes([out[8], out[9], out[10], out[11]]), 0);
    assert_eq!(u32::from_le_bytes([out[12], out[13], out[14], out[15]]), 1);
    assert_eq!(u32::from_le_bytes([out[16], out[17], out[18], out[19]]), 2);
    assert_eq!(out.len(), 6 + 2 + 3 * 4);
}

// ---- table-navigation ROP round-trips ---------------------------------

#[test]
fn rop_query_position_roundtrip() {
    // Request body: empty (header only).
    let body: Vec<u8> = vec![];
    let mut cur = Buf::new(&body);
    let _ = RopQueryPositionRequest::decode(&mut cur).expect("decode");
    assert_eq!(cur.remaining(), 0);

    // Response: RopId(0x17) · InputHandleIndex · ReturnValue(4) · Num(4) · Den(4).
    let mut out = Vec::new();
    RopQueryPositionResponse {
        input_handle_index: 2,
        return_value: RopErrorCode::Success,
        numerator: 3,
        denominator: 10,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x17);
    assert_eq!(out[1], 2);
    assert_eq!(u32::from_le_bytes([out[6], out[7], out[8], out[9]]), 3);
    assert_eq!(u32::from_le_bytes([out[10], out[11], out[12], out[13]]), 10);
    assert_eq!(out.len(), 2 + 4 + 4 + 4);
}

#[test]
fn rop_seek_row_decode() {
    // Origin(1) + RowCount(4 LE signed) + WantRowMovedCount(1). Forward-by-3.
    let body: Vec<u8> = vec![0x00, 3, 0, 0, 0, 1];
    let mut cur = Buf::new(&body);
    let req = RopSeekRowRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.seek_flags, 0);
    assert_eq!(req.row_count, 3);
    assert_eq!(req.want_row_moved_count, 1);
    assert_eq!(cur.remaining(), 0);

    // Negative (seek-back 2) from the END bookmark (0x02).
    let body2: Vec<u8> = vec![0x02, 0xFE, 0xFF, 0xFF, 0xFF, 0];
    let mut cur2 = Buf::new(&body2);
    let req2 = RopSeekRowRequest::decode(&mut cur2).expect("decode neg");
    assert_eq!(req2.seek_flags, 0x02);
    assert_eq!(req2.row_count, -2);
    assert_eq!(req2.want_row_moved_count, 0);
    assert_eq!(cur2.remaining(), 0);
}

#[test]
fn rop_seek_row_fractional_roundtrip() {
    let body: Vec<u8> = vec![1, 0, 0, 0, 4, 0, 0, 0];
    let mut cur = Buf::new(&body);
    let req = RopSeekRowFractionalRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.numerator, 1);
    assert_eq!(req.denominator, 4);
    let mut out = Vec::new();
    RopSeekRowFractionalResponse {
        input_handle_index: 5,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x1A);
    assert_eq!(out[1], 5);
    assert_eq!(out.len(), 2 + 4);
}

#[test]
fn rop_seek_row_bookmark_decode() {
    // BookmarkSize(2 LE) + Bookmark(4 LE) + RowCount(4 LE signed) +
    // WantRowMovedCount(1) = forward 1 from bookmark 7.
    let body: Vec<u8> = vec![4, 0, 7, 0, 0, 0, 1, 0, 0, 0, 1];
    let mut cur = Buf::new(&body);
    let req = RopSeekRowBookmarkRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.bookmark, 7);
    assert_eq!(req.row_count, 1);
    assert_eq!(req.want_row_moved_count, 1);
    assert_eq!(cur.remaining(), 0, "the whole body is consumed");

    let mut out = Vec::new();
    RopSeekRowBookmarkResponse {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        row_no_longer_visible: 0,
        rows_sought: 1,
        has_sought_less: 0,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x19);
    // RopId + InputHandleIndex + ReturnValue + RowNoLongerVisible +
    // HasSoughtLess + RowsSought.
    assert_eq!(out.len(), 2 + 4 + 1 + 1 + 4);
    assert_eq!(&out[6..8], &[0, 0]);
    assert_eq!(&out[8..12], &1i32.to_le_bytes());
}

#[test]
fn rop_create_bookmark_roundtrip() {
    // [MS-OXCROPS] §2.2.5.11.1: the request is the 3-byte header
    // (RopId · LogonId · InputHandleIndex) with no body.
    let body: Vec<u8> = vec![];
    let mut cur = Buf::new(&body);
    let _ = RopCreateBookmarkRequest::decode(&mut cur).expect("decode");
    assert_eq!(cur.remaining(), 0);

    let mut out = Vec::new();
    RopCreateBookmarkResponse {
        input_handle_index: 9,
        return_value: RopErrorCode::Success,
        bookmark: 0x1234_5678,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x1B);
    assert_eq!(out[1], 9);
    // §2.2.5.11.2: BookmarkSize(2) precedes the Bookmark bytes.
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 4);
    assert_eq!(
        u32::from_le_bytes([out[8], out[9], out[10], out[11]]),
        0x1234_5678
    );
    assert_eq!(out.len(), 2 + 4 + 2 + 4);
}

#[test]
fn rop_find_row_decode_consumes_the_bookmark_tail() {
    // LogonId + InputHandleIndex + FindRowFlags + RestrictionSize(2 LE) +
    // Restriction(1 byte) + BookmarkSize(2 LE) + Bookmark(4 LE).
    let body: Vec<u8> = vec![0, 5, 0, 1, 0, 0xFF, 4, 0, 7, 0, 0, 0];
    let mut cur = Buf::new(&body);
    let req = RopFindRowRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.logon_id, 0);
    assert_eq!(req.input_handle_index, 5);
    assert_eq!(req.find_row_flags, 0);
    assert_eq!(req.restriction, vec![0xFF]);
    assert_eq!(req.bookmark, 7);
    assert_eq!(cur.remaining(), 0, "the whole body is consumed");
}

#[test]
fn rop_free_bookmark_roundtrip() {
    let bm: u32 = 0x1234_5678;
    // BookmarkSize(2 LE) + Bookmark(4 LE).
    let mut body = Vec::new();
    body.extend_from_slice(&4u16.to_le_bytes());
    body.extend_from_slice(&bm.to_le_bytes());
    let mut cur = Buf::new(&body);
    let req = RopFreeBookmarkRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.bookmark, bm);
    assert_eq!(cur.remaining(), 0);

    let mut out = Vec::new();
    RopFreeBookmarkResponse {
        input_handle_index: 4,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x89);
    assert_eq!(out[1], 4);
    assert_eq!(out.len(), 2 + 4);
}

#[test]
fn rop_reset_table_roundtrip() {
    // Request body: empty.
    let body: Vec<u8> = vec![];
    let mut cur = Buf::new(&body);
    let _ = RopResetTableRequest::decode(&mut cur).expect("decode");
    assert_eq!(cur.remaining(), 0);

    let mut out = Vec::new();
    RopResetTableResponse {
        input_handle_index: 7,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x81);
    assert_eq!(out[1], 7);
    assert_eq!(out.len(), 2 + 4);
}

#[test]
fn rop_sort_table_decode() {
    // [MS-OXCROPS] §2.2.5.2.1: SortTableFlags(1) + SortOrderCount(2 LE) +
    // CategoryCount(2 LE) + ExpandedCount(2 LE) + SortOrders[] (each
    // PropertyTag(4) + Order(1), [MS-OXCDATA] §2.13.1).
    let tag = PropertyTag::new(crate::mapi::data::PropertyType::PTYP_STRING, 0x0037);
    let mut tag_bytes = Vec::new();
    tag.encode(&mut tag_bytes);
    let mut body = Vec::new();
    body.push(0x00); // SortTableFlags
    body.extend_from_slice(&1u16.to_le_bytes()); // SortOrderCount
    body.extend_from_slice(&0u16.to_le_bytes()); // CategoryCount
    body.extend_from_slice(&0u16.to_le_bytes()); // ExpandedCount
    body.extend_from_slice(&tag_bytes); // SortOrder.PropertyTag
    body.push(0x01); // SortOrder.Order = descending
    let mut cur = Buf::new(&body);
    let req = RopSortTableRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.sort_flags, 0);
    assert_eq!(req.category_count, 0);
    assert_eq!(req.expanded_count, 0);
    assert_eq!(req.sort_orders.len(), 1);
    assert_eq!(req.sort_orders[0].order, 0x01);
    assert_eq!(req.sort_orders[0].tag, tag);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_restrict_decode_property_restriction() {
    // RestrictFlags(1) + SRestriction: a Property restriction (type 4)
    // RelOp(1)=EQ + Tag(4) + PropertyValue (Integer32: type word + i32).
    let tag = PropertyTag::new(crate::mapi::data::PropertyType::PTYP_INTEGER32, 0x0017);
    let mut tag_bytes = Vec::new();
    tag.encode(&mut tag_bytes);
    let mut rdata = Vec::new();
    rdata.push(crate::mapi::restrict::RestrictionType::Property.to_u8());
    rdata.push(4); // RelOp EQ
    rdata.extend_from_slice(&tag_bytes);
    rdata.extend_from_slice(&tag_bytes); // TaggedValue's own tag
    // PropertyValue in row form: decode_row reads the value per the TAG's
    // property type (Integer32 => 4 LE bytes, NO type-word prefix).
    rdata.extend_from_slice(&42i32.to_le_bytes());
    let mut body = Vec::new();
    body.push(0x00); // restrict flags
    // RestrictionDataSize(2 LE): length of the restriction envelope that
    // follows, so the decoder bounds SRestriction::decode rather than
    // consuming into the next ROP of the chain.
    body.extend_from_slice(&u16::try_from(rdata.len()).unwrap().to_le_bytes());
    body.extend_from_slice(&rdata);
    let mut cur = Buf::new(&body);
    let req = RopRestrictRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.restrict_flags, 0);
    let crate::mapi::restrict::SRestriction::Property {
        relop, tag: rtag, ..
    } = &req.restriction
    else {
        panic!("expected Property restriction, got {:?}", req.restriction);
    };
    assert_eq!(*relop, crate::mapi::restrict::RelOp::EQ);
    assert_eq!(*rtag, tag);
    assert_eq!(cur.remaining(), 0);
}

// ---- FastTransfer / Synchronization codec round-trips ------------------

#[test]
fn rop_fast_transfer_source_get_buffer_roundtrip() {
    // Request: BufferSize(2 LE); MaximumBufferSize(2 LE) only when the
    // extended form 0xBABE is used (§2.2.13.7.1).
    let body: Vec<u8> = vec![0x00, 0x10];
    let mut cur = Buf::new(&body);
    let req = RopFastTransferSourceGetBufferRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.buffer_size, 0x1000);
    assert_eq!(req.maximum_buffer_size, None);
    assert_eq!(cur.remaining(), 0);

    let body: Vec<u8> = vec![0xBE, 0xBA, 0x00, 0x20];
    let mut cur = Buf::new(&body);
    let req = RopFastTransferSourceGetBufferRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.buffer_size, 0xBABE);
    assert_eq!(req.maximum_buffer_size, Some(0x2000));
    assert_eq!(cur.remaining(), 0);

    // Response: RopId(0x4E) · InHandle(1) · RV(4 LE) · TransferStatus(2 LE)
    // · InProgressCount(2) · TotalStepCount(2) · Reserved(1) ·
    // TransferBufferSize(2 LE) · Data.
    let mut out = Vec::new();
    RopFastTransferSourceGetBufferSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        transfer_status: 0,
        in_progress_count: 0,
        total_step_count: 0,
        transfer_buffer_size: 2,
        data: vec![0xAB, 0xCD],
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x4E);
    assert_eq!(out[1], 1);
    // TransferBufferSize is the 2-byte field immediately preceding Data.
    let buf_size_off = out.len() - 2 - 2; // 2 data + 2 size
    assert_eq!(
        u16::from_le_bytes([out[buf_size_off], out[buf_size_off + 1]]),
        2
    );
    assert_eq!(&out[out.len() - 2..], &[0xAB, 0xCD]);
    // RopId(1) + InHandle(1) + RV(4) + Status(2) + InProg(2) + Total(2)
    // + Reserved(1) + Size(2) + Data(2) == 17.
    assert_eq!(out.len(), 17);
}

#[test]
fn rop_fast_transfer_destination_put_buffer_roundtrip() {
    // Request: DataSize(2 LE) + Data.
    let body: Vec<u8> = vec![2, 0, 0xAA, 0xBB];
    let mut cur = Buf::new(&body);
    let req =
        RopFastTransferDestinationPutBufferRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.data, vec![0xAA, 0xBB]);
    assert_eq!(cur.remaining(), 0);

    // Empty-data (end-of-stream) marker.
    let body2: Vec<u8> = vec![0, 0];
    let mut cur2 = Buf::new(&body2);
    let req2 = RopFastTransferDestinationPutBufferRequest::decode_after_ropid(&mut cur2)
        .expect("decode empty");
    assert!(req2.data.is_empty());

    let mut out = Vec::new();
    RopFastTransferDestinationPutBufferResponse {
        input_handle_index: 3,
        return_value: RopErrorCode::Success,
        transfer_status: 3,
        in_progress_count: 0,
        total_step_count: 0,
        buffer_used_size: 0,
    }
    .encode(&mut out, RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER);
    assert_eq!(out[0], 0x54);
    assert_eq!(out[1], 3);
    // §2.2.12.2.2: RopId(1) · InputHandleIndex(1) · ReturnValue(4) ·
    // TransferStatus(2) · InProgressCount(2) · TotalStepCount(2) ·
    // Reserved(1) · BufferUsedSize(2).
    assert_eq!(out.len(), 15);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 3);
    assert_eq!(out[12], 0, "Reserved MUST be 0");

    // The Extended variant keeps the identical layout and echoes its RopId.
    let mut out = Vec::new();
    RopFastTransferDestinationPutBufferResponse {
        input_handle_index: 4,
        return_value: RopErrorCode::DiskError,
        transfer_status: 0,
        in_progress_count: 0,
        total_step_count: 0,
        buffer_used_size: 0,
    }
    .encode(
        &mut out,
        RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER_EXTENDED,
    );
    assert_eq!(out[0], 0x9D);
    // §2.2.12.3.2: the Extended ROP widens BOTH counters to 4 bytes, so the
    // tail is 2 bytes longer than the classic layout.
    assert_eq!(out.len(), 19);
    assert_eq!(u32::from_le_bytes([out[8], out[9], out[10], out[11]]), 0);
    assert_eq!(u32::from_le_bytes([out[12], out[13], out[14], out[15]]), 0);
    assert_eq!(out[16], 0, "Reserved MUST be 0");
    assert_eq!(u16::from_le_bytes([out[17], out[18]]), 0);
}

#[test]
fn rop_fast_transfer_destination_configure_decode() {
    // SourceFmt(1) + SyncFlags(1).
    let body: Vec<u8> = vec![0x00, 0x01];
    let mut cur = Buf::new(&body);
    let req =
        RopFastTransferDestinationConfigureRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.source_operation, 0);
    assert_eq!(req.copy_flags, 1);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_fast_transfer_source_copy_messages_decode() {
    // [MS-OXCROPS] §2.2.12.6.1: MessageIdCount(2 LE)=2 + two 8-byte ids +
    // CopyFlags(1) + SendOptions(1).
    let mut body = Vec::new();
    body.extend_from_slice(&2u16.to_le_bytes());
    body.extend_from_slice(&100u64.to_le_bytes());
    body.extend_from_slice(&200u64.to_le_bytes());
    body.push(0x00); // CopyFlags
    body.push(0x00); // SendOptions
    let mut cur = Buf::new(&body);
    let req = RopFastTransferSourceCopyMessagesRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.copy_flags, 0);
    assert_eq!(req.send_options, 0);
    assert_eq!(req.message_ids, vec![100, 200]);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_fast_transfer_source_copy_to_decode() {
    // Flags(1) + CopyToFlags(1) + TagCount(2)=1 + one PropertyTag.
    let tag = PropertyTag::new(crate::mapi::data::PropertyType::PTYP_STRING, 0x0037);
    let mut tagb = Vec::new();
    tag.encode(&mut tagb);
    let mut body = Vec::new();
    body.push(0x00);
    body.push(0x00);
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&tagb);
    let mut cur = Buf::new(&body);
    let req = RopFastTransferSourceCopyToRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.property_tags.len(), 1);
    assert_eq!(req.property_tags[0], tag);
    assert_eq!(cur.remaining(), 0);
}

#[test]
fn rop_synchronization_configure_decode() {
    // §2.2.13.1.1: SynchronizationType(1) + SendOptions(1) +
    // SynchronizationFlags(2) + RestrictionDataSize(2) + RestrictionData +
    // SynchronizationExtraFlags(4) + PropertyTagCount(2) + PropertyTags.
    let mut body = Vec::new();
    body.push(0x02); // SynchronizationType
    body.push(0x01); // SendOptions
    body.extend_from_slice(&0x0003u16.to_le_bytes()); // SynchronizationFlags
    body.extend_from_slice(&2u16.to_le_bytes()); // RestrictionDataSize
    body.extend_from_slice(&[0xDE, 0xAD]); // RestrictionData
    body.extend_from_slice(&0x0000_0004u32.to_le_bytes()); // ExtraFlags
    body.extend_from_slice(&1u16.to_le_bytes()); // PropertyTagCount
    body.extend_from_slice(&0x0037_0003u32.to_le_bytes()); // PropertyTag
    let mut cur = Buf::new(&body);
    let req = RopSynchronizationConfigureRequest::decode_after_ropid(&mut cur).expect("decode");
    assert_eq!(req.synchronization_type, 0x02);
    assert_eq!(req.send_options, 0x01);
    assert_eq!(req.synchronization_flags, 0x0003);
    assert_eq!(req.restriction_data, vec![0xDE, 0xAD]);
    assert_eq!(req.synchronization_extra_flags, 4);
    assert_eq!(req.property_tags, vec![0x0037_0003]);
    assert_eq!(cur.remaining(), 0, "the whole body is consumed");

    // A restriction length past the buffer is a decode error, never a
    // silently short read that would misalign the following ROPs.
    let mut truncated = Vec::new();
    truncated.push(0x02);
    truncated.push(0x00);
    truncated.extend_from_slice(&0u16.to_le_bytes());
    truncated.extend_from_slice(&64u16.to_le_bytes());
    truncated.extend_from_slice(&[0u8; 4]);
    let mut cur = Buf::new(&truncated);
    assert!(RopSynchronizationConfigureRequest::decode_after_ropid(&mut cur).is_err());
}

#[test]
fn rop_fast_transfer_source_open_response_shape() {
    // The generic open-response envelope [RopId · OutHandle · RV(4)] is
    // used by all four source-copy ROPs + the destination configure. Verify
    // the RopId echoes back through the encode(.., rop_id) parameter.
    let mut out = Vec::new();
    RopFastTransferSourceOpenResponse {
        output_handle_index: 7,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_FOLDER);
    assert_eq!(out[0], 0x4C);
    assert_eq!(out[1], 7);
    assert_eq!(out.len(), 2 + 4);

    let mut out2 = Vec::new();
    RopSynchronizationAckResponse {
        input_handle_index: 4,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out2, RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_CHANGE);
    assert_eq!(out2[0], 0x72);
    assert_eq!(out2[1], 4);
    assert_eq!(out2.len(), 2 + 4);
}

#[test]
fn rop_notify_response_has_four_byte_handle() {
    // MS-OXCROPS §2.2.14.2.1: RopId(1) · NotificationHandle(4 LE) ·
    // ReturnValue(4 LE) · LogonId(1) · NotificationData. Verify the 4-byte
    // handle (the previous phase-1 codec used 1 byte — this is the
    // regression guard for the notification wait deliverable).
    let mut out = Vec::new();
    RopNotifyResponse {
        notification_handle: 0x04030201,
        logon_id: 5,
        notification_data: Vec::new(),
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x2A, "RopId ROP_NOTIFY");
    // NotificationHandle 4 LE bytes
    assert_eq!(&out[1..5], &[0x01, 0x02, 0x03, 0x04]);
    // ReturnValue = Success(0) 4 LE bytes
    assert_eq!(&out[5..9], &[0, 0, 0, 0]);
    assert_eq!(out[9], 5, "LogonId");
    assert_eq!(out.len(), 10);
}

#[test]
fn rop_pending_response_shape() {
    let mut out = Vec::new();
    RopPendingResponse { session_index: 0 }.encode(&mut out);
    assert_eq!(out[0], 0x6E, "RopId ROP_PENDING");
    assert_eq!(&out[1..3], &[0, 0], "SessionIndex 0 LE");
    assert_eq!(out.len(), 3);
}

#[test]
fn notification_data_newmail_shape() {
    // NewMail (0x0002) + 0x8000 message bit: Flags(2 LE) · FolderId(8 LE)
    // · MessageId(8 LE). No ParentFolderId (bit 0x4000 clear) and no Old*
    // (not Moved/Copied).
    let mut out = Vec::new();
    NotificationData {
        notification_flags: 0x8002,
        folder_id: 0x0102030405060708,
        message_id: 0x0A0B0C0D0E0F1011,
        parent_folder_id: None,
        old_folder_id: None,
        old_message_id: None,
        old_parent_folder_id: None,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 2 + 8 + 8);
    assert_eq!(&out[0..2], &0x8002u16.to_le_bytes());
    assert_eq!(&out[2..10], &0x0102030405060708u64.to_le_bytes());
    assert_eq!(&out[10..18], &0x0A0B0C0D0E0F1011u64.to_le_bytes());
}

#[test]
fn notification_data_modified_minimal() {
    // ObjectModified (0x0010)+0x8000: same shape as NewMail (Flags+Folder+
    // Message), no Parent/Old.
    let mut out = Vec::new();
    NotificationData {
        notification_flags: 0x8010,
        folder_id: 42,
        message_id: 7,
        parent_folder_id: None,
        old_folder_id: None,
        old_message_id: None,
        old_parent_folder_id: None,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 18);
    assert_eq!(&out[0..2], &0x8010u16.to_le_bytes());
}

#[test]
fn notification_data_deleted_emits_message_no_parent() {
    // ObjectDeleted (0x0008)+0x8000 (message): Flags+Folder+Message. The
    // ParentFolderId rule requires the search-folder bit (0x4000) for a
    // message event, which is not set here, so ParentFolderId is omitted.
    let mut out = Vec::new();
    NotificationData {
        notification_flags: 0x8008,
        folder_id: 1,
        message_id: 2,
        parent_folder_id: Some(99), // should be IGNORED (bit 0x4000 clear)
        old_folder_id: None,
        old_message_id: None,
        old_parent_folder_id: None,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 18);
}

#[test]
fn notification_data_moved_message_emits_old_message_id() {
    // ObjectMoved (0x0020)+0x8000 message: Flags+Folder+Message+
    // OldFolderId+OldMessageId.
    let mut out = Vec::new();
    NotificationData {
        notification_flags: 0x8020,
        folder_id: 11,
        message_id: 22,
        parent_folder_id: None,
        old_folder_id: Some(33),
        old_message_id: Some(44),
        old_parent_folder_id: Some(55), // ignored for message event
    }
    .encode(&mut out);
    // Flags(2) + Folder(8) + Message(8) + OldFolder(8) + OldMessage(8)
    assert_eq!(out.len(), 2 + 8 + 8 + 8 + 8);
    assert_eq!(&out[18..26], &33u64.to_le_bytes());
    assert_eq!(&out[26..34], &44u64.to_le_bytes());
}

#[test]
fn notification_data_moved_none_old_still_emits_sentinel() {
    // Regression guard (PR #1847 review): a Moved/Copied message event MUST
    // always emit OldFolderId + OldMessageId on the wire even when the
    // caller passes `None` — the client decodes Old* by position, so
    // omitting the bytes would truncate the notification and desync every
    // subsequent ROP in the Execute body. `None` ⇒ sentinel `0`.
    let mut out = Vec::new();
    NotificationData {
        notification_flags: 0x8020,
        folder_id: 1,
        message_id: 2,
        parent_folder_id: None,
        old_folder_id: None,
        old_message_id: None,
        old_parent_folder_id: None,
    }
    .encode(&mut out);
    assert_eq!(
        out.len(),
        2 + 8 + 8 + 8 + 8,
        "Old* bytes always present for Moved"
    );
    assert_eq!(&out[18..26], &0u64.to_le_bytes(), "OldFolderId sentinel 0");
    assert_eq!(&out[26..34], &0u64.to_le_bytes(), "OldMessageId sentinel 0");

    // Copied (0x0040) message event: same mandatory Old* layout.
    let mut out = Vec::new();
    NotificationData {
        notification_flags: 0x8040,
        folder_id: 1,
        message_id: 2,
        parent_folder_id: None,
        old_folder_id: None,
        old_message_id: None,
        old_parent_folder_id: None,
    }
    .encode(&mut out);
    assert_eq!(
        out.len(),
        2 + 8 + 8 + 8 + 8,
        "Old* bytes always present for Copied"
    );
}

#[test]
fn notification_data_folder_event_emits_parent_and_old_parent() {
    // A FOLDER event (bit 0x8000 clear) for ObjectCopied (0x0040) MUST emit
    // ParentFolderId (folder-event rule) + OldFolderId + OldParentFolderId
    // (the folder-event counterpart of OldMessageId). These are unused by the
    // gateway's item-event feed today but the codec must be spec-correct for
    // a future folder-event bridge.
    let mut out = Vec::new();
    NotificationData {
        notification_flags: 0x0040,
        folder_id: 1,
        message_id: 0, // not emitted (0x8000 clear)
        parent_folder_id: Some(7),
        old_folder_id: Some(8),
        old_message_id: Some(99), // ignored for folder event
        old_parent_folder_id: Some(9),
    }
    .encode(&mut out);
    // Flags(2) + Folder(8) [no MessageId: 0x8000 clear] + Parent(8) +
    // OldFolder(8) + OldParent(8) = 34
    assert_eq!(out.len(), 2 + 8 + 8 + 8 + 8);
    assert_eq!(&out[2..10], &1u64.to_le_bytes(), "FolderId");
    assert_eq!(&out[10..18], &7u64.to_le_bytes(), "ParentFolderId");
    assert_eq!(&out[18..26], &8u64.to_le_bytes(), "OldFolderId");
    assert_eq!(&out[26..34], &9u64.to_le_bytes(), "OldParentFolderId");
}

/// ROADMAP P2: `decode_every_rop_body` (the table the `mapi_rop` fuzz target
/// and the junk test below share) must drive every ROP request decoder the
/// `Execute` dispatcher uses. A new dispatcher arm that decodes a request
/// type the table does not know would silently lose fuzz coverage.
#[test]
fn mapi_rop_fuzz_target_covers_every_dispatched_decoder() {
    let handler = include_str!("../handler.rs");
    let rops = include_str!("../rops.rs");
    let table_start = rops
        .find("pub fn decode_every_rop_body")
        .expect("decode_every_rop_body must exist");
    let table_len = rops[table_start..]
        .find("\n}\n")
        .expect("decode_every_rop_body must close");
    let table = &rops[table_start..table_start + table_len];
    let mut types: Vec<String> = Vec::new();
    let mut rest = handler;
    while let Some(pos) = rest.find("Request::") {
        let before = &rest[..pos];
        let start = before
            .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
            .map(|index| index + 1)
            .unwrap_or(0);
        let ty = &before[start..];
        if ty.starts_with("Rop") {
            let ty = format!("{ty}Request");
            if !types.contains(&ty) {
                types.push(ty);
            }
        }
        rest = &rest[pos + "Request::".len()..];
    }
    assert!(
        types.len() >= 70,
        "expected the dispatcher to decode many ROP requests, found {}",
        types.len()
    );
    for ty in types {
        assert!(
            table.contains(&format!("{ty},")),
            "{ty} is decoded by the dispatcher but absent from decode_every_rop_body"
        );
    }
}

/// ROADMAP P2 / AGENTS.md: every ROP request decoder runs on junk bytes
/// without panicking. The fuzz target calls the same table under libFuzzer;
/// this deterministic corpus keeps the guarantee on the normal test gate.
#[test]
fn every_rop_request_decoder_survives_junk_bytes() {
    for len in 0..=8 {
        decode_every_rop_body(&vec![0u8; len]);
        decode_every_rop_body(&vec![0xFFu8; len]);
    }
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for len in [9usize, 16, 31, 64, 127, 255, 1024] {
        let mut data = vec![0u8; len];
        for byte in &mut data {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *byte = (state >> 33) as u8;
        }
        decode_every_rop_body(&data);
    }
    for seed in [
        include_bytes!("../../../fuzz/corpus/mapi_rop/seed_hierarchy.bin").as_slice(),
        include_bytes!("../../../fuzz/corpus/mapi_rop/seed_logoff.bin").as_slice(),
        include_bytes!("../../../fuzz/corpus/mapi_rop/seed_logon.bin").as_slice(),
        include_bytes!("../../../fuzz/corpus/mapi_rop/seed_submit_message.bin").as_slice(),
        include_bytes!("../../../fuzz/corpus/mapi_rop/seed_transport_send.bin").as_slice(),
    ] {
        decode_every_rop_body(seed);
    }
}

/// [MS-OXCROPS] §2.2.6.2.3 / §2.2.6.3.3 / §2.2.6.6.3 / §2.2.6.13.3: a failure
/// response is `RopId · HandleIndex · ReturnValue` and NOTHING else. A success
/// tail emitted on failure makes the client read the next ROP from the wrong
/// offset and desynchronises the whole response chain.
#[test]
fn compose_rop_failure_buffers_are_exactly_six_bytes() {
    let mut out = Vec::new();
    RopSaveChangesMessageSuccess {
        response_handle_index: 1,
        return_value: RopErrorCode::DiskError,
        input_handle_index: 2,
        message_id: 0x1234,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6, "6-byte failure buffer");
    assert_eq!(&out[..2], &[0x0C, 1], "RopId + ResponseHandleIndex");
    assert_eq!(
        &out[2..6],
        &RopErrorCode::DiskError.to_u32().to_le_bytes(),
        "ReturnValue"
    );

    out.clear();
    RopSaveChangesMessageSuccess {
        response_handle_index: 1,
        return_value: RopErrorCode::Success,
        input_handle_index: 2,
        message_id: 0x1234,
    }
    .encode(&mut out);
    assert_eq!(
        out.len(),
        15,
        "success carries InputHandleIndex + MessageId"
    );
    assert_eq!(&out[6..7], &[2]);
    assert_eq!(&out[7..15], &0x1234u64.to_le_bytes());

    out.clear();
    RopCreateMessageSuccess {
        output_handle_index: 3,
        return_value: RopErrorCode::NotEnoughMemory,
        has_message_id: 0,
        message_id: 0,
    }
    .encode(&mut out);
    assert_eq!(
        out.len(),
        6,
        "CreateMessage failure has no HasMessageId byte"
    );

    out.clear();
    RopCreateMessageSuccess {
        output_handle_index: 3,
        return_value: RopErrorCode::Success,
        has_message_id: 0,
        message_id: 0,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 7, "success always carries the HasMessageId byte");

    out.clear();
    RopCreateAttachmentSuccess {
        output_handle_index: 4,
        return_value: RopErrorCode::NotEnoughMemory,
        attachment_id: 9,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6, "CreateAttachment failure has no AttachmentID");

    out.clear();
    RopCreateAttachmentSuccess {
        output_handle_index: 4,
        return_value: RopErrorCode::Success,
        attachment_id: 9,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 10, "success carries AttachmentID");

    out.clear();
    RopReadRecipientsSuccess {
        input_handle_index: 5,
        return_value: RopErrorCode::NotFound,
        row_count: 0,
        rows: Vec::new(),
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6, "ReadRecipients failure has no RowCount");
}

/// [MS-OXCROPS] §2.2.4.2.2: a newly created folder (`IsExistingFolder = 0`)
/// has NO `HasRules`/`IsGhosted`/count fields. Emitting them appended 7 bytes
/// the client parsed as the next ROP in the response chain.
#[test]
fn create_folder_success_omits_the_existing_only_tail() {
    let fresh = RopCreateFolderSuccess {
        output_handle_index: 4,
        return_value: RopErrorCode::Success,
        folder_id: 0x1122_3344_5566_7788,
        is_existing: 0,
        has_rules: 0,
        is_ghosted: 0,
        server_count: 0,
        server_count_unread: 0,
        servers: Vec::new(),
    };
    let mut out = Vec::new();
    fresh.encode(&mut out);
    assert_eq!(
        out.len(),
        1 + 1 + 4 + 8 + 1,
        "RopId · OutputHandleIndex · ReturnValue · FolderId · IsExistingFolder"
    );

    let existing = RopCreateFolderSuccess {
        is_existing: 1,
        has_rules: 1,
        is_ghosted: 0,
        ..fresh
    };
    let mut out = Vec::new();
    existing.encode(&mut out);
    assert_eq!(
        out.len(),
        1 + 1 + 4 + 8 + 1 + 1 + 1,
        "an existing non-ghosted folder adds HasRules + IsGhosted only"
    );

    let ghosted = RopCreateFolderSuccess {
        is_ghosted: 1,
        server_count: 2,
        server_count_unread: 1,
        servers: vec!["gw-a".into(), "gw-b".into()],
        ..existing
    };
    let mut out = Vec::new();
    ghosted.encode(&mut out);
    // §2.2.4.2.2: `ServerCount` NUL-terminated names FOLLOW the two counts. A
    // response that stops at the counts leaves the client reading the next
    // ROP's bytes as the first server name.
    assert_eq!(
        out.len(),
        1 + 1 + 4 + 8 + 1 + 1 + 1 + 2 + 2 + "gw-a".len() + 1 + "gw-b".len() + 1
    );
    assert_eq!(&out[out.len() - 10..], b"gw-a\0gw-b\0");
}

/// [MS-OXCROPS] §2.2.3.10.2: `LongTermIdCount` is a 16-bit field. A 32-bit
/// count shifted every following long-term id by two bytes.
#[test]
fn get_per_user_long_term_ids_success_uses_a_16_bit_count() {
    let resp = RopGetPerUserLongTermIdsSuccess {
        input_handle_index: 2,
        return_value: RopErrorCode::Success,
        long_term_ids: vec![[0x11; 24], [0x22; 24]],
    };
    let mut out = Vec::new();
    resp.encode(&mut out);
    assert_eq!(out.len(), 1 + 1 + 4 + 2 + 48);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 2);
    assert_eq!(&out[8..32], &[0x11u8; 24]);
    assert_eq!(&out[32..56], &[0x22u8; 24]);
}

/// [MS-OXCROPS] §2.2.3.10.1: the request body after `LogonId ·
/// InputHandleIndex` is exactly 16 bytes (`DatabaseGuid`). Consuming a
/// trailing field would eat the next ROP's first bytes.
#[test]
fn get_per_user_long_term_ids_request_consumes_only_the_database_guid() {
    let mut buf = vec![0x00, 0x01];
    buf.extend_from_slice(&[0xABu8; 16]);
    let mut cur = Buf::new(&buf);
    let req = RopGetPerUserLongTermIdsRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.logon_id, 0);
    assert_eq!(req.input_handle_index, 1);
    assert_eq!(cur.remaining(), 0, "the body is exactly 18 bytes");
}

/// [MS-OXCROPS] §2.2.7.3.2 / §2.2.3.6.2 / §2.2.3.5.2 / §2.2.7.8.2 /
/// §2.2.3.4.2 / §2.2.5.12.2 / §2.2.5.5.2: pin the exact success layouts of
/// the metadata responses.
#[test]
fn metadata_response_layouts_match_the_spec() {
    let mut out = Vec::new();
    RopGetAddressTypesSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        address_types: vec!["SMTP".into()],
    }
    .encode(&mut out);
    assert_eq!(
        out,
        [0x49, 1, 0, 0, 0, 0, 1, 0, 5, 0, b'S', b'M', b'T', b'P', 0]
    );

    let mut out = Vec::new();
    RopGetOwningServersSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        servers: vec!["gw".into()],
        cheap_servers_count: 1,
    }
    .encode(&mut out);
    assert_eq!(out, [0x42, 1, 0, 0, 0, 0, 1, 0, 1, 0, b'g', b'w', 0]);

    let mut out = Vec::new();
    RopGetStoreStateSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        store_state: 0,
    }
    .encode(&mut out);
    assert_eq!(out, [0x7B, 1, 0, 0, 0, 0, 0, 0, 0, 0]);

    let mut out = Vec::new();
    RopGetTransportFolderSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        folder_id: 7,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 14);
    assert_eq!(&out[..6], &[0x6D, 1, 0, 0, 0, 0]);
    assert_eq!(&out[6..], &7u64.to_le_bytes());

    let mut out = Vec::new();
    RopGetReceiveFolderTableSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        rows: vec![vec![0x00, 0xAA]],
    }
    .encode(&mut out);
    assert_eq!(&out[..10], &[0x68, 1, 0, 0, 0, 0, 1, 0, 0, 0]);
    assert_eq!(&out[10..], &[0x00, 0xAA]);

    let mut out = Vec::new();
    RopPropertyTagListSuccess {
        rop_id: RopId::ROP_QUERY_COLUMNS_ALL,
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        tags: vec![PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING,
            0x0037,
        )],
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6 + 2 + 4);
    assert_eq!(out[0], 0x37);
    assert_eq!(u16::from_le_bytes([out[6], out[7]]), 1);

    let mut out = Vec::new();
    RopAbortSuccess {
        input_handle_index: 1,
        return_value: RopErrorCode::Success,
        table_status: 0,
    }
    .encode(&mut out);
    assert_eq!(out, [0x38, 1, 0, 0, 0, 0, 0]);
}

/// `RopOpenMessage` success ([MS-OXCROPS] §2.2.6.1.2) is
/// `RopId · OutputHandleIndex · ReturnValue · HasNamedProperties ·
///  SubjectPrefix · NormalizedSubject · RecipientCount · ColumnCount ·
///  RowCount`. A response that stops after `HasNamedProperties` makes the
/// client read the next ROP from the wrong offset.
#[test]
fn rop_open_message_success_carries_the_mandatory_tail() {
    let mut out = Vec::new();
    RopOpenMessageSuccess {
        output_handle_index: 7,
        return_value: RopErrorCode::Success,
        has_named_properties: 0,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x03, "RopId");
    assert_eq!(out[1], 7, "OutputHandleIndex");
    assert_eq!(&out[2..6], &0u32.to_le_bytes(), "ReturnValue");
    assert_eq!(out[6], 0, "HasNamedProperties");
    assert_eq!(out[7], 0, "SubjectPrefix: TypedString with no string");
    assert_eq!(out[8], 0, "NormalizedSubject: TypedString with no string");
    assert_eq!(&out[9..11], &0u16.to_le_bytes(), "RecipientCount");
    assert_eq!(&out[11..13], &0u16.to_le_bytes(), "ColumnCount");
    assert_eq!(out[13], 0, "RowCount");
    assert_eq!(out.len(), 14);
}

/// §2.2.6.1.3: a FAILED `RopOpenMessage` stops at `ReturnValue` — the
/// MessageObjectInformation block must not follow an error, or the client reads
/// the next chained ROP as message metadata.
#[test]
fn rop_open_message_failure_is_the_bare_envelope() {
    let mut out = Vec::new();
    RopOpenMessageSuccess {
        output_handle_index: 7,
        return_value: RopErrorCode::NotFound,
        has_named_properties: 0,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6, "failure buffer ends at ReturnValue");
    assert_eq!(out[0], 0x03, "RopId");
    assert_eq!(out[1], 7, "OutputHandleIndex");
    assert_eq!(
        &out[2..6],
        &RopErrorCode::NotFound.to_u32().to_le_bytes(),
        "ReturnValue"
    );
}

/// §2.2.6.7.3: a FAILED `RopReloadCachedInformation` is the bare envelope too.
#[test]
fn rop_reload_cached_information_failure_is_the_bare_envelope() {
    let mut out = Vec::new();
    RopReloadCachedInformationSuccess {
        input_handle_index: 5,
        return_value: RopErrorCode::NotFound,
        has_named_properties: 0,
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6, "failure buffer ends at ReturnValue");
}

/// §2.2.4.2.3: a FAILED `RopCreateFolder` stops at `ReturnValue`, so a
/// following ROP in the Execute chain is not misaligned.
#[test]
fn rop_create_folder_failure_is_the_bare_envelope() {
    let mut out = Vec::new();
    RopCreateFolderSuccess {
        output_handle_index: 3,
        return_value: RopErrorCode::InvalidParameter,
        folder_id: 0x1122_3344_5566_7788,
        is_existing: 1,
        has_rules: 1,
        is_ghosted: 1,
        server_count: 1,
        server_count_unread: 0,
        servers: Vec::new(),
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6, "failure buffer ends at ReturnValue");
    assert_eq!(out[0], RopId::ROP_CREATE_FOLDER.to_u8());
}

/// §2.2.13.13.3: a FAILED `RopGetLocalReplicaIds` is the bare envelope — no
/// ReplGuid, no GlobalCount.
#[test]
fn rop_get_local_replica_ids_failure_is_the_bare_envelope() {
    let mut out = Vec::new();
    RopGetLocalReplicaIdsSuccess {
        input_handle_index: 2,
        return_value: RopErrorCode::NotEnoughMemory,
        repl_guid: [0xAB; 16],
        global_count: [1, 2, 3, 4, 5, 6],
    }
    .encode(&mut out);
    assert_eq!(out.len(), 6, "failure buffer ends at ReturnValue");
}

/// §2.2.6.11.2: the SetMessageReadFlag success buffer carries
/// `ReadStatusChanged(1)` after `ReturnValue` (private store: no LogonId /
/// ClientData), and the failure buffer stops at `ReturnValue`.
#[test]
fn rop_set_message_read_flag_success_carries_the_status_byte() {
    let mut out = Vec::new();
    RopSetMessageReadFlagSuccess {
        response_handle_index: 4,
        return_value: RopErrorCode::Success,
        read_status_changed: 0,
        logon_id: 0,
        client_data: [0u8; 24],
    }
    .encode(&mut out);
    assert_eq!(out[0], RopId::ROP_SET_MESSAGE_READ_FLAG.to_u8());
    assert_eq!(out[1], 4);
    assert_eq!(&out[2..6], &0u32.to_le_bytes(), "ReturnValue");
    assert_eq!(out[6], 0, "ReadStatusChanged (private logon)");
    assert_eq!(out.len(), 7, "no LogonId/ClientData tail at 0");

    let mut failed = Vec::new();
    RopSetMessageReadFlagSuccess {
        response_handle_index: 4,
        return_value: RopErrorCode::NotFound,
        read_status_changed: 0,
        logon_id: 0,
        client_data: [0u8; 24],
    }
    .encode(&mut failed);
    assert_eq!(failed.len(), 6, "failure buffer ends at ReturnValue");
}

/// §2.2.13.13.2: `ReplGuid(16)` + `GlobalCount(6)` follow the envelope on
/// success and are absent on failure.
#[test]
fn rop_get_local_replica_ids_success_layout() {
    let mut out = Vec::new();
    RopGetLocalReplicaIdsSuccess {
        input_handle_index: 2,
        return_value: RopErrorCode::Success,
        repl_guid: [0xAB; 16],
        global_count: [1, 2, 3, 4, 5, 6],
    }
    .encode(&mut out);
    assert_eq!(out[0], RopId::ROP_GET_LOCAL_REPLICA_IDS.to_u8());
    assert_eq!(out[1], 2);
    assert_eq!(&out[2..6], &0u32.to_le_bytes());
    assert_eq!(&out[6..22], &[0xAB; 16], "ReplGuid");
    assert_eq!(&out[22..28], &[1, 2, 3, 4, 5, 6], "GlobalCount");
    assert_eq!(out.len(), 28);
}

/// §2.2.6.7.2: ReloadCachedInformation carries the same mandatory
/// MessageObjectInformation block as OpenMessage.
#[test]
fn rop_reload_cached_information_success_carries_the_message_block() {
    let mut out = Vec::new();
    RopReloadCachedInformationSuccess {
        input_handle_index: 5,
        return_value: RopErrorCode::Success,
        has_named_properties: 0,
    }
    .encode(&mut out);
    assert_eq!(out[0], RopId::ROP_RELOAD_CACHED_INFORMATION.to_u8());
    assert_eq!(&out[2..6], &0u32.to_le_bytes());
    assert_eq!(
        &out[6..],
        &[0, 0, 0, 0, 0, 0, 0, 0],
        "HasNamedProperties, two empty TypedStrings, RecipientCount, ColumnCount, RowCount"
    );
    assert_eq!(out.len(), 14);
}

/// §2.2.7.9.2: the empty options block is `Reserved=0x01 · OptionsInfoSize=0 ·
/// HelpFileSize=0`; the failure buffer is the bare envelope.
#[test]
fn rop_options_data_success_and_failure_layouts() {
    let mut out = Vec::new();
    RopOptionsDataSuccess {
        input_handle_index: 6,
        return_value: RopErrorCode::Success,
    }
    .encode(&mut out);
    assert_eq!(out[0], 0x6F);
    assert_eq!(out[1], 6);
    assert_eq!(out[6], 0x01, "Reserved MUST be 0x01");
    assert_eq!(&out[7..9], &0u16.to_le_bytes(), "OptionsInfoSize");
    assert_eq!(&out[9..11], &0u16.to_le_bytes(), "HelpFileSize");
    assert_eq!(out.len(), 11);

    let mut failed = Vec::new();
    RopOptionsDataSuccess {
        input_handle_index: 6,
        return_value: RopErrorCode::NotFound,
    }
    .encode(&mut failed);
    assert_eq!(failed.len(), 6);
}

/// §2.2.7.9.1: the NUL-terminated AddressType is consumed and `WantWin32`
/// follows; an unterminated address type is a typed decode error, never a
/// read past the frame.
#[test]
fn rop_options_data_request_consumes_the_address_type_and_want_win32() {
    let body = [0x00, 0x03, b'S', b'M', b'T', b'P', 0x00, 0x01, 0xAA];
    let mut cur = Buf::new(&body);
    let req = RopOptionsDataRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 3);
    assert_eq!(cur.take_remaining(), [0xAA], "chain stays aligned");

    let unterminated = [0x00, 0x03, b'S', b'M'];
    let mut cur = Buf::new(&unterminated);
    assert!(RopOptionsDataRequest::decode(&mut cur).is_err());
}

/// §2.2.12.9.1: `Version(6)` is three little-endian u16s.
#[test]
fn rop_tell_version_request_decodes_three_u16s() {
    let body = [0x00, 0x02, 0x0F, 0x00, 0x01, 0x00, 0x02, 0x00, 0xBB];
    let mut cur = Buf::new(&body);
    let req = RopTellVersionRequest::decode(&mut cur).expect("decode");
    assert_eq!(req.input_handle_index, 2);
    assert_eq!(req.version, [0x000F, 0x0001, 0x0002]);
    assert_eq!(cur.take_remaining(), [0xBB]);
}

// ---------------------------------------------------------------------------
// Spec-table conformance for the ROP inventory ([MS-OXCROPS] §2.2 ROP list).
// ---------------------------------------------------------------------------

const MS_OXCROPS_SPEC: &str = include_str!("../../../exchange_protocols/[MS-OXCROPS].txt");
const ROP_SOURCE: &str = include_str!("../rops.rs");
const HANDLER_SOURCE: &str = include_str!("../handler.rs");

/// ROPs the server sends TO the client (never valid in an `Execute` request
/// buffer) plus `RopLogon`, which the Connect path handles instead of the
/// per-nibble dispatcher.
const SERVER_TO_CLIENT_ROPS: &[&str] = &[
    "ROP_NOTIFY",
    "ROP_PENDING",
    "ROP_BACKOFF",
    "ROP_BUFFER_TOO_SMALL",
    "ROP_LOGON",
];

fn camel_to_screaming_snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() && i != 0 {
            out.push('_');
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

/// `(value, constant name)` for every `pub const ROP_*: Self = Self(0xNN);`.
fn declared_rops() -> Vec<(u8, String)> {
    let mut out = Vec::new();
    for line in ROP_SOURCE.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("pub const ROP_") else {
            continue;
        };
        let Some((name, tail)) = rest.split_once(':') else {
            continue;
        };
        let Some(start) = tail.find("Self(0x") else {
            continue;
        };
        let hex = &tail[start + "Self(0x".len()..];
        let Some(end) = hex.find(')') else { continue };
        if let Ok(value) = u8::from_str_radix(&hex[..end], 16) {
            out.push((value, format!("ROP_{name}")));
        }
    }
    out
}

/// `(value, spec name)` for every `0xNN RopName  section` table row.
fn spec_rops() -> Vec<(u8, String)> {
    let mut out = Vec::new();
    for line in MS_OXCROPS_SPEC.lines() {
        let line = line.trim();
        if !line.starts_with("0x") || !line.contains(" Rop") {
            continue;
        }
        let Some((id, rest)) = line.split_once(' ') else {
            continue;
        };
        let Ok(value) = u8::from_str_radix(&id[2..], 16) else {
            continue;
        };
        let name = rest.split_whitespace().next().unwrap_or_default();
        if name.starts_with("Rop") {
            out.push((value, name.to_string()));
        }
    }
    out
}

/// Identifiers dispatched by the per-nibble dispatchers, keyed by nibble.
fn dispatched_by_nibble() -> Vec<(u8, String)> {
    let mut out = Vec::new();
    for chunk in HANDLER_SOURCE.split("fn dispatch_rop_nibble_").skip(1) {
        let digits: String = chunk.chars().take_while(|c| c.is_ascii_digit()).collect();
        let Ok(nibble) = digits.parse::<u8>() else {
            continue;
        };
        // The chunk must stop at the next function; everything below the last
        // dispatcher belongs to ordinary handlers that also match on RopId.
        let end = chunk
            .find("\nasync fn ")
            .or_else(|| chunk.find("\nfn "))
            .unwrap_or(chunk.len());
        let mut rest = &chunk[..end];
        while let Some(pos) = rest.find("RopId::ROP_") {
            rest = &rest[pos + "RopId::".len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
                .collect();
            let after = rest[name.len()..].trim_start();
            if after.starts_with("=>") {
                out.push((nibble, name.clone()));
            }
            rest = &rest[name.len()..];
        }
    }
    out
}

/// Every ROP the spec defines is a `RopId` constant with the spec's value and
/// the name derived from the spec, and every constant maps back to a spec ROP.
/// A wrong hex value or a renamed ROP silently breaks an `Execute` chain, so
/// this is diffed against the vendored spec text instead of a hand-kept list.
#[test]
fn rop_ids_match_the_spec_table() {
    let spec = spec_rops();
    assert!(spec.len() > 100, "spec table parsed ({} rows)", spec.len());
    let declared = declared_rops();
    assert!(
        declared.len() > 100,
        "constants parsed ({})",
        declared.len()
    );

    for (value, spec_name) in &spec {
        let expected = format!("ROP_{}", camel_to_screaming_snake(&spec_name[3..]));
        let found = declared.iter().find(|(v, _)| v == value);
        let Some((_, name)) = found else {
            panic!("spec ROP 0x{value:02X} {spec_name} has no RopId constant");
        };
        assert_eq!(name, &expected, "0x{value:02X} is {spec_name} in the spec");
    }
    // Reject duplicate values outright: two constants sharing one value make
    // the forward check pass on the first and the reverse check skip the
    // second, so a bogus extra name would slip through unseen.
    let mut seen_values = std::collections::HashSet::new();
    for (value, name) in &declared {
        assert!(
            seen_values.insert(*value),
            "{name} (0x{value:02X}) duplicates another RopId constant's value"
        );
    }
    for (value, name) in &declared {
        if let Some((_, spec_name)) = spec.iter().find(|(v, _)| v == value) {
            // The value is a spec ROP, so the constant's NAME must match the
            // spec too — not merely that some constant with this value exists.
            let expected = format!("ROP_{}", camel_to_screaming_snake(&spec_name[3..]));
            assert_eq!(
                name, &expected,
                "0x{value:02X} is {spec_name} in the spec, so its constant must be {expected}"
            );
            continue;
        }
        // A few ROPs are documented in their own section but marked Reserved
        // in the id table (e.g. 0x9D RopFastTransferDestinationPutBuffer
        // Extended, §2.2.12.3). Accept those only when the spec names them.
        let spec_name = format!(
            "Rop{}",
            name.trim_start_matches("ROP_")
                .split('_')
                .map(|part| {
                    let mut chars = part.chars();
                    match chars.next() {
                        Some(first) => {
                            first.to_ascii_uppercase().to_string()
                                + &chars.as_str().to_ascii_lowercase()
                        }
                        None => String::new(),
                    }
                })
                .collect::<String>()
        );
        assert!(
            MS_OXCROPS_SPEC.contains(&spec_name),
            "{name} (0x{value:02X}) is neither a spec ROP nor a documented section"
        );
    }
}

/// Each dispatched ROP sits in the dispatcher for its own high nibble, and
/// every client-to-server spec ROP is dispatched somewhere.
#[test]
fn every_client_rop_is_dispatched_by_its_own_nibble() {
    let declared = declared_rops();
    let by_nibble = dispatched_by_nibble();
    assert!(
        by_nibble.len() > 60,
        "dispatch arms parsed ({})",
        by_nibble.len()
    );

    for (nibble, name) in &by_nibble {
        let Some((value, _)) = declared.iter().find(|(_, n)| n == name) else {
            panic!("dispatched {name} has no RopId constant");
        };
        assert_eq!(
            value >> 4,
            *nibble,
            "{name} (0x{value:02X}) is wired into dispatch_rop_nibble_{nibble}"
        );
    }
    for (value, spec_name) in spec_rops() {
        let expected = format!("ROP_{}", camel_to_screaming_snake(&spec_name[3..]));
        if SERVER_TO_CLIENT_ROPS.contains(&expected.as_str()) {
            continue;
        }
        assert!(
            by_nibble.iter().any(|(_, n)| n == &expected),
            "client-to-server ROP 0x{value:02X} {spec_name} is not dispatched"
        );
    }
}

/// A `RecipientRow` string is NUL-terminated ([MS-OXCDATA] §2.8.3.2). An
/// embedded NUL in a display name or address must be truncated, not written
/// verbatim (the client would read the tail as the next column).
#[test]
fn recipient_row_strings_truncate_at_an_embedded_nul() {
    let mut with_nul = Vec::new();
    super::encode_recipient_row("a\0b", "x@y", &mut with_nul);
    let mut without = Vec::new();
    super::encode_recipient_row("a", "x@y", &mut without);
    assert_eq!(
        with_nul, without,
        "the embedded NUL and everything after it are dropped"
    );
}

/// [MS-OXCDATA] §2.8.3.2 / §2.8.1.1: `RecipientProperties` is a PropertyRow,
/// so a zero-column `RecipientRow` still ends with the StandardPropertyRow
/// Flag byte (0x00) after `RecipientColumnCount`. Omitting it lets a client
/// read the flag from the next row's bytes (past the declared row size).
#[test]
fn zero_column_recipient_row_carries_the_property_row_flag() {
    let mut row = Vec::new();
    super::encode_recipient_row("", "x@y", &mut row);
    // Flags(2) · "x@y\0" UTF-16 (8) · RecipientColumnCount(2) · Flag(1) = 13.
    assert_eq!(row.len(), 13, "row = flags + email + count + flag");
    assert_eq!(&row[10..12], &0u16.to_le_bytes(), "RecipientColumnCount");
    assert_eq!(row[12], 0x00, "StandardPropertyRow Flag follows the count");
}
