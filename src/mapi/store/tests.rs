use super::{
    ENTRIESKIND_SMTP, ERR_INVALID_TYPE, FILETIME_EPOCH_OFFSET, JmapMailbox, MDB_PROVIDER_UID,
    ONEOFF_PROVIDER_UID, PR_ALL_DAY, PR_APPOINTMENT_SUB_TYPE, PR_ATTACH_DATA_BIN,
    PR_ATTACH_DATA_OBJ, PR_ATTACH_ENCODING, PR_ATTACH_EXTENSION, PR_ATTACH_FILENAME,
    PR_ATTACH_FLAGS, PR_ATTACH_LONG_FILENAME, PR_ATTACH_METHOD, PR_ATTACH_MIME_TAG, PR_ATTACH_NUM,
    PR_ATTACH_SIZE, PR_ATTACHMENT_CONTACTPHOTO, PR_BODY, PR_CHANGE_KEY, PR_CONTENT_COUNT,
    PR_DISPLAY_NAME, PR_ENTRYID, PR_FLAG_STATUS, PR_FOLDER_ID, PR_IMPORTANCE,
    PR_MESSAGE_DELIVERY_TIME, PR_MESSAGE_FLAGS, PR_PREDECESSOR_CHANGE_LIST, PR_READ, PR_SUBJECT,
    PropertyTag, PropertyType, PropertyValue, REPLID, STORE_CHANGE_KEY_NAMESPACE_GUID,
    all_attachment_tags, all_folder_tags, attachment_to_cells, blob_body_parts, change_key_for,
    contact_photo_to_cells, container_class_for, conversation_id_for, delete_tags_to_patch,
    email_attach_nums, email_attachment_by_num, email_to_cells, flag_status_for,
    folder_display_name, folder_id_from_backend, gid_from_object_id, importance_for,
    inline_body_properties, iso8601_to_filetime, mailbox_to_cells, message_entry_id, msgflag,
    object_id_from_gid, object_id_from_parts, oneoff_entry_id, predecessor_change_list_for,
    replid_from_object_id, set_values_to_patch,
};
use crate::jmap::JmapEmail;
use crate::mapi::session::FolderKind;

fn email(subject: &str, seen: bool) -> JmapEmail {
    let mut kws = std::collections::HashMap::new();
    kws.insert("$seen".to_string(), seen);
    JmapEmail {
        id: Some("M-test".to_string()),
        blob_id: None,
        thread_id: Some("T-1".to_string()),
        mailbox_ids: None,
        keywords: Some(kws),
        size: Some(12345),
        received_at: Some("2025-01-01T00:00:00Z".to_string()),
        sent_at: None,
        has_attachment: Some(false),
        from: None,
        to: None,
        cc: None,
        bcc: None,
        reply_to: None,
        subject: Some(subject.to_string()),
        preview: None,
        body_values: None,
        text_body: None,
        html_body: None,
        attachments: None,
        body_structure: None,
        header_raw: None,
        sender: None,
        message_id: Some("id@host".to_string()),
        in_reply_to: None,
        references: None,
    }
}

#[test]
fn folder_id_is_total_and_nonzero() {
    let a = folder_id_from_backend("I");
    let b = folder_id_from_backend("I");
    assert_eq!(a, b);
    assert_ne!(a, 0);
    assert_ne!(folder_id_from_backend("I"), folder_id_from_backend("J"));
}

/// A store-derived ObjectId never enters the CLIENT-GID half of the counter
/// space: bit 47 of its GlobalCounter stays clear, so a `RopGetLocalReplicaIds`
/// reservation (which starts with bit 47 SET) can never name an existing
/// folder or message.
#[test]
fn store_derived_ids_keep_the_client_gid_half_free() {
    for backend in ["ROOT", "I", "J", "inbox", "a@example.com", "", "\u{0}odd"] {
        let id = folder_id_from_backend(backend);
        let counter = gid_from_object_id(id);
        assert_eq!(
            counter & (1 << 47),
            0,
            "counter of {backend:?} entered the client-GID half: {counter:#x}"
        );
        assert!(
            counter <= super::HASH_GID_MASK,
            "counter masked: {counter:#x}"
        );
        assert_eq!(super::replid_from_object_id(id), super::REPLID);
    }
}

#[test]
fn email_subject_cell_string() {
    let e = email("hi", false);
    let tag = PropertyTag::new(PropertyType::PTYP_STRING, PR_SUBJECT);
    let cells = email_to_cells(&e, &[tag], FolderKind::Mail, "I");
    assert_eq!(cells.len(), 1);
    assert!(
        matches!(&cells[0], PropertyValue::String(s) if s == "hi"),
        "got {:?}",
        cells[0]
    );
}

#[test]
fn message_flags_read_bit_set_when_seen() {
    let e = email("s", true);
    let tag = PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_MESSAGE_FLAGS);
    let cells = email_to_cells(&e, &[tag], FolderKind::Mail, "I");
    let PropertyValue::Integer32(flags) = &cells[0] else {
        panic!("expected int32");
    };
    assert!((*flags as u32) & msgflag::READ != 0);
}

#[test]
fn unknown_property_returns_null() {
    let e = email("s", false);
    let tag = PropertyTag::new(PropertyType::PTYP_INTEGER32, 0xFFFF);
    let cells = email_to_cells(&e, &[tag], FolderKind::Mail, "I");
    assert!(matches!(cells[0], PropertyValue::Null));
}

#[test]
fn wrong_type_returns_null() {
    let e = email("s", false);
    // Ask for subject as INTEGER32 — incompatible, server returns NULL.
    let tag = PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_SUBJECT);
    let cells = email_to_cells(&e, &[tag], FolderKind::Mail, "I");
    assert!(matches!(cells[0], PropertyValue::Null));
}

#[test]
fn message_delivery_time_filetime() {
    let e = email("s", false);
    let tag = PropertyTag::new(PropertyType::PTYP_TIME, PR_MESSAGE_DELIVERY_TIME);
    let cells = email_to_cells(&e, &[tag], FolderKind::Mail, "I");
    let PropertyValue::Time(ft) = &cells[0] else {
        panic!("expected time");
    };
    // 2025-01-01T00:00:00Z -> 1704067200_000ms -> in 100-ns ticks + offset
    assert!(*ft > FILETIME_EPOCH_OFFSET as u64);
}

#[test]
fn oneoff_entry_id_has_provider_uid() {
    let id = oneoff_entry_id("u@x.com", "U", ENTRIESKIND_SMTP);
    assert!(id.len() >= 4 + 16 + 2);
    // Provider UID at offset 4
    assert_eq!(&id[4..20], &ONEOFF_PROVIDER_UID);
}

#[test]
fn message_entry_id_shape() {
    let e = email("s", false);
    let id = message_entry_id(&e, "I", FolderKind::Mail);
    // 4 (flags) + 16 (provider uid) + 8 (folder id) + 8 (msg id) + 8 (inst id) = 44
    assert_eq!(id.len(), 44);
    assert_eq!(&id[4..20], &MDB_PROVIDER_UID);
}

#[test]
fn conversation_id_is_16_bytes() {
    let e = email("s", false);
    let id = conversation_id_for(&e);
    assert_eq!(id.len(), 16);
}

#[test]
fn email_change_key_is_valid_xid() {
    // MS-OXCFXICS §2.2.2.2: an XID is NamespaceGuid(16) + LocalId(1..8).
    // The audit §2f.2 change key MUST be a real XID (the old helper emitted
    // a non-conformant 4+4+n blob) so Outlook accepts it for conflict
    // resolution, and MUST carry a non-zero namespace GUID so it is not
    // mistaken for the "no value" sentinel.
    let e = email("s", false);
    let ck = change_key_for(&e);
    assert_eq!(ck.len(), 16 + 8, "XID = 16-byte GUID + 8-byte LocalId");
    assert_ne!(&ck[..16], &[0u8; 16], "namespace GUID must not be all-zero");
    assert_eq!(&ck[..16], &STORE_CHANGE_KEY_NAMESPACE_GUID);
    assert!(
        !ck[16..].iter().all(|&b| b == 0),
        "LocalId must not be all-zero"
    );
}

#[test]
fn email_change_key_differs_on_edit() {
    // Audit §2f.2: an edited message must yield a different change key
    // from the prior revision so a second device to touch it gets a fresh
    // XID rather than re-reading the stale one. RFC 8621 `receivedAt` is a
    // delivery timestamp that does NOT change on edit, so the revision
    // signal is a digest of the mutable fields (keywords, mailboxIds,
    // subject, preview, blobId) the gateway edits via `Email/set`.
    let mut e = email("s", false);
    let ck_a = change_key_for(&e);
    // Flipping the read/flag keyword is exactly what `Email/set` does;
    // the change key MUST flip with it.
    e.keywords
        .as_mut()
        .unwrap()
        .insert("$seen".to_string(), true);
    let ck_b = change_key_for(&e);
    assert_ne!(ck_a, ck_b, "edits to the message must change the key");
    // Mutating the immutable `received_at` (a delivery time the gateway
    // never edits) MUST NOT flip the change key — it is not a revision
    // signal, so re-reading the same revision returns the same XID even
    // if the observer's clock view changed.
    let ck_c = {
        let mut e2 = email("s", false);
        e2.received_at = Some("2029-02-02T00:00:00Z".to_string());
        change_key_for(&e2)
    };
    assert_eq!(
        ck_a, ck_c,
        "immutable received_at is not a revision signal; key must be stable"
    );
    // Same identity across the same revision (deterministic).
    assert_eq!(ck_a, change_key_for(&email("s", false)));
}

#[test]
fn email_predecessor_change_list_is_sized_xid_list() {
    // PR_PREDECESSOR_CHANGE_LIST (MS-OXCFXICS §2.2.2.3): a concatenation
    // of binary-sorted SizedXid structs (= XidSize(1) + XID). For a fresh
    // row we seed the predecessor graph with the row's own change key.
    let e = email("s", false);
    let pcl = predecessor_change_list_for(&e);
    let ck = change_key_for(&e);
    assert!(!pcl.is_empty());
    assert_eq!(usize::from(pcl[0]), ck.len(), "XidSize prefixes the XID");
    assert_eq!(&pcl[1..], &ck[..], "the seeded entry is the change key");
}

#[test]
fn email_cells_emit_change_key_and_predecessor_list() {
    // The cells must surface both PR_CHANGE_KEY (audit §2f.2 main fix)
    // and PR_PREDECESSOR_CHANGE_LIST (audit §2f.2: previously fell through
    // to Null) so Outlook has both halves of the conflict-detection graph.
    let e = email("s", false);
    let cols = [
        PropertyTag::new(PropertyType::PTYP_BINARY, PR_CHANGE_KEY),
        PropertyTag::new(PropertyType::PTYP_BINARY, PR_PREDECESSOR_CHANGE_LIST),
    ];
    let cells = email_to_cells(&e, &cols, FolderKind::Mail, "I");
    assert!(
        matches!(&cells[0], PropertyValue::Binary(b) if b == &change_key_for(&e)),
        "PR_CHANGE_KEY cell mismatch: {:?}",
        cells[0]
    );
    assert!(
        matches!(&cells[1], PropertyValue::Binary(b) if !b.is_empty()),
        "PR_PREDECESSOR_CHANGE_LIST must be a non-empty binary cell, got {:?}",
        cells[1]
    );
    // An incompatible wire-type request degrades to a typed Null rather
    // than emitting binary bytes the client cannot consume.
    let bad = PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_CHANGE_KEY);
    let cells = email_to_cells(&e, &[bad], FolderKind::Mail, "I");
    assert!(matches!(cells[0], PropertyValue::Null));
}

#[test]
fn mailbox_row_columns() {
    let mbx = JmapMailbox {
        id: Some("I".to_string()),
        name: Some("Inbox".to_string()),
        parent_id: None,
        role: Some("inbox".to_string()),
        sort_order: None,
        total_emails: Some(42),
        unread_emails: Some(7),
        total_threads: None,
        unread_threads: None,
        is_subscribed: None,
        share_with: None,
    };
    let cols = vec![
        PropertyTag::new(PropertyType::PTYP_INTEGER64, PR_FOLDER_ID),
        PropertyTag::new(PropertyType::PTYP_STRING, PR_DISPLAY_NAME),
        PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_CONTENT_COUNT),
    ];
    let cells = mailbox_to_cells(&mbx, &cols);
    assert!(matches!(cells[0], PropertyValue::Integer64(_)));
    assert!(matches!(&cells[1], PropertyValue::String(s) if s == "Inbox"));
    assert!(matches!(cells[2], PropertyValue::Integer32(42)));
}

#[test]
fn container_class_for_kinds() {
    assert_eq!(container_class_for(FolderKind::Mail), "IPF.Note");
    assert_eq!(container_class_for(FolderKind::Calendar), "IPF.Appointment");
    assert_eq!(container_class_for(FolderKind::Contacts), "IPF.Contact");
}

#[test]
fn folder_display_name_known_roles() {
    assert_eq!(folder_display_name(Some("inbox"), "x"), "Inbox");
    assert_eq!(folder_display_name(Some("trash"), "x"), "Deleted Items");
    // unknown role -> leaf of backend id
    assert_eq!(folder_display_name(None, "a/b/Custom"), "Custom");
}

#[test]
fn iso8601_to_filetime_stable() {
    let ft_a = iso8601_to_filetime(Some("2025-01-01T00:00:00Z"));
    let ft_b = iso8601_to_filetime(Some("2025-01-01T00:00:00Z"));
    assert_eq!(ft_a, ft_b);
    assert!(iso8601_to_filetime(None).is_none());
    assert!(iso8601_to_filetime(Some("garbage")).is_none());
}

// ---- set_values_to_patch / delete_tags_to_patch (audit gap 2a) ----
// The translator maps the MAPI scalar compose props to JMAP Email/set
// update patches and reports NO_SUPPORT for intrinsic/read-only/body
// props via the PropertyProblem array (MS-OXCDATA 2.7).

fn ttag(id: u16, ty: crate::mapi::data::PropertyType) -> crate::mapi::data::PropertyTag {
    crate::mapi::data::PropertyTag::new(ty, id)
}

#[test]
fn set_values_subject_maps_to_jmap_subject() {
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: ttag(PR_SUBJECT, crate::mapi::data::PropertyType::PTYP_STRING),
        value: PropertyValue::String("Hello".to_string()),
    }];
    let patch = set_values_to_patch(&values);
    assert_eq!(
        patch.patch.get("subject"),
        Some(&serde_json::json!("Hello"))
    );
    assert!(patch.problems.is_empty());
}

#[test]
fn set_values_importance_high_sets_dollar_important() {
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: ttag(
            PR_IMPORTANCE,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        value: PropertyValue::Integer32(2),
    }];
    let patch = set_values_to_patch(&values);
    assert_eq!(
        patch.patch.get("keywords/$important"),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn set_values_importance_normal_clears_dollar_important() {
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: ttag(
            PR_IMPORTANCE,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        value: PropertyValue::Integer32(1),
    }];
    let patch = set_values_to_patch(&values);
    assert_eq!(
        patch.patch.get("keywords/$important"),
        Some(&serde_json::Value::Null)
    );
}

#[test]
fn importance_for_reads_high_when_dollar_important_present() {
    // Symmetry with set_values_to_patch (which writes `$important`) :
    // an email that carries `$important` reads back PR_IMPORTANCE=2
    // (High). The prior impl returned 1, so a set-then-read round trip
    // appeared to drop the importance (cubic review #28).
    let mut e = email("s", true);
    e.keywords
        .as_mut()
        .unwrap()
        .insert("$important".to_string(), true);
    assert_eq!(importance_for(&e), 2);
}

#[test]
fn importance_for_reads_normal_when_absent() {
    let e = email("s", false);
    assert_eq!(importance_for(&e), 1);
}

#[test]
fn flag_status_for_reads_flagged_when_dollar_flagged_present() {
    // Symmetry with set_values_to_patch (which writes `$flagged` for
    // PR_FLAG_STATUS=0x02): an email carrying `$flagged` reads back
    // 0x02. The prior email_to_cells returned a typed Null, so the flag
    // round-tripped as missing (cubic review #29).
    let mut e = email("s", true);
    e.keywords
        .as_mut()
        .unwrap()
        .insert("$flagged".to_string(), true);
    assert_eq!(flag_status_for(&e), 0x02);
}

#[test]
fn flag_status_for_reads_unflagged_when_absent() {
    let e = email("s", false);
    assert_eq!(flag_status_for(&e), 0x00);
}

#[test]
fn set_values_followup_flag_sets_dollar_flagged() {
    // MS-OXOFLAG 2.2.1.1: 0x02 followupFlagged sets the flag.
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: ttag(
            PR_FLAG_STATUS,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        value: PropertyValue::Integer32(0x02),
    }];
    let patch = set_values_to_patch(&values);
    assert_eq!(
        patch.patch.get("keywords/$flagged"),
        Some(&serde_json::json!(true))
    );
}

#[test]
fn set_values_read_maps_to_dollar_seen() {
    // [MS-OXCMSG] §2.2.1.53: PR_READ is the read bit in boolean form. A
    // client that marks read/unread through SetProperties (rather than
    // RopSetMessageReadFlag) must not be silently ignored.
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    for (read, expected) in [
        (true, serde_json::json!(true)),
        (false, serde_json::json!(null)),
    ] {
        let values = vec![TaggedPropertyValue {
            tag: ttag(PR_READ, crate::mapi::data::PropertyType::PTYP_BOOLEAN),
            value: PropertyValue::Boolean(read),
        }];
        let patch = set_values_to_patch(&values);
        assert!(patch.problems.is_empty(), "PR_READ is writable");
        assert_eq!(patch.patch.get("keywords/$seen"), Some(&expected));
    }
}

#[test]
fn set_values_message_flags_maps_only_the_read_bit() {
    // [MS-OXCMSG] §2.2.1.6: only mfRead is a client decision; the other
    // flags are server-owned and must be accepted without a problem (a
    // problem would tell Outlook the whole write failed).
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let with_read = vec![TaggedPropertyValue {
        tag: ttag(
            PR_MESSAGE_FLAGS,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        value: PropertyValue::Integer32((msgflag::READ | msgflag::UNSENT) as i32),
    }];
    let patch = set_values_to_patch(&with_read);
    assert!(patch.problems.is_empty());
    assert_eq!(
        patch.patch.get("keywords/$seen"),
        Some(&serde_json::json!(true))
    );

    let without_read = vec![TaggedPropertyValue {
        tag: ttag(
            PR_MESSAGE_FLAGS,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        value: PropertyValue::Integer32(msgflag::UNSENT as i32),
    }];
    let patch = set_values_to_patch(&without_read);
    assert!(patch.problems.is_empty());
    assert_eq!(
        patch.patch.get("keywords/$seen"),
        Some(&serde_json::json!(null))
    );

    // A non-integer value is a type error, not a silent success.
    let wrong_type = vec![TaggedPropertyValue {
        tag: ttag(
            PR_MESSAGE_FLAGS,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        value: PropertyValue::String8("read".to_string()),
    }];
    let patch = set_values_to_patch(&wrong_type);
    assert_eq!(patch.problems.len(), 1);
    assert_eq!(patch.problems[0].error_code, ERR_INVALID_TYPE);
}

#[test]
fn inline_body_properties_match_rfc8621_body_part_shape() {
    // RFC 8621 §4.1.4: `textBody`/`htmlBody` reference a partId whose
    // content lives in `bodyValues` (an EmailBodyValue object, NOT a bare
    // string) — the shape the previous MAPI bridge got wrong.
    let text = inline_body_properties("hello", false);
    assert_eq!(
        text["textBody"],
        serde_json::json!([{ "partId": "text", "type": "text/plain" }])
    );
    assert_eq!(
        text["bodyValues"]["text"]["value"],
        serde_json::json!("hello")
    );
    assert_eq!(
        text["bodyValues"]["text"]["type"],
        serde_json::json!("text/plain")
    );
    assert_eq!(
        text["bodyValues"]["text"]["isTruncated"],
        serde_json::json!(false)
    );
    assert!(text.get("htmlBody").is_none());

    let html = inline_body_properties("<b>hi</b>", true);
    assert_eq!(
        html["htmlBody"],
        serde_json::json!([{ "partId": "html", "type": "text/html" }])
    );
    assert_eq!(
        html["bodyValues"]["html"]["type"],
        serde_json::json!("text/html")
    );
    assert!(html.get("textBody").is_none());
}

#[test]
fn blob_body_parts_reference_the_uploaded_blob() {
    // An EXISTING message has no `bodyValues` to update, so the edited
    // bytes travel as a blob the part list names (RFC 8621 §4.1.4).
    let text = blob_body_parts("blob-1", false);
    assert_eq!(
        text["textBody"],
        serde_json::json!([{ "blobId": "blob-1", "type": "text/plain" }])
    );
    assert!(text.get("htmlBody").is_none());

    let html = blob_body_parts("blob-2", true);
    assert_eq!(
        html["htmlBody"],
        serde_json::json!([{ "blobId": "blob-2", "type": "text/html" }])
    );
    assert!(html.get("textBody").is_none());
}

#[test]
fn set_values_body_reports_no_support_problem() {
    // PR_BODY (and PR_BODY_HTML) report MAPI_E_NO_SUPPORT because the
    // stream ROPs own body editing; the body must never corrupt a
    // partial patch.
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: ttag(PR_BODY, crate::mapi::data::PropertyType::PTYP_STRING8),
        value: PropertyValue::String8("body".to_string()),
    }];
    let patch = set_values_to_patch(&values);
    assert!(patch.patch.is_empty());
    assert_eq!(patch.problems.len(), 1);
    assert_eq!(patch.problems[0].error_code, 0x8004_0102);
    assert_eq!(patch.problems[0].tag.property_id, PR_BODY);
}

#[test]
fn set_values_readonly_intrinsic_reports_no_support() {
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: ttag(PR_ENTRYID, crate::mapi::data::PropertyType::PTYP_BINARY),
        value: PropertyValue::Binary(vec![0u8; 16]),
    }];
    let patch = set_values_to_patch(&values);
    assert!(patch.patch.is_empty());
    assert_eq!(patch.problems.len(), 1);
    assert_eq!(patch.problems[0].error_code, 0x8004_0102);
}

#[test]
fn set_values_named_property_reports_no_support() {
    // A named property (0x8000 id bit, e.g. PidLidCategories as an MV
    // string) is NOT silently dropped: the translator records a
    // MAPI_E_NO_SUPPORT problem so Outlook knows the write did not
    // persist, rather than believing an uncategorised write succeeded
    // (qodo #7 / cubic #27). Persistence lands in Phase 2 once the
    // named-property GUID/LID table is wired; the MV bytes were already
    // sized-and-skipped by the decoder, so the chain stays byte-aligned.
    use crate::mapi::data::{PropertyValue, TaggedPropertyValue};
    let values = vec![TaggedPropertyValue {
        tag: ttag(0x8001, crate::mapi::data::PropertyType::from_u16(0x101E)),
        value: PropertyValue::Opaque {
            property_type: crate::mapi::data::PropertyType::from_u16(0x101E),
            bytes: vec![1, 0, 0, 0, b'a', 0],
        },
    }];
    let patch = set_values_to_patch(&values);
    assert!(patch.patch.is_empty());
    assert_eq!(patch.problems.len(), 1);
    assert_eq!(patch.problems[0].error_code, 0x8004_0102);
    assert_eq!(patch.problems[0].tag.property_id, 0x8001);
}

#[test]
fn delete_tags_subject_is_no_support_but_mutable_keywords_clear() {
    let tags = [
        ttag(PR_SUBJECT, crate::mapi::data::PropertyType::PTYP_STRING),
        ttag(
            PR_IMPORTANCE,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        ttag(
            PR_FLAG_STATUS,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
    ];
    let patch = delete_tags_to_patch(&tags);
    // PR_SUBJECT is immutable JMAP content: never an `Email/set` `subject`
    // patch, which the backend rejects or discards (a false success).
    assert_eq!(patch.patch.get("subject"), None);
    assert_eq!(
        patch.patch.get("keywords/$important"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(
        patch.patch.get("keywords/$flagged"),
        Some(&serde_json::Value::Null)
    );
    assert_eq!(patch.problems.len(), 1);
    assert_eq!(patch.problems[0].tag.property_id, PR_SUBJECT);
    assert_eq!(patch.problems[0].error_code, 0x8004_0102);
}

#[test]
fn delete_tags_readonly_reports_no_support() {
    let tags = [ttag(
        PR_ENTRYID,
        crate::mapi::data::PropertyType::PTYP_BINARY,
    )];
    let patch = delete_tags_to_patch(&tags);
    assert!(patch.patch.is_empty());
    assert_eq!(patch.problems.len(), 1);
    assert_eq!(patch.problems[0].error_code, 0x8004_0102);
}

// ---- Attachment enumeration + cell materialisation (audit gap §2a) ----

fn att(name: Option<&str>, ct: Option<&str>, size: Option<u64>) -> crate::jmap::JmapAttachment {
    crate::jmap::JmapAttachment {
        id: Some("f-att".to_string()),
        blob_id: Some("B-fatt".to_string()),
        size,
        content_type: ct.map(String::from),
        name: name.map(String::from),
        cid: None,
        disposition: None,
    }
}

fn email_with_attachments(atts: Vec<crate::jmap::JmapAttachment>) -> JmapEmail {
    let mut e = email("with-attachments", false);
    e.attachments = Some(atts);
    e
}

#[test]
fn email_attach_nums_are_sequential_indices() {
    let e = email_with_attachments(vec![att(None, None, None), att(None, None, None)]);
    assert_eq!(email_attach_nums(&e), vec![0, 1]);
    let no = email("none", false);
    assert!(email_attach_nums(&no).is_empty());
}

#[test]
fn email_attachment_by_num_resolves_index() {
    let e = email_with_attachments(vec![
        att(Some("a.pdf"), None, Some(10)),
        att(Some("b.png"), None, Some(20)),
    ]);
    assert_eq!(
        email_attachment_by_num(&e, 1).and_then(|a| a.name.clone()),
        Some("b.png".to_string())
    );
    assert!(email_attachment_by_num(&e, 5).is_none());
}

#[test]
fn attachment_to_cells_materialises_metadata() {
    let a = att(Some("report.pdf"), Some("application/pdf"), Some(4096));
    let cols = [
        ttag(
            PR_ATTACH_NUM,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        ttag(
            PR_ATTACH_LONG_FILENAME,
            crate::mapi::data::PropertyType::PTYP_STRING,
        ),
        ttag(
            PR_ATTACH_MIME_TAG,
            crate::mapi::data::PropertyType::PTYP_STRING,
        ),
        ttag(
            PR_ATTACH_SIZE,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        ttag(
            PR_ATTACH_METHOD,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
    ];
    let cells = attachment_to_cells(&a, 2, &cols);
    assert_eq!(cells.len(), 5);
    let crate::mapi::data::PropertyValue::Integer32(num) = &cells[0] else {
        panic!("attach num");
    };
    assert_eq!(*num, 2);
    let crate::mapi::data::PropertyValue::String(name) = &cells[1] else {
        panic!("long filename");
    };
    assert_eq!(name, "report.pdf");
    let crate::mapi::data::PropertyValue::String(mt) = &cells[2] else {
        panic!("mime tag");
    };
    assert_eq!(mt, "application/pdf");
    let crate::mapi::data::PropertyValue::Integer32(sz) = &cells[3] else {
        panic!("size");
    };
    assert_eq!(*sz, 4096);
    let crate::mapi::data::PropertyValue::Integer32(method) = &cells[4] else {
        panic!("method");
    };
    assert_eq!(*method, 1); // afByValue ([MS-OXCMSG] §2.2.2.9)
}

/// `ttype_matches` accepts `PtypString` and `PtypString8` interchangeably,
/// so the cell must follow the type the CLIENT asked for: a `String8` cell
/// answering a `PtypString` column makes the encoder write a different type
/// than the client's column descriptor.
#[test]
fn attachment_string_cells_follow_the_requested_wire_type() {
    use crate::mapi::data::PropertyType as T;
    use crate::mapi::data::PropertyValue;
    let a = att(Some("report.pdf"), Some("application/pdf"), Some(4096));
    let cols = [
        ttag(PR_ATTACH_LONG_FILENAME, T::PTYP_STRING8),
        ttag(PR_ATTACH_FILENAME, T::PTYP_STRING),
        ttag(PR_ATTACH_EXTENSION, T::PTYP_STRING8),
        ttag(PR_ATTACH_MIME_TAG, T::PTYP_STRING),
    ];
    let cells = attachment_to_cells(&a, 0, &cols);
    assert!(matches!(cells[0], PropertyValue::String8(ref v) if v == "report.pdf"));
    assert!(matches!(cells[1], PropertyValue::String(ref v) if v == "report.pdf"));
    assert!(matches!(cells[2], PropertyValue::String8(ref v) if v == ".pdf"));
    assert!(matches!(cells[3], PropertyValue::String(ref v) if v == "application/pdf"));
    // A non-string request still yields a typed NULL.
    let null = attachment_to_cells(&a, 0, &[ttag(PR_ATTACH_LONG_FILENAME, T::PTYP_INTEGER32)]);
    assert!(matches!(null[0], PropertyValue::Null));
}

/// `RopGetPropertiesAll` on an attachment handle must return the ATTACHMENT
/// tag set: the message list answers every attachment column with a typed
/// NULL, hiding the attach number/method and the contact-photo flag Outlook
/// needs to render a picture.
#[test]
fn all_attachment_tags_exposes_attachment_identity() {
    let tags = all_attachment_tags();
    let has = |id: u16| tags.iter().any(|t| t.property_id == id);
    assert!(has(PR_ATTACH_NUM));
    assert!(has(PR_ATTACH_METHOD));
    assert!(has(PR_ATTACHMENT_CONTACTPHOTO));
    assert!(has(PR_ATTACH_LONG_FILENAME));
    assert!(
        has(PR_ATTACH_DATA_BIN),
        "the streamed payload must be advertised as NotEnoughMemory"
    );
}

#[test]
fn attachment_to_cells_extension_includes_leading_dot() {
    // MS-OXPROPS PidTagAttachExtension: the extension INCLUDING the
    // leading period; empty when the name has no extension.
    let a = att(Some("archive.tar.gz"), None, None);
    let tag = ttag(
        PR_ATTACH_EXTENSION,
        crate::mapi::data::PropertyType::PTYP_STRING8,
    );
    let cells = attachment_to_cells(&a, 0, &[tag]);
    let crate::mapi::data::PropertyValue::String8(ext) = &cells[0] else {
        panic!("extension");
    };
    assert_eq!(ext, ".gz");
    let a2 = att(Some("noext"), None, None);
    let cells2 = attachment_to_cells(&a2, 0, &[tag]);
    let crate::mapi::data::PropertyValue::String8(ext2) = &cells2[0] else {
        panic!("extension no-dot");
    };
    assert_eq!(ext2, "");
}

/// The attachment payload is STREAM-ONLY: a nonempty attachment asked for
/// PR_ATTACH_DATA_BIN via GetProperties must answer the documented
/// property error (NotEnoughMemory) so the client opens a stream instead
/// of reading a zero-length "success" as an empty attachment.
#[test]
fn attachment_to_cells_marks_the_stream_only_payload_with_a_property_error() {
    use crate::mapi::data::PropertyValue;
    let a = att(Some("report.pdf"), Some("application/pdf"), Some(4096));
    let tag = ttag(
        PR_ATTACH_DATA_BIN,
        crate::mapi::data::PropertyType::PTYP_BINARY,
    );
    assert!(
        matches!(
            attachment_to_cells(&a, 0, &[tag])[0],
            PropertyValue::ErrorCode(0x8007_000E)
        ),
        "a nonempty payload is stream-only"
    );
    // An empty attachment is genuinely empty: no error, just a null.
    let empty = att(Some("empty.bin"), None, Some(0));
    assert!(matches!(
        attachment_to_cells(&empty, 0, &[tag])[0],
        PropertyValue::Null
    ));
    // The other requested properties of the same row stay intact.
    let cols = [
        tag,
        ttag(
            PR_ATTACH_LONG_FILENAME,
            crate::mapi::data::PropertyType::PTYP_STRING,
        ),
    ];
    let cells = attachment_to_cells(&a, 0, &cols);
    assert!(matches!(cells[0], PropertyValue::ErrorCode(_)));
    assert!(matches!(&cells[1], PropertyValue::String(s) if s == "report.pdf"));
}

#[test]
fn attachment_to_cells_size_saturates_at_i32_max() {
    // An attachment ≥ 2 GiB must NOT wrap to a negative PR_ATTACH_SIZE;
    // it saturates at i32::MAX so the client sees a large-but-valid size.
    let a = att(Some("big.bin"), None, Some(u64::from(i32::MAX as u32) + 1));
    let tag = ttag(
        PR_ATTACH_SIZE,
        crate::mapi::data::PropertyType::PTYP_INTEGER32,
    );
    let cells = attachment_to_cells(&a, 0, &[tag]);
    let crate::mapi::data::PropertyValue::Integer32(sz) = &cells[0] else {
        panic!("size");
    };
    assert_eq!(*sz, i32::MAX);
}

#[test]
fn contact_photo_to_cells_marks_contact_photo_and_by_value() {
    // AUDIT.MD §28: the contact photo row must advertise
    // PR_ATTACHMENT_CONTACTPHOTO = true and PR_ATTACH_METHOD = 1
    // (attByValue) so Outlook renders it as the contact picture.
    let cp = crate::mapi::session::ContactPhotoAttachment {
        bytes: std::sync::Arc::new(vec![0xFF, 0xD8, 0xFF, 0x00]),
        mime: "image/jpeg".to_string(),
        name: "ContactPicture.jpg".to_string(),
    };
    let cols = [
        ttag(
            PR_ATTACHMENT_CONTACTPHOTO,
            crate::mapi::data::PropertyType::PTYP_BOOLEAN,
        ),
        ttag(
            PR_ATTACH_METHOD,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        ttag(
            PR_ATTACH_SIZE,
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
        ),
        ttag(
            PR_ATTACH_MIME_TAG,
            crate::mapi::data::PropertyType::PTYP_STRING,
        ),
        ttag(
            PR_ATTACH_LONG_FILENAME,
            crate::mapi::data::PropertyType::PTYP_STRING,
        ),
    ];
    let cells = contact_photo_to_cells(&cp, 0, &cols);
    assert!(matches!(
        cells[0],
        crate::mapi::data::PropertyValue::Boolean(true)
    ));
    let crate::mapi::data::PropertyValue::Integer32(method) = &cells[1] else {
        panic!("method");
    };
    assert_eq!(*method, 1);
    let crate::mapi::data::PropertyValue::Integer32(size) = &cells[2] else {
        panic!("size");
    };
    assert_eq!(*size, 4);
    let crate::mapi::data::PropertyValue::String(mime) = &cells[3] else {
        panic!("mime");
    };
    assert_eq!(mime, "image/jpeg");
    let crate::mapi::data::PropertyValue::String(name) = &cells[4] else {
        panic!("name");
    };
    assert_eq!(name, "ContactPicture.jpg");
}

#[test]
fn attachment_to_cells_pr_attach_data_bin_is_never_materialised() {
    // PR_ATTACH_DATA_BIN must NOT materialise via cells (it can be
    // arbitrarily large and is delivered through OpenStream+ReadStream).
    // A typed Null would encode as a ZERO-LENGTH binary with Success —
    // "the attachment is empty" — so the cell carries the property error
    // that tells the client to open a stream instead.
    let a = att(Some("x.bin"), None, Some(8));
    let tag = ttag(
        PR_ATTACH_DATA_BIN,
        crate::mapi::data::PropertyType::PTYP_BINARY,
    );
    let cells = attachment_to_cells(&a, 0, &[tag]);
    assert!(matches!(
        cells[0],
        crate::mapi::data::PropertyValue::ErrorCode(0x8007_000E)
    ));
}

#[test]
fn attachment_to_cells_unknown_tag_is_null() {
    let a = att(Some("y.txt"), None, None);
    let tag = ttag(0xFFFF, crate::mapi::data::PropertyType::PTYP_INTEGER32);
    let cells = attachment_to_cells(&a, 0, &[tag]);
    assert!(matches!(cells[0], crate::mapi::data::PropertyValue::Null));
}

/// Grounds every exported attachment property constant in the in-repo
/// spec text ([MS-OXPROPS] v20250520). A wrong property ID is invisible
/// until a client asks for the tag and silently gets nothing — exactly the
/// class of bug this pins (PidTagAttachDataBinary is 0x3701, and it shares
/// that ID with PidTagAttachDataObject, distinguished by type).
#[test]
fn attachment_property_ids_and_types_match_ms_oxprops() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/exchange_protocols/[MS-OXPROPS].txt"
    );
    let spec = std::fs::read_to_string(path).expect("in-repo [MS-OXPROPS] spec");
    let mut entries: std::collections::HashMap<String, (u16, u32)> =
        std::collections::HashMap::new();
    for chunk in spec.split("\n2.") {
        let Some(id_pos) = chunk.find("Property ID: 0x") else {
            continue;
        };
        let id = u16::from_str_radix(&chunk[id_pos + 15..id_pos + 19], 16).unwrap_or(0);
        let Some(ty_pos) = chunk.find("Data type: Ptyp") else {
            continue;
        };
        let ty_hex = &chunk[ty_pos..];
        let Some(ty_at) = ty_hex.find(", 0x") else {
            continue;
        };
        let ty = u32::from_str_radix(&ty_hex[ty_at + 4..ty_at + 8], 16).unwrap_or(0);
        let Some(alt_pos) = chunk.find("Alternate names:") else {
            continue;
        };
        for line in chunk[alt_pos + "Alternate names:".len()..].lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with("Defining reference") {
                break;
            }
            for word in trimmed.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                if word.starts_with("PR_") {
                    entries.entry(word.to_string()).or_insert((id, ty));
                }
            }
            if !line.starts_with(' ') {
                break;
            }
        }
    }
    assert!(
        entries.len() > 500,
        "spec parse found only {} alternate names",
        entries.len()
    );
    // (constant, expected id, expected [MS-OXPROPS] data type)
    let expected: &[(&str, u16, u32)] = &[
        ("PR_ATTACH_DATA_BIN", PR_ATTACH_DATA_BIN, 0x0102),
        ("PR_ATTACH_DATA_OBJ", PR_ATTACH_DATA_OBJ, 0x000D),
        ("PR_ATTACH_ENCODING", PR_ATTACH_ENCODING, 0x0102),
        ("PR_ATTACH_EXTENSION", PR_ATTACH_EXTENSION, 0x001F),
        ("PR_ATTACH_FILENAME", PR_ATTACH_FILENAME, 0x001F),
        ("PR_ATTACH_LONG_FILENAME", PR_ATTACH_LONG_FILENAME, 0x001F),
        ("PR_ATTACH_MIME_TAG", PR_ATTACH_MIME_TAG, 0x001F),
        ("PR_ATTACH_METHOD", PR_ATTACH_METHOD, 0x0003),
        ("PR_ATTACH_NUM", PR_ATTACH_NUM, 0x0003),
        ("PR_ATTACH_SIZE", PR_ATTACH_SIZE, 0x0003),
        ("PR_ATTACH_FLAGS", PR_ATTACH_FLAGS, 0x0003),
        (
            "PR_ATTACHMENT_CONTACTPHOTO",
            PR_ATTACHMENT_CONTACTPHOTO,
            0x000B,
        ),
    ];
    for (name, id, ty) in expected {
        let (spec_id, spec_ty) = entries
            .get(*name)
            .unwrap_or_else(|| panic!("{name} missing from [MS-OXPROPS]"));
        assert_eq!(
            *id, *spec_id,
            "{name} constant 0x{id:04X} != [MS-OXPROPS] 0x{spec_id:04X}"
        );
        assert_eq!(
            *ty, *spec_ty,
            "{name} is 0x{ty:04X} in [MS-OXPROPS], not 0x{spec_ty:04X}"
        );
    }
}

/// Every `PR_*` property-id constant in this module is either a
/// [MS-OXPROPS] alternate name (so its id must equal the spec's) or a
/// PidLid named property (whose on-wire id is the LID, per the
/// named-property model in `mapi::namedprops`) — or it is listed here with
/// the reason it is a local alias.
///
/// This exists because the constants had drifted badly: a whole family of
/// PSETID_Address LIDs (0x8013 "given name", 0x8015 "title", 0x802B
/// "home URL" — actually PidLidHtml, the HTML body) was being answered in
/// place of the PidTag ids Outlook asks for, so contact fields and the
/// appointment location rendered empty, and `PR_MID` held PidTagFolderId.
/// A constant that is neither a spec name nor a spec LID fails here.
#[test]
fn every_property_id_constant_matches_ms_oxprops_or_is_a_documented_alias() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/exchange_protocols/[MS-OXPROPS].txt"
    );
    let spec = std::fs::read_to_string(path).expect("in-repo [MS-OXPROPS] spec");

    // name -> id, from the "Alternate names:" lines of every PidTag entry.
    let mut by_name: std::collections::HashMap<String, u16> = std::collections::HashMap::new();
    // PidLid canonical name -> (property-set name, LID).
    let mut lids: std::collections::HashMap<String, (String, u32)> =
        std::collections::HashMap::new();
    for chunk in spec.split("\n2.") {
        if let Some(p) = chunk.find("Property ID: 0x") {
            let id = u16::from_str_radix(&chunk[p + 15..p + 19], 16).unwrap_or(0);
            if let Some(ap) = chunk.find("Alternate names:") {
                for line in chunk[ap + "Alternate names:".len()..].lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() || trimmed.starts_with("Defining reference") {
                        break;
                    }
                    for word in trimmed.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                        if word.starts_with("PR_") || word.starts_with("ptag") {
                            by_name.entry(word.to_string()).or_insert(id);
                        }
                    }
                    if !line.starts_with(' ') {
                        break;
                    }
                }
            }
        }
        if let Some(p) = chunk.find("Property long ID (LID): 0x") {
            let lid = u32::from_str_radix(&chunk[p + 26..p + 34], 16).unwrap_or(0);
            if let Some(cn) = chunk.find("Canonical name: ") {
                let canon = chunk[cn + 16..]
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let set = chunk
                    .find("Property set: ")
                    .map(|ps| {
                        chunk[ps + 14..]
                            .lines()
                            .next()
                            .unwrap_or("")
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .to_string()
                    })
                    .unwrap_or_default();
                lids.entry(canon).or_insert((set, lid));
            }
        }
    }
    assert!(
        by_name.len() > 500,
        "spec parse found {} names",
        by_name.len()
    );
    assert!(lids.len() > 300, "spec parse found {} PidLids", lids.len());

    // (constant, PidLid canonical name, expected property set)
    let lid_constants: &[(&str, &str, &str)] = &[
        ("PR_FILE_AS", "PidLidFileUnder", "PSETID_Address"),
        ("PR_FILE_UNDER_ID", "PidLidFileUnderId", "PSETID_Address"),
        (
            "PR_EMAIL1_ADDRESS",
            "PidLidEmail1EmailAddress",
            "PSETID_Address",
        ),
        (
            "PR_EMAIL1_DISPLAY_NAME",
            "PidLidEmail1DisplayName",
            "PSETID_Address",
        ),
        (
            "PR_EMAIL1_ORIGINAL_DISPLAY",
            "PidLidEmail1OriginalDisplayName",
            "PSETID_Address",
        ),
        ("PR_HAS_PICTURE", "PidLidHasPicture", "PSETID_Address"),
        ("LID_LOCATION", "PidLidLocation", "PSETID_Appointment"),
        ("PR_RECURRING", "PidLidRecurring", "PSETID_Appointment"),
        (
            "PR_RECURRENCE_PATTERN",
            "PidLidAppointmentRecur",
            "PSETID_Appointment",
        ),
        ("PR_BUSY_STATUS", "PidLidBusyStatus", "PSETID_Appointment"),
        (
            "PR_RESPONSE_STATUS",
            "PidLidResponseStatus",
            "PSETID_Appointment",
        ),
        (
            "PR_APPOINTMENT_STATE_FLAGS",
            "PidLidAppointmentStateFlags",
            "PSETID_Appointment",
        ),
        (
            "PR_APPOINTMENT_REPLY_TIME",
            "PidLidAppointmentReplyTime",
            "PSETID_Appointment",
        ),
        (
            "PR_APPOINTMENT_SEQUENCE",
            "PidLidAppointmentSequence",
            "PSETID_Appointment",
        ),
        (
            "PR_ALL_DAY",
            "PidLidAppointmentSubType",
            "PSETID_Appointment",
        ),
        ("PR_REMINDER_DELTA", "PidLidReminderDelta", "PSETID_Common"),
        ("PR_REMINDER_TIME", "PidLidReminderTime", "PSETID_Common"),
        ("PR_REMINDER_SET", "PidLidReminderSet", "PSETID_Common"),
        (
            "PR_GLOBAL_OBJECT_ID",
            "PidLidGlobalObjectId",
            "PSETID_Meeting",
        ),
        (
            "PR_CLEAN_GLOBAL_OBJECT_ID",
            "PidLidCleanGlobalObjectId",
            "PSETID_Meeting",
        ),
        (
            "PR_REQUIRED_ATTENDEES",
            "PidLidRequiredAttendees",
            "PSETID_Meeting",
        ),
        (
            "PR_OPTIONAL_ATTENDEES",
            "PidLidOptionalAttendees",
            "PSETID_Meeting",
        ),
    ];
    // (constant, the spec alternate name it is an alias FOR, or "" when
    // MS-OXPROPS has no property at all).
    let local_aliases: &[(&str, &str)] = &[
        ("PR_START", "PR_START_DATE"),
        ("PR_END", "PR_END_DATE"),
        ("PR_ADDRESS_TYPE", "PR_ADDRTYPE"),
        ("PR_HAS_ATTACHMENTS", "PR_HASATTACH"),
        ("PR_SENDER_EMAIL", "PR_SENDER_EMAIL_ADDRESS"),
        (
            "PR_SENT_REPRESENTING_EMAIL",
            "PR_SENT_REPRESENTING_EMAIL_ADDRESS",
        ),
        ("PR_ORGANIZER", "PR_SENT_REPRESENTING_NAME"),
        ("PR_FOLDER_ID", "ptagFID"),
        ("PR_PARENT_FOLDER_ID", "ptagParentFID"),
        ("PR_MID", "ptagMID"),
        ("PR_NATIVE_BODY", "PR_NATIVE_BODY_INFO"),
        ("PR_PRIMARY_TEL", "PR_PRIMARY_TELEPHONE_NUMBER"),
        ("PR_BUSINESS_TEL", "PR_BUSINESS_TELEPHONE_NUMBER"),
        ("PR_HOME_TEL", "PR_HOME_TELEPHONE_NUMBER"),
        ("PR_MOBILE", "PR_MOBILE_TELEPHONE_NUMBER"),
        ("PR_OTHER_TEL", "PR_OTHER_TELEPHONE_NUMBER"),
        ("PR_BUSINESS_FAX", "PR_BUSINESS_FAX_NUMBER"),
        ("PR_HOME_FAX", "PR_HOME_FAX_NUMBER"),
        ("PR_COMPANY_MAIN_TEL", "PR_COMPANY_MAIN_PHONE_NUMBER"),
        ("PR_HOME_URL", "PR_PERSONAL_HOME_PAGE"),
        ("PR_BUSINESS_ADDRESS_CITY", "PR_LOCALITY"),
        ("PR_BUSINESS_ADDRESS_STATE", "PR_STATE_OR_PROVINCE"),
        ("PR_BUSINESS_ADDRESS_POSTAL", "PR_POSTAL_CODE"),
        ("PR_BUSINESS_ADDRESS_COUNTRY", "PR_COUNTRY"),
        ("PR_BUSINESS_ADDRESS_STREET", "PR_STREET_ADDRESS"),
        ("PR_HOME_ADDRESS_POSTAL", "PR_HOME_ADDRESS_POSTAL_CODE"),
        ("PR_HOME_ADDRESS_STATE", "PR_HOME_ADDRESS_STATE_OR_PROVINCE"),
        (
            "PR_OTHER_ADDRESS_STATE",
            "PR_OTHER_ADDRESS_STATE_OR_PROVINCE",
        ),
        ("PR_OTHER_ADDRESS_POSTAL", "PR_OTHER_ADDRESS_POSTAL_CODE"),
        ("PR_CHILD_COUNT", ""),
        ("PR_APPOINTMENT_SUB_TYPE", ""),
    ];

    // Parse this module's own constant definitions.
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/mapi/store.rs"))
        .expect("store.rs");
    let mut checked = 0usize;
    for line in source.lines() {
        let Some(rest) = line.trim_start().strip_prefix("pub const ") else {
            continue;
        };
        let Some((name, value)) = rest.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if !(name.starts_with("PR_") || name.starts_with("LID_")) {
            continue;
        }
        let Some(hex) = value.split_once('=').map(|(_, v)| v.trim()) else {
            continue;
        };
        let Some(hex) = hex.strip_prefix("0x") else {
            // Alias of another constant (e.g. PR_APPOINTMENT_SUB_TYPE).
            continue;
        };
        let hex = hex.trim_end_matches(';').trim();
        let id = u16::from_str_radix(hex, 16).unwrap_or_else(|_| panic!("{name} = {hex}"));
        checked += 1;

        if let Some((_, lid_name, want_set)) = lid_constants.iter().find(|e| e.0 == name) {
            let (set, lid) = lids
                .get(*lid_name)
                .unwrap_or_else(|| panic!("{lid_name} missing from [MS-OXPROPS]"));
            assert_eq!(set, want_set, "{lid_name} is in {set}, not {want_set}");
            let expected = if *lid >= 0x8000 { *lid } else { 0x8000 | *lid };
            assert_eq!(
                u32::from(id),
                expected,
                "{name} = 0x{id:04X} but {lid_name} (LID 0x{lid:04X}) is 0x{expected:04X}"
            );
            continue;
        }
        if let Some((_, alias)) = local_aliases.iter().find(|e| e.0 == name) {
            if !alias.is_empty() {
                let want = by_name
                    .get(*alias)
                    .unwrap_or_else(|| panic!("{alias} missing from [MS-OXPROPS]"));
                assert_eq!(id, *want, "{name} = 0x{id:04X} but {alias} is 0x{want:04X}");
            }
            continue;
        }
        let want = by_name.get(name).unwrap_or_else(|| {
            panic!(
                "{name} = 0x{id:04X} is not an [MS-OXPROPS] alternate name, not a \
                     documented PidLid, and not a listed local alias"
            )
        });
        assert_eq!(
            id, *want,
            "{name} = 0x{id:04X} but [MS-OXPROPS] says 0x{want:04X}"
        );
    }
    assert!(
        checked > 80,
        "only {checked} property constants were checked"
    );
    assert_eq!(
        PR_APPOINTMENT_SUB_TYPE, PR_ALL_DAY,
        "the all-day bit is ONE MS-OXPROPS property"
    );
}

/// A client may ask for the photo cells with PTYP_UNSPECIFIED ("whatever
/// type you have"); the mail attachment converter answers that, so the
/// contact-photo converter must too.
#[test]
fn contact_photo_to_cells_answers_unspecified_types() {
    let cp = crate::mapi::session::ContactPhotoAttachment {
        bytes: std::sync::Arc::new(vec![1, 2, 3]),
        mime: "image/png".to_string(),
        name: "ContactPicture.png".to_string(),
    };
    let cols = [
        ttag(
            PR_ATTACHMENT_CONTACTPHOTO,
            crate::mapi::data::PropertyType::PTYP_UNSPECIFIED,
        ),
        ttag(
            PR_ATTACH_METHOD,
            crate::mapi::data::PropertyType::PTYP_UNSPECIFIED,
        ),
        ttag(
            PR_ATTACH_SIZE,
            crate::mapi::data::PropertyType::PTYP_UNSPECIFIED,
        ),
    ];
    let cells = contact_photo_to_cells(&cp, 0, &cols);
    assert!(matches!(
        cells[0],
        crate::mapi::data::PropertyValue::Boolean(true)
    ));
    assert!(matches!(
        cells[1],
        crate::mapi::data::PropertyValue::Integer32(1)
    ));
    assert!(matches!(
        cells[2],
        crate::mapi::data::PropertyValue::Integer32(3)
    ));
}

fn email_with_bodies(text: Option<&str>, html: Option<&str>) -> JmapEmail {
    let mut e = email("subject", false);
    let mut bv = std::collections::HashMap::new();
    let mut text_body = None;
    let mut html_body = None;
    if let Some(t) = text {
        bv.insert(
            "text".to_string(),
            crate::jmap::JmapBodyValue {
                value: t.to_string(),
                is_encoding_problem: None,
                is_truncated: None,
            },
        );
        text_body = Some(vec![crate::jmap::JmapBodyPart {
            part_id: "text".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/plain".to_string()),
            charset: Some("utf-8".to_string()),
        }]);
    }
    if let Some(h) = html {
        bv.insert(
            "html".to_string(),
            crate::jmap::JmapBodyValue {
                value: h.to_string(),
                is_encoding_problem: None,
                is_truncated: None,
            },
        );
        html_body = Some(vec![crate::jmap::JmapBodyPart {
            part_id: "html".to_string(),
            blob_id: None,
            size: None,
            content_type: Some("text/html".to_string()),
            charset: Some("utf-8".to_string()),
        }]);
    }
    e.body_values = Some(bv);
    e.text_body = text_body;
    e.html_body = html_body;
    e
}

#[test]
fn pr_body_html_stream_is_sanitised() {
    let e = email_with_bodies(
        None,
        Some(r#"<p onclick="alert(1)">Hi<script>alert(2)</script></p>"#),
    );
    let tag = PropertyTag::new(PropertyType::PTYP_STRING, super::PR_BODY_HTML);
    let bytes = super::email_body_stream_bytes(&e, &tag).expect("html bytes");
    let (pairs, remainder) = bytes.as_chunks::<2>();
    assert!(remainder.is_empty(), "UTF-16LE stream has an odd byte");
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    let html = String::from_utf16(&units).expect("UTF-16LE body");
    assert_eq!(html, "<p>Hi</p>");
}

#[test]
fn rtf_compressed_stream_is_a_valid_ms_oxrtfcp_blob() {
    let e = email_with_bodies(Some("Hello world"), Some("<b>Hello</b> world"));
    let tag = PropertyTag::new(PropertyType::PTYP_BINARY, super::PR_RTF_COMPRESSED);
    let bytes = super::email_body_stream_bytes(&e, &tag).expect("rtf bytes");
    // COMPTYPE (bytes 8..12) must be the LZFu compressed tag, proving this is a
    // genuine MS-OXRTFCP stream and not the HTML bytes under the RTF tag.
    assert_eq!(bytes.get(8..12), Some(&[0x4C, 0x5A, 0x46, 0x75][..]));
    let raw = crate::mapi::rtf::decompress(&bytes).expect("valid compressed RTF");
    assert!(raw.starts_with("{\\rtf1"));
    assert!(raw.contains("\\b "), "HTML bold preserved in RTF: {raw}");
    assert!(!raw.contains("<b>Hello</b>"), "must not be raw HTML");
    let plain = crate::mapi::rtf::rtf_to_plain(&raw);
    assert!(plain.contains("Hello world"), "got {plain}");
}

#[test]
fn native_body_names_the_part_the_gateway_holds() {
    use super::native_body_value;
    assert_eq!(native_body_value(&email_with_bodies(None, None)), 0);
    assert_eq!(native_body_value(&email_with_bodies(Some("text"), None)), 1);
    assert_eq!(
        native_body_value(&email_with_bodies(Some("text"), Some("<p>h</p>"))),
        3
    );
    assert_eq!(
        native_body_value(&email_with_bodies(
            Some("text"),
            Some("<script>alert(1)</script>")
        )),
        1
    );
}

#[test]
fn rtf_in_sync_is_false_for_an_over_budget_body() {
    use super::rtf_in_sync;
    // A body over the RTF budget has no synthesised PR_RTF_COMPRESSED stream,
    // so it can never be "in sync" — and the check must not build the RTF.
    let huge = "a".repeat(crate::mapi::rtf::MAX_RTF_BYTES + 1);
    assert!(!rtf_in_sync(&email_with_bodies(Some(&huge), None)));
}

#[test]
fn rtf_in_sync_is_true_and_rtf_compressed_cell_is_binary() {
    use super::rtf_in_sync;
    // Plain-only: the RTF is generated from the plain body, so they agree.
    assert!(rtf_in_sync(&email_with_bodies(Some("text"), None)));
    // HTML-only: `PidTagBody` falls back to markup, so the RTF text (stripped)
    // does NOT equal it — the honest value is FALSE, not a false "in sync".
    assert!(!rtf_in_sync(&email_with_bodies(None, Some("<p>h</p>"))));
    // Both, with the same text: TRUE.
    assert!(rtf_in_sync(&email_with_bodies(Some("h"), Some("<p>h</p>"))));
    // Both, with different text: FALSE.
    assert!(!rtf_in_sync(&email_with_bodies(
        Some("different"),
        Some("<p>h</p>")
    )));

    let e = email_with_bodies(Some("text"), None);
    let in_sync = PropertyTag::new(PropertyType::PTYP_BOOLEAN, super::PR_RTF_IN_SYNC);
    let cells = email_to_cells(&e, &[in_sync], FolderKind::Mail, "I");
    assert!(matches!(cells[0], PropertyValue::Boolean(true)));
    let rtf = PropertyTag::new(PropertyType::PTYP_BINARY, super::PR_RTF_COMPRESSED);
    let cells = email_to_cells(&e, &[rtf], FolderKind::Mail, "I");
    assert!(matches!(
        &cells[0],
        PropertyValue::Binary(b) if b.get(8..12) == Some(&[0x4C, 0x5A, 0x46, 0x75][..])
    ));
}

/// A folder `RopGetPropertiesAll` must answer the FOLDER tag set, not the
/// message one: every message tag is a typed NULL on a mailbox, so the old
/// behaviour reported an empty property list and a blank hierarchy row.
#[test]
fn all_folder_tags_materialise_from_a_mailbox() {
    let mbx = JmapMailbox {
        id: Some("I".to_string()),
        name: Some("Inbox".to_string()),
        parent_id: Some("ROOT".to_string()),
        role: Some("inbox".to_string()),
        sort_order: None,
        total_emails: Some(42),
        unread_emails: Some(7),
        total_threads: None,
        unread_threads: None,
        is_subscribed: None,
        share_with: None,
    };
    let tags = all_folder_tags();
    let cells = mailbox_to_cells(&mbx, &tags);
    let name = tags
        .iter()
        .position(|t| t.property_id == PR_DISPLAY_NAME)
        .expect("display name tag");
    assert!(matches!(&cells[name], PropertyValue::String(s) if s == "Inbox"));
    assert!(
        cells.iter().all(|c| !matches!(c, PropertyValue::Null)),
        "every advertised folder tag is materialised"
    );
}

/// [MS-OXCDATA] §2.2.1.1/§2.2.1.2 + [MS-OXCFXICS] §2.2.2.5: the 8-byte Folder/
/// Message ID wire image is `ReplicaId(2, little-endian)` followed by
/// `GlobalCounter(6, big-endian)`. This asserts the BYTES independently of the
/// helper round-trip, which could otherwise agree on the wrong layout.
#[test]
fn object_id_wire_layout_is_replid_then_big_endian_globcnt() {
    let id = object_id_from_parts(0x49b5, 42);
    let bytes = id.to_le_bytes();
    assert_eq!(
        &bytes[..2],
        &[0xb5, 0x49],
        "ReplicaId is the first two little-endian bytes"
    );
    assert_eq!(
        &bytes[2..],
        &[0x00, 0x00, 0x00, 0x00, 0x00, 0x2a],
        "GlobalCounter is the last six bytes, big-endian"
    );
    assert_eq!(replid_from_object_id(id), 0x49b5);
    assert_eq!(gid_from_object_id(id), 42);

    // The gateway's own folder ids carry REPLID first and round-trip their
    // GlobalCounter through LongTermID-style composition.
    let fid = folder_id_from_backend("ROOT");
    assert_eq!(replid_from_object_id(fid), REPLID);
    assert_eq!(&fid.to_le_bytes()[..2], &REPLID.to_le_bytes());
    let counter = 0x0000_1234_5678_9abc;
    assert_eq!(gid_from_object_id(object_id_from_gid(counter)), counter);
}
