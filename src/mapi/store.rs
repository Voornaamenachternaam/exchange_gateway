// src/mapi/store.rs
//
// The bridge between MAPI property tags and the Stalwart backends
// (JMAP/CalDAV/CardDAV). The dispatcher in `handler.rs` uses this module to:
//   * turn a JMAP `Mailbox` role into a MAPI `FolderKind` + synthetic 64-bit
//     folder id,
//   * turn a JMAP `JmapEmail` (or a parsed vCard / iCalendar event) into the
//     ordered `PropertyValue` cells a `RopQueryRows`/`RopGetPropertiesSpecific`
//     response serialises for the requested column set.
//
// This module is deliberately free of async / network I/O so it is fully
// unit-testable: backend-fetch happens in `handler.rs` which hands typed
// backend objects (`JmapEmail`, `JmapMailbox`, parsed vCard/iCalendar) to
// the pure converters here. This keeps the conversion logic auditable
// against MS-OXCDATA and the []MS-OXPROPS] property table without dragging
// the JMAP/CardDAV stack into the unit tests.
//
// The property-id constants below are the well-known `PidTag*` identifiers
// the Outlook client queries on mail table rows and message GetProperties;
// they come straight from []MS-OXPROPS] and are stable across Outlook builds.
// Named properties (the 0x8000-bit set) Outlook synthesises per-mailbox are
// resolved lazily and returned as `PropertyValue::Null` until the named-property
// table is wired in Phase 2.

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use crate::jmap::{JmapEmail, JmapMailbox};
use crate::mapi::data::{PropertyRowEntry, PropertyTag, PropertyType, PropertyValue};

// ----------------------------------------------------------------------------
// Well-known PidTag PropertyId constants (MS-OXPROPS), numeric form, without
// the 0x8000 named bit. Listed here as u16 so they directly populate
// `PropertyTag.property_id`.
// ----------------------------------------------------------------------------

/// PidTagFolderId — 0x6748 (Integer64). The parent folder of a message; a
/// client writing this on a message is performing a cross-folder move
/// ([MS-OXCFXICS] §2.2.1.2.3), and the hierarchy table carries it per row.
pub const PR_FOLDER_ID: u16 = 0x6748;
/// PidTagParentFolderId — 0x6749 (Integer64). The parent of a FOLDER row.
pub const PR_PARENT_FOLDER_ID: u16 = 0x6749;
/// PidTagDisplayName — 3001 (String).
pub const PR_DISPLAY_NAME: u16 = 0x3001;
/// PidTagContainerClass — 3613 (String). "IPF.Note" / "IPF.Appointment" / "IPF.Contact".
pub const PR_CONTAINER_CLASS: u16 = 0x3613;
/// PidTagContentCount — 3602 (Integer32).
pub const PR_CONTENT_COUNT: u16 = 0x3602;
/// PidTagContentUnread — 3603 (Integer32).
pub const PR_CONTENT_UNREAD: u16 = 0x3603;
/// PidTagSubfolders — 360A (Boolean).
pub const PR_SUBFOLDERS: u16 = 0x360A;
/// The number of subfolders of a folder row. MS-OXPROPS defines no such
/// property; the folder table's child count is `PR_SUBFOLDERS` (0x360A,
/// Boolean) plus `PR_CONTENT_COUNT` (0x3602, items). Kept for the internal
/// folder-cell converter only — never advertised to a client.
pub const PR_CHILD_COUNT: u16 = 0x360D;

/// PidTagMessageClass — 001A (String). "IPM.Note" / "IPM.Appointment" / "IPM.Contact".
pub const PR_MESSAGE_CLASS: u16 = 0x001A;
/// PidTagDisplayTo — 0E04 (String). The `; `-joined To line a client shows for
/// a message or draft ([MS-OXOMSG] §2.2.1.2.1).
pub const PR_DISPLAY_TO: u16 = 0x0E04;
/// PidTagDisplayCc — 0E03 (String). The `; `-joined Cc line.
pub const PR_DISPLAY_CC: u16 = 0x0E03;
/// PidTagDisplayBcc — 0E02 (String). The `; `-joined Bcc line.
pub const PR_DISPLAY_BCC: u16 = 0x0E02;
/// PidTagSubject — 0037 (String).
pub const PR_SUBJECT: u16 = 0x0037;
/// PidTagSubjectPrefix + NormalizeSubject collapsed — 0x003D (String) is the
/// normalised subject; Outlook typically reads 0x0037.
pub const PR_NORMALIZED_SUBJECT: u16 = 0x0E1D;
/// PidTagBody — 1000 (String8/native). The gateway returns the plain-text
/// body value from JMAP `bodyValues`.
pub const PR_BODY: u16 = 0x1000;
/// PidTagBodyHtml — 1013 (String). HTML body.
pub const PR_BODY_HTML: u16 = 0x1013;
/// PidTagNativeBody — 0x1016 (Integer32). MS-OXBBODY §2.1.3.1 fast path: a
/// value of 1 (plain) / 2 (RTF) / 3 (HTML) names the body the client should
/// render. The gateway sets it from the parts it actually holds so the client
/// never has to guess (see [`cell_for_email`]).
pub const PR_NATIVE_BODY: u16 = 0x1016;
/// PidTagRtfInSync — 0x0E1F (Boolean). TRUE when `PR_RTF_COMPRESSED` reflects
/// the current message body (MS-OXBBODY §2.1.3.1). The gateway synthesises the
/// RTF from the live body on every read, so it is always in sync.
pub const PR_RTF_IN_SYNC: u16 = 0x0E1F;
/// PidTagRtfCompressed — 1009 (Binary). The RTF body, held as a genuine
/// MS-OXRTFCP `RTFCOMPRESSED` stream (see [`crate::mapi::rtf`]). The stream is
/// synthesised from the best available body (HTML formatting preserved where
/// practical, plain text otherwise); it is never the raw HTML bytes under the
/// RTF property tag.
pub const PR_RTF_COMPRESSED: u16 = 0x1009;

/// PidTagAttachDataBinary — 3701 (Binary, PT_BINARY 0x0102). The raw
/// attachment payload fetched via JMAP `/download/{accountId}/{blobId}`
/// ([MS-OXPROPS] §2.589).
pub const PR_ATTACH_DATA_BIN: u16 = 0x3701;
/// PidTagAttachDataObject — 3701 (Object, PT_OBJECT 0x000D). OLE attachments;
/// unsupported (treated as a typed NULL). [MS-OXPROPS] §2.590 gives it the
/// SAME property ID as PidTagAttachDataBinary, so the two are distinguished by
/// property TYPE: a match on the id alone must also check the type.
pub const PR_ATTACH_DATA_OBJ: u16 = 0x3701;
/// PidTagAttachEncoding — 3702 (Binary). MIME encoding hints; passed through
/// ([MS-OXPROPS] §2.591).
pub const PR_ATTACH_ENCODING: u16 = 0x3702;
/// PidTagAttachExtension — 3703 (String). The attachment file extension
/// ([MS-OXPROPS] §2.592).
pub const PR_ATTACH_EXTENSION: u16 = 0x3703;
/// PidTagAttachFilename — 3704 (String8). The short (8.3) attachment file name.
pub const PR_ATTACH_FILENAME: u16 = 0x3704;
/// PidTagAttachLongFilename — 3707 (String). The long attachment file name.
pub const PR_ATTACH_LONG_FILENAME: u16 = 0x3707;
/// PidTagAttachMimeTag — 370E (String). The attachment MIME content type
/// ([MS-OXPROPS] §2.604).
pub const PR_ATTACH_MIME_TAG: u16 = 0x370E;
/// PidTagAttachMethod — 3705 (Integer32). 0=by value, 1=by reference, 6=OLE.
pub const PR_ATTACH_METHOD: u16 = 0x3705;
/// PidTagAttachNumber — 0E21 (Integer32). Sequential attachment index.
pub const PR_ATTACH_NUM: u16 = 0x0E21;
/// PidTagAttachSize — 0E20 (Integer32). Attachment size incl. overhead.
pub const PR_ATTACH_SIZE: u16 = 0x0E20;
/// PidTagAttachFlags — 3714 (Integer32). Flags controlling display of the
/// attachment; passed through opaquely ([MS-OXPROPS] §2.594).
pub const PR_ATTACH_FLAGS: u16 = 0x3714;
/// PidTagAttachContentId — 3712 (String). The `Content-ID` of an inline MIME
/// part (without angle brackets), which an HTML body references via `cid:`.
pub const PR_ATTACH_CONTENT_ID: u16 = 0x3712;
/// PidTagAttachContentLocation — 3713 (String). The `Content-Location` of an
/// inline MIME part.
pub const PR_ATTACH_CONTENT_LOCATION: u16 = 0x3713;
/// The `Content-Disposition` disposition of an inline MIME part
/// (`inline` / `attachment`). Exchange assigns 0x3716 to this property, but
/// the [MS-OXPROPS] revision vendored in `exchange_protocols/` does not list
/// it, so it is not given a `PR_` name (that namespace is spec-checked) —
/// only the value a client writes is accepted and carried into the MIME.
pub const TAG_ATTACH_DISPOSITION: u16 = 0x3716;
/// PidTagAttachmentContactPhoto — 7FFF (Boolean). Marks the single attachment
/// on a contact that carries the contact's photo (AUDIT.MD §28).
pub const PR_ATTACHMENT_CONTACTPHOTO: u16 = 0x7FFF;

/// PidTagSenderName — 0C1A (String).
pub const PR_SENDER_NAME: u16 = 0x0C1A;
/// PidTagSenderEmailAddress — 0C1F (String).
pub const PR_SENDER_EMAIL: u16 = 0x0C1F;
/// PidTagSenderEntryId — 0C19 (Binary). We synthesise a stable 28-byte
/// one-off entry id (MAPI one-off) per sender.
pub const PR_SENDER_ENTRYID: u16 = 0x0C19;
/// PidTagSentRepresentingName — 0042 (String).
pub const PR_SENT_REPRESENTING_NAME: u16 = 0x0042;
/// PidTagSentRepresentingEmailAddress — 0065 (String).
pub const PR_SENT_REPRESENTING_EMAIL: u16 = 0x0065;

/// PidTagMessageDeliveryTime — 0E06 (Time). When the email arrived (JMAP
/// `receivedAt`).
pub const PR_MESSAGE_DELIVERY_TIME: u16 = 0x0E06;
/// PidTagClientSubmitTime — 0039 (Time). When the sender hit send (`sentAt`).
pub const PR_CLIENT_SUBMIT_TIME: u16 = 0x0039;
/// PidTagMessageSize (incl server envelope) — 0E08 (Integer32).
pub const PR_MESSAGE_SIZE: u16 = 0x0E08;
/// PidTagHasAttachments — 0E1B (Boolean).
pub const PR_HAS_ATTACHMENTS: u16 = 0x0E1B;
/// PidTagFlags — 0E08 reused? — PidTagMessageFlags is 0E07 (Integer32).
pub const PR_MESSAGE_FLAGS: u16 = 0x0E07;
/// PidTagImportance — 0017 (Integer32).
pub const PR_IMPORTANCE: u16 = 0x0017;
/// PidTagFlagStatus — 0x1090 (Integer32). MS-OXOFLAG 2.2.1.1: 0x01
/// followupComplete, 0x02 followupFlagged; absence means unflagged.
pub const PR_FLAG_STATUS: u16 = 0x1090;
/// PidTagFollowupIcon — 0x1095 (Integer32). MS-OXOFLAG 2.2.1.2: flag color
/// (0..6). No JMAP keyword equivalent; the gateway accepts the value but
/// does not persist it across the JMAP backend.
pub const PR_FOLLOWUP_ICON: u16 = 0x1095;
/// PidTagToDoItemFlags — 0x0E2B (Integer32). MS-OXOFLAG 2.2.1.6: bit-field
/// describing the to-do entry kind. Tolerated on SetProperties (no JMAP
/// analogue); persistence is Phase 2.
pub const PR_TODO_ITEM_FLAGS: u16 = 0x0E2B;
/// PidTagSensitivity — 0036 (Integer32).
pub const PR_SENSITIVITY: u16 = 0x0036;
/// PidTagInternetMessageId — 1035 (String).
pub const PR_INTERNET_MESSAGE_ID: u16 = 0x1035;
/// PidTagInReplyToId — 1042 (String).
pub const PR_IN_REPLY_TO_ID: u16 = 0x1042;
/// PidTagInternetReferences — 1039 (String).
pub const PR_INTERNET_REFERENCES: u16 = 0x1039;
/// PidTagConversationId — 0x3013 (Binary, 16 bytes) — hashed thread id.
pub const PR_CONVERSATION_ID: u16 = 0x3013;
/// PidTagEntryId — 0FFF (Binary). The message entry id we synthesise.
pub const PR_ENTRYID: u16 = 0x0FFF;
/// PidTagParentFolderId on a message — 0E08? — PidTagParentEntryId = 0E09.
pub const PR_PARENT_ENTRYID: u16 = 0x0E09;
/// PidTagRecordKey — 0FF9 (Binary). We return the JMAP id bytes.
pub const PR_RECORD_KEY: u16 = 0x0FF9;
/// PidTagSearchKey — 300B (Binary).
pub const PR_SEARCH_KEY: u16 = 0x300B;
/// PidTagMid — 0x674A (Integer64). The message's folder-relative id. NOT
/// 0x6748: that is PidTagFolderId, and conflating the two made a client's
/// `PR_MID` read resolve to nothing while its `PR_FOLDER_ID` move write
/// compared against the wrong tag.
pub const PR_MID: u16 = 0x674A;
/// PidTagChangeKey — 65E2 (Binary). The per-revision key; we derive from
/// JMAP blob/etag. Outlook uses it for sync de-dupe.
pub const PR_CHANGE_KEY: u16 = 0x65E2;
/// PidTagPredecessorChangeList — `0x65E3` (Binary, XID array). The chain of
/// prior change keys; we emit an empty list for gateway-synthesised rows.
pub const PR_PREDECESSOR_CHANGE_LIST: u16 = 0x65E3;
/// PidTagLastModificationTime — 3008 (Time).
pub const PR_LAST_MODIFICATION_TIME: u16 = 0x3008;
/// PidTagLastModifierName — 3FFA String (often empty for JMAP).
pub const PR_LAST_MODIFIER_NAME: u16 = 0x3FFA;
/// PidTagRead — 0E69 Boolean (subset of MessageFlags; Outlook reads both).
pub const PR_READ: u16 = 0x0E69;
/// PidTagHasNamedProperties — 0x664A Boolean. We always return false (JMAP).
pub const PR_HAS_NAMED_PROPERTIES: u16 = 0x664A;

// ---------------------------------------------------------------------------
// IPM.Appointment properties (MS-OXPROPS). Two id spaces appear here:
//   * PidTag* — fixed tags a client asks for directly (e.g. PidTagLocation
//     0x3A0D). These are what Classic Outlook's calendar item reads.
//   * PidLid* — named properties in PSETID_Appointment / PSETID_Meeting /
//     PSETID_Common. The gateway's named-property table returns the LID itself
//     as the property id (src/mapi/namedprops.rs), so these are the on-wire ids
//     a client receives from `RopGetPropertyIdsFromNames` and then asks for.
// ---------------------------------------------------------------------------

/// PidTagStartDate (AppointmentStartWhole) — `0x0060` (Time).
pub const PR_START: u16 = 0x0060;
/// PidTagEndDate (AppointmentEndWhole) — `0x0061` (Time).
pub const PR_END: u16 = 0x0061;
/// PidTagLocation — `0x3A0D` (String). The plain tag Outlook reads for the
/// appointment location; `LID_LOCATION` is the named-property form.
pub const PR_LOCATION: u16 = 0x3A0D;
/// PidLidLocation (PSETID_Appointment) — `0x8208` (String).
pub const LID_LOCATION: u16 = 0x8208;
/// PidLidRecurring (PSETID_Appointment) — `0x8223` (Boolean). 1 == series.
pub const PR_RECURRING: u16 = 0x8223;
/// PidLidAppointmentRecur (PSETID_Appointment) — `0x8216` (Binary). MS-OXOCAL
/// §2.2.4 recurrence blob.
pub const PR_RECURRENCE_PATTERN: u16 = 0x8216;
/// PidLidBusyStatus (PSETID_Appointment) — `0x8205` (Integer32).
pub const PR_BUSY_STATUS: u16 = 0x8205;
/// PidLidResponseStatus (PSETID_Appointment) — `0x8218` (Integer32).
pub const PR_RESPONSE_STATUS: u16 = 0x8218;
/// PidLidAppointmentStateFlags (PSETID_Appointment) — `0x8217` (Integer32).
pub const PR_APPOINTMENT_STATE_FLAGS: u16 = 0x8217;
/// PidLidAppointmentReplyTime (PSETID_Appointment) — `0x8220` (Time).
pub const PR_APPOINTMENT_REPLY_TIME: u16 = 0x8220;
/// PidLidAppointmentSequence (PSETID_Appointment) — `0x8201` (Integer32).
pub const PR_APPOINTMENT_SEQUENCE: u16 = 0x8201;
/// PidLidAppointmentSubType (PSETID_Appointment) — `0x8215` (Boolean). 1 ==
/// all-day. MS-OXPROPS defines ONE property for the all-day bit, so
/// `PR_APPOINTMENT_SUB_TYPE` is the same value under its MS-OXPROPS name.
pub const PR_ALL_DAY: u16 = 0x8215;
/// PidLidAppointmentSubType — alias of `PR_ALL_DAY` (one property, two names).
pub const PR_APPOINTMENT_SUB_TYPE: u16 = PR_ALL_DAY;
/// PidLidReminderDelta (PSETID_Common) — `0x8501` (Integer32).
pub const PR_REMINDER_DELTA: u16 = 0x8501;
/// PidLidReminderTime (PSETID_Common) — `0x8502` (Time).
pub const PR_REMINDER_TIME: u16 = 0x8502;
/// PidLidReminderSet (PSETID_Common) — `0x8503` (Boolean).
pub const PR_REMINDER_SET: u16 = 0x8503;
/// PidLidGlobalObjectId (PSETID_Meeting, LID `0x00000003`) — named id
/// `0x8003` (Binary). The CAL-UID [MS-OXOCAL] §2.2.5.
pub const PR_GLOBAL_OBJECT_ID: u16 = 0x8003;
/// PidLidCleanGlobalObjectId (PSETID_Meeting, LID `0x00000023`) — named id
/// `0x8023` (Binary). The GOID without the outlier Fix/Repeat bits.
pub const PR_CLEAN_GLOBAL_OBJECT_ID: u16 = 0x8023;
/// PidLidRequiredAttendees (PSETID_Meeting, LID `0x00000006`) — named id
/// `0x8006` (String). NOTE the same id is PidLidFileUnderId in PSETID_Address;
/// the item type disambiguates (a calendar item's `0x8006` is the attendee
/// list, a contact's is the file-as template).
pub const PR_REQUIRED_ATTENDEES: u16 = 0x8006;
/// PidLidOptionalAttendees (PSETID_Meeting, LID `0x00000007`) — named id
/// `0x8007` (String).
pub const PR_OPTIONAL_ATTENDEES: u16 = 0x8007;
/// PidTagSentRepresentingName — `0x0042` (String). On a meeting item this is
/// the ORGANIZER's display name; MS-OXPROPS has no `PR_ORGANIZER`, and the
/// in-repo [MS-OXOCAL] text does not pin PidLidFrom's LID, so the organizer is
/// answered through the grounded sent-representing pair.
pub const PR_ORGANIZER: u16 = 0x0042;

// ---------------------------------------------------------------------------
// IPM.Contact properties (MS-OXOCNTC / MS-OXVCARD / MS-OXPROPS). Outlook
// addresses contact fields by their PidTag ids (0x3Axx). The PSETID_Address
// PidLid forms (0x80xx) are answered as well, for a client that resolved the
// name through `RopGetPropertyIdsFromNames`.
// ---------------------------------------------------------------------------

/// PidLidFileUnder (PSETID_Address) — `0x8005` (String). The "file as" name.
pub const PR_FILE_AS: u16 = 0x8005;
/// PidLidFileUnderId (PSETID_Address) — `0x8006` (Integer32).
pub const PR_FILE_UNDER_ID: u16 = 0x8006;
/// PidTagDisplayNamePrefix — `0x3A45` (String). "Mr."/"Ms." prefix.
pub const PR_DISPLAY_NAME_PREFIX: u16 = 0x3A45;
/// PidTagGivenName — `0x3A06` (String). Given (first) name.
pub const PR_GIVEN_NAME: u16 = 0x3A06;
/// PidTagSurname — `0x3A11` (String). Surname / family name.
pub const PR_SURNAME: u16 = 0x3A11;
/// PidTagInitials — `0x3A0A` (String).
pub const PR_INITIALS: u16 = 0x3A0A;
/// PidLidEmail1EmailAddress (PSETID_Address) — `0x8083` (String).
pub const PR_EMAIL1_ADDRESS: u16 = 0x8083;
/// PidLidEmail1DisplayName (PSETID_Address) — `0x8080` (String): the
/// user-readable display name for the address ([MS-OXOCNTC] §2.2.1.2.1).
pub const PR_EMAIL1_DISPLAY_NAME: u16 = 0x8080;
/// PidLidEmail1OriginalDisplayName (PSETID_Address) — `0x8084` (String): the
/// SMTP address equivalent to Email1. For an "SMTP" address type it SHOULD
/// equal PidLidEmail1EmailAddress ([MS-OXOCNTC] §2.2.1.2.4) — it is NOT the
/// contact's display name.
pub const PR_EMAIL1_ORIGINAL_DISPLAY: u16 = 0x8084;

/// PidLidHasPicture ([MS-OXOCNTC] §2.2.1.8.1, PSETID_Address LID 0x8015):
/// TRUE when the contact has a photo attachment. Outlook's contact card reads
/// it to decide whether to request the picture at all.
pub const PR_HAS_PICTURE: u16 = 0x8015;
/// PidTagMiddleName — `0x3A44` (String).
pub const PR_MIDDLE_NAME: u16 = 0x3A44;
/// PidTagGeneration — `0x3A05` (String). Generational qualifier (Jr./Sr./III).
pub const PR_GENERATION: u16 = 0x3A05;
/// PidTagEmailAddress — `0x3003` (String). The primary SMTP address.
pub const PR_EMAIL_ADDRESS: u16 = 0x3003;
/// PidTagRecipientType — `0x0C15` (Integer32). 1 = To, 2 = Cc, 3 = Bcc
/// ([MS-OXOMSG] §2.2.3.1.2). Carried inside an FXICS recipient sub-object so
/// a bulk upload's new message can be reconstructed with the right class.
pub const PR_RECIPIENT_TYPE: u16 = 0x0C15;
/// PidTagAddressType — `0x3002` (String). "SMTP" for the contact addresses.
pub const PR_ADDRESS_TYPE: u16 = 0x3002;
/// PidTagPrimaryTelephoneNumber — `0x3A1A` (String).
pub const PR_PRIMARY_TEL: u16 = 0x3A1A;
/// PidTagBusinessTelephoneNumber — `0x3A08` (String).
pub const PR_BUSINESS_TEL: u16 = 0x3A08;
/// PidTagMobileTelephoneNumber — `0x3A1C` (String).
pub const PR_MOBILE: u16 = 0x3A1C;
/// PidTagHomeTelephoneNumber — `0x3A09` (String).
pub const PR_HOME_TEL: u16 = 0x3A09;
/// PidTagTitle — `0x3A17` (String). Job title.
pub const PR_TITLE: u16 = 0x3A17;
/// PidTagCompanyName — `0x3A16` (String).
pub const PR_COMPANY_NAME: u16 = 0x3A16;
/// PidTagDepartmentName — `0x3A18` (String).
pub const PR_DEPARTMENT_NAME: u16 = 0x3A18;
/// PidTagHomeAddressStreet — `0x3A5D` (String).
pub const PR_HOME_ADDRESS_STREET: u16 = 0x3A5D;
/// PidTagHomeAddressCity — `0x3A59` (String).
pub const PR_HOME_ADDRESS_CITY: u16 = 0x3A59;
/// PidTagHomeAddressStateOrProvince — `0x3A5C` (String).
pub const PR_HOME_ADDRESS_STATE: u16 = 0x3A5C;
/// PidTagHomeAddressPostalCode — `0x3A5B` (String).
pub const PR_HOME_ADDRESS_POSTAL: u16 = 0x3A5B;
/// PidTagHomeAddressCountry — `0x3A5A` (String).
pub const PR_HOME_ADDRESS_COUNTRY: u16 = 0x3A5A;
/// PidTagStreetAddress (business street) — `0x3A29` (String).
pub const PR_BUSINESS_ADDRESS_STREET: u16 = 0x3A29;
/// PidTagLocality (business city) — `0x3A27` (String).
pub const PR_BUSINESS_ADDRESS_CITY: u16 = 0x3A27;
/// PidTagStateOrProvince (business state) — `0x3A28` (String).
pub const PR_BUSINESS_ADDRESS_STATE: u16 = 0x3A28;
/// PidTagPostalCode (business postal code) — `0x3A2A` (String).
pub const PR_BUSINESS_ADDRESS_POSTAL: u16 = 0x3A2A;
/// PidTagCountry (business country) — `0x3A26` (String).
pub const PR_BUSINESS_ADDRESS_COUNTRY: u16 = 0x3A26;
/// PidTagOtherAddressStreet — `0x3A63` (String).
pub const PR_OTHER_ADDRESS_STREET: u16 = 0x3A63;
/// PidTagOtherAddressCity — `0x3A5F` (String).
pub const PR_OTHER_ADDRESS_CITY: u16 = 0x3A5F;
/// PidTagOtherAddressStateOrProvince — `0x3A62` (String).
pub const PR_OTHER_ADDRESS_STATE: u16 = 0x3A62;
/// PidTagOtherAddressPostalCode — `0x3A61` (String).
pub const PR_OTHER_ADDRESS_POSTAL: u16 = 0x3A61;
/// PidTagOtherAddressCountry — `0x3A60` (String).
pub const PR_OTHER_ADDRESS_COUNTRY: u16 = 0x3A60;
/// PidTagPersonalHomePage — `0x3A50` (String).
pub const PR_HOME_URL: u16 = 0x3A50;
/// PidTagBusinessHomePage — `0x3A51` (String).
pub const PR_BUSINESS_HOME_PAGE: u16 = 0x3A51;
/// PidTagCompanyMainTelephoneNumber — `0x3A57` (String).
pub const PR_COMPANY_MAIN_TEL: u16 = 0x3A57;
/// PidTagBusinessFaxNumber — `0x3A24` (String).
pub const PR_BUSINESS_FAX: u16 = 0x3A24;
/// PidTagHomeFaxNumber — `0x3A25` (String).
pub const PR_HOME_FAX: u16 = 0x3A25;
/// PidTagOtherTelephoneNumber — `0x3A1F` (String).
pub const PR_OTHER_TEL: u16 = 0x3A1F;

// Special folder backend ids for the gateway-synthesised Calendar/Contacts
// folders (JMAP has no mailbox for them; CalDAV/CardDAV own them). These
// appear as the `backend_id` on the Calendar/Contacts Folder handles and
// hierarchy-table rows, so `folder_kind_for_backend` routes a contents-table
// open to the CalDAV/CardDAV fetchers. They are intentionally stable strings
// so a folder-id round-trip survives a session reconnect.
pub const CALENDAR_BACKEND_ID: &str = "__calendar__";
pub const CONTACTS_BACKEND_ID: &str = "__contacts__";

// ----------------------------------------------------------------------------

// Folder-id mapping
// ----------------------------------------------------------------------------

/// The replica id every ObjectId this gateway issues carries
/// ([MS-OXCDATA] §2.2.1.1/§2.2.1.2: `ReplicaId(16) · GlobalCounter(48)`).
/// A single-replica mailbox store, so one constant is enough; the matching
/// `DatabaseGuid` is the mailbox's replica GUID ([MS-OXCSTOR] §2.2.1.1.2).
pub const REPLID: u16 = 1;

/// The 48-bit `GlobalCounter` half of an ObjectId.
pub const GID_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// The namespace of every **store-derived** ObjectId: the top bit of the
/// 48-bit counter is always clear. `RopGetLocalReplicaIds` reserves client
/// GIDs from the complementary half (`Storage::reserve_replica_gids` seeds its
/// counter with bit 47 set), so a client-minted id can never equal the id of a
/// folder or message the store derived from a backend hash — the two
/// allocators are disjoint by construction, not by probability.
pub const HASH_GID_MASK: u64 = 0x0000_7FFF_FFFF_FFFF;

/// Compose the 8-byte Folder/Message ID wire image into the little-endian
/// `u64` the ROP layer reads and writes verbatim ([MS-OXCDATA] §2.2.1.1/§2.2.1.2,
/// [MS-OXCFXICS] §2.2.2.5). On the wire `ReplicaId` is 2 bytes little-endian
/// and `GlobalCounter` is 6 bytes BIG-endian (the ICS "high-order bytes first"
/// form), so the bytes are `ReplicaId_LE · GlobalCounter_BE`; treating them as
/// a little-endian `u64` keeps `to_le_bytes()`/`take_u64_le()` correct at every
/// call site. The logical `(replid, globcnt)` pair is recovered with
/// [`replid_from_object_id`] / [`gid_from_object_id`].
pub fn object_id_from_parts(replid: u16, globcnt: u64) -> u64 {
    let mut bytes = [0u8; 8];
    bytes[..2].copy_from_slice(&replid.to_le_bytes());
    bytes[2..].copy_from_slice(&(globcnt & GID_MASK).to_be_bytes()[2..]);
    u64::from_le_bytes(bytes)
}

/// The `ReplicaId` of an ObjectId — the first two wire bytes.
pub fn replid_from_object_id(object_id: u64) -> u16 {
    u16::from_le_bytes([(object_id & 0xFF) as u8, ((object_id >> 8) & 0xFF) as u8])
}

/// True when `folder_id` uses this build's ObjectId layout: `ReplicaId` in the
/// low 16 bits, `GlobalCounter` in the six high bytes ([MS-OXCDATA]
/// §2.2.1.3.1). A row persisted by a build that put the ReplicaId in the HIGH
/// half names a folder this build can never resolve, so every reader treats it
/// as absent and the seed path replaces it.
pub fn is_current_folder_id_layout(folder_id: u64) -> bool {
    replid_from_object_id(folder_id) == REPLID
}

/// Fold the JMAP mailbox id (a backend string) into a stable 64-bit MAPI
/// folder id. Outlook uses this id verbatim on `RopOpenFolder` and as the row
/// key of a hierarchy table, so the mapping must be total+idempotent across
/// calls and connections. A non-cryptographic FNV-1a-style hash is sufficient:
/// the id is a server-side handle only and is validated by the backend-id
/// lookup on open.
pub fn folder_id_from_backend(backend_id: &str) -> u64 {
    // FNV-1a 64-bit, seeded with a domain separator so the same backend id
    // maps to distinct MAPI ids for mail vs calendar vs contacts folders.
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for b in backend_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    // Reserve the low bit so id 0 is never produced (0 == the sentinel the
    // client treats as "no folder"); branch with bit 1 to keep it nonzero.
    h |= 2;
    // Stamp the replica id into the ID's own field so the 48-bit counter IS
    // the ObjectId's GlobalCounter: `RopLongTermIdFromId` then preserves the
    // counter ([MS-OXCSTOR] §3.2.5.8) and `RopIdFromLongTermId` rebuilds the
    // ObjectId without a private table (§3.2.5.9 forbids an existence check).
    // The hash is confined to the store-derived half of the counter space so
    // it can never name a client GID ([`HASH_GID_MASK`]).
    object_id_from_parts(REPLID, h & HASH_GID_MASK)
}

/// The `GlobalCounter` an ObjectId carries ([MS-OXCDATA] §2.2.1.3.1).
pub fn gid_from_object_id(object_id: u64) -> u64 {
    let b = object_id.to_le_bytes();
    u64::from_be_bytes([0, 0, b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// The ObjectId for a `GlobalCounter` in this store's replica.
pub fn object_id_from_gid(counter: u64) -> u64 {
    object_id_from_parts(REPLID, counter)
}

/// Inverse: best-effort recovery of the backend id is not needed (the
/// dispatcher keeps the live Handle with the original id), so this is a
/// no-op placeholder kept for symmetry with the JMAP/CardDAV bridges.
pub fn _backend_id_from_folder(_folder_id: u64) -> Option<String> {
    None
}

/// Map a JMAP `Mailbox` role (RFC 8621 s5.1 `role`) to the gateway's
/// `FolderKind`. Only the canonical Outlook folders have a role; arbitrary
/// user-created folders default to `Mail`.
pub fn folder_kind_for_role(role: Option<&str>) -> crate::mapi::session::FolderKind {
    use crate::mapi::session::FolderKind;
    match role {
        Some("inbox") => FolderKind::Mail,
        Some("drafts") => FolderKind::Mail,
        Some("sent") => FolderKind::Mail,
        Some("trash") => FolderKind::Mail,
        Some("junk") => FolderKind::Mail,
        Some("archive") => FolderKind::Mail,
        // Synthetic roles for the gateway-owned virtual folders (CalDAV /
        // CardDAV collections). The hierarchy table synthesises
        // `JmapMailbox` rows tagged with these roles so `mailbox_to_cells`
        // renders the right `PR_CONTAINER_CLASS` (IPF.Appointment /
        // IPF.Contact) and the contents-table open step resolves the kind.
        Some(role) if role == CALENDAR_BACKEND_ID => FolderKind::Calendar,
        Some(role) if role == CONTACTS_BACKEND_ID => FolderKind::Contacts,
        _ => FolderKind::Mail,
    }
}

/// Resolve a folder `backend_id` to a `FolderKind` for the gateway-side
/// synthetic folders. The synthetic Calendar/Contacts ids
/// (`CALENDAR_BACKEND_ID` / `CONTACTS_BACKEND_ID`) are created by the
/// hierarchy-table synthesiser and by `RopOpenFolder` of the logon special
/// folder ids; everything else stays `Mail` (the JMAP mailbox set owns mail,
/// and the `RopOpenFolder` arm carries the live `FolderKind` already for
/// mailboxes resolved from a hierarchy-table row).
pub fn folder_kind_for_backend_id(backend_id: &str) -> Option<crate::mapi::session::FolderKind> {
    use crate::mapi::session::FolderKind;
    match backend_id {
        CALENDAR_BACKEND_ID => Some(FolderKind::Calendar),
        CONTACTS_BACKEND_ID => Some(FolderKind::Contacts),
        _ => None,
    }
}

/// MAPI message-class strings for the three folder kinds.
pub fn container_class_for(kind: crate::mapi::session::FolderKind) -> &'static str {
    use crate::mapi::session::FolderKind;
    match kind {
        FolderKind::Mail => "IPF.Note",
        FolderKind::Calendar => "IPF.Appointment",
        FolderKind::Contacts => "IPF.Contact",
        FolderKind::Root => "IPF",
    }
}

/// MAPI message classes for the three folder kinds (the *row* message class,
/// distinct from the folder container class).
pub fn message_class_for(kind: crate::mapi::session::FolderKind) -> &'static str {
    use crate::mapi::session::FolderKind;
    match kind {
        FolderKind::Mail => "IPM.Note",
        FolderKind::Calendar => "IPM.Appointment",
        FolderKind::Contacts => "IPM.Contact",
        FolderKind::Root => "IPM",
    }
}

/// The display name Outlook shows for a folder when the backend mailbox id
/// is one of the canonical JMAP roles. Falls back to the backend id parsed
/// for the leaf name.
pub fn folder_display_name(role: Option<&str>, backend_id: &str) -> String {
    match role {
        Some("inbox") => "Inbox".to_string(),
        Some("drafts") => "Drafts".to_string(),
        Some("sent") => "Sent Items".to_string(),
        Some("trash") => "Deleted Items".to_string(),
        Some("junk") => "Junk Email".to_string(),
        Some("archive") => "Archive".to_string(),
        Some("outbox") => "Outbox".to_string(),
        _ => backend_id
            .rsplit('/')
            .next()
            .unwrap_or(backend_id)
            .to_string(),
    }
}

// ----------------------------------------------------------------------------
// FILETIME conversion: JMAP `receivedAt`/`sentAt` (ISO-8601 millis since
// epoch) -> MAPI `PtypTime` (FILETIME, 100-ns ticks since 1601-01-01 UTC).
// ----------------------------------------------------------------------------

/// 100-ns ticks between 1601-01-01 and 1970-01-01 (the Windows epoch offset).
const FILETIME_EPOCH_OFFSET: i64 = 116_444_736_000_000_000; // 100-ns ticks

fn iso8601_to_filetime(iso: Option<&str>) -> Option<u64> {
    let s = iso?;
    // JMAP timestamps are RFC 3339 / ISO 8601 with millisecond precision
    // (e.g. "2024-09-12T13:45:00.123Z"). Fall back to seconds precision.
    let dt = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    let millis = dt.timestamp_millis();
    // Checked arithmetic: malformed or extreme timestamps (pre-1601 / far
    // future) yield None instead of silently wrapping into a bogus FILETIME.
    let ticks = millis
        .checked_mul(10_000)?
        .checked_add(FILETIME_EPOCH_OFFSET)?;
    u64::try_from(ticks).ok()
}

// ----------------------------------------------------------------------------
// Conversion: JmapEmail -> PropertyValue cells for a requested column set
// ----------------------------------------------------------------------------

/// The numeric flags Outlook reads on `PidTagMessageFlags` (MS-OXPROPS /
/// MS-OXCMSG §2.2.1.6). Only the bits the Phase-1 conversion code actually
/// branches on are defined here; the remaining ``mf*`` values are documented in
/// the protocol specification and not emitted by the gateway.
pub(crate) mod msgflag {
    pub const READ: u32 = 0x0000_0001; // mfRead
    pub const UNSENT: u32 = 0x0000_0008; // mfUnsent
    pub const HAS_ATTACH: u32 = 0x0000_0010; // mfHasAttach
    pub const ORIGIN_INTERNET: u32 = 0x2000_0000; // mfOriginInternet (MS-OXPROPS)
}

fn core_message_flags(email: &JmapEmail, kind: crate::mapi::session::FolderKind) -> u32 {
    use crate::mapi::session::FolderKind;
    let mut f = 0u32;
    if is_read(email) {
        f |= msgflag::READ;
    }
    if email.has_attachment.unwrap_or(false) {
        f |= msgflag::HAS_ATTACH;
    }
    if email.is_draft() {
        // UNSENT bit on drafts
        f |= msgflag::UNSENT;
    }
    if matches!(kind, FolderKind::Mail) {
        f |= msgflag::ORIGIN_INTERNET;
    }
    f
}

fn is_read(email: &JmapEmail) -> bool {
    email
        .keywords
        .as_ref()
        .is_some_and(|k| k.contains_key("$seen"))
}

/// Coerce a `u64` count into the MAPI Integer32 domain by saturating at
/// `i32::MAX`, avoiding the silent wrap that `as i32` produces for counts
/// above 2,147,483,647.
fn saturate_i32(n: u64) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// Plain-text body per RFC 8621 §4.1.4: `textBody[0].partId` indexes
/// `bodyValues`. Falls back to the HTML body's partId only when no text
/// part exists, mirroring the email::from_jmap helper used elsewhere.
pub fn email_body_text(email: &JmapEmail) -> Option<String> {
    let bv = email.body_values.as_ref()?;
    if let Some(part) = email.text_body.as_ref().and_then(|t| t.first())
        && let Some(v) = bv.get(&part.part_id)
    {
        return Some(v.value.clone());
    }
    email
        .html_body
        .as_ref()
        .and_then(|h| h.first())
        .and_then(|part| bv.get(&part.part_id))
        .map(|v| v.value.clone())
}

/// HTML body per RFC 8621 §4.1.4: `htmlBody[0].partId` indexes `bodyValues`.
pub fn email_body_html(email: &JmapEmail) -> Option<String> {
    let bv = email.body_values.as_ref()?;
    email
        .html_body
        .as_ref()
        .and_then(|h| h.first())
        .and_then(|part| bv.get(&part.part_id))
        .map(|v| v.value.clone())
}

/// HTML body as it may be handed to a client (A4). The stored body is
/// attacker-authored, so the `PR_BODY_HTML` property/stream path (and the
/// compose editor seeded from an existing message) uses the allow-list/budget
/// filter, not the raw value.
pub(crate) fn email_body_html_for_client(email: &JmapEmail) -> Option<String> {
    email_body_html(email).map(|html| crate::html::sanitize_html(&html))
}

/// `PidTagNativeBody` value per MS-OXBBODY §2.1.3.1: 3 = HTML, 1 = plain text,
/// 0 = no usable body. The client uses this fast-path value directly instead
/// of running the best-body algorithm, so it always names a part the gateway
/// actually holds.
pub fn native_body_value(email: &JmapEmail) -> i32 {
    if email_body_html(email).is_some_and(|h| !h.trim().is_empty()) {
        3
    } else if email_body_text(email).is_some_and(|t| !t.is_empty()) {
        1
    } else {
        0
    }
}

/// `PidTagRtfInSync` per [MS-OXPROPS] §2.944: TRUE only when the text carried
/// by the synthesised `PR_RTF_COMPRESSED` stream equals the `PidTagBody` text
/// (formatting ignored). Computed rather than assumed: an HTML-bearing message
/// whose `PidTagBody` fallback carries markup (or whose HTML text differs from
/// the plain part) correctly reports FALSE instead of a false "in sync".
pub fn rtf_in_sync(email: &JmapEmail) -> bool {
    let text = email_body_text(email);
    let html = email_body_html(email);
    let body = text.as_deref().unwrap_or_default();
    // Mirror `body_to_rtf`'s source selection and refuse to synthesise a stream
    // for a body over the RTF budget (the read path returns no RTF for it, so
    // it cannot be "in sync"); this also avoids a needless O(body) allocation.
    let source_len = match html.as_deref() {
        Some(h) if !h.trim().is_empty() => h.len(),
        _ => text.as_deref().map_or(0, str::len),
    };
    if source_len > crate::mapi::rtf::MAX_RTF_BYTES {
        return false;
    }
    let raw = crate::mapi::rtf::body_to_rtf(html.as_deref(), text.as_deref());
    crate::mapi::rtf::rtf_to_plain(&raw) == body.trim()
}

/// Resolve the streaming bytes for a body property on a mail message, per the
/// MS-OXBBODY precedence. `PR_BODY` returns the plain text (UTF-8 bytes);
/// `PR_BODY_HTML` returns the HTML bytes; `PR_RTF_COMPRESSED` returns a genuine
/// MS-OXRTFCP `RTFCOMPRESSED` stream (COMPRESSED runs, valid header + CRC)
/// synthesised from the best available body — HTML formatting preserved where
/// practical, plain text otherwise. It is never the HTML bytes under the RTF
/// tag. Returns `None` when the property type is incompatible (not
/// `PTYP_BINARY`), which signals the caller to resolve it as an attachment
/// stream instead; `None` is also returned if the body is too large to encode.
///
/// The byte encoding tracks the requested `PropertyType`, matching how the
/// non-stream property path encodes the same value: `PTYP_STRING8` bodies
/// stream as the string8/UTF-8 bytes of the JMAP body, while `PTYP_STRING`
/// (Unicode) bodies stream as UTF-16LE code units (the MAPI `PtypString`
/// representation) so the client reconstructs a value consistent with what
/// `GetProperties*` would have returned.
pub fn email_body_stream_bytes(
    email: &JmapEmail,
    property_tag: &crate::mapi::data::PropertyTag,
) -> Option<Vec<u8>> {
    use crate::mapi::data::PropertyType as T;
    match property_tag.property_id {
        PR_BODY => ttype_matches(property_tag.property_type, T::PTYP_STRING8)
            .then(|| email_body_text(email).unwrap_or_default().into_bytes()),
        PR_BODY_HTML => {
            if !ttype_matches(property_tag.property_type, T::PTYP_STRING) {
                return None;
            }
            let html = email_body_html_for_client(email).unwrap_or_default();
            Some(utf16_le(&html))
        }
        PR_RTF_COMPRESSED => {
            if !ttype_matches(property_tag.property_type, T::PTYP_BINARY) {
                return None;
            }
            let raw = crate::mapi::rtf::body_to_rtf(
                email_body_html(email).as_deref(),
                email_body_text(email).as_deref(),
            );
            crate::mapi::rtf::compress(&raw).ok()
        }
        _ => None,
    }
}

/// Encode a Rust string as UTF-16LE code units (MAPI `PtypString`). Used for
/// streamed `PTYP_STRING` bodies so the bytes match the type the client opened
/// the stream with. No trailing NUL is appended to the stream bytes (a stream
/// returns the raw value length; `GetProperties*` is responsible for the NUL
/// terminator on the cell path).
pub fn utf16_le(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.encode_utf16().map(|_| 2).sum());
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

/// True iff `property_tag` is one of the message body tags this gateway
/// stream-serves (`PR_BODY` / `PR_BODY_HTML` / `PR_RTF_COMPRESSED`). Used by the
/// `RopSaveChangesMessage` arm to find the dirty body stream whose bytes the
/// save must persist through JMAP. A dirty `PR_RTF_COMPRESSED` stream is
/// MS-OXRTFCP-decompressed and converted to text/HTML on save (see
/// [`crate::mapi::rtf`]).
pub fn is_body_stream_tag(property_tag: &crate::mapi::data::PropertyTag) -> bool {
    matches!(
        property_tag.property_id,
        PR_BODY | PR_BODY_HTML | PR_RTF_COMPRESSED
    )
}

/// The RFC 8621 §4.1.4 body properties for a message whose body is supplied
/// INLINE: `bodyValues` keyed by the part id that `textBody`/`htmlBody`
/// reference. This is the shape an `Email/set` **create** takes — the same one
/// the EAS submit path uses — and it needs no blob round-trip.
///
/// `is_html` selects the part type, so an HTML body is never stored as
/// `text/plain` (a body's MIME type is what every client renders by).
pub fn inline_body_properties(body: &str, is_html: bool) -> serde_json::Value {
    let (part_id, mime) = if is_html {
        ("html", "text/html")
    } else {
        ("text", "text/plain")
    };
    let mut value = serde_json::json!({
        "bodyValues": {
            (part_id): {
                "value": body,
                "type": mime,
                "charset": "utf-8",
                "isEncodingProblem": false,
                "isTruncated": false,
            }
        }
    });
    let part = serde_json::json!([{ "partId": part_id, "type": mime }]);
    let key = if is_html { "htmlBody" } else { "textBody" };
    if let Some(object) = value.as_object_mut() {
        object.insert(key.to_string(), part);
    }
    value
}

/// The RFC 8621 §4.1.4 body-part list that references an UPLOADED blob, for
/// editing the body of an EXISTING message: `bodyValues` is derived on a
/// stored message, so the octets travel as a blob and the part list names it.
pub fn blob_body_parts(blob_id: &str, is_html: bool) -> serde_json::Value {
    let (key, mime) = if is_html {
        ("htmlBody", "text/html")
    } else {
        ("textBody", "text/plain")
    };
    serde_json::json!({ key: [{ "blobId": blob_id, "type": mime }] })
}

/// Find the JMAP attachment blob id on a mail message matching the requested
/// streaming property. The attachment table is keyed by index via `PR_ATTACH_NUM`,
/// but a stream opened directly on `PR_ATTACH_DATA_BIN` has no `PR_ATTACH_NUM`
/// context on a message-scoped handle; when a message carries more than one
/// attachment the gateway fails closed (returns `None`) rather than serving the
/// first attachment's bytes for a client asking for attachment 2..N (coderabbit
/// — the correct per-attachment stream comes via `RopGetAttachmentTable` /
/// `RopOpenAttachment`, not yet wired). `None` also when the message has no
/// attachments, the property is not an attachment-data tag, or the requested
/// type is incompatible with `PTYP_BINARY`.
pub fn email_attachment_blob<'a>(
    email: &'a JmapEmail,
    property_tag: &crate::mapi::data::PropertyTag,
) -> Option<&'a crate::jmap::JmapAttachment> {
    if property_tag.property_id != PR_ATTACH_DATA_BIN {
        return None;
    }
    if !ttype_matches(
        property_tag.property_type,
        crate::mapi::data::PropertyType::PTYP_BINARY,
    ) {
        return None;
    }
    let atts = email.attachments.as_ref()?;
    // No PR_ATTACH_NUM context on a message-scoped stream: serving the first
    // attachment when several exist would return the wrong payload.
    if atts.len() > 1 {
        return None;
    }
    atts.first()
}

/// Resolve the JMAP attachment at the given `PR_ATTACH_NUM` (0-based index)
/// on a mail message. `RopOpenAttachment` / `RopGetAttachmentTable` enumerate
/// attachments by index: per MS-OXCMSG §2.2.2.6 `PR_ATTACH_NUM` is a
/// sequential integer identifying the attachment within the message, and
/// JMAP `email.attachments[]` is an ordered array, so the attachment at
/// array index `i` carries `PR_ATTACH_NUM == i`. Returns `None` when the
/// message has no attachments or `attach_num` is out of range.
pub fn email_attachment_by_num(
    email: &JmapEmail,
    attach_num: u32,
) -> Option<&crate::jmap::JmapAttachment> {
    let atts = email.attachments.as_ref()?;
    let idx = usize::try_from(attach_num).ok()?;
    atts.get(idx)
}

/// The set of `PR_ATTACH_NUM` values present on a message, in order. Used by
/// `RopGetValidAttachments` and `RopGetAttachmentTable` to enumerate the
/// attachment indices a client may pass to `RopOpenAttachment`.
pub fn email_attach_nums(email: &JmapEmail) -> Vec<u32> {
    match email.attachments.as_ref() {
        Some(atts) => (0..u32::try_from(atts.len()).unwrap_or(u32::MAX)).collect(),
        None => Vec::new(),
    }
}

/// Convert a single JMAP attachment into the `PropertyValue` cell set for the
/// requested MAPI column tags (column-order), used by the attachment-table
/// rows and by `RopGetProperties{Specific,All}` on an Attachment handle.
/// `attach_num` is the attachment's `PR_ATTACH_NUM` (its array index).
/// Unknown / incompatible tags fall back to a typed NULL exactly as
/// `email_to_cells` does, so the row decoder stays aligned.
pub fn attachment_to_cells(
    att: &crate::jmap::JmapAttachment,
    attach_num: u32,
    column_set: &[PropertyTag],
) -> Vec<PropertyValue> {
    let mut out = Vec::with_capacity(column_set.len());
    for tag in column_set {
        out.push(cell_for_attachment(att, attach_num, tag));
    }
    out
}

/// Emit a string-valued cell in the wire type the client ASKED for.
///
/// `ttype_matches` accepts `PtypString` and `PtypString8` interchangeably, so
/// answering a `PtypString` request with a `String8` cell (or vice versa) would
/// pass the gate but make the encoder write a different type than the client's
/// column descriptor. `PtypUnspecified` gets the property's natural
/// `PtypString` ([MS-OXPROPS] types every PidTagAttach* string as 0x001F).
/// The value is borrowed so a non-string request allocates nothing.
fn string_cell(value: &str, want: PropertyType) -> PropertyValue {
    use crate::mapi::data::PropertyType as T;
    match want {
        T::PTYP_STRING | T::PTYP_UNSPECIFIED => PropertyValue::String(value.to_string()),
        T::PTYP_STRING8 => PropertyValue::String8(value.to_string()),
        _ => PropertyValue::Null,
    }
}

fn cell_for_attachment(
    att: &crate::jmap::JmapAttachment,
    attach_num: u32,
    tag: &PropertyTag,
) -> PropertyValue {
    use crate::mapi::data::PropertyType as T;
    let id = tag.property_id;
    let want = tag.property_type;
    macro_rules! or_null {
        ($val:expr, $pat:expr) => {{
            if !ttype_matches(want, $pat) {
                return PropertyValue::Null;
            }
            $val
        }};
    }
    match id {
        PR_ATTACH_NUM => PropertyValue::Integer32(or_null!(attach_num as i32, T::PTYP_INTEGER32)),
        PR_ATTACH_LONG_FILENAME => string_cell(att.name.as_deref().unwrap_or(""), want),
        PR_ATTACH_FILENAME => string_cell(att.name.as_deref().unwrap_or(""), want),
        // [MS-OXOCNTC] §2.2.1.8.3: the contact photo attachment's display
        // name SHOULD be "ContactPicture.jpg"; for a mail attachment the
        // display name is the file name Outlook shows in the attachment list.
        PR_DISPLAY_NAME => string_cell(att.name.as_deref().unwrap_or(""), want),
        PR_ATTACH_MIME_TAG => string_cell(
            att.content_type
                .as_deref()
                .unwrap_or("application/octet-stream"),
            want,
        ),
        PR_ATTACH_EXTENSION => {
            // MS-OXPROPS PidTagAttachExtension: the file-name extension
            // INCLUDING the leading period (e.g. ".txt"); an empty string
            // when the name has no extension. Derive it from the name by
            // taking the substring from the last '.' onward (not the suffix
            // after the dot), so the dot is preserved.
            let ext = att
                .name
                .as_deref()
                .and_then(|n| n.rfind('.').map(|i| &n[i..]))
                .unwrap_or("");
            string_cell(ext, want)
        }
        PR_ATTACH_SIZE => {
            // PR_ATTACH_SIZE is PtypInteger32; an attachment ≥ 2 GiB would
            // wrap to a negative value under `as i32`. Saturate at i32::MAX
            // (the existing `saturate_i32` helper used by
            // PR_CONTENT_COUNT/PR_MESSAGE_SIZE) so the client sees a large but
            // valid size.
            let size = saturate_i32(att.size.unwrap_or(0));
            PropertyValue::Integer32(or_null!(size, T::PTYP_INTEGER32))
        }
        PR_ATTACH_METHOD => {
            // [MS-OXCMSG] §2.2.2.9: afByValue = 1 — the attachment data is in
            // PidTagAttachDataBinary. JMAP attachments are by-value; reference
            // (2) and storage (6) are not modelled by JMAP.
            PropertyValue::Integer32(or_null!(1i32, T::PTYP_INTEGER32))
        }
        PR_ATTACH_FLAGS => PropertyValue::Integer32(or_null!(0i32, T::PTYP_INTEGER32)),
        PR_ATTACH_CONTENT_ID => string_cell(att.cid.as_deref().unwrap_or(""), want),
        PR_ATTACH_CONTENT_LOCATION => PropertyValue::Null,
        TAG_ATTACH_DISPOSITION => string_cell(att.disposition.as_deref().unwrap_or(""), want),
        PR_ATTACH_ENCODING => PropertyValue::Binary(or_null!(Vec::new(), T::PTYP_BINARY)),
        // PR_ATTACH_DATA_BIN is stream-only ([MS-OXCMSG] §2.2.2.9): it can be
        // arbitrarily large and is fetched with RopOpenStream. A converter
        // Null would encode as a ZERO-LENGTH binary with Success, which reads
        // to the client as "the attachment is empty" instead of "stream it".
        // Answer the documented property error for exactly this case —
        // NotEnoughMemory (0x8007000E) tells the client to open a stream
        // ([MS-OXCDATA] §2.4.2) — and keep every other requested property in
        // the row.
        PR_ATTACH_DATA_BIN => {
            if att.size.unwrap_or(0) > 0
                && ttype_matches(want, crate::mapi::data::PropertyType::PTYP_BINARY)
            {
                PropertyValue::ErrorCode(0x8007_000E)
            } else {
                PropertyValue::Null
            }
        }
        _ => crate::mapi::data::PropertyValue::Null,
    }
}

/// Convert a contact-photo attachment into cells for the requested column set.
///
/// Mirrors [`attachment_to_cells`] but marks the row as the contact photo
/// (`PR_ATTACHMENT_CONTACTPHOTO` = true) and reports `PR_ATTACH_METHOD` 1
/// (attByValue), the shape Outlook expects for a contact picture.
pub fn contact_photo_to_cells(
    cp: &crate::mapi::session::ContactPhotoAttachment,
    attach_num: u32,
    column_set: &[PropertyTag],
) -> Vec<PropertyValue> {
    let att = crate::jmap::JmapAttachment {
        id: None,
        blob_id: None,
        size: Some(cp.bytes.len() as u64),
        content_type: Some(cp.mime.clone()),
        name: Some(cp.name.clone()),
        cid: None,
        disposition: None,
    };
    let mut out = Vec::with_capacity(column_set.len());
    for tag in column_set {
        let value = match tag.property_id {
            PR_ATTACHMENT_CONTACTPHOTO => {
                // Ask for PTYP_UNSPECIFIED must still be answered (the client
                // is saying "whatever type you have"), exactly as the mail
                // attachment converter does via `ttype_matches`.
                if ttype_matches(
                    tag.property_type,
                    crate::mapi::data::PropertyType::PTYP_BOOLEAN,
                ) {
                    PropertyValue::Boolean(true)
                } else {
                    PropertyValue::Null
                }
            }
            PR_ATTACH_METHOD => {
                if ttype_matches(
                    tag.property_type,
                    crate::mapi::data::PropertyType::PTYP_INTEGER32,
                ) {
                    PropertyValue::Integer32(1) // ATTACH_BY_VALUE
                } else {
                    PropertyValue::Null
                }
            }
            // The photo bytes are STREAM-ONLY (they can be arbitrarily large).
            // A converter Null would encode as a zero-length binary with
            // Success, which reads to the client as "the attachment is empty".
            // Return the property error [MS-OXCDATA] §2.4.2 defines for
            // exactly this: NotEnoughMemory (0x8007000E) tells the client to
            // open the value with RopOpenStream.
            PR_ATTACH_DATA_BIN if !cp.bytes.is_empty() => {
                if ttype_matches(
                    tag.property_type,
                    crate::mapi::data::PropertyType::PTYP_BINARY,
                ) {
                    PropertyValue::ErrorCode(0x8007_000E)
                } else {
                    PropertyValue::Null
                }
            }
            _ => cell_for_attachment(&att, attach_num, tag),
        };
        out.push(value);
    }
    out
}

/// Convert a JmapEmail into the `PropertyValue` cell set for the requested
/// MAPI column tags, in column-order. Unknown tags return
/// `PropertyValue::Null` so the row's StandardPropertyRow stays aligned; the
/// client treats NULL as "property absent". For named properties we return
/// Null too (named mapping is Phase 2).
pub fn email_to_cells(
    email: &JmapEmail,
    column_set: &[PropertyTag],
    kind: crate::mapi::session::FolderKind,
    mailbox_id: &str,
) -> Vec<PropertyValue> {
    let mut out = Vec::with_capacity(column_set.len());
    for tag in column_set {
        let val = cell_for_email(email, tag, kind, mailbox_id);
        out.push(val);
    }
    out
}

/// Render an address list as the `PidTagDisplay*` line: `Name <addr>`
/// entries joined with `; ` (the separator Exchange uses).
fn display_line(list: &Option<Vec<crate::jmap::JmapEmailAddress>>) -> String {
    let mut out = String::new();
    for addr in list.as_deref().unwrap_or_default() {
        let Some(email) = addr
            .email
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        else {
            continue;
        };
        if !out.is_empty() {
            out.push_str("; ");
        }
        match addr
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            Some(name) => {
                out.push_str(name);
                out.push_str(" <");
                out.push_str(email);
                out.push('>');
            }
            None => out.push_str(email),
        }
    }
    out
}

fn cell_for_email(
    email: &JmapEmail,
    tag: &PropertyTag,
    kind: crate::mapi::session::FolderKind,
    mailbox_id: &str,
) -> PropertyValue {
    use PropertyType as T;
    // Coerce the requested type to the scalar we will return; if the client
    // asks for a property with an incompatible type we return a per-type NULL
    // so the row decoder does not mis-slice subsequent columns.
    let id = tag.property_id;
    let want = tag.property_type;
    macro_rules! or_null {
        ($val:expr, $pat:expr) => {{
            if !ttype_matches(want, $pat) {
                return PropertyValue::Null;
            }
            $val
        }};
    }
    match id {
        PR_SUBJECT => PropertyValue::String(or_null!(
            email.subject.clone().unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_MESSAGE_CLASS => PropertyValue::String(or_null!(
            message_class_for(kind).to_string(),
            T::PTYP_STRING
        )),
        PR_NORMALIZED_SUBJECT => PropertyValue::String(or_null!(
            email.subject.clone().unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_BODY => {
            // Per RFC 8621 §4.1.4, `bodyValues` is keyed by `partId` from
            // `textBody`. Resolve PR_BODY through `textBody[0].partId`; fall
            // back to the HTML part only when no text part exists. Iterating
            // `bodyValues.values().next()` is non-deterministic and can return
            // the HTML body as PR_BODY (or vice-versa).
            let txt = email_body_text(email).unwrap_or_default();
            PropertyValue::String8(or_null!(txt, T::PTYP_STRING8))
        }
        PR_BODY_HTML => {
            // Resolve through `htmlBody[0].partId`; null if no HTML part.
            // A4: serve the sanitised body, not the stored attacker-authored bytes.
            let html = email_body_html_for_client(email).unwrap_or_default();
            PropertyValue::String(or_null!(html, T::PTYP_STRING))
        }
        PR_RTF_COMPRESSED => {
            // A genuine MS-OXRTFCP stream synthesised from the live body, never
            // the HTML bytes under the RTF tag (MS-OXBBODY §2).
            let raw = crate::mapi::rtf::body_to_rtf(
                email_body_html(email).as_deref(),
                email_body_text(email).as_deref(),
            );
            match crate::mapi::rtf::compress(&raw) {
                Ok(bytes) => PropertyValue::Binary(or_null!(bytes, T::PTYP_BINARY)),
                Err(_) => PropertyValue::Null,
            }
        }
        PR_RTF_IN_SYNC => PropertyValue::Boolean(or_null!(rtf_in_sync(email), T::PTYP_BOOLEAN)),
        PR_SENDER_NAME => PropertyValue::String(or_null!(
            email
                .from
                .as_ref()
                .and_then(|a| a.first())
                .and_then(|a| a.name.clone())
                .unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_DISPLAY_TO => PropertyValue::String(or_null!(display_line(&email.to), T::PTYP_STRING)),
        PR_DISPLAY_CC => PropertyValue::String(or_null!(display_line(&email.cc), T::PTYP_STRING)),
        PR_DISPLAY_BCC => PropertyValue::String(or_null!(display_line(&email.bcc), T::PTYP_STRING)),
        PR_SENDER_EMAIL => PropertyValue::String(or_null!(
            email
                .from
                .as_ref()
                .and_then(|a| a.first())
                .and_then(|a| a.email.clone())
                .unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_SENDER_ENTRYID => PropertyValue::Binary(or_null!(
            oneoff_entry_id(
                email
                    .sender
                    .as_ref()
                    .or(email.from.as_ref())
                    .and_then(|a| a.first())
                    .and_then(|a| a.email.as_deref())
                    .unwrap_or(""),
                email
                    .sender
                    .as_ref()
                    .or(email.from.as_ref())
                    .and_then(|a| a.first())
                    .and_then(|a| a.name.as_deref())
                    .unwrap_or(""),
                crate::mapi::store::ENTRIESKIND_SMTP,
            ),
            T::PTYP_BINARY
        )),
        PR_SENT_REPRESENTING_NAME => PropertyValue::String(or_null!(
            email
                .from
                .as_ref()
                .and_then(|a| a.first())
                .and_then(|a| a.name.clone())
                .unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_SENT_REPRESENTING_EMAIL => PropertyValue::String(or_null!(
            email
                .from
                .as_ref()
                .and_then(|a| a.first())
                .and_then(|a| a.email.clone())
                .unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_MESSAGE_DELIVERY_TIME => match iso8601_to_filetime(email.received_at.as_deref()) {
            Some(ft) => PropertyValue::Time(or_null!(ft, T::PTYP_TIME)),
            None => PropertyValue::Null,
        },
        PR_CLIENT_SUBMIT_TIME => match iso8601_to_filetime(email.sent_at.as_deref()) {
            Some(ft) => PropertyValue::Time(or_null!(ft, T::PTYP_TIME)),
            None => PropertyValue::Null,
        },
        PR_MESSAGE_SIZE => PropertyValue::Integer32(or_null!(
            i32::try_from(email.size.unwrap_or(0)).unwrap_or(i32::MAX),
            T::PTYP_INTEGER32
        )),
        PR_HAS_ATTACHMENTS => PropertyValue::Boolean(or_null!(
            email.has_attachment.unwrap_or(false),
            T::PTYP_BOOLEAN
        )),
        PR_MESSAGE_FLAGS => PropertyValue::Integer32(or_null!(
            core_message_flags(email, kind) as i32,
            T::PTYP_INTEGER32
        )),
        PR_IMPORTANCE => {
            PropertyValue::Integer32(or_null!(importance_for(email), T::PTYP_INTEGER32))
        }
        PR_FLAG_STATUS => {
            PropertyValue::Integer32(or_null!(flag_status_for(email), T::PTYP_INTEGER32))
        }
        PR_SENSITIVITY => PropertyValue::Integer32(or_null!(0, T::PTYP_INTEGER32)),
        PR_INTERNET_MESSAGE_ID => PropertyValue::String(or_null!(
            email.message_id.clone().unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_IN_REPLY_TO_ID => PropertyValue::String(or_null!(
            email
                .in_reply_to
                .as_ref()
                .and_then(|v| v.first())
                .cloned()
                .unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_INTERNET_REFERENCES => PropertyValue::String(or_null!(
            email
                .references
                .as_ref()
                .map(|v| v.join(" "))
                .unwrap_or_default(),
            T::PTYP_STRING
        )),
        PR_CONVERSATION_ID => {
            PropertyValue::Binary(or_null!(conversation_id_for(email), T::PTYP_BINARY))
        }
        PR_ENTRYID | PR_SEARCH_KEY => PropertyValue::Binary(or_null!(
            message_entry_id(email, mailbox_id, kind),
            T::PTYP_BINARY
        )),
        // PR_RECORD_KEY is a stable per-record backend key (MS-OXPROPS), NOT
        // the EntryID. Splitting it here lets callers receive a constant
        // backend identifier instead of one that changes with the synthesised
        // entry id representation.
        PR_RECORD_KEY => PropertyValue::Binary(or_null!(
            email
                .id
                .as_deref()
                .map(|id| id.as_bytes().to_vec())
                .unwrap_or_default(),
            T::PTYP_BINARY
        )),
        PR_PARENT_ENTRYID => {
            PropertyValue::Binary(or_null!(folder_entry_id(mailbox_id), T::PTYP_BINARY))
        }
        PR_MID => PropertyValue::Integer64(or_null!(
            message_id_from_jmap(email.id.as_deref().unwrap_or("")) as i64,
            T::PTYP_INTEGER64
        )),
        PR_CHANGE_KEY => PropertyValue::Binary(or_null!(change_key_for(email), T::PTYP_BINARY)),
        // Audit §2f.2 — PR_PREDECESSOR_CHANGE_LIST (MS-OXCFXICS §2.2.2.3):
        // a `PredecessorChangeList` of binary-sorted `SizedXid` structures
        // listing the prior revisions of the message. Outlook uses this
        // (with PR_CHANGE_KEY) for multi-device conflict resolution; the
        // prior code fell through to `Null`, which Outlook read as "no
        // predecessor graph", causing spurious "item changed" sync errors
        // on the second device to touch a message.
        PR_PREDECESSOR_CHANGE_LIST => {
            PropertyValue::Binary(or_null!(predecessor_change_list_for(email), T::PTYP_BINARY))
        }
        PR_LAST_MODIFICATION_TIME => match iso8601_to_filetime(email.received_at.as_deref()) {
            Some(ft) => PropertyValue::Time(or_null!(ft, T::PTYP_TIME)),
            None => PropertyValue::Null,
        },
        PR_LAST_MODIFIER_NAME => PropertyValue::String8(or_null!(String::new(), T::PTYP_STRING8)),
        PR_READ => PropertyValue::Boolean(or_null!(is_read(email), T::PTYP_BOOLEAN)),
        PR_HAS_NAMED_PROPERTIES => PropertyValue::Boolean(or_null!(false, T::PTYP_BOOLEAN)),
        PR_NATIVE_BODY => {
            PropertyValue::Integer32(or_null!(native_body_value(email), T::PTYP_INTEGER32))
        }
        // Folder-level ids on a message request echo the parent folder id.
        PR_FOLDER_ID => PropertyValue::Integer64(or_null!(
            folder_id_from_backend(mailbox_id) as i64,
            T::PTYP_INTEGER64
        )),
        PR_PARENT_FOLDER_ID => PropertyValue::Integer64(or_null!(
            folder_id_from_backend(mailbox_id) as i64,
            T::PTYP_INTEGER64
        )),
        _ => PropertyValue::Null,
    }
}

// ---------------------------------------------------------------------------
// SetProperties / DeleteProperties -> JMAP Email/set update patch
// ---------------------------------------------------------------------------
//
// These pure converters turn the MAPI property values Outlook sends in a
// RopSetProperties / RopDeleteProperties on an open Message object into the
// JMAP Email/set `update` patch object (RFC 8621 4.5) the handler hands to
// JmapClient::update_email. The translateable scalar compose props Outlook
// edits on a draft/reply or toggles via the ribbon -- subject, importance,
// follow-up flag -- map directly to JMAP fields; the remaining props fall
// into three buckets so a single untranslatable entry never drops the rest:
//
//   * PR_BODY / PR_BODY_HTML (the long-text body): RFC 8621 §4.1 marks
//     `textBody`/`htmlBody`/`bodyValues` immutable, so the body is written by
//     the OpenStream/WriteStream ROPs and committed on RopSaveChangesMessage
//     ([MS-OXCMSG] §2.2.1.58 lists the body as streamable) — here these props
//     report NO_SUPPORT so Outlook edits the body through the stream path
//     rather than a partial patch that could not be applied.
//   * Read-only / intrinsic props (PR_ENTRYID, PR_MID, change keys,
//     delivery/submit times): NO_SUPPORT, surfaced as a PropertyProblem per
//     MS-OXCDATA 2.7 so Outlook's state machine learns the value did not take.
//   * Named properties (0x8000 bit, e.g. PidLidCategories) and unknowns:
//     MAPI_E_NO_SUPPORT problems — a named-property write is never silently
//     accepted (the gateway persists no named-property table).
//
// MS-OXOFLAG 2.2.1.1 PidTagFlagStatus: 0x01 followupComplete, 0x02
// followupFlagged, absent = unflagged. Maps to the JMAP keyword $flagged.
// MS-OXOMSG importance: 0 Low, 1 Normal (default), 2 High; 2 sets $important.
// PR_READ / PR_MESSAGE_FLAGS: the read bit maps to the JMAP keyword $seen
// ([MS-OXCMSG] §2.2.1.53, §2.2.1.6); every other message flag is server-owned.
//
// RFC 8621 §4.1 marks `subject` immutable, so the subject mapping below is a
// deliberate deviation: it relies on the backend's in-place content update
// (Stalwart accepts it, as the EAS/EWS create paths already rely on) and a
// refusal is surfaced as a MAPI error by the ROP layer — never a fake success.
// Without it a MAPI subject edit would be unrepresentable (RFC 8621 requires
// destroy + create, which would churn the ServerId the client holds).
//
// This module is the wire-array -> JSON-bridge half of the property-write
// ROPs; it stays I/O-free so it is fully unit-testable.

use crate::mapi::data::TaggedPropertyValue;

/// The MAPI->JMAP translation outcome for one property-write ROP: the patch
/// object to merge into a JMAP Email/set `update` entry keyed by email id,
/// and the per-property problems for entries that could not be applied.
#[derive(Debug, Clone, Default)]
pub struct PropertyPatch {
    /// A JSON object of { "jmapField": <value> } entries collected from the
    /// translatable MAPI props, suitable as the inner value of an
    /// `update: { <emailId>: <this> }` Email/set call.
    pub patch: serde_json::Map<String, serde_json::Value>,
    /// Per-property failures (PropertyProblem) for entries the gateway could
    /// not translate; the handler folds these into the response envelope's
    /// PropertyProblem array.
    pub problems: Vec<crate::mapi::data::PropertyProblem>,
}

impl PropertyPatch {
    pub fn is_empty(&self) -> bool {
        self.patch.is_empty()
    }

    /// Record a per-property problem without aborting the loop; a single
    /// untranslatable tag must not drop the rest of the SetProperties payload.
    fn problem(&mut self, index: u16, tag: crate::mapi::data::PropertyTag, code: u32) {
        self.problems.push(crate::mapi::data::PropertyProblem {
            index,
            tag,
            error_code: code,
        });
    }
}

/// MAPI_E_NO_SUPPORT (0x80040102). Props that are intrinsic/read-only and
/// cannot be set client side (PR_MESSAGE_FLAGS, PR_ENTRYID, PR_MID, ...)
/// translate to this HRESULT in the PropertyProblem array.
const ERR_NO_SUPPORT: u32 = 0x8004_0102;
/// MAPI_E_INVALID_TYPE (0x80040028) when the client sends a value type that
/// does not match the canonical type the gateway applies.
const ERR_INVALID_TYPE: u32 = 0x8004_0028;

/// Translate a RopSetProperties TaggedPropertyValue array into a JMAP
/// Email/set update patch. `index` in the returned problems is the 0-based
/// position of the offending entry in the request `PropertyValues` array,
/// per MS-OXCDATA 2.7 PropertyProblem.
pub fn set_values_to_patch(values: &[TaggedPropertyValue]) -> PropertyPatch {
    use crate::mapi::data::PropertyValue;
    let mut out = PropertyPatch::default();
    for (idx, tv) in values.iter().enumerate() {
        let index = u16::try_from(idx).unwrap_or(u16::MAX);
        let tag = tv.tag;
        match tag.property_id {
            PR_SUBJECT => match &tv.value {
                PropertyValue::String(s) | PropertyValue::String8(s) => {
                    out.patch
                        .insert("subject".to_string(), serde_json::Value::String(s.clone()));
                }
                PropertyValue::Null => {}
                _ => out.problem(index, tag, ERR_INVALID_TYPE),
            },
            PR_IMPORTANCE => match int32_value(&tv.value) {
                Some(2) => out.set_keyword(true, "$important"),
                Some(0) | Some(1) => out.set_keyword(false, "$important"),
                Some(_) => out.problem(index, tag, ERR_INVALID_TYPE),
                None if matches!(tv.value, PropertyValue::Null) => {}
                None => out.problem(index, tag, ERR_INVALID_TYPE),
            },
            // [MS-OXCMSG] §2.2.1.53: PidTagRead is the read bit of the message
            // in boolean form; both spellings of the same fact are honoured so
            // a client that marks read/unread through SetProperties (rather
            // than RopSetMessageReadFlag) is not silently ignored.
            PR_READ => match &tv.value {
                PropertyValue::Boolean(read) => out.set_keyword(*read, "$seen"),
                PropertyValue::Null => {}
                _ => out.problem(index, tag, ERR_INVALID_TYPE),
            },
            // [MS-OXCMSG] §2.2.1.6: the flags are a bitwise OR of server-owned
            // state. Only mfRead is a client decision (it is what
            // RopSetMessageReadFlag changes), so it maps to `$seen`; the
            // remaining bits are accepted and ignored — the read path derives
            // them from the backend (core_message_flags), and a problem would
            // make Outlook believe the whole write failed.
            PR_MESSAGE_FLAGS => match int32_value(&tv.value) {
                Some(flags) => out.set_keyword(flags & msgflag::READ as i32 != 0, "$seen"),
                None if matches!(tv.value, PropertyValue::Null) => {}
                None => out.problem(index, tag, ERR_INVALID_TYPE),
            },
            PR_FLAG_STATUS => match int32_value(&tv.value) {
                // MS-OXOFLAG 2.2.1.1: 0x02 followupFlagged sets the flag; 0x01
                // followupComplete marks it done (no JMAP keyword analogue -
                // clear the flag); any other value clears the flag too.
                Some(0x02) => out.set_keyword(true, "$flagged"),
                Some(_) => out.set_keyword(false, "$flagged"),
                None if matches!(tv.value, PropertyValue::Null) => {}
                None => out.problem(index, tag, ERR_INVALID_TYPE),
            },
            PR_FOLLOWUP_ICON | PR_TODO_ITEM_FLAGS => {
                // No JMAP keyword analogue; tolerated as a no-op success. The
                // read path synthesises defaults so the client view stays
                // coherent across the read-modify-write cycle.
            }
            // Body long-text props report NO_SUPPORT: JMAP bodies are
            // Blob/upload-backed, coordinated through the OpenStream/
            // WriteStream ROPs (audit 2a #2). Reporting NO_SUPPORT (rather
            // than silently dropping) lets Outlook edit the body through the
            // stream path rather than corrupt a partial patch.
            PR_BODY | PR_BODY_HTML => out.problem(index, tag, ERR_NO_SUPPORT),
            // Read-only / intrinsic props.
            PR_ENTRYID
            | PR_PARENT_ENTRYID
            | PR_RECORD_KEY
            | PR_SEARCH_KEY
            | PR_MID
            | PR_CHANGE_KEY
            | PR_CONVERSATION_ID
            | PR_MESSAGE_DELIVERY_TIME
            | PR_CLIENT_SUBMIT_TIME => out.problem(index, tag, ERR_NO_SUPPORT),
            _ => {
                // Unknown or named property (0x8000 bit, e.g. PidLidCategories
                // as an MV string): report MAPI_E_NO_SUPPORT rather than a
                // silent no-op success. Previously the translator recorded
                // neither a patch nor a problem, so Outlook believed an
                // uncategorised write (categories / Importance / flag set via
                // a named prop) was persisted when it was not — a correctness
                // bug surfaced by the qodo #7 / cubic #27 review. The MV
                // bytes were already sized-and-skipped by the decoder, so the
                // chain stays byte-aligned; persistence lands in Phase 2 once
                // the named-property GUID/LID table is wired.
                out.problem(index, tag, ERR_NO_SUPPORT)
            }
        }
    }
    out
}

impl PropertyPatch {
    /// Set/clear a JMAP keyword via the RFC 8621 `keywords/$NAME` patch path
    /// (an `Email/set` update entry — distinct from the `Email/query`
    /// `_keyword$NAME` filter condition the same name would suggest).
    /// Setting `true` adds the keyword; `Value::Null` removes it.
    fn set_keyword(&mut self, set: bool, name: &str) {
        let key = format!("keywords/{name}");
        self.patch.insert(
            key,
            if set {
                serde_json::json!(true)
            } else {
                serde_json::Value::Null
            },
        );
    }
}

/// Staged-attachment property write, collected from a `RopSetProperties`
/// against an attachment handle created by `RopCreateAttachment`.
///
/// An attachment being composed has no backend object yet, so its metadata
/// (file name, MIME type, content id, disposition) and even its bytes can only
/// be staged; the next `RopSaveChangesMessage` serialises them into the
/// message MIME. Derived properties (`PR_ATTACH_SIZE`, `PR_ATTACH_METHOD`,
/// `PR_ATTACH_NUM`) are accepted as no-ops because the gateway computes them.
#[derive(Debug, Default)]
pub struct AttachPatch {
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub content_id: Option<String>,
    pub disposition: Option<String>,
    /// Inline `PR_ATTACH_DATA_BIN` bytes (small attachments a client writes
    /// with SetProperties instead of a stream).
    pub data: Option<Vec<u8>>,
    pub problems: Vec<crate::mapi::data::PropertyProblem>,
}

/// Translate a `RopSetProperties` tag/value array against a staged attachment
/// into an [`AttachPatch`].
pub fn attachment_set_values_to_patch(values: &[TaggedPropertyValue]) -> AttachPatch {
    use crate::mapi::data::PropertyValue;
    let mut out = AttachPatch::default();
    let mut problem = |idx: usize, tag: PropertyTag, code: u32| {
        let index = u16::try_from(idx).unwrap_or(u16::MAX);
        out.problems.push(crate::mapi::data::PropertyProblem {
            index,
            tag,
            error_code: code,
        });
    };
    for (idx, tv) in values.iter().enumerate() {
        let tag = tv.tag;
        match (tag.property_id, &tv.value) {
            (
                PR_ATTACH_LONG_FILENAME | PR_ATTACH_FILENAME | PR_DISPLAY_NAME,
                PropertyValue::String(s),
            )
            | (
                PR_ATTACH_LONG_FILENAME | PR_ATTACH_FILENAME | PR_DISPLAY_NAME,
                PropertyValue::String8(s),
            ) => {
                out.name = Some(s.clone());
            }
            (PR_ATTACH_MIME_TAG, PropertyValue::String(s))
            | (PR_ATTACH_MIME_TAG, PropertyValue::String8(s)) => {
                out.content_type = Some(s.clone());
            }
            (PR_ATTACH_CONTENT_ID, PropertyValue::String(s))
            | (PR_ATTACH_CONTENT_ID, PropertyValue::String8(s)) => {
                out.content_id = Some(s.trim().trim_matches(|c| c == '<' || c == '>').to_string());
            }
            (TAG_ATTACH_DISPOSITION, PropertyValue::String(s))
            | (TAG_ATTACH_DISPOSITION, PropertyValue::String8(s)) => {
                out.disposition = Some(s.clone());
            }
            (PR_ATTACH_DATA_BIN, PropertyValue::Binary(bytes)) => {
                out.data = Some(bytes.clone());
            }
            // Derived or irrelevant for a staged attachment: accepted as a
            // no-op so a client that sets them is not told the write failed.
            (PR_ATTACH_SIZE | PR_ATTACH_METHOD | PR_ATTACH_NUM | PR_ATTACH_FLAGS, _) => {}
            (_, PropertyValue::Null) => {}
            (
                PR_ATTACH_LONG_FILENAME
                | PR_ATTACH_FILENAME
                | PR_DISPLAY_NAME
                | PR_ATTACH_MIME_TAG
                | PR_ATTACH_CONTENT_ID
                | TAG_ATTACH_DISPOSITION
                | PR_ATTACH_DATA_BIN,
                _,
            ) => problem(idx, tag, ERR_INVALID_TYPE),
            _ => problem(idx, tag, ERR_NO_SUPPORT),
        }
    }
    out
}

/// Translate a RopDeleteProperties tag array into a JMAP Email/set update
/// patch clearing the translateable props (subject -> empty; importance /
/// follow-up flag keywords removed). Read-only / intrinsic props report
/// NO_SUPPORT; unknown props are tolerated as no-op successes (MAPI delete
/// of a missing prop is a no-op).
pub fn delete_tags_to_patch(tags: &[crate::mapi::data::PropertyTag]) -> PropertyPatch {
    let mut out = PropertyPatch::default();
    for (idx, tag) in tags.iter().enumerate() {
        let index = u16::try_from(idx).unwrap_or(u16::MAX);
        match tag.property_id {
            // JMAP `Email` content is immutable (RFC 8621 §4.6 has no patch
            // for the subject); an `Email/set` `subject` update is rejected or
            // discarded, so clearing PR_SUBJECT through the shared patch is a
            // false success. Report it NO_SUPPORT like the other immutable
            // properties — a draft clear goes through the compose stage instead.
            PR_SUBJECT => out.problem(index, *tag, ERR_NO_SUPPORT),
            PR_IMPORTANCE => out.set_keyword(false, "$important"),
            PR_FLAG_STATUS => out.set_keyword(false, "$flagged"),
            PR_BODY | PR_BODY_HTML => out.problem(index, *tag, ERR_NO_SUPPORT),
            PR_MESSAGE_FLAGS
            | PR_ENTRYID
            | PR_PARENT_ENTRYID
            | PR_RECORD_KEY
            | PR_SEARCH_KEY
            | PR_MID
            | PR_CHANGE_KEY
            | PR_CONVERSATION_ID
            | PR_MESSAGE_DELIVERY_TIME
            | PR_CLIENT_SUBMIT_TIME => out.problem(index, *tag, ERR_NO_SUPPORT),
            _ => {}
        }
    }
    out
}

/// Extract a signed 32-bit integer from a PtypInteger32 / PtypInteger16 value.
fn int32_value(v: &crate::mapi::data::PropertyValue) -> Option<i32> {
    use crate::mapi::data::PropertyValue;
    match v {
        PropertyValue::Integer32(i) => Some(*i),
        PropertyValue::Integer16(i) => Some(i32::from(*i)),
        _ => None,
    }
}

fn importance_for(email: &JmapEmail) -> i32 {
    // Symmetric with set_values_to_patch, which maps PR_IMPORTANCE=2 (High)
    // -> `$important` and 0/1 -> no keyword; so the read side returns 2
    // (High) when `$important` is present, else 1 (Normal). The previous
    // impl returned 1 for the present case, making a set-then-read round
    // trip appear to drop the importance (cubic review #28).
    if email
        .keywords
        .as_ref()
        .is_some_and(|k| k.contains_key("$important"))
    {
        return 2;
    }
    1 // default Normal (PR_IMPORTANCE 0x0017)
}

fn flag_status_for(email: &JmapEmail) -> i32 {
    // MS-OXOFLAG 2.2.1.1 PR_FLAG_STATUS (0x1090): 0x02 followupFlagged,
    // 0x01 followupComplete, 0x00 no flag. Symmetric with
    // set_values_to_patch (which maps $flagged -> PR_FLAG_STATUS=0x02) so a
    // set-then-read round trip preserves the flag rather than reading Null
    // (cubic review #29). `followupComplete` is not modelled by a JMAP
    // keyword, so it reads back as 0x00 — consistent with the write side
    // (only 0x02 sets $flagged; 0x01 clears it).
    if email
        .keywords
        .as_ref()
        .is_some_and(|k| k.contains_key("$flagged"))
    {
        0x02
    } else {
        0x00
    }
}

fn conversation_id_for(email: &JmapEmail) -> Vec<u8> {
    // Hash the JMAP threadId (RFC 8621 s4.1.3) into a 16-byte MAPI
    // ConversationId (PID 3013 is 16 bytes), so Outlook collapses threads.
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    let src = email
        .thread_id
        .as_deref()
        .unwrap_or_else(|| email.message_id.as_deref().unwrap_or(""));
    for b in src.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&h.to_le_bytes());
    out[8..].copy_from_slice(&(h.rotate_left(17) ^ h).to_le_bytes());
    out.to_vec()
}

/// `NamespaceGuid` (MS-OXCFXICS §2.2.2.2) for the message-store change
/// numbers the gateway synthesises. All XIDs that share a `NamespaceGuid`
/// MUST share the same `LocalId` length, so this is the one fixed identity
/// the gateway commits to; the 8-byte `LocalId` is derived per message below.
/// Real Exchange uses the store GUID here; the gateway emulates a stable,
/// non-zero replica identity so Outlook's conflict-detection treats every
/// synthesised change key as a member of one replica set (no all-zero GUID,
/// which would collide with the "no value" sentinel on some clients).
const STORE_CHANGE_KEY_NAMESPACE_GUID: [u8; 16] = [
    0x7b, 0x4e, 0x91, 0xcd, 0xa2, 0x44, 0x47, 0x6f, 0xbc, 0x6b, 0x42, 0x2e, 0x1c, 0x58, 0x6a, 0x9d,
];

/// Per MS-OXCFXICS §2.2.2.2 an `XID` is `NamespaceGuid(16) + LocalId(1..8)`.
/// This helper folds the message's stable JMAP id and a **revision digest**
/// (a deterministic hash of the fields the gateway edits via `Email/set`:
/// `keywords`, `mailboxIds`, `subject`, `preview`, and `blobId`) into an
/// 8-byte `LocalId`. RFC 8621 `receivedAt` is a *delivery* timestamp that
/// never changes when a message is edited, so it cannot serve as a revision
/// signal; a digest of the mutable fields actually does, so successive edits
/// (read/flag flip, move, draft rewrite) yield different change keys (the
/// audit §2f.2 concern: a UID-only / immutable-time key hides edits from
/// Outlook's conflict resolver), while the JMAP id keeps the change key stable
/// across reads of the same revision.
fn change_key_for(email: &JmapEmail) -> Vec<u8> {
    let local_id = message_change_local_id(
        email.id.as_deref().unwrap_or(""),
        message_revision_digest(email),
    );
    let mut out = Vec::with_capacity(16usize.saturating_add(local_id.len()));
    out.extend_from_slice(&STORE_CHANGE_KEY_NAMESPACE_GUID);
    out.extend_from_slice(&local_id);
    out
}

/// Serialise the audit §2f.2 `PredecessorChangeList`
/// (MS-OXCFXICS §2.2.2.3): a concatenation of binary-sorted `SizedXid`
/// structures (`XidSize(1) + XID`) listing the change numbers of prior
/// revisions of the message. For a freshly-materialised row there is no
/// prior revision, so this emits a single-element list seeded with the row's
/// own change key (the current revision) — Outlook treats it as the seed
/// entry of the predecessor graph, which is exactly how a first-edition
/// message looks on a real store. The list MUST be binary-sorted by the
/// `SizedXid` bytes; with a single entry no sort is needed.
fn predecessor_change_list_for(email: &JmapEmail) -> Vec<u8> {
    let ck = change_key_for(email);
    // XidSize is a single byte; the namespace GUID (16) + LocalId (≤8) keep
    // the XID within the 1..=255 byte range comfortably.
    let xsz = u8::try_from(ck.len()).unwrap_or(255);
    let mut out = Vec::with_capacity(1usize.saturating_add(ck.len()));
    out.push(xsz);
    out.extend_from_slice(&ck);
    out
}

/// Fold a JMAP message id + a per-revision digest into the 8-byte `LocalId`
/// of a store change-key XID (audit §2f.2). The id half keeps the key stable
/// per revision; the `revision_digest` half mixes in so an edited message
/// (a new revision → a new digest) yields a different XID even though the
/// JMAP id is unchanged.
fn message_change_local_id(jmap_id: &str, revision_digest: u64) -> [u8; 8] {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    for b in jmap_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    // Stir the revision digest into the high 32 bits so an edited message
    // (new digest) yields a different XID even though the JMAP id is
    // unchanged. The digest is derived from the mutable fields the gateway
    // actually edits via `Email/set` (keywords, mailboxIds, subject, preview,
    // blobId); RFC 8621 `receivedAt` is immutable and must NOT be used as a
    // revision signal.
    h ^= revision_digest.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h = h.wrapping_mul(FNV_PRIME);
    h.to_le_bytes()
}

/// Compute a deterministic 64-bit digest of the fields a JMAP `Email/set` edit
/// mutates (audit §2f.2): `keywords` (read/unread, flag, draft, custom
/// labels), `mailboxIds` (move/archive), and the body-bearing `subject`,
/// `preview`, `blobId` (a draft rewrite changes `blobId`). Folding this into
/// the change-key LocalId makes a real edit flip the XID, so a second device
/// editing the same message yields a distinct change key Outlook treats as a
/// new revision rather than re-reading the stale one. The mapping is kept as
/// a single FNV-1a pass over sorted key lists for determinism across reads
/// of the same revision.
fn message_revision_digest(email: &JmapEmail) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    let mut acc = |part: &str| {
        for b in part.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(FNV_PRIME);
        }
    };
    if let Some(kws) = email.keywords.as_ref() {
        let mut ks: Vec<&String> = kws.keys().collect();
        ks.sort();
        for k in ks {
            acc(k);
            acc(if kws[k] { "1" } else { "0" });
        }
    }
    if let Some(mb) = email.mailbox_ids.as_ref() {
        let mut ms: Vec<&String> = mb.keys().collect();
        ms.sort();
        for m in ms {
            acc(m);
            acc(if mb[m] { "1" } else { "0" });
        }
    }
    if let Some(s) = email.subject.as_deref() {
        acc(s);
    }
    if let Some(s) = email.preview.as_deref() {
        acc(s);
    }
    if let Some(s) = email.blob_id.as_deref() {
        acc(s);
    }
    h
}

/// Aggregate JMAP message-id + mailbox-id into a stable 64-bit MAPI mid.
pub fn message_id_from_jmap(jmap_id: &str) -> u64 {
    folder_id_from_backend(jmap_id)
}

// ----------------------------------------------------------------------------
// MAPI EntryId synthesis
// ----------------------------------------------------------------------------

/// Per Outlook's one-off entry id (MS-OXCDATA s2.6.3.3), the provider uid for
/// an SMTP address. The 16-byte GUID `00020D01-....` is the MAPI one-off
/// provider uid; we synthesize the minimal entry id Outlook needs to display
/// sender addresses.
pub const ENTRIESKIND_SMTP: u8 = 0x00;

/// Provider UID for the MAPI one-off entry id (MS-OXCDATA s2.6.3.3 / s2.6.2.1).
/// Bytes: 00020D01 (one-off) — see PR_*_ENTRYID constants.
const ONEOFF_PROVIDER_UID: [u8; 16] = [
    0x81, 0x2b, 0x1f, 0xa4, 0xbe, 0xa3, 0x10, 0x19, 0x9d, 0x6e, 0x00, 0xdd, 0x01, 0x0f, 0x54, 0x40,
];

const MDB_PROVIDER_UID: [u8; 16] = [
    0x1b, 0x55, 0xfa, 0x20, 0xaa, 0x66, 0x11, 0xcd, 0x9b, 0xc8, 0x00, 0xaa, 0x00, 0x2f, 0xc4, 0x5a,
];

/// Per MS-OXCDATA §2.2.5.1 One-Off EntryID Structure, synthesize a one-off
/// entry id for an SMTP address. Layout: Flags(4)=0, ProviderUID(16),
/// Version(2)=0, ControlWord(2) with the U bit selecting Unicode null widths,
/// DisplayName (null-terminated), AddressType (null-terminated "SMTP"),
/// EmailAddress (null-terminated). Fields are null-terminated, NOT length
/// prefixed.
pub fn oneoff_entry_id(email_addr: &str, display_name: &str, _kind: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        28usize
            .saturating_add(email_addr.len().saturating_mul(2))
            .saturating_add(display_name.len().saturating_mul(2))
            .saturating_add(5),
    );
    out.extend_from_slice(&0x00000000u32.to_le_bytes()); // Flags (long-term)
    out.extend_from_slice(&ONEOFF_PROVIDER_UID); // 16 bytes
    out.extend_from_slice(&0u16.to_le_bytes()); // Version = 0x0000
    // Control word: U=1 (Unicode), Format=TextOnly=0x0006, MAE/M = 0.
    // Word value = 0x0000 | (1<<0) = TextOnly with U bit. We want U=1 so the
    // null terminators are 2 bytes (UTF-16). Use the documented HTML defaults:
    // for a sender one-off, TextAndHtml=0x0016 with U bit 0x0001 -> 0x0017.
    // Keep the canonical short form: U=1 | Format=TextOnly=0x0006.
    let ctrl: u16 = 0x0001 | 0x0006; // U bit + TextOnly
    out.extend_from_slice(&ctrl.to_le_bytes());
    // DisplayName — null-terminated UTF-16LE (U=1 → 2-byte NUL).
    for u in display_name.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // 2-byte NUL (U=1)
    // AddressType — "SMTP", null-terminated ASCII (matches U=1 -> 2-byte NUL).
    out.extend_from_slice(b"SMTP");
    out.extend_from_slice(&0u16.to_le_bytes());
    // EmailAddress — null-terminated UTF-16LE.
    for u in email_addr.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Synthesise the message entry id (MS-OXCDATA s2.6.3.5 "Folder entry id":
/// flags(4) + provider uid(16) + folder id (8 LE) + message id (8 LE) +
/// instance id (8 LE)) so Outlook can re-open the message by id.
pub fn message_entry_id(
    email: &JmapEmail,
    mailbox_id: &str,
    kind: crate::mapi::session::FolderKind,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(28usize.saturating_add(mailbox_id.len()).saturating_add(16));
    out.extend_from_slice(&0x01000000u32.to_le_bytes()); // flags: MAPI message
    out.extend_from_slice(&MDB_PROVIDER_UID);
    out.extend_from_slice(&folder_id_from_backend(mailbox_id).to_le_bytes());
    out.extend_from_slice(&message_id_from_jmap(email.id.as_deref().unwrap_or("")).to_le_bytes());
    // Instance id == message id for the non-recurring case.
    out.extend_from_slice(&message_id_from_jmap(email.id.as_deref().unwrap_or("")).to_le_bytes());
    let _ = kind;
    out
}

/// Synthesise a folder entry id (4 flags + 16 provider uid + 8 folder id).
pub fn folder_entry_id(mailbox_id: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(28);
    out.extend_from_slice(&0x01000000u32.to_le_bytes());
    out.extend_from_slice(&MDB_PROVIDER_UID);
    out.extend_from_slice(&folder_id_from_backend(mailbox_id).to_le_bytes());
    out
}

// ----------------------------------------------------------------------------
// Folder-row conversion: JmapMailbox -> PropertyValue cells
// ----------------------------------------------------------------------------

/// Convert a JmapMailbox (RFC 8621 s5.1) into the cells for a hierarchy-table
/// row, in the requested column order.
pub fn mailbox_to_cells(mbx: &JmapMailbox, column_set: &[PropertyTag]) -> Vec<PropertyValue> {
    let backend_id = mbx.id.as_deref().unwrap_or("");
    let mut out = Vec::with_capacity(column_set.len());
    for tag in column_set {
        let want = tag.property_type;
        let v = match tag.property_id {
            PR_FOLDER_ID => {
                if !ttype_matches(want, PropertyType::PTYP_INTEGER64) {
                    PropertyValue::Null
                } else {
                    PropertyValue::Integer64(folder_id_from_backend(backend_id) as i64)
                }
            }
            PR_PARENT_FOLDER_ID => {
                if !ttype_matches(want, PropertyType::PTYP_INTEGER64) {
                    PropertyValue::Null
                } else {
                    // Top-level JMAP mailboxes have no parentId. Returning
                    // the folder's own id would self-cycle, which Outlook
                    // cannot handle when building the hierarchy tree. Map a
                    // missing parent to the synthetic root folder id that
                    // RopLogon installs as handle 0.
                    let pid = mbx.parent_id.as_deref().unwrap_or("ROOT");
                    PropertyValue::Integer64(folder_id_from_backend(pid) as i64)
                }
            }
            PR_DISPLAY_NAME => {
                let name = match mbx.name.as_deref() {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ => folder_display_name(mbx.role.as_deref(), backend_id),
                };
                if ttype_matches(want, PropertyType::PTYP_STRING) {
                    PropertyValue::String(name)
                } else if ttype_matches(want, PropertyType::PTYP_STRING8) {
                    PropertyValue::String8(name)
                } else {
                    PropertyValue::Null
                }
            }
            PR_CONTAINER_CLASS => {
                let kind = folder_kind_for_role(mbx.role.as_deref());
                let class = container_class_for(kind).to_string();
                if ttype_matches(want, PropertyType::PTYP_STRING) {
                    PropertyValue::String(class)
                } else {
                    PropertyValue::Null
                }
            }
            PR_CONTENT_COUNT => {
                if ttype_matches(want, PropertyType::PTYP_INTEGER32) {
                    PropertyValue::Integer32(saturate_i32(mbx.total_emails.unwrap_or(0)))
                } else {
                    PropertyValue::Null
                }
            }
            PR_CONTENT_UNREAD => {
                if ttype_matches(want, PropertyType::PTYP_INTEGER32) {
                    PropertyValue::Integer32(saturate_i32(mbx.unread_emails.unwrap_or(0)))
                } else {
                    PropertyValue::Null
                }
            }
            PR_SUBFOLDERS => {
                // RFC 8621 §5.1 doesn't expose child counts; the MAPI
                // hierarchy table is the authoritative source for "has
                // children". Returning Null (Flag=0x0a "not supported") is
                // safer than conflating it with message counts.
                PropertyValue::Null
            }
            PR_CHILD_COUNT => {
                if ttype_matches(want, PropertyType::PTYP_INTEGER32) {
                    PropertyValue::Integer32(0)
                } else {
                    PropertyValue::Null
                }
            }
            PR_ENTRYID => {
                if ttype_matches(want, PropertyType::PTYP_BINARY) {
                    PropertyValue::Binary(folder_entry_id(backend_id))
                } else {
                    PropertyValue::Null
                }
            }
            _ => PropertyValue::Null,
        };
        out.push(v);
    }
    out
}

// ----------------------------------------------------------------------------
// Row packaging: cells + the row id -> PropertyRowEntry ready to encode
// ----------------------------------------------------------------------------

/// Bundle a single message/folder cells set into a single
/// `PropertyRowEntry`(tag, value) per cell, suitable for direct
/// `RopGetPropertiesSpecific` serialization.
pub fn cells_to_row(
    row_id: u64,
    column_set: &[PropertyTag],
    cells: Vec<PropertyValue>,
) -> Vec<PropertyRowEntry> {
    let _ = row_id;
    column_set
        .iter()
        .zip(cells)
        .map(|(tag, value)| PropertyRowEntry { tag: *tag, value })
        .collect()
}

// ----------------------------------------------------------------------------
// Type-compat helpers
// ----------------------------------------------------------------------------

/// Build a property-cell vector of typed NULLs, one per requested tag, sized
/// for each column's declared type so the row decoder skips the right byte
/// length per MS-OXCDATA s2.11.2. Returned cells are `PropertyValue::Null`
/// / `Boolean(false)` / `String("")` / etc. as appropriate for the type.
/// Used by the GetProperties* arms as a fallback when no backend object was
/// resolved for the input handle.
/// The canonical "all properties" tag set returned by `RopGetPropertiesAll`
/// (MS-OXCROPS §2.2.8.3). A well-known, stable list of the PidTag identifiers
/// the gateway can materialise for a message object, each paired with its
/// canonical Ptyp type so `cell_for_email` / the calendar/contact converters
/// can fill the value (or a typed NULL for properties the backend does not
/// model). The ordering echoes the `cell_for_email` mapping so the full
/// envelope matches what `RopGetPropertiesSpecific` would return for the same
/// tags.
pub fn all_message_tags() -> Vec<PropertyTag> {
    use crate::mapi::data::PropertyType as T;
    let t = |ty: T, id: u16| PropertyTag::new(ty, id);
    vec![
        t(T::PTYP_STRING, PR_SUBJECT),
        t(T::PTYP_STRING, PR_MESSAGE_CLASS),
        t(T::PTYP_STRING, PR_NORMALIZED_SUBJECT),
        t(T::PTYP_STRING8, PR_BODY),
        t(T::PTYP_STRING, PR_BODY_HTML),
        t(T::PTYP_STRING, PR_SENDER_NAME),
        t(T::PTYP_STRING, PR_SENDER_EMAIL),
        t(T::PTYP_BINARY, PR_SENDER_ENTRYID),
        t(T::PTYP_STRING, PR_SENT_REPRESENTING_NAME),
        t(T::PTYP_STRING, PR_SENT_REPRESENTING_EMAIL),
        t(T::PTYP_TIME, PR_MESSAGE_DELIVERY_TIME),
        t(T::PTYP_TIME, PR_CLIENT_SUBMIT_TIME),
        t(T::PTYP_INTEGER32, PR_MESSAGE_SIZE),
        t(T::PTYP_BOOLEAN, PR_HAS_ATTACHMENTS),
        t(T::PTYP_INTEGER32, PR_MESSAGE_FLAGS),
        t(T::PTYP_INTEGER32, PR_IMPORTANCE),
        t(T::PTYP_INTEGER32, PR_FLAG_STATUS),
        t(T::PTYP_INTEGER32, PR_SENSITIVITY),
        t(T::PTYP_STRING, PR_INTERNET_MESSAGE_ID),
        t(T::PTYP_STRING, PR_IN_REPLY_TO_ID),
        t(T::PTYP_STRING, PR_INTERNET_REFERENCES),
        t(T::PTYP_BINARY, PR_CONVERSATION_ID),
        t(T::PTYP_BINARY, PR_ENTRYID),
        t(T::PTYP_BINARY, PR_RECORD_KEY),
        t(T::PTYP_BINARY, PR_SEARCH_KEY),
        t(T::PTYP_BINARY, PR_PARENT_ENTRYID),
        t(T::PTYP_INTEGER64, PR_MID),
        t(T::PTYP_BINARY, PR_CHANGE_KEY),
        t(T::PTYP_BINARY, PR_PREDECESSOR_CHANGE_LIST),
        t(T::PTYP_TIME, PR_LAST_MODIFICATION_TIME),
        t(T::PTYP_STRING8, PR_LAST_MODIFIER_NAME),
        t(T::PTYP_BOOLEAN, PR_READ),
        t(T::PTYP_BOOLEAN, PR_HAS_NAMED_PROPERTIES),
        t(T::PTYP_INTEGER32, PR_NATIVE_BODY),
        t(T::PTYP_INTEGER64, PR_FOLDER_ID),
        t(T::PTYP_INTEGER64, PR_PARENT_FOLDER_ID),
    ]
}

/// Canonical attachment property set for `RopGetPropertiesAll` on an
/// attachment handle.
///
/// The message tag list answers every attachment column with a typed NULL, so
/// the client never learns the attachment number, the attach method, or (for a
/// contact photo) `PR_ATTACHMENT_CONTACTPHOTO` — the flag Classic Outlook uses
/// to render a contact picture. `PR_ATTACH_DATA_BIN` is included even though
/// the payload is streamed: [MS-OXCPRPT] §2.2.3.2 requires a value that
/// cannot be returned to travel as `PtypErrorCode`/NotEnoughMemory, which is
/// what tells the client to open a stream. Omitting the tag would leave the
/// client believing the attachment carries no data at all.
pub fn all_attachment_tags() -> Vec<PropertyTag> {
    use crate::mapi::data::PropertyType as T;
    let t = |ty: T, id: u16| PropertyTag::new(ty, id);
    vec![
        t(T::PTYP_INTEGER32, PR_ATTACH_NUM),
        t(T::PTYP_INTEGER32, PR_ATTACH_METHOD),
        t(T::PTYP_BOOLEAN, PR_ATTACHMENT_CONTACTPHOTO),
        t(T::PTYP_STRING, PR_ATTACH_LONG_FILENAME),
        t(T::PTYP_STRING, PR_ATTACH_FILENAME),
        t(T::PTYP_STRING, PR_ATTACH_MIME_TAG),
        t(T::PTYP_STRING, PR_ATTACH_EXTENSION),
        t(T::PTYP_INTEGER32, PR_ATTACH_SIZE),
        t(T::PTYP_INTEGER32, PR_ATTACH_FLAGS),
        t(T::PTYP_STRING, PR_ATTACH_CONTENT_ID),
        t(T::PTYP_STRING, TAG_ATTACH_DISPOSITION),
        t(T::PTYP_BINARY, PR_ATTACH_ENCODING),
        t(T::PTYP_BINARY, PR_ATTACH_DATA_BIN),
    ]
}

/// Canonical FOLDER property set for `RopGetPropertiesAll` on a folder handle.
///
/// Exactly the tags `mailbox_to_cells` can materialise. A folder handle that
/// answered the MESSAGE list instead returned every folder property as a typed
/// NULL — a client saw an empty hierarchy row with no `PR_DISPLAY_NAME`, so a
/// folder tree built from `GetPropertiesAll` was blank.
pub fn all_folder_tags() -> Vec<PropertyTag> {
    use crate::mapi::data::PropertyType as T;
    let t = |ty: T, id: u16| PropertyTag::new(ty, id);
    vec![
        t(T::PTYP_INTEGER64, PR_FOLDER_ID),
        t(T::PTYP_INTEGER64, PR_PARENT_FOLDER_ID),
        t(T::PTYP_STRING, PR_DISPLAY_NAME),
        t(T::PTYP_STRING, PR_CONTAINER_CLASS),
        t(T::PTYP_INTEGER32, PR_CONTENT_COUNT),
        t(T::PTYP_INTEGER32, PR_CONTENT_UNREAD),
        t(T::PTYP_INTEGER32, PR_CHILD_COUNT),
        t(T::PTYP_BINARY, PR_ENTRYID),
    ]
}

pub fn typed_null_cells(column_set: &[PropertyTag]) -> Vec<PropertyValue> {
    column_set.iter().map(typed_null_for_tag).collect()
}

/// Emit a typed NULL value for one property tag. The variant chosen matches
/// the column's declared `PropertyType` so the wire encoding (`PropertyValue::
/// encode`) writes the canonical zero/empty bytes the client expects.
pub fn typed_null_for_tag(tag: &PropertyTag) -> PropertyValue {
    use crate::mapi::data::PropertyType as T;
    match tag.property_type {
        T::PTYP_INTEGER16 => PropertyValue::Integer16(0),
        T::PTYP_INTEGER32 | T::PTYP_FLOATING32 | T::PTYP_FLOATING_TIME | T::PTYP_ERROR_CODE => {
            PropertyValue::Integer32(0)
        }
        T::PTYP_INTEGER64 | T::PTYP_FLOATING64 | T::PTYP_CURRENCY | T::PTYP_TIME => {
            PropertyValue::Integer64(0)
        }
        T::PTYP_BOOLEAN => PropertyValue::Boolean(false),
        T::PTYP_STRING => PropertyValue::String(String::new()),
        T::PTYP_STRING8 => PropertyValue::String8(String::new()),
        T::PTYP_BINARY => PropertyValue::Binary(Vec::new()),
        T::PTYP_GUID => PropertyValue::Guid([0u8; 16]),
        _ => PropertyValue::Null,
    }
}

/// Whether `want` is a compatible MAPI property type for `actual`. Used to
/// shape NULLs when the client asks for the wrong scalar type (the spec lets
/// the server return a typed value, but Outlook tolerates NULL better than a
/// type-mismatch).
fn ttype_matches(want: PropertyType, actual: PropertyType) -> bool {
    if want == actual {
        return true;
    }
    // An Ask for PTYP_UNSPECIFIED (0x0000) means "give us whatever type the
    // server has"; accept anything.
    if want == PropertyType::PTYP_UNSPECIFIED {
        return true;
    }
    // PTYP_STRING and PTYP_STRING8 are interchangeable per s2.11.1.2.
    let stringy =
        |t: PropertyType| matches!(t, PropertyType::PTYP_STRING | PropertyType::PTYP_STRING8);
    stringy(want) && stringy(actual)
}

/// Public re-export of the private type-compat helper for the
/// calendar/contact converters in `mapi/converters.rs`, which need the same
/// "requested wire type matches the scalar we'd emit" gate so an
/// incompatible-type request degrades to a typed `Null` exactly as the
/// email/mailbox converters do.
pub fn ttype_matches_pub(want: PropertyType, actual: PropertyType) -> bool {
    ttype_matches(want, actual)
}

/// Synthesise a long-term message/folder entry id for a backend object that
/// is NOT a `JmapEmail` (a CalDAV calendar event identified by its iCalendar
/// UID, or a CardDAV contact identified by its vCard UID). Used by the
/// calendar/contact converters so a `RopGetPropertiesSpecific` / `QueryRows`
/// row carries a re-openable entry id the same shape as the mail one
/// (MS-OXCDATA §2.6.3.5): flags(4) + provider uid(16) + folder id(8 LE) +
/// message id(8 LE) + instance id(8 LE). The folder id comes from the parent
/// folder backend id (the calendar/contact synthetic backend id); the message
/// id is the FNV-1a of the item UID.
///
/// A contact row must NOT use this: its row id is the hash of the href the
/// table published, so it uses [`message_entry_id_for_mid`] instead.
pub fn message_entry_id_for(item_id: &str, mailbox_id: &str) -> Vec<u8> {
    message_entry_id_for_mid(message_id_from_jmap(item_id), mailbox_id)
}

/// [`message_entry_id_for`] for a caller that already holds the row id.
///
/// A contact row's wire identity is its ROW id (the hash of the backend href
/// the table published), not a hash of the vCard UID: the entry id and
/// `PR_MID` a client reads back must resolve to that same row, or opening the
/// contact by the id it was handed finds nothing and its photo reads as
/// absent.
pub fn message_entry_id_for_mid(mid: u64, mailbox_id: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(&0x01000000u32.to_le_bytes()); // flags: MAPI message
    out.extend_from_slice(&MDB_PROVIDER_UID);
    out.extend_from_slice(&folder_id_from_backend(mailbox_id).to_le_bytes());
    out.extend_from_slice(&mid.to_le_bytes());
    out.extend_from_slice(&mid.to_le_bytes()); // instance == message id
    out
}

// ----------------------------------------------------------------------------
// Tests
// ----------------------------------------------------------------------------

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod tests;
