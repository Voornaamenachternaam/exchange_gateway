// src/mapi/fxics_apply.rs
//
// MS-OXCFXICS FastTransfer UPLOAD apply: turn a client's incremental-change
// stream (the bytes accumulated by `RopFastTransferDestinationPutBuffer`) into
// JMAP `Email/set` writes against Stalwart.
//
// The contract is FAIL-CLOSED. A synchronization upload may only be
// acknowledged (`ReturnValue = Success`) once every mutation it carries has
// been confirmed by the backend. Anything the gateway cannot apply — a message
// that is not in the target collection (a new message: the gateway has no
// stable MAPI identity to hand back for it), a recipient/attachment or body
// change (JMAP `Email` content is immutable, RFC 8621 §4.6), a backend
// rejection, a failed folder enumeration — answers a typed error so the
// client retries instead of losing the change silently.
//
// The two conditions that are NOT failures:
//   * An item the stream references that no longer exists in the collection
//     (RFC 8620 §5.3 `notFound`): the postcondition of a flag change, delete
//     or move is vacuous, so it is counted as `absent` and the upload
//     continues. The folder enumeration itself failing IS a failure — that is
//     the case that used to mask every item as "skipped".
//   * A cell that carries only identity/derived state the gateway itself
//     synthesised on download (change key, entry id, message size, ...):
//     echoing it back is not a user mutation.

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use std::collections::HashMap;

use secrecy::SecretString;

use crate::jmap::{EmailSetOutcome, JmapClient};
use crate::mapi::data::PropertyType;
use crate::mapi::fxics::{FxEvent, Marker, Tokenizer};
use crate::mapi::rops::DecodeError;
use crate::mapi::session::FolderKind;
use crate::mapi::store;
use crate::mapi::store::msgflag;

/// Why a FastTransfer upload was not applied in full.
#[derive(Debug, thiserror::Error)]
pub enum FxApplyError {
    /// The byte stream itself is malformed (unbalanced markers, truncated
    /// value, unknown token). The client must resend a well-formed stream.
    #[error("malformed FastTransfer stream: {0}")]
    Decode(#[from] DecodeError),
    /// The stream parsed but one or more mutations could not be applied. The
    /// message is safe for logs; the client only sees a typed ROP failure.
    #[error("FastTransfer upload was not applied: {0}")]
    Incomplete(String),
}

/// Counters for the `tracing::debug` summary. Never surfaced to the client.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FxApplyReport {
    pub events: u32,
    pub reads_applied: u32,
    pub deletes_applied: u32,
    pub changes_applied: u32,
    pub moves_applied: u32,
    /// Items the stream referenced that were already absent. Their
    /// postcondition holds, so this is not an error.
    pub absent: u32,
    /// Associated (FAI) messages skipped: they are per-client view state, not
    /// mailbox content.
    pub fai_skipped: u32,
}

/// Everything the apply needs from the ROP context. Grouped so the entry point
/// stays under clippy's argument-count threshold.
pub struct FxUploadCtx<'a> {
    pub jc: Option<&'a JmapClient>,
    pub password: Option<&'a SecretString>,
    pub username: &'a str,
    pub parent_backend_id: &'a str,
    pub kind: FolderKind,
    /// `SourceOperation` from the configure; `0` = sniff the stream root.
    pub source_operation: u8,
}

/// One message inside a `messageList`/`messageContent`/`IncrSyncChg` stream.
#[derive(Debug, Default)]
pub(crate) struct FxMessage {
    pub cells: Vec<(u32, Vec<u8>)>,
    /// `StartFaiMsg`: an associated message (per-client view state). The
    /// gateway has no associated-message store, and it is not user content, so
    /// it is skipped rather than failed.
    pub fai: bool,
    /// Whether a recipient/embedded/attachment sub-object was seen. Those are
    /// not patchable on a stored `Email` (RFC 8621 §4.6).
    pub sub_objects: bool,
    /// Set for a message parsed out of a source-stream root (`messageList`,
    /// `messageContent`, `folderContent`). In those roots `PR_FOLDER_ID` /
    /// `PR_PARENT_FOLDER_ID` are ordinary properties describing where the
    /// message lives, NOT an ICS move directive, so they must not be read as
    /// a destination folder.
    pub from_source_stream: bool,
}

/// One top-level span of the upload stream.
#[derive(Debug)]
pub(crate) enum FxOp {
    Read(Vec<(u64, bool)>),
    Delete(Vec<u64>),
    Change(Vec<FxMessage>),
}

impl FxOp {
    fn is_empty(&self) -> bool {
        match self {
            FxOp::Read(p) => p.is_empty(),
            FxOp::Delete(m) => m.is_empty(),
            FxOp::Change(c) => c.is_empty(),
        }
    }
}

impl FxMessage {
    fn push(&mut self, tag: u32, bytes: Vec<u8>) {
        self.cells.push((tag, bytes));
    }

    /// The MAPI message id the gateway itself emitted on download, if present.
    pub(crate) fn mid(&self) -> Option<u64> {
        self.cells
            .iter()
            .find(|(t, _)| fx_is_mid_cell(*t))
            .and_then(|(_, b)| fx_decode_raw_mid(b))
    }

    /// A content-bearing property the gateway cannot patch on a stored
    /// `Email` (JMAP keeps the MIME body immutable). Returns a short label for
    /// the failure message.
    pub(crate) fn unsupported_content(&self) -> Option<&'static str> {
        for (tag, _) in &self.cells {
            let pid = ((tag >> 16) & 0xFFFF) as u16;
            // 0x8000..0xFFFE are named properties (categories, retention,
            // ...). The gateway has no named-property store, so a write to one
            // is a mutation it cannot persist.
            if pid >= 0x8000 {
                return Some("named property");
            }
            match pid {
                store::PR_BODY => return Some("message body"),
                store::PR_BODY_HTML => return Some("HTML body"),
                store::PR_RTF_COMPRESSED => return Some("RTF body"),
                store::PR_ATTACH_DATA_BIN => return Some("attachment content"),
                _ => {}
            }
        }
        None
    }

    /// Build the `Email/set` `update` value (the inner `{ field: value }`
    /// object) for the cleanly-mappable scalar properties. `Err` means a
    /// property the gateway does translate was present in a shape it cannot
    /// decode — fail closed rather than drop it.
    pub(crate) fn to_jmap_patch(&self) -> Result<Option<serde_json::Value>, &'static str> {
        let mut patch = serde_json::Map::new();
        for (tag, bytes) in &self.cells {
            let property_type = PropertyType::from_u16((tag & 0xFFFF) as u16);
            let property_id = ((tag >> 16) & 0xFFFF) as u16;
            match property_id {
                store::PR_SUBJECT => {
                    if !matches!(
                        property_type,
                        PropertyType::PTYP_STRING | PropertyType::PTYP_STRING8
                    ) {
                        return Err("subject");
                    }
                    let s = fx_decode_string(property_type, bytes).ok_or("subject")?;
                    patch.insert("subject".to_string(), serde_json::Value::String(s));
                }
                store::PR_MESSAGE_FLAGS => {
                    if property_type != PropertyType::PTYP_INTEGER32 {
                        return Err("message flags");
                    }
                    let flags = fx_decode_i32(bytes).ok_or("message flags")?;
                    // [MS-OXCMSG] §2.2.1.6: only mfRead (0x00000001) is a
                    // client decision; the other bits are server-owned.
                    let read = flags & msgflag::READ as i32 != 0;
                    patch.insert("keywords/$seen".to_string(), json_seen(read));
                }
                store::PR_READ => {
                    if property_type != PropertyType::PTYP_BOOLEAN {
                        return Err("read flag");
                    }
                    let read = fx_decode_bool(bytes).ok_or("read flag")?;
                    patch.insert("keywords/$seen".to_string(), json_seen(read));
                }
                store::PR_FLAG_STATUS => {
                    if property_type != PropertyType::PTYP_INTEGER32 {
                        return Err("flag status");
                    }
                    // MS-OXOFLAG §2.2.1.1: 0x02 followupFlagged sets the flag.
                    let v = fx_decode_i32(bytes).ok_or("flag status")?;
                    patch.insert("keywords/$flagged".to_string(), json_seen(v == 0x02));
                }
                store::PR_IMPORTANCE => {
                    if property_type != PropertyType::PTYP_INTEGER32 {
                        return Err("importance");
                    }
                    let v = fx_decode_i32(bytes).ok_or("importance")?;
                    patch.insert("keywords/$important".to_string(), json_seen(v == 2));
                }
                _ => {}
            }
        }
        if patch.is_empty() {
            Ok(None)
        } else {
            Ok(Some(serde_json::Value::Object(patch)))
        }
    }

    /// The destination folder of a cross-folder move, when the bag carries a
    /// `PR_FOLDER_ID`/`PR_PARENT_FOLDER_ID` that differs from the parent of
    /// this upload.
    ///
    /// `Err` when such a cell is present but does not decode as a 64-bit
    /// folder id: treating it as "no move" would silently apply the rest of
    /// the change and drop the move.
    pub(crate) fn move_dest_mid(&self, parent_mid: u64) -> Result<Option<u64>, &'static str> {
        for (tag, bytes) in &self.cells {
            let pid = ((tag >> 16) & 0xFFFF) as u16;
            if pid != store::PR_FOLDER_ID && pid != store::PR_PARENT_FOLDER_ID {
                continue;
            }
            let mid = fx_decode_raw_mid(bytes).ok_or("move destination")?;
            return Ok((mid != 0 && mid != parent_mid).then_some(mid));
        }
        Ok(None)
    }
}

fn json_seen(value: bool) -> serde_json::Value {
    if value {
        serde_json::json!(true)
    } else {
        serde_json::Value::Null
    }
}

// ---- parsing ---------------------------------------------------------------

// Meta-property tags ([MS-OXCFXICS] §2.2.1.3, §2.2.4.1.5). A meta-property is
// serialized like a `propValue` element, so the tokenizer yields it as a
// property cell; the tag value (property id + declared type) identifies it.
const META_TAG_DN_PREFIX: u32 = 0x4008_001E;
const META_TAG_EC_WARNING: u32 = 0x400F_0003;
const META_TAG_NEW_FX_FOLDER: u32 = 0x4011_0102;
const META_TAG_FX_DEL_PROP: u32 = 0x4016_0003;
const META_TAG_IDSET_NO_LONGER_IN_SCOPE: u32 = 0x4021_0102;
const META_TAG_IDSET_READ: u32 = 0x402D_0102;
const META_TAG_IDSET_UNREAD: u32 = 0x402E_0102;
const META_TAG_IDSET_DELETED: u32 = 0x67E5_0102;
const META_TAG_IDSET_EXPIRED: u32 = 0x6793_0102;

/// Every IDSET-bearing meta-property. An IDSET is REPLID+GLOBSET encoded and
/// the gateway's download never publishes a REPLID (it identifies items by the
/// 64-bit `PR_MID`), so no client can send an IDSET that resolves here: fail
/// closed instead of applying nothing.
const IDSET_META_TAGS: [u32; 5] = [
    META_TAG_IDSET_NO_LONGER_IN_SCOPE,
    META_TAG_IDSET_READ,
    META_TAG_IDSET_UNREAD,
    META_TAG_IDSET_DELETED,
    META_TAG_IDSET_EXPIRED,
];

/// The root element of an uploadable FastTransfer stream, selected by the
/// `SourceOperation` the client set on `RopFastTransferDestinationConfigure`
/// ([MS-OXCFXICS] §2.2.3.1.2.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UploadRoot {
    /// `CopyTo` (0x01) with a Folder input: `folderContent`.
    FolderContent,
    /// `CopyProperties` (0x02): `messageContent` (Message input) or
    /// `attachmentContent` (Attachment input).
    MessageContent,
    /// `CopyMessages` (0x03): `messageList`.
    MessageList,
    /// `CopyFolder` (0x04): `topFolder`.
    TopFolder,
}

impl UploadRoot {
    /// `None` for a `SourceOperation` the spec does not define — §3.2.5.8.2.1
    /// requires the server to stop execution of the ROP for it.
    pub(crate) fn from_source_operation(op: u8) -> Option<Self> {
        Some(match op {
            0x01 => Self::FolderContent,
            0x02 => Self::MessageContent,
            0x03 => Self::MessageList,
            0x04 => Self::TopFolder,
            _ => return None,
        })
    }
}

/// Message bags collected from a source-stream root (`messageList`,
/// `messageContent`, `folderContent`).
#[derive(Default)]
struct SourceAccum {
    messages: Vec<FxMessage>,
    current: Option<FxMessage>,
    /// Non-zero while inside a recipient / attachment / embedded-message
    /// sub-object; those cells are not message properties.
    sub_depth: u32,
}

impl SourceAccum {
    fn finish_current(&mut self) {
        if let Some(msg) = self.current.take()
            && (!msg.cells.is_empty() || msg.sub_objects)
        {
            self.messages.push(msg);
        }
    }
}

/// Tokenise an upload stream into typed ops.
///
/// `source_operation` is the `RopFastTransferDestinationConfigure`
/// `SourceOperation` byte; `0` (or any undefined value, e.g. a
/// `RopSynchronizationConfigure` handle) falls back to sniffing the first
/// marker. Pure (no I/O) so the whole marker/property matrix is unit-testable
/// without a backend.
pub(crate) fn parse_fxics_upload(
    buffer: &[u8],
    source_operation: u8,
) -> Result<(Vec<FxOp>, u32), FxApplyError> {
    let Some(root) = UploadRoot::from_source_operation(source_operation) else {
        return parse_sniffed_upload(buffer);
    };
    match root {
        UploadRoot::TopFolder => Err(FxApplyError::Incomplete(
            "a top-level folder upload (CopyFolder) would create a folder; MAPI folder \
             creation is not supported by this gateway"
                .to_string(),
        )),
        UploadRoot::MessageList | UploadRoot::MessageContent | UploadRoot::FolderContent => {
            parse_source_stream(buffer, root)
        }
    }
}

/// Resolve the root from the first marker when the client did not declare a
/// usable `SourceOperation`.
fn parse_sniffed_upload(buffer: &[u8]) -> Result<(Vec<FxOp>, u32), FxApplyError> {
    let mut tok = Tokenizer::new(buffer);
    let first = tok.next_event().map_err(FxApplyError::Decode)?;
    match &first {
        None => Ok((Vec::new(), 0)),
        Some(FxEvent::Marker(
            Marker::IncrSyncChg
            | Marker::IncrSyncChgPartial
            | Marker::IncrSyncDel
            | Marker::IncrSyncRead
            | Marker::IncrSyncEnd,
        )) => parse_contents_sync(buffer).map_err(FxApplyError::Decode),
        Some(FxEvent::Marker(Marker::StartMessage | Marker::StartFaiMsg)) => {
            parse_source_stream(buffer, UploadRoot::MessageList)
        }
        Some(FxEvent::Marker(Marker::StartTopFld | Marker::StartSubFld)) => {
            parse_fxics_upload(buffer, 0x04)
        }
        _ => parse_source_stream(buffer, UploadRoot::MessageContent),
    }
}

fn parse_source_stream(buffer: &[u8], root: UploadRoot) -> Result<(Vec<FxOp>, u32), FxApplyError> {
    let mut tok = Tokenizer::new(buffer);
    let mut events: u32 = 0;
    let mut acc = SourceAccum::default();
    if root == UploadRoot::MessageContent {
        // `messageContent` is the message itself: no StartMessage/EndMessage
        // wrapper.
        acc.current = Some(FxMessage {
            from_source_stream: true,
            ..FxMessage::default()
        });
    }
    while let Some(ev) = tok.next_event().map_err(FxApplyError::Decode)? {
        events = events.saturating_add(1);
        feed_source_event(ev, root, &mut acc)?;
    }
    acc.finish_current();
    tok.assert_complete().map_err(FxApplyError::Decode)?;
    let mut ops = Vec::new();
    if !acc.messages.is_empty() {
        ops.push(FxOp::Change(acc.messages));
    }
    Ok((ops, events))
}

/// Fold one event of a source-root stream into `acc`
/// ([MS-OXCFXICS] §2.2.4.2 `messageList` / `messageContent` / `folderContent`).
fn feed_source_event(
    ev: FxEvent,
    root: UploadRoot,
    acc: &mut SourceAccum,
) -> Result<(), FxApplyError> {
    match ev {
        FxEvent::Marker(m) => match m {
            Marker::StartMessage | Marker::StartFaiMsg => {
                if acc.current.is_some() {
                    return Err(FxApplyError::Decode(DecodeError::InvalidValue));
                }
                acc.current = Some(FxMessage {
                    fai: matches!(m, Marker::StartFaiMsg),
                    from_source_stream: true,
                    ..FxMessage::default()
                });
                acc.sub_depth = 0;
                Ok(())
            }
            Marker::EndMessage => {
                let Some(msg) = acc.current.take() else {
                    return Err(FxApplyError::Decode(DecodeError::InvalidValue));
                };
                acc.messages.push(msg);
                acc.sub_depth = 0;
                Ok(())
            }
            Marker::StartRecip | Marker::NewAttach | Marker::StartEmbed => {
                let Some(msg) = acc.current.as_mut() else {
                    return Err(FxApplyError::Incomplete(
                        "recipient/attachment content outside a message cannot be applied"
                            .to_string(),
                    ));
                };
                msg.sub_objects = true;
                acc.sub_depth = acc.sub_depth.saturating_add(1);
                Ok(())
            }
            Marker::EndToRecip | Marker::EndAttach | Marker::EndEmbed => {
                acc.sub_depth = acc.sub_depth.saturating_sub(1);
                Ok(())
            }
            Marker::StartTopFld | Marker::StartSubFld => Err(FxApplyError::Incomplete(
                "a folder upload would create a folder; MAPI folder creation is not \
                 supported by this gateway"
                    .to_string(),
            )),
            Marker::EndFolder => Err(FxApplyError::Decode(DecodeError::InvalidValue)),
            // Stream-level metadata that carries no mailbox mutation.
            Marker::IncrSyncEnd
            | Marker::IncrSyncStateBegin
            | Marker::IncrSyncStateEnd
            | Marker::IncrSyncProgressMode
            | Marker::IncrSyncProgressPerMsg
            | Marker::IncrSyncGroupInfo
            | Marker::FxErrorInfo => Ok(()),
            Marker::IncrSyncChg
            | Marker::IncrSyncChgPartial
            | Marker::IncrSyncDel
            | Marker::IncrSyncRead
            | Marker::IncrSyncMessage
            | Marker::Unknown(_) => Err(FxApplyError::Incomplete(
                "incremental-sync markers are not valid in a source-stream upload".to_string(),
            )),
        },
        FxEvent::Property { tag, bytes } => {
            if IDSET_META_TAGS.contains(&tag) {
                return Err(FxApplyError::Incomplete(
                    "an IDSET-based change (REPLID/GLOBSET) cannot be resolved by this gateway, \
                     which identifies items by 64-bit message id"
                        .to_string(),
                ));
            }
            match tag {
                // §2.2.4.1.5.6: MUST be ignored on receipt.
                META_TAG_DN_PREFIX | META_TAG_EC_WARNING => Ok(()),
                META_TAG_NEW_FX_FOLDER => Err(FxApplyError::Incomplete(
                    "MetaTagNewFXFolder describes a folder to create, which is not supported"
                        .to_string(),
                )),
                // §2.2.4.1.5.1: "delete these subobjects". Removing recipients
                // or attachments from a stored message is a content mutation
                // JMAP cannot express.
                META_TAG_FX_DEL_PROP => {
                    if let Some(msg) = acc.current.as_mut() {
                        msg.sub_objects = true;
                    }
                    Ok(())
                }
                _ => match acc.current.as_mut() {
                    Some(msg) if acc.sub_depth == 0 => {
                        msg.push(tag, bytes);
                        Ok(())
                    }
                    // A cell of a recipient/attachment sub-object.
                    Some(_) => Ok(()),
                    // Folder-level properties of `folderContent` describe the
                    // source folder of a CopyTo; the destination already
                    // exists, so they imply no mutation.
                    None if root == UploadRoot::FolderContent => Ok(()),
                    None => Err(FxApplyError::Decode(DecodeError::InvalidValue)),
                },
            }
        }
    }
}

enum SpanState {
    Idle,
    Chg {
        messages: Vec<FxMessage>,
        current: Option<FxMessage>,
        sub_depth: u32,
    },
    Del {
        mids: Vec<u64>,
        /// A cell that is not a resolvable `PR_MID` (e.g. an ICS
        /// `PR_SOURCE_KEY`, an identity this gateway does not model). A
        /// delete span made only of those cannot be applied, so it fails
        /// closed instead of acknowledging a no-op.
        unresolvable: bool,
    },
    Read {
        pairs: Vec<(u64, bool)>,
        pending_mid: Option<u64>,
    },
}

/// Tokenise a `contentsSync` stream into typed ops. Pure (no I/O) so the whole
/// marker and property-class matrix is unit-testable without a backend.
fn parse_contents_sync(buffer: &[u8]) -> Result<(Vec<FxOp>, u32), DecodeError> {
    let mut tok = Tokenizer::new(buffer);
    let mut ops: Vec<FxOp> = Vec::new();
    let mut events: u32 = 0;
    let mut span = SpanState::Idle;

    while let Some(ev) = tok.next_event()? {
        events = events.saturating_add(1);
        match ev {
            FxEvent::Marker(m) => match m {
                Marker::IncrSyncChg | Marker::IncrSyncChgPartial => {
                    close_span(&mut span, &mut ops)?;
                    span = SpanState::Chg {
                        messages: Vec::new(),
                        current: None,
                        sub_depth: 0,
                    };
                }
                Marker::IncrSyncDel => {
                    close_span(&mut span, &mut ops)?;
                    span = SpanState::Del {
                        mids: Vec::new(),
                        unresolvable: false,
                    };
                }
                Marker::IncrSyncRead => {
                    close_span(&mut span, &mut ops)?;
                    span = SpanState::Read {
                        pairs: Vec::new(),
                        pending_mid: None,
                    };
                }
                Marker::IncrSyncEnd => {
                    close_span(&mut span, &mut ops)?;
                    span = SpanState::Idle;
                }
                Marker::IncrSyncMessage | Marker::StartMessage | Marker::StartFaiMsg => {
                    if let SpanState::Chg {
                        messages,
                        current,
                        sub_depth,
                    } = &mut span
                    {
                        finish_message(messages, current);
                        *sub_depth = 0;
                        *current = Some(FxMessage {
                            fai: matches!(m, Marker::StartFaiMsg),
                            ..FxMessage::default()
                        });
                    }
                }
                Marker::StartRecip
                | Marker::StartEmbed
                | Marker::NewAttach
                | Marker::EndToRecip
                | Marker::EndEmbed
                | Marker::EndAttach => {
                    if let SpanState::Chg {
                        current, sub_depth, ..
                    } = &mut span
                        && let Some(msg) = current.as_mut()
                    {
                        if matches!(
                            m,
                            Marker::StartRecip | Marker::StartEmbed | Marker::NewAttach
                        ) {
                            *sub_depth = sub_depth.saturating_add(1);
                            msg.sub_objects = true;
                        } else {
                            *sub_depth = sub_depth.saturating_sub(1);
                        }
                    }
                }
                Marker::EndMessage => {
                    if let SpanState::Chg {
                        messages,
                        current,
                        sub_depth,
                    } = &mut span
                    {
                        finish_message(messages, current);
                        *sub_depth = 0;
                    }
                }
                // Hierarchy-only markers bound a folder-sync upload. Folder
                // mutations arrive through the dedicated folder ROPs
                // (`RopCreateFolder`/`RopDeleteFolder`/`RopMoveFolder`), and
                // the tokenizer's balance check already validated the nesting,
                // so they are context here.
                Marker::StartTopFld
                | Marker::StartSubFld
                | Marker::EndFolder
                | Marker::IncrSyncStateBegin
                | Marker::IncrSyncStateEnd
                | Marker::IncrSyncProgressMode
                | Marker::IncrSyncProgressPerMsg
                | Marker::IncrSyncGroupInfo
                | Marker::FxErrorInfo
                | Marker::Unknown(_) => {}
            },
            FxEvent::Property { tag, bytes } => match &mut span {
                SpanState::Idle => {}
                SpanState::Chg {
                    current, sub_depth, ..
                } => {
                    // A cell inside a recipient/attachment sub-object belongs
                    // to that sub-object; the sub-object itself is recorded on
                    // the message (and refused at apply time).
                    if *sub_depth == 0
                        && let Some(msg) = current.as_mut()
                    {
                        msg.push(tag, bytes);
                    }
                }
                SpanState::Del { mids, unresolvable } => match fx_decode_mid_cell(tag, &bytes) {
                    Some(mid) => mids.push(mid),
                    None => *unresolvable = true,
                },
                SpanState::Read { pairs, pending_mid } => {
                    // §2.2.4.3.22: the read-state element carries
                    // MetaTagIdsetRead/MetaTagIdsetUnread IDSETs, which are
                    // REPLID-based and cannot name a gateway item. Fail closed
                    // instead of acknowledging a read-state change that would
                    // never be applied.
                    if IDSET_META_TAGS.contains(&tag) {
                        return Err(DecodeError::InvalidValue);
                    }
                    let pid = ((tag >> 16) & 0xFFFF) as u16;
                    if pid == store::PR_MID {
                        if let Some(mid) = fx_decode_raw_mid(&bytes) {
                            *pending_mid = Some(mid);
                        }
                    } else {
                        // Only PR_READ / PR_MESSAGE_FLAGS carry the read state.
                        // Decode BEFORE taking the pending mid: an FXICS read
                        // span can interleave unrelated cells between PR_MID
                        // and the flag, and both an eager `take()` and a
                        // catch-all boolean decode would drop or corrupt it.
                        let read = match pid {
                            store::PR_MESSAGE_FLAGS => {
                                fx_decode_i32(&bytes).map(|f| f & msgflag::READ as i32 != 0)
                            }
                            store::PR_READ => fx_decode_bool(&bytes),
                            _ => None,
                        };
                        if let Some(r) = read {
                            // A read-state cell with no preceding PR_MID is a
                            // malformed span: fail closed rather than drop the
                            // change.
                            let Some(mid) = pending_mid.take() else {
                                return Err(DecodeError::InvalidValue);
                            };
                            pairs.push((mid, r));
                        }
                    }
                }
            },
        }
    }

    // A stream with no trailing IncrSyncEnd still flushes its open span (a
    // tolerant client may omit the terminator on a sub-stream); the fail-closed
    // `assert_complete` rejects a structurally broken stream whose start
    // markers were never closed.
    close_span(&mut span, &mut ops)?;
    tok.assert_complete()?;
    Ok((ops, events))
}

/// Move the open message, if any, into its span's finished list.
fn finish_message(messages: &mut Vec<FxMessage>, current: &mut Option<FxMessage>) {
    if let Some(msg) = current.take() {
        messages.push(msg);
    }
}

fn close_span(span: &mut SpanState, ops: &mut Vec<FxOp>) -> Result<(), DecodeError> {
    let taken = std::mem::replace(span, SpanState::Idle);
    match taken {
        SpanState::Idle => {}
        SpanState::Chg {
            mut messages,
            mut current,
            ..
        } => {
            finish_message(&mut messages, &mut current);
            ops.push(FxOp::Change(messages));
        }
        SpanState::Del { mids, unresolvable } => {
            if mids.is_empty() && unresolvable {
                return Err(DecodeError::InvalidValue);
            }
            ops.push(FxOp::Delete(mids));
        }
        SpanState::Read { pairs, pending_mid } => {
            if pending_mid.is_some() {
                return Err(DecodeError::InvalidValue);
            }
            ops.push(FxOp::Read(pairs));
        }
    }
    Ok(())
}

// ---- apply -----------------------------------------------------------------

/// Apply a completed FastTransfer upload stream. See the module docs for the
/// fail-closed contract.
pub async fn apply_fasttransfer_upload(
    ctx: FxUploadCtx<'_>,
    buffer: &[u8],
) -> Result<FxApplyReport, FxApplyError> {
    let (ops, events) = parse_fxics_upload(buffer, ctx.source_operation)?;
    let mut report = FxApplyReport {
        events,
        ..FxApplyReport::default()
    };
    if ops.iter().all(FxOp::is_empty) {
        return Ok(report);
    }
    if ctx.kind != FolderKind::Mail {
        return Err(FxApplyError::Incomplete(format!(
            "destination is a {:?} folder; bulk Email upload applies to mail folders only",
            ctx.kind
        )));
    }
    let (Some(jc), Some(pw)) = (ctx.jc, ctx.password) else {
        return Err(FxApplyError::Incomplete(
            "no JMAP backend is configured for this session".to_string(),
        ));
    };
    let account_id = jc
        .get_account_id(ctx.username, pw)
        .await
        .map_err(|e| FxApplyError::Incomplete(format!("cannot resolve the JMAP account: {e}")))?;
    if account_id.is_empty() {
        return Err(FxApplyError::Incomplete(
            "the JMAP account id is empty".to_string(),
        ));
    }

    // Resolve the mid -> (jmap id, mailboxIds) map once. A failure here used to
    // leave the map empty, which silently turned every item into "skipped".
    let mut mid_to_jmap: HashMap<u64, (String, Vec<String>)> = HashMap::new();
    let list = jc
        .list_email_ids_in_mailbox(&account_id, ctx.parent_backend_id, ctx.username, pw)
        .await
        .map_err(|e| {
            FxApplyError::Incomplete(format!("cannot enumerate the target collection: {e}"))
        })?;
    mid_to_jmap.reserve(list.len());
    for (jid, mids) in list {
        mid_to_jmap.insert(store::message_id_from_jmap(&jid), (jid, mids));
    }

    // Resolve the folder map only when a change declares a cross-folder move.
    let parent_mid = store::folder_id_from_backend(ctx.parent_backend_id);
    // A bag whose move cell does not decode is rejected by `apply_change`;
    // `is_ok_and` keeps the folder map fetch from masking that error.
    let needs_folders = ops.iter().any(|op| match op {
        FxOp::Change(messages) => messages.iter().any(|m| {
            !m.fai
                && !m.from_source_stream
                && m.move_dest_mid(parent_mid).is_ok_and(|d| d.is_some())
        }),
        _ => false,
    });
    let mut folder_mid_to_mailbox: HashMap<u64, String> = HashMap::new();
    if needs_folders {
        let listing = jc
            .query_all_mailboxes(ctx.username, pw)
            .await
            .map_err(|e| {
                FxApplyError::Incomplete(format!("cannot resolve the folder hierarchy: {e}"))
            })?;
        folder_mid_to_mailbox.reserve(listing.mailboxes.len());
        for mbx in listing.mailboxes {
            if let Some(id) = mbx.id.as_deref()
                && !id.is_empty()
            {
                folder_mid_to_mailbox.insert(store::folder_id_from_backend(id), id.to_string());
            }
        }
    }

    let apply = ApplyCtx {
        jc,
        pw,
        username: ctx.username,
        account_id: &account_id,
        parent_mid,
        mid_to_jmap: &mid_to_jmap,
        folder_mid_to_mailbox: &folder_mid_to_mailbox,
    };
    for op in &ops {
        apply.apply_op(op, &mut report).await?;
    }
    tracing::debug!(
        events = report.events,
        reads_applied = report.reads_applied,
        deletes_applied = report.deletes_applied,
        changes_applied = report.changes_applied,
        moves_applied = report.moves_applied,
        absent = report.absent,
        fai_skipped = report.fai_skipped,
        source_operation = ctx.source_operation,
        "fasttransfer upload applied"
    );
    Ok(report)
}

struct ApplyCtx<'a> {
    jc: &'a JmapClient,
    pw: &'a SecretString,
    username: &'a str,
    account_id: &'a str,
    parent_mid: u64,
    mid_to_jmap: &'a HashMap<u64, (String, Vec<String>)>,
    folder_mid_to_mailbox: &'a HashMap<u64, String>,
}

impl ApplyCtx<'_> {
    async fn apply_op(&self, op: &FxOp, report: &mut FxApplyReport) -> Result<(), FxApplyError> {
        match op {
            FxOp::Read(pairs) => self.apply_reads(pairs, report).await,
            FxOp::Delete(mids) => self.apply_deletes(mids, report).await,
            FxOp::Change(messages) => {
                for msg in messages {
                    self.apply_change(msg, report).await?;
                }
                Ok(())
            }
        }
    }

    async fn apply_reads(
        &self,
        pairs: &[(u64, bool)],
        report: &mut FxApplyReport,
    ) -> Result<(), FxApplyError> {
        let mut update = serde_json::Map::new();
        let mut requested: Vec<String> = Vec::new();
        for (mid, read) in pairs {
            let Some((jid, _)) = self.mid_to_jmap.get(mid) else {
                // Already absent from the collection: the flag change is
                // vacuous (RFC 8620 §5.3).
                report.absent = report.absent.saturating_add(1);
                continue;
            };
            update.insert(
                jid.clone(),
                serde_json::json!({ "keywords/$seen": json_seen(*read) }),
            );
            requested.push(jid.clone());
        }
        if update.is_empty() {
            return Ok(());
        }
        let outcome = self
            .jc
            .update_email_checked(
                self.account_id,
                &serde_json::Value::Object(update),
                self.username,
                self.pw,
            )
            .await
            .map_err(|e| FxApplyError::Incomplete(format!("read-state Email/set failed: {e}")))?;
        let (applied, absent) = self.confirm_updates(&outcome, &requested, "read-state")?;
        report.reads_applied = report.reads_applied.saturating_add(applied);
        report.absent = report.absent.saturating_add(absent);
        Ok(())
    }

    async fn apply_deletes(
        &self,
        mids: &[u64],
        report: &mut FxApplyReport,
    ) -> Result<(), FxApplyError> {
        let mut to_destroy: Vec<String> = Vec::new();
        for mid in mids {
            match self.mid_to_jmap.get(mid) {
                Some((jid, _)) => to_destroy.push(jid.clone()),
                // Already gone (or never in this collection): the delete's
                // postcondition holds.
                None => report.absent = report.absent.saturating_add(1),
            }
        }
        if to_destroy.is_empty() {
            return Ok(());
        }
        let outcome = self
            .jc
            .destroy_emails_checked(self.account_id, &to_destroy, self.username, self.pw)
            .await
            .map_err(|e| FxApplyError::Incomplete(format!("delete Email/destroy failed: {e}")))?;
        if let Some(err) = &outcome.method_error {
            return Err(FxApplyError::Incomplete(format!(
                "delete Email/destroy rejected: {err}"
            )));
        }
        let destroyed: std::collections::HashSet<&str> =
            outcome.destroyed.iter().map(String::as_str).collect();
        for jid in &to_destroy {
            if destroyed.contains(jid.as_str()) {
                report.deletes_applied = report.deletes_applied.saturating_add(1);
            } else if outcome.rejected_as_not_found(jid) {
                report.absent = report.absent.saturating_add(1);
            } else {
                let reason = outcome
                    .not_destroyed
                    .iter()
                    .find(|(id, _)| id == jid)
                    .and_then(|(_, ty)| ty.clone())
                    .unwrap_or_else(|| "unknown".to_string());
                return Err(FxApplyError::Incomplete(format!(
                    "delete of {jid} was refused ({reason})"
                )));
            }
        }
        Ok(())
    }

    async fn apply_change(
        &self,
        msg: &FxMessage,
        report: &mut FxApplyReport,
    ) -> Result<(), FxApplyError> {
        if msg.fai {
            report.fai_skipped = report.fai_skipped.saturating_add(1);
            return Ok(());
        }
        if msg.sub_objects {
            return Err(FxApplyError::Incomplete(
                "a recipient/attachment change cannot be applied to a stored message".to_string(),
            ));
        }
        if let Some(what) = msg.unsupported_content() {
            return Err(FxApplyError::Incomplete(format!(
                "a {what} change cannot be applied to a stored message (JMAP keeps the MIME body immutable)"
            )));
        }
        let Some(mid) = msg.mid() else {
            return Err(FxApplyError::Incomplete(
                "a message change carries no gateway message id (new-message upload is not supported)"
                    .to_string(),
            ));
        };
        let dest_mid = if msg.from_source_stream {
            None
        } else {
            msg.move_dest_mid(self.parent_mid)
                .map_err(|what| FxApplyError::Incomplete(format!("malformed {what} cell")))?
        };
        let Some((jid, current_mids)) = self.mid_to_jmap.get(&mid) else {
            // A RETRY of a stream whose earlier attempt already moved this
            // message out of the source collection: the move's postcondition
            // holds, so re-applying it must not fail the whole upload.
            if let Some(dest_mid) = dest_mid {
                let Some(dest_mailbox) = self.folder_mid_to_mailbox.get(&dest_mid) else {
                    return Err(FxApplyError::Incomplete(format!(
                        "move destination folder {dest_mid} does not resolve"
                    )));
                };
                if self.mailbox_holds(dest_mailbox, mid).await? {
                    report.changes_applied = report.changes_applied.saturating_add(1);
                    report.moves_applied = report.moves_applied.saturating_add(1);
                    return Ok(());
                }
            }
            // Creating a message here would have no stable MAPI identity to
            // hand back on the next download, so it is refused rather than
            // acknowledged and lost (or duplicated).
            return Err(FxApplyError::Incomplete(format!(
                "message {mid} is not in the target collection (new-message upload is not supported)"
            )));
        };
        let patch = msg
            .to_jmap_patch()
            .map_err(|what| FxApplyError::Incomplete(format!("malformed {what} cell")))?;
        let mut update = match patch {
            Some(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        let mut moved = false;
        if let Some(dest_mid) = dest_mid {
            let Some(dest_mailbox) = self.folder_mid_to_mailbox.get(&dest_mid) else {
                return Err(FxApplyError::Incomplete(format!(
                    "move destination folder {dest_mid} does not resolve"
                )));
            };
            if !current_mids.iter().any(|m| m == dest_mailbox) {
                for old in current_mids {
                    update.insert(format!("mailboxIds/{old}"), serde_json::Value::Null);
                }
                update.insert(
                    format!("mailboxIds/{dest_mailbox}"),
                    serde_json::json!(true),
                );
                moved = true;
            }
        }
        if update.is_empty() {
            // Only identity/derived cells: echoing them back is not a user
            // mutation.
            return Ok(());
        }
        let requested = [jid.clone()];
        let outcome = self
            .jc
            .update_email_checked(
                self.account_id,
                &serde_json::json!({ jid.clone(): serde_json::Value::Object(update) }),
                self.username,
                self.pw,
            )
            .await
            .map_err(|e| FxApplyError::Incomplete(format!("message Email/set failed: {e}")))?;
        let (applied, absent) = self.confirm_updates(&outcome, &requested, "message change")?;
        if applied > 0 {
            report.changes_applied = report.changes_applied.saturating_add(1);
            if moved {
                report.moves_applied = report.moves_applied.saturating_add(1);
            }
        } else {
            report.absent = report.absent.saturating_add(absent);
        }
        Ok(())
    }

    /// Whether `mailbox_id` currently holds the message with this gateway id.
    async fn mailbox_holds(&self, mailbox_id: &str, mid: u64) -> Result<bool, FxApplyError> {
        let list = self
            .jc
            .list_email_ids_in_mailbox(self.account_id, mailbox_id, self.username, self.pw)
            .await
            .map_err(|e| {
                FxApplyError::Incomplete(format!(
                    "cannot enumerate move destination {mailbox_id}: {e}"
                ))
            })?;
        Ok(list
            .iter()
            .any(|(jid, _)| store::message_id_from_jmap(jid) == mid))
    }

    /// Fold an `Email/set` update outcome into `(applied, absent)` counts,
    /// failing on anything that is neither a confirmed update nor `notFound`.
    fn confirm_updates(
        &self,
        outcome: &EmailSetOutcome,
        requested: &[String],
        what: &str,
    ) -> Result<(u32, u32), FxApplyError> {
        if let Some(err) = &outcome.method_error {
            return Err(FxApplyError::Incomplete(format!(
                "{what} Email/set rejected: {err}"
            )));
        }
        let updated: std::collections::HashSet<&str> =
            outcome.updated.iter().map(String::as_str).collect();
        let mut applied = 0u32;
        let mut absent = 0u32;
        for jid in requested {
            if updated.contains(jid.as_str()) {
                applied = applied.saturating_add(1);
            } else if outcome.rejected_as_not_found(jid) {
                absent = absent.saturating_add(1);
            } else {
                let reason = outcome
                    .not_updated
                    .iter()
                    .find(|(id, _)| id == jid)
                    .map(|(_, d)| d.clone())
                    .unwrap_or_else(|| "not acknowledged".to_string());
                return Err(FxApplyError::Incomplete(format!(
                    "{what} for {jid} was refused ({reason})"
                )));
            }
        }
        Ok((applied, absent))
    }
}

// ---- cell decoders ---------------------------------------------------------

/// Decode an FXICS `propValue` cell whose property id is a candidate `PR_MID`
/// (PtypInteger64, 8 bytes) into a MAPI message id.
pub(crate) fn fx_decode_mid_cell(tag: u32, bytes: &[u8]) -> Option<u64> {
    if !fx_is_mid_cell(tag) {
        return None;
    }
    fx_decode_raw_mid(bytes)
}

/// Whether an FXICS property tag names a message id (PtypInteger64 `PR_MID`).
pub(crate) fn fx_is_mid_cell(tag: u32) -> bool {
    let property_type = PropertyType::from_u16((tag & 0xFFFF) as u16);
    let property_id = ((tag >> 16) & 0xFFFF) as u16;
    property_id == store::PR_MID && property_type == PropertyType::PTYP_INTEGER64
}

/// Decode a raw 8-byte LE Integer64 payload into a `u64` id.
pub(crate) fn fx_decode_raw_mid(bytes: &[u8]) -> Option<u64> {
    let raw = bytes.get(..8)?;
    Some(u64::from_le_bytes(raw.try_into().ok()?))
}

/// Decode an FXICS Integer32 cell (4 bytes LE).
pub(crate) fn fx_decode_i32(bytes: &[u8]) -> Option<i32> {
    let raw = bytes.get(..4)?;
    Some(i32::from_le_bytes(raw.try_into().ok()?))
}

/// Decode an FXICS boolean cell (2 bytes; nonzero = true, MS-OXCFXICS
/// §2.2.4.1.3).
pub(crate) fn fx_decode_bool(bytes: &[u8]) -> Option<bool> {
    let raw = bytes.get(..2)?;
    Some(raw.iter().any(|&b| b != 0))
}

/// Decode an FXICS string cell (`PtypString` UTF-16LE / `PtypString8` raw
/// bytes, no inner count per the tokenizer's payload reader). §2.2.4.1.3: the
/// writer MAY append the terminating NUL, so a single trailing NUL is stripped
/// (only when present, per "MUST check that the last 1/2 bytes are indeed
/// zeros before truncating them").
pub(crate) fn fx_decode_string(property_type: PropertyType, bytes: &[u8]) -> Option<String> {
    match property_type {
        PropertyType::PTYP_STRING => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            let units = match units.split_last() {
                Some((&0, rest)) => rest,
                _ => units.as_slice(),
            };
            Some(String::from_utf16_lossy(units))
        }
        PropertyType::PTYP_STRING8 => {
            let bytes = match bytes.split_last() {
                Some((&0, rest)) => rest,
                _ => bytes,
            };
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        _ => None,
    }
}
