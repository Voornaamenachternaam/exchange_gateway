// src/mapi/session.rs
//
// Per-connection MAPI/HTTP session store. A `Connect` RPC allocates a session
// keyed by an opaque cookie; subsequent `Execute` RPCs must carry that
// cookie (validated by the transport layer's `X-ClientInfo`/cookie path) and
// are bound to the session's `LogonId` roster.
//
// Phase 0:
//   * A `SessionManager` holding sessions in a `parking_lot::RwLock`'d map
//     keyed by an opaque session id (a `Uuid`).
//   * Idle TTL with a sweeper hook; sessions are removed on idle expiry and
//     on explicit `Disconnect`.
//   * `Session` carries the authenticated user's email address (resolved by
//     `auth.rs` for Basic, by `oidc.rs` for bearer/HMA), the `LogonId`
//     roster for the connection, and a handle table for open folders/
//     messages. The session's auth principal is zeroized when the session is
//     dropped.
//   * All sessions are per-process only (no persistence) â€” consistent with
//     the MAPI/HTTP model where a `Connect` failure means the client rebuilds
//     a new session.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use tokio::sync::broadcast;
use uuid::Uuid;
use zeroize::Zeroize;

/// A fixed monotonic-epoch reference (process startup) for converting
/// `Instant`s into `u64` nanos without a lock. Established once and read
/// lock-free thereafter; the value is monotonic per host and unique across
/// restarts, so its absolute value does not need to be stable.
static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn epoch() -> Instant {
    *EPOCH.get_or_init(Instant::now)
}

/// Nanos since `EPOCH`. Caps at `u64::MAX` past ~584 years (overflow is a
/// non-issue in practice and saturates rather than wrapping).
fn epoch_nanos(t: Instant) -> u64 {
    t.checked_duration_since(epoch())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(u64::MAX)
}

/// Default idle TTL for a MAPI/HTTP session. Outlook keeps connect sessions
/// open for the lifetime of the app window; we expire after this idle window
/// so a forgotten-then-resumed connection gets a deterministic `ContextNotFound`
/// (code 10) rather than serving stale state.
pub const DEFAULT_SESSION_IDLE_TTL: Duration = Duration::from_secs(15 * 60);

/// The JMAP `Email/query` page source for a lazily paged MAPI mail contents
/// table. The table holds only a bounded window of [`TableRow`]s; the ROP
/// handler fetches more pages as the client pages, so a folder larger than
/// the process could hold is still served completely instead of being
/// silently truncated.
///
/// Sequential pages continue from [`next_anchor`](Self::next_anchor) (RFC
/// 8620 §5.5 `anchor` + `anchorOffset: 1`) so a concurrent insert or delete
/// above the window cannot shift a numeric offset and skip/duplicate a
/// message. `frontier` is the numeric fallback when the anchor no longer
/// exists.
#[derive(Debug, Clone)]
pub struct JmapMailPageSource {
    /// The JMAP mailbox id the table enumerates.
    pub mailbox_id: String,
    /// Rows requested per JMAP `Email/query` page.
    pub page_size: usize,
    /// Authoritative folder size from the last page's `calculateTotal`.
    pub source_total: u64,
    /// Absolute index one past the last row fetched (the numeric `position`
    /// to resume from when no anchor is available).
    pub frontier: u64,
    /// The id of the last fetched row, used as the RFC 8620 §5.5 `anchor`
    /// with `anchorOffset: 1` for the next sequential page.
    pub next_anchor: Option<String>,
    /// True once JMAP returned the final page.
    pub exhausted: bool,
    /// Bumped by `ResetTable`/`Restrict`/`SortTable` so an in-flight page
    /// fetch cannot install a window computed against a stale view.
    pub generation: u64,
}

/// The client-uploaded ICS checkpoint state of a synchronization context
/// ([MS-OXCFXICS] §2.2.3.2.2.1.1). The four valid `StateProperty` tags are
/// `MetaTagIdsetGiven`, `MetaTagCnsetSeen`, `MetaTagCnsetSeenFAI` and
/// `MetaTagCnsetRead`; anything else is not ICS state.
///
/// `completed` is the published state that `RopSynchronizationGetTransferState`
/// exports. A `Begin`/`Continue` run assembles into `pending`, which is
/// published only by a successful `End` that received exactly the declared
/// number of bytes — so a checkpoint is never exported half-written, and a
/// second `Begin` for the same tag cannot erase the completed value before its
/// replacement is complete.
#[derive(Debug, Default, Clone)]
pub struct SyncState {
    pub completed: std::collections::BTreeMap<u32, Vec<u8>>,
    pub pending: Vec<u8>,
    pub pending_tag: Option<u32>,
    pub declared_len: Option<u32>,
}

/// Outcome of starting a sync-state upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncBegin {
    Ok,
    /// The tag is not one of the four ICS state properties.
    InvalidTag,
    /// The declared size (or the resulting aggregate) exceeds the cap.
    TooLarge,
}

/// Outcome of appending a sync-state chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAppend {
    Ok,
    /// No `Begin` is active.
    NoActive,
    /// The chunk would exceed the length declared by `Begin`.
    ExceedsDeclared,
    /// The resulting aggregate would exceed the cap.
    ExceedsCap,
}

impl SyncState {
    /// The four ICS state properties ([MS-OXCFXICS] §2.2.1.1.1-§2.2.1.1.4).
    pub const VALID_TAGS: [u32; 4] = [
        0x4017_0003, // MetaTagIdsetGiven (PtypInteger32 carrying an IDSET)
        0x6796_0102, // MetaTagCnsetSeen
        0x67DA_0102, // MetaTagCnsetSeenFAI
        0x67D2_0102, // MetaTagCnsetRead
    ];

    pub fn is_valid_tag(tag: u32) -> bool {
        Self::VALID_TAGS.contains(&tag)
    }

    /// Begin a replacement upload for `tag`. The replacement is assembled in
    /// `pending`; the completed value stays visible until `end` publishes it.
    /// `TooLarge` means the declared size (or the resulting aggregate) exceeds
    /// `cap`; the caller maps it to `NotEnoughMemory`.
    pub fn begin(&mut self, tag: u32, declared: u32, cap: usize) -> SyncBegin {
        if !Self::is_valid_tag(tag) {
            return SyncBegin::InvalidTag;
        }
        let declared_usize = usize::try_from(declared).unwrap_or(usize::MAX);
        if declared_usize > cap {
            return SyncBegin::TooLarge;
        }
        // A completed value for this tag is REPLACED, so it is not part of the
        // total the new run must fit.
        let replaced = self.completed.get(&tag).map(Vec::len).unwrap_or(0);
        let total = self
            .completed
            .values()
            .map(Vec::len)
            .sum::<usize>()
            .saturating_sub(replaced);
        if total.saturating_add(declared_usize) > cap {
            return SyncBegin::TooLarge;
        }
        self.pending.clear();
        self.pending_tag = Some(tag);
        self.declared_len = Some(declared);
        SyncBegin::Ok
    }

    /// Append a Continue chunk. Refuses a chunk that would exceed the declared
    /// length or the aggregate cap, and a chunk with no active Begin.
    pub fn append(&mut self, chunk: &[u8], cap: usize) -> SyncAppend {
        let Some(declared) = self.declared_len else {
            return SyncAppend::NoActive;
        };
        let next = self.pending.len().saturating_add(chunk.len());
        if next > usize::try_from(declared).unwrap_or(usize::MAX) {
            return SyncAppend::ExceedsDeclared;
        }
        let replaced = self
            .pending_tag
            .and_then(|tag| self.completed.get(&tag))
            .map(Vec::len)
            .unwrap_or(0);
        let total = self
            .completed
            .values()
            .map(Vec::len)
            .sum::<usize>()
            .saturating_sub(replaced);
        if total.saturating_add(next) > cap {
            return SyncAppend::ExceedsCap;
        }
        self.pending.extend_from_slice(chunk);
        SyncAppend::Ok
    }

    /// Finish the active upload: publish it only when the accumulated length
    /// matches the declared length exactly. The active upload is cleared in
    /// every case, so a Continue after End cannot append to a finished run.
    /// Returns `false` on a length mismatch (the caller answers a typed error).
    pub fn end(&mut self) -> bool {
        let Some(tag) = self.pending_tag.take() else {
            self.declared_len = None;
            return false;
        };
        let declared = self.declared_len.take();
        let exact = declared
            .map(|d| usize::try_from(d).unwrap_or(usize::MAX))
            .is_some_and(|d| d == self.pending.len());
        let value = std::mem::take(&mut self.pending);
        if exact {
            self.completed.insert(tag, value);
        }
        exact
    }
}

/// The kind of object a session handle indexes, plus the backend-resolved
/// state the ROP dispatcher needs to drive the matching op against Stalwart.
#[derive(Debug, Clone)]
pub enum Handle {
    /// A mailbox folder. `backend_id` is the JMAP mailbox id (RFC 8621 s.5)
    /// for mail folders, or the CalDAV collection href for calendar folders,
    /// or the CardDAV addressbook href for the contacts folder. `folder_kind`
    /// routes a `RopGetContentsTable` to the right backend.
    Folder {
        backend_id: String,
        kind: FolderKind,
    },
    /// A message handle. `backend_id` is the JMAP email id; `mailbox_id` is
    /// the parent JMAP mailbox id (used by `RopSaveChangesMessage` /
    /// `RopDeleteMessages`). `folder_kind` records which backend owns the
    /// message (mail/calendar/contact) for the SetProperties path.
    Message {
        backend_id: String,
        mailbox_id: String,
        kind: FolderKind,
        /// True if the handle was produced by `RopCreateMessage` and not yet
        /// `RopSaveChangesMessage`'d; until save the message lives in the
        /// drafts mailbox only as a pending JMAP creation.
        is_new: bool,
    },
    /// An attachment handle (`RopOpenAttachment` / `RopCreateAttachment`,
    /// MS-OXCMSG sec 2.2.3). Backs `RopGetProperties{Specific,All}` /
    /// `RopSetProperties` / `RopOpenStream` (on `PR_ATTACH_DATA_BIN`) /
    /// `RopSaveChangesAttachment` / `RopDeleteAttachment` against the owning
    /// message's attachment.
    ///
    /// `email_id` is the owning JMAP email id; `attach_num` is the
    /// `PR_ATTACH_NUM` (the JMAP `attachments[]` index for a JMAP-native
    /// attachment, or a freshly-assigned index for one created via MAPI and
    /// not yet persisted); `blob_id` is the JMAP blob id for the attachment
    /// bytes (the id Stalwart assigned for a JMAP-native attachment, enabling
    /// a `RopOpenStream`+`RopReadStream` download without re-reading the
    /// source message handle); `name`/`content_type`/`size` are the
    /// read-only metadata captured from JMAP at `RopOpenAttachment` time so
    /// `RopGetProperties*` and `RopOpenStream` (for `known_len`/`stream_size`
    /// and the `max_attachment_bytes` ceiling) need no extra JMAP round-trip.
    /// `is_new` distinguishes a JMAP-native attachment (`false`, immutable â€”
    /// `RopSaveChangesAttachment` is an idempotent success and
    /// `RopDeleteAttachment` is `NoSupport` because the MIME-rewrite bridge is
    /// pending) from one created via MAPI (`true`, staged in
    /// `blob_id`/`name`/`content_type` until the write-back bridge persists
    /// it).
    ///
    /// Note: writes via `RopSetProperties` against this handle are not
    /// supported in this phase (the body/MIME-rewrite bridge is pending);
    /// `RopSetProperties` returns `NoSupport` for an attachment handle rather
    /// than mutating the cached metadata, which is therefore the JMAP source
    /// of truth, not client-settable through MAPI.
    Attachment {
        /// Owning message JMAP email id.
        email_id: String,
        /// Owning message JMAP mailbox id (carried so SaveChangesAttachment can
        /// re-thread the parent mailbox if a draft create was needed).
        mailbox_id: String,
        /// Which backend owns the source message (mail/calendar/contact). Mail
        /// is the only kind with attachment streams in this phase.
        kind: FolderKind,
        /// The `PR_ATTACH_NUM` of this attachment.
        attach_num: u32,
        /// JMAP blob id of the attachment bytes (Stalwart-assigned). Empty for
        /// a freshly-created attachment before `RopSaveChangesAttachment`.
        blob_id: String,
        /// The attachment's display name (read-only capture from JMAP
        /// `attachments[].name`).
        name: String,
        /// The attachment's MIME content type (read-only capture from JMAP
        /// `attachments[].contentType`).
        content_type: String,
        /// The attachment's declared byte length, captured from JMAP
        /// `attachments[].size` at `RopOpenAttachment` so the attachment
        /// stream reports a real length (`RopOpenStream` `stream_size` /
        /// `RopGetStreamSize`) before the blob is downloaded, and the
        /// `max_attachment_bytes` ceiling can reject an oversized blob with
        /// `NotEnoughMemory` before the download. `None` when the size is
        /// not declared (then the stream reports 0 and the length is
        /// discovered on the first `RopReadStream`).
        size: Option<u64>,
        // True when created via `RopCreateAttachment` and not yet saved.
        is_new: bool,
        /// Session handle index of the Message handle this attachment belongs
        /// to. Composition routes every attachment write into that message's
        /// [`crate::mapi::compose::ComposeMessage`] so the bytes are persisted
        /// by the next `RopSaveChangesMessage`.
        owner_handle: u8,
    },
    /// A stream handle (`RopOpenStream`, MS-OXCROPS 2.2.9). Backs the
    /// `RopReadStream` / `RopWriteStream` / `RopSeekStream` /
    /// `RopGetStreamSize` / `RopSetStreamSize` / `RopCommitStream` round-trip
    /// the client uses to fetch `PR_BODY` / `PR_BODY_HTML` / `PR_RTF_COMPRESSED`
    /// (MS-OXBBODY) and attachment binaries (MS-OXCMSG 3.x).
    ///
    /// `source_handle_index` records the message handle owning the streamed
    /// property; the dispatcher reads it (not the stream itself) to resolve
    /// the JMAP email id / attachment blob id. `data` is the lazily-materialised
    /// byte buffer of the property value (`None` until first read so an
    /// OpenStream on a property the client never reads costs zero network
    /// round-trip); `cursor` is the absolute byte position the next
    /// `RopReadStream` continues from and that `RopSeekStream` repositions.
    /// `is_dirty` distinguishes a read-only stream from one a
    /// `RopWriteStream`/`RopSetStreamSize` mutated: writes are staged in the
    /// in-memory buffer and are NOT yet flushed back to JMAP at
    /// `RopSaveChangesMessage` (the Blob/upload-backed Email/set body-values
    /// flush is pending the separate compose/write-back bridge); SaveChanges
    /// reports `NoSupport` when a dirty body stream is present so the client is
    /// never told Success while bytes are dropped.
    Stream {
        /// Session handle index of the owning Message/Folder handle. Resolved on
        /// first read so the body/attachment bytes are fetched once per stream.
        source_handle_index: u8,
        /// Which backend owns the source object (mail/calendar/contact). Mail is
        /// the only kind with a streamed body in this phase; calendar/contact
        /// stream arms return `NoSupport`.
        kind: FolderKind,
        /// The JMAP email id (for body streams) or the email id plus attachment
        /// `blob_id` (for attachment streams), packed as `"<emailId>\x1F<blobId>"`
        /// when an attachment is streamed. Resolved from the source message
        /// handle at OpenStream time, so the source handle can be released
        /// before the stream is read.
        backend_id: String,
        mailbox_id: String,
        /// The streamed property tag (read back from the request). Used to pick
        /// the body/attachment fetch path and to validate type compatibility.
        property_tag: crate::mapi::data::PropertyTag,
        /// Lazily-materialised stream bytes (`None` = not fetched yet). The
        /// buffer is SHARED between a stream and its `RopCloneStream` clone
        /// ([MS-OXCPRPT] §3.2.5.24: "changes made to the stream in one Stream
        /// object MUST be immediately visible in the other"), while each handle
        /// keeps its own `cursor`.
        data: Option<StreamBytes>,
        /// The stream's known length when it can be determined without a fetch:
        /// for an attachment stream this is the JMAP `attachments[].size`
        /// captured at OpenStream (so `OpenStream`/`GetStreamSize` report the
        /// real size before the first `ReadStream` downloads the blob, and the
        /// download can be rejected up front when it exceeds `max_attachment_bytes`).
        /// `None` for body streams whose length is only known once materialised.
        known_len: Option<u64>,
        /// Absolute byte position the next ReadStream continues from.
        cursor: u64,
        /// Shared "mutated by `RopWriteStream`/`RopSetStreamSize`" flag. Shared
        /// (not per-handle) so a `RopCloneStream` clone and its source agree on
        /// whether the shared bytes carry uncommitted edits. Writes are staged
        /// in-memory only; the JMAP persist happens via a separate write-back
        /// bridge not yet wired, so SaveChanges reports `NoSupport` rather than
        /// faking a commit of dropped bytes.
        is_dirty: DirtyFlag,
        /// Whether `data` was populated from an attachment blob download (the
        /// OpenStream arm records this so a `Set/Write` on an attachment stream
        /// is rejected as read-only until CreateAttachment lands).
        read_only: bool,
    },
    /// A table handle (results of `RopGetHierarchyTable` / `RopGetContentsTable`).
    /// `column_set` is the most recently applied `RopSetColumns` tag list;
    /// `rows` are the per-row `(row_id, PropertyRowEntryVec)` slots the
    /// dispatcher pre-materialised when the table was opened (or re-materialised
    /// on the first QueryRows). For mail this derives from `Email/query`+`Email/get`;
    /// for hierarchy from `Mailbox/query`; for calendars from
    /// `CalendarEvent/query`; for contacts from the CardDAV `addressbook-query`.
    Table {
        kind: FolderKind,
        /// Owner folder handle index in the session table (-1 signals the root
        /// mailbox/logon handle). Used to record the parent for hierarchy tables.
        parent_handle: i16,
        /// The JMAP mailbox id / CalDAV collection href of the folder this
        /// contents table enumerates (`""` for hierarchy tables). Used by the
        /// QueryRows materialiser to thread `mailbox_id` into
        /// `store::email_to_cells`.
        parent_backend_id: String,
        /// The MAPI column set established by the last successful RopSetColumns.
        column_set: Vec<crate::mapi::data::PropertyTag>,
        /// True for a `RopGetHierarchyTable` result. `RopExpandRow`/
        /// `RopCollapseRow` are only valid on a CONTENTS table
        /// ([MS-OXCTABL] §3.2.5.17/§3.2.5.18: a hierarchy table is
        /// `ecNotSupported`).
        is_hierarchy: bool,
        /// True for a `RopGetContentsTable` result. `RopGetCollapseState`/
        /// `RopSetCollapseState` are only valid on a CONTENTS table
        /// ([MS-OXCTABL] §3.2.5.19/§3.2.5.20: any other table is
        /// `ecNotSupported`). Attachment, rules and permissions tables are
        /// `false` as well.
        is_contents: bool,
        /// Materialised rows: each row carries its 64-bit MAPI row id (a
        /// folder id / message id / contact href-hash) and the pre-resolved
        /// property values for the current column set, ready to serialise on
        /// a `RopQueryRows`. For a lazily paged JMAP mail contents table this
        /// is only the current WINDOW of rows; `window_start` is its absolute
        /// offset and `page_source` describes how to fetch more.
        rows: Vec<TableRow>,
        /// Absolute index (in the table's current view) of `rows[0]`. `0`
        /// for a fully materialised table; the window offset for a lazily
        /// paged one.
        window_start: u64,
        /// Present only for a lazily paged JMAP mail contents table. The
        /// handler fetches the next/previous page on demand so the whole
        /// folder is reachable without materialising it all at once.
        page_source: Option<JmapMailPageSource>,
        /// Cursor position (absolute, 0-based) the next QueryRows continues from.
        cursor: usize,
        /// Total row count the backend reported when the table was opened.
        total: u64,
        /// The active `SRestriction` applied by `RopRestrict` (MS-OXCDATA
        /// sec 2.12.3). Defaults to an empty AND â€” matches every row â€” so an
        /// unrestricted table returns the full materialised set. The matcher
        /// is evaluated lazily at QueryRows time over each row's materialised
        /// cells so a restrict issued before the column set is fixed still
        /// resolves correctly once the client sets columns and queries.
        restriction: crate::mapi::restrict::SRestriction,
        /// The active sort order applied by `RopSortTable` (a list of
        /// `SortOrder` items). Empty => table order is the materialisation
        /// order (JMAP sort, i.e. receivedAt DESC for mail contents tables).
        sort_orders: Vec<crate::mapi::rops::SortOrder>,
        /// Legacy monotonic bookmark id allocator. The 4-byte MAPI `Bookmark`
        /// now pins the row's stable `row_id` (which survives a `RopSortTable`
        /// reorder) rather than an absolute cursor index, so this counter is
        /// no longer needed for uniqueness. It is retained on the handle only
        /// because `RopResetTable` zeroes it alongside the cursor; it is
        /// otherwise vestigial and never read by the bookmark ROPs.
        next_bookmark: u64,
        /// Opaque client-defined collapse state for a categorized table
        /// ([MS-OXCTABL] §2.2.2.19/§2.2.2.20), persisted by
        /// `RopSetCollapseState` and echoed by `RopGetCollapseState`. Bounded
        /// by `MAX_COLLAPSE_STATE_BYTES`.
        collapse_state: Vec<u8>,
    },
    /// A FastTransfer *source* handle created by
    /// `RopFastTransferSourceCopy{Messages,Folder,To,Properties}`. The source
    /// holds the fully-serialised ICS byte stream (built from JMAP at creation
    /// time) and a read cursor; `RopFastTransferSourceGetBuffer` hands out
    /// successive <=buffer_size chunks and signals `Done` once exhausted.
    ///
    /// The buffer is server-built (not client-controlled) and bounded by the
    /// folder size, so â€” unlike `Handle::Stream` â€” it is NOT subject to a
    /// per-handle denial ceiling. It is freed when the client `RopRelease`s the
    /// handle or the session ends.
    FastTransferSource {
        /// The complete ICS stream bytes (one IncrSyncEnd-terminated message).
        buffer: Vec<u8>,
        /// Read cursor into `buffer`; the next GetBuffer serves from here.
        cursor: usize,
        /// True once the cursor has reached the end of the buffer.
        done: bool,
    },
    /// A FastTransfer *destination* handle created by
    /// `RopFastTransferDestinationConfigure`. The destination accumulates the
    /// upload stream fed by successive `RopFastTransferDestinationPutBuffer`
    /// calls; on completion (a zero-length PutBuffer per MS-OXCFXICS sec 3.1.2) the
    /// dispatcher tokenises the buffer via `fxics::Tokenizer` and applies the
    /// resulting message / hierarchy / read-state deltas to JMAP.
    ///
    /// INVARIANT: `buffer.len()` MUST NOT exceed the configured
    /// `max_attachment_bytes` ceiling (mirroring `Handle::Stream`). The
    /// `RopFastTransferDestinationPutBuffer` arm rejects a chunk that would
    /// cross the cap with `RopErrorCode::NotEnoughMemory` BEFORE extending, so a
    /// client cannot drive an unbounded across-request accumulation to OOM.
    /// Tokenisation runs AFTER the session write lock is released (see the
    /// PutBuffer handler) so a long tokenizer pass never blocks other sessions.
    FastTransferDestination {
        /// Accumulated upload bytes pending tokenisation.
        buffer: Vec<u8>,
        /// `SourceOperation` from the configure
        /// ([MS-OXCFXICS] §2.2.3.1.2.1.1). It selects the root element the
        /// client uploads (`messageList`, `messageContent`, `folderContent`,
        /// `topFolder`), which the apply step needs to parse the stream
        /// correctly. `0` means "not declared": the parser sniffs the root.
        source_operation: u8,
        /// The JMAP mailbox id / folder href of the destination folder, lifted
        /// from the configure's input handle so the apply step knows where to
        /// write message changes.
        parent_backend_id: String,
        /// The kind of the folder the destination was configured against. A
        /// non-`Mail` destination has no JMAP `Email` analogue, so the apply
        /// refuses it instead of addressing a CalDAV/CardDAV id with
        /// `Email/set` (which would silently no-op).
        kind: FolderKind,
        /// Upload lifecycle (see [`FxDestinationState`]).
        state: FxDestinationState,
        /// Whether the handle came from `RopSynchronizationConfigure` (a
        /// synchronization download context, which can export a checkpoint
        /// state) rather than `RopFastTransferDestinationConfigure` (which
        /// cannot).
        is_synchronization: bool,
        /// The client-uploaded ICS checkpoint state. A synchronization download
        /// context MUST accept the initial state upload after Configure
        /// ([MS-OXCFXICS] §3.3.4.3.2); an ordinary FastTransfer destination
        /// never receives one.
        sync: SyncState,
    },
    /// A synchronization UPLOAD context ("collector") created by
    /// `RopSynchronizationOpenCollector` ([MS-OXCFXICS] §2.2.3.2.4.1). It
    /// carries the folder scope the client uploads against and the ICS state
    /// the client fed in through the `RopSynchronizationUploadStateStream*`
    /// ROPs. `RopSynchronizationGetTransferState` reads that state back through
    /// a [`Handle::TransferState`].
    ///
    /// The gateway computes its deltas from its own durable journal, so the
    /// uploaded bytes are never interpreted as a bookmark; they are RETAINED
    /// (bounded by `MAX_SYNC_STATE_BYTES`) and echoed in the checkpoint stream
    /// so the state is not silently discarded.
    SyncUploadContext {
        /// JMAP mailbox id / collection href of the folder the collector was
        /// opened against (§2.2.3.2.4.1.1: the input MUST be a Folder object).
        parent_backend_id: String,
        kind: FolderKind,
        /// `IsContentsCollector`: true for a contents upload, false for a
        /// hierarchy upload.
        is_contents: bool,
        /// Client-uploaded ICS state ([MS-OXCFXICS] §2.2.13.9.1). The
        /// `propList` handed back by `RopSynchronizationGetTransferState` is
        /// built from `completed`.
        sync: SyncState,
    },
    /// A FastTransfer download context for an ICS state, created by
    /// `RopSynchronizationGetTransferState` ([MS-OXCFXICS] §2.2.3.2.3.1).
    /// `RopFastTransferSourceGetBuffer` serves `buffer` in chunks exactly as
    /// it serves a [`Handle::FastTransferSource`].
    TransferState {
        /// Shared so repeated `RopSynchronizationGetTransferState` calls on
        /// one collector do not multiply the stream (and its ICS state) by the
        /// session's handle count.
        buffer: std::sync::Arc<Vec<u8>>,
        cursor: usize,
        done: bool,
        /// Byte ranges a buffer split must not fall inside ([MS-OXCFXICS]
        /// §2.2.4.1); empty means the whole stream is splittable.
        forbidden: Vec<(usize, usize)>,
    },
    /// A client-created SEARCH folder (`FolderType` 2, [MS-OXCFOLD]
    /// §2.2.1.2.1) whose criteria are persisted by `RopSetSearchCriteria`
    /// (§2.2.1.4). It is not backed by a JMAP mailbox: `RopGetContentsTable`
    /// runs the search over `folder_ids` and applies `restriction`.
    SearchFolder {
        display_name: String,
        /// Synthetic FID returned by `RopCreateFolder`.
        folder_id: u64,
        /// The raw restriction packet from `RopSetSearchCriteria`; kept for
        /// diagnostics. `RopGetSearchCriteria` re-encodes `restriction` in
        /// the encoding its `UseUnicode` flag selects.
        restriction_data: Vec<u8>,
        /// Decoded form of `restriction_data`, evaluated by the
        /// contents-table matcher.
        restriction: crate::mapi::restrict::SRestriction,
        /// The folders the search covers (`FolderIds`).
        folder_ids: Vec<u64>,
        /// `SearchFlags` from the last `RopSetSearchCriteria`.
        search_flags: u32,
        /// True once a successful `RopSetSearchCriteria` has been applied.
        criteria_set: bool,
        /// True while a contents-table open is RUNNING the search. A STOP
        /// received while this is true cancels that in-flight run.
        population_started: bool,
        /// True once a search run has been adopted at least once. A STOP after
        /// that must not suppress a later open ([MS-OXCFOLD] §3.2.5.4: it only
        /// cancels an initial population); a restart clears it.
        populated: bool,
        /// Set by a STOP request. A contents-table open that has not populated
        /// the search yet serves an empty table instead of running it, and an
        /// in-flight open discards its result.
        stopped: bool,
        /// The filtered result set captured by the first contents-table open
        /// of a STATIC search ([MS-OXCFOLD] §3.2.5.4: a static search must not
        /// change until it is restarted). `None` for a dynamic search or
        /// before the first open.
        snapshot: Option<Vec<TableRow>>,
        /// Bumped by every `RopSetSearchCriteria`. A contents-table open
        /// captures it before running the search and installs its snapshot
        /// only while it is unchanged, so a search that started under the OLD
        /// criteria can never overwrite the snapshot a restart cleared.
        criteria_generation: u64,
    },
}

/// Lifecycle of a `RopFastTransferDestinationConfigure` handle.
///
/// The apply runs OUTSIDE the session write lock (a long FXICS pass must not
/// block other sessions), so the handle carries enough state for a retry to
/// replay the exact same stream after a failed apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FxDestinationState {
    /// Accepting `RopFastTransferDestinationPutBuffer` chunks.
    #[default]
    Staging,
    /// A zero-length PutBuffer finalised the stream and the apply is running.
    /// A concurrent PutBuffer is answered with a retryable error rather than
    /// appending to a buffer the apply already took.
    Applying,
    /// The last apply FAILED. `buffer` still holds the exact stream the client
    /// must retry: a zero-length PutBuffer re-applies it verbatim (identical
    /// replay), while a non-empty chunk means the client restarted the
    /// transfer, so the stale buffer is dropped and staging begins anew.
    RetryPending,
    /// The stream was applied in full; a duplicate final PutBuffer is a no-op.
    Applied,
}

impl Handle {
    pub fn kind(&self) -> HandleKind {
        match self {
            Self::Folder { .. } => HandleKind::Folder,
            Self::Message { .. } => HandleKind::Message,
            Self::Attachment { .. } => HandleKind::Attachment,
            Self::Stream { .. } => HandleKind::Stream,
            Self::Table { .. } => HandleKind::Table,
            Self::FastTransferSource { .. } => HandleKind::FastTransferSource,
            Self::FastTransferDestination { .. } => HandleKind::FastTransferDestination,
            Self::SyncUploadContext { .. } => HandleKind::SyncUploadContext,
            Self::TransferState { .. } => HandleKind::TransferState,
            Self::SearchFolder { .. } => HandleKind::SearchFolder,
        }
    }

    /// Stage one `RopFastTransferDestinationPutBuffer` chunk
    /// ([MS-OXCROPS] §3.1.2.2). A zero-length chunk finalises the stream and
    /// hands it back for the (lock-free) apply; see [`FxDestinationState`] for
    /// the retry contract.
    pub fn fast_transfer_put_buffer(
        &mut self,
        data: &[u8],
        cap: usize,
    ) -> Result<PutBufferOutcome, PutBufferReject> {
        let Self::FastTransferDestination {
            buffer,
            source_operation,
            parent_backend_id,
            kind,
            state,
            ..
        } = self
        else {
            return Err(PutBufferReject::NotADestination);
        };
        match (*state, data.is_empty()) {
            // An apply is running for this handle: answer a retryable error
            // rather than appending to a buffer the apply has taken.
            (FxDestinationState::Applying, _) => Err(PutBufferReject::Busy),
            // The stream was applied in full; a duplicate finaliser is a
            // no-op, and a fresh chunk means the client restarted the transfer.
            (FxDestinationState::Applied, true) => Ok(PutBufferOutcome::Staged),
            (FxDestinationState::Applied, false) => {
                if data.len() > cap {
                    return Err(PutBufferReject::TooLarge);
                }
                buffer.clear();
                buffer.extend_from_slice(data);
                *state = FxDestinationState::Staging;
                Ok(PutBufferOutcome::Staged)
            }
            // A retried finaliser replays the retained stream exactly.
            (FxDestinationState::RetryPending, true) | (FxDestinationState::Staging, true) => {
                *state = FxDestinationState::Applying;
                Ok(PutBufferOutcome::Apply(FastTransferStream {
                    buffer: std::mem::take(buffer),
                    source_operation: *source_operation,
                    parent_backend_id: parent_backend_id.clone(),
                    kind: *kind,
                }))
            }
            // A non-empty chunk after a failure means the client restarted the
            // transfer: drop the stale stream and stage the new one.
            (FxDestinationState::RetryPending, false) | (FxDestinationState::Staging, false) => {
                if buffer.len().saturating_add(data.len()) > cap {
                    return Err(PutBufferReject::TooLarge);
                }
                if matches!(*state, FxDestinationState::RetryPending) {
                    buffer.clear();
                    *state = FxDestinationState::Staging;
                }
                buffer.extend_from_slice(data);
                Ok(PutBufferOutcome::Staged)
            }
        }
    }

    /// Record the outcome of an apply started by
    /// [`Handle::fast_transfer_put_buffer`]. On failure the stream is put back
    /// so the client's retry replays it verbatim; on success the handle moves
    /// to `Applied` and further finalisers are no-ops.
    pub fn finish_fast_transfer_apply(&mut self, applied: bool, stream: Vec<u8>) {
        if let Self::FastTransferDestination { buffer, state, .. } = self
            && *state == FxDestinationState::Applying
        {
            if applied {
                *state = FxDestinationState::Applied;
                buffer.clear();
            } else {
                *buffer = stream;
                *state = FxDestinationState::RetryPending;
            }
        }
    }
}

/// Outcome of staging one upload chunk ([`Handle::fast_transfer_put_buffer`]).
#[derive(Debug, PartialEq, Eq)]
pub enum PutBufferOutcome {
    /// The chunk was staged, or the stream was already applied: acknowledge.
    Staged,
    /// A finalised stream is ready to apply outside the session lock.
    Apply(FastTransferStream),
}

/// A finalised FastTransfer upload stream lifted out of its handle.
#[derive(Debug, PartialEq, Eq)]
pub struct FastTransferStream {
    pub buffer: Vec<u8>,
    /// `SourceOperation` from the configure ([MS-OXCFXICS] §2.2.3.1.2.1.1).
    pub source_operation: u8,
    pub parent_backend_id: String,
    pub kind: FolderKind,
}

/// Why a chunk was refused ([`Handle::fast_transfer_put_buffer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBufferReject {
    /// The handle is not a FastTransfer destination.
    NotADestination,
    /// An apply is already running for this handle.
    Busy,
    /// The accumulated stream would exceed the configured cap.
    TooLarge,
}

/// Which backend owns a mailbox object â€” drives the ROPâ†’backend routing in
/// `store.rs`. Maps to the JMAP `Mailbox` role / CalDAV collection / CardDAV
/// addressbook naming in `store.rs::resolve_folder_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderKind {
    Mail,
    Calendar,
    Contacts,
    /// The synthetic root folder returned by `RopLogon` (the mailbox itself),
    /// the parent of Inbox/Calendar/Contacts. Cannot hold message contents.
    Root,
}

/// A materialised row in a table handle, ready to serialise on QueryRows.
/// `row_id` is the 64-bit MAPI folder/message id used as the row key; `cells`
/// are the resolved values for the table's `column_set`, in column order.
///
/// `source` carries the raw backend object the row was built from, so the
/// QueryRows handler can materialise `cells` lazily once `SetColumns` has
/// fixed the column set. It is typed as `Arc<dyn Any + Send + Sync>` to keep
/// `session.rs` decoupled from the `jmap`/`caldav`/`carddav` crate modules
/// (which would otherwise create a cross-module dependency cycle through the
/// session manager). The source is RETAINED for the table's lifetime: a later
/// `SetColumns` clears `cells`, and the next QueryRows rematerialises them for
/// the new column set — consuming the source would leave those rows with no
/// property values. The `Arc` is shared, so retention copies nothing.
#[derive(Clone)]
pub struct TableRow {
    pub row_id: u64,
    pub cells: Vec<crate::mapi::data::PropertyValue>,
    /// Opaque raw backend object the row was built from (a `JmapEmail`
    /// / `JmapMailbox` / parsed iCalendar `VEVENT` / `vCard`), kept so a new
    /// column set can be materialised. See the type's doc for the rationale.
    pub source: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

/// A contact's photo surfaced as a MAPI attachment
/// (`PR_ATTACHMENT_CONTACTPHOTO`). Carries the decoded bytes so the attachment
/// table and stream serve it without a second backend read (AUDIT.MD §28).
#[derive(Clone)]
pub struct ContactPhotoAttachment {
    pub bytes: std::sync::Arc<Vec<u8>>,
    pub mime: String,
    pub name: String,
}

impl std::fmt::Debug for TableRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TableRow")
            .field("row_id", &self.row_id)
            .field("cells", &self.cells)
            .field("source", &self.source.as_ref().map(|_| "<opaque>"))
            .finish()
    }
}

/// Legacy alias kept for callers that only need the discriminant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleKind {
    Folder,
    Message,
    Attachment,
    Stream,
    Table,
    FastTransferSource,
    FastTransferDestination,
    SyncUploadContext,
    TransferState,
    SearchFolder,
}

/// An entry in a session's handle table â€” kept for source compatibility with
/// the wider crate; new code uses `Handle` directly.
#[derive(Debug, Clone)]
pub struct HandleEntry {
    pub kind: HandleKind,
    pub backend_id: String,
}

/// The authenticated principal bound to a session. Carries the user's email
/// address only â€” never a password; passwords are validated once during the
/// `Connect` and discarded. Bearer/HMA principals carry the token's `oid`/
/// `upn` instead.
#[derive(Debug, Clone, Zeroize)]
pub struct SessionPrincipal {
    pub email: String,
    /// Whether the principal was authenticated via Basic auth (true) or via
    /// an Entra ID bearer token (false). Used by `logon.rs` to decide whether
    /// to delegate to Stalwart with stored credentials or to bridge the
    /// token.
    pub basic_auth: bool,
}

/// A MAPI/HTTP session. Mutable fields (handle table, last-seen) mutate under
/// the manager's lock; the principal is `Zeroize`-d on drop.
#[derive(Debug)]
pub struct Session {
    /// Opaque session id echoed back to the client by the transport layer.
    pub id: Uuid,
    pub principal: SessionPrincipal,
    /// The LogonId the client associated with this session at RopLogon time.
    /// Outlook may request any logon id (per MS-OXCROPS s.2.2.3.1.1); we
    /// store it so subsequent ROPs validate the same id.
    pub logon_id: Option<u8>,
    /// Server-object handle table, keyed by the client-chosen handle index in
    /// `[0, 255]`. The handle 0 is conventionally bound to the mailbox root
    /// at RopLogon time; `with_session_mut` is the supported mutation path.
    pub handles: HashMap<u8, Handle>,
    /// Staged composition state, keyed by the Message handle index it belongs
    /// to. A MAPI client composes a message by mutating this state (subject,
    /// body streams, attachments) and persists it with one
    /// `RopSaveChangesMessage`, because JMAP cannot patch a stored Email's
    /// content (RFC 8621 §4.6).
    pub compose: HashMap<u8, crate::mapi::compose::ComposeMessage>,
    /// Last-seen timestamp encoded as nanos since `EPOCH` to avoid a
    /// `parking_lot::Mutex` here â€” read/written from paths that already
    /// hold the `SessionManager` `RwLock` guard.
    pub last_seen: AtomicU64,
    pub created_at: Instant,
    /// Monotonic counter behind `alloc_search_folder_id`. A client-created
    /// search folder is session-local (no JMAP mailbox), so its FID only has to
    /// be unique within the session and stable across re-opens of the handle.
    next_search_folder_id: u64,
    /// The mailbox's receive-folder table ([MS-OXCSTOR] §2.2.1.3/§2.2.1.4):
    /// lowercased message class → registration. The durable copy lives in
    /// storage (`mapi_receive_folder`); this map is the session's working set,
    /// loaded at first use and kept in step with every mutation. Absent classes
    /// fall back through their parent classes and finally to the Inbox
    /// (§2.2.1.2).
    receive_folders: HashMap<String, ReceiveFolderRow>,
    /// Bumped by every receive-folder mutation and by every full replacement,
    /// so a storage read that STARTED earlier can refuse to overwrite state a
    /// later mutation already installed (the read is the slow half).
    receive_folders_generation: u64,
    /// Monotonic START ticket for receive-folder refreshes. Adoption requires
    /// `ticket > last_adopted_ticket`, so a refresh that started earlier can
    /// never overwrite the result of one that started later, even when both
    /// captured the same generation.
    receive_folders_refresh_seq: u64,
    receive_folders_last_adopted_seq: u64,
    /// Per-class START ticket of the seed (or legacy replacement) that last
    /// wrote the row. A seed may replace an earlier SEED for the same class
    /// only when it started later (`ticket > seed_seq[class]`). A class absent
    /// here but present in `receive_folders` was written by a client mutation
    /// or a full refresh and is authoritative — a seed never overwrites it.
    /// This is SEPARATE from `receive_folders_last_adopted_seq`: a single-row
    /// seed must not advance the full-table watermark, or a full snapshot that
    /// started earlier (and carries custom registrations the seed did not
    /// read) would be wrongly rejected and its registrations dropped.
    receive_folders_seed_seq: HashMap<String, u64>,
    /// Set by `RopSetSpooler` (§2.2.7.4): the client intends to act as a mail
    /// spooler. Purely informational for the gateway, which submits directly.
    is_spooler: bool,
    /// `LogonFlags.Private` ([MS-OXCSTOR] §2.2.1.1.1) from the RopLogon that
    /// created the session. `RopWritePerUserInformation` conditions its
    /// trailing `ReplGuid` on it (§2.2.3.13.1).
    is_private_logon: bool,
}

/// The bytes behind a `Handle::Stream`. An `RwLock` (not a bare `Vec`) so a
/// clone shares the SAME buffer: writes through either handle are visible in
/// both, as [MS-OXCPRPT] §3.2.5.24 requires, without an allocation per clone.
/// All access happens under the session lock, so the lock is never contended.
pub type StreamBytes = std::sync::Arc<parking_lot::RwLock<Vec<u8>>>;

/// Shared "has uncommitted edits" flag for a `Handle::Stream`. It lives in an
/// `Arc` shared by a stream and every `RopCloneStream` clone, so a write
/// through one handle marks the shared bytes dirty for ALL of them
/// ([MS-OXCPRPT] §3.2.5.24). A per-handle bool let a clone drop the only dirty
/// flag when its sibling was released, and `SaveChanges` then skipped the
/// edited bytes.
pub type DirtyFlag = std::sync::Arc<std::sync::atomic::AtomicBool>;

/// A fresh, clean shared dirty flag.
pub fn new_dirty_flag() -> DirtyFlag {
    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))
}

/// One row of the mailbox's receive-folder table ([MS-OXCSTOR] §2.2.1.4.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiveFolderRow {
    /// The class exactly as the client registered it — echoed back as the
    /// `ExplicitMessageClass` of `RopGetReceiveFolder`.
    pub explicit_class: String,
    /// `PidTagFolderId`: the FID mail of the class is delivered to.
    pub folder_id: u64,
    /// `PidTagLastModificationTime` (FILETIME, 100 ns since 1601-01-01 UTC).
    pub modified: u64,
}

impl Session {
    pub fn touch(&self) {
        // Lock-free: store nanos since `EPOCH` into the atomic. This avoids
        // acquiring a Mutex while the caller may already hold the
        // `SessionManager` RwLock (read or write) â€” eliminating the
        // potential for lock-ordering surprises across `get`, `with_*`, and
        // `sweep_idle`. The atomic is monotonic enough for idle-TTL
        // comparisons; sub-millisecond precision loss at startup is fine.
        self.last_seen
            .store(epoch_nanos(Instant::now()), Ordering::Relaxed);
    }

    /// Allocate a FID for a client-created search folder. The value is derived
    /// from the session id and a monotonic counter through the same domain-
    /// separated FNV projection `store::folder_id_from_backend` uses, so it is
    /// stable for the lifetime of the handle and never 0.
    pub fn alloc_search_folder_id(&mut self) -> u64 {
        self.next_search_folder_id = self.next_search_folder_id.saturating_add(1);
        crate::mapi::store::folder_id_from_backend(&format!(
            "__search__:{}:{}",
            self.id, self.next_search_folder_id
        ))
    }

    /// Record a receive-folder registration for `message_class`
    /// ([MS-OXCSTOR] §2.2.1.3). The class is matched case-insensitively;
    /// `modified` is the row's FILETIME (§2.2.1.4.2).
    pub fn set_receive_folder(&mut self, message_class: &str, folder_id: u64, modified: u64) {
        self.receive_folders_generation = self.receive_folders_generation.wrapping_add(1);
        // A client registration is authoritative: drop any seed ownership so a
        // later seed can never overwrite it.
        self.receive_folders_seed_seq
            .remove(&message_class.to_ascii_lowercase());
        self.receive_folders.insert(
            message_class.to_ascii_lowercase(),
            ReceiveFolderRow {
                explicit_class: message_class.to_string(),
                folder_id,
                modified,
            },
        );
    }

    /// Delete a receive-folder registration (a `RopSetReceiveFolder` whose
    /// FolderId is zero, [MS-OXCSTOR] §3.2.5.3). Returns whether a row existed.
    pub fn remove_receive_folder(&mut self, message_class: &str) -> bool {
        self.receive_folders_generation = self.receive_folders_generation.wrapping_add(1);
        self.receive_folders_seed_seq
            .remove(&message_class.to_ascii_lowercase());
        self.receive_folders
            .remove(&message_class.to_ascii_lowercase())
            .is_some()
    }

    /// The receive-folder map's mutation generation. A caller that reads the
    /// durable table across an `await` captures this first and adopts its
    /// snapshot only while it is unchanged.
    pub fn receive_folders_generation(&self) -> u64 {
        self.receive_folders_generation
    }

    /// Take a START ticket for a receive-folder refresh. The ticket orders
    /// adoptions by the time the read STARTED, not by the time it finished.
    pub fn begin_receive_folder_refresh(&mut self) -> u64 {
        self.receive_folders_refresh_seq = self.receive_folders_refresh_seq.wrapping_add(1);
        self.receive_folders_refresh_seq
    }

    /// Replace the working set with the rows loaded from storage. Returns
    /// `false` (adopting nothing) when a LOCAL mutation landed since
    /// `generation` was captured — the in-memory map is then NEWER than the
    /// snapshot — or when a refresh that STARTED LATER has already been
    /// adopted.
    ///
    /// Ordering is carried by the START ticket alone, never by the mutation
    /// generation: a successful replacement records the ticket but does NOT
    /// bump the generation. Bumping it on adoption would make the FIRST
    /// finisher invalidate a later-STARTED refresh that read newer data. With
    /// the ticket as the only ordering signal: if the later-started refresh
    /// finishes first, the earlier one is refused by `ticket <=
    /// last_adopted_seq`; if the earlier one finishes first, the later one
    /// still adopts because its ticket is larger. A local write (which bumps
    /// the generation) still invalidates every in-flight refresh.
    pub fn replace_receive_folders_if_unchanged(
        &mut self,
        generation: u64,
        ticket: u64,
        rows: impl IntoIterator<Item = (String, String, u64, u64)>,
    ) -> bool {
        if generation != self.receive_folders_generation
            || ticket <= self.receive_folders_last_adopted_seq
        {
            return false;
        }
        self.receive_folders = rows
            .into_iter()
            .map(|(key, explicit_class, folder_id, modified)| {
                (
                    key.to_ascii_lowercase(),
                    ReceiveFolderRow {
                        explicit_class,
                        folder_id,
                        modified,
                    },
                )
            })
            .collect();
        self.receive_folders_last_adopted_seq = ticket;
        // The refresh adopts the whole durable table; every class it installs
        // is now authoritative, so no seed owns any of them.
        self.receive_folders_seed_seq.clear();
        true
    }

    /// Adopt a SEEDED row (a §3.2.3 default) only while no client mutation
    /// landed since `generation` was captured. A seed never overwrites a row
    /// the working set already OWNS (a client registration or a full-refresh
    /// adoption): it only fills a class that is absent, or replaces an earlier
    /// SEED for the same class when this seed STARTED LATER (per-class
    /// `seed_seq`). Crucially, a seed does NOT advance the full-table refresh
    /// watermark `receive_folders_last_adopted_seq`: a single-row seed
    /// advancing it would make a full snapshot that started EARLIER be
    /// rejected, dropping the custom registrations that snapshot carried.
    /// Returns whether the row was adopted.
    pub fn set_receive_folder_if_unchanged(
        &mut self,
        generation: u64,
        ticket: u64,
        message_class: &str,
        folder_id: u64,
        modified: u64,
    ) -> bool {
        if generation != self.receive_folders_generation {
            return false;
        }
        let key = message_class.to_ascii_lowercase();
        // A full refresh that STARTED LATER already adopted the table WITHOUT
        // this class (its row was deleted), so a seed that started EARLIER must
        // not resurrect it. A seed started AFTER the refresh (ticket >=
        // last_adopted_seq) may still fill an absent default.
        if !self.receive_folders.contains_key(&key)
            && ticket < self.receive_folders_last_adopted_seq
        {
            return false;
        }
        // A row present but not seed-owned came from a client registration or
        // a full refresh; it is authoritative and a seed must not overwrite it.
        if self.receive_folders.contains_key(&key)
            && !self.receive_folders_seed_seq.contains_key(&key)
        {
            return false;
        }
        if let Some(&prev) = self.receive_folders_seed_seq.get(&key)
            && ticket <= prev
        {
            return false;
        }
        // Adopt WITHOUT bumping the mutation generation: a seed is not a
        // client mutation, and bumping here would make a later-STARTED refresh
        // refuse to install its newer snapshot.
        self.receive_folders.insert(
            key.clone(),
            ReceiveFolderRow {
                explicit_class: message_class.to_string(),
                folder_id,
                modified,
            },
        );
        self.receive_folders_seed_seq.insert(key, ticket);
        true
    }

    /// Adopt a legacy-layout row's REPLACEMENT. Unlike a plain seed this DOES
    /// overwrite the working set, but only when the existing row is itself the
    /// legacy-layout row being replaced (or absent): a resolvable row adopted
    /// by a refresh is newer and is left untouched, so the replacement never
    /// regresses a newer registration. Like a seed it does NOT advance the
    /// full-table refresh watermark.
    pub fn replace_legacy_receive_folder_if_unchanged(
        &mut self,
        generation: u64,
        ticket: u64,
        message_class: &str,
        folder_id: u64,
        modified: u64,
    ) -> bool {
        if generation != self.receive_folders_generation {
            return false;
        }
        let key = message_class.to_ascii_lowercase();
        match self.receive_folders.get(&key) {
            Some(existing) => {
                if crate::mapi::store::is_current_folder_id_layout(existing.folder_id) {
                    return false;
                }
                if let Some(&prev) = self.receive_folders_seed_seq.get(&key)
                    && ticket <= prev
                {
                    return false;
                }
            }
            None => {
                // Absent because a LATER-STARTED full refresh adopted the table
                // without it (the legacy row was dropped): a stale replacement
                // must not resurrect it; a fresh seed re-adds the default.
                if ticket < self.receive_folders_last_adopted_seq {
                    return false;
                }
            }
        }
        self.receive_folders.insert(
            key.clone(),
            ReceiveFolderRow {
                explicit_class: message_class.to_string(),
                folder_id,
                modified,
            },
        );
        self.receive_folders_seed_seq.insert(key, ticket);
        true
    }

    /// Whether a class is registered (exact, case-insensitive match).
    pub fn has_receive_folder(&self, message_class: &str) -> bool {
        self.receive_folders
            .contains_key(&message_class.to_ascii_lowercase())
    }

    /// Exact-class registration, without the parent-chain walk. Used to answer
    /// a class the client registered itself (or the IPC row) before the
    /// Inbox-backed defaults are seeded.
    pub fn receive_folder_exact(&self, message_class: &str) -> Option<(u64, String)> {
        self.receive_folders
            .get(&message_class.to_ascii_lowercase())
            .map(|row| (row.folder_id, row.explicit_class.clone()))
    }

    /// Resolve the receive folder for `message_class`, walking parent classes
    /// (`ipm.note.x` → `ipm.note` → `ipm`) per [MS-OXCSTOR] §2.2.1.2 ("that
    /// class and all subclasses"). Returns the matched folder FID plus the
    /// message class it was registered under (the `ExplicitMessageClass` the
    /// response echoes). `None` when no class is registered.
    pub fn receive_folder(&self, message_class: &str) -> Option<(u64, String)> {
        let mut class = message_class.to_ascii_lowercase();
        loop {
            if let Some(row) = self.receive_folders.get(&class) {
                return Some((row.folder_id, row.explicit_class.clone()));
            }
            let Some((parent, _)) = class.rsplit_once('.') else {
                break;
            };
            if parent.is_empty() {
                break;
            }
            class.truncate(parent.len());
        }
        self.receive_folders
            .get("")
            .map(|row| (row.folder_id, row.explicit_class.clone()))
    }

    /// All receive-folder registrations as `(class as registered, folder FID,
    /// last-modification FILETIME)` triples, for `RopGetReceiveFolderTable`
    /// ([MS-OXCROPS] §2.2.3.4.2).
    pub fn receive_folder_entries(&self) -> Vec<(String, u64, u64)> {
        self.receive_folders
            .values()
            .map(|row| (row.explicit_class.clone(), row.folder_id, row.modified))
            .collect()
    }

    /// Record the client's spooler intent ([MS-OXOMSG] §2.2.5.1).
    pub fn set_spooler(&mut self) {
        self.is_spooler = true;
    }

    /// Whether the client has identified itself as a mail spooler.
    pub fn is_spooler(&self) -> bool {
        self.is_spooler
    }

    /// Record the `Private` bit of the RopLogon that created the session.
    pub fn set_private_logon(&mut self, private: bool) {
        self.is_private_logon = private;
    }

    /// Whether the session's logon carried `LogonFlags.Private`
    /// ([MS-OXCSTOR] §2.2.1.1.1).
    pub fn is_private_logon(&self) -> bool {
        self.is_private_logon
    }

    /// Pick the lowest free handle index in `[0, 255]`, install `handle`
    /// there, and return the index. Returns `None` if the table is full
    /// (all 256 slots in use). ROP clients choose their own output-handle
    /// index via RopHeader4's `OutputHandleIndex`, but for ROPs that
    /// implicitly allocate a server-side handle (none in the Phase-1 set),
    /// this is the allocator. RopOpenFolder/SetColumns callers instead
    /// install at a fixed client-chosen index via `handles.insert`.
    pub fn alloc_handle(&mut self, handle: Handle) -> Option<u8> {
        use std::collections::hash_map::Entry;
        for idx in 0u8..=255u8 {
            if let Entry::Vacant(e) = self.handles.entry(idx) {
                e.insert(handle);
                return Some(idx);
            }
        }
        None
    }

    /// Drop a handle (called by `RopRelease`).
    pub fn free_handle(&mut self, idx: u8) -> bool {
        self.compose.remove(&idx);
        self.handles.remove(&idx).is_some()
    }

    /// Install `handle` at the client-chosen `idx`, returning the displaced
    /// handle (almost always `None` in practice; MAPI clients reserve each
    /// output index only once per connection). Replacing a Message handle
    /// discards its staged composition state.
    pub fn set_handle(&mut self, idx: u8, handle: Handle) -> Option<Handle> {
        if matches!(self.handles.get(&idx), Some(Handle::Message { .. })) {
            self.compose.remove(&idx);
        }
        self.handles.insert(idx, handle)
    }

    /// Borrow the staged composition of the Message handle at `idx`, creating
    /// an empty state for a message that has none yet.
    pub fn compose_mut(&mut self, idx: u8) -> &mut crate::mapi::compose::ComposeMessage {
        self.compose.entry(idx).or_default()
    }

    /// Borrow the staged composition of the Message handle at `idx`, if any.
    pub fn compose(&self, idx: u8) -> Option<&crate::mapi::compose::ComposeMessage> {
        self.compose.get(&idx)
    }

    /// Borrow the handle at `idx` mutably for an in-place update (e.g.
    /// advancing a table cursor or replacing the column set).
    pub fn handle_mut(&mut self, idx: u8) -> Option<&mut Handle> {
        self.handles.get_mut(&idx)
    }

    /// Borrow the handle at `idx` immutably (e.g. to snapshot a table's row set
    /// for a FastTransfer source copy before re-borrowing the session mutably
    /// to install the output handle, avoiding an aliased borrow).
    pub fn handle(&self, idx: u8) -> Option<&Handle> {
        self.handles.get(&idx)
    }

    /// Resident bytes of the composition this session is staging: the writable
    /// stream buffers (body/attachment uploads in flight) plus the attachment
    /// bytes already committed to a staged attachment.
    ///
    /// The MAPI compose budget is enforced against this total at write time —
    /// checking only at `RopSaveChangesAttachment` would be too late, because
    /// the memory has already been allocated by then (256 unbounded attachment
    /// streams are enough to exhaust the container).
    ///
    /// Read-only streams are excluded on purpose: they are downloads of an
    /// existing item, bounded per stream by `max_attachment_bytes` at open
    /// time, and charging them to the compose budget would refuse a legitimate
    /// large download while a draft is open.
    ///
    /// A writable stream CLONED by `RopCloneStream` shares its `Arc` cell, so
    /// the shared payload is charged EXACTLY ONCE (identity, not per handle):
    /// counting it per handle would refuse a write that fits. The write guards
    /// subtract the destination cell's current charge before adding its new
    /// length, so a clone never makes the budget see double.
    pub fn staged_compose_bytes(&self) -> usize {
        let mut charged: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let streams = self
            .handles
            .values()
            .filter_map(|h| match h {
                Handle::Stream {
                    data, read_only, ..
                } if !*read_only => data.as_ref().map(|d| {
                    let key = std::sync::Arc::as_ptr(d) as usize;
                    (key, d.read().len())
                }),
                _ => None,
            })
            .filter(|(key, _)| charged.insert(*key))
            .map(|(_, len)| len)
            .sum::<usize>();
        let attachments = self
            .compose
            .values()
            .flat_map(|c| c.attachments.iter())
            .filter_map(|a| a.data.as_ref().map(|d| d.len()))
            .sum::<usize>();
        streams.saturating_add(attachments)
    }
}

/// Thread-safe session manager.
#[derive(Debug, Clone)]
pub struct SessionManager {
    inner: Arc<RwLock<HashMap<Uuid, Session>>>,
    idle_ttl: Duration,
    /// Spooler locks ([MS-OXOMSG] §3.3.5.6), keyed by
    /// `(canonical mailbox owner, message id)` → the session holding it. A lock
    /// must be visible to every session OF THAT MAILBOX so a second client's
    /// `lstLock` fails with `ecNotInQueue`, but two mailboxes may use the same
    /// message id: without the owner in the key, one mailbox's lock would make
    /// another mailbox's `lstLock` fail. The lock is released with the owning
    /// session.
    message_locks: Arc<RwLock<HashMap<(String, u64), Uuid>>>,
    /// Per-session notification sink registry (MS-OXCNOTIF). Lives outside the
    /// handle table because `tokio::sync::broadcast::Receiver` is neither
    /// `Clone` nor a cheap snapshot; the `NotificationWait` and post-wait
    /// `Execute` paths reach the sinks through `with_sink_mut` /
    /// `drain_for_execute`. Torn down alongside the session on `Disconnect` /
    /// idle expiry.
    notifications: Arc<NotificationRegistry>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_SESSION_IDLE_TTL)
    }
    pub fn with_ttl(idle_ttl: Duration) -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            idle_ttl,
            message_locks: Arc::new(RwLock::new(HashMap::new())),
            notifications: Arc::new(NotificationRegistry::new()),
        }
    }

    /// `lstLock` ([MS-OXOMSG] §3.3.5.6): take the message's spooler lock for
    /// `session_id`. Succeeds when the message is unlocked or already locked by
    /// the same session; returns `false` when ANOTHER session holds it.
    pub fn lock_message(&self, session_id: Uuid, message_id: u64) -> bool {
        // Take the sessions READ guard across the liveness check and the
        // insert. Teardown removes the session and releases its locks while
        // holding the sessions WRITE guard, so the two are ordered: either
        // this observes the session alive and teardown's release runs after
        // the insert, or the session is already gone and the lock is refused.
        // Without the guard, a lock inserted between `remove`'s map removal
        // and its lock sweep leaked forever (the session that owned it no
        // longer existed to release it).
        let sessions = self.inner.read();
        let Some(session) = sessions.get(&session_id) else {
            return false;
        };
        let key = (canonicalize_owner(&session.principal.email), message_id);
        let mut locks = self.message_locks.write();
        match locks.get(&key) {
            Some(owner) => *owner == session_id,
            None => {
                locks.insert(key, session_id);
                true
            }
        }
    }

    /// `lstUnlock`/`lstFinished` ([MS-OXOMSG] §3.3.5.6): release the lock when
    /// `session_id` owns it. An already-unlocked message is a no-op success;
    /// another session's lock is refused.
    pub fn unlock_message(&self, session_id: Uuid, message_id: u64) -> bool {
        let owner_key = self
            .inner
            .read()
            .get(&session_id)
            .map(|s| canonicalize_owner(&s.principal.email));
        let Some(owner_key) = owner_key else {
            return false;
        };
        let key = (owner_key, message_id);
        let mut locks = self.message_locks.write();
        match locks.get(&key) {
            Some(owner) if *owner == session_id => {
                locks.remove(&key);
                true
            }
            Some(_) => false,
            None => true,
        }
    }

    /// The session holding `message_id`'s spooler lock for `owner`, when
    /// locked.
    pub fn message_lock_owner(&self, owner: &str, message_id: u64) -> Option<Uuid> {
        self.message_locks
            .read()
            .get(&(canonicalize_owner(owner), message_id))
            .copied()
    }

    /// Drop every spooler lock owned by a session that is going away.
    fn release_message_locks(&self, session_id: &Uuid) {
        self.message_locks
            .write()
            .retain(|_, owner| owner != session_id);
    }

    /// The default idle-TTL in whole seconds. The background sweeper in
    /// `main.rs` uses this to set its tick cadence.
    pub fn default_idle_secs() -> u64 {
        DEFAULT_SESSION_IDLE_TTL.as_secs()
    }

    /// Shared notification sink registry for this session manager (audit §2e).
    pub fn notifications(&self) -> &Arc<NotificationRegistry> {
        &self.notifications
    }

    /// Allocate a new session for `principal` and return its id.
    pub fn create(&self, principal: SessionPrincipal) -> Uuid {
        let id = Uuid::new_v4();
        let session = Session {
            id,
            principal,
            logon_id: None,
            handles: HashMap::new(),
            compose: HashMap::new(),
            last_seen: AtomicU64::new(epoch_nanos(Instant::now())),
            created_at: Instant::now(),
            next_search_folder_id: 0,
            receive_folders: HashMap::new(),
            receive_folders_generation: 0,
            receive_folders_refresh_seq: 0,
            receive_folders_last_adopted_seq: 0,
            receive_folders_seed_seq: HashMap::new(),
            is_spooler: false,
            is_private_logon: false,
        };
        self.inner.write().insert(id, session);
        id
    }

    /// Look up a session and return an owned snapshot of the fields callers
    /// need. We deliberately return an owned `SessionSnapshot` rather than a
    /// borrow-into-the-lock: parking_lot's `RwLockReadGuard` cannot lend a
    /// `&Session` out past the guard's lifetime without referencing the
    /// guard itself, and that pattern is unsound against a concurrent
    /// `remove()`. The snapshot is cheap (one String + small handle table).
    pub fn get(&self, id: &Uuid) -> Option<SessionSnapshot> {
        let guard = self.inner.read();
        guard.get(id).map(|s| {
            s.touch();
            SessionSnapshot {
                id: s.id,
                principal: s.principal.clone(),
                logon_id: s.logon_id,
                handles: s.handles.clone(),
            }
        })
    }

    /// Bind `logon_id` to a session (called by the `RopLogon` path so the
    /// subsequent Execute ROPs can echo the same LogonId). Returns false if
    /// the session has gone away.
    pub fn set_logon_id(&self, id: &Uuid, logon_id: u8) -> bool {
        let mut guard = self.inner.write();
        if let Some(s) = guard.get_mut(id) {
            s.logon_id = Some(logon_id);
            true
        } else {
            false
        }
    }

    /// Run `f` against the live session under the write lock and return its
    /// result. This is the supported mutation path: the ROP dispatcher does
    /// every handle-table cell change (alloc a new handle, advance a table
    /// cursor, replace a folder/message handle, mark a message saved) through
    /// this closure so the lock is held for the atomic duration of the
    /// change. `f` receives the `Session` and is expected to keep its
    /// mutations lock-local (no awaiting).
    pub fn with_session_mut<R>(&self, id: &Uuid, f: impl FnOnce(&mut Session) -> R) -> Option<R> {
        let mut guard = self.inner.write();
        guard.get_mut(id).map(|s| {
            s.touch();
            f(s)
        })
    }

    /// Convenience: snapshot a single live handle (clone) under the read lock.
    pub fn with_handle<R>(
        &self,
        id: &Uuid,
        handle_index: u8,
        f: impl FnOnce(&Handle) -> R,
    ) -> Option<R> {
        let guard = self.inner.read();
        guard
            .get(id)
            .and_then(|s| s.handles.get(&handle_index).map(f))
    }

    /// Remove a session (called by `Disconnect` or on idle expiry).
    pub fn remove(&self, id: &Uuid) -> bool {
        // Hold the sessions write guard while the lock sweep runs: that is the
        // ordering `lock_message` relies on to keep a lock from outliving its
        // owner.
        let mut guard = self.inner.write();
        let removed = guard.remove(id);
        if let Some(mut s) = removed {
            // Dropping zeroes the Zeroize principal in-place.
            s.principal.zeroize();
            // Drop the session's notification sinks too, so the broadcast
            // receivers are released and don't linger past the session.
            self.notifications.clear_session(id);
            // A spooler lock dies with its owner ([MS-OXOMSG] §3.3.5.6).
            self.release_message_locks(id);
            drop(guard);
            true
        } else {
            drop(guard);
            false
        }
    }

    /// Sweep sessions whose last-seen is older than the idle TTL. Returns the
    /// count removed. Called periodically by the handler.
    pub fn sweep_idle(&self) -> usize {
        let now_nanos = epoch_nanos(Instant::now());
        let ttl = self.idle_ttl;
        let mut guard = self.inner.write();
        let to_remove: Vec<_> = guard
            .iter()
            .filter_map(|(k, v)| {
                let last_nanos = v.last_seen.load(Ordering::Relaxed);
                // Age in nanos since last-seen; saturating on the
                // (impossible-in-practice) backwards clock.
                let age_nanos = now_nanos.saturating_sub(last_nanos);
                if Duration::from_nanos(age_nanos) > ttl {
                    Some(*k)
                } else {
                    None
                }
            })
            .collect();
        let n = to_remove.len();
        for k in &to_remove {
            if let Some(mut s) = guard.remove(k) {
                s.principal.zeroize();
                self.notifications.clear_session(k);
            }
        }
        if !to_remove.is_empty() {
            // Locks die with their owning session ([MS-OXOMSG] §3.3.5.6).
            // Released under the sessions write guard, like `remove`. A set
            // keeps the sweep linear in the lock count instead of scanning the
            // expired vector once per lock while the write guard is held.
            let expired: std::collections::HashSet<Uuid> = to_remove.iter().copied().collect();
            self.message_locks
                .write()
                .retain(|_, owner| !expired.contains(owner));
        }
        drop(guard);
        n
    }

    pub fn len(&self) -> usize {
        self.inner.read().len()
    }
    pub fn is_empty(&self) -> bool {
        self.inner.read().is_empty()
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// An owned snapshot of the session fields callers need, produced under the
/// manager's read lock and released immediately. Avoids the borrow-past-guard
/// lifetime problem.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub id: Uuid,
    pub principal: SessionPrincipal,
    pub logon_id: Option<u8>,
    pub handles: HashMap<u8, Handle>,
}

// ---------------------------------------------------------------------------
// MAPI/HTTP notification sinks (MS-OXCNOTIF / MS-OXWSNTIF).
//
// `RopRegisterNotification` (MS-OXCROPS Â§2.2.14.1) installs a notification
// *Server object* at the client-chosen `OutputHandleIndex`; the client later
// polls it with `NotificationWait` (MS-OXCMAPIHTTP Â§2.2.4.4) and the queued
// events are delivered back as `RopNotify` (MS-OXCROPS Â§2.2.14.2) responses on
// the next `Execute`. The sink is NOT a MAPI property handle and therefore
// does NOT live in the clone/snapshot-friendly `Handle` table â€” a
// `tokio::sync::broadcast::Receiver` is neither `Clone` nor a cheap snapshot.
// Instead the sinks live in a separate per-session registry owned by the
// `SessionManager`, keyed by `(session_id, output_handle_index)`, and are
// drained explicitly from the `NotificationWait` and `Execute` paths.
//
// Each sink subscribes to the shared `SubscriptionManager` broadcast (the same
// feed the EWS path publishes into) and filters by owner (the session
// principal's canonical email), the requested MAPI `NotificationTypes` bitmask,
// and the requested folder scope (`WantWholeStore` or a single folder id). This
// closes the EWS-only notification gap (audit Â§2e): events raised by EWS handlers
// â€” and by the MAPI property-write arms that publish into the broadcast â€” reach
// Classic Outlook's MAPI `NotificationWait` long-poll, so the client no longer
// aggressively re-polls and new-mail / change toasts fire in real time.
// ---------------------------------------------------------------------------

/// The MAPI `NotificationTypes` bitmask (MS-OXCNOTIF Â§2.2.1.1) the client
/// registered interest in. The low 12 bits are the event-type selectors; bit
/// 0x0400 is the "Extended" reserved flag (an extra reserved byte then follows
/// in the request, consumed by the codec).
pub const NT_NEW_MAIL: u16 = 0x0002;
pub const NT_OBJECT_CREATED: u16 = 0x0004;
pub const NT_OBJECT_DELETED: u16 = 0x0008;
pub const NT_OBJECT_MODIFIED: u16 = 0x0010;
pub const NT_OBJECT_MOVED: u16 = 0x0020;
pub const NT_OBJECT_COPIED: u16 = 0x0040;
pub const NT_SEARCH_COMPLETED: u16 = 0x0080;
pub const NT_TABLE_MODIFIED: u16 = 0x0100;

/// The folder scope a notification sink is interested in. `WholeStore` matches
/// every folder the owner principal sees; `Folder(row_id)` restricts the feed
/// to events whose backend folder id maps -- via `store::folder_id_from_backend`
/// -- to the client-requested MAPI row id (decoded from the
/// `RopRegisterNotification` `FolderId`). Carried as a row id, NOT a
/// pre-resolved backend id, so the subscription honours the client's filter
/// without depending on an open `Handle::Folder` at registration time (the
/// client may release the folder handle before registering, or register against
/// a folder reached through a table row) and never widens an unresolvable scope
/// to the whole store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationScope {
    WholeStore,
    Folder(u64),
}

/// A per-session, per-handle notification subscription installed by
/// `RopRegisterNotification` (MS-OXCROPS §2.2.14.1). The sink holds a
/// `broadcast::Receiver` on the shared `SubscriptionManager` feed plus the
/// owner/types/scope filter, so `NotificationWait` can block on it and the
/// post-wait `Execute` can drain pending events into `RopNotify` responses.
///
/// Because `tokio::sync::broadcast::Receiver` cannot peek without consuming,
/// the sink buffers accepted events pulled off the broadcast into an internal
/// `pending` queue (`pump` moves broadcast->queue; `has_pending` reads the
/// queue; `drain_one` pops it). The queue persists across the separate
/// `NotificationWait` and `Execute` HTTP requests so an event observed by the
/// long-poll is still there for the post-wait `Execute` to emit as `RopNotify`.
///
/// The sink is `!Clone` by design: each `RopRegisterNotification` request owns
/// exactly one broadcast receiver, and cloning would silently share the queue
/// across two `NotificationWait` pollers (each would drain the other's events).
#[derive(Debug)]
pub struct MapiNotificationSink {
    /// The owner the sink filters to — the session principal's canonical email.
    /// Events raised for another mailbox are dropped by `accepts`.
    pub owner: String,
    /// The `NotificationTypes` bitmask the client requested (see `NT_*`).
    pub notification_types: u16,
    /// The folder scope the client requested.
    pub scope: NotificationScope,
    /// The `LogonId` the client associated with this notification registration;
    /// echoed verbatim in each emitted `RopNotify` response per MS-OXCROPS
    /// §2.2.14.2.1.
    pub logon_id: u8,
    /// Persistent broadcast receiver on the shared `SubscriptionManager` feed.
    /// Private — the sink's `pump` is the only caller, so the queue/recv
    /// ordering invariants cannot be broken by a stray `receiver.try_recv()`
    /// outside the sink.
    receiver: broadcast::Receiver<NotificationEvent>,
    /// Buffered, accepted (owner+types+scope-matched) events pulled off the
    /// broadcast by `pump`. Survives across HTTP requests so a `NotificationWait`
    /// that observes an event-as-pending still has it for the post-wait `Execute`
    /// `RopNotify` delivery. Bounded by [`SINK_PENDING_CAP`]; overflow drops the
    /// oldest.
    pending: std::collections::VecDeque<NotificationEvent>,
    /// RAII lease on this sink's reference to the mailbox's live JMAP push
    /// monitor. Present only when the registration actually spawned/joined a
    /// monitor (NewMail requested with a JMAP client and credentials). Dropping
    /// the sink releases the lease, so every teardown path — `RopRelease`,
    /// `Disconnect`, idle sweep, or a replaced sink — cancels the monitor when
    /// the last reference goes away. This is what closes the abandoned-session
    /// leak: cleanup is a consequence of dropping the sink, not a separate step
    /// a teardown path could forget.
    monitor_lease: Option<crate::jmap_push::MonitorLease>,
}

/// The notification event the shared feed broadcasts; re-exported from
/// `crate::notifications` so the session module keeps a single canonical type
/// rather than redefining a parallel one.
pub use crate::notifications::NotificationEvent;

/// Hard cap on the per-sink `pending` queue so a registration that is never
/// drained (a stuck client) cannot grow the buffer unboundedly. 256 events is a
/// generous upper bound for one NotificationWait→Execute turn (the typical
/// Outlook poll drains immediately); overflow drops the oldest.
const SINK_PENDING_CAP: usize = 256;

impl MapiNotificationSink {
    /// Construct a sink around a raw broadcast receiver; the `pending` queue
    /// starts empty (the client subscribes from "now" forward).
    pub fn new(
        owner: String,
        notification_types: u16,
        scope: NotificationScope,
        logon_id: u8,
        receiver: broadcast::Receiver<NotificationEvent>,
    ) -> Self {
        Self {
            owner,
            notification_types,
            scope,
            logon_id,
            receiver,
            pending: std::collections::VecDeque::new(),
            monitor_lease: None,
        }
    }

    /// Attach the RAII lease on this sink's push-monitor reference. Set at
    /// registration time only when a monitor was actually ensured; dropping the
    /// sink then releases it. Consumes and returns `self` for builder-style use.
    pub fn with_monitor_lease(mut self, lease: Option<crate::jmap_push::MonitorLease>) -> Self {
        self.monitor_lease = lease;
        self
    }

    /// Whether this sink is authorised/filtered to receive `event`. Mirrors
    /// `SubscriptionManager`'s owner/folder filter but uses the MAPI
    /// `NotificationTypes` bitmask the client requested rather than the
    /// EWS event-type-name set, so the MAPI client gets exactly the event
    /// classes it subscribed to (e.g. NewMail only).
    ///
    /// The owner comparison is canonicalised (case-folded + trimmed) so a
    /// divergence between the session principal's email recorded at
    /// registration and the owner string `publish_event` recorded at the
    /// item-CRUD call site never drops a notification.
    pub fn accepts(&self, event: &NotificationEvent) -> bool {
        if canonicalize_owner(event.owner()) != canonicalize_owner(&self.owner) {
            return false;
        }
        if !self.type_matches(event) {
            return false;
        }
        if let NotificationScope::Folder(want_row) = self.scope {
            return event.matches_mapi_folder_row(want_row);
        }
        true
    }

    /// Map a `NotificationEvent` to its MAPI `NotificationType` bit and test
    /// the client-requested bitmask. `TableModified`/`SearchCompleted` are not
    /// raised on the broadcast feed in this phase, so they map to no bit (a
    /// client requesting only those never fires the sink — matching the legacy
    /// gateway's "no table push" behaviour).
    fn type_matches(&self, event: &NotificationEvent) -> bool {
        let bit = match event {
            NotificationEvent::NewMail { .. } => NT_NEW_MAIL,
            NotificationEvent::ItemCreated { .. } => NT_OBJECT_CREATED,
            NotificationEvent::ItemDeleted { .. } => NT_OBJECT_DELETED,
            NotificationEvent::ItemModified { .. } => NT_OBJECT_MODIFIED,
            NotificationEvent::ItemMoved { .. } => NT_OBJECT_MOVED,
            NotificationEvent::ItemCopied { .. } => NT_OBJECT_COPIED,
        };
        (self.notification_types & bit) != 0
    }

    /// Non-blockingly drain the broadcast receiver into `pending`, keeping only
    /// events `accepts` admits (owner + types + folder scope). Idempotent and
    /// safe to call before every `has_pending` / `drain_one`; a `Lagged`
    /// overflow logs a warning and continues (the receiver resynchronises from
    /// the next live send). Returns the number of NEW events admitted.
    pub fn pump(&mut self) -> usize {
        let mut admitted = 0;
        loop {
            match self.receiver.try_recv() {
                Ok(ev) => {
                    if self.accepts(&ev) {
                        if self.pending.len() >= SINK_PENDING_CAP {
                            self.pending.pop_front();
                        }
                        self.pending.push_back(ev);
                        admitted += 1;
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => {
                    tracing::warn!(
                        skipped = n,
                        "MAPI notification sink lagged broadcast; resync from next send"
                    );
                    continue;
                }
            }
        }
        admitted
    }

    /// Whether `pending` (after a `pump`) holds at least one event ready to
    /// deliver. Non-consuming; the caller drains with `drain_one`.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Pop one accepted event off the `pending` queue (consumed once — the
    /// post-wait `Execute` that emits the `RopNotify` is its sole consumer).
    pub fn drain_one(&mut self) -> Option<NotificationEvent> {
        self.pending.pop_front()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Per-session registry of active notification sinks keyed by their
/// `RopRegisterNotification` output handle index. Owned by the
/// `SessionManager` so sinks are torn down on session expiry / `Disconnect`
/// alongside the handle table, and so `NotificationWait` / `Execute` can reach
/// them without cloning receivers across threads.
#[derive(Default)]
pub struct NotificationRegistry {
    inner: RwLock<HashMap<Uuid, HashMap<u8, MapiNotificationSink>>>,
}

impl std::fmt::Debug for NotificationRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = self.inner.read().values().map(|m| m.len()).sum::<usize>();
        f.debug_struct("NotificationRegistry")
            .field("sinks", &len)
            .finish()
    }
}

impl NotificationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install a sink for `(session_id, handle_index)`, replacing any prior
    /// sink at that index (the client re-registering the same handle index
    /// drops the stale receiver, releasing its broadcast slot).
    pub fn register(&self, session_id: Uuid, handle_index: u8, sink: MapiNotificationSink) {
        self.inner
            .write()
            .entry(session_id)
            .or_default()
            .insert(handle_index, sink);
    }

    /// Remove the sink at `(session_id, handle_index)` (called when the client
    /// `RopRelease`s the notification handle). Returns `true` iff a sink was
    /// removed. Dropping the sink also drops its [`MonitorLease`], releasing
    /// the mailbox push-monitor reference exactly once.
    pub fn unregister(&self, session_id: &Uuid, handle_index: u8) -> bool {
        let mut guard = self.inner.write();
        if let Some(per) = guard.get_mut(session_id)
            && per.remove(&handle_index).is_some()
        {
            if per.is_empty() {
                guard.remove(session_id);
            }
            return true;
        }
        false
    }

    /// Drop every sink for a session (called on `Disconnect` / idle expiry).
    /// Each dropped sink releases its push-monitor lease, so the mailbox's
    /// EventSource stream and credentials are torn down with the session.
    pub fn clear_session(&self, session_id: &Uuid) {
        self.inner.write().remove(session_id);
    }

    /// Run `f` against the sink at `(session_id, handle_index)` under a write
    /// lock (so the broadcast receiver can be drained in place). Returns
    /// `None` if no sink is registered at that index.
    pub fn with_sink_mut<R>(
        &self,
        session_id: &Uuid,
        handle_index: u8,
        f: impl FnOnce(&mut MapiNotificationSink) -> R,
    ) -> Option<R> {
        self.inner
            .write()
            .get_mut(session_id)
            .and_then(|per| per.get_mut(&handle_index).map(f))
    }

    /// Number of registered sinks across all sessions (observability/tests).
    pub fn len(&self) -> usize {
        self.inner.read().values().map(|m| m.len()).sum::<usize>()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().is_empty()
    }

    /// Whether `session_id` has at least one registered sink. Distinct from
    /// [`is_empty`](Self::is_empty), which spans EVERY session -- a chatty
    /// neighbour session's sinks must not push an idle session into a long-poll.
    pub fn session_has_sinks(&self, session_id: &Uuid) -> bool {
        self.inner
            .read()
            .get(session_id)
            .is_some_and(|per| !per.is_empty())
    }

    /// Pump every sink for `(session_id)` once and report whether any sink now
    /// has a pending event. Used by `NotificationWait` to decide
    /// `EventPending`. Non-consuming w.r.t. `Execute`'s `RopNotify` drain: the
    /// events stay in each sink's `pending` queue until the post-wait
    /// `Execute` pops them via [`drain_for_execute`](Self::drain_for_execute).
    pub fn pump_and_has_pending(&self, session_id: &Uuid) -> bool {
        let mut guard = self.inner.write();
        let Some(per) = guard.get_mut(session_id) else {
            return false;
        };
        let mut any = false;
        for sink in per.values_mut() {
            sink.pump();
            if sink.has_pending() {
                any = true;
                // Do NOT break: pump each sink so subsequent polls aren't
                // surprised by buffered-but-unpumped events (broadcast
                // receivers buffer per-receiver; leaving one unpumped keeps its
                // queue growing). The early-return once `any==true` is at the
                // call site, not here.
            }
        }
        any
    }

    /// Drain up to `max` pending events across the session's sinks for delivery
    /// as `RopNotify` responses on an `Execute`. Returns a triple per event:
    /// `(output_handle_index, logon_id, event)`. The `output_handle_index`
    /// identifies which `RopRegisterNotification` subscription the event
    /// pertains to (zero-extended to the 4-byte `NotificationHandle` by the
    /// caller); `logon_id` is echoed back in the `RopNotify`. Events remaining
    /// past `max` stay queued; the caller emits a `RopPending` so the client
    /// issues another `Execute` to drain them.
    ///
    /// Drains greedily round-robin across sinks (one event per sink per pass)
    /// so a single chatty folder's sink can't starve the others' notifications
    /// when many events queued on one and few on another.
    pub fn drain_for_execute(
        &self,
        session_id: &Uuid,
        max: usize,
    ) -> Vec<(u8, u8, NotificationEvent)> {
        let mut out = Vec::with_capacity(max.min(8));
        let mut guard = self.inner.write();
        let Some(per) = guard.get_mut(session_id) else {
            return out;
        };
        // Round-robin: pass over all sinks, taking one event each, repeat until
        // `max` or no sink has any. The sink set (the map's keys) cannot change
        // inside the loop — only `pump`/`drain_one` run here, and neither inserts
        // nor removes a map entry — so collect+sort the keys once before the
        // loop for a stable, deterministic iteration order (aids testing).
        let mut keys: Vec<u8> = per.keys().copied().collect();
        keys.sort_unstable();
        let mut made_progress = true;
        while out.len() < max && made_progress {
            made_progress = false;
            for &h in &keys {
                if out.len() >= max {
                    break;
                }
                if let Some(sink) = per.get_mut(&h) {
                    sink.pump();
                    if let Some(ev) = sink.drain_one() {
                        out.push((h, sink.logon_id, ev));
                        made_progress = true;
                    }
                }
            }
        }
        out
    }

    /// Whether any sink for `(session_id)` has events still queued (after a
    /// drain) — the caller emits a `RopPending` when `true`. Cheap: does not
    /// pump, just inspects `pending_len`.
    pub fn any_pending(&self, session_id: &Uuid) -> bool {
        let guard = self.inner.read();
        guard
            .get(session_id)
            .is_some_and(|per| per.values().any(|s| s.pending_len() > 0))
    }
}

impl NotificationEvent {
    /// Whether this event pertains to the folder whose MAPI row id is
    /// `want_row`. The broadcast feed publishes backend id STRINGS (JMAP mailbox
    /// ids / CalDAV / CardDAV hrefs), so the comparison maps the event's folder
    /// id back to its row id via `store::folder_id_from_backend` -- the inverse
    /// of the decoder that assigned the row id at `RopGetHierarchyTable` time.
    /// `ObjectMoved`/`ObjectCopied` match when EITHER the destination or the
    /// source folder equals the requested row, mirroring the EWS folder-filter
    /// semantics so a sink on Inbox still fires for an Inbox->Trash move.
    pub fn matches_mapi_folder_row(&self, want_row: u64) -> bool {
        use crate::mapi::store;
        match self {
            NotificationEvent::ItemCreated { folder_id, .. }
            | NotificationEvent::ItemModified { folder_id, .. }
            | NotificationEvent::ItemDeleted { folder_id, .. }
            | NotificationEvent::NewMail { folder_id, .. } => {
                store::folder_id_from_backend(folder_id) == want_row
            }
            NotificationEvent::ItemMoved {
                new_folder_id,
                old_folder_id,
                ..
            }
            | NotificationEvent::ItemCopied {
                new_folder_id,
                old_folder_id,
                ..
            } => {
                store::folder_id_from_backend(new_folder_id) == want_row
                    || store::folder_id_from_backend(old_folder_id) == want_row
            }
        }
    }
}

/// Canonicalise a mailbox owner identity for notification filtering:
/// case-folded + trimmed. Shared by the sink's `accepts` and the
/// `NotificationWait` probe so the two owner strings (session principal vs
/// `publish_event` caller) compare equal regardless of case/whitespace.
pub(crate) fn canonicalize_owner(owner: &str) -> String {
    owner.trim().to_ascii_lowercase()
}

#[cfg(test)]
mod tests;
