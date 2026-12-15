// src/mapi/rops.rs
//
// MS-OXCROPS — the Remote Operation (ROP) set layered on the MAPI/HTTP
// `Execute` buffer.
//
// Phase 0 provides:
//   * The complete `RopId` table (the full §2.2.2 set, byte-exact) as a
//     `#[repr(transparent)]` newtype around `u8`. Using a newtype (rather
//     than a Rust enum) avoids stable-Rust's E0732 prohibition on mixed
//     enums that carry both explicit discriminants and a non-unit `Unknown`
//     variant, and lets us pass unknown RopIds through verbatim so the
//     transport still emits a typed error envelope.
//   * A bounds-checked byte cursor (`Buf`) used by every ROP codec.
//   * Request/response codecs for the Phase-0 ROP set: RopLogon (0xFE),
//     RopGetContentsTable (0x05), RopGetHierarchyTable (0x04), RopSetColumns
//     (0x12), RopQueryRows (0x15), RopGetStatus (0x16), RopSetMessageReadFlag
//     (0x11), RopGetPropertiesSpecific (0x07), RopGetPropertiesAll (0x08).
//   * The common ROP response envelope (RopId + ReturnValue + handle index).
//   * `proptest` round-trips for every codec.
//
// All decoding is fail-closed: lengths are validated against the remaining
// buffer before being consumed; integer conversions on attacker-supplied
// values use `u32::try_from`/`usize::try_from` (no `as` casts on untrusted
// data).

use crate::mapi::data::{PropertyProblem, PropertyTag, TaggedPropertyValue};

// ---------- OpenMessage ----------
/// `RopOpenMessage` request, MS-OXCROPS §2.2.4.1.1. The leading `RopId` byte
/// is consumed by the dispatcher; the remaining frame is the trailing
/// `LogonId · InputHandleIndex · OutputHandleIndex` of the `RopHeader4`
/// followed by the 8-byte `FolderId` (PtypInteger64), the 8-byte `MessageId`
/// (PtypInteger64) and the `OpenModeFlags` byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenMessageRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub folder_id: u64,
    pub message_id: u64,
    pub open_mode_flags: u8,
}
impl RopOpenMessageRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let output_handle_index = buf.take_u8()?;
        let folder_id = buf.take_u64_le()?;
        let message_id = buf.take_u64_le()?;
        let open_mode_flags = buf.take_u8()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            output_handle_index,
            folder_id,
            message_id,
            open_mode_flags,
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.logon_id);
        out.push(self.input_handle_index);
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.folder_id.to_le_bytes());
        out.extend_from_slice(&self.message_id.to_le_bytes());
        out.push(self.open_mode_flags);
    }
}

/// `RopOptionsData` request ([MS-OXCROPS] §2.2.7.9.1): after the RopId,
/// `LogonId · InputHandleIndex · AddressType (NUL-terminated ASCII) ·
/// WantWin32(1)`.
pub struct RopOptionsDataRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
}
impl RopOptionsDataRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        // The address type is opaque to the gateway (no address-book provider
        // has options data); scan to the NUL terminator without retaining it,
        // bounded so a hostile frame cannot spin.
        let mut seen = 0usize;
        loop {
            let byte = cur.take_u8()?;
            seen += 1;
            if byte == 0 {
                break;
            }
            if seen > MAX_OPTIONS_ADDRESS_TYPE {
                return Err(DecodeError::ExcessLength);
            }
        }
        let _want_win32 = cur.take_u8()?;
        Ok(Self {
            logon_id,
            input_handle_index,
        })
    }
}

/// Upper bound on the NUL-terminated `AddressType` of `RopOptionsData`
/// ([MS-OXCROPS] §2.2.7.9.1). Real values are "EX"/"SMTP"/"FAX".
pub const MAX_OPTIONS_ADDRESS_TYPE: usize = 256;

/// Cap on one `Servers` entry in `RopCreateFolder`'s ghosted tail
/// ([MS-OXCROPS] §2.2.4.2.2). A server name is a DNS name; 255 octets is the
/// protocol ceiling and bounds what one response can append.
const MAX_SERVER_NAME_BYTES: usize = 255;

/// `RopOptionsData` success response ([MS-OXCROPS] §2.2.7.9.2):
///   `RopId(0x6F) · InputHandleIndex · ReturnValue(4 LE) · Reserved(1)=0x01 ·
///    OptionsInfoSize(2 LE)=0 · HelpFileSize(2 LE)=0`.
/// `OptionsInfo` and `HelpFile`/`HelpFileName` are omitted at size 0; the
/// reserved byte and both size fields are MANDATORY even when empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOptionsDataSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopOptionsDataSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_OPTIONS_DATA.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        if self.return_value != RopErrorCode::Success {
            return;
        }
        out.push(0x01); // Reserved: MUST be 0x01
        out.extend_from_slice(&0u16.to_le_bytes()); // OptionsInfoSize
        out.extend_from_slice(&0u16.to_le_bytes()); // HelpFileSize
    }
}

/// `RopTellVersion` request ([MS-OXCROPS] §2.2.12.9.1):
///   `LogonId · InputHandleIndex · Version(6)`.
pub struct RopTellVersionRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub version: [u16; 3],
}
impl RopTellVersionRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let mut version = [0u16; 3];
        for slot in &mut version {
            *slot = cur.take_u16_le()?;
        }
        Ok(Self {
            logon_id,
            input_handle_index,
            version,
        })
    }
}

/// `RopProgress` request ([MS-OXCROPS] §2.2.8.13.1):
///   `LogonId · InputHandleIndex · WantCancel`.
///
/// This is a CLIENT-to-server request (the server also sends it as a
/// notification), so it must be decoded to keep the Execute chain aligned.
/// The gateway runs every operation synchronously (there is never an
/// asynchronous task to report progress on or cancel), so the request is
/// consumed and answered with a typed `NoSupport`.
pub struct RopProgressRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub want_cancel: bool,
}
impl RopProgressRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let want_cancel = cur.take_u8()? != 0;
        Ok(Self {
            logon_id,
            input_handle_index,
            want_cancel,
        })
    }
}

/// `RopGetLocalReplicaIds` success response ([MS-OXCROPS] §2.2.13.13.2,
/// [MS-OXCFXICS] §2.2.3.2.4.7.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · ReplGuid(16) ·
///    GlobalCount(6 LE)`.
/// `ReplGuid`/`GlobalCount` are present only on success; the failure buffer
/// is the bare 6-byte envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetLocalReplicaIdsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub repl_guid: [u8; 16],
    /// First GID of the allocated range (the low 48 bits of the allocator).
    pub global_count: [u8; 6],
}
impl RopGetLocalReplicaIdsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_LOCAL_REPLICA_IDS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // [MS-OXCFXICS] §2.2.3.2.4.7.2: ReplGuid and GlobalCount MUST be
        // present if and only if ReturnValue == Success; the failure buffer
        // (§2.2.13.13.3) is the bare envelope.
        if self.return_value != RopErrorCode::Success {
            return;
        }
        out.extend_from_slice(&self.repl_guid);
        out.extend_from_slice(&self.global_count);
    }
}

/// `RopSetMessageReadFlag` success response ([MS-OXCROPS] §2.2.6.11.2):
///   `RopId · ResponseHandleIndex · ReturnValue(4 LE) · ReadStatusChanged(1)`.
/// `ReadStatusChanged` is 0 for a private-mailbox store — the change is
/// persisted synchronously, so no follow-up `RopNotify` carries it. The
/// optional `LogonId` + `ClientData(24)` tail exists only when it is nonzero.
/// The failure buffer (§2.2.6.11.3) is the bare 6-byte envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSetMessageReadFlagSuccess {
    pub response_handle_index: u8,
    pub return_value: RopErrorCode,
    /// Whether a PUBLIC-folder message's read status changed. The gateway
    /// issues only private logons, so this is always 0 and the
    /// `LogonId`+`ClientData` tail below is never emitted.
    pub read_status_changed: u8,
    /// Present iff `read_status_changed != 0`; echoes the request's LogonId.
    pub logon_id: u8,
    /// Present iff `read_status_changed != 0`; echoes the request's
    /// `ClientData` (exactly 24 bytes, §2.2.6.11.2).
    pub client_data: [u8; 24],
}
impl RopSetMessageReadFlagSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SET_MESSAGE_READ_FLAG.to_u8());
        out.push(self.response_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        if self.return_value != RopErrorCode::Success {
            return;
        }
        out.push(self.read_status_changed);
        if self.read_status_changed != 0 {
            out.push(self.logon_id);
            out.extend_from_slice(&self.client_data);
        }
    }
}

/// `RopOpenMessage` success response ([MS-OXCROPS] §2.2.6.1.2):
///   `RopId · OutputHandleIndex · ReturnValue(4 LE) · HasNamedProperties(1) ·
///    SubjectPrefix(TypedString) · NormalizedSubject(TypedString) ·
///    RecipientCount(2 LE) · ColumnCount(2 LE) · RecipientColumns[] ·
///    RowCount(1) · RecipientRows[]`.
///
/// The gateway has no Exchange-style subject prefix, and it does not embed
/// recipient rows in the open response: both TypedStrings are `0x00` ("no
/// string is present", [MS-OXCDATA] §2.11.7) and all three counts are zero.
/// The client reads the recipient set from `RopGetRecipientTable` /
/// `RopReadRecipients`, which the gateway serves. The tail is MANDATORY —
/// omitting it makes the client read the next ROP from the wrong offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenMessageSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    /// Indicates whether the message object contains named properties.
    /// Stalwart exposes no Outlook-style named properties, so this is `0`.
    pub has_named_properties: u8,
}
impl RopOpenMessageSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_OPEN_MESSAGE.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.6.1.3: the failure buffer ends at ReturnValue. The
        // MessageObjectInformation block exists only on success; appending it
        // to an error makes the client read the next chained ROP as message
        // metadata.
        if self.return_value != RopErrorCode::Success {
            return;
        }
        encode_message_object_information(out, self.has_named_properties);
    }
}

/// The `MessageObjectInformation` block shared by `RopOpenMessage`
/// (§2.2.6.1.2) and `RopReloadCachedInformation` (§2.2.6.7.2):
///   `HasNamedProperties(1) · SubjectPrefix(TypedString) ·
///    NormalizedSubject(TypedString) · RecipientCount(2 LE) ·
///    ColumnCount(2 LE) · RecipientColumns[] · RowCount(1) · RecipientRows[]`.
///
/// The gateway has no Exchange-style subject prefix and embeds no recipient
/// rows: both TypedStrings are `0x00` ("no string is present",
/// [MS-OXCDATA] §2.11.7) and all three counts are zero. The client enumerates
/// recipients with `RopReadRecipients` (RowId is a row index, §2.2.6.6.1).
/// The block is MANDATORY — stopping early makes the client read the next ROP
/// of the response buffer from the wrong offset.
pub(crate) fn encode_message_object_information(out: &mut Vec<u8>, has_named_properties: u8) {
    out.push(has_named_properties);
    out.push(0x00); // SubjectPrefix: TypedString, no string
    out.push(0x00); // NormalizedSubject: TypedString, no string
    out.extend_from_slice(&0u16.to_le_bytes()); // RecipientCount
    out.extend_from_slice(&0u16.to_le_bytes()); // ColumnCount
    out.push(0); // RowCount
}

// ---------- ReadRecipients (0x0F) -------------------------------------------

/// `RopReadRecipients` request, MS-OXCROPS §2.2.9.9.1 (referenced via
/// MS-OXCMSG §2.2.4.1.2). After the dispatcher-consumed `RopId` the body is
/// the trailing `LogonId · InputHandleIndex` of the `RopHeader` (the message
/// handle) followed by `RowId(4 LE)` and `RecipientRowCount(2 LE)`. The
/// gateway only returns the success envelope: recipient rows are materialised
/// through the attachment/recipient table path, so this body is parsed and
/// discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopReadRecipientsRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub row_id: u32,
    pub recipient_row_count: u16,
}
impl RopReadRecipientsRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let row_id = buf.take_u32_le()?;
        let recipient_row_count = buf.take_u16_le()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            row_id,
            recipient_row_count,
        })
    }
}

/// `RopReadRecipients` success response ([MS-OXCROPS] §2.2.6.6.2):
///   `RopId(0x0F) · InputHandleIndex · ReturnValue(4 LE) · RowCount(1)
///    · [RecipientRows]`.
#[derive(Debug, Clone)]
pub struct RopReadRecipientsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    /// Number of `ReadRecipientRow` structures serialised into `rows`
    /// ([MS-OXCROPS] §2.2.6.6.2). This is a structure count, not `rows.len()`
    /// (which measures serialised bytes), and the wire field is ONE byte.
    pub row_count: u8,
    pub rows: Vec<u8>,
}
impl RopReadRecipientsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_READ_RECIPIENTS.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        // §2.2.6.6.3: the failure buffer ends at ReturnValue (no RowCount).
        if self.return_value != RopErrorCode::Success {
            return;
        }
        out.push(self.row_count);
        out.extend_from_slice(&self.rows);
    }
}

// ---------- ReloadCachedInformation (0x10) ----------------------------------

/// `RopReloadCachedInformation` request, MS-OXCROPS §2.2.6.19.1. After the
/// dispatcher-consumed `RopId`, the body is the trailing
/// `LogonId · InputHandleIndex` of the `RopHeader` followed by two "extra
/// flags" bytes. The gateway has no in-memory cache to reload beyond the
/// session handle table (which is authoritative), so this is parsed and
/// acknowledged with an empty success envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopReloadCachedInformationRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
}
impl RopReloadCachedInformationRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        // Reload flags: two bytes (ShowUnicodeText / various), discarded.
        let _extra1 = buf.take_u8()?;
        let _extra2 = buf.take_u8()?;
        Ok(Self {
            logon_id,
            input_handle_index,
        })
    }
}

/// `RopReloadCachedInformation` success response ([MS-OXCROPS] §2.2.6.7.2):
///   `RopId(0x10) · InputHandleIndex · ReturnValue(4 LE)` followed by the
/// same `MessageObjectInformation` block as `RopOpenMessage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopReloadCachedInformationSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub has_named_properties: u8,
}
impl RopReloadCachedInformationSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_RELOAD_CACHED_INFORMATION.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.6.7.3: the failure buffer ends at ReturnValue (same tail rule as
        // RopOpenMessage).
        if self.return_value != RopErrorCode::Success {
            return;
        }
        encode_message_object_information(out, self.has_named_properties);
    }
}

// ---------- CreateFolder (0x1C) / DeleteFolder (0x1D) ------------------------

/// `RopCreateFolder` request, MS-OXCROPS §2.2.4.3.1. After the dispatcher
/// consumed the `RopId`, the frame is the trailing
/// `LogonId · InputHandleIndex · OutputHandleIndex` of the `RopHeader4`
/// followed by:
///   `FolderType(1) · UseUnicodeStrings(1) · OpenExisting(1) · Reserved(1) ·
///    DisplayName · Comment`.
/// `DisplayName`/`Comment` are NUL-terminated: UTF-16LE (2-byte NUL) when
/// `UseUnicodeStrings != 0`, multibyte (1-byte NUL) otherwise.
#[derive(Debug, Clone)]
pub struct RopCreateFolderRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub folder_type: u8,
    /// [MS-OXCROPS] §2.2.4.3.1 `OpenExisting`: nonzero asks to open a folder
    /// whose name already exists instead of failing.
    pub open_existing: u8,
    pub display_name: String,
    pub comment: String,
}
impl RopCreateFolderRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let output_handle_index = buf.take_u8()?;
        let folder_type = buf.take_u8()?;
        let use_unicode = buf.take_u8()?;
        // `OpenExisting` and `Reserved` are DISTINCT one-byte fields
        // ([MS-OXCROPS] §2.2.4.3.1). Reading only one of them consumed
        // `OpenExisting` as the reserved byte and then treated the real
        // `Reserved` (always 0x00) as the display-name terminator, so the name
        // parsed empty and the real name landed in the comment.
        let open_existing = buf.take_u8()?;
        let _reserved = buf.take_u8()?;
        // Read exactly the two NUL-terminated strings and stop there so the
        // shared cursor stays aligned for any ROP chained after this one
        // (previously `take_remaining()` swallowed the whole Execute buffer).
        let display_name = if use_unicode != 0 {
            take_terminated_utf16(buf)?
        } else {
            take_terminated_mbcs(buf)?
        };
        let comment = if use_unicode != 0 {
            take_terminated_utf16(buf)?
        } else {
            take_terminated_mbcs(buf)?
        };
        Ok(Self {
            logon_id,
            input_handle_index,
            output_handle_index,
            folder_type,
            open_existing,
            display_name,
            comment,
        })
    }
}

/// Read a NUL-terminated UTF-16LE string (PtypString form) from `buf`,
/// returning the decoded `String` without the terminating `0x0000`.
fn take_terminated_utf16(cur: &mut Buf<'_>) -> Result<String, DecodeError> {
    let mut units = Vec::new();
    loop {
        let u = cur.take_u16_le()?;
        if u == 0 {
            break;
        }
        units.push(u);
    }
    Ok(String::from_utf16_lossy(&units))
}

/// Read a NUL-terminated multibyte string (PtypString8 form) from `buf`,
/// returning the decoded `String` without the terminating `0x00`.
fn take_terminated_mbcs(cur: &mut Buf<'_>) -> Result<String, DecodeError> {
    let mut bytes = Vec::new();
    loop {
        let b = cur.take_u8()?;
        if b == 0 {
            break;
        }
        bytes.push(b);
    }
    String::from_utf8(bytes).map_err(|_| DecodeError::InvalidUtf8)
}

/// `RopCreateFolder` success response (MS-OXCROPS §2.2.4.3.2):
///   `RopId(0x1C) · OutputHandleIndex · ReturnValue(4 LE) · FolderId(8 LE)
///    · IsExisting(1) · HasRules(1) · IsGhosted(1) · ServerCount(2 LE)
///    · ServerCountUnread(2 LE)[·]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopCreateFolderSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub folder_id: u64,
    pub is_existing: u8,
    pub has_rules: u8,
    pub is_ghosted: u8,
    pub server_count: u16,
    pub server_count_unread: u16,
    /// `Servers` ([MS-OXCROPS] §2.2.4.2.2): NUL-terminated ASCII names of the
    /// servers holding a replica. Present (and non-empty) only for a ghosted
    /// existing folder; the encoder caps the list at `server_count`.
    pub servers: Vec<String>,
}
impl RopCreateFolderSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_CREATE_FOLDER.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.4.2.3: the failure buffer ends at ReturnValue. FolderId and the
        // optional tail belong to the success buffer only.
        if self.return_value != RopErrorCode::Success {
            return;
        }
        out.extend_from_slice(&self.folder_id.to_le_bytes());
        // §2.2.4.2.2: HasRules/IsGhosted are present ONLY when IsExistingFolder
        // is nonzero; ServerCount/CheapServerCount/Servers only when BOTH
        // IsExistingFolder and IsGhosted are nonzero. Emitting them for a
        // freshly created folder appended 7 bytes the client would parse as
        // the next ROP in the response chain.
        out.push(self.is_existing);
        if self.is_existing == 0 {
            return;
        }
        out.push(self.has_rules);
        out.push(self.is_ghosted);
        if self.is_ghosted == 0 {
            return;
        }
        out.extend_from_slice(&self.server_count.to_le_bytes());
        out.extend_from_slice(&self.server_count_unread.to_le_bytes());
        // §2.2.4.2.2 `Servers`: `ServerCount` NUL-terminated ASCII strings.
        // A response that stops after the counts leaves the client reading the
        // next ROP's bytes as the first server name.
        for name in self.servers.iter().take(usize::from(self.server_count)) {
            out.extend(
                name.bytes()
                    .filter(u8::is_ascii)
                    .take(MAX_SERVER_NAME_BYTES),
            );
            out.push(0);
        }
    }
}

/// `RopDeleteFolder` request, MS-OXCROPS §2.2.4.3.1. After the dispatcher
/// consumed the `RopId`, the body is `LogonId · InputHandleIndex ·
/// DeleteFolderFlags(1) · FolderId(8 LE)` — the flag byte PRECEDES the FID on
/// the wire (see the §4.2.1 example: `1D 00 01 05 01 00 00 00 0E 8E DF 36`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopDeleteFolderRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub folder_id: u64,
    pub delete_flags: u8,
}
impl RopDeleteFolderRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let delete_flags = buf.take_u8()?;
        let folder_id = buf.take_u64_le()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            folder_id,
            delete_flags,
        })
    }
}

/// A generic `LogonId · InputHandleIndex · ReturnValue` success envelope used
/// by several folder/message status ROPs whose response carries no payload
/// beyond the echoed input handle and return value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopHandleAckSuccess {
    pub rop_id: RopId,
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopHandleAckSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopDeleteFolder` response (MS-OXCROPS §2.2.4.3.2):
///   `RopId(0x1D) · InputHandleIndex · ReturnValue(4 LE) · PartialCompletion(1)`.
/// Unlike [`RopHandleAckSuccess`] this ROP carries `PartialCompletion`
/// ([MS-OXCFOLD] §2.2.1.3.2), set when the ROP succeeds for only a subset of
/// targets (e.g. the folder is non-empty and the request did not ask to delete
/// its messages/subfolders).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopDeleteFolderResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub partial_completion: u8,
}
impl RopDeleteFolderResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_DELETE_FOLDER.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        out.push(self.partial_completion);
    }
}

// ---------- SetReadFlags (0x66) ----------------------------------------------

/// `RopSetReadFlags` request, MS-OXCROPS §2.2.6.12.1. After the dispatcher
/// consumed the `RopId`, the body is:
///   `LogonId · InputHandleIndex · WantRead(1) · MessageIdCount(2 LE)
///    · MessageIds[count] (each 8 LE)`.
#[derive(Debug, Clone)]
pub struct RopSetReadFlagsRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub want_read: u8,
    pub message_ids: Vec<u64>,
}
impl RopSetReadFlagsRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let want_read = buf.take_u8()?;
        let count = buf.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut message_ids = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            message_ids.push(buf.take_u64_le()?);
        }
        Ok(Self {
            logon_id,
            input_handle_index,
            want_read,
            message_ids,
        })
    }
}

/// `RopSetReadFlags` success response (MS-OXCROPS §2.2.6.12.2):
///   `RopId(0x66) · InputHandleIndex · ReturnValue(4 LE) · PartialCompletion(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSetReadFlagsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub partial_completion: u8,
}
impl RopSetReadFlagsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SET_READ_FLAGS.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        out.push(self.partial_completion);
    }
}

// ---------- CopyProperties (0x67) --------------------------------------------

/// `RopCopyProperties` request, MS-OXCROPS §2.2.8.11.1. After the dispatcher
/// consumed the `RopId`, the body is:
///   `LogonId · SourceHandleIndex · DestHandleIndex · WantAsynchronously(1)
///    · CopyFlags(1) · PropertyTagCount(2 LE) · PropertyTags[count]`.
#[derive(Debug, Clone)]
pub struct RopCopyPropertiesRequest {
    pub logon_id: u8,
    pub source_handle_index: u8,
    pub dest_handle_index: u8,
    pub want_asynchronously: u8,
    pub flags: u8,
    pub property_tags: Vec<PropertyTag>,
}
impl RopCopyPropertiesRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let source_handle_index = buf.take_u8()?;
        let dest_handle_index = buf.take_u8()?;
        let want_asynchronously = buf.take_u8()?;
        let flags = buf.take_u8()?;
        let count = buf.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut property_tags = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            property_tags.push(PropertyTag::decode(buf)?);
        }
        Ok(Self {
            logon_id,
            source_handle_index,
            dest_handle_index,
            want_asynchronously,
            flags,
            property_tags,
        })
    }
}

/// `RopCopyProperties` success response (MS-OXCROPS §2.2.8.11.2):
///   `RopId(0x67) · DestHandleIndex · ReturnValue(4 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCopyPropertiesSuccess {
    pub dest_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopCopyPropertiesSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_COPY_PROPERTIES.to_u8());
        out.push(self.dest_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
    }
}

// ---------- OpenEmbeddedMessage (0x46) ---------------------------------------

/// `RopOpenEmbeddedMessage` request, MS-OXCROPS §2.2.12.1.1. After the
/// dispatcher consumed the `RopId`, the body is:
///   `LogonId · InputHandleIndex · OutputHandleIndex · OpenEmbeddedFlags(1)
///    · EmbeddedCodePage(4 LE)`. The gateway's JMAP backend does not model
///   embedded messages as distinct store objects, so the open is rejected
///   with a typed `NoSupport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenEmbeddedMessageRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub open_embedded_flags: u8,
}
impl RopOpenEmbeddedMessageRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let output_handle_index = buf.take_u8()?;
        let open_embedded_flags = buf.take_u8()?;
        let _code_page = buf.take_u32_le()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            output_handle_index,
            open_embedded_flags,
        })
    }
}

// ---------- FindRow (0x4F) ---------------------------------------------------

/// `RopFindRow` request, MS-OXCROPS §2.2.5.13.1. After the dispatcher
/// consumed the `RopId`, the body is:
///   `LogonId · InputHandleIndex · FindRowFlags(1) · RestrictionSize(2 LE)
///    · Restriction[...] · BookmarkSize(2 LE) · Bookmark[BookmarkSize]`.
#[derive(Debug, Clone)]
pub struct RopFindRowRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub find_row_flags: u8,
    pub restriction: Vec<u8>,
    pub bookmark: u32,
}
impl RopFindRowRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let find_row_flags = buf.take_u8()?;
        let restriction_size = buf.take_u16_le()? as usize;
        if restriction_size > buf.remaining() {
            return Err(DecodeError::ExcessLength);
        }
        let restriction = buf.take_bytes(restriction_size)?;
        let bookmark = decode_custom_bookmark(buf)?;
        Ok(Self {
            logon_id,
            input_handle_index,
            find_row_flags,
            restriction: restriction.to_vec(),
            bookmark,
        })
    }
}

/// `RopFindRow` success response (MS-OXCROPS §2.2.5.13.2):
///   `RopId(0x4F) · InputHandleIndex · ReturnValue(4 LE) · Bookmark(4 LE)
///    · RowFound(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFindRowSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub bookmark: u32,
    pub row_found: u8,
}
impl RopFindRowSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_FIND_ROW.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.bookmark.to_le_bytes());
        out.push(self.row_found);
    }
}

// ---------- WithNamedProperties (0x55 / 0x56) --------------------------------

/// A named-property identifier pair as carried over the wire by
/// `RopGetNamesFromPropertyIds` / `RopGetPropertyIdsFromNames`.
/// The response codecs use `NamedPropertyNameSpec` and encode `PropertyName`
/// structures per [MS-OXCDATA] section 2.6.1; the former `NamedPropertyId`
/// struct (property_id + guid + kind + name) was incorrect for responses.
///
/// The name of a named property: either a numeric LID (`kind == 0`) or a
/// string name (`kind == 1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedPropertyName {
    Lid(u32),
    String(String),
}

/// Encode a `PropertyName` structure ([MS-OXCDATA] section 2.6.1) used by the
/// `RopGetNamesFromPropertyIds` and `RopQueryNamedProperties` success
/// responses. The on-wire layout is:
///   `Kind(1) · GUID(16) · [LID(4) if Kind=0 | NameSize(1)+Name if Kind=1]`.
/// `Kind == 0xFF` encodes "no named property" (GUID present, no LID/name).
fn encode_property_name_struct(
    kind: u8,
    guid: &[u8; 16],
    name: &NamedPropertyName,
    out: &mut Vec<u8>,
) {
    out.push(kind);
    out.extend_from_slice(guid);
    match (kind, name) {
        (0x00, NamedPropertyName::Lid(lid)) => out.extend_from_slice(&lid.to_le_bytes()),
        (0x01, NamedPropertyName::String(str)) => {
            let bytes = str.as_bytes();
            // NameSize is a single byte (max 255). Clamp to the byte length the
            // prefix can represent so the reader stays byte-aligned.
            let len = u8::try_from(bytes.len()).unwrap_or(u8::MAX);
            out.push(len);
            out.extend_from_slice(&bytes[..usize::from(len)]);
        }
        // Kind 0xFF (no name), or a kind/name mismatch: emit only Kind + GUID.
        _ => {}
    }
}

/// `RopGetNamesFromPropertyIds` request, MS-OXCROPS §2.2.19.1. After the
/// dispatcher consumed the `RopId`, the body is:
///   `LogonId · InputHandleIndex(0) · PropertyIdCount(2 LE) · PropertyIds[]`
///   plus a trailing `Flag` byte (`Reserved(0) · SkipErrors(1) · Guids(1)`).
#[derive(Debug, Clone)]
pub struct RopGetNamesFromPropertyIdsRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub property_ids: Vec<u16>,
    pub flags: u8,
}
impl RopGetNamesFromPropertyIdsRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let count = buf.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut property_ids = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            property_ids.push(buf.take_u16_le()?);
        }
        let flags = buf.take_u8()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            property_ids,
            flags,
        })
    }
}

/// `RopGetNamesFromPropertyIds` success response, MS-OXCROPS §2.2.8.2.2 /
/// MS-OXCPRPT §2.2.13.2:
///   `RopId(0x55) · InputHandleIndex · ReturnValue(4 LE) · PropertyNameCount(2
///    LE) · PropertyNames[PropertyNameCount]`.
///
/// `PropertyNameCount` MUST equal the request's `PropertyIdCount`, and the
/// entries are positional: each `PropertyName` structure corresponds to the
/// property id at the same index in the request. A property id with no known
/// name maps to a `PropertyName` with `Kind == 0xFF` (GUID present, no LID).
#[derive(Debug, Clone)]
pub struct RopGetNamesFromPropertyIdsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub names: Vec<NamedPropertyNameSpec>,
}
impl RopGetNamesFromPropertyIdsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_NAMES_FROM_PROPERTY_IDS.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        let count = u16::try_from(self.names.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for n in &self.names {
            encode_property_name_struct(n.kind, &n.guid, &n.name, out);
        }
    }
}

/// `RopGetPropertyIdsFromNames` request, MS-OXCROPS §2.2.20.1. After the
/// dispatcher consumed the `RopId`, the body is:
///   `LogonId · InputHandleIndex(0) · PropertyNameCount(2 LE) ·
///    [Guid(16) · NameKind(1) · Name(...)] · Flag(1)`.
#[derive(Debug, Clone)]
pub struct RopGetPropertyIdsFromNamesRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub names: Vec<NamedPropertyNameSpec>,
    pub flags: u8,
}
/// A (guid, kind, name) triple as sent in a `RopGetPropertyIdsFromNames`
/// request (i.e. without an already-assigned property id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedPropertyNameSpec {
    pub guid: [u8; 16],
    pub kind: u8,
    pub name: NamedPropertyName,
}
impl RopGetPropertyIdsFromNamesRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let input_handle_index = buf.take_u8()?;
        let count = buf.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut names = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            let mut guid = [0u8; 16];
            for g in guid.iter_mut() {
                *g = buf.take_u8()?;
            }
            let kind = buf.take_u8()?;
            let name = if kind == 0 {
                let lid = buf.take_u32_le()?;
                NamedPropertyName::Lid(lid)
            } else if kind == 1 {
                let len = buf.take_u8()? as usize;
                let bytes = buf.take_bytes(len)?;
                NamedPropertyName::String(String::from_utf8_lossy(bytes).into_owned())
            } else {
                return Err(DecodeError::InvalidValue);
            };
            names.push(NamedPropertyNameSpec { guid, kind, name });
        }
        let flags = buf.take_u8()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            names,
            flags,
        })
    }
}

/// `RopGetPropertyIdsFromNames` success response, MS-OXCROPS §2.2.20.2:
///   `RopId(0x56) · InputHandleIndex · ReturnValue(4 LE) · PropertyIdCount(2
///    LE) · PropertyIds[count]` (each a 2-byte property id).
#[derive(Debug, Clone)]
pub struct RopGetPropertyIdsFromNamesSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub property_ids: Vec<u16>,
}
impl RopGetPropertyIdsFromNamesSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_PROPERTY_IDS_FROM_NAMES.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        let count = u16::try_from(self.property_ids.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for id in &self.property_ids {
            out.extend_from_slice(&id.to_le_bytes());
        }
    }
}

// ---------- MoveFolder (0x35) -------------------------------------------

/// `RopMoveFolder` request, MS-OXCROPS §2.2.4.5.1. After the dispatcher
/// consumed the `RopId`, the body is:
///   `LogonId · SourceHandleIndex · DestHandleIndex · WantCopy(1) ·
///    FolderId(8 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopMoveFolderRequest {
    pub logon_id: u8,
    pub source_handle_index: u8,
    pub dest_handle_index: u8,
    pub want_copy: u8,
    pub folder_id: u64,
}
impl RopMoveFolderRequest {
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let source_handle_index = buf.take_u8()?;
        let dest_handle_index = buf.take_u8()?;
        let want_copy = buf.take_u8()?;
        let folder_id = buf.take_u64_le()?;
        Ok(Self {
            logon_id,
            source_handle_index,
            dest_handle_index,
            want_copy,
            folder_id,
        })
    }
}

/// `NullDestinationObject` ([MS-OXCDATA] §2.2.1.5.2 / [MS-OXCPRPT] §2.2.8.2
/// table): the destination object does not exist.
pub const NULL_DESTINATION_OBJECT: u32 = 0x0000_0503;

/// `RopCopyToStream` response (MS-OXCROPS §2.2.9.9.2):
///   `RopId · SourceHandleIndex · ReturnValue(4 LE) · ReadByteCount(8 LE) ·
///    WrittenByteCount(8 LE)`.
///
/// This layout carries the counts for EVERY `ReturnValue` other than
/// [`NULL_DESTINATION_OBJECT`] — including a failure such as `NotFound` — so a
/// generic six-byte envelope would leave the client parsing the next ROP's
/// bytes as the counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCopyToStreamResponse {
    pub source_handle_index: u8,
    pub return_value: RopErrorCode,
    pub read_byte_count: u64,
    pub written_byte_count: u64,
}
impl RopCopyToStreamResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_COPY_TO_STREAM.to_u8());
        out.push(self.source_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.read_byte_count.to_le_bytes());
        out.extend_from_slice(&self.written_byte_count.to_le_bytes());
    }
}

/// `RopCopyToStream` null-destination failure response (MS-OXCROPS §2.2.9.9.3):
///   `RopId · SourceHandleIndex · ReturnValue(4 LE, 0x00000503) ·
///    DestHandleIndex(4 LE) · ReadByteCount(8 LE, 0) · WrittenByteCount(8 LE, 0)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCopyToStreamNullDestination {
    pub source_handle_index: u8,
    pub dest_handle_index: u32,
}
impl RopCopyToStreamNullDestination {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_COPY_TO_STREAM.to_u8());
        out.push(self.source_handle_index);
        out.extend_from_slice(&NULL_DESTINATION_OBJECT.to_le_bytes());
        out.extend_from_slice(&self.dest_handle_index.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
    }
}

/// `RopMoveFolder` success response (MS-OXCROPS §2.2.4.7.2):
///   `RopId · SourceHandleIndex · ReturnValue(4 LE) · PartialCompletion(1)`.
/// `ReturnValue` MUST be a value other than [`NULL_DESTINATION_OBJECT`]; that
/// code has its own response layout, [`RopMoveFolderNullDestination`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopMoveFolderSuccess {
    pub rop_id: RopId,
    pub source_handle_index: u8,
    pub return_value: RopErrorCode,
    pub partial_completion: u8,
}
impl RopMoveFolderSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.source_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        out.push(self.partial_completion);
    }
}

/// `RopMoveFolder` null-destination failure response (MS-OXCROPS §2.2.4.7.3):
///   `RopId · SourceHandleIndex · ReturnValue(4 LE, 0x00000503) ·
///    DestHandleIndex(4 LE) · PartialCompletion(1)`.
///
/// The extra `DestHandleIndex` field is what makes this layout distinct: a
/// client parsing the ordinary response would read the first byte of that field
/// as `PartialCompletion` and mis-frame the next ROP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopMoveFolderNullDestination {
    pub source_handle_index: u8,
    pub dest_handle_index: u32,
}
impl RopMoveFolderNullDestination {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_MOVE_FOLDER.to_u8());
        out.push(self.source_handle_index);
        out.extend_from_slice(&NULL_DESTINATION_OBJECT.to_le_bytes());
        out.extend_from_slice(&self.dest_handle_index.to_le_bytes());
        out.push(0);
    }
}

// ---------- CopyFolder (0x36) --------------------------------------------

/// `RopCopyFolder` request, MS-OXCROPS §2.2.4.6.1. After the dispatcher
/// consumed the `RopId`, the body is:
///   `LogonId · SourceHandleIndex · DestHandleIndex · WantCopy(1) ·
///    FolderId(8 LE) · DestFolderId(8 LE)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopCopyFolderRequest {
    pub logon_id: u8,
    pub source_handle_index: u8,
    pub dest_handle_index: u8,
    pub want_asynchronous: u8,
    pub want_recursive: u8,
    pub use_unicode: u8,
    /// FID of the folder being copied (the destination PARENT is the
    /// `DestHandleIndex` handle; there is no second FID on the wire).
    pub folder_id: u64,
    /// NUL-terminated name for the copy (UTF-16LE when `UseUnicode` is set).
    pub new_folder_name: String,
}
impl RopCopyFolderRequest {
    /// MS-OXCROPS §2.2.4.8.1 wire order:
    /// `LogonId · SourceHandleIndex · DestHandleIndex · WantAsynchronous ·
    ///  WantRecursive · UseUnicode · FolderId(8 LE) · NewFolderName(NUL)`.
    pub fn decode(buf: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let logon_id = buf.take_u8()?;
        let source_handle_index = buf.take_u8()?;
        let dest_handle_index = buf.take_u8()?;
        let want_asynchronous = buf.take_u8()?;
        let want_recursive = buf.take_u8()?;
        let use_unicode = buf.take_u8()?;
        let folder_id = buf.take_u64_le()?;
        let new_folder_name = if use_unicode != 0 {
            take_terminated_utf16(buf)?
        } else {
            take_terminated_mbcs(buf)?
        };
        Ok(Self {
            logon_id,
            source_handle_index,
            dest_handle_index,
            want_asynchronous,
            want_recursive,
            use_unicode,
            folder_id,
            new_folder_name,
        })
    }
}

/// `RopCopyFolder` success response
/// (MS-OXCROPS §2.2.4.6.2 is a sectionless envelope):
///   `RopId · SourceHandleIndex · ReturnValue(4 LE) · PartialCompletion(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCopyFolderSuccess {
    pub rop_id: RopId,
    pub source_handle_index: u8,
    pub return_value: RopErrorCode,
    pub partial_completion: u8,
}
impl RopCopyFolderSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.source_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        out.push(self.partial_completion);
    }
}

/// The complete RopId table per MS-OXCROPS §2.2.2. Reserved ids remain in
/// the un-named id space; any byte is carried through verbatim so the
/// transport can still emit a typed error envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct RopId(pub u8);

impl RopId {
    pub const ROP_RELEASE: Self = Self(0x01);
    pub const ROP_OPEN_FOLDER: Self = Self(0x02);
    pub const ROP_OPEN_MESSAGE: Self = Self(0x03);
    pub const ROP_GET_HIERARCHY_TABLE: Self = Self(0x04);
    pub const ROP_GET_CONTENTS_TABLE: Self = Self(0x05);
    pub const ROP_CREATE_MESSAGE: Self = Self(0x06);
    pub const ROP_GET_PROPERTIES_SPECIFIC: Self = Self(0x07);
    pub const ROP_GET_PROPERTIES_ALL: Self = Self(0x08);
    pub const ROP_GET_PROPERTIES_LIST: Self = Self(0x09);
    pub const ROP_SET_PROPERTIES: Self = Self(0x0A);
    pub const ROP_DELETE_PROPERTIES: Self = Self(0x0B);
    pub const ROP_SAVE_CHANGES_MESSAGE: Self = Self(0x0C);
    pub const ROP_REMOVE_ALL_RECIPIENTS: Self = Self(0x0D);
    pub const ROP_MODIFY_RECIPIENTS: Self = Self(0x0E);
    pub const ROP_READ_RECIPIENTS: Self = Self(0x0F);
    pub const ROP_RELOAD_CACHED_INFORMATION: Self = Self(0x10);
    pub const ROP_SET_MESSAGE_READ_FLAG: Self = Self(0x11);
    pub const ROP_SET_COLUMNS: Self = Self(0x12);
    pub const ROP_SORT_TABLE: Self = Self(0x13);
    pub const ROP_RESTRICT: Self = Self(0x14);
    pub const ROP_QUERY_ROWS: Self = Self(0x15);
    pub const ROP_GET_STATUS: Self = Self(0x16);
    pub const ROP_QUERY_POSITION: Self = Self(0x17);
    pub const ROP_SEEK_ROW: Self = Self(0x18);
    pub const ROP_SEEK_ROW_BOOKMARK: Self = Self(0x19);
    pub const ROP_SEEK_ROW_FRACTIONAL: Self = Self(0x1A);
    pub const ROP_CREATE_BOOKMARK: Self = Self(0x1B);
    pub const ROP_CREATE_FOLDER: Self = Self(0x1C);
    pub const ROP_DELETE_FOLDER: Self = Self(0x1D);
    pub const ROP_DELETE_MESSAGES: Self = Self(0x1E);
    pub const ROP_GET_MESSAGE_STATUS: Self = Self(0x1F);
    pub const ROP_SET_MESSAGE_STATUS: Self = Self(0x20);
    pub const ROP_GET_ATTACHMENT_TABLE: Self = Self(0x21);
    pub const ROP_OPEN_ATTACHMENT: Self = Self(0x22);
    pub const ROP_CREATE_ATTACHMENT: Self = Self(0x23);
    pub const ROP_DELETE_ATTACHMENT: Self = Self(0x24);
    pub const ROP_SAVE_CHANGES_ATTACHMENT: Self = Self(0x25);
    pub const ROP_SET_RECEIVE_FOLDER: Self = Self(0x26);
    pub const ROP_GET_RECEIVE_FOLDER: Self = Self(0x27);
    pub const ROP_REGISTER_NOTIFICATION: Self = Self(0x29);
    pub const ROP_NOTIFY: Self = Self(0x2A);
    pub const ROP_OPEN_STREAM: Self = Self(0x2B);
    pub const ROP_READ_STREAM: Self = Self(0x2C);
    pub const ROP_WRITE_STREAM: Self = Self(0x2D);
    pub const ROP_SEEK_STREAM: Self = Self(0x2E);
    pub const ROP_SET_STREAM_SIZE: Self = Self(0x2F);
    pub const ROP_SET_SEARCH_CRITERIA: Self = Self(0x30);
    pub const ROP_GET_SEARCH_CRITERIA: Self = Self(0x31);
    pub const ROP_SUBMIT_MESSAGE: Self = Self(0x32);
    pub const ROP_MOVE_COPY_MESSAGES: Self = Self(0x33);
    pub const ROP_ABORT_SUBMIT: Self = Self(0x34);
    pub const ROP_MOVE_FOLDER: Self = Self(0x35);
    pub const ROP_COPY_FOLDER: Self = Self(0x36);
    pub const ROP_QUERY_COLUMNS_ALL: Self = Self(0x37);
    pub const ROP_ABORT: Self = Self(0x38);
    pub const ROP_COPY_TO: Self = Self(0x39);
    pub const ROP_COPY_TO_STREAM: Self = Self(0x3A);
    pub const ROP_CLONE_STREAM: Self = Self(0x3B);
    pub const ROP_GET_PERMISSIONS_TABLE: Self = Self(0x3E);
    pub const ROP_GET_RULES_TABLE: Self = Self(0x3F);
    pub const ROP_MODIFY_PERMISSIONS: Self = Self(0x40);
    pub const ROP_MODIFY_RULES: Self = Self(0x41);
    pub const ROP_GET_OWNING_SERVERS: Self = Self(0x42);
    pub const ROP_LONG_TERM_ID_FROM_ID: Self = Self(0x43);
    pub const ROP_ID_FROM_LONG_TERM_ID: Self = Self(0x44);
    pub const ROP_PUBLIC_FOLDER_IS_GHOSTED: Self = Self(0x45);
    pub const ROP_OPEN_EMBEDDED_MESSAGE: Self = Self(0x46);
    pub const ROP_SET_SPOOLER: Self = Self(0x47);
    pub const ROP_SPOOLER_LOCK_MESSAGE: Self = Self(0x48);
    pub const ROP_GET_ADDRESS_TYPES: Self = Self(0x49);
    pub const ROP_TRANSPORT_SEND: Self = Self(0x4A);
    pub const ROP_FAST_TRANSFER_SOURCE_COPY_MESSAGES: Self = Self(0x4B);
    pub const ROP_FAST_TRANSFER_SOURCE_COPY_FOLDER: Self = Self(0x4C);
    pub const ROP_FAST_TRANSFER_SOURCE_COPY_TO: Self = Self(0x4D);
    pub const ROP_FAST_TRANSFER_SOURCE_GET_BUFFER: Self = Self(0x4E);
    pub const ROP_FIND_ROW: Self = Self(0x4F);
    pub const ROP_PROGRESS: Self = Self(0x50);
    pub const ROP_TRANSPORT_NEW_MAIL: Self = Self(0x51);
    pub const ROP_GET_VALID_ATTACHMENTS: Self = Self(0x52);
    pub const ROP_FAST_TRANSFER_DESTINATION_CONFIGURE: Self = Self(0x53);
    pub const ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER: Self = Self(0x54);
    pub const ROP_GET_NAMES_FROM_PROPERTY_IDS: Self = Self(0x55);
    pub const ROP_GET_PROPERTY_IDS_FROM_NAMES: Self = Self(0x56);
    pub const ROP_UPDATE_DEFERRED_ACTION_MESSAGES: Self = Self(0x57);
    pub const ROP_EMPTY_FOLDER: Self = Self(0x58);
    pub const ROP_EXPAND_ROW: Self = Self(0x59);
    pub const ROP_COLLAPSE_ROW: Self = Self(0x5A);
    pub const ROP_LOCK_REGION_STREAM: Self = Self(0x5B);
    pub const ROP_UNLOCK_REGION_STREAM: Self = Self(0x5C);
    pub const ROP_COMMIT_STREAM: Self = Self(0x5D);
    pub const ROP_GET_STREAM_SIZE: Self = Self(0x5E);
    pub const ROP_QUERY_NAMED_PROPERTIES: Self = Self(0x5F);
    pub const ROP_GET_PER_USER_LONG_TERM_IDS: Self = Self(0x60);
    pub const ROP_GET_PER_USER_GUID: Self = Self(0x61);
    pub const ROP_READ_PER_USER_INFORMATION: Self = Self(0x63);
    pub const ROP_WRITE_PER_USER_INFORMATION: Self = Self(0x64);
    pub const ROP_SET_READ_FLAGS: Self = Self(0x66);
    pub const ROP_COPY_PROPERTIES: Self = Self(0x67);
    pub const ROP_GET_RECEIVE_FOLDER_TABLE: Self = Self(0x68);
    pub const ROP_FAST_TRANSFER_SOURCE_COPY_PROPERTIES: Self = Self(0x69);
    pub const ROP_GET_COLLAPSE_STATE: Self = Self(0x6B);
    pub const ROP_SET_COLLAPSE_STATE: Self = Self(0x6C);
    pub const ROP_GET_TRANSPORT_FOLDER: Self = Self(0x6D);
    pub const ROP_PENDING: Self = Self(0x6E);
    pub const ROP_OPTIONS_DATA: Self = Self(0x6F);
    pub const ROP_SYNCHRONIZATION_CONFIGURE: Self = Self(0x70);
    pub const ROP_SYNCHRONIZATION_IMPORT_MESSAGE_CHANGE: Self = Self(0x72);
    pub const ROP_SYNCHRONIZATION_IMPORT_HIERARCHY_CHANGE: Self = Self(0x73);
    pub const ROP_SYNCHRONIZATION_IMPORT_DELETES: Self = Self(0x74);
    pub const ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_BEGIN: Self = Self(0x75);
    pub const ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_CONTINUE: Self = Self(0x76);
    pub const ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_END: Self = Self(0x77);
    pub const ROP_SYNCHRONIZATION_IMPORT_MESSAGE_MOVE: Self = Self(0x78);
    pub const ROP_SET_PROPERTIES_NO_REPLICATE: Self = Self(0x79);
    pub const ROP_DELETE_PROPERTIES_NO_REPLICATE: Self = Self(0x7A);
    pub const ROP_GET_STORE_STATE: Self = Self(0x7B);
    pub const ROP_SYNCHRONIZATION_OPEN_COLLECTOR: Self = Self(0x7E);
    pub const ROP_GET_LOCAL_REPLICA_IDS: Self = Self(0x7F);
    pub const ROP_SYNCHRONIZATION_IMPORT_READ_STATE_CHANGES: Self = Self(0x80);
    pub const ROP_RESET_TABLE: Self = Self(0x81);
    pub const ROP_SYNCHRONIZATION_GET_TRANSFER_STATE: Self = Self(0x82);
    pub const ROP_TELL_VERSION: Self = Self(0x86);
    pub const ROP_FREE_BOOKMARK: Self = Self(0x89);
    pub const ROP_WRITE_AND_COMMIT_STREAM: Self = Self(0x90);
    pub const ROP_HARD_DELETE_MESSAGES: Self = Self(0x91);
    pub const ROP_HARD_DELETE_MESSAGES_AND_SUBFOLDERS: Self = Self(0x92);
    pub const ROP_SET_LOCAL_REPLICA_MIDSET_DELETED: Self = Self(0x93);
    /// [MS-OXCROPS] §2.2.12.3: same wire shape as
    /// `RopFastTransferDestinationPutBuffer`; Outlook uses it for a buffer
    /// whose transfer data exceeds the 16-bit size of the classic ROP.
    pub const ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER_EXTENDED: Self = Self(0x9D);
    pub const ROP_BACKOFF: Self = Self(0xF9);
    pub const ROP_LOGON: Self = Self(0xFE);
    pub const ROP_BUFFER_TOO_SMALL: Self = Self(0xFF);

    pub const fn from_u8(b: u8) -> Self {
        Self(b)
    }
    pub const fn to_u8(self) -> u8 {
        self.0
    }
}

/// The per-ROP return value (`ReturnValue`, MS-OXCROPS §2.2.1). 0 == success.
/// The Phase-0 enum covers the codes an Outlook client branches on for the
/// Phase-0 ROP set; unknown codes are preserved unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RopErrorCode {
    Success,
    AccessDenied,
    InvalidParameter,
    NotEnoughMemory,
    ObjectChanged,
    NetworkError,
    InvalidObject,
    NotFound,
    /// MAPI_E_NOT_INITIALIZED (0x80040680) — used as a non-fatal "the table
    /// has no current column set" placeholder.
    NotInitialized,
    /// MAPI_E_NO_SUPPORT (0x80040102).
    NoSupport,
    /// E_NOTIMPL (0x80004001) — the ROP is recognised but not yet implemented
    /// by the bridge; used by stub dispatch arms so a client receives a typed
    /// error instead of a spurious `Success`.
    NotImplemented,
    /// MAPI_E_DISK_ERROR (0x80040116) — backend I/O / store failure.
    DiskError,
    /// MAPI_E_COLLISION (0x80040604) — duplicate id on CreateMessage/Save.
    Collision,
    /// ecNotInQueue (0x80040601, [MS-OXOMSG] §3.3.5.6): the spooler lock is
    /// held by another client, or the message is not in the spooler queue.
    NotInQueue,
    /// ecError (0x80004005) — the store rejected the request for a reason
    /// with no more specific code ([MS-OXCSTOR] §3.2.5.3 uses it for a
    /// zero-length message class combined with a zero FolderId).
    GenericError,
    /// ecNullObject (0x000004B9, [MS-OXCMSG] §3.2.5.8/§3.2.5.9): the input
    /// handle does not reference a Folder object. A plain 32-bit error code,
    /// not an HRESULT.
    NullObject,
    /// ecUnableToAbort (0x80040114, [MS-OXCTABL] §3.2.5.6): there was no
    /// asynchronous table operation to abort.
    UnableToAbort,
    /// ecBufferTooSmall (0x0000047D, [MS-OXCDATA] §2.4): a row exists but the
    /// response buffer cannot carry even one.
    BufferTooSmall,
    /// MAPI_E_BUSY (0x8004010B, [MS-OXCDATA] §2.4): a table operation failed
    /// because a separate operation was in progress. The caller retries.
    Busy,
    /// MAPI_E_NO_ACCESS (0x80070005) is `AccessDenied`; this is the tx-level
    /// "the change was rejected by the store" variant
    /// MAPI_E_SUBMIT_TOO_FAST (0x80040609) suppressed; clients retry.
    SubmitNotSupported,
    Unknown(u32),
}

impl RopErrorCode {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::Success,
            0x80070005u32 => Self::AccessDenied,
            0x80070057u32 => Self::InvalidParameter,
            0x8007000Eu32 => Self::NotEnoughMemory,
            0x80040109u32 => Self::ObjectChanged,
            0x80040115u32 => Self::NetworkError,
            0x80040108u32 => Self::InvalidObject,
            0x8004010Fu32 => Self::NotFound,
            0x80040680u32 => Self::NotInitialized,
            0x80040102u32 => Self::NoSupport,
            0x80004001u32 => Self::NotImplemented,
            0x80040116u32 => Self::DiskError,
            0x80040604u32 => Self::Collision,
            0x80040601u32 => Self::NotInQueue,
            0x80040609u32 => Self::SubmitNotSupported,
            0x80004005u32 => Self::GenericError,
            0x000004B9u32 => Self::NullObject,
            0x80040114u32 => Self::UnableToAbort,
            0x0000047Du32 => Self::BufferTooSmall,
            0x8004010Bu32 => Self::Busy,
            other => Self::Unknown(other),
        }
    }
    pub const fn to_u32(self) -> u32 {
        match self {
            Self::Success => 0,
            Self::AccessDenied => 0x80070005,
            Self::InvalidParameter => 0x80070057,
            Self::NotEnoughMemory => 0x8007000E,
            Self::ObjectChanged => 0x80040109,
            Self::NetworkError => 0x80040115,
            Self::InvalidObject => 0x80040108,
            Self::NotFound => 0x8004010F,
            Self::NotInitialized => 0x80040680,
            Self::NoSupport => 0x80040102,
            Self::NotImplemented => 0x80004001,
            Self::DiskError => 0x80040116,
            Self::Collision => 0x80040604,
            Self::NotInQueue => 0x80040601,
            Self::SubmitNotSupported => 0x80040609,
            Self::GenericError => 0x80004005,
            Self::NullObject => 0x000004B9,
            Self::UnableToAbort => 0x80040114,
            Self::BufferTooSmall => 0x0000047D,
            Self::Busy => 0x8004010B,
            Self::Unknown(v) => v,
        }
    }
}

// ---- byte cursor -----------------------------------------------------------

/// A tiny bounds-checked cursor over a ROP buffer. Reads fail closed with
/// `DecodeError` rather than slicing past the end. Integer reads are
/// little-endian, matching the MAPI/HTTP ROP wire format.
pub struct Buf<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Buf<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    pub fn pos(&self) -> usize {
        self.pos
    }
    /// Return the byte span `[start, end)` of the underlying buffer. Callers
    /// use `pos()` before/after decoding a variable-length region to capture
    /// its exact wire bytes (used when a property's raw form must be
    /// round-tripped verbatim, e.g. rule restrictions/actions).
    pub fn span(&self, start: usize, end: usize) -> &'a [u8] {
        &self.buf[start.min(self.buf.len())..end.min(self.buf.len())]
    }
    /// Alias retained for readability in ROP-chaining code.
    pub fn position(&self) -> usize {
        self.pos
    }
    /// Drop all remaining bytes and return them (for ROPs whose body the
    /// dispatcher skips wholesale on an unknown RopId).
    pub fn take_remaining(&mut self) -> Vec<u8> {
        let rest = self.buf[self.pos..].to_vec();
        self.pos = self.buf.len();
        rest
    }
    pub fn take_u8(&mut self) -> Result<u8, DecodeError> {
        let b = self
            .buf
            .get(self.pos)
            .copied()
            .ok_or(DecodeError::Insufficient)?;
        self.pos += 1;
        Ok(b)
    }
    pub fn take_u16_le(&mut self) -> Result<u16, DecodeError> {
        if self.remaining() < 2 {
            return Err(DecodeError::Insufficient);
        }
        let v = u16::from_le_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }
    pub fn take_u32_le(&mut self) -> Result<u32, DecodeError> {
        if self.remaining() < 4 {
            return Err(DecodeError::Insufficient);
        }
        let v = u32::from_le_bytes([
            self.buf[self.pos],
            self.buf[self.pos + 1],
            self.buf[self.pos + 2],
            self.buf[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }
    pub fn take_u64_le(&mut self) -> Result<u64, DecodeError> {
        if self.remaining() < 8 {
            return Err(DecodeError::Insufficient);
        }
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&self.buf[self.pos..self.pos + 8]);
        self.pos += 8;
        Ok(u64::from_le_bytes(arr))
    }
    /// Read a signed 8-byte little-endian integer. Used by `RopSeekStream`
    /// whose Offset field is a signed LONGLONG (MS-OXCROPS 2.2.9.8.1).
    pub fn take_i64_le(&mut self) -> Result<i64, DecodeError> {
        if self.remaining() < 8 {
            return Err(DecodeError::Insufficient);
        }
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&self.buf[self.pos..self.pos + 8]);
        self.pos += 8;
        Ok(i64::from_le_bytes(arr))
    }
    pub fn take_bytes(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.remaining() < n {
            return Err(DecodeError::Insufficient);
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }
    /// Return the backing slice `[start..end)` without advancing the cursor.
    /// Used to capture the consumed span of a value whose end position is
    /// only known after walking its elements (e.g. an MV property).
    pub fn slice(&self, start: usize, end: usize) -> Option<&'a [u8]> {
        if start <= end && end <= self.buf.len() && start <= self.buf.len() {
            self.buf.get(start..end)
        } else {
            None
        }
    }
    /// Read a 2-byte LE length `n`, then `n` raw bytes. The length is bounded
    /// by `max` and the remaining buffer before any allocation.
    pub fn take_lp16_bytes(&mut self, max: usize) -> Result<&'a [u8], DecodeError> {
        let n_raw = self.take_u16_le()?;
        let n = usize::from(n_raw);
        let cap = max.min(self.remaining());
        if n > cap {
            return Err(DecodeError::ExcessLength);
        }
        self.take_bytes(n)
    }
    /// Read a NUL-terminated byte string up to and including the terminator.
    /// Returns the bytes *excluding* the terminator. `max` bounds the number of
    /// bytes *including* the terminator (MS-OXCSTOR message-class strings cap
    /// the total at 255 including NUL). Fails closed when no terminator is
    /// found within `max` bytes so an unbounded/truncated field cannot swallow
    /// a trailing ROP in the chain.
    pub fn take_nul_terminated(&mut self, max: usize) -> Result<Vec<u8>, DecodeError> {
        let remaining_len = self.remaining().min(max);
        let window = &self.buf[self.pos..self.pos + remaining_len];
        match window.iter().position(|&b| b == 0) {
            Some(idx) => {
                let data = window[..idx].to_vec();
                self.pos += idx + 1; // consume data + NUL
                Ok(data)
            }
            None => {
                // No terminator within the bounded window: treat as invalid.
                Err(DecodeError::ExcessLength)
            }
        }
    }
}

/// Decode failures that arise from an untrusted ROP buffer.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DecodeError {
    #[error("insufficient bytes")]
    Insufficient,
    #[error("length exceeds maximum or remaining buffer")]
    ExcessLength,
    #[error("invalid enumeration/flag value")]
    InvalidValue,
    #[error("invalid UTF-8 in string field")]
    InvalidUtf8,
    #[error("trailing bytes after a length-delimited field")]
    Trailing,
}

/// Decode a `BookmarkSize(2 LE) · Bookmark(BookmarkSize)` pair as used by
/// `RopFindRow` (§2.2.5.13.1), `RopSeekRowBookmark` (§2.2.5.9.1) and
/// `RopFreeBookmark` (§2.2.5.12.1). A custom bookmark minted by
/// `RopCreateBookmark` is 4 bytes; any other size is consumed but treated as
/// unknown (0), so the ROP chain stays aligned.
fn decode_custom_bookmark(cur: &mut Buf<'_>) -> Result<u32, DecodeError> {
    let size = cur.take_u16_le()? as usize;
    if size > 64 {
        return Err(DecodeError::ExcessLength);
    }
    let bytes = cur.take_bytes(size)?;
    Ok(if size == 4 {
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    } else {
        0
    })
}

// ---- common header / response envelope --------------------------------------

/// Common 3-byte ROP request header: RopId + LogonId + handle index
/// (InputHandleIndex for ROPs that consume one, OutputHandleIndex for ROPs
/// that produce a handle, e.g. RopLogon).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopHeader {
    pub rop_id: RopId,
    pub logon_id: u8,
    pub handle_index: u8,
}

impl RopHeader {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let rop_id = RopId::from_u8(cur.take_u8()?);
        let logon_id = cur.take_u8()?;
        let handle_index = cur.take_u8()?;
        Ok(Self {
            rop_id,
            logon_id,
            handle_index,
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.logon_id);
        out.push(self.handle_index);
    }
}

/// The 4-byte ROP request header variant used by ROPs that both consume an
/// input handle and produce an output handle: RopOpenFolder (0x02),
/// RopGetHierarchyTable (0x04), RopGetContentsTable (0x05), RopCreateMessage
/// (0x06), RopRegisterNotification (0x29). Wire order is
/// `RopId · LogonId · InputHandleIndex · OutputHandleIndex`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopHeader4 {
    pub rop_id: RopId,
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub output_handle_index: u8,
}

impl RopHeader4 {
    /// Decode the full 4-byte RopHeader4 (`RopId·LogonId·Input·Output`)
    /// from the start of a ROP frame. Use this when the cursor is positioned
    /// at the frame's `RopId` byte.
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let rop_id = RopId::from_u8(cur.take_u8()?);
        let logon_id = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        Ok(Self {
            rop_id,
            logon_id,
            input_handle_index,
            output_handle_index,
        })
    }
    /// Decode the trailing 3 bytes of a RopHeader4 (`LogonId·Input·Output`)
    /// when the dispatcher has already consumed the leading `RopId` byte
    /// and passed the same `RopId` in. This avoids re-consuming a byte that
    /// is no longer present and silently misinterpreting the following
    /// payload bytes as header fields.
    pub fn decode_after_ropid(cur: &mut Buf<'_>, rop_id: RopId) -> Result<Self, DecodeError> {
        let logon_id = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        Ok(Self {
            rop_id,
            logon_id,
            input_handle_index,
            output_handle_index,
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.logon_id);
        out.push(self.input_handle_index);
        out.push(self.output_handle_index);
    }
}

/// LogonFlags (MS-OXCSTOR §2.2.1.1.1). Only the bits the client may set are
/// preserved; reserved bits are rejected to fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LogonFlags(pub u8);

impl LogonFlags {
    pub const DEFINED_MASK: u8 = 0x1F;
    pub fn parse(b: u8) -> Result<Self, DecodeError> {
        if b & !Self::DEFINED_MASK != 0 {
            return Err(DecodeError::InvalidValue);
        }
        Ok(Self(b))
    }
    pub const fn as_u8(self) -> u8 {
        self.0
    }
}

/// OpenFlags (MS-OXCSTOR §2.2.1.1.1), 4 bytes. We retain the defined-bit
/// mask; undefined bits fail closed so an attacker can't smuggle flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenFlags(pub u32);

impl OpenFlags {
    pub const DEFINED_MASK: u32 = 0xC83F_0117u32;
    pub fn parse(v: u32) -> Result<Self, DecodeError> {
        if v & !Self::DEFINED_MASK != 0 {
            return Err(DecodeError::InvalidValue);
        }
        Ok(Self(v))
    }
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

// ---- RopLogon (0xFE) -------------------------------------------------------

/// `RopLogon` request buffer (MS-OXCROPS §2.2.3.1.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopLogonRequest {
    pub logon_id: u8,
    pub output_handle_index: u8,
    pub logon_flags: LogonFlags,
    pub open_flags: OpenFlags,
    pub store_state: u32,
    pub essdn: String,
}

impl RopLogonRequest {
    /// Maximum accepted Essdn (legacyExchangeDN) length. The
    /// legacyExchangeDN is a printable ASCII string terminated by a null
    /// character counted in EssdnSize; cap it to resist pathological inputs.
    pub const MAX_ESSDN: usize = 4096;

    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // Header for RopLogon: RopId(0xFE), LogonId, OutputHandleIndex.
        let rop_id = cur.take_u8()?;
        if rop_id != RopId::ROP_LOGON.to_u8() {
            return Err(DecodeError::InvalidValue);
        }
        let logon_id = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let logon_flags = LogonFlags::parse(cur.take_u8()?)?;
        let open_flags = OpenFlags::parse(cur.take_u32_le()?)?;
        let store_state = cur.take_u32_le()?;
        if store_state != 0 {
            return Err(DecodeError::InvalidValue);
        }
        let essdn_bytes = cur.take_lp16_bytes(Self::MAX_ESSDN)?;
        // Trim the null terminator if present; legacyExchangeDN is ASCII.
        let trimmed = essdn_bytes.strip_suffix(b"\0").unwrap_or(essdn_bytes);
        let essdn = std::str::from_utf8(trimmed)
            .map_err(|_| DecodeError::InvalidUtf8)?
            .to_string();
        Ok(Self {
            logon_id,
            output_handle_index,
            logon_flags,
            open_flags,
            store_state,
            essdn,
        })
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_LOGON.to_u8());
        out.push(self.logon_id);
        out.push(self.output_handle_index);
        out.push(self.logon_flags.as_u8());
        out.extend_from_slice(&self.open_flags.as_u32().to_le_bytes());
        out.extend_from_slice(&self.store_state.to_le_bytes());
        // EssdnSize counts the null terminator. The decoder bounds `essdn` to
        // `MAX_ESSDN`, so this always fits; clamp rather than panic if a caller
        // ever constructs an oversized request by hand.
        let essdn_with_nul_len =
            u16::try_from(self.essdn.len().saturating_add(1)).unwrap_or(u16::MAX);
        out.extend_from_slice(&essdn_with_nul_len.to_le_bytes());
        out.extend_from_slice(self.essdn.as_bytes());
        out.push(0);
    }
}

/// `RopLogon` success response buffer for a private mailbox
/// ([MS-OXCROPS] §2.2.3.1.2, [MS-OXCSTOR] §2.2.1.1.3):
///   `RopId · OutputHandleIndex · ReturnValue(4 LE) · LogonFlags(1) ·
///    FolderIds(104 = 13 × 8 LE) · ResponseFlags(1) · MailboxGuid(16) ·
///    ReplId(2 LE) · ReplGuid(16) · LogonTime(8) · GwartTime(8 LE) ·
///    StoreState(4 LE)`.
///
/// Every field after `MailboxGuid` is MANDATORY: a client that does not find
/// them reads the next ROP of the response buffer from the wrong offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopLogonSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub logon_flags: LogonFlags,
    /// The 13 well-known folder ids in the [MS-OXCSTOR] §2.2.1.1.3 slot
    /// order (Root, Deferred Action, Spooler Queue, IPM subtree, Inbox,
    /// Outbox, Sent Items, Deleted Items, Common Views, Schedule, Search,
    /// Views, Shortcuts). `0` means the gateway hosts no such folder.
    pub folder_ids: [u64; 13],
    pub response_flags: u8,
    pub mailbox_guid: [u8; 16],
    pub repl_id: u16,
    pub repl_guid: [u8; 16],
    /// `LogonTime` structure (§2.2.3.1.2.1): Seconds, Minutes, Hour,
    /// DayOfWeek (Sunday = 0), Day, Month, Year (2 LE).
    pub logon_time: [u8; 8],
    pub gwart_time: u64,
    pub store_state: u32,
}

impl RopLogonSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_LOGON.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.logon_flags.as_u8());
        for fid in &self.folder_ids {
            out.extend_from_slice(&fid.to_le_bytes());
        }
        out.push(self.response_flags);
        out.extend_from_slice(&self.mailbox_guid);
        out.extend_from_slice(&self.repl_id.to_le_bytes());
        out.extend_from_slice(&self.repl_guid);
        out.extend_from_slice(&self.logon_time);
        out.extend_from_slice(&self.gwart_time.to_le_bytes());
        out.extend_from_slice(&self.store_state.to_le_bytes());
    }
}

/// A failure response for any ROP — the 6-byte envelope (RopId + handle +
/// ReturnValue) Outlook displays a transport error for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopErrorResponse {
    pub rop_id: RopId,
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopErrorResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopEmptyFolder` response (MS-OXCROPS §2.2.4.9.2) and the two
/// hard-delete ROPs, `RopHardDeleteMessages` (§2.2.4.12.2) and
/// `RopHardDeleteMessagesAndSubfolders` (§2.2.4.10.2). All three share one
/// shape:
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · PartialCompletion(1)`.
/// `PartialCompletion` is mandatory: omitting it desynchronises the ROP chain,
/// so a following ROP's first byte would be consumed as this field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopPartialCompletionResponse {
    pub rop_id: RopId,
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub partial_completion: u8,
}

impl RopPartialCompletionResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.partial_completion);
    }
}

// ---- RopGetContentsTable (0x05) / RopGetHierarchyTable (0x04) --------------

/// Request body for `RopGetHierarchyTable` (0x04) and `RopGetContentsTable`
/// (0x05), MS-OXCROPS §2.2.4.13.1 / §2.2.4.14.1. The ROP consumes an
/// `InputHandleIndex` (a folder/logon handle) and produces an
/// `OutputHandleIndex` (the new table handle), so the request body following
/// the `RopHeader4` is a single `TableFlags` byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenTableRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub table_flags: u8,
}

impl RopOpenTableRequest {
    /// Decode the 1-byte body (TableFlags); the 4-byte header must already
    /// have been consumed by the caller via `RopHeader4::decode` (which is
    /// pre-decoded to bind `output_handle_index`).
    pub fn decode_body(cur: &mut Buf<'_>) -> Result<u8, DecodeError> {
        cur.take_u8()
    }
    pub fn encode(&self, out: &mut Vec<u8>, rop_id: RopId) {
        out.push(rop_id.to_u8());
        out.push(self.logon_id);
        out.push(self.input_handle_index);
        out.push(self.output_handle_index);
        out.push(self.table_flags);
    }
}

/// Success response: an OutputHandleIndex pointing to the new table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenTableSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub row_count: u32,
}

impl RopOpenTableSuccess {
    pub fn encode(&self, out: &mut Vec<u8>, rop_id: RopId) {
        out.push(rop_id.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.row_count.to_le_bytes());
    }
}

// ---- RopSetColumns (0x12) / RopQueryRows (0x15) ---------------------------

/// `RopSetColumns` request: a property-tag array establishing the table
/// column set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopSetColumnsRequest {
    pub input_handle_index: u8,
    pub property_tags: Vec<PropertyTag>,
}

impl RopSetColumnsRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // The 3-byte RopHeader (RopId · LogonId · InputHandleIndex) is
        // consumed by the dispatcher before dispatch; we read only the body:
        // SetColumnFlags (1) + PropertyTagCount (2 LE) + PropertyTags[count].
        let _set_column_flags = cur.take_u8()?;
        let count = cur.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 1024 {
            return Err(DecodeError::ExcessLength);
        }
        let mut tags = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            tags.push(PropertyTag::decode(cur)?);
        }
        Ok(Self {
            input_handle_index: 0,
            property_tags: tags,
        })
    }
}

/// `RopQueryRows` request, MS-OXCROPS §2.2.5.4.1. Body after the 3-byte
/// `RopHeader` (RopId·LogonId·InputHandleIndex) is
/// `QueryRowsFlags(1) · ForwardRead(1) · RowCount(2 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopQueryRowsRequest {
    pub input_handle_index: u8,
    pub query_rows_flags: u8,
    pub forward_read: u8,
    pub row_count: u16,
}

impl RopQueryRowsRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // Body only (the RopHeader is consumed by the dispatcher): QueryRowsFlags(1)
        // · ForwardRead(1) · RowCount(2 LE).
        let query_rows_flags = cur.take_u8()?;
        let forward_read = cur.take_u8()?;
        let row_count = cur.take_u16_le()?;
        Ok(Self {
            input_handle_index: 0,
            query_rows_flags,
            forward_read,
            row_count,
        })
    }
}

/// `RopQueryRows` success response, MS-OXCROPS §2.2.5.4.2:
///   RopId · InputHandleIndex · ReturnValue(4 LE) · Origin(1) · RowCount(2 LE)
///   · RowData (variable: a PropertyRowSet of `RowCount` PropertyRow structs
///   each built from the table's current column set).
///
/// The `RopQueryRows` response encoder here emits only the fixed prefix
/// (RopId · InputHandleIndex · ReturnValue · Origin · RowCount) plus the
/// caller-supplied serialized row bytes; the row assembly itself is done by
/// the store bridge which knows the per-row column values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopQueryRowsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub origin: u8,
    pub row_count: u16,
    pub row_data: Vec<u8>,
}

impl RopQueryRowsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_QUERY_ROWS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.origin);
        out.extend_from_slice(&self.row_count.to_le_bytes());
        out.extend_from_slice(&self.row_data);
    }
}

// ---- RopGetStatus (0x16) ---------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetStatusRequest {
    pub input_handle_index: u8,
}

impl RopGetStatusRequest {
    pub fn decode(_cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // Body only (the RopHeader is consumed by the dispatcher). GetStatus
        // has no fields beyond the header.
        Ok(Self {
            input_handle_index: 0,
        })
    }
}

// ---- RopSetMessageReadFlag (0x11) ------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSetMessageReadFlagRequest {
    pub read_flag: u8,
}

impl RopSetMessageReadFlagRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // Body only (RopHeader consumed by the dispatcher): ReadFlag(1).
        let read_flag = cur.take_u8()?;
        Ok(Self { read_flag })
    }
}

// ---- RopGetPropertiesSpecific (0x07) / RopGetPropertiesAll (0x08) ----------

/// `RopGetPropertiesSpecific` request, MS-OXCROPS §2.2.8.3.1. Body after the
/// 3-byte `RopHeader` is:
///   PropertySizeLimit (2 LE) · WantUnicode (2 LE) · PropertyTagCount (2 LE)
///   · PropertyTags[count]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetPropertiesSpecificRequest {
    pub input_handle_index: u8,
    pub property_size_limit: u16,
    pub want_unicode: u16,
    pub property_tag_count: u16,
    pub property_tags: Vec<PropertyTag>,
}

impl RopGetPropertiesSpecificRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // Body only (RopHeader consumed by the dispatcher): PropertySizeLimit(2 LE)
        // · WantUnicode(2 LE) · PropertyTagCount(2 LE) · PropertyTags[count].
        let property_size_limit = cur.take_u16_le()?;
        let want_unicode = cur.take_u16_le()?;
        let count = cur.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut tags = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            tags.push(PropertyTag::decode(cur)?);
        }
        Ok(Self {
            input_handle_index: 0,
            property_size_limit,
            want_unicode,
            property_tag_count: count,
            property_tags: tags,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetPropertiesAllRequest {
    pub input_handle_index: u8,
    pub property_size_limit: u16,
}

impl RopGetPropertiesAllRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // Body only (RopHeader consumed by the dispatcher): PropertySizeLimit(2 LE).
        let property_size_limit = cur.take_u16_le()?;
        Ok(Self {
            input_handle_index: 0,
            property_size_limit,
        })
    }
}
// ---- Phase 1: execute-time mailbox ROP codecs -------------------------------
//
// The codecs below cover the ROP set the MAPI dispatcher (handler.rs) must
// read off the Execute buffer in order to bridge Outlook's folder/message
// operations to the Stalwart backend. Every request codec names its spec
// section so the wire layout is auditable against MS-OXCROPS.

// ---- RopRelease (0x01) -----------------------------------------------------

/// `RopRelease` request, MS-OXCROPS §2.2.15.3.1. Body after the 3-byte
/// `RopHeader` is empty; release is implicit in the input handle index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopReleaseRequest;
impl RopReleaseRequest {
    pub fn decode(_cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        Ok(Self)
    }
}

/// `RopRelease` response, MS-OXCROPS §2.2.15.3.2:
///   RopId · InputHandleIndex · ReturnValue(4 LE)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopReleaseResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopReleaseResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_RELEASE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

// ---- RopOpenFolder (0x02) --------------------------------------------------

/// `RopOpenFolder` request, MS-OXCROPS §2.2.4.1.1. Body after the 4-byte
/// `RopHeader4` (RopId·LogonId·InputHandleIndex·OutputHandleIndex) is
/// `FolderId(8 LE) · OpenModeFlags(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenFolderRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub folder_id: u64,
    pub open_mode_flags: u8,
}
impl RopOpenFolderRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let folder_id = cur.take_u64_le()?;
        let open_mode_flags = cur.take_u8()?;
        Ok(Self {
            input_handle_index,
            output_handle_index,
            folder_id,
            open_mode_flags,
        })
    }
}

/// `RopOpenFolder` success response, MS-OXCROPS §2.2.4.1.2:
///   RopId · OutputHandleIndex · ReturnValue(4) · HasRules(1) · IsGhosted(1)
///   [· ServerCount(2) · CheapServerCount(2) · Servers[..] if IsGhosted]
/// The gateway always serves a non-ghosted folder (Stalwart folders are
/// local), so IsGhosted=0 truncates the optional server-list tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenFolderSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub has_rules: u8,
    pub is_ghosted: u8,
}
impl RopOpenFolderSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_OPEN_FOLDER.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.has_rules);
        out.push(self.is_ghosted);
        // IsGhosted==0 per gateway contract; the spec mandates no tail bytes.
    }
}

// ---- RopCreateMessage (0x06) -----------------------------------------------

/// `RopCreateMessage` request, MS-OXCROPS §2.2.6.2.1. Body after the 4-byte
/// `RopHeader4` is `CodePageId(2 LE) · FolderId(8 LE) · AssociatedFlag(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCreateMessageRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub code_page_id: u16,
    pub folder_id: u64,
    pub associated_flag: u8,
}
impl RopCreateMessageRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let code_page_id = cur.take_u16_le()?;
        let folder_id = cur.take_u64_le()?;
        let associated_flag = cur.take_u8()?;
        Ok(Self {
            input_handle_index,
            output_handle_index,
            code_page_id,
            folder_id,
            associated_flag,
        })
    }
}

/// `RopCreateMessage` success response, MS-OXCROPS §2.2.6.2.2:
///   RopId · OutputHandleIndex · ReturnValue(4) · HasMessageId(1)
///   [· MessageId(8) if HasMessageId!=0]
/// The gateway always assigns a MessageId (the JMAP email id's low 64 bits
/// reinterpreted as a reproducible MAPI id), so HasMessageId=1 and the 8-byte
/// id is always present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCreateMessageSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub has_message_id: u8,
    pub message_id: u64,
}
impl RopCreateMessageSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_CREATE_MESSAGE.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.6.2.3: the failure buffer ends at ReturnValue.
        if self.return_value != RopErrorCode::Success {
            return;
        }
        out.push(self.has_message_id);
        if self.has_message_id != 0 {
            out.extend_from_slice(&self.message_id.to_le_bytes());
        }
    }
}

// ---- RopSaveChangesMessage (0x0C) ------------------------------------------

/// `RopSaveChangesMessage` request, MS-OXCROPS §2.2.6.3.1. Body after the
/// 3-byte `RopHeader` is `ResponseHandleIndex(1) · InputHandleIndex(1)
/// · SaveFlags(1)`. The RopHeader's handle_index field here is unused; the
/// body carries both the response and the real input handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSaveChangesMessageRequest {
    pub response_handle_index: u8,
    pub input_handle_index: u8,
    pub save_flags: u8,
}
impl RopSaveChangesMessageRequest {
    /// `header_handle` is the 3-byte RopHeader's handle index (ignored).
    pub fn decode(cur: &mut Buf<'_>, _header_handle: u8) -> Result<Self, DecodeError> {
        let response_handle_index = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let save_flags = cur.take_u8()?;
        Ok(Self {
            response_handle_index,
            input_handle_index,
            save_flags,
        })
    }
}

/// `RopSaveChangesMessage` success response, MS-OXCROPS §2.2.6.3.2:
///   RopId · ResponseHandleIndex · ReturnValue(4) · InputHandleIndex · MessageId(8)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSaveChangesMessageSuccess {
    pub response_handle_index: u8,
    pub return_value: RopErrorCode,
    pub input_handle_index: u8,
    pub message_id: u64,
}
impl RopSaveChangesMessageSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SAVE_CHANGES_MESSAGE.to_u8());
        out.push(self.response_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.6.3.3: the failure buffer ends at ReturnValue. Emitting the
        // success tail (InputHandleIndex + MessageId) on failure makes the
        // client read the next ROP from 9 bytes too late and desynchronises
        // the whole response chain.
        if self.return_value == RopErrorCode::Success {
            out.push(self.input_handle_index);
            out.extend_from_slice(&self.message_id.to_le_bytes());
        }
    }
}

// ---- RopDeleteMessages (0x1E) ----------------------------------------------

/// `RopDeleteMessages` request, MS-OXCROPS §2.2.4.11.1. Body after the 3-byte
/// `RopHeader` is `WantAsynchronous(1) · NotifyNonRead(1) · MessageIdCount(2 LE)
/// · MessageIds[count×8 LE]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopDeleteMessagesRequest {
    pub input_handle_index: u8,
    pub want_asynchronous: u8,
    pub notify_non_read: u8,
    pub message_ids: Vec<u64>,
}
impl RopDeleteMessagesRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let want_asynchronous = cur.take_u8()?;
        let notify_non_read = cur.take_u8()?;
        let count = cur.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut ids = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            ids.push(cur.take_u64_le()?);
        }
        Ok(Self {
            input_handle_index,
            want_asynchronous,
            notify_non_read,
            message_ids: ids,
        })
    }
}

/// `RopDeleteMessages` response, MS-OXCROPS §2.2.4.11.2:
///   RopId · InputHandleIndex · ReturnValue(4) · PartialCompletion(1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopDeleteMessagesResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub partial_completion: u8,
}
impl RopDeleteMessagesResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_DELETE_MESSAGES.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.partial_completion);
    }
}

// ---- Attachment ROPs (0x21 / 0x22 / 0x23 / 0x24 / 0x25 / 0x52) -------------
//
// MS-OXCROPS §2.2.6 — the attachment CRUD/family Outlook enumerates a
// message's attachments through. `RopGetAttachmentTable` (0x21) opens a table
// handle over the message's attachments keyed by `PR_ATTACH_NUM`;
// `RopOpenAttachment` (0x22) opens a per-attachment handle by `PR_ATTACH_NUM`
// the client then streams via `RopOpenStream`+`RopReadStream` on
// `PR_ATTACH_DATA_BIN`, or reads metadata via `RopGetPropertiesSpecific`;
// `RopCreateAttachment` (0x23) starts a NEW attachment handle (the bytes are
// staged via `RopOpenStream`+`RopWriteStream` then committed by
// `RopSaveChangesAttachment` 0x25 to Stalwart); `RopDeleteAttachment` (0x24)
// removes an attachment by `PR_ATTACH_NUM`; `RopGetValidAttachments` (0x52)
// lists the valid `PR_ATTACH_NUM` ids on a message.
//
// Per the dispatcher convention (AGENTS.md), the arm consumes the leading
// `RopId` byte and, depending on header shape, the `LogonId` (3-byte-header
// variants) OR the trailing `LogonId·Input·Output` via `RopHeader4` decode
// (4-byte-header variants); each `*Request::decode` reads only the body
// bytes after that. `GetAttachmentTable` / `OpenAttachment` use a 4-byte
// header; `CreateAttachment` is header-only (4 bytes, no body);
// `DeleteAttachment` uses a 3-byte header + AttachmentID body;
// `SaveChangesAttachment` uses a 4-byte-ish header where the third byte is
// `ResponseHandleIndex` (not `OutputHandleIndex`).

/// `RopGetAttachmentTable` request, MS-OXCROPS §2.2.6.17.1. Body after the
/// `RopHeader4` (`RopId·LogonId·Input·Output`) is a single `TableFlags`
/// byte ([MS-OXCMSG] §2.2.3.17.1). The dispatcher consumed the `RopId`; it
/// calls `RopHeader4::decode_after_ropid` to bind Input/Output, then this
/// helper reads only `TableFlags`. The handle indices are threaded in so the
/// assembled request carries them for the handler and round-trip tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetAttachmentTableRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub table_flags: u8,
}
impl RopGetAttachmentTableRequest {
    pub fn decode_body(
        after_header: &mut Buf<'_>,
        input: u8,
        output: u8,
    ) -> Result<Self, DecodeError> {
        let table_flags = after_header.take_u8()?;
        Ok(Self {
            input_handle_index: input,
            output_handle_index: output,
            table_flags,
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_ATTACHMENT_TABLE.to_u8());
        // LogonId is the caller's concern; encode omits it (used for tests).
        out.push(self.input_handle_index);
        out.push(self.output_handle_index);
        out.push(self.table_flags);
    }
}

/// `RopGetAttachmentTable` response (success OR failure), MS-OXCROPS
/// §2.2.6.17.2 / §2.2.6.17.3: `RopId · OutputHandleIndex · ReturnValue(4)`.
/// The success and failure envelopes are byte-identical; only the
/// `ReturnValue` distinguishes them, so one codec covers both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetAttachmentTableSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopGetAttachmentTableSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_ATTACHMENT_TABLE.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopOpenAttachment` request, MS-OXCROPS §2.2.6.12.1. Body after the
/// `RopHeader4` is `OpenAttachmentFlags(1) · AttachmentID(4 LE)` where
/// `AttachmentID` is the `PR_ATTACH_NUM` ([MS-OXCMSG] §2.2.2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenAttachmentRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub open_attachment_flags: u8,
    pub attachment_id: u32,
}
impl RopOpenAttachmentRequest {
    pub fn decode_body(
        after_header: &mut Buf<'_>,
        input: u8,
        output: u8,
    ) -> Result<Self, DecodeError> {
        let open_attachment_flags = after_header.take_u8()?;
        let attachment_id = after_header.take_u32_le()?;
        Ok(Self {
            input_handle_index: input,
            output_handle_index: output,
            open_attachment_flags,
            attachment_id,
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_OPEN_ATTACHMENT.to_u8());
        out.push(self.input_handle_index);
        out.push(self.output_handle_index);
        out.push(self.open_attachment_flags);
        out.extend_from_slice(&self.attachment_id.to_le_bytes());
    }
}

/// `RopOpenAttachment` response (success OR failure), MS-OXCROPS §2.2.6.12.2:
/// `RopId · OutputHandleIndex · ReturnValue(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenAttachmentSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopOpenAttachmentSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_OPEN_ATTACHMENT.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopCreateAttachment` request, MS-OXCROPS §2.2.6.13.1. The request is
/// header-ONLY: `RopId · LogonId · InputHandleIndex · OutputHandleIndex` —
/// there is NO body. The dispatcher consumed the `RopId`; it reads the
/// remaining `LogonId · Input · Output` via `RopHeader4::decode_after_ropid`,
/// so this struct only carries the resolved indices (no decoder body).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCreateAttachmentRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
}

/// `RopCreateAttachment` success response, MS-OXCROPS §2.2.6.13.2:
/// `RopId · OutputHandleIndex · ReturnValue(4) · AttachmentID(4 LE)`.
/// `AttachmentID` is the new `PR_ATTACH_NUM` the server assigned. The failure
/// envelope (§2.2.6.13.3) is the 6-byte `RopErrorResponse` (no AttachmentID),
/// emitted by the dispatcher for a non-success return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCreateAttachmentSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub attachment_id: u32,
}
impl RopCreateAttachmentSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_CREATE_ATTACHMENT.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.6.13.3: the failure buffer ends at ReturnValue (no AttachmentID).
        if self.return_value != RopErrorCode::Success {
            return;
        }
        out.extend_from_slice(&self.attachment_id.to_le_bytes());
    }
}

/// `RopDeleteAttachment` request, MS-OXCROPS §2.2.6.14.1. Wire after the
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1) · AttachmentID(4 LE)`.
/// The dispatcher consumed the `RopId`; it consumes `LogonId` itself, so this
/// decoder reads `InputHandleIndex · AttachmentID`. The response uses
/// `InputHandleIndex` (no output handle is created).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopDeleteAttachmentRequest {
    pub input_handle_index: u8,
    pub attachment_id: u32,
}
impl RopDeleteAttachmentRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let attachment_id = cur.take_u32_le()?;
        Ok(Self {
            input_handle_index,
            attachment_id,
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_DELETE_ATTACHMENT.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.attachment_id.to_le_bytes());
    }
}

/// `RopDeleteAttachment` response, MS-OXCROPS §2.2.6.14.2:
/// `RopId · InputHandleIndex · ReturnValue(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopDeleteAttachmentResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopDeleteAttachmentResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_DELETE_ATTACHMENT.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopSaveChangesAttachment` request, MS-OXCROPS §2.2.6.15.1. Wire after the
/// `RopId` byte is `LogonId(1) · ResponseHandleIndex(1) · InputHandleIndex(1)
/// · SaveFlags(1)`. The dispatcher consumed the `RopId` and `LogonId`, so this
/// decoder reads `ResponseHandleIndex · InputHandleIndex · SaveFlags`.
/// `ResponseHandleIndex` is the handle index echoed in the response (NOT an
/// output-table slot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSaveChangesAttachmentRequest {
    pub response_handle_index: u8,
    pub input_handle_index: u8,
    pub save_flags: u8,
}
impl RopSaveChangesAttachmentRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let response_handle_index = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let save_flags = cur.take_u8()?;
        Ok(Self {
            response_handle_index,
            input_handle_index,
            save_flags,
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SAVE_CHANGES_ATTACHMENT.to_u8());
        out.push(self.response_handle_index);
        out.push(self.input_handle_index);
        out.push(self.save_flags);
    }
}

/// `RopSaveChangesAttachment` response, MS-OXCROPS §2.2.6.15.2:
/// `RopId · ResponseHandleIndex · ReturnValue(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSaveChangesAttachmentResponse {
    pub response_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopSaveChangesAttachmentResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SAVE_CHANGES_ATTACHMENT.to_u8());
        out.push(self.response_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopGetValidAttachments` request, MS-OXCROPS §2.2.6.18.1. Wire after the
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1)`. The dispatcher consumed
/// the `RopId` and `LogonId`, so this decoder reads `InputHandleIndex`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetValidAttachmentsRequest {
    pub input_handle_index: u8,
}
impl RopGetValidAttachmentsRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        Ok(Self { input_handle_index })
    }
}

/// `RopGetValidAttachments` success response, MS-OXCROPS §2.2.6.18.2:
/// `RopId · InputHandleIndex · ReturnValue(4) · AttachmentIdCount(2 LE)
/// · AttachmentIdArray(count×4 LE)`. The failure envelope (§2.2.6.18.3) is the
/// 6-byte `RopErrorResponse` (no count/array); the dispatcher emits that for
/// a non-success return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetValidAttachmentsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub attachment_ids: Vec<u32>,
}
impl RopGetValidAttachmentsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_VALID_ATTACHMENTS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        let count = u16::try_from(self.attachment_ids.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for id in &self.attachment_ids[..usize::from(count)] {
            out.extend_from_slice(&id.to_le_bytes());
        }
    }
}

// ---- RopMoveCopyMessages (0x33) ----------------------------------------------

/// `RopMoveCopyMessages` request, MS-OXCROPS §2.2.4.6.1. Wire after the
/// RopId byte is `LogonId(1) · SourceHandleIndex(1) · DestHandleIndex(1)
/// · MessageIdCount(2 LE) · MessageIds[count×8 LE] · WantAsynchronous(1)
/// · WantCopy(1)`. The dispatcher consumes the leading RopId byte before
/// entering the arm, so `decode_after_ropid` reads only the trailing bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopMoveCopyMessagesRequest {
    pub source_handle_index: u8,
    pub dest_handle_index: u8,
    pub message_ids: Vec<u64>,
    pub want_asynchronous: u8,
    pub want_copy: u8,
}
impl RopMoveCopyMessagesRequest {
    /// Decode the body after the dispatcher has consumed the leading RopId
    /// byte (and the LogonId byte). Caller passes `_logon` for symmetry.
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let source_handle_index = cur.take_u8()?;
        let dest_handle_index = cur.take_u8()?;
        let count = cur.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut message_ids = Vec::with_capacity(count_us);
        for _ in 0..count_us {
            message_ids.push(cur.take_u64_le()?);
        }
        let want_asynchronous = cur.take_u8()?;
        let want_copy = cur.take_u8()?;
        Ok(Self {
            source_handle_index,
            dest_handle_index,
            message_ids,
            want_asynchronous,
            want_copy,
        })
    }
}

/// `RopMoveCopyMessages` response, MS-OXCROPS §2.2.4.6.2:
///   RopId · SourceHandleIndex · ReturnValue(4) · PartialCompletion(1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopMoveCopyMessagesResponse {
    pub source_handle_index: u8,
    pub return_value: RopErrorCode,
    pub partial_completion: u8,
}
impl RopMoveCopyMessagesResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_MOVE_COPY_MESSAGES.to_u8());
        out.push(self.source_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.partial_completion);
    }
}

// ---- RopSubmitMessage (0x32) ------------------------------------------------

/// `RopSubmitMessage` request, MS-OXCROPS §2.2.7.1.1. Wire after the RopId
/// byte is `LogonId(1) · InputHandleIndex(1) · SubmitFlags(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSubmitMessageRequest {
    pub input_handle_index: u8,
    pub submit_flags: u8,
}
impl RopSubmitMessageRequest {
    /// Decode the body after the dispatcher has consumed the leading RopId
    /// byte (and the LogonId byte).
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let submit_flags = cur.take_u8()?;
        Ok(Self {
            input_handle_index,
            submit_flags,
        })
    }
}

/// `RopSubmitMessage` response, MS-OXCROPS §2.2.7.1.2:
///   RopId · InputHandleIndex · ReturnValue(4)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSubmitMessageResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopSubmitMessageResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SUBMIT_MESSAGE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

// ---- RopTransportSend (0x4A) ------------------------------------------------

/// `RopTransportSend` request, MS-OXCROPS §2.2.7.6.1. Wire after the RopId
/// byte is `LogonId(1) · InputHandleIndex(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopTransportSendRequest {
    pub input_handle_index: u8,
}
impl RopTransportSendRequest {
    /// Decode the body after the dispatcher has consumed the leading RopId
    /// byte (and the LogonId byte).
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        Ok(Self { input_handle_index })
    }
}

/// `RopTransportSend` success response, MS-OXCROPS §2.2.7.6.2:
///   RopId · InputHandleIndex · ReturnValue(4) · NoPropertiesReturned(1)
///   · PropertyValueCount(2 LE) · PropertyValues(variable)
/// The gateway returns no transport properties (the message itself, once
/// submitted, is the property set), so `NoPropertiesReturned = 1` and the
/// count is zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopTransportSendSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub no_properties_returned: u8,
    pub property_value_count: u16,
}
impl RopTransportSendSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_TRANSPORT_SEND.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.no_properties_returned);
        out.extend_from_slice(&self.property_value_count.to_le_bytes());
    }
}

/// `RopTransportSend` failure response, MS-OXCROPS §2.2.7.6.3:
///   RopId · InputHandleIndex · ReturnValue(4)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopTransportSendFailure {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopTransportSendFailure {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_TRANSPORT_SEND.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

// ---- RopGetMessageStatus (0x1F) / RopSetMessageStatus (0x20) ----------------

/// `RopGetMessageStatus` request, MS-OXCROPS §2.2.6.9.1. Body after the
/// 3-byte `RopHeader` is `MessageId(8 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetMessageStatusRequest {
    pub input_handle_index: u8,
    pub message_id: u64,
}
impl RopGetMessageStatusRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let message_id = cur.take_u64_le()?;
        Ok(Self {
            input_handle_index,
            message_id,
        })
    }
}

/// `RopGetMessageStatus` success response (MS-OXCROPS §2.2.6.9.2):
/// `RopId(0x1F) · InputHandleIndex · ReturnValue(4) · MessageStatusFlags(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetMessageStatusSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub message_status_flags: u32,
}
impl RopGetMessageStatusSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_MESSAGE_STATUS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.message_status_flags.to_le_bytes());
    }
}

/// `RopSetMessageStatus` success response (MS-OXCROPS §2.2.6.8.2):
/// `RopId(0x20) · InputHandleIndex · ReturnValue(4) · MessageStatusFlags(4)`.
/// This carries `MessageStatusFlags` (the `RopHandleAckSuccess` envelope stops
/// after `ReturnValue` and would leave the ROP-chain cursor 4 bytes short).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSetMessageStatusSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub message_status_flags: u32,
}
impl RopSetMessageStatusSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SET_MESSAGE_STATUS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.message_status_flags.to_le_bytes());
    }
}

// ---- RopRegisterNotification (0x29) / RopNotify (0x2A) --------------------

/// `RopRegisterNotification` request, MS-OXCROPS §2.2.14.1.1. Body after the
/// 4-byte `RopHeader4` is `NotificationTypes(2 LE) · [Reserved(1) if
/// Extended flag set] · WantWholeStore(1) · [FolderId(8) · MessageId(8) if
/// WantWholeStore==0]`. The gateway buffers only the headers required to
/// echo a deterministic `RopRegisterNotification` response; subscription
/// delivery via `RopNotify`/`NotificationWait` is populated in phase 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopRegisterNotificationRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub notification_types: u16,
    pub extended_reserved: Option<u8>,
    pub want_whole_store: u8,
    pub folder_id: Option<u64>,
    pub message_id: Option<u64>,
}
impl RopRegisterNotificationRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let notification_types = cur.take_u16_le()?;
        let extended_reserved = if notification_types & 0x0400 != 0 {
            Some(cur.take_u8()?)
        } else {
            None
        };
        let want_whole_store = cur.take_u8()?;
        let (folder_id, message_id) = if want_whole_store == 0 {
            (Some(cur.take_u64_le()?), Some(cur.take_u64_le()?))
        } else {
            (None, None)
        };
        Ok(Self {
            input_handle_index,
            output_handle_index,
            notification_types,
            extended_reserved,
            want_whole_store,
            folder_id,
            message_id,
        })
    }
}

/// `RopRegisterNotification` response, MS-OXCROPS §2.2.14.1.2:
///   RopId · OutputHandleIndex · ReturnValue(4)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopRegisterNotificationResponse {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
}
impl RopRegisterNotificationResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_REGISTER_NOTIFICATION.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopNotify` response, MS-OXCROPS §2.2.14.2.1:
///   RopId(1) · NotificationHandle(4 LE) · ReturnValue(4 LE) · LogonId(1) ·
///   NotificationData (variable)
///
/// `NotificationHandle` is a 4-byte Server object handle (per §2.2.14.2.1) that
/// identifies which `RopRegisterNotification` subscription the event pertains
/// to — the gateway emits the subscription's `OutputHandleIndex` zero-extended
/// to 32 bits, matching the index the client installed and associates with the
/// notification Server object.
///
/// `NotificationData` is encoded by [`NotificationData::encode`] per
/// MS-OXCNOTIF §2.2.1.4.1.2 (NotificationFlags + the conditional Folder/Message
/// id fields for the matching event class). The gateway forwards the event
/// classes the shared notification feed raises (NewMail, ObjectCreated,
/// ObjectModified, ObjectDeleted, ObjectMoved, ObjectCopied); the TableModified
/// and SearchCompleted classes carry no payload here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopNotifyResponse {
    /// 4-byte server notification handle (the subscription's output handle
    /// index, zero-extended).
    pub notification_handle: u32,
    /// The `LogonId` the client associated with this notification registration.
    pub logon_id: u8,
    /// Pre-encoded `NotificationData` bytes (built via `NotificationData`).
    pub notification_data: Vec<u8>,
}
impl RopNotifyResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_NOTIFY.to_u8());
        out.extend_from_slice(&self.notification_handle.to_le_bytes());
        out.extend_from_slice(&RopErrorCode::Success.to_u32().to_le_bytes());
        out.push(self.logon_id);
        out.extend_from_slice(&self.notification_data);
    }
}

/// `RopPending` response, MS-OXCROPS §2.2.14.3.1: `RopId(1) · SessionIndex(2 LE)`.
/// The server emits this after a batch of `RopNotify` responses when further
/// notification events remain queued on the session, signalling the client to
/// issue another `Execute` to drain them (MS-OXCROPS §3.1.5.1.3). The gateway
/// carries the SubscriptionManager's `SessionIndex` — OutlookAndroid/Windows
/// clients ignore the value when there is a single active session, but the
/// field MUST be present and the canonical value 0 is used when a session
/// cannot be uniquely identified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopPendingResponse {
    pub session_index: u16,
}
impl RopPendingResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_PENDING.to_u8());
        out.extend_from_slice(&self.session_index.to_le_bytes());
    }
}

/// A `NotificationData` structure, MS-OXCNOTIF §2.2.1.4.1.2. The gateway
/// raises only the six object-level event classes the shared notification feed
/// broadcasts (NewMail / ObjectCreated / ObjectModified / ObjectDeleted /
/// ObjectMoved / ObjectCopied); table-modified and search-completed events are
/// not produced on the in-container notify path, so their (more elaborate)
/// layouts are intentionally omitted — every notification a `RopNotify` carries
/// here is one of these six object events and the codec covers them in full.
///
/// Wire layout (object event; bit 0x8000 `M` set for a message, cleared for a
/// folder event):
///   NotificationFlags(2 LE) [· TableEventType(2) — N/A]
///   · FolderId(8 LE)
///   · MessageId(8 LE)         — when 0x8000 M set (message event)
///   · ParentFolderId(8 LE)    — when type ∈ {Created, Deleted, Moved, Copied}
///                                AND (search-folder message OR folder event)
///   · OldFolderId(8 LE)        — when type ∈ {Moved, Copied}
///   · OldMessageId(8 LE)       — when type ∈ {Moved, Copied} AND 0x8000 M set
///   · OldParentFolderId(8 LE)  — when type ∈ {Moved, Copied} AND 0x8000 M clear
///
/// The folder/message ids carried here are the MAPI 64-bit row ids derived from
/// the broadcast event's `folder_id`/`item_id` strings via `store::folder_id_from_backend`
/// / `store::message_id_from_jmap`. When the broadcast event carries only a
/// string id (no row id known), the field is encoded as 0 (a sentinel Outlook
/// tolerates — the event still fires, the client then re-resolves the item by
/// re-querying the folder via the table ROPs).
#[derive(Debug, Clone)]
pub struct NotificationData {
    /// The MAPI `NotificationFlags` low-12-bit event-type bit (one of the
    /// `NT_*` constants) which MUST also carry bit `0x8000` set when the event
    /// is on a message (which it always is for mail/calendar/contact item
    /// events raised from the gateway's own event feed).
    pub notification_flags: u16,
    /// The Folder ID of the folder the event applies to (or the destination
    /// folder for Moved/Copied). Stored as the broadcast `folder_id` resolved
    /// to a 64-bit MAPI row id.
    pub folder_id: u64,
    /// The Message ID of the item the event applies to (or the destination
    /// item for Moved/Copied). 0 for a folder-only event.
    pub message_id: u64,
    /// The parent folder id, sent for ObjectCreated/ObjectDeleted when the
    /// event is on a folder (bit 0x8000 clear). `None` to omit.
    pub parent_folder_id: Option<u64>,
    /// The old Folder ID, sent for ObjectMoved/ObjectCopied. `None` to omit.
    pub old_folder_id: Option<u64>,
    /// The old Message ID, sent for ObjectMoved/ObjectCopied when bit 0x8000 is
    /// set. `None` to omit.
    pub old_message_id: Option<u64>,
    /// The old parent Folder ID, sent for ObjectMoved/ObjectCopied when bit
    /// 0x8000 is clear. `None` to omit.
    pub old_parent_folder_id: Option<u64>,
}

impl NotificationData {
    /// Serialise the `NotificationData` into `out` per MS-OXCNOTIF §2.2.1.4.1.2.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.notification_flags.to_le_bytes());
        out.extend_from_slice(&self.folder_id.to_le_bytes());
        // MessageId is sent only when bit 0x8000 (M = message event) is set.
        if self.notification_flags & 0x8000 != 0 {
            out.extend_from_slice(&self.message_id.to_le_bytes());
        }
        // ParentFolderId: present for ObjectCreated(0x0004)/ObjectDeleted(0x0008)/
        // ObjectMoved(0x0020)/ObjectCopied(0x0040) when the event is a folder event
        // (bit 0x8000 clear) OR a search-folder message event (bit 0x4000 set).
        // The conditional-availability rules (§2.2.1.4.1.2) require the field be
        // emitted in both those cases so the client's parser stays aligned; a
        // `None` value is encoded as the sentinel `0`.
        let ty = self.notification_flags & 0x0FFF;
        let wants_parent = matches!(ty, 0x0004 | 0x0008 | 0x0020 | 0x0040)
            && (self.notification_flags & 0x4000 != 0 || self.notification_flags & 0x8000 == 0);
        if wants_parent {
            out.extend_from_slice(&self.parent_folder_id.unwrap_or(0).to_le_bytes());
        }
        // Old* fields: ObjectMoved(0x0020)/ObjectCopied(0x0040). These are
        // MANDATORY on the wire for both event types (the client decodes them by
        // position, not by an Option presence flag), so the field is ALWAYS
        // emitted and a `None` caller value is encoded as the sentinel `0`.
        // OldMessageId requires the message-event bit (0x8000); OldParentFolderId
        // requires a folder event (0x8000 clear). The two are mutually exclusive
        // (a single NotificationData is either a message or folder event), so
        // exactly one Old*MessageId-or-OldParentFolderId byte follows OldFolderId.
        if matches!(ty, 0x0020 | 0x0040) {
            out.extend_from_slice(&self.old_folder_id.unwrap_or(0).to_le_bytes());
            if self.notification_flags & 0x8000 != 0 {
                out.extend_from_slice(&self.old_message_id.unwrap_or(0).to_le_bytes());
            } else {
                out.extend_from_slice(&self.old_parent_folder_id.unwrap_or(0).to_le_bytes());
            }
        }
    }
}

// ---- RopSetColumns / RopGetStatus success encoders -------------------------

/// `RopSetColumns` success response, MS-OXCROPS §2.2.5.1.2:
///   RopId · InputHandleIndex · ReturnValue(4) · TableStatus(1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSetColumnsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub table_status: u8,
}
impl RopSetColumnsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SET_COLUMNS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.table_status);
    }
}

/// `RopGetStatus` success response, MS-OXCROPS §2.2.5.6.2:
///   RopId · InputHandleIndex · ReturnValue(4) · TableStatus(1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetStatusSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub table_status: u8,
}
impl RopGetStatusSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_STATUS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.table_status);
    }
}

// ---- GetProperties success response shared by GetPropertiesSpecific/All -----

/// `RopGetPropertiesSpecific`/`RopGetPropertiesAll` success response,
/// MS-OXCROPS §2.2.8.3.2 / §2.2.8.4.2: `RopId · InputHandleIndex
/// · ReturnValue(4) · RowData(PropertyRow)`. The row is a StandardPropertyRow
/// (Flag=0) followed by the PropertyValue bytes for each requested tag, in
/// request order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetPropertiesSuccess {
    pub rop_id: RopId,
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    /// Pre-serialized PropertyRow ValueArray for the requested tags (a
    /// StandardPropertyRow or FlaggedPropertyRow body, per `row_flag`).
    pub row_data: Vec<u8>,
    /// PropertyRow flag: 0x00 for a StandardPropertyRow, 0x01 when
    /// `row_data` is a FlaggedPropertyRow ([MS-OXCDATA] §2.8.1.2).
    pub row_flag: u8,
}
impl RopGetPropertiesSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.row_flag);
        out.extend_from_slice(&self.row_data);
    }
}

/// `RopGetPropertiesAll` success response, MS-OXCROPS §2.2.8.4.2:
///   `RopId(0x08) · InputHandleIndex · ReturnValue(4) · PropertyValueCount(2)
///    · PropertyValues(variable)`.
/// Unlike `RopGetPropertiesSpecific` (§2.2.8.3.2) which returns a
/// `StandardPropertyRow` (untagged, order implied by the request), this ROP
/// returns a `PropertyValueArray` of tagged entries because the client did not
/// enumerate the requested tags. Each `PropertyValues` element is a
/// `TaggedPropertyValue` (MS-OXCDATA §2.11.4), serialised in ROP-buffer form
/// (count-prefixed strings), matching the `RopSetProperties` request encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetPropertiesAllSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    /// Number of `TaggedPropertyValue` structures in `property_values`.
    pub property_value_count: u16,
    /// Pre-serialised concatenation of `TaggedPropertyValue` structures
    /// (`PropertyTag(4)` + count-prefixed `PropertyValue`).
    pub property_values: Vec<u8>,
}
impl RopGetPropertiesAllSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_PROPERTIES_ALL.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.property_value_count.to_le_bytes());
        out.extend_from_slice(&self.property_values);
    }
}

// ---- RopSetProperties (0x0A) / RopDeleteProperties (0x0B) -------------------
//
// The two general property-write ROPs (MS-OXCROPS 2.2.8.6 / 2.2.8.8) bridge
// Outlook's compose/edit flow - subject, body, importance, follow-up flags,
// categories - to the JMAP backend. The success/failure envelopes share the
// common RopId + InputHandleIndex + ReturnValue shape; the success body
// carries a PropertyProblemCount + PropertyProblems array (MS-OXCDATA 2.7)
// the gateway emits empty (count=0) on a clean apply.

/// Thin re-export of MS-OXCDATA 2.7 PropertyProblem so the codec layer and
/// the handler share a single definition for the per-property failure block
/// returned by SetProperties / DeleteProperties / CopyTo.
pub use crate::mapi::data::PropertyProblem as RopPropertyProblem;

/// Typical client-supplied property-array length; used only as a capacity
/// hint so the rental `Vec` does not start at 0 for the common small case.
/// The decoding still honours the wire count up to each `MAX_*` bound.
const TYPICAL_PROPERTY_COUNT: usize = 32;

/// RopSetProperties request, MS-OXCROPS 2.2.8.6.1. Body after the 3-byte
/// RopHeader (RopId + LogonId + InputHandleIndex) is
/// PropertyValueSize(2 LE) + PropertyValueCount(2 LE) + PropertyValues.
/// PropertyValues is an array of TaggedPropertyValue (2.11.4) and occupies
/// exactly PropertyValueSize - 2 bytes; the decoder fails closed
/// (ExcessLength) when the decoded entries do not land on that boundary,
/// so a malformed MV or opaque-typed entry cannot desynchronise the
/// ROP-chain cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct RopSetPropertiesRequest {
    pub input_handle_index: u8,
    pub property_values: Vec<TaggedPropertyValue>,
}

impl RopSetPropertiesRequest {
    /// Maximum number of tagged property values a single RopSetProperties may
    /// carry. Outlook compose forms send a small set (subject/body/flags);
    /// the cap resists a pathological client that overruns the wire count.
    pub const MAX_VALUES: usize = 1024;

    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let property_value_size = cur.take_u16_le()?;
        let property_value_count = cur.take_u16_le()?;
        let count_us = usize::from(property_value_count);
        if count_us > Self::MAX_VALUES {
            return Err(DecodeError::ExcessLength);
        }
        // PropertyValueSize counts the bytes of the count field PLUS the
        // property-values payload; bounds-check it against the remaining
        // buffer and require at least the 2-byte count field.
        let size = usize::from(property_value_size);
        if size < 2 {
            return Err(DecodeError::ExcessLength);
        }
        let payload = size.checked_sub(2).ok_or(DecodeError::ExcessLength)?;
        if cur.remaining() < payload {
            return Err(DecodeError::Insufficient);
        }
        // Decode the count-prefixed payload from a bounded sub-cursor so the
        // outer chain cursor lands exactly at the next ROP even if an entry
        // was decoded opaquely.
        let payload_bytes = cur.take_bytes(payload)?;
        let mut sub = Buf::new(payload_bytes);
        let mut values = Vec::with_capacity(count_us.min(TYPICAL_PROPERTY_COUNT));
        for _ in 0..count_us {
            // `TaggedPropertyValue::decode` always consumes the 4-byte
            // PropertyTag first, so the cursor advances by at least 4 here —
            // a per-entry zero-advance check is therefore unreachable and is
            // not performed. The real integrity control is the trailing
            // `sub.remaining() != 0` bound below, which rejects any entry an
            // unknown variable-length type left misaligned (coderabbit #20).
            let tv = TaggedPropertyValue::decode(&mut sub)?;
            values.push(tv);
        }
        if sub.remaining() != 0 {
            // The declared PropertyValueSize disagrees with the entries the
            // client wrote; refuse rather than desyncing the chain.
            return Err(DecodeError::ExcessLength);
        }
        Ok(Self {
            input_handle_index: 0,
            property_values: values,
        })
    }
}

/// Shared success/failure envelope for the property-write ROPs
/// (2.2.8.6.2 / 2.2.8.8.2 / 2.2.8.12.2): RopId + HandleIndex +
/// ReturnValue(4) + PropertyProblemCount(2 LE) + PropertyProblems. On a
/// clean apply the problem array is empty (count=0). A non-success
/// ReturnValue is emitted via the 6-byte failure envelope (no problem
/// array), per 2.2.8.6.3 / 2.2.8.8.3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopPropertyWriteSuccess {
    pub rop_id: RopId,
    pub handle_index: u8,
    pub return_value: RopErrorCode,
    pub problems: Vec<PropertyProblem>,
}

impl RopPropertyWriteSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // On a non-success ReturnValue the spec mandates the 6-byte failure
        // envelope (RopId + HandleIndex + ReturnValue, 2.2.8.6.3 / 2.2.8.8.3
        // / 2.2.8.12.4): NO PropertyProblemCount or PropertyProblems. The
        // prior impl always wrote a (zero-filled) problem array, which
        // corrupts the chain cursor on failure because the client reads the
        // next ROP from the wrong offset (qodo #2, cubic #25, coderabbit #10).
        if self.return_value == RopErrorCode::Success {
            let count = u16::try_from(self.problems.len()).unwrap_or(u16::MAX);
            out.extend_from_slice(&count.to_le_bytes());
            for p in &self.problems {
                p.encode(out);
            }
        }
    }
}

/// RopDeleteProperties request, MS-OXCROPS 2.2.8.8.1. Body after the
/// 3-byte RopHeader is PropertyTagCount(2 LE) + PropertyTags[count].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopDeletePropertiesRequest {
    pub input_handle_index: u8,
    pub property_tags: Vec<PropertyTag>,
}

impl RopDeletePropertiesRequest {
    pub const MAX_TAGS: usize = 1024;

    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let count = cur.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > Self::MAX_TAGS {
            return Err(DecodeError::ExcessLength);
        }
        let mut tags = Vec::with_capacity(count_us.min(TYPICAL_PROPERTY_COUNT));
        for _ in 0..count_us {
            tags.push(PropertyTag::decode(cur)?);
        }
        Ok(Self {
            input_handle_index: 0,
            property_tags: tags,
        })
    }
}

// ---- RopCopyTo (0x39) -------------------------------------------------------

/// RopCopyTo request, MS-OXCROPS 2.2.8.12.1. The dispatcher consumes the
/// leading RopId and LogonId bytes; this decoder reads the two handle
/// indices first (SourceHandleIndex, DestHandleIndex), then the body
/// WantAsynchronous(1) + WantSubObjects(1) + CopyFlags(1)
/// + ExcludedTagCount(2 LE) + ExcludedTags[count].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopCopyToRequest {
    pub source_handle_index: u8,
    pub dest_handle_index: u8,
    pub want_asynchronous: u8,
    pub want_sub_objects: u8,
    pub copy_flags: u8,
    pub excluded_tags: Vec<PropertyTag>,
}

impl RopCopyToRequest {
    pub const MAX_EXCLUDED_TAGS: usize = 1024;

    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let source_handle_index = cur.take_u8()?;
        let dest_handle_index = cur.take_u8()?;
        let want_asynchronous = cur.take_u8()?;
        let want_sub_objects = cur.take_u8()?;
        let copy_flags = cur.take_u8()?;
        let count = cur.take_u16_le()?;
        let count_us = usize::from(count);
        if count_us > Self::MAX_EXCLUDED_TAGS {
            return Err(DecodeError::ExcessLength);
        }
        let mut excluded_tags = Vec::with_capacity(count_us.min(TYPICAL_PROPERTY_COUNT));
        for _ in 0..count_us {
            excluded_tags.push(PropertyTag::decode(cur)?);
        }
        Ok(Self {
            source_handle_index,
            dest_handle_index,
            want_asynchronous,
            want_sub_objects,
            copy_flags,
            excluded_tags,
        })
    }
}

/// RopCopyTo success response, MS-OXCROPS 2.2.8.12.2:
/// `RopId`, `SourceHandleIndex`, `ReturnValue(4)`, `PropertyProblemCount(2)`,
/// and `PropertyProblems` (variable). The null-destination failure
/// (2.2.8.12.3, code 0x00000503) and the generic failure (2.2.8.12.4) are
/// emitted as a plain `RopErrorResponse` by the dispatcher; the clean path
/// uses this envelope with an empty problem array.
pub type RopCopyToSuccess = RopPropertyWriteSuccess;

// ---- Stream ROPs (0x2B / 0x2C / 0x2D / 0x2E / 0x2F / 0x5D / 0x5E) -----------
//
// MS-OXCROPS §2.2.9 — the stream-access ROPs Outlook uses to fetch PR_BODY /
// PR_BODY_HTML / PR_RTF_COMPRESSED (MS-OXBBODY) and the message/attachment
// binary blobs (MS-OXCMSG §3.x). A stream is a server-side handle installed at
// a client-chosen output index by `RopOpenStream`; the dispatcher resolves the
// requested property tag against the owning message/folder handle and caches
// the rendered bytes on the [`crate::mapi::session::Handle::Stream`] entry.
// `RopReadStream` paginates from the stream's seek cursor, advancing it past
// the bytes returned; `RopSeekStream` repositions the cursor; `RopSetStreamSize`
// truncates/extends the buffered bytes; `RopWriteStream` appends/replaces a span
// (the draft body write path); `RopGetStreamSize` reports the current length;
// `RopCommitStream` is a no-op against JMAP — the gateway buffers writes in the
// stream and flushes them at `RopSaveChangesMessage` time, so a commit simply
// acknowledges the pending state.

/// Sentinel value carried in `RopReadStream`'s 2-byte `ByteCount` field to
/// request the extended 4-byte `MaximumByteCount` maximum (MS-OXCROPS
/// §2.2.9.2.1, footnote 9). The server returns up to `MaximumByteCount` (or
/// `ByteCount` when the field is any other value).
pub const READ_STREAM_EXTENDED_BYTECOUNT: u16 = 0xBABE;

/// `RopOpenStream` request, MS-OXCROPS 2.2.9.1.1. Wire after the leading
/// `RopId` byte is `LogonId(1)`, `InputHandleIndex(1)`, `OutputHandleIndex(1)`,
/// `PropertyTag(4)`, `OpenModeFlags(1)`: a 4-byte `RopHeader4` body
/// (LogonId, Input, Output) followed by the open-mode flag. Per the dispatcher
/// convention (AGENTS.md), the handler consumes the LogonId, InputHandleIndex
/// and OutputHandleIndex via `RopHeader4::decode_after_ropid`, and only the body
/// fields (`PropertyTag` + `OpenModeFlags`) are decoded here, so the codec
/// never re-takes dispatcher-owned header bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenStreamRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    /// Tag identifying the property to stream (`PR_BODY`, `PR_BODY_HTML`,
    /// `PR_RTF_COMPRESSED`, `PR_ATTACH_DATA_BIN`, ...). Type-first wire order
    /// per MS-OXCDATA 2.9.
    pub property_tag: PropertyTag,
    pub open_mode_flags: u8,
}

impl RopOpenStreamRequest {
    /// Decode the body (`PropertyTag(4) + OpenModeFlags(1)`) after the
    /// dispatcher has consumed the leading `RopId` and the `RopHeader4`
    /// (`LogonId-InputHandleIndex-OutputHandleIndex`). The consumed handle
    /// indices are threaded in so the assembled request still carries them
    /// for the handler and the round-trip tests.
    pub fn decode_body(
        cur: &mut Buf<'_>,
        input_handle_index: u8,
        output_handle_index: u8,
    ) -> Result<Self, DecodeError> {
        let property_tag = PropertyTag::decode(cur)?;
        let open_mode_flags = cur.take_u8()?;
        Ok(Self {
            input_handle_index,
            output_handle_index,
            property_tag,
            open_mode_flags,
        })
    }
}

/// `RopOpenStream` success response, MS-OXCROPS §2.2.9.1.2:
///   `RopId · OutputHandleIndex · ReturnValue(4) · StreamSize(4 LE)`
/// The `StreamSize` is the current size of the stream in bytes. The failure
/// response (§2.2.9.1.3) is the 6-byte `RopErrorResponse` envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopOpenStreamSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub stream_size: u32,
}

impl RopOpenStreamSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_OPEN_STREAM.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // On a non-success ReturnValue the spec mandates the 6-byte failure
        // envelope (RopId + HandleIndex + ReturnValue, 2.2.9.1.3): NO
        // StreamSize. Emitting it corrupts the chain cursor on failure.
        if self.return_value == RopErrorCode::Success {
            out.extend_from_slice(&self.stream_size.to_le_bytes());
        }
    }
}

/// `RopReadStream` request, MS-OXCROPS §2.2.9.2.1. Wire after the leading
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1) · ByteCount(2 LE)
/// · [MaximumByteCount(4 LE) if ByteCount == 0xBABE]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopReadStreamRequest {
    pub input_handle_index: u8,
    /// Maximum number of bytes the client is willing to receive this round.
    /// When `ByteCount == 0xBABE`, the real maximum lives in
    /// `maximum_byte_count`; otherwise this is the maximum directly.
    pub byte_count: u16,
    pub maximum_byte_count: Option<u32>,
}

impl RopReadStreamRequest {
    /// Decode the body after the dispatcher has consumed the leading RopId
    /// and LogonId bytes — i.e. it reads only `InputHandleIndex(1) +
    /// ByteCount(2) + (optional) MaximumByteCount(4)`.
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let byte_count = cur.take_u16_le()?;
        let maximum_byte_count = if byte_count == READ_STREAM_EXTENDED_BYTECOUNT {
            Some(cur.take_u32_le()?)
        } else {
            None
        };
        Ok(Self {
            input_handle_index,
            byte_count,
            maximum_byte_count,
        })
    }

    /// The effective maximum the handler should honour, capped at the documented
    /// 2 GiB ceiling so a malicious `MaximumByteCount` above `i32::MAX` becomes
    /// `InvalidParameter` rather than a saturated silent truncation (spec: if
    /// `MaximumByteCount > 0x80000000` the RPC SHOULD fail with `0x000004B6`).
    pub fn max_bytes(&self) -> Result<u32, DecodeError> {
        let raw = match self.maximum_byte_count {
            Some(m) => m,
            None => u32::from(self.byte_count),
        };
        if raw > 0x8000_0000 {
            return Err(DecodeError::InvalidValue);
        }
        Ok(raw)
    }
}

/// `RopReadStream` response, MS-OXCROPS §2.2.9.2.2:
///   `RopId · InputHandleIndex · ReturnValue(4) · DataSize(2 LE) · Data(variable)`
/// `DataSize` is the number of bytes actually returned (≤ the request's max).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopReadStreamSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub data: Vec<u8>,
}

impl RopReadStreamSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_READ_STREAM.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // On a non-success ReturnValue (2.2.9.2.3) the response is the 6-byte
        // failure envelope: NO DataSize/Data. The handler caps the chunk at
        // u16::MAX so this truncation is a defence-in-depth guard only; on the
        // success path the data fits a 2-byte DataSize by construction.
        if self.return_value != RopErrorCode::Success {
            return;
        }
        let data_size = u16::try_from(self.data.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&data_size.to_le_bytes());
        out.extend_from_slice(&self.data[..usize::from(data_size)]);
    }
}

/// `RopWriteStream` request, MS-OXCROPS §2.2.9.3.1. Wire after the leading
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1) · DataSize(2 LE)
/// · Data(DataSize bytes)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopWriteStreamRequest {
    pub input_handle_index: u8,
    pub data: Vec<u8>,
}

impl RopWriteStreamRequest {
    /// Decode the body after the dispatcher has consumed the leading RopId
    /// and LogonId bytes. `DataSize` (a 2-byte count, so <= 65535) is bounds
    /// checked against the remaining buffer by `take_bytes`; a count the
    /// client declares but does not supply yields `Insufficient`.
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let data_size = usize::from(cur.take_u16_le()?);
        let data = cur.take_bytes(data_size)?.to_vec();
        Ok(Self {
            input_handle_index,
            data,
        })
    }
}

/// `RopWriteStream` response, MS-OXCROPS §2.2.9.3.2:
///   `RopId · InputHandleIndex · ReturnValue(4) · WrittenSize(2 LE)`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopWriteStreamSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub written_size: u16,
}

impl RopWriteStreamSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        self.encode_with_id(out, RopId::ROP_WRITE_STREAM);
    }

    /// Encode with an explicit ROP id: `RopWriteAndCommitStream` (0x90) reuses
    /// this exact response shape ([MS-OXCROPS] §2.2.9.12.2).
    pub fn encode_with_id(&self, out: &mut Vec<u8>, rop_id: RopId) {
        out.push(rop_id.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // On a non-success ReturnValue (2.2.9.3.3) the response is the 6-byte
        // failure envelope: NO WrittenSize.
        if self.return_value == RopErrorCode::Success {
            out.extend_from_slice(&self.written_size.to_le_bytes());
        }
    }
}

/// `RopSeekStream` request, MS-OXCROPS §2.2.9.8.1. Wire after the leading
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1) · Origin(1)
/// · Offset(8 LE signed)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekStreamRequest {
    pub input_handle_index: u8,
    pub origin: u8,
    pub offset: i64,
}

impl RopSeekStreamRequest {
    /// Decode the body after the dispatcher has consumed the leading RopId
    /// and LogonId bytes. The `Offset` field is a signed 8-byte LONGLONG, so
    /// it is read directly as `i64` (a `u64` read + `as i64` cast would wrap
    /// for values above `i64::MAX` into a negative offset).
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let origin = cur.take_u8()?;
        let offset = cur.take_i64_le()?;
        Ok(Self {
            input_handle_index,
            origin,
            offset,
        })
    }

    /// Resolve the requested origin enumeration against the current cursor and
    /// stream length, returning the absolute 0-based cursor the seek moves to.
    /// Per MS-OXCPRPT 2.2.21.1: `0x00` = beginning, `0x01` = current,
    /// `0x02` = end. Out-of-range absolutes are clamped to `[0, len]`:
    /// positive overflow lands at `len`, negative overflow lands at `0` (the
    /// stream semantics Outlook relies on, rather than the raw signed offset
    /// which could desync the cursor on `checked_add_signed` overflow). An
    /// unknown origin yields `InvalidValue` so the dispatcher returns
    /// `InvalidParameter`.
    pub fn resolve(&self, current: u64, len: u64) -> Result<u64, DecodeError> {
        // Compute the requested absolute position as an unsigned value per origin
        // (0x00 = absolute, 0x01 = relative to cursor, 0x02 = relative to end),
        // then clamp to `[0, len]` applying the *requested sign* on overflow.
        //
        // `checked_add_signed` returns None on arithmetic overflow; on overflow we
        // clamp by the sign of `self.offset` (positive -> past `len`, negative ->
        // below 0) so the final `.min(len)` / `0` clamp lands predictably rather
        // than at a stale raw offset (coderabbit). Crucially we never reinterpret
        // a `u64` above `i64::MAX` back through `as i64` (that is a *bitwise* cast,
        // not a saturating one, and wraps to a negative), so we keep the working
        // value in `u64`/`Option<u64>` and only consult the offset's sign. An
        // unknown origin yields `InvalidValue` so the dispatcher returns
        // `InvalidParameter`.
        let target: u64 = match self.origin {
            0x00 => {
                if self.offset >= 0 {
                    self.offset as u64
                } else {
                    0
                }
            }
            0x01 => match current.checked_add_signed(self.offset) {
                Some(n) => n,
                None => {
                    if self.offset >= 0 {
                        u64::MAX
                    } else {
                        0
                    }
                }
            },
            0x02 => match len.checked_add_signed(self.offset) {
                Some(n) => n,
                None => {
                    if self.offset >= 0 {
                        u64::MAX
                    } else {
                        0
                    }
                }
            },
            _ => return Err(DecodeError::InvalidValue),
        };
        Ok(target.min(len))
    }
}

/// `RopSeekStream` success response, MS-OXCROPS §2.2.9.8.2:
///   `RopId · InputHandleIndex · ReturnValue(4) · NewPosition(8 LE)`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekStreamSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub new_position: u64,
}

impl RopSeekStreamSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SEEK_STREAM.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // On a non-success ReturnValue (2.2.9.8.3) the response is the 6-byte
        // failure envelope: NO NewPosition.
        if self.return_value == RopErrorCode::Success {
            out.extend_from_slice(&self.new_position.to_le_bytes());
        }
    }
}

/// `RopSetStreamSize` request, MS-OXCROPS §2.2.9.7.1. Wire after the leading
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1) · StreamSize(8 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSetStreamSizeRequest {
    pub input_handle_index: u8,
    pub stream_size: u64,
}

impl RopSetStreamSizeRequest {
    /// Decode the body after the dispatcher has consumed the leading RopId
    /// and LogonId bytes.
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        let stream_size = cur.take_u64_le()?;
        Ok(Self {
            input_handle_index,
            stream_size,
        })
    }
}

/// `RopSetStreamSize` response, MS-OXCROPS §2.2.9.7.2:
///   `RopId · InputHandleIndex · ReturnValue(4)`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSetStreamSizeResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopSetStreamSizeResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SET_STREAM_SIZE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopGetStreamSize` request, MS-OXCROPS §2.2.9.6.1. Wire after the leading
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetStreamSizeRequest {
    pub input_handle_index: u8,
}

impl RopGetStreamSizeRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        Ok(Self { input_handle_index })
    }
}

/// `RopGetStreamSize` success response, MS-OXCROPS §2.2.9.6.2:
///   `RopId · InputHandleIndex · ReturnValue(4) · StreamSize(4 LE)`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetStreamSizeSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub stream_size: u32,
}

impl RopGetStreamSizeSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_STREAM_SIZE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // On a non-success ReturnValue (2.2.9.6.3) the response is the 6-byte
        // failure envelope: NO StreamSize.
        if self.return_value == RopErrorCode::Success {
            out.extend_from_slice(&self.stream_size.to_le_bytes());
        }
    }
}

/// `RopCommitStream` request, MS-OXCROPS §2.2.9.5.1. Wire after the leading
/// `RopId` byte is `LogonId(1) · InputHandleIndex(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCommitStreamRequest {
    pub input_handle_index: u8,
}

impl RopCommitStreamRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let input_handle_index = cur.take_u8()?;
        Ok(Self { input_handle_index })
    }
}

/// `RopCommitStream` response, MS-OXCROPS §2.2.9.5.2:
///   `RopId · InputHandleIndex · ReturnValue(4)`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCommitStreamResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopCommitStreamResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_COMMIT_STREAM.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

// ---- Table navigation ROPs (§2.2.5.x and §2.2.7.x) --------------------------
//
// These ROPs drive the Table handle's cursor / restriction / sort order /
// bookmarks that Outlook relies on for scroll, virtualisation, and filtering
// of contents and hierarchy tables. All operate over the in-session Table
// handle populated by RopGet{Hierarchy,Contents}Table; none need a backend
// round-trip beyond the rows already materialised when the table was opened.
//
// The request bodies follow the "body only" convention used elsewhere: the
// dispatcher consumes LogonId + InputHandleIndex (+ OutputHandleIndex for
// the bookmark-producing ROPs) before calling `*::decode`, which reads the
// remaining fields.

/// `RopRestrict` request (0x14, MS-OXCROPS §2.2.5.3.1). Body after
/// LogonId + InputHandleIndex: `RestrictFlags(1) · RestrictionData` (an
/// `SRestriction` tree). `RestrictFlags` bit 0x01 = `PRIOR_RESTRICTION`
/// (combine with the prior restriction via AND).
#[derive(Debug, Clone)]
pub struct RopRestrictRequest {
    pub input_handle_index: u8,
    pub restrict_flags: u8,
    pub restriction: crate::mapi::restrict::SRestriction,
}

impl RopRestrictRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let restrict_flags = cur.take_u8()?;
        // MS-OXCTABL §2.2.2.4.1 / MS-OXCROPS §2.2.5.3.1: the body is
        // `RestrictFlags(1) · RestrictionDataSize(2 LE) · RestrictionData`.
        // We MUST read the 2-byte size prefix and decode the restriction from
        // exactly that many bytes, so a trailing ROP in an Execute chain stays
        // aligned (the SRestriction decoder is self-delimiting but the size
        // prefix is the authoritative bound the client emits).
        let size = usize::from(cur.take_u16_le()?);
        let data = cur.take_bytes(size)?;
        let mut inner = Buf::new(data);
        let restriction = crate::mapi::restrict::SRestriction::decode(&mut inner)?;
        // Reject trailing bytes inside the declared restriction envelope — a
        // bogus RestrictionDataSize that overshoots the actual self-delimiting
        // restriction would otherwise desync the chain.
        if inner.remaining() != 0 {
            return Err(DecodeError::Trailing);
        }
        Ok(Self {
            input_handle_index: 0,
            restrict_flags,
            restriction,
        })
    }
}

/// `RopRestrict` success response: `RopId · InputHandleIndex · ReturnValue(4)
/// · TableStatus(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopRestrictResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub table_status: u8,
}

impl RopRestrictResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_RESTRICT.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.table_status);
    }
}

/// `RopSortTable` request (0x13, [MS-OXCROPS] §2.2.5.2.1). Body after LogonId
/// + InputHandleIndex: `SortTableFlags(1) · SortOrderCount(2) ·
/// CategoryCount(2) · ExpandedCount(2) · SortOrders`. `SortTableFlags` bit
///   0x01 = `SORT_FLAG_AS_FOLDER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopSortTableRequest {
    pub input_handle_index: u8,
    pub sort_flags: u8,
    /// `CategoryCount`: number of category SortOrder entries.
    pub category_count: u16,
    /// `ExpandedCount`: number of expanded categories.
    pub expanded_count: u16,
    pub sort_orders: Vec<SortOrder>,
}

impl RopSortTableRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let sort_flags = cur.take_u8()?;
        let count = usize::from(cur.take_u16_le()?);
        // `CategoryCount` and `ExpandedCount` sit between the count and the
        // SortOrder array. Skipping them made the parser read CategoryCount as
        // the first SortOrder's property type.
        let category_count = cur.take_u16_le()?;
        let expanded_count = cur.take_u16_le()?;
        let mut sort_orders = Vec::with_capacity(count.min(64));
        for _ in 0..count {
            sort_orders.push(SortOrder::decode(cur)?);
        }
        Ok(Self {
            input_handle_index: 0,
            sort_flags,
            category_count,
            expanded_count,
            sort_orders,
        })
    }
}

/// `RopSortTable` success response: `RopId · InputHandleIndex · ReturnValue(4)
/// · TableStatus(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSortTableResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub table_status: u8,
}

impl RopSortTableResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SORT_TABLE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.table_status);
    }
}

/// `RopSeekRow` request (0x18, §2.2.5.8.1). Body after LogonId +
/// InputHandleIndex: `Origin(1) · RowCount(4 LE signed) ·
/// WantRowMovedCount(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekRowRequest {
    pub input_handle_index: u8,
    pub seek_flags: u8,
    pub row_count: i32,
    /// §2.2.5.8.1 `WantRowMovedCount`: when set, the client reads
    /// `HasSoughtLess`/`RowsSought`. The byte MUST be consumed either way or
    /// the rest of the ROP chain is misparsed.
    pub want_row_moved_count: u8,
}

impl RopSeekRowRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let seek_flags = cur.take_u8()?;
        let raw = cur.take_bytes(4)?;
        let row_count = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let want_row_moved_count = cur.take_u8()?;
        Ok(Self {
            input_handle_index: 0,
            seek_flags,
            row_count,
            want_row_moved_count,
        })
    }
}

/// `RopSeekRow` success response (§2.2.5.8.2):
///   `RopId · InputHandleIndex · ReturnValue(4) · HasSoughtLess(1) ·
///   RowsSought(4, signed)`. `RowsSought` is mandatory in the success
///   buffer; omitting it desynchronises every following response in the
///   Execute result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekRowResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub has_sought_less: u8,
    pub rows_sought: i32,
}

impl RopSeekRowResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SEEK_ROW.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.has_sought_less);
        out.extend_from_slice(&self.rows_sought.to_le_bytes());
    }
}

/// `RopSeekRowBookmark` request (0x19, §2.2.5.9.1). Body after LogonId +
/// InputHandleIndex: `BookmarkSize(2 LE) · Bookmark(BookmarkSize bytes) ·
/// RowCount(4 LE signed) · WantRowMovedCount(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekRowBookmarkRequest {
    pub input_handle_index: u8,
    pub bookmark: u32,
    pub row_count: i32,
    pub want_row_moved_count: u8,
}

impl RopSeekRowBookmarkRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let bookmark = decode_custom_bookmark(cur)?;
        let raw = cur.take_bytes(4)?;
        let row_count = i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let want_row_moved_count = cur.take_u8()?;
        Ok(Self {
            input_handle_index: 0,
            bookmark,
            row_count,
            want_row_moved_count,
        })
    }
}

/// `RopSeekRowBookmark` success response (§2.2.5.9.2):
///   `RopId · InputHandleIndex · ReturnValue(4) · RowNoLongerVisible(1) ·
///   HasSoughtLess(1) · RowsSought(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekRowBookmarkResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub row_no_longer_visible: u8,
    pub rows_sought: i32,
    pub has_sought_less: u8,
}

impl RopSeekRowBookmarkResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SEEK_ROW_BOOKMARK.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.row_no_longer_visible);
        out.push(self.has_sought_less);
        out.extend_from_slice(&self.rows_sought.to_le_bytes());
    }
}

/// `RopSeekRowFractional` request (0x1A, §2.2.7.4.1). Body after LogonId +
/// InputHandleIndex: `Numerator(4 LE) · Denominator(4 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekRowFractionalRequest {
    pub input_handle_index: u8,
    pub numerator: u32,
    pub denominator: u32,
}

impl RopSeekRowFractionalRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let numerator = cur.take_u32_le()?;
        let denominator = cur.take_u32_le()?;
        Ok(Self {
            input_handle_index: 0,
            numerator,
            denominator,
        })
    }
}

/// `RopSeekRowFractional` success response (§2.2.7.4.2):
///   `RopId · InputHandleIndex · ReturnValue(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSeekRowFractionalResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopSeekRowFractionalResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_SEEK_ROW_FRACTIONAL.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopQueryPosition` request (0x17, §2.2.7.1.1). Body: none (header only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopQueryPositionRequest {
    pub input_handle_index: u8,
}

impl RopQueryPositionRequest {
    pub fn decode(_cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            input_handle_index: 0,
        })
    }
}

/// `RopQueryPosition` success response (§2.2.7.1.2):
///   `RopId · InputHandleIndex · ReturnValue(4) · Numerator(4 LE) ·
///   Denominator(4 LE)`. Numerator/Denominator approximate the fractional
///   position; the gateway echoes the live cursor over the row count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopQueryPositionResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub numerator: u32,
    pub denominator: u32,
}

impl RopQueryPositionResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_QUERY_POSITION.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.numerator.to_le_bytes());
        out.extend_from_slice(&self.denominator.to_le_bytes());
    }
}

/// `RopCreateBookmark` request (0x1B, §2.2.7.5.1) uses the 4-byte header
/// (it produces an output handle). After the dispatcher consumes
/// `RopId · LogonId · InputHandleIndex · OutputHandleIndex` there is no body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCreateBookmarkRequest {
    pub input_handle_index: u8,
}

impl RopCreateBookmarkRequest {
    pub fn decode(_cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            input_handle_index: 0,
        })
    }
}

/// `RopCreateBookmark` success response ([MS-OXCROPS] §2.2.5.11.2):
///   `RopId · InputHandleIndex · ReturnValue(4) · BookmarkSize(2 LE) ·
///   Bookmark`. A MAPI Bookmark is a `ULONG` (4 bytes) per MS-OXCTABL; the
///   gateway pins it to the row's stable `row_id` (NOT the absolute cursor
///   index) so a bookmark survives a `RopSortTable` reorder —
///   `RopSeekRowBookmark` resolves it by scanning the table for the matching
///   `row_id`. The response echoes the REQUEST's InputHandleIndex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopCreateBookmarkResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub bookmark: u32,
}

impl RopCreateBookmarkResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_CREATE_BOOKMARK.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.5.11.2: `BookmarkSize(2) · Bookmark`. The size prefix is
        // mandatory — a bare 4-byte bookmark is read as its own size.
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&self.bookmark.to_le_bytes());
    }
}

/// `RopFreeBookmark` request (0x89, §2.2.5.12.1). Body after LogonId +
/// InputHandleIndex: `BookmarkSize(2 LE) · Bookmark[BookmarkSize]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFreeBookmarkRequest {
    pub input_handle_index: u8,
    pub bookmark: u32,
}

impl RopFreeBookmarkRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let bookmark = decode_custom_bookmark(cur)?;
        Ok(Self {
            input_handle_index: 0,
            bookmark,
        })
    }
}

/// `RopFreeBookmark` success response (§2.2.7.6.2):
///   `RopId · InputHandleIndex · ReturnValue(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFreeBookmarkResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopFreeBookmarkResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_FREE_BOOKMARK.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `RopResetTable` request (0x81, §2.2.5.7.1). Body: none (header only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopResetTableRequest {
    pub input_handle_index: u8,
}

impl RopResetTableRequest {
    pub fn decode(_cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            input_handle_index: 0,
        })
    }
}

/// `RopResetTable` success response (§2.2.5.7.2):
///   `RopId · InputHandleIndex · ReturnValue(4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopResetTableResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopResetTableResponse {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_RESET_TABLE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// `SortOrder` ([MS-OXCDATA] §2.13.1): `PropertyTag(4) · Order(1)`. `Order`
/// is 0x00 ascending, 0x01 descending, 0x04 maximum-category; the property
/// comes FIRST, then the direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortOrder {
    pub tag: PropertyTag,
    /// Sort direction (`Order`), after the property tag.
    pub order: u8,
}

impl SortOrder {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let tag = PropertyTag::decode(cur)?;
        let order = cur.take_u8()?;
        Ok(Self { tag, order })
    }
}

// ---- FastTransfer / ICS sync ROPs (MS-OXCFXICS) ---------------------------
//
// The FastTransfer "source" ROPs (0x4B/0x4C/0x4D/0x69) hand a connected
// client a serialized ICS stream describing a folder's children (or a single
// message / a property set). The client polls `RopFastTransferSourceGetBuffer`
// (0x4E) for successive ≤16 KiB chunks until the source signals completion
// (a zero-length buffer OR a terminal `TransferStatus = Done`). The
// "destination" family (0x53/0x54) plus the `RopSynchronization*` upload
// ROPs (0x72–0x77) is how Outlook *pushes* local changes back to the server;
// the gateway accepts the upload stream onto a FastTransferDestination,
// decodes it via the fxics Tokenizer, and applies the resulting
// message/hierarchy/read-state deltas to JMAP.
//
// All codecs follow the "body only" convention: the dispatcher consumes
// LogonId + InputHandleIndex (+ OutputHandleIndex where the ROP yields a
// handle) before calling `*::decode`.

/// `RopFastTransferSourceCopyMessages` request (0x4B, [MS-OXCROPS] §2.2.12.6.1).
/// Body after LogonId + InputHandleIndex + OutputHandleIndex:
/// `MessageIdCount(2 LE) · MessageIds (MessageIdCount × 8-byte long-term ids) ·
/// CopyFlags(1) · SendOptions(1)`. The gateway ignores the per-message
/// long-term ids (it serves the folder's contents as an incremental sync
/// stream keyed by the folder handle) and the flags only decide full vs.
/// partial copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopFastTransferSourceCopyMessagesRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    /// `CopyFlags` ([MS-OXCFXICS] §2.2.3.1.1.3.1), the field AFTER the ids.
    pub copy_flags: u8,
    /// `SendOptions` ([MS-OXCFXICS] §2.2.3.1.1.1.1), the last field.
    pub send_options: u8,
    pub message_ids: Vec<u64>,
}

impl RopFastTransferSourceCopyMessagesRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        // [MS-OXCROPS] §2.2.12.6.1: count and ids come FIRST, then CopyFlags
        // and SendOptions. The previous order read `CopyFlags` as the count's
        // low byte, desynchronising every following field.
        let count = usize::from(cur.take_u16_le()?);
        let mut message_ids = Vec::with_capacity(count.min(2048));
        for _ in 0..count {
            message_ids.push(cur.take_u64_le()?);
        }
        let copy_flags = cur.take_u8()?;
        let send_options = cur.take_u8()?;
        Ok(Self {
            input_handle_index: 0,
            output_handle_index: 0,
            copy_flags,
            send_options,
            message_ids,
        })
    }
}

/// `RopFastTransferSourceCopyFolder` request (0x4C, MS-OXCFXICS §3.1.1.2).
/// Body after the 4-byte header: `Flags(1)`. The source copies the whole
/// subfolder (messages + subfolders) as a hierarchy+contents ICS stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFastTransferSourceCopyFolderRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub flags: u8,
}

impl RopFastTransferSourceCopyFolderRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let flags = cur.take_u8()?;
        Ok(Self {
            input_handle_index: 0,
            output_handle_index: 0,
            flags,
        })
    }
}

/// `RopFastTransferSourceCopyTo` request (0x4D, MS-OXCFXICS §3.1.1.3). Body
/// after the 4-byte header: `Flags(1) · CopyToFlags(1) · PropertyTagCount(2
/// LE) · PropertyTags[count]`. The client lists the property *groups* to
/// copy; the gateway serves a property-only ICS stream built from the cached
/// message object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopFastTransferSourceCopyToRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub flags: u8,
    pub copy_to_flags: u8,
    pub property_tags: Vec<PropertyTag>,
}

impl RopFastTransferSourceCopyToRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let flags = cur.take_u8()?;
        let copy_to_flags = cur.take_u8()?;
        let count = usize::from(cur.take_u16_le()?);
        let mut property_tags = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            property_tags.push(PropertyTag::decode(cur)?);
        }
        Ok(Self {
            input_handle_index: 0,
            output_handle_index: 0,
            flags,
            copy_to_flags,
            property_tags,
        })
    }
}

/// `RopFastTransferSourceCopyProperties` request (0x69). Body after the
/// 4-byte header: `Flags(1) · PropertyTagCount(2 LE) · PropertyTags[count]`.
/// A property-only transfer that serialises just the listed tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopFastTransferSourceCopyPropertiesRequest {
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub flags: u8,
    pub property_tags: Vec<PropertyTag>,
}

impl RopFastTransferSourceCopyPropertiesRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let flags = cur.take_u8()?;
        let count = usize::from(cur.take_u16_le()?);
        let mut property_tags = Vec::with_capacity(count.min(1024));
        for _ in 0..count {
            property_tags.push(PropertyTag::decode(cur)?);
        }
        Ok(Self {
            input_handle_index: 0,
            output_handle_index: 0,
            flags,
            property_tags,
        })
    }
}

/// `RopFastTransferSourceGetBuffer` request (0x4E, [MS-OXCROPS] §2.2.12.4.1).
/// Body after LogonId + InputHandleIndex: `BufferSize(2 LE)` and, ONLY when
/// `BufferSize == 0xBABE`, `MaximumBufferSize(2 LE)`. There is no
/// `TransferFlags` field: reading one consumed the next ROP's RopId.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFastTransferSourceGetBufferRequest {
    pub input_handle_index: u8,
    pub buffer_size: u16,
    pub maximum_buffer_size: Option<u16>,
}

impl RopFastTransferSourceGetBufferRequest {
    /// Sentinel `BufferSize` that announces a trailing `MaximumBufferSize`.
    pub const MAX_BUFFER_SIZE_SENTINEL: u16 = 0xBABE;

    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let buffer_size = cur.take_u16_le()?;
        let maximum_buffer_size = if buffer_size == Self::MAX_BUFFER_SIZE_SENTINEL {
            Some(cur.take_u16_le()?)
        } else {
            None
        };
        Ok(Self {
            input_handle_index: 0,
            buffer_size,
            maximum_buffer_size,
        })
    }

    /// The chunk size to serve: the client's requested buffer, or the
    /// announced maximum when the sentinel form was used.
    pub fn effective_buffer_size(&self) -> u16 {
        match self.maximum_buffer_size {
            Some(max) => max,
            None => self.buffer_size,
        }
    }
}

/// `RopFastTransferSourceGetBuffer` success response (§3.1.1.5.2):
///   `RopId · InputHandleIndex · ReturnValue(4) · TransferStatus(1) ·
///   TerminatorLow(1) · TerminatorHigh(1) · Padding(1) · DataSize(2 LE) ·
///   Data(DataSize)`. `TransferStatus` is 0=InProgress, 1=Done, 2=Error.
/// `DataSize` is clamped to the available remaining bytes and the requested
/// `buffer_size`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopFastTransferSourceGetBufferSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    /// 2-byte `TransferStatus` (MS-OXCFXICS §2.2.3.1.1.5.2):
    /// 0=Error, 1=Partial/InProgress, 2=NoRoom, 3=Done. Encoded little-endian.
    pub transfer_status: u16,
    /// `InProgressCount` (2): steps completed so far (progress display only).
    pub in_progress_count: u16,
    /// `TotalStepCount` (2): approximate total step count (progress display).
    pub total_step_count: u16,
    /// `TransferBufferSize` (2): number of bytes in `TransferBuffer`. MUST
    /// equal `data.len()` and be clamped to `u16::MAX`.
    pub transfer_buffer_size: u16,
    pub data: Vec<u8>,
}

impl RopFastTransferSourceGetBufferSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_FAST_TRANSFER_SOURCE_GET_BUFFER.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // [MS-OXCROPS] §2.2.12.4.2: `TransferStatus`, `InProgressCount`,
        // `TotalStepCount`, `Reserved` and `TransferBufferSize` are FIXED
        // fields present for every ReturnValue — only `TransferBuffer` (absent
        // when ReturnValue == 0x00000480) and `BackoffTime` are conditional.
        // Emitting a 6-byte envelope on an error made a standalone response
        // parse short and desynchronised the next ROP.
        out.extend_from_slice(&self.transfer_status.to_le_bytes());
        out.extend_from_slice(&self.in_progress_count.to_le_bytes());
        out.extend_from_slice(&self.total_step_count.to_le_bytes());
        out.push(0u8); // Reserved (MUST be 0x00 on send)
        if self.return_value != RopErrorCode::Success {
            // An error carries no transfer bytes; report a zero-length buffer
            // so the fixed fields stay intact.
            out.extend_from_slice(&0u16.to_le_bytes());
            return;
        }
        out.extend_from_slice(&self.transfer_buffer_size.to_le_bytes());
        out.extend_from_slice(&self.data);
    }
}

/// `RopFastTransferDestinationConfigure` request body
/// ([MS-OXCROPS] §2.2.12.1.1): `SourceOperation(1) · CopyFlags(1)`. The
/// handle indexes live in the ROP header the dispatcher already consumed.
/// `SourceOperation` selects the stream root the client will upload
/// ([MS-OXCFXICS] §2.2.3.1.2.1.1); the upload itself is fed by
/// `RopFastTransferDestinationPutBuffer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFastTransferDestinationConfigureRequest {
    pub source_operation: u8,
    pub copy_flags: u8,
}

impl RopFastTransferDestinationConfigureRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let source_operation = cur.take_u8()?;
        let copy_flags = cur.take_u8()?;
        Ok(Self {
            source_operation,
            copy_flags,
        })
    }
}

/// `RopFastTransferDestinationPutBuffer` request (0x54, §3.1.2.2). Body after
/// LogonId + InputHandleIndex: `DataSize(2 LE) · Data(DataSize)`. The
/// destination accumulates the bytes until the client signals completion (a
/// zero-length PutBuffer following a terminal marker), at which point the
/// gateway tokenises and applies the deltas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopFastTransferDestinationPutBufferRequest {
    pub input_handle_index: u8,
    pub data: Vec<u8>,
}

impl RopFastTransferDestinationPutBufferRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let size = usize::from(cur.take_u16_le()?);
        let data = cur.take_bytes(size)?.to_vec();
        Ok(Self {
            input_handle_index: 0,
            data,
        })
    }
}

/// `RopFastTransferDestinationPutBuffer` / `...Extended` response
/// ([MS-OXCROPS] §2.2.12.2.2, §2.2.12.3.2): the progress tail is present on
/// EVERY response, whatever the `ReturnValue` — `TransferStatus(2) ·
/// InProgressCount(2) · TotalStepCount(2) · Reserved(1) · BufferUsedSize(2)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFastTransferDestinationPutBufferResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub transfer_status: u16,
    pub in_progress_count: u16,
    pub total_step_count: u16,
    pub buffer_used_size: u16,
}

impl RopFastTransferDestinationPutBufferResponse {
    /// Encode the response for `rop_id`.
    ///
    /// The two ROPs share a field order but NOT the counter widths:
    /// §2.2.12.2.2 (`0x54`) uses 2-byte InProgressCount/TotalStepCount, while
    /// §2.2.12.3.2 (`0x9D`) widens both to 4 bytes. Emitting the classic
    /// layout for the Extended ROP would shift Reserved/BufferUsedSize and
    /// leave the client reading garbage.
    pub fn encode(&self, out: &mut Vec<u8>, rop_id: RopId) {
        out.push(rop_id.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.transfer_status.to_le_bytes());
        let wide = rop_id == RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER_EXTENDED;
        if wide {
            out.extend_from_slice(&u32::from(self.in_progress_count).to_le_bytes());
            out.extend_from_slice(&u32::from(self.total_step_count).to_le_bytes());
        } else {
            out.extend_from_slice(&self.in_progress_count.to_le_bytes());
            out.extend_from_slice(&self.total_step_count.to_le_bytes());
        }
        // §2.2.12.2.2/§2.2.12.3.2: Reserved MUST be 0x00.
        out.push(0);
        out.extend_from_slice(&self.buffer_used_size.to_le_bytes());
    }
}

/// Generic success envelope shared by the FastTransfer source ROPs that only
/// need to acknowledge handle installation: `RopId · OutputHandleIndex ·
/// ReturnValue(4)`. Used by CopyMessages / CopyFolder / CopyTo /
/// CopyProperties on success.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopFastTransferSourceOpenResponse {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopFastTransferSourceOpenResponse {
    pub fn encode(&self, out: &mut Vec<u8>, rop_id: RopId) {
        out.push(rop_id.to_u8());
        out.push(self.output_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

/// Upper bound on the property values a single §2.2.13 `Import*` body may
/// declare. The gateway refuses those ROPs, so the values are decoded only to
/// advance the chain cursor exactly; the cap keeps a hostile count from
/// driving a large preallocation.
const MAX_IMPORT_PROPERTY_VALUES: usize = 1024;

/// Consume `count` `TaggedPropertyValue` structures ([MS-OXCDATA] §2.11.4).
///
/// These ROPs are answered `NoSupport`, but their bodies are still parsed so
/// the NEXT ROP in the `Execute` chain decodes from the correct offset — a
/// `take_remaining()` here silently discarded every following ROP (and the
/// mutations it carried).
fn skip_tagged_property_values(cur: &mut Buf<'_>, count: u16) -> Result<(), DecodeError> {
    let count = usize::from(count);
    if count > MAX_IMPORT_PROPERTY_VALUES {
        return Err(DecodeError::ExcessLength);
    }
    for _ in 0..count {
        let _ = TaggedPropertyValue::decode(cur)?;
    }
    Ok(())
}

/// `RopSynchronizationImportMessageChange` body ([MS-OXCROPS] §2.2.13.2.1):
/// `OutputHandleIndex(1) · ImportFlag(1) · PropertyValueCount(2) ·
/// PropertyValues[]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RopSynchronizationImportMessageChangeRequest {
    pub output_handle_index: u8,
    pub import_flag: u8,
    pub property_value_count: u16,
}

impl RopSynchronizationImportMessageChangeRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let output_handle_index = cur.take_u8()?;
        let import_flag = cur.take_u8()?;
        let property_value_count = cur.take_u16_le()?;
        skip_tagged_property_values(cur, property_value_count)?;
        Ok(Self {
            output_handle_index,
            import_flag,
            property_value_count,
        })
    }
}

/// `RopSynchronizationImportReadStateChanges` body ([MS-OXCROPS]
/// §2.2.13.3.1): `MessageReadStatesSize(2) · MessageReadStates(...)`. The
/// block is size-prefixed, so it can be skipped without parsing each
/// `MessageReadState`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RopSynchronizationImportReadStateChangesRequest {
    pub message_read_states_size: u16,
}

impl RopSynchronizationImportReadStateChangesRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let message_read_states_size = cur.take_u16_le()?;
        let _ = cur.take_bytes(usize::from(message_read_states_size))?;
        Ok(Self {
            message_read_states_size,
        })
    }
}

/// `RopSynchronizationImportHierarchyChange` body ([MS-OXCROPS]
/// §2.2.13.4.1): `HierarchyValueCount(2) · HierarchyValues[] ·
/// PropertyValueCount(2) · PropertyValues[]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RopSynchronizationImportHierarchyChangeRequest {
    pub hierarchy_value_count: u16,
    pub property_value_count: u16,
}

impl RopSynchronizationImportHierarchyChangeRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let hierarchy_value_count = cur.take_u16_le()?;
        skip_tagged_property_values(cur, hierarchy_value_count)?;
        let property_value_count = cur.take_u16_le()?;
        skip_tagged_property_values(cur, property_value_count)?;
        Ok(Self {
            hierarchy_value_count,
            property_value_count,
        })
    }
}

/// `RopSynchronizationImportDeletes` body ([MS-OXCROPS] §2.2.13.5.1):
/// `ImportDeleteFlags(1) · PropertyValueCount(2) · PropertyValues[]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RopSynchronizationImportDeletesRequest {
    pub import_delete_flags: u8,
    pub property_value_count: u16,
}

impl RopSynchronizationImportDeletesRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let import_delete_flags = cur.take_u8()?;
        let property_value_count = cur.take_u16_le()?;
        skip_tagged_property_values(cur, property_value_count)?;
        Ok(Self {
            import_delete_flags,
            property_value_count,
        })
    }
}

/// `RopSynchronizationImportMessageMove` body ([MS-OXCROPS] §2.2.13.6.1):
/// five 2-byte-length-prefixed blobs — `SourceFolderId`,
/// `SourceMessageId`, `PredecessorChangeList`, `DestinationMessageId`,
/// `ChangeNumber`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RopSynchronizationImportMessageMoveRequest {
    pub blob_sizes: [u16; 5],
}

impl RopSynchronizationImportMessageMoveRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let mut blob_sizes = [0u16; 5];
        for size in &mut blob_sizes {
            *size = cur.take_u16_le()?;
            let _ = cur.take_bytes(usize::from(*size))?;
        }
        Ok(Self { blob_sizes })
    }
}

/// `RopSynchronizationConfigure` request body ([MS-OXCROPS] §2.2.13.1.1):
/// `SynchronizationType(1) · SendOptions(1) · SynchronizationFlags(2) ·
/// RestrictionDataSize(2) · RestrictionData · SynchronizationExtraFlags(4) ·
/// PropertyTagCount(2) · PropertyTags(4 each)`.
///
/// The body MUST be consumed in full: `Execute` parses the ROP chain
/// sequentially, so leaving the restriction packet in the buffer makes every
/// following ROP decode from the wrong offset. (An earlier revision decoded
/// the `RopFastTransferSourceCopy*` grammar instead — a 2-byte state length
/// where this ROP has a 2-byte restriction length — and desynchronised the
/// chain whenever the client sent a non-empty restriction.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopSynchronizationConfigureRequest {
    pub synchronization_type: u8,
    pub send_options: u8,
    pub synchronization_flags: u16,
    pub restriction_data: Vec<u8>,
    pub synchronization_extra_flags: u32,
    pub property_tags: Vec<u32>,
}

impl RopSynchronizationConfigureRequest {
    pub fn decode_after_ropid(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let synchronization_type = cur.take_u8()?;
        let send_options = cur.take_u8()?;
        let synchronization_flags = cur.take_u16_le()?;
        let restriction_len = usize::from(cur.take_u16_le()?);
        let restriction_data = cur.take_bytes(restriction_len)?.to_vec();
        let synchronization_extra_flags = cur.take_u32_le()?;
        let tag_count = usize::from(cur.take_u16_le()?);
        let mut property_tags = Vec::with_capacity(tag_count.min(256));
        for _ in 0..tag_count {
            property_tags.push(cur.take_u32_le()?);
        }
        Ok(Self {
            synchronization_type,
            send_options,
            synchronization_flags,
            restriction_data,
            synchronization_extra_flags,
            property_tags,
        })
    }
}

/// Shared success envelope for the Synchronization upload ROPs (Import*
/// / UploadStateStream*) and SynchronizationConfigure:
///   `RopId · InputHandleIndex · ReturnValue(4)`. These are server-side
/// applies that the client only needs acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopSynchronizationAckResponse {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
}

impl RopSynchronizationAckResponse {
    pub fn encode(&self, out: &mut Vec<u8>, rop_id: RopId) {
        out.push(rop_id.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
    }
}

// ---- Recognised-but-unimplemented ROP decoders -------------------------------
//
// The ROPs below have a defined id (and therefore a defined wire shape) but no
// JMAP/CalDAV/CardDAV analogue in the gateway, so they are dispatched to a
// typed `NoSupport` arm rather than the generic `NotFound` fallback. Each
// decoder consumes the exact documented header + body bytes so the ROP-chain
// loop stays byte-aligned; decoding fails closed on truncated/oversized input.
// (MS-OXCROPS, MS-OXCSTOR, MS-OXORULE, MS-OXCPERM.)

/// Decode the trailing two bytes of a 3-byte `RopHeader` (`LogonId ·
/// InputHandleIndex`) after the caller has already consumed the `RopId`.
/// Returns `(logon_id, input_handle_index)`.
#[inline]
pub fn decode_header3(cur: &mut Buf<'_>) -> Result<(u8, u8), DecodeError> {
    let logon_id = cur.take_u8()?;
    let input_handle_index = cur.take_u8()?;
    Ok((logon_id, input_handle_index))
}

/// Decode the trailing three bytes of a `RopHeader4` (`LogonId ·
/// InputHandleIndex · OutputHandleIndex`) after the caller has consumed the
/// `RopId`. Returns `(logon_id, input_handle_index, output_handle_index)`.
#[inline]
pub fn decode_header4(cur: &mut Buf<'_>) -> Result<(u8, u8, u8), DecodeError> {
    let logon_id = cur.take_u8()?;
    let input_handle_index = cur.take_u8()?;
    let output_handle_index = cur.take_u8()?;
    Ok((logon_id, input_handle_index, output_handle_index))
}

/// `RopSetSearchCriteria` (0x30) request body (MS-OXCROPS §2.2.4.4.1). The
/// `RestrictionData` is length-prefixed (`RestrictionDataSize`); `FolderIds`
/// follow as a count + fixed-width 64-bit array; `SearchFlags` terminates.
pub struct RopSetSearchCriteriaRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub restriction_data: Vec<u8>,
    pub folder_ids: Vec<u64>,
    pub search_flags: u32,
}

impl RopSetSearchCriteriaRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let restriction_data = {
            let size = usize::from(cur.take_u16_le()?);
            cur.take_bytes(size)?.to_vec()
        };
        let folder_id_count = usize::from(cur.take_u16_le()?);
        let mut folder_ids = Vec::with_capacity(folder_id_count);
        for _ in 0..folder_id_count {
            folder_ids.push(cur.take_u64_le()?);
        }
        let search_flags = cur.take_u32_le()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            restriction_data,
            folder_ids,
            search_flags,
        })
    }
}

/// `RopGetSearchCriteria` (0x31) request body (MS-OXCROPS §2.2.4.5.1). Three
/// trailing boolean bytes; the response data is empty when unsupported.
pub struct RopGetSearchCriteriaRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub use_unicode: u8,
    pub include_restriction: u8,
    pub include_folders: u8,
}

impl RopGetSearchCriteriaRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let use_unicode = cur.take_u8()?;
        let include_restriction = cur.take_u8()?;
        let include_folders = cur.take_u8()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            use_unicode,
            include_restriction,
            include_folders,
        })
    }
}

/// `RopGetSearchCriteria` (0x31) success response ([MS-OXCROPS] §2.2.4.5.2,
/// [MS-OXCFOLD] §2.2.1.5): `RopId · InputHandleIndex · ReturnValue(4 LE) ·
/// RestrictionSize(2 LE) · RestrictionData[] · LogonId(1) ·
/// FolderIdCount(2 LE) · FolderIds[] · SearchFlags(4 LE)`. The values echo the
/// criteria persisted on the search-folder handle by `RopSetSearchCriteria`.
/// The restriction packet is re-encoded in the encoding the request's
/// `UseUnicode` selects ([MS-OXCROPS] §2.2.4.5.1): PtypString for 1,
/// PtypString8 for 0.
#[derive(Debug, Clone)]
pub struct RopGetSearchCriteriaSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub restriction_data: Vec<u8>,
    /// Echoes the request's `LogonId` (§2.2.4.5.2: "MUST be set to the value
    /// of the LogonId field in the request"). Omitting it shifts every
    /// following field by one byte on the client.
    pub logon_id: u8,
    pub folder_ids: Vec<u64>,
    pub search_flags: u32,
}
impl RopGetSearchCriteriaSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_SEARCH_CRITERIA.to_u8());
        out.push(self.input_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        let rsize = u16::try_from(self.restriction_data.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&rsize.to_le_bytes());
        out.extend_from_slice(&self.restriction_data);
        out.push(self.logon_id);
        let fcount = u16::try_from(self.folder_ids.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&fcount.to_le_bytes());
        for fid in &self.folder_ids {
            out.extend_from_slice(&fid.to_le_bytes());
        }
        out.extend_from_slice(&self.search_flags.to_le_bytes());
    }
}

/// `RopLongTermIdFromId` (0x43) success response (MS-OXCROPS §2.2.3.8.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · LongTermId(24)`.
///
/// The 24-byte `LongTermId` is `DatabaseGuid(16) · GlobalCounter(6) · Pad(2)`
/// ([MS-OXCDATA] §2.2.1.3.1). The conversion is LOSSLESS and table-free: the
/// `DatabaseGuid` is the mailbox's replica GUID and the `GlobalCounter` is the
/// ObjectId's own 48-bit counter, written high-order-first. `RopIdFromLongTermId`
/// swaps the counter back under `store::REPLID` ([MS-OXCSTOR]
/// §3.2.5.8/§3.2.5.9); the GUID is compared for store identity, so an id from
/// another mailbox is `NotFound`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopLongTermIdFromIdSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub long_term_id: [u8; 24],
}
impl RopLongTermIdFromIdSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_LONG_TERM_ID_FROM_ID.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.long_term_id);
    }
}

/// `RopIdFromLongTermId` (0x44) success response (MS-OXCROPS §2.2.3.9.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · ObjectId(8)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopIdFromLongTermIdSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub object_id: u64,
}
impl RopIdFromLongTermIdSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_ID_FROM_LONG_TERM_ID.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.object_id.to_le_bytes());
    }
}

/// `RopGetPerUserLongTermIds` (0x60) success response (MS-OXCROPS
/// §2.2.3.10.2): `RopId · InputHandleIndex · ReturnValue(4 LE) ·
/// LongTermIdCount(2 LE) · LongTermIds[count]` (24 bytes each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetPerUserLongTermIdsSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub long_term_ids: Vec<[u8; 24]>,
}
impl RopGetPerUserLongTermIdsSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_PER_USER_LONG_TERM_IDS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        // §2.2.3.10.2: LongTermIdCount is a 16-bit field, not 32-bit.
        let count = u16::try_from(self.long_term_ids.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for id in &self.long_term_ids {
            out.extend_from_slice(id);
        }
    }
}

/// `RopGetAddressTypes` (0x49) success response (MS-OXCROPS §2.2.7.3.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · AddressTypeCount(2 LE)
///    · AddressTypeSize(2 LE) · AddressTypes` (NUL-terminated ASCII strings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetAddressTypesSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub address_types: Vec<String>,
}
impl RopGetAddressTypesSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_ADDRESS_TYPES.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        let count = u16::try_from(self.address_types.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        let size: usize = self
            .address_types
            .iter()
            .map(|s| s.len().saturating_add(1))
            .sum();
        out.extend_from_slice(&u16::try_from(size).unwrap_or(u16::MAX).to_le_bytes());
        for s in &self.address_types {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
    }
}

/// `RopGetOwningServers` (0x42) success response (MS-OXCROPS §2.2.3.6.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · OwningServersCount(2 LE)
///    · CheapServersCount(2 LE) · OwningServers` (NUL-terminated strings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetOwningServersSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub servers: Vec<String>,
    pub cheap_servers_count: u16,
}
impl RopGetOwningServersSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_OWNING_SERVERS.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        let count = u16::try_from(self.servers.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&self.cheap_servers_count.to_le_bytes());
        for s in &self.servers {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
    }
}

/// `RopGetStoreState` (0x7B) success response (MS-OXCROPS §2.2.3.5.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · StoreState(4 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetStoreStateSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub store_state: u32,
}
impl RopGetStoreStateSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_STORE_STATE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.store_state.to_le_bytes());
    }
}

/// `RopGetReceiveFolderTable` (0x68) success response
/// (MS-OXCROPS §2.2.3.4.2): `RowCount(4 LE)` followed by `RowCount`
/// `StandardPropertyRow` bodies ([MS-OXCDATA] §2.8.1.1 — `Flag` byte then the
/// three-value `ValueArray` the fixed column set implies, no per-row count).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopGetReceiveFolderTableSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub rows: Vec<Vec<u8>>,
}
impl RopGetReceiveFolderTableSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_RECEIVE_FOLDER_TABLE.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        let count = u32::try_from(self.rows.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for row in &self.rows {
            out.extend_from_slice(row);
        }
    }
}

/// `RopGetTransportFolder` (0x6D) success response (MS-OXCROPS §2.2.7.8.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · FolderId(8 LE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopGetTransportFolderSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub folder_id: u64,
}
impl RopGetTransportFolderSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_GET_TRANSPORT_FOLDER.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.extend_from_slice(&self.folder_id.to_le_bytes());
    }
}

/// Shared body of `RopGetPropertiesList` (0x09, §2.2.8.5.2) and
/// `RopQueryColumnsAll` (0x37, §2.2.5.12.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · PropertyTagCount(2 LE)
///    · PropertyTags` (4 bytes each, [MS-OXCDATA] §2.9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopPropertyTagListSuccess {
    pub rop_id: RopId,
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub tags: Vec<PropertyTag>,
}
impl RopPropertyTagListSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.rop_id.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        let count = u16::try_from(self.tags.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for tag in &self.tags {
            tag.encode(out);
        }
    }
}

/// `RopAbort` (0x38) success response (MS-OXCROPS §2.2.5.5.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · TableStatus(1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RopAbortSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub table_status: u8,
}
impl RopAbortSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_ABORT.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.table_status);
    }
}

/// `RopPublicFolderIsGhosted` (0x45) success response
/// (MS-OXCROPS §2.2.3.7.2): `RopId · InputHandleIndex · ReturnValue(4 LE) ·
/// IsGhosted(1)`; the `ServersCount`/`CheapServersCount`/`Servers` tail is
/// present only when `IsGhosted` is nonzero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RopPublicFolderIsGhostedSuccess {
    pub input_handle_index: u8,
    pub return_value: RopErrorCode,
    pub is_ghosted: u8,
    pub servers: Vec<String>,
    pub cheap_servers_count: u16,
}
impl RopPublicFolderIsGhostedSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_PUBLIC_FOLDER_IS_GHOSTED.to_u8());
        out.push(self.input_handle_index);
        out.extend_from_slice(&self.return_value.to_u32().to_le_bytes());
        out.push(self.is_ghosted);
        if self.is_ghosted == 0 {
            return;
        }
        let count = u16::try_from(self.servers.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&self.cheap_servers_count.to_le_bytes());
        for s in &self.servers {
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
    }
}

/// `RopQueryNamedProperties` (0x5F) request body (MS-OXCROPS §2.2.8.10.1).
/// A `HasGuid` flag gates an optional 16-byte `PropertyGuid`; the property-id
/// list follows as a count + fixed-width 16-bit array.
pub struct RopQueryNamedPropertiesRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub query_flags: u8,
    pub property_ids: Vec<u16>,
}

impl RopQueryNamedPropertiesRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let query_flags = cur.take_u8()?;
        let has_guid = cur.take_u8()?;
        if has_guid != 0 {
            let _property_guid: &[u8] = cur.take_bytes(16)?;
        }
        // MS-OXCROPS §2.2.8.10.1 PropertyIdCount is a 16-bit count.
        let count = usize::from(cur.take_u16_le()?);
        let mut property_ids = Vec::with_capacity(count);
        for _ in 0..count {
            property_ids.push(cur.take_u16_le()?);
        }
        Ok(Self {
            logon_id,
            input_handle_index,
            query_flags,
            property_ids,
        })
    }
}

/// `RopQueryNamedProperties` (0x5F) success response (MS-OXCROPS §2.2.8.10.2):
///   `RopId · InputHandleIndex · ReturnValue(4 LE) · IdCount(2 LE)
///    · PropertyIds[IdCount] · PropertyNames[IdCount]`.
///
/// `PropertyNames` carries one `PropertyName` structure per `PropertyIds`
/// entry (same order), per MS-OXCDATA section 2.6.1.
#[derive(Debug, Clone)]
pub struct RopQueryNamedPropertiesSuccess {
    pub output_handle_index: u8,
    pub return_value: RopErrorCode,
    pub property_ids: Vec<u16>,
    pub property_names: Vec<NamedPropertyNameSpec>,
}
impl RopQueryNamedPropertiesSuccess {
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RopId::ROP_QUERY_NAMED_PROPERTIES.to_u8());
        out.push(self.output_handle_index);
        out.extend(&self.return_value.to_u32().to_le_bytes());
        let count = u16::try_from(self.property_ids.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&count.to_le_bytes());
        for id in &self.property_ids {
            out.extend_from_slice(&id.to_le_bytes());
        }
        for n in &self.property_names {
            encode_property_name_struct(n.kind, &n.guid, &n.name, out);
        }
    }
}

/// `RopGetRulesTable` (0x3F) / `RopGetPermissionsTable` (0x3E) request body
/// (MS-OXORULE §2.2.4.1, MS-OXCPERM §2.2.7.1). A `RopHeader4` followed by a
/// single `TableFlags` byte.
pub struct RopGetRulesPermissionsTableRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub output_handle_index: u8,
    pub table_flags: u8,
}

impl RopGetRulesPermissionsTableRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index, output_handle_index) = decode_header4(cur)?;
        let table_flags = cur.take_u8()?;
        Ok(Self {
            logon_id,
            input_handle_index,
            output_handle_index,
            table_flags,
        })
    }
}

/// `RopModifyRules` (0x41) request body (MS-OXORULE §2.2.4.2): `ModifyRulesFlags`,
/// `RulesCount`, then `RulesCount` `RuleData` entries. Each `RuleData` entry
/// (MS-OXCROPS §2.2.11.1.1.1) is `RuleDataFlags` + `PropertyValueCount` + that
/// many `TaggedPropertyValue` structures; walking them keeps the cursor byte-
/// aligned so a trailing ROP is not swallowed by `take_remaining`.
/// One `RuleData` entry from a `RopModifyRules` request: the flags byte +
/// the decoded properties. `PtypRestriction` and `PtypRuleAction` values are
/// captured as `PropertyValue::Opaque` holding their exact wire bytes, so the
/// store layer can persist them losslessly (see `mapi::rules`).
pub struct RopRuleDataEntry {
    pub flags: u8,
    pub properties: Vec<crate::mapi::data::TaggedPropertyValue>,
}

pub struct RopModifyRulesRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub modify_rules_flags: u8,
    pub entries: Vec<RopRuleDataEntry>,
}

/// Decode a singleTaggedPropertyValue in a rule/permission context: the two
/// rule-only types have self-delimiting payloads per MS-OXCDATA §2.11.1
/// (`PtypRestriction` = one SRestriction; `PtypRuleAction` = 16-bit count +
/// that many ActionBlocks, each ActionLength-delimited), so we decode them
/// with the dedicated parsers and capture the consumed span verbatim.
fn decode_rule_property_value(
    cur: &mut Buf<'_>,
) -> Result<crate::mapi::data::TaggedPropertyValue, DecodeError> {
    use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue, TaggedPropertyValue};
    let tag = PropertyTag::decode(cur)?;
    let value = match tag.property_type {
        PropertyType::PTYP_RESTRICTION => {
            let start = cur.pos();
            let rst = crate::mapi::restrict::SRestriction::decode(cur)?;
            let _ = rst;
            PropertyValue::Opaque {
                property_type: PropertyType::PTYP_RESTRICTION,
                bytes: cur.span(start, cur.pos()).to_vec(),
            }
        }
        PropertyType::PTYP_RULE_ACTION => {
            let start = cur.pos();
            let count = usize::from(cur.take_u16_le()?);
            // MS-OXORULE §2.2.5.1: NoOfActions MUST be > 0.
            if count == 0 {
                return Err(DecodeError::InvalidValue);
            }
            for _ in 0..count {
                let len = usize::from(cur.take_u16_le()?);
                if len < 9 {
                    return Err(DecodeError::InvalidValue);
                }
                // ActionLength covers every byte after the length field.
                cur.take_bytes(len)?;
            }
            PropertyValue::Opaque {
                property_type: PropertyType::PTYP_RULE_ACTION,
                bytes: cur.span(start, cur.pos()).to_vec(),
            }
        }
        _ => PropertyValue::decode(cur, &tag)?,
    };
    Ok(TaggedPropertyValue { tag, value })
}

impl RopModifyRulesRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let modify_rules_flags = cur.take_u8()?;
        let rules_count = usize::from(cur.take_u16_le()?);
        // Bound the decode work: MS-OXORULE caps rules at 0xFFFF but real
        // mailboxes carry a handful; 4096 keeps a hostile/fuzzed buffer from
        // forcing a large allocation.
        if rules_count > 4096 {
            return Err(DecodeError::ExcessLength);
        }
        let mut entries = Vec::with_capacity(rules_count.min(64));
        for _ in 0..rules_count {
            let rule_data_flags = cur.take_u8()?;
            let property_value_count = usize::from(cur.take_u16_le()?);
            // MS-OXCROPS §2.2.11.1.1.1: RuleData MUST contain at least one
            // property — an empty set cannot express add/modify/remove.
            if property_value_count == 0 {
                return Err(DecodeError::InvalidValue);
            }
            if property_value_count > 1024 {
                return Err(DecodeError::ExcessLength);
            }
            let mut properties = Vec::with_capacity(property_value_count.min(32));
            for _ in 0..property_value_count {
                properties.push(decode_rule_property_value(cur)?);
            }
            entries.push(RopRuleDataEntry {
                flags: rule_data_flags,
                properties,
            });
        }
        Ok(Self {
            logon_id,
            input_handle_index,
            modify_rules_flags,
            entries,
        })
    }
}

/// `RopModifyPermissions` (0x40) request body (MS-OXCPERM §2.2.6.1).
/// `ModifyFlags` + `ModifyCount` + `ModifyCount` `PermissionData` entries.
/// Each `PermissionData` (MS-OXCROPS §2.2.10.1.1.1) is `PermissionDataFlags` +
/// `PropertyValueCount` + that many `TaggedPropertyValue` structures. The
/// decoded entries are retained so the handler can apply them against the
/// JMAP sharing map; a request that fails to decode yields a typed
/// `InvalidParameter`-family error rather than a desynchronised cursor.
pub struct RopPermissionDataEntry {
    pub flags: u8,
    pub properties: Vec<crate::mapi::data::TaggedPropertyValue>,
}

pub struct RopModifyPermissionsRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub modify_flags: u8,
    pub entries: Vec<RopPermissionDataEntry>,
}

impl RopModifyPermissionsRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let modify_flags = cur.take_u8()?;
        let modify_count = usize::from(cur.take_u16_le()?);
        if modify_count > 1024 {
            return Err(DecodeError::ExcessLength);
        }
        let mut entries = Vec::with_capacity(modify_count.min(64));
        for _ in 0..modify_count {
            let permission_data_flags = cur.take_u8()?;
            let property_value_count = usize::from(cur.take_u16_le()?);
            if property_value_count > 256 {
                return Err(DecodeError::ExcessLength);
            }
            let mut properties = Vec::with_capacity(property_value_count.min(32));
            for _ in 0..property_value_count {
                properties.push(crate::mapi::data::TaggedPropertyValue::decode(cur)?);
            }
            entries.push(RopPermissionDataEntry {
                flags: permission_data_flags,
                properties,
            });
        }
        Ok(Self {
            logon_id,
            input_handle_index,
            modify_flags,
            entries,
        })
    }
}

/// `RopGetReceiveFolder` (0x27) request body (MS-OXCSTOR §2.2.4.1). A
/// NUL-terminated ASCII `MessageClass` string (≤255 bytes including the NUL)
/// terminates the request.
pub struct RopGetReceiveFolderRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub message_class: Vec<u8>,
}

impl RopGetReceiveFolderRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let message_class = cur.take_nul_terminated(255)?;
        Ok(Self {
            logon_id,
            input_handle_index,
            message_class,
        })
    }
}

/// `PidTagSmtpAddress` (0x39FE) — a recipient column some clients use in
/// place of the standard `PidTagEmailAddress` field.
const SMTP_ADDRESS_PROP: u16 = 0x39FE;

/// One `RecipientRow` as carried inside `RopModifyRecipients`
/// ([MS-OXCDATA] §2.8.3). Only the standard fields the gateway needs are
/// retained: the display name and the e-mail address. Column values are
/// decoded only far enough to recover an address the standard fields did not
/// carry (`PidTagSmtpAddress` / `PidTagEmailAddress` as explicit columns).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecipientRow {
    /// `PidTagAddressType` when the `O` flag is set (a non-standard address
    /// type), else empty.
    pub address_type: String,
    /// `PidTagEmailAddress` (the `E` flag).
    pub email: String,
    /// `PidTagDisplayName` (the `D` flag).
    pub display_name: String,
    /// `PidTagSmtpAddress` from an explicit column, when present.
    pub column_smtp_address: Option<String>,
    /// `PidTagEmailAddress` from an explicit column, when present.
    pub column_email_address: Option<String>,
}

impl RecipientRow {
    /// Best available e-mail address for the row: the standard
    /// `PidTagEmailAddress`, else a column-provided address.
    pub fn best_email(&self) -> &str {
        let standard = self.email.trim();
        if !standard.is_empty() {
            return standard;
        }
        self.column_smtp_address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.column_email_address
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default()
    }

    /// Decode one row from its bounded byte slice, using the request's
    /// `RecipientColumns` for the trailing column values.
    pub fn decode(
        cur: &mut Buf<'_>,
        columns: &[crate::mapi::data::PropertyTag],
    ) -> Result<Self, DecodeError> {
        let flags = cur.take_u16_le()?;
        let unicode = flags & 0x0200 != 0;
        let has = |mask: u16| flags & mask != 0;
        let address_type = flags & 0x0007;
        let mut out = Self::default();
        if address_type == 0x1 {
            // X500DN: AddressPrefixUsed + DisplayType + X500DN.
            let _prefix = cur.take_u8()?;
            let _display_type = cur.take_u8()?;
            let _x500 = take_recipient_string(cur, unicode)?;
        } else if address_type == 0x6 || address_type == 0x7 {
            // PersonalDistributionList1/2: EntryId + SearchKey.
            let entry_len = usize::from(cur.take_u16_le()?);
            let _ = cur.take_bytes(entry_len)?;
            let search_len = usize::from(cur.take_u16_le()?);
            let _ = cur.take_bytes(search_len)?;
        } else if address_type == 0x0 && flags & 0x8000 != 0 {
            out.address_type = take_recipient_string(cur, unicode)?;
        }
        if has(0x0008) {
            out.email = take_recipient_string(cur, unicode)?;
        }
        if has(0x0010) {
            out.display_name = take_recipient_string(cur, unicode)?;
        }
        if has(0x0400) {
            let _simple = take_recipient_string(cur, unicode)?;
        }
        if has(0x0020) {
            let _transmittable = take_recipient_string(cur, unicode)?;
        }
        let column_count = usize::from(cur.take_u16_le()?);
        for index in 0..column_count {
            // A row that declares more columns than the request listed is
            // malformed; stop decoding it rather than guess value widths
            // (the row is bounded by RecipientRowSize, so the chain stays
            // aligned either way).
            let Some(tag) = columns.get(index) else {
                break;
            };
            let value = crate::mapi::data::PropertyValue::decode_row(cur, tag)?;
            let text = match value {
                crate::mapi::data::PropertyValue::String(s)
                | crate::mapi::data::PropertyValue::String8(s) => s,
                _ => continue,
            };
            match tag.property_id {
                SMTP_ADDRESS_PROP => {
                    out.column_smtp_address = Some(text);
                }
                crate::mapi::store::PR_EMAIL_ADDRESS => {
                    out.column_email_address = Some(text);
                }
                crate::mapi::store::PR_DISPLAY_NAME if out.display_name.trim().is_empty() => {
                    out.display_name = text;
                }
                _ => {}
            }
        }
        Ok(out)
    }
}

/// Read one NUL-terminated recipient-row string ([MS-OXCDATA] §2.8.3.2):
/// UTF-16LE when the `U` flag is set, else a single-byte character set.
fn take_recipient_string(cur: &mut Buf<'_>, unicode: bool) -> Result<String, DecodeError> {
    if unicode {
        let mut units = Vec::new();
        loop {
            let unit = cur.take_u16_le()?;
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        Ok(String::from_utf16_lossy(&units))
    } else {
        let mut bytes = Vec::new();
        loop {
            let byte = cur.take_u8()?;
            if byte == 0 {
                break;
            }
            bytes.push(byte);
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// One `ModifyRecipientRow` ([MS-OXCROPS] §2.2.6.5.1.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifyRecipientRow {
    pub row_id: u32,
    /// `PidTagRecipientType`: 1 = To, 2 = Cc, 3 = Bcc ([MS-OXOMSG] §2.2.3.1.2).
    pub recipient_type: u8,
    /// `None` for a zero-size row, which removes the recipient with this id.
    pub row: Option<RecipientRow>,
}

/// Upper bound on one recipient string (address or display name) inside a
/// `RecipientRow`, in UTF-16 code units. A `RecipientRow` is framed by a 16-bit
/// `RecipientRowSize`, so an unbounded string cannot be represented; 4,096
/// units (8 KiB) per field keeps the whole row far below that ceiling while
/// staying far above any real address or display name.
pub const MAX_RECIPIENT_STRING_UNITS: usize = 4096;

/// Append `s` as UTF-16LE code units followed by a NUL terminator, taking whole
/// chars only (never splitting a surrogate pair) and stopping once `max_units`
/// code units are used.
fn push_utf16_nul(out: &mut Vec<u8>, s: &str, max_units: usize) {
    let mut units = 0usize;
    for ch in s.chars() {
        // A `RecipientRow` string is NUL-terminated ([MS-OXCDATA] §2.8.3.2);
        // an embedded NUL in a display name or address would terminate the
        // field early and make the client read the tail as the next column.
        // Truncate at the first NUL so the row stays well-formed.
        if ch == '\0' {
            break;
        }
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        let mut buf = [0u16; 2];
        for unit in ch.encode_utf16(&mut buf) {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        units += width;
    }
    out.extend_from_slice(&0u16.to_le_bytes());
}

/// Encode one `RecipientRow` ([MS-OXCDATA] §2.8.3): Unicode SMTP row with an
/// optional display name and no extra columns.
pub fn encode_recipient_row(name: &str, email: &str, out: &mut Vec<u8>) {
    // U (0x0200) | D (0x0010) when named | E (0x0008) | Type SMTP (0x0003).
    let mut flags: u16 = 0x0200 | 0x0008 | 0x0003;
    if !name.trim().is_empty() {
        flags |= 0x0010;
    }
    out.extend_from_slice(&flags.to_le_bytes());
    push_utf16_nul(out, email, MAX_RECIPIENT_STRING_UNITS);
    if !name.trim().is_empty() {
        push_utf16_nul(out, name, MAX_RECIPIENT_STRING_UNITS);
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // RecipientColumnCount
    // RecipientProperties is a PropertyRow ([MS-OXCDATA] §2.8.3.2), and every
    // PropertyRow starts with a Flag byte (§2.8.1.1). With zero columns the
    // row still carries the StandardPropertyRow flag (0x00) and no values;
    // omitting it makes the client read the next row's bytes as the flag.
    out.push(0x00);
}

/// Encode one `ReadRecipientRow` ([MS-OXCROPS] §2.2.6.6.2.1):
///   `RowId(4 LE) · RecipientType(1) · CodePageId(2 LE) · Reserved(2) = 0 ·
///    RecipientRowSize(2 LE) · RecipientRow(variable)`.
///
/// `RowId` is the client-assigned recipient id; `RecipientType` is
/// `PidTagRecipientType` (1 = To, 2 = Cc, 3 = Bcc, [MS-OXOMSG] §2.2.3.1.2).
pub fn encode_read_recipient_row(
    row_id: u32,
    recipient_type: u8,
    name: &str,
    email: &str,
    out: &mut Vec<u8>,
) {
    // The encoder truncates each string to `MAX_RECIPIENT_STRING_UNITS`, so the
    // capacity is capped at that width (2 bytes per UTF-16 unit) instead of
    // scaling with the (backend-authored, unbounded) input length.
    let cap = 16 + 4 * MAX_RECIPIENT_STRING_UNITS;
    let mut row = Vec::with_capacity(cap.min(16 + email.len() + name.len()));
    encode_recipient_row(name, email, &mut row);
    out.extend_from_slice(&row_id.to_le_bytes());
    out.push(recipient_type);
    // CodePageId only applies to non-Unicode rows; the row above sets the U
    // flag, so the client ignores it. 1252 matches RopCreateMessage.
    out.extend_from_slice(&1252u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // Reserved: MUST be 0
    out.extend_from_slice(&u16::try_from(row.len()).unwrap_or(u16::MAX).to_le_bytes());
    out.extend_from_slice(&row);
}

/// `RopModifyRecipients` (0x0E) request body (MS-OXCROPS §2.2.6.5.1).
/// `ColumnCount` `PropertyTag` columns, then `RowCount` `ModifyRecipientRow`
/// entries. Each row (MS-OXCROPS §2.2.6.5.1.1) is `RowId` + `RecipientType` +
/// `RecipientRowSize` + that many `RecipientRow` bytes; walking them keeps the
/// cursor byte-aligned so a trailing ROP is not swallowed by `take_remaining`.
#[derive(Debug, Clone)]
pub struct RopModifyRecipientsRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    pub rows: Vec<ModifyRecipientRow>,
}

impl RopModifyRecipientsRequest {
    /// Upper bound on rows per request ([MS-OXCMSG] §2.2.3.5.1: < 0x7FEF).
    const MAX_ROWS: usize = 0x7FEF;

    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let column_count = usize::from(cur.take_u16_le()?);
        if column_count > 0x7FEF {
            return Err(DecodeError::ExcessLength);
        }
        let mut columns = Vec::with_capacity(column_count.min(16));
        for _ in 0..column_count {
            columns.push(crate::mapi::data::PropertyTag::decode(cur)?);
        }
        let row_count = usize::from(cur.take_u16_le()?);
        if row_count > Self::MAX_ROWS {
            return Err(DecodeError::ExcessLength);
        }
        let mut rows = Vec::with_capacity(row_count.min(32));
        for _ in 0..row_count {
            let row_id = cur.take_u32_le()?;
            let recipient_type = cur.take_u8()?;
            let recipient_row_size = usize::from(cur.take_u16_le()?);
            let row_bytes = cur.take_bytes(recipient_row_size)?;
            let row = if recipient_row_size == 0 {
                None
            } else {
                let mut sub = Buf::new(row_bytes);
                Some(RecipientRow::decode(&mut sub, &columns)?)
            };
            rows.push(ModifyRecipientRow {
                row_id,
                recipient_type,
                row,
            });
        }
        Ok(Self {
            logon_id,
            input_handle_index,
            rows,
        })
    }
}

/// `RopUpdateDeferredActionMessages` (0x57) request body (MS-OXCROPS §2.2.4.10.1).
/// `ServerEntryIdSize` + `ServerEntryId`, then `ClientEntryIdSize` + `ClientEntryId`.
pub struct RopUpdateDeferredActionMessagesRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
}

impl RopUpdateDeferredActionMessagesRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let server_size = usize::from(cur.take_u16_le()?);
        let _ = cur.take_bytes(server_size)?;
        let client_size = usize::from(cur.take_u16_le()?);
        let _ = cur.take_bytes(client_size)?;
        Ok(Self {
            logon_id,
            input_handle_index,
        })
    }
}

/// `RopSetCollapseState` (0x6C) request body (MS-OXCROPS §2.2.5.19.1).
/// `CollapseStateSize` + variable `CollapseState`.
pub struct RopSetCollapseStateRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    /// The opaque client-defined collapse state, persisted on the table
    /// handle so `RopGetCollapseState` can echo it back.
    pub collapse_state: Vec<u8>,
}

impl RopSetCollapseStateRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let size = usize::from(cur.take_u16_le()?);
        let collapse_state = cur.take_bytes(size)?.to_vec();
        Ok(Self {
            logon_id,
            input_handle_index,
            collapse_state,
        })
    }
}

/// `RopWriteAndCommitStream` (0x90) request body (MS-OXCROPS §2.2.9.12.1).
/// `DataSize` + variable `Data`.
pub struct RopWriteAndCommitStreamRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
    /// The bytes to write at the stream's current cursor.
    pub data: Vec<u8>,
}

impl RopWriteAndCommitStreamRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let size = usize::from(cur.take_u16_le()?);
        let data = cur.take_bytes(size)?.to_vec();
        Ok(Self {
            logon_id,
            input_handle_index,
            data,
        })
    }
}

/// `RopSetLocalReplicaMidsetDeleted` (0x93) request body (MS-OXCROPS §2.2.10.2).
/// `DataSize` bounds the `LongTermIdRangeCount` + `LongTermIdRanges` payload
/// that follows; consume exactly that many bytes so a trailing ROP survives.
pub struct RopSetLocalReplicaMidsetDeletedRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
}

impl RopSetLocalReplicaMidsetDeletedRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        let data_size = usize::from(cur.take_u16_le()?);
        let _ = cur.take_bytes(data_size)?;
        Ok(Self {
            logon_id,
            input_handle_index,
        })
    }
}

/// `RopGetPerUserLongTermIds` (0x60) request body ([MS-OXCROPS] §2.2.3.10.1).
/// `DatabaseGuid` (16 bytes) only; `LongTermIdCount`/`LongTermIds` are
/// response-only.
pub struct RopGetPerUserLongTermIdsRequest {
    pub logon_id: u8,
    pub input_handle_index: u8,
}

impl RopGetPerUserLongTermIdsRequest {
    pub fn decode(cur: &mut Buf<'_>) -> Result<Self, DecodeError> {
        let (logon_id, input_handle_index) = decode_header3(cur)?;
        // §2.2.3.10.1: the body is LogonId · InputHandleIndex · DatabaseGuid
        // (16). There is NO trailing field; consuming one would desynchronise
        // every following ROP in the same Execute chain.
        let _database_guid: &[u8] = cur.take_bytes(16)?;
        Ok(Self {
            logon_id,
            input_handle_index,
        })
    }
}

/// Drive EVERY ROP request decoder over `data` at the cursor offsets a real
/// ROP frame can present (body at byte 0, or behind a 2-4 byte header).
///
/// Decode-only: it never executes a handler and never touches a session. The
/// `mapi_rop` fuzz target and the junk-parameter regression test share this
/// ONE table, so a decoder missing here is not fuzzed.
/// `tests::mapi_rop_fuzz_target_covers_every_dispatched_decoder` keeps the
/// table in sync with the `Execute` dispatcher in `handler.rs`.
#[doc(hidden)]
pub fn decode_every_rop_body(data: &[u8]) {
    macro_rules! decode {
        ($ty:ty, $method:ident $(, $arg:expr)*) => {
            for skip in [0usize, 2, 3, 4] {
                if let Some(rest) = data.get(skip..) {
                    let mut buf = Buf::new(rest);
                    let _ = <$ty>::$method(&mut buf $(, $arg)*);
                }
            }
        };
    }
    decode!(RopCommitStreamRequest, decode_after_ropid);
    decode!(RopCopyFolderRequest, decode);
    decode!(RopCopyPropertiesRequest, decode);
    decode!(RopCopyToRequest, decode);
    decode!(RopCreateBookmarkRequest, decode);
    decode!(RopCreateFolderRequest, decode);
    decode!(RopCreateMessageRequest, decode);
    decode!(RopDeleteAttachmentRequest, decode_after_ropid);
    decode!(RopDeleteFolderRequest, decode);
    decode!(RopDeleteMessagesRequest, decode);
    decode!(RopDeletePropertiesRequest, decode);
    decode!(
        RopFastTransferDestinationConfigureRequest,
        decode_after_ropid
    );
    decode!(
        RopFastTransferDestinationPutBufferRequest,
        decode_after_ropid
    );
    decode!(RopFastTransferSourceCopyFolderRequest, decode);
    decode!(RopFastTransferSourceCopyMessagesRequest, decode);
    decode!(RopFastTransferSourceCopyPropertiesRequest, decode);
    decode!(RopFastTransferSourceCopyToRequest, decode);
    decode!(RopFastTransferSourceGetBufferRequest, decode);
    decode!(RopFindRowRequest, decode);
    decode!(RopFreeBookmarkRequest, decode);
    decode!(RopGetAttachmentTableRequest, decode_body, 0u8, 0u8);
    decode!(RopGetMessageStatusRequest, decode);
    decode!(RopGetNamesFromPropertyIdsRequest, decode);
    decode!(RopGetPerUserLongTermIdsRequest, decode);
    decode!(RopOptionsDataRequest, decode);
    decode!(RopTellVersionRequest, decode);
    decode!(RopProgressRequest, decode);
    decode!(RopGetPropertiesAllRequest, decode);
    decode!(RopGetPropertiesSpecificRequest, decode);
    decode!(RopGetPropertyIdsFromNamesRequest, decode);
    decode!(RopGetReceiveFolderRequest, decode);
    decode!(RopGetRulesPermissionsTableRequest, decode);
    decode!(RopGetSearchCriteriaRequest, decode);
    decode!(RopGetStatusRequest, decode);
    decode!(RopGetStreamSizeRequest, decode_after_ropid);
    decode!(RopGetValidAttachmentsRequest, decode_after_ropid);
    decode!(RopLogonRequest, decode);
    decode!(RopModifyPermissionsRequest, decode);
    decode!(RopModifyRecipientsRequest, decode);
    decode!(RopModifyRulesRequest, decode);
    decode!(RopMoveCopyMessagesRequest, decode_after_ropid);
    decode!(RopMoveFolderRequest, decode);
    decode!(RopOpenAttachmentRequest, decode_body, 0u8, 0u8);
    decode!(RopOpenEmbeddedMessageRequest, decode);
    decode!(RopOpenFolderRequest, decode);
    decode!(RopOpenMessageRequest, decode);
    decode!(RopOpenStreamRequest, decode_body, 0u8, 0u8);
    decode!(RopOpenTableRequest, decode_body);
    decode!(RopQueryNamedPropertiesRequest, decode);
    decode!(RopQueryPositionRequest, decode);
    decode!(RopQueryRowsRequest, decode);
    decode!(RopReadRecipientsRequest, decode);
    decode!(RopReadStreamRequest, decode_after_ropid);
    decode!(RopRegisterNotificationRequest, decode);
    decode!(RopReleaseRequest, decode);
    decode!(RopReloadCachedInformationRequest, decode);
    decode!(RopResetTableRequest, decode);
    decode!(RopRestrictRequest, decode);
    decode!(RopSaveChangesAttachmentRequest, decode_after_ropid);
    decode!(RopSaveChangesMessageRequest, decode, 0u8);
    decode!(RopSeekRowBookmarkRequest, decode);
    decode!(RopSeekRowFractionalRequest, decode);
    decode!(RopSeekRowRequest, decode);
    decode!(RopSeekStreamRequest, decode_after_ropid);
    decode!(RopSetCollapseStateRequest, decode);
    decode!(RopSetColumnsRequest, decode);
    decode!(RopSetLocalReplicaMidsetDeletedRequest, decode);
    decode!(RopSetMessageReadFlagRequest, decode);
    decode!(RopSetPropertiesRequest, decode);
    decode!(RopSetReadFlagsRequest, decode);
    decode!(RopSetSearchCriteriaRequest, decode);
    decode!(RopSetStreamSizeRequest, decode_after_ropid);
    decode!(RopSortTableRequest, decode);
    decode!(RopSubmitMessageRequest, decode_after_ropid);
    decode!(RopSynchronizationConfigureRequest, decode_after_ropid);
    decode!(RopSynchronizationImportDeletesRequest, decode_after_ropid);
    decode!(
        RopSynchronizationImportHierarchyChangeRequest,
        decode_after_ropid
    );
    decode!(
        RopSynchronizationImportMessageChangeRequest,
        decode_after_ropid
    );
    decode!(
        RopSynchronizationImportMessageMoveRequest,
        decode_after_ropid
    );
    decode!(
        RopSynchronizationImportReadStateChangesRequest,
        decode_after_ropid
    );
    decode!(RopTransportSendRequest, decode_after_ropid);
    decode!(RopUpdateDeferredActionMessagesRequest, decode);
    decode!(RopWriteAndCommitStreamRequest, decode);
    decode!(RopWriteStreamRequest, decode_after_ropid);
}

#[cfg(test)]
mod tests;
