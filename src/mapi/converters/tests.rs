use super::{
    CalendarItem, ContactSource, PR_BUSINESS_TEL, PR_BUSY_STATUS, PR_COMPANY_NAME, PR_DISPLAY_NAME,
    PR_EMAIL_ADDRESS, PR_EMAIL1_DISPLAY_NAME, PR_EMAIL1_ORIGINAL_DISPLAY, PR_END, PR_FILE_AS,
    PR_GIVEN_NAME, PR_GLOBAL_OBJECT_ID, PR_HAS_PICTURE, PR_HOME_ADDRESS_CITY,
    PR_HOME_ADDRESS_STREET, PR_MOBILE, PR_RECURRENCE_PATTERN, PR_RECURRING, PR_START, PR_SUBJECT,
    PR_SURNAME, PropertyType, calendar_to_cells, contact_change_key, contact_to_cells,
    dt_to_filetime, parse_freq, parse_until, store,
};
use crate::mapi::data::{PropertyTag, PropertyValue};

fn ttag(id: u16, ty: PropertyType) -> PropertyTag {
    PropertyTag {
        property_type: ty,
        property_id: id,
    }
}

/// The retained form of a contact row, as the Contacts table stores it.
fn src(vcard: &str) -> ContactSource {
    src_with_cap(vcard, crate::config::DEFAULT_MAX_ATTACHMENT_BYTES)
}

fn src_with_cap(vcard: &str, photo_cap: usize) -> ContactSource {
    ContactSource::new(vcard, "jmap://contacts/c1", photo_cap)
}

/// Stripping the inline photo must not change anything a client diffs:
/// `HasAttachments` still advertises the photo, and the ChangeKey stays the
/// digest of the ORIGINAL text (a recomputed digest would make the whole
/// address book look modified on the next sync).
#[test]
fn contact_source_strips_the_photo_but_keeps_the_change_key() {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let full = format!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:urn:uuid:c1\r\nFN:Jane\r\nPHOTO;ENCODING=b;TYPE=PNG:{png_b64}\r\nTEL;TYPE=cell:+1-555\r\nEND:VCARD\r\n"
    );
    let stripped = src(&full);
    assert!(
        !stripped.vcard.contains("PHOTO"),
        "the retained source must not carry the base64 payload: {}",
        stripped.vcard
    );
    assert!(stripped.vcard.contains("TEL;TYPE=cell:+1-555"));
    assert!(stripped.has_photo, "the photo indicator survives the strip");
    assert_eq!(
        stripped.change_key,
        contact_change_key("urn:uuid:c1", &full),
        "the ChangeKey must stay the digest of the ORIGINAL vCard"
    );

    let cs = vec![
        ttag(store::PR_HAS_ATTACHMENTS, PropertyType::PTYP_BOOLEAN),
        ttag(store::PR_CHANGE_KEY, PropertyType::PTYP_BINARY),
    ];
    let cells = contact_to_cells(&stripped, &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(cells[0], PropertyValue::Boolean(true)));
    assert!(matches!(&cells[1], PropertyValue::Binary(k) if *k == stripped.change_key));
}

/// A folded photo (RFC 6350 §3.2 continuation lines) is removed whole: a
/// leftover continuation would be parsed as a property of its own.
#[test]
fn contact_source_strips_a_folded_photo() {
    let full = "BEGIN:VCARD\nVERSION:3.0\nUID:u\nFN:Jane\nPHOTO;ENCODING=b:AAAA\n BBBB\n CCCC\nEMAIL:jane@example.com\nEND:VCARD\n";
    let stripped = src(full);
    assert!(!stripped.vcard.contains("AAAA"), "{}", stripped.vcard);
    assert!(!stripped.vcard.contains("BBBB"), "{}", stripped.vcard);
    assert!(stripped.vcard.contains("EMAIL:jane@example.com"));
}

fn sample_event() -> CalendarItem {
    use chrono::DateTime;
    CalendarItem {
        uid: "evt-1".into(),
        subject: "Standup".into(),
        description: String::new(),
        location: "Room 1".into(),
        start: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
        end: DateTime::from_timestamp(1_700_003_600, 0).unwrap(),
        all_day: false,
        rrule: None,
        busy_status: Some(2),
        ..default_cal()
    }
}

fn default_cal() -> CalendarItem {
    use chrono::{DateTime, Utc};
    let zero = DateTime::<Utc>::from_timestamp(0, 0).unwrap();
    CalendarItem {
        uid: String::new(),
        subject: String::new(),
        description: String::new(),
        location: String::new(),
        start: zero,
        end: zero,
        all_day: false,
        dtstamp: None,
        timezone: None,
        timezone_blob: None,
        rrule: None,
        duration: None,
        exdates: Vec::new(),
        rdates: Vec::new(),
        organizer_name: None,
        organizer_email: None,
        attendees: Vec::new(),
        categories: Vec::new(),
        busy_status: None,
        sensitivity: None,
        reminder: None,
        response_requested: None,
        disallow_new_time_proposal: None,
        appointment_reply_time: None,
        meeting_status: None,
        response_type: None,
        online_meeting_conf_link: None,
        online_meeting_external_link: None,
        client_uid: None,
        exceptions: Vec::new(),
    }
}

#[test]
fn calendar_to_cells_basic() {
    let ev = sample_event();
    let cs = vec![
        ttag(PR_SUBJECT, PropertyType::PTYP_STRING),
        ttag(PR_START, PropertyType::PTYP_TIME),
        ttag(PR_END, PropertyType::PTYP_TIME),
        ttag(PR_BUSY_STATUS, PropertyType::PTYP_INTEGER32),
        ttag(PR_RECURRING, PropertyType::PTYP_BOOLEAN),
    ];
    let cells = calendar_to_cells(
        &ev,
        &cs,
        store::CALENDAR_BACKEND_ID,
        store::message_id_from_jmap(&ev.uid),
    );
    assert!(matches!(&cells[0], PropertyValue::String(s) if s == "Standup"));
    assert!(matches!(cells[1], PropertyValue::Time(_)));
    assert!(matches!(cells[2], PropertyValue::Time(_)));
    assert!(matches!(cells[3], PropertyValue::Integer32(v) if v == 2));
    assert!(matches!(cells[4], PropertyValue::Boolean(v) if !v));
}

#[test]
fn calendar_mid_and_entry_id_carry_the_scoped_row_id() {
    // Two calendars can hold the same UID; the table gives each row a distinct
    // row id. `PR_MID`/`PR_ENTRYID` MUST therefore be derived from the ROW id,
    // not the bare UID, or opening the id the client was handed resolves to
    // no row.
    let ev = sample_event();
    let row_id = 0xDEAD_BEEFu64;
    let cs = vec![
        ttag(store::PR_MID, PropertyType::PTYP_INTEGER64),
        ttag(store::PR_ENTRYID, PropertyType::PTYP_BINARY),
    ];
    let cells = calendar_to_cells(&ev, &cs, store::CALENDAR_BACKEND_ID, row_id);
    assert!(
        matches!(cells[0], PropertyValue::Integer64(v) if v as u64 == row_id),
        "PR_MID is the scoped row id"
    );
    let PropertyValue::Binary(entry) = &cells[1] else {
        panic!("entry id must be binary");
    };
    // flags(4) + provider uid(16) + folder id(8) + mid(8) + instance(8).
    assert_eq!(entry.len(), 44);
    let mid = u64::from_le_bytes(entry[28..36].try_into().expect("mid"));
    assert_eq!(mid, row_id, "PR_ENTRYID encodes the scoped row id");
}

#[test]
fn calendar_recurring_flag_and_pattern() {
    let mut ev = sample_event();
    ev.rrule = Some("FREQ=DAILY;INTERVAL=2".into());
    let cs = vec![
        ttag(PR_RECURRING, PropertyType::PTYP_BOOLEAN),
        ttag(PR_RECURRENCE_PATTERN, PropertyType::PTYP_BINARY),
    ];
    let cells = calendar_to_cells(
        &ev,
        &cs,
        store::CALENDAR_BACKEND_ID,
        store::message_id_from_jmap(&ev.uid),
    );
    assert!(matches!(cells[0], PropertyValue::Boolean(v) if v));
    if let PropertyValue::Binary(b) = &cells[1] {
        // RecurrenceType (4 LE) = 0 (Daily)
        assert_eq!(&b[..4], &0u32.to_le_bytes());
        // Interval at offset 20 (after RecType[4] + PatType[4] + CalType[4]
        // + FirstDateTime[8]).
        let interval = u32::from_le_bytes(b[20..24].try_into().unwrap());
        assert_eq!(interval, 2);
    } else {
        panic!("recurrence pattern not binary");
    }
}

#[test]
fn recurrence_freq_maps_to_recurrence_type() {
    assert_eq!(parse_freq("FREQ=DAILY").as_recurrence_type(), 0);
    assert_eq!(parse_freq("FREQ=WEEKLY").as_recurrence_type(), 1);
    assert_eq!(parse_freq("FREQ=MONTHLY").as_recurrence_type(), 2);
    assert_eq!(parse_freq("FREQ=YEARLY").as_recurrence_type(), 3);
}

#[test]
fn contact_email1_display_name_and_original_display_name_are_distinct() {
    // [MS-OXOCNTC] §2.2.1.2.1/§2.2.1.2.4: 0x8080 carries the user-readable
    // display name; 0x8084 carries the SMTP address equivalent to Email1
    // (which MUST NOT be the contact's display name).
    let vcard = "BEGIN:VCARD\nVERSION:3.0\nFN:Jane Doe\nN:Doe;Jane;;;\nEMAIL;TYPE=work:jane@example.com\nUID:urn:uuid:abcd\nEND:VCARD";
    let cs = vec![
        ttag(PR_EMAIL1_DISPLAY_NAME, PropertyType::PTYP_STRING),
        ttag(PR_EMAIL1_ORIGINAL_DISPLAY, PropertyType::PTYP_STRING),
    ];
    let cells = contact_to_cells(&src(vcard), &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(&cells[0], PropertyValue::String(s) if s == "Jane Doe"));
    assert!(matches!(&cells[1], PropertyValue::String(s) if s == "jane@example.com"));
}

#[test]
fn contact_to_cells_basic() {
    let vcard = "BEGIN:VCARD\nVERSION:3.0\nFN:Jane Doe\nN:Doe;Jane;;;Ms.\nEMAIL;TYPE=work:jane@example.com\nTEL;TYPE=work,voice:+1-555-1234\nTEL;TYPE=cell:+1-555-9999\nORG:Acme Corp;Engineering\nTITLE:Engineer\nADR;TYPE=home:;;123 Home St;Springfield;IL;62701;USA\nUID:urn:uuid:abcd\nEND:VCARD";
    let cs = vec![
        ttag(PR_FILE_AS, PropertyType::PTYP_STRING),
        ttag(PR_DISPLAY_NAME, PropertyType::PTYP_STRING),
        ttag(PR_GIVEN_NAME, PropertyType::PTYP_STRING),
        ttag(PR_SURNAME, PropertyType::PTYP_STRING),
        ttag(PR_EMAIL_ADDRESS, PropertyType::PTYP_STRING),
        ttag(PR_BUSINESS_TEL, PropertyType::PTYP_STRING),
        ttag(PR_MOBILE, PropertyType::PTYP_STRING),
        ttag(PR_COMPANY_NAME, PropertyType::PTYP_STRING),
        ttag(PR_HOME_ADDRESS_STREET, PropertyType::PTYP_STRING),
        ttag(PR_HOME_ADDRESS_CITY, PropertyType::PTYP_STRING),
        ttag(store::PR_ENTRYID, PropertyType::PTYP_BINARY),
        ttag(store::PR_MID, PropertyType::PTYP_INTEGER64),
    ];
    let cells = contact_to_cells(&src(vcard), &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(&cells[0], PropertyValue::String(s) if s == "Doe, Jane"));
    assert!(matches!(&cells[1], PropertyValue::String(s) if s == "Jane Doe"));
    assert!(matches!(&cells[2], PropertyValue::String(s) if s == "Jane"));
    assert!(matches!(&cells[3], PropertyValue::String(s) if s == "Doe"));
    assert!(matches!(&cells[4], PropertyValue::String(s) if s == "jane@example.com"));
    assert!(matches!(&cells[5], PropertyValue::String(s) if s == "+1-555-1234"));
    assert!(matches!(&cells[6], PropertyValue::String(s) if s == "+1-555-9999"));
    assert!(matches!(&cells[7], PropertyValue::String(s) if s == "Acme Corp"));
    assert!(matches!(&cells[8], PropertyValue::String(s) if s == "123 Home St"));
    assert!(matches!(&cells[9], PropertyValue::String(s) if s == "Springfield"));
    assert!(matches!(&cells[10], PropertyValue::Binary(_)));
    // The wire MID IS the published row id, not a hash of the vCard UID:
    // a client that stores it and re-opens the contact must land on the
    // same row (and so on its photo).
    assert!(
        matches!(cells[11], PropertyValue::Integer64(7)),
        "PR_MID must echo the row id the table published"
    );
    // The entry id embeds the SAME id (offset 4 flags + 16 provider uid +
    // 8 folder id, then the message id little-endian).
    let PropertyValue::Binary(entry) = &cells[10] else {
        panic!("entry id");
    };
    assert_eq!(
        u64::from_le_bytes(entry[28..36].try_into().expect("8 bytes")),
        7,
        "the entry id must carry the row id, or opening by EntryID misses the row"
    );
}

/// [MS-OXOCNTC] §2.2.1.8.1: `PidLidHasPicture` (PSETID_Address LID
/// 0x8015) is TRUE exactly when the contact carries a photo, and FALSE
/// otherwise — never absent, so Outlook's contact card can decide whether
/// to request the picture attachment.
#[test]
fn contact_has_picture_reflects_the_photo() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let with =
        format!("BEGIN:VCARD\nVERSION:3.0\nFN:Jane\nPHOTO;ENCODING=b;TYPE=PNG:{png}\nEND:VCARD");
    let without = "BEGIN:VCARD\nVERSION:3.0\nFN:Jane\nEND:VCARD";
    let cs = vec![
        ttag(PR_HAS_PICTURE, PropertyType::PTYP_BOOLEAN),
        ttag(PR_HAS_PICTURE, PropertyType::PTYP_UNSPECIFIED),
    ];
    let cells = contact_to_cells(&src(&with), &cs, store::CONTACTS_BACKEND_ID, 1);
    assert!(
        matches!(cells[0], PropertyValue::Boolean(true)),
        "{cells:?}"
    );
    assert!(
        matches!(cells[1], PropertyValue::Boolean(true)),
        "{cells:?}"
    );
    let cells = contact_to_cells(&src(without), &cs, store::CONTACTS_BACKEND_ID, 1);
    assert!(
        matches!(cells[0], PropertyValue::Boolean(false)),
        "{cells:?}"
    );
}

#[test]
fn contact_file_as_fallback_uses_fn_when_no_n() {
    let vcard = "BEGIN:VCARD\nVERSION:3.0\nFN:Only FN\nEMAIL:a@b.com\nEND:VCARD";
    let cs = vec![ttag(PR_FILE_AS, PropertyType::PTYP_STRING)];
    let cells = contact_to_cells(&src(vcard), &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(&cells[0], PropertyValue::String(s) if s == "Only FN"));
}

#[test]
fn contact_unknown_tag_is_null() {
    let vcard = "BEGIN:VCARD\nVERSION:3.0\nFN:Jane\nEND:VCARD";
    let cs = vec![ttag(0xFFFE, PropertyType::PTYP_STRING)];
    let cells = contact_to_cells(&src(vcard), &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(cells[0], PropertyValue::Null));
}

/// A contact with an INLINE photo must advertise the virtual attachment
/// (PR_HAS_ATTACHMENTS + mfHasAttach) so the client fetches it; a remote
/// reference must not.
#[test]
fn contact_photo_sets_has_attachments_and_flag() {
    // A COMPLETE inline image (1x1 PNG) is the only value that advertises
    // the virtual attachment, because only it can actually be served.
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let with_photo =
        format!("BEGIN:VCARD\nVERSION:3.0\nFN:Jane\nPHOTO;ENCODING=b:{png_b64}\nEND:VCARD");
    let cs = vec![
        ttag(store::PR_HAS_ATTACHMENTS, PropertyType::PTYP_BOOLEAN),
        ttag(store::PR_MESSAGE_FLAGS, PropertyType::PTYP_INTEGER32),
    ];
    let cells = contact_to_cells(&src(&with_photo), &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(cells[0], PropertyValue::Boolean(true)));
    assert!(matches!(cells[1], PropertyValue::Integer32(0x10)));

    // An inline value that decodes but is NOT an image must not advertise
    // an attachment the client could never read.
    let junk = "BEGIN:VCARD\nVERSION:3.0\nFN:Jane\nPHOTO;ENCODING=b:AAAA\nEND:VCARD";
    let cells = contact_to_cells(&src(junk), &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(cells[0], PropertyValue::Boolean(false)));
    assert!(matches!(cells[1], PropertyValue::Integer32(0)));

    let remote = "BEGIN:VCARD\nVERSION:3.0\nFN:Jane\nPHOTO:https://example.com/p.png\nEND:VCARD";
    let cells = contact_to_cells(&src(remote), &cs, store::CONTACTS_BACKEND_ID, 7);
    assert!(matches!(cells[0], PropertyValue::Boolean(false)));
    assert!(matches!(cells[1], PropertyValue::Integer32(0)));
}

/// CR6: PR_CHANGE_KEY must differ when the vCard body changes, so Outlook
/// detects edits (a UID-only key would hide them).
#[test]
fn contact_change_key_differs_on_body_edit() {
    let v1 = "BEGIN:VCARD\nVERSION:3.0\nFN:Jane Doe\nEMAIL:jane@example.com\nUID:urn:uuid:xyz\nEND:VCARD";
    let v2 =
        "BEGIN:VCARD\nVERSION:3.0\nFN:Jane Doe\nEMAIL:jane@other.com\nUID:urn:uuid:xyz\nEND:VCARD";
    let cs = vec![
        ttag(store::PR_CHANGE_KEY, PropertyType::PTYP_BINARY),
        ttag(store::PR_RECORD_KEY, PropertyType::PTYP_BINARY),
    ];
    let c1 = contact_to_cells(&src(v1), &cs, store::CONTACTS_BACKEND_ID, 7);
    let c2 = contact_to_cells(&src(v2), &cs, store::CONTACTS_BACKEND_ID, 7);
    let (PropertyValue::Binary(k1), PropertyValue::Binary(k2)) = (&c1[1], &c2[1]) else {
        panic!("expected binary record key");
    };
    // Change key must change with the body ...
    assert_ne!(c1[0], c2[0], "change key should differ when body edits");
    // ... but the record key (stable UID) stays the same.
    assert_eq!(k1, k2, "record key should be stable across edits");
}

/// Q3/CR1: a compact-basic UNTIL bound rounds through the recurrence
/// blob as a real EndTime + the END_DATE flag (AdditionalFlags bit 0x01),
/// and parse_until now resolves compact "20251231T235959Z".
#[test]
fn recurrence_until_set_end_date_flag_and_endtime() {
    let mut ev = sample_event();
    ev.rrule = Some("FREQ=DAILY;INTERVAL=1;UNTIL=20251231T235959Z".into());
    let cs = vec![ttag(PR_RECURRENCE_PATTERN, PropertyType::PTYP_BINARY)];
    let cells = calendar_to_cells(
        &ev,
        &cs,
        store::CALENDAR_BACKEND_ID,
        store::message_id_from_jmap(&ev.uid),
    );
    let PropertyValue::Binary(b) = &cells[0] else {
        panic!("expected binary recurrence pattern");
    };
    // Layout: RecType4 Pat4 Cal4 First8 Interval4 Week4 FirstDOW4 Outer4
    // Flags4 PatternSpecific8 EndTime8 OccCount4 ModCount4 DelCount4
    // => AdditionalFlags at 36, EndTime at 48, OccCount 56, ModCount 60,
    // DelCount 64.
    let flags = u32::from_le_bytes(b[36..40].try_into().unwrap());
    assert_eq!(flags & 0x01, 0x01, "END_DATE flag must be set for UNTIL");
    let end_time = u64::from_le_bytes(b[48..56].try_into().unwrap());
    assert_ne!(end_time, 0, "EndTime must be non-zero for UNTIL");
    let until_ft = parse_until(ev.rrule.as_deref().unwrap())
        .and_then(dt_to_filetime)
        .unwrap();
    assert_eq!(end_time, until_ft);
    let count = u32::from_le_bytes(b[56..60].try_into().unwrap());
    assert_eq!(count, 0);
    let mod_count = u32::from_le_bytes(b[60..64].try_into().unwrap());
    assert_eq!(mod_count, 0);
    let del_count = u32::from_le_bytes(b[64..68].try_into().unwrap());
    assert_eq!(del_count, 0);
    assert_eq!(b.len(), 68);
}

/// CR1: a COUNT=... series leaves EndTime 0 and stamps OccurrenceCount.
#[test]
fn recurrence_count_stamps_occurrence_count() {
    let mut ev = sample_event();
    ev.rrule = Some("FREQ=DAILY;INTERVAL=1;COUNT=5".into());
    let cs = vec![ttag(PR_RECURRENCE_PATTERN, PropertyType::PTYP_BINARY)];
    let cells = calendar_to_cells(
        &ev,
        &cs,
        store::CALENDAR_BACKEND_ID,
        store::message_id_from_jmap(&ev.uid),
    );
    let PropertyValue::Binary(b) = &cells[0] else {
        panic!("expected binary recurrence pattern");
    };
    let flags = u32::from_le_bytes(b[36..40].try_into().unwrap());
    assert_eq!(flags & 0x01, 0, "no END_DATE flag for COUNT series");
    let end_time = u64::from_le_bytes(b[48..56].try_into().unwrap());
    assert_eq!(end_time, 0, "EndTime must be 0 for COUNT series");
    let count = u32::from_le_bytes(b[56..60].try_into().unwrap());
    assert_eq!(count, 5);
}

/// Q2: EXDATE deletions are serialised into the DeletedInstanceDates
/// array, keeping the blob structurally consistent (the decoder reads
/// exactly DeletedInstanceCount FILETIMEs after the count).
#[test]
fn recurrence_exdates_serialised_as_deleted_instances() {
    use chrono::TimeZone;
    let mut ev = sample_event();
    ev.rrule = Some("FREQ=DAILY;INTERVAL=1".into());
    ev.exdates = vec![
        chrono::Utc.with_ymd_and_hms(2025, 1, 2, 9, 0, 0).unwrap(),
        chrono::Utc.with_ymd_and_hms(2025, 1, 3, 9, 0, 0).unwrap(),
    ];
    let cs = vec![ttag(PR_RECURRENCE_PATTERN, PropertyType::PTYP_BINARY)];
    let cells = calendar_to_cells(
        &ev,
        &cs,
        store::CALENDAR_BACKEND_ID,
        store::message_id_from_jmap(&ev.uid),
    );
    let PropertyValue::Binary(b) = &cells[0] else {
        panic!("expected binary recurrence pattern");
    };
    let del_count = u32::from_le_bytes(b[64..68].try_into().unwrap());
    assert_eq!(del_count, 2);
    // DeletedInstanceDates follow at offset 68, one 8-byte FT each.
    assert_eq!(b.len(), 68 + (2 * 8));
    let ft0 = u64::from_le_bytes(b[68..76].try_into().unwrap());
    let ft1 = u64::from_le_bytes(b[76..84].try_into().unwrap());
    assert_ne!(ft0, 0);
    assert_ne!(ft1, 0);
    assert_ne!(ft0, ft1);
}

/// CR5: the GlobalObjectId now carries the full MS-OXOCAL ByteArrayID
/// structure, starting with the fixed meeting-namespace id.
#[test]
fn global_object_id_has_full_byte_array_id() {
    let ev = sample_event();
    let cs = vec![ttag(PR_GLOBAL_OBJECT_ID, PropertyType::PTYP_BINARY)];
    let cells = calendar_to_cells(
        &ev,
        &cs,
        store::CALENDAR_BACKEND_ID,
        store::message_id_from_jmap(&ev.uid),
    );
    let PropertyValue::Binary(b) = &cells[0] else {
        panic!("expected binary global object id");
    };
    // Fixed 16-byte ByteArrayID per MS-OXOCAL §2.2.5.2.
    const EXPECTED: [u8; 16] = [
        0x04, 0x00, 0x00, 0x00, 0x82, 0x00, 0xE0, 0x00, 0x74, 0xC5, 0xB7, 0x10, 0x1A, 0x82, 0xE0,
        0x08,
    ];
    assert_eq!(&b[..16], &EXPECTED);
    // Year(2) Month(1) Day(1) CreationTime(8) Reserved(8) Size(4) Data[n]
    // NUL — Size is at 16+2+1+1+8+8 = 36, Data follows.
    assert!(b.len() >= 41);
    let size = u32::from_le_bytes(b[36..40].try_into().unwrap()) as usize;
    assert_eq!(size, sample_event().uid.len());
    assert_eq!(&b[40..40 + size], sample_event().uid.as_bytes());
    assert_eq!(b[b.len() - 1], 0);
}

/// The advertised `HasAttachments` and the served attachment table must agree:
/// a photo the EFFECTIVE cap refuses must not set the indicator. Mutation
/// caught: classifying the photo against `DEFAULT_MAX_ATTACHMENT_BYTES`
/// regardless of the configured ceiling (the pre-fix behaviour), which
/// advertised an attachment `RopGetAttachmentTable` then answered empty.
#[test]
fn contact_source_classifies_the_photo_against_the_effective_cap() {
    use base64::Engine as _;

    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(png_b64)
        .expect("valid base64");
    let vcard = format!(
        "BEGIN:VCARD\nVERSION:3.0\nUID:c1\nFN:Jane\nPHOTO;ENCODING=b;TYPE=PNG:{png_b64}\nEND:VCARD\n"
    );
    assert!(
        src_with_cap(&vcard, decoded.len()).has_photo,
        "a photo exactly at the cap must be advertised"
    );
    assert!(
        !src_with_cap(&vcard, decoded.len() - 1).has_photo,
        "a photo one byte over the effective cap must NOT be advertised"
    );
}
