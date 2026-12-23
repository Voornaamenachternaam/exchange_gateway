// src/storage.rs
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use sqlx::{Executor, FromRow, Pool, Row, Sqlite};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::error::{GatewayError, Result};

pub type SqlPool = Pool<Sqlite>;

// Custom Debug trait for safe, production-safe debugging of row structs.
// This avoids accidentally logging sensitive data like content_base64, imei, phone_number.
// Uses fmt::Result pattern for zero-allocation formatting (like std::fmt::Debug).
pub trait SafeDebug {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
/// How long a pending calendar-create intent stays replayable. Each successful
/// replay refreshes it (`created_at`), so a client that keeps retrying a create
/// whose response was lost keeps reconciling instead of falling out of the
/// window into a permanent Status 2 name collision.
pub const PENDING_CALENDAR_CREATE_TTL_SECS: i64 = 7 * 24 * 3600;

/// Ceiling on one mailbox's persisted receive-folder table
/// ([MS-OXCSTOR] §2.2.1.4). A client can register an arbitrary message class,
/// so without a cap one session could grow the table without bound; 1,024 is
/// far above the handful of classes Outlook registers.
pub const MAX_RECEIVE_FOLDER_ROWS: usize = 1024;

/// Ids per `IN (...)` batch in [`Storage::get_email_keywords`]. SQLite's
/// default bound-variable limit is 999 on old builds and 32766 on current
/// ones; 500 keeps the statement comfortably under both and bounds the
/// statement cache's key length.
const KEYWORD_BASELINE_QUERY_CHUNK: usize = 500;

/// Result of [`Storage::claim_email_submission`]: whether THIS request owns the
/// submission of a ClientId, or a previous attempt already decided it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailSubmissionClaim {
    /// This request owns the send (a first attempt, or a retry after a
    /// definitive failure / an expired unknown outcome).
    Claimed,
    /// A previous attempt confirmed the submission: answer 118, do not resend.
    AlreadySubmitted,
    /// A previous attempt's outcome is still unknown and inside its cool-down:
    /// answer retryably, do not resend yet.
    InFlight,
}

#[derive(Clone)]
pub struct Storage {
    pool: Arc<SqlPool>,
    /// Per-`(owner, backend folder)` mutation locks. A folder mutation is two
    /// steps — a backend `Mailbox/set` (or CalDAV `PROPPATCH`) and a
    /// `folder_map` mirror — and the mirror must reflect the LAST backend write.
    /// Without a shared lock, two concurrent mutations of the SAME folder (a
    /// rename over EWS, a move over MAPI, a rename over EAS) can commit their
    /// backend writes A-then-B but run their mirrors B-then-A, leaving the
    /// stored name/parent disagreeing with the backend while both requests
    /// report success. The lock is held across BOTH steps so each mutation is
    /// one ordered operation.
    ///
    /// Keyed on `(owner, backend_id)`; an entry is removed once no holder and
    /// no waiter still references its mutex (see [`Storage::lock_folder_mutation`]),
    /// so the map is bounded by the number of folders with a mutation in flight
    /// — folder churn cannot grow it without bound.
    folder_locks: Arc<dashmap::DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// The starting `GlobalCounter` for a mailbox's first GID reservation: a
/// random value in the CLIENT-GID half of the 48-bit space (bit 47 set).
/// Every store-derived ObjectId keeps that bit clear
/// ([`crate::mapi::store::HASH_GID_MASK`]), so a first reservation can never
/// name an existing folder or message, and the range always fits the space so
/// the random seed can never be mistaken for exhaustion. A later reservation
/// continues from the stored counter instead of re-seeding.
fn gid_seed(bytes: &[u8; 16], batch: u64) -> u64 {
    let mut raw = [0u8; 8];
    raw[..6].copy_from_slice(&bytes[..6]);
    let half = 1u64 << 47;
    let span = half.saturating_sub(batch.max(1)).max(1);
    half + (u64::from_le_bytes(raw) % span)
}

/// Normalize a mailbox owner key exactly as the replica-GUID derivation does
/// (`logon::mailbox_identity` lowercases and trims), so every owner-scoped
/// table addresses one mailbox regardless of the local-part case a client
/// authenticated with. The receive-folder and replica-GID tables must agree,
/// or a registration made under `Alice` is invisible to a later `alice`.
fn normalize_owner(owner: &str) -> String {
    owner.trim().to_ascii_lowercase()
}

impl Storage {
    pub fn pool(&self) -> &SqlPool {
        &self.pool
    }

    /// Acquire the per-`(owner, backend folder)` folder-mutation lock. The
    /// returned guard MUST be held across BOTH the backend mutation and the
    /// `folder_map` mirror so the two steps form one ordered operation and a
    /// concurrent rename/move of the same folder (over ANY front door: EAS,
    /// EWS, or MAPI) cannot interleave a mirror derived from a stale snapshot.
    ///
    /// `backend_id` is the folder's id IN ITS OWN BACKEND, which is why the key
    /// is backend-scoped by construction rather than by a prefix: a JMAP mail
    /// folder is keyed by its mailbox id, a CalDAV collection by its collection
    /// href. The two id spaces are disjoint (an href is never a bare mailbox
    /// id), so a mailbox and a collection can never collide on one lock, while
    /// EVERY front door of the same folder resolves the same id and therefore
    /// the same lock.
    ///
    /// The returned guard prunes the map entry when it is released and no
    /// other holder or waiter references the mutex, so the map stays bounded
    /// while two concurrent callers on the SAME live folder still share one
    /// mutex. A cancelled waiter drops its clone, so cancellation cannot pin an
    /// entry either.
    pub async fn lock_folder_mutation(&self, owner: &str, backend_id: &str) -> FolderMutationGuard {
        let key = format!("{owner}:{backend_id}");
        let mutex = match self.folder_locks.entry(key.clone()) {
            dashmap::mapref::entry::Entry::Occupied(entry) => entry.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let mutex = Arc::new(tokio::sync::Mutex::new(()));
                entry.insert(mutex.clone());
                mutex
            }
        };
        // The cleanup guard is built BEFORE awaiting the lock: a waiter that is
        // CANCELLED then still drops its reference and prunes the entry when
        // nothing else uses the mutex, instead of leaving it in the map forever.
        let mut guard = FolderMutationGuard {
            key,
            locks: self.folder_locks.clone(),
            mutex: Some(mutex.clone()),
            guard: None,
        };
        guard.guard = Some(mutex.lock_owned().await);
        guard
    }

    /// Take the per-OWNER folder-TREE lock.
    ///
    /// A subtree delete validates each node's ancestor chain and then destroys
    /// it; a concurrent REPARENT (EWS/MAPI `MoveFolder`) changes an ancestor's
    /// `parent_id` without touching the node being destroyed, so the per-folder
    /// [`Storage::lock_folder_mutation`] guard does NOT order the two. This lock
    /// is the ordering point for hierarchy-SHAPE changes: the recursive-delete
    /// walk holds it from the snapshot through the last destroy, and every
    /// reparent holds it too, so the walk can never destroy a folder a
    /// concurrent move reparented out of the subtree.
    ///
    /// Lock ORDER is always tree → per-folder. Callers must take this guard
    /// BEFORE [`Storage::lock_folder_mutation`]: the delete holds the tree lock
    /// while taking a per-folder lock per node, so the reverse order in a move
    /// would deadlock.
    pub async fn lock_folder_tree(&self, owner: &str) -> FolderMutationGuard {
        // NUL can never appear in a JMAP mailbox id or a CalDAV href, so the
        // sentinel key cannot collide with a real per-folder lock.
        self.lock_folder_mutation(owner, "\u{0}folder-tree").await
    }
}

/// Guard returned by [`Storage::lock_folder_mutation`].
///
/// It owns the per-`(owner, backend folder)` mutex for as long as it lives, so
/// two operations on the same folder serialize, and it prunes the map entry on
/// release once NO other holder or waiter references the mutex — bounding the
/// map without ever handing a second, independent mutex to a concurrent caller
/// (removing the entry while a guard was still held would break exactly that
/// mutual exclusion).
pub struct FolderMutationGuard {
    key: String,
    locks: Arc<dashmap::DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// This guard's own reference to the mutex, held for its whole lifetime
    /// (including while still WAITING) so the prune below can never remove an
    /// entry another waiter still needs.
    mutex: Option<Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for FolderMutationGuard {
    fn drop(&mut self) {
        // Release the mutex and this guard's reference FIRST: the count checked
        // below must reflect only OTHER holders and waiters.
        self.guard.take();
        self.mutex.take();
        if let dashmap::mapref::entry::Entry::Occupied(entry) = self.locks.entry(self.key.clone())
            && Arc::strong_count(entry.get()) == 1
        {
            entry.remove();
        }
    }
}

// Row struct for change journal queries - safe for logging (no sensitive data)
#[derive(FromRow)]
pub struct JournalRow {
    pub id: i64,
    pub server_id: String,
    pub op: String,
    pub resource_href: Option<String>,
    /// The EAS folder Type of a `folder` journal row ([MS-ASCMD] §2.2.3.186.3),
    /// recorded when the row is written so a consumer can tell an EWS-advertised
    /// mail folder (Type 12) from a CalDAV collection (Type 13) AFTER the
    /// `folder_map` row is gone. Stored in the otherwise-unused `instance_id`
    /// column; `None` for non-folder rows.
    pub folder_type: Option<i64>,
}

impl SafeDebug for JournalRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalRow")
            .field("id", &self.id)
            .field("server_id", &self.server_id)
            .field("op", &self.op)
            .field("resource_href", &self.resource_href)
            .finish()
    }
}

/// A pending calendar-create intent recorded before MKCALENDAR, returned to
/// callers so a retry can reconcile a lost-response 405 by verifying the
/// collection exists and upserting its mapping.
#[derive(Debug, Clone)]
pub struct PendingCalendarCreate {
    pub owner: String,
    pub href: String,
    pub display_name: String,
}

/// Private FromRow helper for reading `pending_calendar_create` rows.
#[derive(sqlx::FromRow)]
struct PendingCalendarCreateRow {
    owner: String,
    href: String,
    display_name: String,
}

// Input row for a calendar Sync's atomic commit: one delivered event. Borrowed
// so a Sync response can build the list without cloning its pending items.
pub struct CalendarDeliveryWrite<'a> {
    pub server_id: &'a str,
    pub resource_href: &'a str,
    pub uid: &'a str,
    pub etag: &'a str,
}

// Row struct for item_map queries - safe for logging (no sensitive data)
#[derive(FromRow)]
pub struct EwsItemRow {
    pub server_id: String,
    pub caldav_href: Option<String>,
    pub resource_href: String,
    pub uid: Option<String>,
    pub etag: Option<String>,
    pub updated_at: Option<String>,
}

impl SafeDebug for EwsItemRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EwsItemRow")
            .field("server_id", &self.server_id)
            .field("resource_href", &self.resource_href)
            .field("caldav_href", &self.caldav_href)
            .field("uid", &self.uid)
            .field("etag", &self.etag)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

// Row struct for contact_map queries
#[derive(FromRow)]
pub struct ContactRow {
    pub id: i64,
    pub owner: String,
    pub carddav_href: String,
    pub server_id: String,
    pub etag: Option<String>,
    pub vcard: Option<String>,
    pub updated_at: Option<String>,
}

impl SafeDebug for ContactRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContactRow")
            .field("id", &self.id)
            .field("owner", &self.owner)
            .field("carddav_href", &self.carddav_href)
            .field("server_id", &self.server_id)
            .field("etag", &self.etag)
            .field("vcard", &self.vcard.as_ref().map(|_| "<redacted>"))
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

// Row struct for task_map queries - safe for logging (body may contain note text)
#[derive(FromRow, Clone)]
pub struct TaskRow {
    pub id: i64,
    pub owner: String,
    pub server_id: String,
    pub subject: Option<String>,
    pub importance: Option<i64>,
    pub sensitivity: Option<i64>,
    pub start_date: Option<String>,
    pub due_date: Option<String>,
    pub utc_start_date: Option<String>,
    pub utc_due_date: Option<String>,
    pub complete: i64,
    pub date_completed: Option<String>,
    pub reminder_set: i64,
    pub reminder_time: Option<String>,
    pub categories: Option<String>,
    pub body: Option<String>,
    pub caldav_href: Option<String>,
    pub etag: Option<String>,
    pub uid: Option<String>,
    pub updated_at: Option<String>,
}

impl SafeDebug for TaskRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskRow")
            .field("id", &self.id)
            .field("owner", &self.owner)
            .field("server_id", &self.server_id)
            .field("subject", &self.subject.as_ref().map(|_| "<redacted>"))
            .field("complete", &self.complete)
            .field("reminder_set", &self.reminder_set)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

// Row struct for note_map queries - safe for logging (body may contain note text)
#[derive(FromRow, Clone)]
pub struct NoteRow {
    pub id: i64,
    pub owner: String,
    pub server_id: String,
    pub subject: Option<String>,
    pub message_class: Option<String>,
    pub body: Option<String>,
    pub categories: Option<String>,
    pub last_modified_date: Option<String>,
    pub caldav_href: Option<String>,
    pub etag: Option<String>,
    pub uid: Option<String>,
    pub updated_at: Option<String>,
}

impl SafeDebug for NoteRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoteRow")
            .field("id", &self.id)
            .field("owner", &self.owner)
            .field("server_id", &self.server_id)
            .field("subject", &self.subject.as_ref().map(|_| "<redacted>"))
            .field("message_class", &self.message_class)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}
/// A gateway-local user photo (MS-OXWSPHOTO). The binary blob is logged only as
/// its length (via `SafeDebug`), never as its contents.
#[derive(FromRow)]
pub struct UserPhotoRow {
    pub owner: String,
    pub data: Vec<u8>,
    pub content_type: String,
    pub updated_at: Option<String>,
}

impl SafeDebug for UserPhotoRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserPhotoRow")
            .field("owner", &self.owner)
            .field("data_len", &self.data.len())
            .field("content_type", &self.content_type)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

pub struct DeviceInfoParams<'a> {
    pub owner: &'a str,
    pub device_id: &'a str,
    pub friendly_name: &'a str,
    pub model: &'a str,
    pub os: &'a str,
    pub phone_number: &'a str,
    pub imei: &'a str,
    pub user_agent: &'a str,
}

pub struct MeetingStateParams<'a> {
    pub owner: &'a str,
    pub uid: &'a str,
    pub sequence: u32,
    pub state: &'a str,
    pub state_flags: u8,
    pub is_organizer: bool,
    pub organizer_email: Option<&'a str>,
    pub organizer_name: Option<&'a str>,
    pub subject: Option<&'a str>,
    pub location: Option<&'a str>,
    pub start_time: &'a str,
    pub end_time: &'a str,
    pub timezone: Option<&'a str>,
}

pub struct MeetingAttendeeParams<'a> {
    pub owner: &'a str,
    pub meeting_uid: &'a str,
    pub email: &'a str,
    pub name: Option<&'a str>,
    pub status: u8,
    pub role: u8,
    pub response_time: Option<&'a str>,
    pub proposed_start: Option<&'a str>,
    pub proposed_end: Option<&'a str>,
    pub sequence: u32,
}

// Row struct for calendar_exceptions queries - safe for logging (no sensitive data)
#[derive(FromRow)]
pub struct CalendarExceptionRow {
    pub parent_server_id: String,
    pub exception_start: String,
    pub server_id: Option<String>,
    pub is_deleted: i32,
    pub created_at: String,
}

impl SafeDebug for CalendarExceptionRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CalendarExceptionRow")
            .field("parent_server_id", &self.parent_server_id)
            .field("exception_start", &self.exception_start)
            .field("server_id", &self.server_id)
            .field("is_deleted", &self.is_deleted)
            .field("created_at", &self.created_at)
            .finish()
    }
}

// Row struct for meeting_response queries - safe for logging (no sensitive data)
#[derive(FromRow)]
pub struct MeetingResponseRow {
    pub request_id: String,
    pub calendar_id: String,
    pub user_response: i32,
    pub created_at: String,
}

impl SafeDebug for MeetingResponseRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeetingResponseRow")
            .field("request_id", &self.request_id)
            .field("calendar_id", &self.calendar_id)
            .field("user_response", &self.user_response)
            .field("created_at", &self.created_at)
            .finish()
    }
}

// Row struct for meeting_rsvp queries - safe for logging (no sensitive data)
#[derive(FromRow)]
pub struct MeetingRsvpRow {
    pub uid: String,
    pub instance_key: String,
    pub decision: i32,
    pub sequence: i64,
    pub message_id: Option<String>,
    pub calendar_server_id: Option<String>,
    pub responded_at: String,
}

/// Percent-encode a CalDAV href path for comparison with the live-set entries
/// returned by `find_user_calendars`. Those entries come through `Url::path()`,
/// which preserves percent-encoding (e.g. `My Calendar` → `My%20Calendar`).
/// The stored `folder_map.backend_id` may hold the raw path (e.g. `My Calendar`),
/// so we encode it to the same escaped form before comparing. This prevents a
/// still-live collection whose href contains spaces or non-ASCII from being
/// mistaken for deleted and having its EAS mapping pruned. `/` and other
/// path-safe characters are preserved.
///
/// Existing `%XX` escapes are copied verbatim, making normalisation
/// IDEMPOTENT: a stored href that is already escaped (or a live path carrying
/// an encoded delimiter such as `%2F`) must not be escaped a second time
/// (`%` → `%25`), which would make a live collection look deleted.
///
/// The set is the WHATWG path percent-encode set (C0 controls, space, `"`, `#`,
/// `<`, `>`, `?`, backtick, `{`, `}`): those are exactly the characters a URL
/// parser escapes in a path, so a RAW stored href (`Plan{A}`) normalizes to the
/// same escaped form discovery reports (`Plan%7BA%7D`). Braces and backticks
/// were missing before, so a collection whose name contained one looked deleted
/// and had its live mapping pruned.
const PATH_ENCODE_SET: AsciiSet = CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

pub(crate) fn normalize_caldav_path(path: &str) -> String {
    // Trim trailing slashes to match the live-set normalization
    // performed by `find_user_calendars` callers (see eas_folders.rs),
    // then percent-encode to the same escaped form so candidates whose
    // href contains spaces or non-ASCII are not mistaken for deleted.
    let trimmed = path.trim_end_matches('/');
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len());
    let mut raw_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        // Canonicalize an existing `%XX` escape and encode only the raw run
        // before it. `%` and the two hex digits are ASCII, so these byte offsets
        // are always char boundaries.
        //
        // An escape for an UNRESERVED character (RFC 3986 §2.3) is decoded, so
        // the same collection seen from two clients normalizes identically.
        // `@` is decoded too: the gateway's own hrefs carry the raw user
        // principal (`/cal/u@example.com/…`) while a server may escape it, and
        // `@` can never act as a path delimiter. Every other escape is KEPT
        // (decoding `%2F` would turn a path separator into a real separator) and
        // its hex digits are upper-cased so a lower-case escape still matches.
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push_str(
                &utf8_percent_encode(&trimmed[raw_start..i], &PATH_ENCODE_SET).to_string(),
            );
            let byte = u8::from_str_radix(&trimmed[i + 1..i + 3], 16).unwrap_or(b'%');
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'@') {
                out.push(byte as char);
            } else {
                let _ = write!(out, "%{byte:02X}");
            }
            i += 3;
            raw_start = i;
        } else {
            i += 1;
        }
    }
    let _ = write!(
        out,
        "{}",
        utf8_percent_encode(&trimmed[raw_start..], &PATH_ENCODE_SET)
    );
    out
}

/// Parameters for recording one delivered iTIP REPLY in the duplicate-RSVP
/// idempotence store ([MS-ASCMD] §2.2.1.11) — the `MeetingStateParams`
/// borrow convention applied to the meeting_rsvp upsert.
#[derive(Debug)]
pub struct MeetingRsvpRecord<'a> {
    pub owner: &'a str,
    pub uid: &'a str,
    /// "" for a whole-series response, the UTC RECURRENCE-ID otherwise.
    pub instance_key: &'a str,
    pub decision: i32,
    /// The REQUEST SEQUENCE the delivered REPLY answered (RFC 5546 §3.2.1.4).
    pub sequence: i64,
    pub message_id: Option<&'a str>,
    pub calendar_server_id: Option<&'a str>,
}

impl SafeDebug for MeetingRsvpRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeetingRsvpRow")
            .field("uid", &self.uid)
            .field("instance_key", &self.instance_key)
            .field("decision", &self.decision)
            .field("sequence", &self.sequence)
            .field("message_id", &self.message_id)
            .field("calendar_server_id", &self.calendar_server_id)
            .field("responded_at", &self.responded_at)
            .finish()
    }
}

// Row struct for meeting_state queries - subject/location/organizer_email redacted as PII
#[derive(FromRow)]
pub struct MeetingStateRow {
    pub uid: String,
    pub owner: String,
    pub sequence: i32,
    pub state: String,
    pub state_flags: i32,
    pub is_organizer: i32,
    pub organizer_email: Option<String>,
    pub organizer_name: Option<String>,
    pub subject: Option<String>,
    pub location: Option<String>,
    pub start_time: String,
    pub end_time: String,
    pub timezone: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_sequence_time: Option<String>,
}

// Helper to safely display a PII field.
// - None -> "None"
// - Some("") (empty) -> "None" (semantically equivalent to no data)
// - Some("...") (non-empty) -> "[redacted]" (sensitive PII)
fn safe_display(val: &Option<String>) -> &str {
    match val {
        Some(v) if v.is_empty() => "None",
        Some(_) => "[redacted]",
        None => "None",
    }
}

// Helper to redact a plain String field (always redacted if non-empty)
fn redact_if_present(val: &str) -> &str {
    if val.is_empty() { "None" } else { "[redacted]" }
}

impl SafeDebug for MeetingStateRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeetingStateRow")
            .field("uid", &self.uid)
            .field("owner", &self.owner)
            .field("sequence", &self.sequence)
            .field("state", &self.state)
            .field("state_flags", &self.state_flags)
            .field("is_organizer", &self.is_organizer)
            .field("organizer_email", &safe_display(&self.organizer_email)) // Redacted - PII
            .field("organizer_name", &safe_display(&self.organizer_name)) // Redacted - PII
            .field("subject", &safe_display(&self.subject)) // Redacted - may contain PII/confidential
            .field("location", &safe_display(&self.location)) // Redacted - may contain PII/confidential
            .field("start_time", &self.start_time)
            .field("end_time", &self.end_time)
            .field("timezone", &self.timezone)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("last_sequence_time", &self.last_sequence_time)
            .finish()
    }
}

// Row struct for meeting_attendee queries - email/name redacted as PII
#[derive(FromRow)]
pub struct MeetingAttendeeRow {
    pub meeting_uid: String,
    pub owner: String,
    pub email: String,
    pub name: Option<String>,
    pub status: i32,
    pub role: i32,
    pub response_time: Option<String>,
    pub proposed_start: Option<String>,
    pub proposed_end: Option<String>,
    pub sequence: i32,
    pub created_at: String,
    pub updated_at: String,
}

impl SafeDebug for MeetingAttendeeRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeetingAttendeeRow")
            .field("meeting_uid", &self.meeting_uid)
            .field("owner", &self.owner)
            .field("email", &redact_if_present(&self.email)) // Redacted - PII
            .field("name", &safe_display(&self.name)) // Redacted - PII
            .field("status", &self.status)
            .field("role", &self.role)
            .field("response_time", &self.response_time)
            .field("proposed_start", &self.proposed_start)
            .field("proposed_end", &self.proposed_end)
            .field("sequence", &self.sequence)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

// Row struct for meeting_scheduling_queue queries - ical_data redacted
#[derive(FromRow)]
pub struct SchedulingQueueRow {
    pub id: i64,
    pub meeting_uid: String,
    pub owner: String,
    pub operation: String,
    pub sequence: i32,
    pub ical_data: Option<String>,
    pub status: String,
    pub attempts: i32,
    pub last_attempt: Option<String>,
    pub error_message: Option<String>,
    pub created_at: String,
    pub processed_at: Option<String>,
}

impl SafeDebug for SchedulingQueueRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedulingQueueRow")
            .field("id", &self.id)
            .field("meeting_uid", &self.meeting_uid)
            .field("owner", &self.owner)
            .field("operation", &self.operation)
            .field("sequence", &self.sequence)
            .field("ical_data", &self.ical_data.as_ref().map(|_| "[redacted]")) // Always redacted
            .field("status", &self.status)
            .field("attempts", &self.attempts)
            .field("last_attempt", &self.last_attempt)
            .field("error_message", &self.error_message)
            .field("created_at", &self.created_at)
            .field("processed_at", &self.processed_at)
            .finish()
    }
}

/// What an EWS calendar prime must do to its keyset continuation cursor.
///
/// Applied INSIDE the [`Storage::commit_ews_calendar_sync`] transaction so the
/// cursor can never advance ahead of the `SyncState` the client is told: a
/// cursor committed before a failed state write would make the client's retry
/// (same SyncState, response lost) resume AFTER the page it never received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EwsPrimeCursor<'a> {
    /// Not a prime, or nothing to change.
    Keep,
    /// A clipped prime: persist the last delivered key with the frozen baseline.
    Set { last_key: &'a str, base_seq: i64 },
    /// A fully drained prime: drop the continuation.
    Clear,
}

impl Storage {
    /// Busy timeout for writer contention. WAL mode gives readers a snapshot
    /// that never blocks on the single writer, but concurrent writes still
    /// serialize on the writer lock; without a busy timeout the loser of the
    /// race fails immediately with SQLITE_BUSY instead of waiting, which is
    /// what turns concurrent EAS long-poll sync-state writes into ping
    /// latency spikes. 5s is far above the sub-millisecond duration of the
    /// journal/mirror writes this gateway performs.
    const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    /// One writer at a time is all SQLite grants regardless of pool size;
    /// extra connections only buy parallelism for WAL readers. The tests
    /// acquire exactly this many connections, so the value is explicit
    /// rather than inherited from the sqlx default.
    const POOL_SIZE: u32 = 10;

    /// Open the SQLite pool with the gateway's concurrency contract applied
    /// to EVERY pooled connection: WAL journaling (readers never block on
    /// the single writer), a 5s busy timeout (writer races wait instead of
    /// failing SQLITE_BUSY), FULL synchronous (every commit is fsynced
    /// before it is acknowledged, so a power loss or OS crash cannot roll
    /// back an acknowledged write), and foreign-key enforcement.
    pub async fn new(database_url: &str) -> Result<Self> {
        Self::connect(database_url, Self::BUSY_TIMEOUT).await
    }

    /// Open with an explicit writer busy timeout.
    ///
    /// Only the concurrency load test uses this: it runs two dozen tasks
    /// against one database, and a CI runner executing every other test binary
    /// at the same time can starve a writer past the production 5s budget
    /// without any lock-ordering defect. The assertions (no failed write, no
    /// failed read, monotonic journal reads, exact row counts) are unchanged,
    /// so a genuine starvation still fails the test — just later.
    #[cfg(test)]
    pub(crate) async fn with_busy_timeout(
        database_url: &str,
        busy_timeout: std::time::Duration,
    ) -> Result<Self> {
        Self::connect(database_url, busy_timeout).await
    }

    async fn connect(database_url: &str, busy_timeout: std::time::Duration) -> Result<Self> {
        use sqlx::sqlite::{
            SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
        };
        use std::str::FromStr;
        let options = SqliteConnectOptions::from_str(database_url)
            .map_err(|e| {
                tracing::error!("Invalid SQLite URL: {}", e);
                GatewayError::Storage(format!("Invalid SQLite URL: {}", e))
            })?
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(busy_timeout)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true);
        // An in-memory SQLite database is per-connection: every pooled
        // connection would get its OWN empty database, so a query on a
        // different connection than the one that ran the schema fails with
        // "no such table". One connection is the only correct pool size there.
        let max_connections = if database_url.contains(":memory:") {
            1
        } else {
            Self::POOL_SIZE
        };
        let pool = SqlitePoolOptions::new()
            .max_connections(max_connections)
            .connect_with(options)
            .await
            .map_err(|e| {
                tracing::error!("Failed to create SQLite pool: {}", e);
                GatewayError::Storage(e.to_string())
            })?;
        Ok(Self {
            pool: Arc::new(pool),
            folder_locks: Arc::new(dashmap::DashMap::new()),
        })
    }

    pub async fn init_schema(&self) -> Result<()> {
        let schema = include_str!("../sqlite_schema.sql");
        self.pool.execute(schema).await.map_err(|e| {
            tracing::error!("Schema init error: {}", e);
            GatewayError::Storage(format!("Schema init error: {}", e))
        })?;
        // Idempotent column migration: sqlite_schema.sql only creates tables
        // when absent, so databases created before `journal_seq` existed need
        // an explicit ALTER. Probe the column list rather than suppressing the
        // "duplicate column" error.
        let columns = sqlx::query("PRAGMA table_info(sync_state)")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let has_journal_seq = columns
            .iter()
            .any(|c| c.get::<String, _>("name") == "journal_seq");
        if !has_journal_seq {
            sqlx::query("ALTER TABLE sync_state ADD COLUMN journal_seq INTEGER")
                .execute(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        // Track whether a calendar sync stream has been initialized (had at
        // least one successful prime/delta), separately from whether its
        // delivery ledger currently holds rows. An empty calendar's successful
        // prime sets this marker; a subsequent delta with an empty ledger is
        // then accepted instead of forcing an endless re-prime loop.
        let has_calendar_stream_init = columns
            .iter()
            .any(|c| c.get::<String, _>("name") == "calendar_stream_init");
        if !has_calendar_stream_init {
            sqlx::query(
                "ALTER TABLE sync_state ADD COLUMN calendar_stream_init INTEGER NOT NULL DEFAULT 0",
            )
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        // Same probe for the `fingerprint` column of `contact_cleanup`: the
        // sweep destroys a queued card only while its backend ETag/content
        // hash still matches, so a database created before the column existed
        // must gain it (NULL = no fingerprint recorded, unconditional sweep).
        let cleanup_columns = sqlx::query("PRAGMA table_info(contact_cleanup)")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let has_cleanup_fingerprint = cleanup_columns
            .iter()
            .any(|c| c.get::<String, _>("name") == "fingerprint");
        if !has_cleanup_fingerprint {
            sqlx::query("ALTER TABLE contact_cleanup ADD COLUMN fingerprint TEXT")
                .execute(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        // Same probe for the `base_seq` column of `local_sync_cursor`: it
        // anchors continuation windows to the journal head captured when
        // the initial sync started (see sqlite_schema.sql).
        let cursor_columns = sqlx::query("PRAGMA table_info(local_sync_cursor)")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let has_base_seq = cursor_columns
            .iter()
            .any(|c| c.get::<String, _>("name") == "base_seq");
        if !has_base_seq {
            sqlx::query(
                "ALTER TABLE local_sync_cursor ADD COLUMN base_seq INTEGER NOT NULL DEFAULT 0",
            )
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        // Same probe for the `anchor_id` column of `email_sync_cursor`:
        // databases created before anchor-based initial-sync paging resume the
        // continuation by numeric `position` only (the fallback path); the
        // column lets the next initial sync pin its page with an RFC 8620 §5.5
        // query anchor.
        let email_cursor_columns = sqlx::query("PRAGMA table_info(email_sync_cursor)")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let has_anchor_id = email_cursor_columns
            .iter()
            .any(|c| c.get::<String, _>("name") == "anchor_id");
        if !has_anchor_id {
            sqlx::query("ALTER TABLE email_sync_cursor ADD COLUMN anchor_id TEXT")
                .execute(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        // Same probe for the `sequence` column of `meeting_rsvp`: databases
        // created between the v9 table's introduction and the SEQUENCE-aware
        // idempotence key need the column added — the recorded REPLY answers a
        // specific REQUEST revision (RFC 5546 §3.2.1.4).
        let rsvp_columns = sqlx::query("PRAGMA table_info(meeting_rsvp)")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let has_sequence = rsvp_columns
            .iter()
            .any(|c| c.get::<String, _>("name") == "sequence");
        if !has_sequence {
            sqlx::query("ALTER TABLE meeting_rsvp ADD COLUMN sequence INTEGER NOT NULL DEFAULT 0")
                .execute(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        // Same probe for the backend-sync columns of `task_map` and `note_map`:
        // databases created before Tasks/Notes were synced to Stalwart CalDAV
        // (VTODO/VJOURNAL) carry rows without a backend identity; the columns
        // let the first reconcile push them into the backend and afterwards
        // track the authoritative resource (href + ETag + UID).
        for table in ["task_map", "note_map"] {
            let columns = sqlx::query(&format!("PRAGMA table_info({table})"))
                .fetch_all(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
            let names: Vec<String> = columns.iter().map(|c| c.get::<String, _>("name")).collect();
            for (column, ddl) in [
                (
                    "caldav_href",
                    format!("ALTER TABLE {table} ADD COLUMN caldav_href TEXT"),
                ),
                ("etag", format!("ALTER TABLE {table} ADD COLUMN etag TEXT")),
                ("uid", format!("ALTER TABLE {table} ADD COLUMN uid TEXT")),
            ] {
                if !names.iter().any(|n| n == column) {
                    sqlx::query(&ddl)
                        .execute(self.pool.as_ref())
                        .await
                        .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
                }
            }
        }
        // The href/uid indexes are created HERE, not in sqlite_schema.sql:
        // `CREATE INDEX` resolves its columns at execution, so on a pre-§15
        // database (whose task_map/note_map lacked caldav_href/uid) the schema
        // script would abort with "no such column" before the ALTERs above
        // could add them. After the migration the columns always exist, so
        // IF NOT EXISTS keeps this idempotent for fresh and migrated databases.
        for (index, table) in [
            ("idx_task_map_href", "task_map"),
            ("idx_task_map_uid", "task_map"),
            ("idx_note_map_href", "note_map"),
            ("idx_note_map_uid", "note_map"),
        ] {
            let column = if index.ends_with("_href") {
                "caldav_href"
            } else {
                "uid"
            };
            sqlx::query(&format!(
                "CREATE INDEX IF NOT EXISTS {index} ON {table}(owner, {column})"
            ))
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        // `email_keyword_baseline` was introduced with a one-row-per-collection
        // shape (`baseline_json`), but the bounded flag scan needs one row per
        // message (`email_id`, `keywords_json`). `CREATE TABLE IF NOT EXISTS`
        // cannot reshape an existing table, so a database created before this
        // change still carries the old columns and every baseline query would
        // fail. Detect the old shape and rebuild it, expanding each stored JSON
        // map into per-message rows.
        let kw_columns = sqlx::query("PRAGMA table_info(email_keyword_baseline)")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let kw_names: Vec<String> = kw_columns
            .iter()
            .map(|c| c.get::<String, _>("name"))
            .collect();
        let old_shape = !kw_names.is_empty()
            && kw_names.iter().any(|n| n == "baseline_json")
            && !kw_names.iter().any(|n| n == "email_id");
        if old_shape {
            let legacy = sqlx::query(
                "SELECT owner, collection_id, baseline_json FROM email_keyword_baseline",
            )
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
            sqlx::query(
                "CREATE TABLE email_keyword_baseline_new (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    email_id TEXT NOT NULL,
                    keywords_json TEXT NOT NULL,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, collection_id, email_id)
                )",
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
            for row in legacy {
                let owner: String = row.get(0);
                let collection_id: String = row.get(1);
                let baseline_json: String = row.get(2);
                let map: std::collections::BTreeMap<String, Vec<String>> =
                    serde_json::from_str(&baseline_json).unwrap_or_default();
                for (email_id, keywords) in map {
                    let json =
                        serde_json::to_string(&keywords).unwrap_or_else(|_| "[]".to_string());
                    sqlx::query(
                        "INSERT INTO email_keyword_baseline_new
                            (owner, collection_id, email_id, keywords_json)
                         VALUES (?1, ?2, ?3, ?4)",
                    )
                    .bind(&owner)
                    .bind(&collection_id)
                    .bind(&email_id)
                    .bind(json)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
                }
            }
            sqlx::query("DROP TABLE email_keyword_baseline")
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
            sqlx::query("ALTER TABLE email_keyword_baseline_new RENAME TO email_keyword_baseline")
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
            tx.commit()
                .await
                .map_err(|e| GatewayError::Storage(format!("Migration error: {}", e)))?;
        }
        Ok(())
    }

    pub async fn set_sync_key(
        &self,
        owner: &str,
        collection_id: &str,
        sync_key: &str,
        token: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(owner)
        .bind(collection_id)
        .bind(sync_key)
        .bind(token)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Persist a collection's (SyncKey, token) AND the rendered `<Add>`/`<Change>`
    /// keyword seeds of the window that SyncKey acknowledges, in ONE
    /// transaction. The "everything fits" delta acknowledges its window here, so
    /// the seeds MUST be durable with it: a seed written without the token would
    /// advance the baseline past a window the client was never told about (a
    /// later `Email/queryChanges` cannot re-report a flag-only `<Change>`), and a
    /// token without its seeds would suppress the flag `<Change>` the retry must
    /// re-derive. A failure rolls both back, so the caller answers a retryable
    /// error and re-delivers the same window.
    pub async fn set_sync_key_with_seeds(
        &self,
        owner: &str,
        collection_id: &str,
        sync_key: &str,
        token: Option<&str>,
        seeds: &[(String, Vec<String>)],
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(sync_key)
        .bind(token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Self::write_keyword_seeds_tx(&mut tx, owner, collection_id, seeds).await?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    pub async fn get_sync_key(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        let row = sqlx::query(
            "SELECT sync_key, token FROM sync_state WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(row.map(|r| (r.get(0), r.get(1))))
    }

    /// Persist the sticky Sync `<Options>` block for one device-scoped
    /// collection ([MS-ASCMD] §2.2.3.125.6). The stored form is the resolved
    /// negotiation state as JSON; it is replaced wholesale whenever a
    /// request carries a new `<Options>` block and reused verbatim when a
    /// request carries none.
    pub async fn set_sync_collection_options(
        &self,
        owner: &str,
        collection_id: &str,
        options: &crate::eas_sync_options::EasSyncCollectionOptions,
    ) -> Result<()> {
        let json = serde_json::to_string(options)
            .map_err(|e| GatewayError::Storage(format!("Options serialize error: {}", e)))?;
        sqlx::query(
            "INSERT INTO sync_collection_options (owner, collection_id, options_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET options_json = ?3, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(&json)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the sticky Sync `<Options>` block for one device-scoped
    /// collection, if a previous request established one.
    pub async fn get_sync_collection_options(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<Option<crate::eas_sync_options::EasSyncCollectionOptions>> {
        let row = sqlx::query(
            "SELECT options_json FROM sync_collection_options WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let Some(row) = row else { return Ok(None) };
        let json: String = row.get(0);
        let options = serde_json::from_str(&json)
            .map_err(|e| GatewayError::Storage(format!("Options deserialize error: {}", e)))?;
        Ok(Some(options))
    }

    pub async fn upsert_item_map(
        &self,
        owner: &str,
        caldav_href: &str,
        resource_href: &str,
        server_id: &str,
        uid: &str,
        etag: &str,
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        sqlx::query(
            "INSERT INTO item_map (owner, caldav_href, resource_href, server_id, uid, etag) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(owner, server_id) DO UPDATE SET caldav_href = ?2, resource_href = ?3, uid = ?5, etag = ?6, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(owner)
        .bind(caldav_href)
        .bind(resource_href)
        .bind(server_id)
        .bind(uid)
        .bind(etag)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query(
            "INSERT INTO change_journal (owner, server_id, op, resource_href) VALUES (?1, ?2, 'upsert', ?3)"
        )
        .bind(owner)
        .bind(server_id)
        .bind(resource_href)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    pub async fn get_client_sync_command(
        &self,
        owner: &str,
        collection_id: &str,
        client_id: &str,
    ) -> Result<Option<(Option<String>, String)>> {
        let row = sqlx::query(
            "SELECT server_id, status FROM client_sync_command WHERE owner = ?1 AND collection_id = ?2 AND client_id = ?3"
        )
        .bind(owner)
        .bind(collection_id)
        .bind(client_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(row.map(|r| (r.get(0), r.get(1))))
    }

    /// Record a calendar `Add` whose backend `PUT` has committed but whose
    /// local bookkeeping (`item_map`, the delivery ledger, attachments) is not
    /// yet durable. `resource_href` is kept in the `instance_id` column so a
    /// retry can resume against the SAME resource instead of creating a second
    /// one — the identity is written BEFORE those writes can fail, and the
    /// status only becomes `"1"` once every one of them succeeded.
    pub async fn put_client_sync_add_pending(
        &self,
        owner: &str,
        collection_id: &str,
        client_id: &str,
        server_id: &str,
        resource_href: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO client_sync_command (owner, collection_id, client_id, server_id, instance_id, status) VALUES (?1, ?2, ?3, ?4, ?5, 'pending')
             ON CONFLICT(owner, collection_id, client_id) DO UPDATE SET server_id = ?4, instance_id = ?5, status = 'pending', updated_at = CURRENT_TIMESTAMP"
        )
        .bind(owner)
        .bind(collection_id)
        .bind(client_id)
        .bind(server_id)
        .bind(resource_href)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// The pending (backend-committed, locally unfinished) calendar `Add` for
    /// `(owner, collection_id, client_id)`, as `(server_id, resource_href)`.
    pub async fn get_client_sync_add_pending(
        &self,
        owner: &str,
        collection_id: &str,
        client_id: &str,
    ) -> Result<Option<(String, String)>> {
        let row = sqlx::query(
            "SELECT server_id, instance_id FROM client_sync_command
             WHERE owner = ?1 AND collection_id = ?2 AND client_id = ?3
               AND status = 'pending' AND server_id IS NOT NULL AND instance_id IS NOT NULL",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(client_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| (r.get(0), r.get(1))))
    }

    pub async fn put_client_sync_command(
        &self,
        owner: &str,
        collection_id: &str,
        client_id: &str,
        server_id: Option<&str>,
        status: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO client_sync_command (owner, collection_id, client_id, server_id, status) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(owner, collection_id, client_id) DO UPDATE SET server_id = ?4, status = ?5, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(owner)
        .bind(collection_id)
        .bind(client_id)
        .bind(server_id)
        .bind(status)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn delete_item_by_server_id(&self, owner: &str, server_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM item_map WHERE owner = ?1 AND server_id = ?2")
            .bind(owner)
            .bind(server_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// The per-scope calendar delivery ledger: the ETag this scope (a single
    /// device+collection SyncKey stream) last DELIVERED for each `server_id`.
    ///
    /// Read IN FULL, never truncated: the ledger is what decides `<Add>` vs
    /// `<Change>` and whether a backend ETag moved, so a dropped row would look
    /// like an undelivered event and be re-sent as `<Add>` on every sync. The
    /// row count is bounded by this scope's own calendar size, which the same
    /// sync already materialises — so no cap is needed (an arbitrary `LIMIT`
    /// would silently lose rows, and without `ORDER BY` which ones is
    /// nondeterministic).
    pub async fn list_calendar_deliveries(
        &self,
        owner: &str,
        scope_id: &str,
    ) -> Result<HashMap<String, String>> {
        let rows = sqlx::query(
            "SELECT server_id, etag FROM calendar_delivery_map WHERE owner = ?1 AND scope_id = ?2",
        )
        .bind(owner)
        .bind(scope_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<String, _>(0),
                    r.get::<Option<String>, _>(1).unwrap_or_default(),
                )
            })
            .collect())
    }

    /// Record that EAS Sync scope `scope_id` has delivered `server_id` with
    /// `etag` (used by the client-mutation path, where the client already holds
    /// the item it just created/changed, so the follow-up Sync must filter it
    /// out rather than re-emit `<Add>`). Idempotent upsert keyed `(owner,
    /// scope_id, server_id)`.
    pub async fn upsert_calendar_delivery(
        &self,
        owner: &str,
        scope_id: &str,
        server_id: &str,
        etag: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO calendar_delivery_map (owner, scope_id, server_id, etag)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, scope_id, server_id) DO UPDATE
             SET etag = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(scope_id)
        .bind(server_id)
        .bind(etag)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Remove a `scope_id`'s delivery-ledger row for `server_id` (used by the
    /// client-mutation Delete path: the client has been told the item is gone,
    /// so a later re-add must be an `<Add>` for this stream).
    pub async fn delete_calendar_delivery(
        &self,
        owner: &str,
        scope_id: &str,
        server_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM calendar_delivery_map WHERE owner = ?1 AND scope_id = ?2 AND server_id = ?3",
        )
        .bind(owner)
        .bind(scope_id)
        .bind(server_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Commit one EWS `SyncFolderItems` (calendar) response's durable state in
    /// ONE transaction: the new `SyncState` together with the delivery ledger
    /// (this folder stream's delivered items, the emitted `<t:Delete>`s'
    /// removals) and, for a prime, the keyset continuation cursor.
    /// Atomicity matters in one direction only, but it is a hard
    /// requirement: the ledger must never advance AHEAD of the SyncState the
    /// client is told. If it did, the client's retry (same cursor) would see an
    /// item as already delivered and be told `<t:Update>` for one it never
    /// received — the item would be lost until a manual resync.
    ///
    /// `reset` drops the whole scope ledger first (a null-`SyncState` prime:
    /// the client has forgotten its item set, so every delivered item must be a
    /// `<t:Create>` again).
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_ews_calendar_sync(
        &self,
        owner: &str,
        folder_id: &str,
        scope_id: &str,
        sync_state: &str,
        reset: bool,
        deliveries: &[(String, String)],
        deletes: &[String],
        cursor: EwsPrimeCursor<'_>,
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        if reset {
            sqlx::query("DELETE FROM calendar_delivery_map WHERE owner = ?1 AND scope_id = ?2")
                .bind(owner)
                .bind(scope_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        for (server_id, etag) in deliveries {
            sqlx::query(
                "INSERT INTO calendar_delivery_map (owner, scope_id, server_id, etag)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(owner, scope_id, server_id) DO UPDATE
                 SET etag = ?4, updated_at = CURRENT_TIMESTAMP",
            )
            .bind(owner)
            .bind(scope_id)
            .bind(server_id)
            .bind(etag)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        for server_id in deletes {
            sqlx::query(
                "DELETE FROM calendar_delivery_map WHERE owner = ?1 AND scope_id = ?2 AND server_id = ?3",
            )
            .bind(owner)
            .bind(scope_id)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        sqlx::query(
            "INSERT INTO ews_sync_state (user_email, folder_id, sync_state) VALUES (?1, ?2, ?3)
             ON CONFLICT(user_email, folder_id) DO UPDATE SET sync_state = ?3",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(sync_state)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        // The prime's keyset continuation cursor commits WITH the state and the
        // ledger. A cursor written ahead of a failed commit would make the
        // client's retry (same SyncState, response lost) resume AFTER the page
        // it never received — skipping it permanently.
        match cursor {
            EwsPrimeCursor::Keep => {}
            EwsPrimeCursor::Set { last_key, base_seq } => {
                sqlx::query(
                    "INSERT INTO local_sync_cursor (owner, collection_id, last_key, base_seq)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(owner, collection_id) DO UPDATE
                     SET last_key = ?3, base_seq = ?4, updated_at = CURRENT_TIMESTAMP",
                )
                .bind(owner)
                .bind(folder_id)
                .bind(last_key)
                .bind(base_seq)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            }
            EwsPrimeCursor::Clear => {
                sqlx::query(
                    "DELETE FROM local_sync_cursor WHERE owner = ?1 AND collection_id = ?2",
                )
                .bind(owner)
                .bind(folder_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            }
        }
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Commit ONE calendar Sync response's durable side effects in a single
    /// transaction: the delivered items' `item_map` + `change_journal` rows and
    /// this scope's delivery-ledger rows, the emitted `<Delete>`s'
    /// `item_map`/ledger removals, the new SyncKey and its token, and the
    /// journal watermark.
    ///
    /// Atomicity is a correctness requirement, not a convenience: the ledger
    /// must advance WITH the SyncKey it belongs to. If the ledger were written
    /// first and the SyncKey write then failed, the client's retry (same
    /// SyncKey) would see the event as already delivered and SKIP it forever —
    /// a silently lost update. Committing both together means a partial failure
    /// rolls the whole response back, so the retry re-derives and re-delivers
    /// exactly the same set. This mirrors `upsert_item_map`'s own transaction.
    ///
    /// Each delivered item ALSO gets the `change_journal` `op='upsert'` row that
    /// `upsert_item_map` writes: Ping, GetItemEstimate and EWS `SyncFolderItems`
    /// detect calendar changes from those rows, so an event first delivered by
    /// one device's EAS Sync must journal a change for the others.
    ///
    /// `journal_seq` is the watermark to store. The Sync caller always passes
    /// `Some(pre_sync_head)`: a clipped window must hold the head so the
    /// undelivered rows stay visible to Ping, and a full drain must hold it too
    /// so a change journaled by ANOTHER device after the head but before this
    /// commit is not folded into the stored watermark (which would let the
    /// device sleep through that change). `None` (read the journal head inside
    /// the transaction, after the delivery rows are inserted) remains supported
    /// for callers that deliberately want the commit-time head; it risks the
    /// delayed-wake race above.
    ///
    /// EVERY write in this transaction is fatal, the `<Delete>` removals
    /// included: a partially applied response would leave the client's view and
    /// the stored state disagreeing, so any failure rolls the whole commit back
    /// and the retry re-derives the identical window.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_calendar_sync(
        &self,
        owner: &str,
        scope_id: &str,
        sync_key: &str,
        token: Option<&str>,
        journal_seq: Option<i64>,
        initial_prime: bool,
        deliveries: &[CalendarDeliveryWrite<'_>],
        deletes: &[&str],
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        // A fresh prime (SyncKey 0) restarts the stream: the client was told to
        // forget every prior item, so the scope's whole ledger is dropped before
        // the delivered set is recorded — every delivered event is then an
        // `<Add>` for the new stream.
        if initial_prime {
            sqlx::query("DELETE FROM calendar_delivery_map WHERE owner = ?1 AND scope_id = ?2")
                .bind(owner)
                .bind(scope_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }

        for d in deliveries {
            // Preserve a REAL backend href over a `jmap://` pseudo-href: the
            // canonical identity may have been stored from a CalDAV write (real
            // href) while this delivery reads the same event through JMAP (a
            // `jmap://` pseudo-href). Overwriting would make EWS and later EAS
            // reads depend on JMAP being reachable when a CalDAV href was
            // available; the real href is strictly more useful.
            //
            // The ETag is preserved WITH the href it belongs to. A JMAP-derived
            // token (Stalwart exposes no `@etag`, so it is a hash of the event
            // object) is meaningless to the CalDAV backend, and the stored row's
            // ETag is used as the `If-Match` on an EAS client Change/Delete
            // (`sync.rs`). Mixing a DAV href with a JMAP token makes those
            // conditional requests fail with 412 forever. The per-scope delivery
            // ledger still records the token THIS delivery used, which is what
            // the delta's Add/Change decision compares.
            sqlx::query(
                "INSERT INTO item_map (owner, caldav_href, resource_href, server_id, uid, etag) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(owner, server_id) DO UPDATE SET
                   caldav_href = CASE WHEN excluded.resource_href LIKE 'jmap://%' AND item_map.caldav_href IS NOT NULL AND item_map.caldav_href NOT LIKE 'jmap://%' THEN item_map.caldav_href ELSE excluded.caldav_href END,
                   resource_href = CASE WHEN excluded.resource_href LIKE 'jmap://%' AND item_map.resource_href NOT LIKE 'jmap://%' THEN item_map.resource_href ELSE excluded.resource_href END,
                   uid = ?5,
                   etag = CASE WHEN excluded.resource_href LIKE 'jmap://%' AND item_map.resource_href NOT LIKE 'jmap://%' THEN item_map.etag ELSE excluded.etag END,
                   updated_at = CURRENT_TIMESTAMP",
            )
            .bind(owner)
            .bind(d.resource_href)
            .bind(d.resource_href)
            .bind(d.server_id)
            .bind(d.uid)
            .bind(d.etag)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            // Every `item_map` mutation is paired with a `change_journal`
            // `op='upsert'` row — the invariant `upsert_item_map` upholds and
            // the feed Ping, GetItemEstimate and EWS SyncFolderItems read to
            // detect calendar changes. Without it, an event first delivered by
            // one device's EAS Sync would never wake another device or an EWS
            // client.
            sqlx::query(
                "INSERT INTO change_journal (owner, server_id, op, resource_href) VALUES (?1, ?2, 'upsert', ?3)",
            )
            .bind(owner)
            .bind(d.server_id)
            .bind(d.resource_href)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            sqlx::query(
                "INSERT INTO calendar_delivery_map (owner, scope_id, server_id, etag)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(owner, scope_id, server_id) DO UPDATE
                 SET etag = ?4, updated_at = CURRENT_TIMESTAMP",
            )
            .bind(owner)
            .bind(scope_id)
            .bind(d.server_id)
            .bind(d.etag)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            // Persist the JMAP pseudo-href -> canonical ServerId alias for an
            // event delivered through JMAP. A later `CalendarEvent/changes`
            // reports the event destroyed by its JMAP id; the deletion sweep
            // resolves that id through `for_href`, which must find the SAME
            // canonical ServerId the scope delivered under (an event created
            // through CalDAV keeps a CalDAV-derived identity, so the alias is the
            // only link). Written in the SAME transaction as the delivery so the
            // alias can never lag the SyncKey the client is told.
            if d.resource_href.starts_with("jmap://calendar/") {
                sqlx::query(
                    "INSERT INTO jmap_id_alias (owner, resource_href, server_id) VALUES (?1, ?2, ?3)
                     ON CONFLICT(owner, resource_href) DO UPDATE
                     SET server_id = ?3, updated_at = CURRENT_TIMESTAMP",
                )
                .bind(owner)
                .bind(d.resource_href)
                .bind(d.server_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            }
        }

        for server_id in deletes {
            sqlx::query("DELETE FROM item_map WHERE owner = ?1 AND server_id = ?2")
                .bind(owner)
                .bind(server_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            // Drop the JMAP aliases pointing at the removed identity: the event
            // is gone, so a later destroy of its JMAP id must not resurrect a
            // stale alias to a pruned ServerId.
            sqlx::query("DELETE FROM jmap_id_alias WHERE owner = ?1 AND server_id = ?2")
                .bind(owner)
                .bind(server_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            sqlx::query(
                "DELETE FROM calendar_delivery_map WHERE owner = ?1 AND scope_id = ?2 AND server_id = ?3",
            )
            .bind(owner)
            .bind(scope_id)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            // The item is gone, so its attachment rows are unreachable: drop
            // them in the same transaction instead of leaking them.
            sqlx::query(
                "DELETE FROM calendar_attachment WHERE owner = ?1 AND parent_item_server_id = ?2",
            )
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }

        // Watermark: the caller's held pre-sync head for a clipped window, or the
        // journal head as of THIS commit (read after the delivery rows above, so
        // it covers them) for a full drain.
        let watermark = match journal_seq {
            Some(seq) => seq,
            None => sqlx::query("SELECT COALESCE(MAX(id), 0) FROM change_journal")
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?
                .get::<i64, _>(0),
        };

        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(scope_id)
        .bind(sync_key)
        .bind(token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        // Record that this calendar sync stream has been initialized so a
        // later delta with an empty delivery ledger is accepted instead of
        // forcing an endless re-prime loop.
        sqlx::query(
            "UPDATE sync_state SET calendar_stream_init = 1 WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(scope_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query(
            "UPDATE sync_state SET journal_seq = ?3 WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(scope_id)
        .bind(watermark)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Whether this calendar sync stream has been initialized (had at least one
    /// successful prime/delta), tracked separately from whether its delivery
    /// ledger currently holds rows. An empty calendar's successful prime sets
    /// this marker so a later delta with an empty ledger is accepted instead of
    /// forcing an endless re-prime loop.
    pub async fn calendar_stream_init(&self, owner: &str, collection_id: &str) -> Result<bool> {
        let row = sqlx::query(
            "SELECT calendar_stream_init FROM sync_state WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let Some(row) = row else { return Ok(false) };
        Ok(row.get::<Option<i64>, _>(0).unwrap_or(0) != 0)
    }

    /// Record that this calendar sync stream has been initialized, so a later
    /// delta with an empty delivery ledger is accepted instead of forcing an
    /// endless re-prime loop. Used by tests to set up a scoped folder whose
    /// stream was primed before running a scripted delta.
    pub async fn set_calendar_stream_init(&self, owner: &str, collection_id: &str) -> Result<()> {
        sqlx::query(
            "UPDATE sync_state SET calendar_stream_init = 1 WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn add_delete_tombstone(&self, owner: &str, server_id: &str) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        sqlx::query(
            "INSERT OR REPLACE INTO deleted_item_tombstone (owner, server_id) VALUES (?1, ?2)",
        )
        .bind(owner)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query("INSERT INTO change_journal (owner, server_id, op) VALUES (?1, ?2, 'delete')")
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Commit a client-driven calendar Delete in ONE transaction: the tombstone,
    /// the journal `delete` row, the `item_map` row, this scope's
    /// delivery-ledger row and every attachment row for the item. A partial
    /// failure rolls back, so the delete is never acknowledged while content is
    /// left behind; a retry re-runs the whole cascade.
    pub async fn delete_calendar_item_cascade(
        &self,
        owner: &str,
        scope_id: &str,
        server_id: &str,
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        sqlx::query(
            "INSERT OR REPLACE INTO deleted_item_tombstone (owner, server_id) VALUES (?1, ?2)",
        )
        .bind(owner)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query("INSERT INTO change_journal (owner, server_id, op) VALUES (?1, ?2, 'delete')")
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query("DELETE FROM item_map WHERE owner = ?1 AND server_id = ?2")
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query(
            "DELETE FROM calendar_delivery_map WHERE owner = ?1 AND scope_id = ?2 AND server_id = ?3",
        )
        .bind(owner)
        .bind(scope_id)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query(
            "DELETE FROM calendar_attachment WHERE owner = ?1 AND parent_item_server_id = ?2",
        )
        .bind(owner)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    pub async fn list_changes_since(
        &self,
        owner: &str,
        collection_id: &str,
        since_timestamp: &str,
        limit: i64,
    ) -> Result<Vec<EwsItemRow>> {
        sqlx::query_as::<_, EwsItemRow>(
            "SELECT im.server_id, im.caldav_href, im.resource_href, im.uid, im.etag, im.updated_at
             FROM item_map im
             WHERE im.owner = ?1 AND im.resource_href LIKE ?2 || '%'
             AND im.updated_at > ?3
             ORDER BY im.updated_at ASC, im.server_id ASC
             LIMIT ?4",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(since_timestamp)
        .bind(limit)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn list_deleted_since(&self, owner: &str, since_unix_ts: i64) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT server_id FROM deleted_item_tombstone WHERE owner = ?1 AND deleted_at > datetime(?2, 'unixepoch')")
            .bind(owner)
            .bind(since_unix_ts)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(rows.into_iter().map(|r| r.get(0)).collect())
    }

    pub async fn get_latest_change_seq(&self) -> Result<i64> {
        let row = sqlx::query("SELECT COALESCE(MAX(id), 0) FROM change_journal")
            .fetch_one(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.get(0))
    }

    pub async fn list_changes_since_seq(
        &self,
        owner: &str,
        since: i64,
        limit: i64,
    ) -> Result<Vec<EwsItemRow>> {
        sqlx::query_as::<_, EwsItemRow>(
            "SELECT im.server_id, im.caldav_href, im.resource_href, im.uid, im.etag, im.updated_at
             FROM item_map im
             WHERE im.owner = ?1 AND im.server_id IN (
                 SELECT server_id FROM change_journal WHERE owner = ?1 AND id > ?2 AND op = 'upsert'
             )
             ORDER BY im.server_id ASC
             LIMIT ?3",
        )
        .bind(owner)
        .bind(since)
        .bind(limit)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn list_deleted_since_seq(
        &self,
        owner: &str,
        since: i64,
    ) -> Result<Vec<(i64, String)>> {
        // Exclude gateway-local Tasks/Notes tombstones (resource_href 'task'/'note')
        // so item_map-backed content classes (Calendar/Email/Contacts) never treat
        // a task/note deletion as one of their own. Legacy deletes carry a NULL
        // resource_href and are still included.
        let rows = sqlx::query(
            "SELECT id, server_id FROM change_journal WHERE owner = ?1 AND id > ?2 AND op = 'delete' AND (resource_href IS NULL OR resource_href NOT IN ('task', 'note')) ORDER BY id ASC"
        )
            .bind(owner)
            .bind(since)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
    }

    pub async fn list_journal_since_seq(&self, owner: &str, since: i64) -> Result<Vec<JournalRow>> {
        // Exclude folder-hierarchy rows (`resource_href = 'folder'`): those are
        // consumed only by FolderSync. Leaking them into the EWS calendar
        // SyncFolderItems item-delta feed would emit a spurious `<t:Delete>`
        // for the folder's ServerId (the `Ok(None)` arm treats any unknown id
        // as purged) and consume a `MaxChangesReturned` slot.
        sqlx::query_as::<_, JournalRow>(
            "SELECT id, server_id, op, resource_href, NULL AS folder_type FROM change_journal \
             WHERE owner = ?1 AND id > ?2 \
               AND (resource_href IS NULL OR resource_href <> 'folder') \
             ORDER BY id ASC",
        )
        .bind(owner)
        .bind(since)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// Live item_map rows in stable `server_id` ASC order, strictly after
    /// `after_server_id` (keyset pagination over the live snapshot).
    ///
    /// Used to re-prime a client whose journal window was pruned: the journal
    /// below the floor is gone, so the live set must be enumerated directly
    /// from `item_map` rather than reconstructed from journal rows. `limit`
    /// bounds the fetch so a page does not load the whole set.
    pub async fn list_changes_after_server_id(
        &self,
        owner: &str,
        after_server_id: Option<&str>,
        limit: u64,
    ) -> Result<Vec<EwsItemRow>> {
        match after_server_id {
            Some(after) => sqlx::query_as::<_, EwsItemRow>(
                "SELECT server_id, caldav_href, resource_href, uid, etag, updated_at \
                     FROM item_map WHERE owner = ?1 AND server_id > ?2 \
                     ORDER BY server_id ASC LIMIT ?3",
            )
            .bind(owner)
            .bind(after)
            .bind(limit as i64)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e))),
            None => sqlx::query_as::<_, EwsItemRow>(
                "SELECT server_id, caldav_href, resource_href, uid, etag, updated_at \
                     FROM item_map WHERE owner = ?1 \
                     ORDER BY server_id ASC LIMIT ?2",
            )
            .bind(owner)
            .bind(limit as i64)
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e))),
        }
    }

    /// Lowest journal watermark any device of `owner` could still ask from.
    /// Both watermark stores count: `token` values shaped `seq:<n>` and the
    /// `journal_seq` column populated by non-email sync completions (their
    /// `token` may carry a provider state such as a JMAP `query_state`).
    /// `None` when no watermark exists, in which case nothing may be pruned
    /// for this owner.
    async fn min_seq_watermark(&self, owner: &str) -> Result<Option<i64>> {
        let row = sqlx::query(
            "SELECT MIN(w) FROM ( \
                 SELECT CAST(substr(token, 5) AS INTEGER) AS w \
                 FROM sync_state \
                 WHERE owner = ?1 AND substr(token, 1, 4) = 'seq:' \
                 AND substr(token, 5) GLOB '[0-9]*' AND substr(token, 5) != '' \
                 UNION ALL \
                 SELECT journal_seq FROM sync_state \
                 WHERE owner = ?1 AND journal_seq IS NOT NULL \
             )",
        )
        .bind(owner)
        .fetch_one(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.get(0))
    }

    /// The journal watermark a Ping / GetItemEstimate may rely on for a
    /// collection: the higher of the `seq:` token and the `journal_seq`
    /// column, both of which are refreshed on every sync completion.
    pub async fn journal_watermark(&self, owner: &str, collection_id: &str) -> Result<Option<i64>> {
        let row = sqlx::query(
            "SELECT token, journal_seq FROM sync_state WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let Some(row) = row else { return Ok(None) };
        let token_seq: Option<i64> = row
            .get::<Option<String>, _>(0)
            .as_deref()
            .and_then(|t| t.strip_prefix("seq:"))
            .and_then(|v| v.parse::<i64>().ok());
        let column_seq: Option<i64> = row.get(1);
        Ok(token_seq.into_iter().chain(column_seq).max())
    }

    /// Store `seq` as the journal watermark for a collection. Semantics: all
    /// change-journal rows with `id <= seq` were already delivered to the
    /// client by the sync that just completed; a later Ping or estimate must
    /// only look at rows above it.
    pub async fn set_journal_watermark(
        &self,
        owner: &str,
        collection_id: &str,
        seq: i64,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE sync_state SET journal_seq = ?3 WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(seq)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Commit a FolderSync window: the new `sync_key` + `seq:` token and the
    /// journal watermark, in ONE transaction, CONDITIONAL on the stored key.
    ///
    /// The check-and-write must be atomic: two concurrent FolderSync requests
    /// for the same device-collection could otherwise both pass the in-memory
    /// key comparison and the later write would silently overwrite the pin the
    /// first one issued (the client holding the loser key would be rejected
    /// forever until a re-prime).
    ///
    /// Match rule: `expected` is the request's incoming key. `"0"` is always
    /// accepted (an explicit re-prime, including the very first request when no
    /// row exists). Any other value must equal the stored key; a missing row
    /// then means the client's view is stale. Returns `Ok(false)` when the key
    /// no longer matches — nothing is written in that case.
    pub async fn commit_folder_sync(
        &self,
        owner: &str,
        collection_id: &str,
        expected: &str,
        sync_key: &str,
        seq: i64,
    ) -> Result<bool> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        if expected != "0" {
            let stored: Option<String> = sqlx::query_scalar(
                "SELECT sync_key FROM sync_state WHERE owner = ?1 AND collection_id = ?2",
            )
            .bind(owner)
            .bind(collection_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            if stored.as_deref() != Some(expected) {
                return Ok(false);
            }
        }
        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token, journal_seq)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET sync_key = ?3, token = ?4, journal_seq = ?5, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(sync_key)
        .bind(Some(format!("seq:{}", seq)))
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(true)
    }

    /// Replace a collection's `(sync_key, token)` pair ONLY when it still
    /// equals the pair the caller read.
    ///
    /// Compare-and-swap for writers that carry state forward (e.g. the folder
    /// hierarchy key rotation): an unconditional write would clobber a
    /// watermark a concurrent request advanced between the read and the write,
    /// making the device skip every change in between. Returns `Ok(false)` when
    /// another writer won — nothing is written.
    pub async fn replace_sync_key_if_unchanged(
        &self,
        owner: &str,
        collection_id: &str,
        expected_key: &str,
        expected_token: Option<&str>,
        new_key: &str,
        token: Option<&str>,
    ) -> Result<bool> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        let stored: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT sync_key, token FROM sync_state WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        let matches = matches!(
            stored.as_ref(),
            Some((key, token)) if key == expected_key && token.as_deref() == expected_token
        );
        if !matches {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE sync_state SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP
             WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(new_key)
        .bind(token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(true)
    }

    /// Record the current journal head as the collection's watermark — the
    /// sync just delivered everything journaled so far.
    ///
    /// A journal pruned EMPTY reports head 0, which would be recorded BELOW the
    /// owner's prune floor: the next delta would then be rejected as stale
    /// (§16), re-prime to 0 again, and loop forever. The watermark is therefore
    /// clamped to the floor the rows were removed up to.
    pub async fn record_journal_watermark(&self, owner: &str, collection_id: &str) -> Result<()> {
        let head = self.get_latest_change_seq().await?;
        let floor = self.pruned_through(owner).await.unwrap_or(0);
        self.set_journal_watermark(owner, collection_id, head.max(floor))
            .await
    }

    /// The highest change-journal id whose rows have been pruned for `owner`.
    ///
    /// `0` means nothing has been pruned yet (every journal id is still
    /// replayable). Anything at or below the returned value is gone for good.
    pub async fn pruned_through(&self, owner: &str) -> Result<i64> {
        let row = sqlx::query("SELECT pruned_through FROM journal_prune_state WHERE owner = ?1")
            .bind(owner)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| r.get::<i64, _>(0)).unwrap_or(0))
    }

    /// Whether a sync resuming from journal position `since` can no longer
    /// reconstruct its delta because pruning already removed part of the
    /// window it needs.
    ///
    /// A device resuming from `since` requires every row with `id > since`;
    /// pruning removed every row with `id <= pruned_through`. The window is
    /// therefore intact exactly when `since >= pruned_through`. A stale
    /// watermark (a device offline longer than the pruning safety window, or
    /// one whose watermark the floor scan could not observe) must be told to
    /// re-prime rather than silently resume across a re-keyed gap.
    pub async fn journal_window_stale(&self, owner: &str, since: i64) -> Result<bool> {
        Ok(since < self.pruned_through(owner).await?)
    }

    /// Delete change-journal rows no device of `owner` can ever request again.
    ///
    /// Every `id > watermark` lookup a device will ever issue starts from a
    /// `seq:` watermark stored in `sync_state`; rows at or below the *minimum*
    /// such watermark are therefore permanently invisible to sync and Ping,
    /// and removing them keeps the journal bounded without ever cutting a
    /// delta-sync window out from under a device. Rows are kept whenever no
    /// seq watermark exists for the owner (nothing synced yet — full replay
    /// must remain possible after a container restart).
    ///
    /// The deleted floor is recorded in `journal_prune_state` so a later sync
    /// resuming below it is detected as stale and forced to re-prime instead
    /// of silently missing the pruned delta (`journal_window_stale`).
    pub async fn prune_change_journal(&self, owner: &str) -> Result<u64> {
        let Some(floor) = self.min_seq_watermark(owner).await? else {
            return Ok(0);
        };
        // The DELETE and the floor upsert MUST be one atomic unit: if the
        // delete committed but the floor upsert did not (process stop, storage
        // error, or a concurrent sync reading between them), `pruned_through`
        // would still report the old floor while the rows at/below the new one
        // are gone — stale resumes would then silently miss changes. Commit
        // only after the floor is recorded (SQLite is single-writer, so a
        // read outside the transaction sees either both or neither).
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        let res = sqlx::query("DELETE FROM change_journal WHERE owner = ?1 AND id <= ?2")
            .bind(owner)
            .bind(floor)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("Delete error: {}", e)))?;
        if floor > 0 {
            // Advance the recorded floor monotonically: a later, lower floor
            // (e.g. a fresh device syncing from 0) must not erase the fact
            // that rows at the old floor were already removed.
            sqlx::query(
                "INSERT INTO journal_prune_state (owner, pruned_through) VALUES (?1, ?2) \
                 ON CONFLICT(owner) DO UPDATE SET \
                 pruned_through = MAX(pruned_through, ?2), updated_at = CURRENT_TIMESTAMP",
            )
            .bind(owner)
            .bind(floor)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(res.rows_affected())
    }

    /// Watermark-safe pruning for every owner present in the journal.
    pub async fn prune_change_journals(&self) -> Result<u64> {
        let rows = sqlx::query("SELECT DISTINCT owner FROM change_journal")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let mut total = 0u64;
        for row in rows {
            let owner: String = row.get(0);
            total += self.prune_change_journal(&owner).await?;
        }
        Ok(total)
    }

    pub async fn set_provision_policy(
        &self,
        owner: &str,
        device_id: &str,
        policy_key: &str,
        policy_status: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO provision_state (owner, device_id, policy_key, policy_status) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, device_id) DO UPDATE SET policy_key = ?3, policy_status = ?4, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(owner)
        .bind(device_id)
        .bind(policy_key)
        .bind(policy_status)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_provision_policy(
        &self,
        owner: &str,
        device_id: &str,
    ) -> Result<Option<(String, String)>> {
        let row = sqlx::query(
            "SELECT policy_key, policy_status FROM provision_state WHERE owner = ?1 AND device_id = ?2"
        )
        .bind(owner)
        .bind(device_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(row.map(|r| (r.get(0), r.get(1))))
    }

    pub async fn upsert_device_info(&self, params: &DeviceInfoParams<'_>) -> Result<()> {
        sqlx::query(
            "INSERT INTO device_info (user_email, device_id, friendly_name, model, os, phone_number, imei, user_agent)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(user_email, device_id) DO UPDATE SET
             friendly_name = ?3, model = ?4, os = ?5, phone_number = ?6, imei = ?7, user_agent = ?8, last_seen = CURRENT_TIMESTAMP"
        )
        .bind(params.owner)
        .bind(params.device_id)
        .bind(params.friendly_name)
        .bind(params.model)
        .bind(params.os)
        .bind(params.phone_number)
        .bind(params.imei)
        .bind(params.user_agent)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn list_ews_items(
        &self,
        owner: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<EwsItemRow>> {
        sqlx::query_as::<_, EwsItemRow>(
            "SELECT server_id, caldav_href, resource_href, uid, etag, updated_at FROM item_map WHERE owner = ?1 ORDER BY updated_at DESC, server_id ASC LIMIT ?2 OFFSET ?3"
        )
        .bind(owner)
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// The owner's COMPLETE set of `item_map` `server_id`s, unbounded. Used as
    /// deletion evidence: a stored event absent from a full snapshot is a
    /// deletion, and that conclusion MUST NOT be drawn from a page-bounded read
    /// (`list_ews_items` is limited, so an item whose row falls outside the
    /// page would look "absent" and be tombstoned while still live).
    pub async fn list_ews_item_server_ids(
        &self,
        owner: &str,
    ) -> Result<std::collections::HashSet<String>> {
        let ids =
            sqlx::query_scalar::<_, String>("SELECT server_id FROM item_map WHERE owner = ?1")
                .bind(owner)
                .fetch_all(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(ids.into_iter().collect())
    }

    /// The owner's COMPLETE `item_map` identity triples — `(uid, resource_href,
    /// server_id)` — unbounded. Used to canonicalise a calendar event's
    /// ServerId across backend representations: the SAME event written through
    /// CalDAV (server_id derived from the CalDAV href) and later read through
    /// JMAP (server_id derived from `jmap://calendar/...`) must resolve to ONE
    /// stored identity, or a scope's delivery ledger misses it and EAS emits a
    /// duplicate `<Add>`. The `uid` is backend-agnostic, so it is the join key;
    /// `resource_href` lets an explicitly destroyed JMAP id resolve to the
    /// ServerId its mapping was stored under.
    pub async fn list_item_map_identities(
        &self,
        owner: &str,
    ) -> Result<Vec<(Option<String>, String, String)>> {
        let rows = sqlx::query_as::<_, (Option<String>, String, String)>(
            "SELECT uid, resource_href, server_id FROM item_map WHERE owner = ?1 ORDER BY id ASC",
        )
        .bind(owner)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows)
    }

    /// Durable JMAP pseudo-href -> canonical ServerId aliases for `owner`
    /// (see `jmap_id_alias`). Loaded into the sync identity map so an explicitly
    /// destroyed JMAP id resolves to the SAME canonical ServerId the scope
    /// delivered the event under.
    pub async fn list_jmap_id_aliases(&self, owner: &str) -> Result<Vec<(String, String)>> {
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT resource_href, server_id FROM jmap_id_alias WHERE owner = ?1 ORDER BY id ASC",
        )
        .bind(owner)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows)
    }

    /// Persist the EAS email initial-sync paging cursor
    /// (`position`, captured JMAP state token) for a collection.
    ///
    /// Written by the email Sync path (MS-ASCMD §2.2.3.199) when a window
    /// fills before the mailbox is drained; the next Sync resumes at
    /// `position`. An empty `state_token` stores NULL.
    pub async fn set_email_sync_cursor(
        &self,
        owner: &str,
        collection_id: &str,
        position: u64,
        state_token: Option<&str>,
        anchor_id: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO email_sync_cursor (owner, collection_id, position, state_token, anchor_id)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET position = ?3, state_token = ?4, anchor_id = ?5, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(position as i64)
        .bind(state_token)
        .bind(anchor_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the EAS email initial-sync paging cursor for a collection, if a
    /// partially-delivered initial sync left one behind. The returned
    /// `anchor_id` is the last delivered message id the continuation pins its
    /// page on (RFC 8620 §5.5 `anchor`); `None` falls back to `position`.
    pub async fn get_email_sync_cursor(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<Option<(u64, Option<String>, Option<String>)>> {
        let row = sqlx::query(
            "SELECT position, state_token, anchor_id FROM email_sync_cursor
             WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| {
            let position: i64 = r.get(0);
            (position.max(0) as u64, r.get(1), r.get(2))
        }))
    }

    /// Drop the EAS email initial-sync paging cursor once the mailbox has
    /// been fully drained (or when a fresh initial sync restarts from zero).
    pub async fn clear_email_sync_cursor(&self, owner: &str, collection_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM email_sync_cursor WHERE owner = ?1 AND collection_id = ?2")
            .bind(owner)
            .bind(collection_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Persist a clipped initial-sync's paging cursor AND the response SyncKey in
    /// ONE transaction. A clipped prime acknowledges its window only when both
    /// are durable together: a stored cursor with the SyncKey still at the
    /// previous value (or the reverse) would let a continuation or retry resume
    /// from a state the client was never told about. On failure neither write
    /// commits, so the caller answers a retryable error and the same prime is
    /// re-issued.
    pub async fn set_email_sync_cursor_and_key(
        &self,
        owner: &str,
        collection_id: &str,
        position: u64,
        state_token: Option<&str>,
        anchor_id: Option<&str>,
        sync_key: &str,
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        sqlx::query(
            "INSERT INTO email_sync_cursor (owner, collection_id, position, state_token, anchor_id)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET position = ?3, state_token = ?4, anchor_id = ?5, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(position as i64)
        .bind(state_token)
        .bind(anchor_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(sync_key)
        .bind(state_token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Persist the drained EAS email prime's SyncKey + JMAP query token AND drop
    /// the resume cursor in ONE transaction.
    ///
    /// Sync routing keys off CURSOR PRESENCE, so a cursor left behind by a
    /// separate, best-effort clear sends every later Sync back through the
    /// continuation path — empty pages and fresh keys, never a delta, so new
    /// mail stops being delivered. Committing the delta base and the cursor
    /// deletion together makes that state unreachable: either both land, or the
    /// client re-primes.
    pub async fn set_sync_key_and_clear_email_cursor(
        &self,
        owner: &str,
        collection_id: &str,
        sync_key: &str,
        state_token: Option<&str>,
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(sync_key)
        .bind(state_token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        sqlx::query("DELETE FROM email_sync_cursor WHERE owner = ?1 AND collection_id = ?2")
            .bind(owner)
            .bind(collection_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Write rendered keyword seeds (a delivered `<Add>`/`<Change>`'s CURRENT
    /// keywords) into a collection's flag baseline, inside an EXISTING
    /// transaction. The seed is fresher than the bounded scan's snapshot, so
    /// writing it with the window that delivered the op keeps the baseline tied
    /// to the acknowledged window: a later op's failure rolls the whole
    /// transaction back, and the retry's scan re-detects the flag change instead
    /// of finding the baseline already advanced.
    async fn write_keyword_seeds_tx(
        tx: &mut sqlx::Transaction<'_, Sqlite>,
        owner: &str,
        collection_id: &str,
        seeds: &[(String, Vec<String>)],
    ) -> Result<()> {
        for (email_id, keywords) in seeds {
            let json = serde_json::to_string(keywords)
                .map_err(|e| GatewayError::Storage(format!("serialize keywords: {e}")))?;
            sqlx::query(
                "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(owner, collection_id, email_id) DO UPDATE
                 SET keywords_json = ?4",
            )
            .bind(owner)
            .bind(collection_id)
            .bind(email_id)
            .bind(json)
            .execute(&mut **tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        Ok(())
    }

    /// Persist the EAS email delta-sync overflow queue for a collection.
    ///
    /// `ops_json` is a JSON array of `{"op":"add|change|delete","id":"…"}`
    /// entries; `base_state` is the JMAP Email state token that follows the
    /// full accumulated change set (see `email_sync_pending` in
    /// `sqlite_schema.sql`).
    ///
    /// `seeds` are the rendered `<Add>`/`<Change>` keyword seeds for the window
    /// that delivered the ops REMOVED from this queue, written in the SAME
    /// transaction so the queue replacement and the seeds are durable together.
    pub async fn set_email_sync_pending(
        &self,
        owner: &str,
        collection_id: &str,
        ops_json: &str,
        base_state: &str,
        seeds: &[(String, Vec<String>)],
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        sqlx::query(
            "INSERT INTO email_sync_pending (owner, collection_id, ops_json, base_state)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET ops_json = ?3, base_state = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(ops_json)
        .bind(base_state)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Self::write_keyword_seeds_tx(&mut tx, owner, collection_id, seeds).await?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Read the EAS email delta-sync overflow queue for a collection.
    /// Returns `None` when no overflow is pending.
    pub async fn get_email_sync_pending(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<Option<(String, String)>> {
        let row = sqlx::query(
            "SELECT ops_json, base_state FROM email_sync_pending
             WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| (r.get(0), r.get(1))))
    }

    /// Drop the EAS email delta-sync overflow queue (queue fully drained).
    pub async fn clear_email_sync_pending(&self, owner: &str, collection_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM email_sync_pending WHERE owner = ?1 AND collection_id = ?2")
            .bind(owner)
            .bind(collection_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Persist the EAS email delta-sync overflow queue AND the response SyncKey
    /// in ONE transaction. A clipped delta acknowledges its window only when the
    /// undelivered remainder is durable TOGETHER with the key the client is told
    /// to continue from: if the queue were saved but the key write failed (or the
    /// process stopped between the two), the client would hold the OLD key while
    /// the queue's base state sits AHEAD of it — a retry drains the queued
    /// remainder and advances past the window that was delivered but whose ops
    /// are not in the queue, losing them. Committing both atomically (and failing
    /// the caller, which answers a retryable Status 6, if either write fails)
    /// keeps the queue and the key consistent.
    ///
    /// `base_state` is the queue's own base (the JMAP state that follows the FULL
    /// accumulated change set); `token` is the sync_state token to store, which
    /// is deliberately the PRE-delta token so a lost response's retry re-derives
    /// the delivered window rather than trusting an undrained queue.
    ///
    /// `seeds` are the rendered `<Add>`/`<Change>` keyword seeds for the DELIVERED
    /// window, written in the SAME transaction: the window is acknowledged only
    /// once its seeds are durable with it, so a failed write rolls both back and
    /// the retry re-delivers the flag change instead of suppressing it against an
    /// already-advanced baseline.
    #[allow(clippy::too_many_arguments)]
    pub async fn set_email_sync_pending_and_key(
        &self,
        owner: &str,
        collection_id: &str,
        ops_json: &str,
        base_state: &str,
        sync_key: &str,
        token: Option<&str>,
        seeds: &[(String, Vec<String>)],
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        sqlx::query(
            "INSERT INTO email_sync_pending (owner, collection_id, ops_json, base_state)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET ops_json = ?3, base_state = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(ops_json)
        .bind(base_state)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(sync_key)
        .bind(token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Self::write_keyword_seeds_tx(&mut tx, owner, collection_id, seeds).await?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Drop the EAS email delta-sync overflow queue AND advance the stored
    /// (SyncKey, token) to the queue's base state in ONE transaction.
    ///
    /// Draining a persisted queue is only safe to acknowledge when the two
    /// writes are durable TOGETHER: a cleared queue with an unadvanced key
    /// would make the next delta recompute the whole change set and replay the
    /// already-delivered commands, while an advanced key with a surviving queue
    /// would re-deliver the same ops — either ordering surfaces duplicate
    /// commands to the client. Committing both atomically, and failing the
    /// caller (which answers a retryable Status 6) if either write fails,
    /// keeps the queue and token consistent so the next Sync retries the same
    /// drain.
    ///
    /// The drain also CLAIMS the queue: two overlapping Sync requests can both
    /// read and render the same queued operations, and without a claim the
    /// second `DELETE` would remove zero rows yet still advance the token and
    /// acknowledge a window it did not own — the client would then see the same
    /// commands twice. The claim is bound to the EXACT row the caller rendered
    /// (`rendered_ops_json` + `token` = the queue's `ops_json` + `base_state`),
    /// not merely the (owner, collection) slot: if an overlapping Sync replaced
    /// the queue between the read and the drain, the stale drain matches zero
    /// rows and loses the claim instead of advancing the token past the
    /// replacement's operations without rendering them. The `DELETE`'s
    /// `rows_affected` is therefore the ownership gate: exactly one caller
    /// observes `1`, and every other caller (which deleted zero rows) gets
    /// `Ok(false)` with the token left untouched. Returns `true` when THIS call
    /// drained the queue, `false` when another request had already claimed it.
    pub async fn drain_email_sync_queue(
        &self,
        owner: &str,
        collection_id: &str,
        rendered_ops_json: &str,
        sync_key: &str,
        token: &str,
        seeds: &[(String, Vec<String>)],
    ) -> Result<bool> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        // Bind the DELETE to the EXACT queue row this caller rendered (its
        // `ops_json` AND `base_state`), not merely the (owner, collection) slot.
        // An overlapping Sync can replace that row after this caller read it; a
        // bare (owner, collection) DELETE would then claim the REPLACEMENT and
        // advance the token past its operations without rendering them — losing
        // them. Matching the rendered payload makes a stale drain delete zero
        // rows and fall through to `Ok(false)`.
        let deleted = sqlx::query(
            "DELETE FROM email_sync_pending
             WHERE owner = ?1 AND collection_id = ?2 AND ops_json = ?3 AND base_state = ?4",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(rendered_ops_json)
        .bind(token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        if deleted.rows_affected() != 1 {
            // Another request already claimed this queue. Do NOT advance the
            // stored token (the claiming request owns that) and roll back by
            // dropping the transaction, so this caller can answer a retryable
            // failure instead of re-acknowledging the same ops.
            return Ok(false);
        }

        sqlx::query(
            "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE SET sync_key = ?3, token = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(sync_key)
        .bind(token)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        // Write the drained window's rendered keyword seeds in the SAME
        // transaction as the claim + token advance: the window is acknowledged
        // only once its seeds are durable with it.
        Self::write_keyword_seeds_tx(&mut tx, owner, collection_id, seeds).await?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(true)
    }

    /// Upsert the sorted keyword set for one message in a collection's flag
    /// baseline. `set_email_keyword_baseline` replaces the whole baseline;
    /// this incremental form lets a delta persist only the ids it actually
    /// observed, so a bounded scan never has to rewrite the full map.
    pub async fn upsert_email_keyword(
        &self,
        owner: &str,
        collection_id: &str,
        email_id: &str,
        keywords: &[String],
    ) -> Result<()> {
        let json = serde_json::to_string(keywords)
            .map_err(|e| GatewayError::Storage(format!("serialize keywords: {e}")))?;
        sqlx::query(
            "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id, email_id) DO UPDATE
             SET keywords_json = ?4",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(email_id)
        .bind(json)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Drop a message's row from a collection's flag baseline (it left the
    /// mailbox or was destroyed).
    pub async fn delete_email_keyword(
        &self,
        owner: &str,
        collection_id: &str,
        email_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM email_keyword_baseline
             WHERE owner = ?1 AND collection_id = ?2 AND email_id = ?3",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(email_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read one message's keyword set from a collection's flag baseline.
    /// `None` when the id has no recorded baseline row.
    pub async fn get_email_keyword(
        &self,
        owner: &str,
        collection_id: &str,
        email_id: &str,
    ) -> Result<Option<Vec<String>>> {
        let row = sqlx::query(
            "SELECT keywords_json FROM email_keyword_baseline
             WHERE owner = ?1 AND collection_id = ?2 AND email_id = ?3",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(email_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let Some(r) = row else {
            return Ok(None);
        };
        // A decode failure is a READ ERROR, not a missing row: the caller must
        // not mistake it for "no baseline yet" (which would record the current
        // keywords as a fresh capture and swallow a flag change).
        let s: String = r
            .try_get(0)
            .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
        serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))
    }

    /// Batched [`Storage::get_email_keyword`]: the baseline rows for a whole
    /// page of ids in one collection.
    ///
    /// The EAS/EWS flag scan walks `KEYWORD_SCAN_PAGE` ids per delta, so the
    /// per-id form cost one query per message. This reads them in chunks of
    /// [`KEYWORD_BASELINE_QUERY_CHUNK`] (well under SQLite's bound-variable
    /// limit).
    ///
    /// Semantics are the single-row form's, per id: an id with no row is
    /// ABSENT from the map (not an error — the caller treats "absent" as "no
    /// baseline yet"), while a decode failure fails the WHOLE batch so the
    /// caller holds its scan position instead of mistaking a read error for a
    /// missing baseline.
    pub async fn get_email_keywords(
        &self,
        owner: &str,
        collection_id: &str,
        email_ids: &[String],
    ) -> Result<HashMap<String, Vec<String>>> {
        let mut out = HashMap::with_capacity(email_ids.len());
        for chunk in email_ids.chunks(KEYWORD_BASELINE_QUERY_CHUNK) {
            let mut qb = sqlx::QueryBuilder::new(
                "SELECT email_id, keywords_json FROM email_keyword_baseline \
                 WHERE owner = ",
            );
            qb.push_bind(owner);
            qb.push(" AND collection_id = ");
            qb.push_bind(collection_id);
            // A plain `IN (?, ?, …)` list. `QueryBuilder::push_tuples` would
            // emit `((?), (?), …)` — a one-column ROW VALUE, which SQLite
            // rejects with "row value misused" when compared against a scalar
            // column (verified on the bundled SQLite 3.46.0), so the bind list
            // is built with `separated` instead.
            qb.push(" AND email_id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(id.as_str());
            }
            sep.push_unseparated(")");
            let rows = qb
                .build()
                .fetch_all(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
            for r in rows {
                let id: String = r
                    .try_get(0)
                    .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
                let s: String = r
                    .try_get(1)
                    .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
                let keywords: Vec<String> = serde_json::from_str(&s)
                    .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
                out.insert(id, keywords);
            }
        }
        Ok(out)
    }

    /// Whether a message has a recorded baseline row in a collection's flag
    /// baseline. Used by the EWS email delta to decide whether an overlap id (in
    /// both the `added` and `removed` lists) is a message the client already
    /// holds in this folder (a reorder → `Update`) or one newly arrived here (a
    /// `Create`). A row exists for every message the folder has delivered, so
    /// its presence is the per-folder membership test.
    pub async fn has_email_keyword(
        &self,
        owner: &str,
        collection_id: &str,
        email_id: &str,
    ) -> Result<bool> {
        let row = sqlx::query(
            "SELECT 1 FROM email_keyword_baseline
             WHERE owner = ?1 AND collection_id = ?2 AND email_id = ?3",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(email_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.is_some())
    }

    /// Record that a message's membership in a collection's mailbox has been
    /// DELIVERED to the client (a `Create`/`<Add>`). Distinct from the keyword
    /// baseline: an observed-only message (a scan or baseline-capture row) is NOT
    /// delivered. The EAS/EWS overlap decision consults this ledger so a newly
    /// arriving message is classified as a `Create`, not an `Update`.
    pub async fn record_email_delivered_membership(
        &self,
        owner: &str,
        collection_id: &str,
        email_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO email_delivered_membership (owner, collection_id, email_id)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(owner, collection_id, email_id) DO UPDATE
             SET updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(email_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Whether a message's membership in a collection's mailbox has been
    /// DELIVERED to the client. Used by the EWS email delta's overlap decision:
    /// a delivered id is an in-place `Update`, an undelivered one is a `Create`.
    pub async fn has_email_delivered_membership(
        &self,
        owner: &str,
        collection_id: &str,
        email_id: &str,
    ) -> Result<bool> {
        let row = sqlx::query(
            "SELECT 1 FROM email_delivered_membership
             WHERE owner = ?1 AND collection_id = ?2 AND email_id = ?3",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(email_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.is_some())
    }

    /// List every email id this collection has DELIVERED to the client, used by
    /// the EAS email delta's overlap decision: an id in both `created` and
    /// `destroyed` from `Email/queryChanges` is an in-place `<Change>` only if
    /// this collection previously delivered it; otherwise it is a new arrival
    /// (`<Add>`) — a message moved *in* from another folder can match both
    /// lists without ever having been delivered here.
    pub async fn list_email_delivered_membership(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<HashSet<String>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT email_id FROM email_delivered_membership
             WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows.into_iter().collect())
    }

    /// Drop every delivered-membership row for a collection. Called at the
    /// START of a FRESH EWS email prime: the client is told to forget the whole
    /// folder, so the ledger (which records what the client currently holds) is
    /// reset before the prime re-records its delivered set. A row left over from
    /// a prior stream would otherwise misclassify a later re-entry of that id as
    /// an in-place `Update` rather than a `Create`.
    pub async fn clear_email_delivered_membership(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM email_delivered_membership
             WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the mailbox keyword baseline for an email collection. `None` when
    /// no baseline has been captured yet (the next delta captures one without
    /// reporting updates).
    ///
    /// Test-only: production code reads a single message's keywords via
    /// `get_email_keyword` (the bounded scan never needs the whole baseline as
    /// one JSON document). A malformed row is surfaced as a READ ERROR, matching
    /// `get_email_keyword`, so it can never be mistaken for an empty keyword set.
    #[cfg(test)]
    pub async fn get_email_keyword_baseline(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<Option<String>> {
        let rows = sqlx::query(
            "SELECT email_id, keywords_json FROM email_keyword_baseline
             WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        if rows.is_empty() {
            return Ok(None);
        }
        let mut map: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for r in rows {
            let id: String = r
                .try_get(0)
                .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
            let json: String = r
                .try_get(1)
                .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
            let keywords: Vec<String> = serde_json::from_str(&json)
                .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
            map.insert(id, keywords);
        }
        serde_json::to_string(&map)
            .map(Some)
            .map_err(|e| GatewayError::Storage(format!("serialize baseline: {e}")))
    }

    /// Replace a collection's entire flag baseline with `baseline_json` (a JSON
    /// map of email id to sorted keyword list) in one transaction. Used to
    /// capture the baseline after a full mailbox sweep; the incremental
    /// `upsert_email_keyword` / `delete_email_keyword` forms are used by the
    /// bounded per-delta scan.
    pub async fn set_email_keyword_baseline(
        &self,
        owner: &str,
        collection_id: &str,
        baseline_json: &str,
    ) -> Result<()> {
        // A malformed payload must FAIL before the transaction: treating it as
        // an empty map would delete the collection's real baseline and report
        // success, so the next flag scan would see every tracked message as a
        // first observation and swallow its changes. `{}` remains the explicit
        // way to clear the baseline.
        let map: std::collections::BTreeMap<String, Vec<String>> =
            serde_json::from_str(baseline_json)
                .map_err(|e| GatewayError::Storage(format!("Decode error: {}", e)))?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        sqlx::query("DELETE FROM email_keyword_baseline WHERE owner = ?1 AND collection_id = ?2")
            .bind(owner)
            .bind(collection_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        for (id, keywords) in map {
            let json = serde_json::to_string(&keywords)
                .map_err(|e| GatewayError::Storage(format!("serialize keywords: {e}")))?;
            sqlx::query(
                "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .bind(owner)
            .bind(collection_id)
            .bind(&id)
            .bind(json)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the rotating scan position for a collection's bounded flag scan.
    /// `0` when none has been stored (a fresh sweep starts at the top).
    pub async fn get_email_keyword_scan_position(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<u64> {
        let row = sqlx::query(
            "SELECT position FROM email_keyword_scan WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| r.get::<i64, _>(0).max(0) as u64).unwrap_or(0))
    }

    /// Store the rotating scan position for a collection's bounded flag scan.
    pub async fn set_email_keyword_scan_position(
        &self,
        owner: &str,
        collection_id: &str,
        position: u64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO email_keyword_scan (owner, collection_id, position)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET position = ?3, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(position as i64)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Persist the gateway-local (Tasks/Notes) initial-sync keyset cursor:
    /// `last_key` is the highest server_id already delivered in server_id
    /// ASC order, and `base_seq` is the change-journal head captured when
    /// the SyncKey "0" window started (MS-ASCMD §2.2.3.199 windowing).
    ///
    /// `base_seq` anchors the journal watermark of every continuation
    /// window: mutations recorded while the initial sync paginates stay
    /// above it and are re-delivered by the first delta after the cursor
    /// drains, instead of being consumed (and pruned) unseen.
    pub async fn set_local_sync_cursor(
        &self,
        owner: &str,
        collection_id: &str,
        last_key: &str,
        base_seq: i64,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO local_sync_cursor (owner, collection_id, last_key, base_seq)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, collection_id) DO UPDATE
             SET last_key = ?3, base_seq = ?4, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(last_key)
        .bind(base_seq)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the gateway-local (Tasks/Notes) initial-sync keyset cursor for a
    /// collection, if a windowed initial sync is still in progress.
    /// Returns `(last_key, base_seq)`.
    pub async fn get_local_sync_cursor(
        &self,
        owner: &str,
        collection_id: &str,
    ) -> Result<Option<(String, i64)>> {
        let row = sqlx::query(
            "SELECT last_key, base_seq FROM local_sync_cursor WHERE owner = ?1 AND collection_id = ?2",
        )
        .bind(owner)
        .bind(collection_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| (r.get(0), r.get(1))))
    }

    /// Persist the exact EWS email delta response rendered for an incoming
    /// `SyncState`, so a retry that echoes that same cursor replays it byte for
    /// byte. The delta's in-place flag updates come from a rotating keyword scan
    /// whose baseline advances as the response is built; if the HTTP response is
    /// lost, a retry from the same cursor would find the feed quiet and the scan
    /// clean, and the flag `<t:Update>` would be lost. Replaying the stored
    /// `<Changes>` keeps it deliverable. One row per (owner, folder): a new
    /// incoming cursor REPLACES the previous entry.
    pub async fn set_ews_delta_replay(
        &self,
        owner: &str,
        folder_id: &str,
        incoming_state: &str,
        new_state: &str,
        changes_xml: &str,
        includes_last: bool,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO ews_delta_replay (user_email, folder_id, incoming_state, new_state, changes_xml, includes_last)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(user_email, folder_id) DO UPDATE
             SET incoming_state = ?3, new_state = ?4, changes_xml = ?5, includes_last = ?6, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(incoming_state)
        .bind(new_state)
        .bind(changes_xml)
        .bind(if includes_last { 1i64 } else { 0i64 })
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the cached EWS email delta response for a given incoming `SyncState`.
    /// `None` when the client has moved on (the stored cursor differs) or no
    /// response has been cached. Returns `(new_state, changes_xml, includes_last)`.
    pub async fn get_ews_delta_replay(
        &self,
        owner: &str,
        folder_id: &str,
        incoming_state: &str,
    ) -> Result<Option<(String, String, bool)>> {
        let row = sqlx::query(
            "SELECT new_state, changes_xml, includes_last FROM ews_delta_replay
             WHERE user_email = ?1 AND folder_id = ?2 AND incoming_state = ?3",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(incoming_state)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| {
            (
                r.get::<String, _>(0),
                r.get::<String, _>(1),
                r.get::<i64, _>(2) != 0,
            )
        }))
    }

    /// Drop the cached EWS email delta response (an initial/forced prime, or a
    /// stale cursor the backend can no longer compute).
    pub async fn clear_ews_delta_replay(&self, owner: &str, folder_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM ews_delta_replay WHERE user_email = ?1 AND folder_id = ?2")
            .bind(owner)
            .bind(folder_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Drop the gateway-local (Tasks/Notes) initial-sync keyset cursor IFF it
    /// still holds `expected_last_key` and `expected_base_seq`.
    ///
    /// The stale-watermark guard clears a cursor to abandon an in-flight
    /// windowed prime, but the guard reads the cursor before deciding and the
    /// clear happens after — a concurrent `SyncKey 0` prime can persist a
    /// fresh cursor in between. Deleting unconditionally would then erase that
    /// new cursor, and the prime's `MoreAvailable` continuation would fall into
    /// delta sync and skip the items not yet sent. Matching the observed
    /// values makes the clear a compare-and-set: a changed cursor (a different
    /// prime or a new window position) is left intact.
    pub async fn clear_local_sync_cursor_if(
        &self,
        owner: &str,
        collection_id: &str,
        expected_last_key: &str,
        expected_base_seq: i64,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM local_sync_cursor WHERE owner = ?1 AND collection_id = ?2 \
             AND last_key = ?3 AND base_seq = ?4",
        )
        .bind(owner)
        .bind(collection_id)
        .bind(expected_last_key)
        .bind(expected_base_seq)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Drop the gateway-local (Tasks/Notes) initial-sync keyset cursor once
    /// the live set has been fully delivered.
    pub async fn clear_local_sync_cursor(&self, owner: &str, collection_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM local_sync_cursor WHERE owner = ?1 AND collection_id = ?2")
            .bind(owner)
            .bind(collection_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Live Tasks (`resource_href = 'task'`) in stable server_id ASC order,
    /// strictly after `after_server_id` (keyset pagination for windowed
    /// initial sync, MS-ASCMD §2.2.3.199). `None` delivers from the start.
    ///
    /// `limit` bounds the fetch so a continuation window never loads the
    /// whole remaining set; the caller asks for `window + 1` rows and uses
    /// the extra row only to decide `<MoreAvailable/>`.
    pub async fn list_tasks_after(
        &self,
        owner: &str,
        after_server_id: Option<&str>,
        limit: u64,
    ) -> Result<Vec<TaskRow>> {
        match after_server_id {
            Some(after) => {
                sqlx::query_as::<_, TaskRow>(
                    "SELECT id, owner, server_id, subject, importance, sensitivity, start_date, due_date, \
                     utc_start_date, utc_due_date, complete, date_completed, reminder_set, reminder_time, \
                     categories, body, caldav_href, etag, uid, updated_at FROM task_map \
                     WHERE owner = ?1 AND server_id > ?2 ORDER BY server_id ASC LIMIT ?3",
                )
                .bind(owner)
                .bind(after)
                .bind(limit as i64)
                .fetch_all(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
            }
            None => {
                sqlx::query_as::<_, TaskRow>(
                    "SELECT id, owner, server_id, subject, importance, sensitivity, start_date, due_date, \
                     utc_start_date, utc_due_date, complete, date_completed, reminder_set, reminder_time, \
                     categories, body, caldav_href, etag, uid, updated_at FROM task_map \
                     WHERE owner = ?1 ORDER BY server_id ASC LIMIT ?2",
                )
                .bind(owner)
                .bind(limit as i64)
                .fetch_all(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
            }
        }
    }

    /// Live Notes (`resource_href = 'note'`) in stable server_id ASC order,
    /// strictly after `after_server_id` (keyset pagination for windowed
    /// initial sync, MS-ASCMD §2.2.3.199). `None` delivers from the start.
    ///
    /// `limit` bounds the fetch so a continuation window never loads the
    /// whole remaining set; the caller asks for `window + 1` rows and uses
    /// the extra row only to decide `<MoreAvailable/>`.
    pub async fn list_notes_after(
        &self,
        owner: &str,
        after_server_id: Option<&str>,
        limit: u64,
    ) -> Result<Vec<NoteRow>> {
        match after_server_id {
            Some(after) => {
                sqlx::query_as::<_, NoteRow>(
                    "SELECT id, owner, server_id, subject, message_class, body, categories, last_modified_date, \
                     caldav_href, etag, uid, updated_at \
                     FROM note_map WHERE owner = ?1 AND server_id > ?2 ORDER BY server_id ASC LIMIT ?3",
                )
                .bind(owner)
                .bind(after)
                .bind(limit as i64)
                .fetch_all(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
            }
            None => {
                sqlx::query_as::<_, NoteRow>(
                    "SELECT id, owner, server_id, subject, message_class, body, categories, last_modified_date, \
                     caldav_href, etag, uid, updated_at \
                     FROM note_map WHERE owner = ?1 ORDER BY server_id ASC LIMIT ?2",
                )
                .bind(owner)
                .bind(limit as i64)
                .fetch_all(self.pool.as_ref())
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
            }
        }
    }

    /// Change-journal rows for one gateway-local content class
    /// (`resource_href = 'task'` or `'note'`) with `id > since`, in journal
    /// id ASC order — the resumable delta source for Tasks/Notes Sync
    /// (MS-ASCMD §2.2.3.199). Rows above the owner's minimum watermark are
    /// never pruned, so resuming from a stored `seq:<id>` token cannot miss
    /// anything.
    pub async fn list_local_content_changes_since_seq(
        &self,
        owner: &str,
        resource_href: &str,
        since: i64,
    ) -> Result<Vec<JournalRow>> {
        sqlx::query_as::<_, JournalRow>(
            "SELECT id, server_id, op, resource_href, NULL AS folder_type FROM change_journal \
             WHERE owner = ?1 AND id > ?2 AND resource_href = ?3 ORDER BY id ASC",
        )
        .bind(owner)
        .bind(since)
        .bind(resource_href)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn get_ews_sync_state(&self, owner: &str, folder_id: &str) -> Result<Option<String>> {
        let row = sqlx::query(
            "SELECT sync_state FROM ews_sync_state WHERE user_email = ?1 AND folder_id = ?2",
        )
        .bind(owner)
        .bind(folder_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(row.map(|r| r.get(0)))
    }

    pub async fn get_ews_item_by_server_id(
        &self,
        owner: &str,
        server_id: &str,
    ) -> Result<Option<EwsItemRow>> {
        sqlx::query_as::<_, EwsItemRow>(
            "SELECT server_id, caldav_href, resource_href, uid, etag, updated_at FROM item_map WHERE owner = ?1 AND server_id = ?2"
        )
        .bind(owner)
        .bind(server_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// Look up the most recently updated `item_map` row matching a calendar
    /// event's iCal UID.
    ///
    /// The same event is exposed via CalDAV (href-derived `server_id`) and JMAP
    /// (`jmap:`-derived `server_id`). This lookup lets the JMAP read path reuse
    /// the `server_id` already issued under CalDAV, so flipping the calendar
    /// backend does not present existing clients with the same event under a
    /// new Exchange ID.
    pub async fn get_ews_item_by_uid(&self, owner: &str, uid: &str) -> Result<Option<EwsItemRow>> {
        sqlx::query_as::<_, EwsItemRow>(
            "SELECT server_id, caldav_href, resource_href, uid, etag, updated_at FROM item_map WHERE owner = ?1 AND uid = ?2 ORDER BY updated_at DESC, server_id ASC LIMIT 1"
        )
        .bind(owner)
        .bind(uid)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn verify_item_owner(&self, owner: &str, server_id: &str) -> Result<bool> {
        let row = sqlx::query("SELECT 1 FROM item_map WHERE owner = ?1 AND server_id = ?2 LIMIT 1")
            .bind(owner)
            .bind(server_id)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.is_some())
    }

    pub async fn get_item_owner(&self, server_id: &str) -> Result<Option<String>> {
        let row = sqlx::query("SELECT owner FROM item_map WHERE server_id = ?1")
            .bind(server_id)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row.map(|r| r.get(0)))
    }

    /// Record a reminder action ([MS-OXWSMTGS] §3.1.4.7.4.1) for one reminder
    /// occurrence. `snooze_until` `None` = dismissed; `Some(instant)` = the
    /// reminder re-surfaces at that instant.
    pub async fn set_reminder_state(
        &self,
        owner: &str,
        item_server_id: &str,
        occurrence: &str,
        snooze_until: Option<&str>,
    ) -> Result<()> {
        self.set_reminder_states(
            owner,
            &[(
                item_server_id.to_string(),
                occurrence.to_string(),
                snooze_until.map(str::to_string),
            )],
        )
        .await
    }

    /// Record several reminder actions ATOMICALLY (`(item, occurrence, snooze)`),
    /// each `snooze_until = None` meaning dismissed for that occurrence.
    ///
    /// A multi-action `PerformReminderAction` must be all-or-nothing: committing
    /// half a batch and then failing tells the client nothing was applied while
    /// the first actions already are.
    pub async fn set_reminder_states(
        &self,
        owner: &str,
        states: &[(String, String, Option<String>)],
    ) -> Result<()> {
        if states.is_empty() {
            return Ok(());
        }
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        for (item_server_id, occurrence, snooze_until) in states {
            sqlx::query(
                "INSERT INTO reminder_state (owner, item_server_id, occurrence, snooze_until, updated_at)
                 VALUES (?, ?, ?, ?, CURRENT_TIMESTAMP)
                 ON CONFLICT(owner, item_server_id, occurrence)
                 DO UPDATE SET snooze_until = excluded.snooze_until, updated_at = CURRENT_TIMESTAMP",
            )
            .bind(owner)
            .bind(item_server_id)
            .bind(occurrence)
            .bind(snooze_until.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        }
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Every recorded reminder action for an owner, as
    /// `(item_server_id, occurrence, snooze_until)` triples. Reminders are a
    /// bounded set (one row per dismissed occurrence) and GetReminders already
    /// re-reads the whole calendar, so filtering happens in the caller.
    pub async fn list_reminder_state(
        &self,
        owner: &str,
    ) -> Result<Vec<(String, String, Option<String>)>> {
        let rows = sqlx::query(
            "SELECT item_server_id, occurrence, snooze_until FROM reminder_state WHERE owner = ?",
        )
        .bind(owner)
        .fetch_all(self.pool())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<String, _>(0),
                    r.get::<String, _>(1),
                    r.get::<Option<String>, _>(2),
                )
            })
            .collect())
    }

    pub async fn set_ews_sync_state(
        &self,
        owner: &str,
        folder_id: &str,
        sync_state: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO ews_sync_state (user_email, folder_id, sync_state) VALUES (?1, ?2, ?3)
             ON CONFLICT(user_email, folder_id) DO UPDATE SET sync_state = ?3",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(sync_state)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Commit an EWS email delta's new `SyncState`, the delivered-membership
    /// flag-baseline seeds for the Create/Update items it rendered, and the
    /// delivered-membership records/prunes for its Create/Delete items, in ONE
    /// transaction. The seeds MUST advance together with the state: a seed
    /// persisted while the state write failed would make the retry (from the
    /// OLD state, re-offering the same ids) classify a never-delivered message
    /// as already held and emit an `Update` for an item the client never
    /// received. `seeds` is `(email_id, sorted_active_keywords)`. `delivered`
    /// are the ids rendered as `Create` (the client now holds them); `departed`
    /// are the ids rendered as `Delete` (the client no longer holds them, so
    /// their delivered-membership rows are pruned — a retained row would make a
    /// later re-arrival of that id look like an in-place `Update`).
    pub async fn set_ews_sync_state_with_seeds(
        &self,
        owner: &str,
        folder_id: &str,
        sync_state: &str,
        seeds: &[(String, Vec<String>)],
        delivered: &[String],
        departed: &[String],
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        sqlx::query(
            "INSERT INTO ews_sync_state (user_email, folder_id, sync_state) VALUES (?1, ?2, ?3)
             ON CONFLICT(user_email, folder_id) DO UPDATE SET sync_state = ?3",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(sync_state)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        for (email_id, keywords) in seeds {
            let json = serde_json::to_string(keywords)
                .map_err(|e| GatewayError::Storage(format!("serialize keywords: {e}")))?;
            sqlx::query(
                "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(owner, collection_id, email_id) DO UPDATE
                 SET keywords_json = ?4",
            )
            .bind(owner)
            .bind(folder_id)
            .bind(email_id)
            .bind(json)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        // Record DELIVERED membership for every message this response rendered a
        // Create for, in the SAME transaction as the state it was delivered
        // under. Distinct from the keyword baseline (which the scan also writes
        // for merely-observed messages): the next delta's overlap decision reads
        // THIS ledger, so an item the client never received a Create for is
        // classified as a new Create, not an Update.
        for email_id in delivered {
            sqlx::query(
                "INSERT INTO email_delivered_membership (owner, collection_id, email_id)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(owner, collection_id, email_id) DO UPDATE
                 SET updated_at = CURRENT_TIMESTAMP",
            )
            .bind(owner)
            .bind(folder_id)
            .bind(email_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        // Prune delivered membership for every id this response rendered as a
        // `Delete`: the client no longer holds it, so its ledger row must go in
        // the SAME transaction as the state it left under. A retained row would
        // make a later re-arrival of that id look like an in-place `Update`
        // (the overlap decision reads this ledger) instead of a `Create`.
        for email_id in departed {
            sqlx::query(
                "DELETE FROM email_delivered_membership
                 WHERE owner = ?1 AND collection_id = ?2 AND email_id = ?3",
            )
            .bind(owner)
            .bind(folder_id)
            .bind(email_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    pub async fn upsert_calendar_exception(
        &self,
        owner: &str,
        parent_server_id: &str,
        exception_start: &str,
        server_id: Option<&str>,
        is_deleted: bool,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO calendar_exceptions (owner, parent_server_id, exception_start, server_id, is_deleted) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(owner, parent_server_id, exception_start) DO UPDATE SET server_id = ?4, is_deleted = ?5"
        )
        .bind(owner)
        .bind(parent_server_id)
        .bind(exception_start)
        .bind(server_id)
        .bind(is_deleted as i32)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_calendar_exceptions(
        &self,
        owner: &str,
        parent_server_id: &str,
    ) -> Result<Vec<CalendarExceptionRow>> {
        sqlx::query_as::<_, CalendarExceptionRow>(
            "SELECT parent_server_id, exception_start, server_id, is_deleted, created_at FROM calendar_exceptions WHERE owner = ?1 AND parent_server_id = ?2"
        )
        .bind(owner)
        .bind(parent_server_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn get_calendar_exception(
        &self,
        owner: &str,
        parent_server_id: &str,
        exception_start: &str,
    ) -> Result<Option<CalendarExceptionRow>> {
        sqlx::query_as::<_, CalendarExceptionRow>(
            "SELECT parent_server_id, exception_start, server_id, is_deleted, created_at FROM calendar_exceptions WHERE owner = ?1 AND parent_server_id = ?2 AND exception_start = ?3"
        )
        .bind(owner)
        .bind(parent_server_id)
        .bind(exception_start)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn delete_calendar_exception(
        &self,
        owner: &str,
        parent_server_id: &str,
        exception_start: &str,
    ) -> Result<()> {
        sqlx::query("DELETE FROM calendar_exceptions WHERE owner = ?1 AND parent_server_id = ?2 AND exception_start = ?3")
            .bind(owner)
            .bind(parent_server_id)
            .bind(exception_start)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn record_meeting_response(
        &self,
        owner: &str,
        request_id: &str,
        calendar_id: &str,
        user_response: i32,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO meeting_response (owner, request_id, calendar_id, user_response) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, request_id) DO UPDATE SET calendar_id = ?3, user_response = ?4"
        )
        .bind(owner)
        .bind(request_id)
        .bind(calendar_id)
        .bind(user_response)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_meeting_response(
        &self,
        owner: &str,
        request_id: &str,
    ) -> Result<Option<MeetingResponseRow>> {
        sqlx::query_as::<_, MeetingResponseRow>(
            "SELECT request_id, calendar_id, user_response, created_at FROM meeting_response WHERE owner = ?1 AND request_id = ?2"
        )
        .bind(owner)
        .bind(request_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// Record the attendee's delivered iTIP response for one (uid, instance).
    ///
    /// This is the duplicate-RSVP idempotence store: `instance_key` is empty
    /// for a whole-series response and the UTC RECURRENCE-ID string for a
    /// single-instance response. See `sqlite_schema.sql` (`meeting_rsvp`).
    pub async fn upsert_meeting_rsvp(&self, record: &MeetingRsvpRecord<'_>) -> Result<()> {
        sqlx::query(
            "INSERT INTO meeting_rsvp (owner, uid, instance_key, decision, sequence, message_id, calendar_server_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(owner, uid, instance_key) DO UPDATE SET
                decision = ?4,
                sequence = ?5,
                message_id = ?6,
                calendar_server_id = ?7,
                responded_at = CURRENT_TIMESTAMP",
        )
        .bind(record.owner)
        .bind(record.uid)
        .bind(record.instance_key)
        .bind(record.decision)
        .bind(record.sequence)
        .bind(record.message_id)
        .bind(record.calendar_server_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the attendee's last delivered iTIP response for one (uid,
    /// instance), if any.
    pub async fn get_meeting_rsvp(
        &self,
        owner: &str,
        uid: &str,
        instance_key: &str,
    ) -> Result<Option<MeetingRsvpRow>> {
        sqlx::query_as::<_, MeetingRsvpRow>(
            "SELECT uid, instance_key, decision, sequence, message_id, calendar_server_id, responded_at
             FROM meeting_rsvp WHERE owner = ?1 AND uid = ?2 AND instance_key = ?3",
        )
        .bind(owner)
        .bind(uid)
        .bind(instance_key)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn upsert_meeting_state(&self, params: &MeetingStateParams<'_>) -> Result<()> {
        sqlx::query(
            "INSERT INTO meeting_state (uid, owner, sequence, state, state_flags, is_organizer, organizer_email, organizer_name, subject, location, start_time, end_time, timezone)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(owner, uid) DO UPDATE SET
             sequence = ?3, state = ?4, state_flags = ?5, is_organizer = ?6, organizer_email = ?7, organizer_name = ?8,
             subject = ?9, location = ?10, start_time = ?11, end_time = ?12, timezone = ?13,
             last_sequence_time = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(params.uid)
        .bind(params.owner)
        .bind(params.sequence)
        .bind(params.state)
        .bind(params.state_flags)
        .bind(params.is_organizer as i32)
        .bind(params.organizer_email)
        .bind(params.organizer_name)
        .bind(params.subject)
        .bind(params.location)
        .bind(params.start_time)
        .bind(params.end_time)
        .bind(params.timezone)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_meeting_state(
        &self,
        owner: &str,
        uid: &str,
    ) -> Result<Option<MeetingStateRow>> {
        sqlx::query_as::<_, MeetingStateRow>(
            "SELECT uid, owner, sequence, state, state_flags, is_organizer, organizer_email, organizer_name, subject, location, start_time, end_time, timezone, created_at, updated_at, last_sequence_time
             FROM meeting_state WHERE owner = ?1 AND uid = ?2"
        )
        .bind(owner)
        .bind(uid)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn delete_meeting_state(&self, owner: &str, uid: &str) -> Result<()> {
        sqlx::query("DELETE FROM meeting_state WHERE owner = ?1 AND uid = ?2")
            .bind(owner)
            .bind(uid)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn upsert_meeting_attendee(&self, params: &MeetingAttendeeParams<'_>) -> Result<()> {
        sqlx::query(
            "INSERT INTO meeting_attendee (meeting_uid, owner, email, name, status, role, response_time, proposed_start, proposed_end, sequence)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(owner, meeting_uid, email) DO UPDATE SET
             name = ?4, status = ?5, role = ?6, response_time = ?7, proposed_start = ?8, proposed_end = ?9, sequence = ?10, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(params.meeting_uid)
        .bind(params.owner)
        .bind(params.email)
        .bind(params.name)
        .bind(params.status)
        .bind(params.role)
        .bind(params.response_time)
        .bind(params.proposed_start)
        .bind(params.proposed_end)
        .bind(params.sequence)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_meeting_attendees(
        &self,
        owner: &str,
        meeting_uid: &str,
    ) -> Result<Vec<MeetingAttendeeRow>> {
        sqlx::query_as::<_, MeetingAttendeeRow>(
            "SELECT meeting_uid, owner, email, name, status, role, response_time, proposed_start, proposed_end, sequence, created_at, updated_at
             FROM meeting_attendee WHERE owner = ?1 AND meeting_uid = ?2 ORDER BY email ASC"
        )
        .bind(owner)
        .bind(meeting_uid)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn delete_meeting_attendee(
        &self,
        owner: &str,
        meeting_uid: &str,
        email: &str,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM meeting_attendee WHERE owner = ?1 AND meeting_uid = ?2 AND email = ?3",
        )
        .bind(owner)
        .bind(meeting_uid)
        .bind(email)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn delete_meeting_attendees(&self, owner: &str, meeting_uid: &str) -> Result<()> {
        sqlx::query("DELETE FROM meeting_attendee WHERE owner = ?1 AND meeting_uid = ?2")
            .bind(owner)
            .bind(meeting_uid)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn enqueue_scheduling(
        &self,
        owner: &str,
        meeting_uid: &str,
        operation: &str,
        sequence: u32,
        ical_data: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO meeting_scheduling_queue (meeting_uid, owner, operation, sequence, ical_data, status, attempts) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0)"
        )
        .bind(meeting_uid)
        .bind(owner)
        .bind(operation)
        .bind(sequence)
        .bind(ical_data)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_pending_scheduling(
        &self,
        owner: &str,
        limit: i64,
    ) -> Result<Vec<SchedulingQueueRow>> {
        sqlx::query_as::<_, SchedulingQueueRow>(
            "SELECT id, meeting_uid, owner, operation, sequence, ical_data, status, attempts, last_attempt, error_message, created_at, processed_at
             FROM meeting_scheduling_queue WHERE owner = ?1 AND status = 'pending' ORDER BY id ASC LIMIT ?2"
        )
        .bind(owner)
        .bind(limit.min(100))
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn mark_scheduling_processed(
        &self,
        id: i64,
        status: &str,
        error_message: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE meeting_scheduling_queue SET status = ?1, error_message = ?2, attempts = attempts + 1, last_attempt = CURRENT_TIMESTAMP, processed_at = CURRENT_TIMESTAMP WHERE id = ?3"
        )
        .bind(status)
        .bind(error_message)
        .bind(id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_meetings_by_time_range(
        &self,
        owner: &str,
        start: &str,
        end: &str,
    ) -> Result<Vec<MeetingStateRow>> {
        sqlx::query_as::<_, MeetingStateRow>(
            "SELECT uid, owner, sequence, state, state_flags, is_organizer, organizer_email, organizer_name, subject, location, start_time, end_time, timezone, created_at, updated_at, last_sequence_time
             FROM meeting_state WHERE owner = ?1 AND start_time >= ?2 AND end_time <= ?3 ORDER BY start_time ASC"
        )
        .bind(owner)
        .bind(start)
        .bind(end)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    pub async fn upsert_calendar_attachment(
        &self,
        attachment: &crate::attachment::AttachmentRecord,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO calendar_attachment (id, parent_item_server_id, owner, name, content_type, content_size, content_base64, is_inline, content_id, content_location, attachment_type, last_modified_time)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(id) DO UPDATE SET
             parent_item_server_id = ?2, name = ?4, content_type = ?5, content_size = ?6, content_base64 = ?7, is_inline = ?8,
             content_id = ?9, content_location = ?10, attachment_type = ?11, last_modified_time = ?12, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(&attachment.id)
        .bind(&attachment.parent_item_server_id)
        .bind(&attachment.owner)
        .bind(&attachment.name)
        .bind(&attachment.content_type)
        .bind(attachment.content_size)
        .bind(&attachment.content_base64)
        .bind(attachment.is_inline as i32)
        .bind(&attachment.content_id)
        .bind(&attachment.content_location)
        .bind(attachment.attachment_type.as_str())
        .bind(&attachment.last_modified_time)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_calendar_attachment(
        &self,
        owner: &str,
        attachment_id: &str,
    ) -> Result<Option<crate::attachment::AttachmentRecord>> {
        let row = sqlx::query(
            "SELECT id, parent_item_server_id, owner, name, content_type, content_size, content_base64, is_inline, content_id, content_location, attachment_type, last_modified_time, created_at, updated_at
             FROM calendar_attachment WHERE owner = ?1 AND id = ?2"
        )
        .bind(owner)
        .bind(attachment_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(row.map(|r| crate::attachment::AttachmentRecord {
            id: r.get(0),
            parent_item_server_id: r.get(1),
            owner: r.get(2),
            name: r.get(3),
            content_type: r.get(4),
            content_size: r.get(5),
            content_base64: r.get(6),
            is_inline: r.get::<i32, _>(7) != 0,
            content_id: r.get(8),
            content_location: r.get(9),
            attachment_type: r
                .get::<Option<String>, _>(10)
                .map(|s| crate::attachment::AttachmentType::from(s.as_str()))
                .unwrap_or_default(),
            last_modified_time: r.get(11),
            created_at: r.get(12),
            updated_at: r.get(13),
        }))
    }

    pub async fn get_calendar_attachments_for_item(
        &self,
        owner: &str,
        parent_item_server_id: &str,
    ) -> Result<Vec<crate::attachment::AttachmentRecord>> {
        let rows = sqlx::query(
            "SELECT id, parent_item_server_id, owner, name, content_type, content_size, content_base64, is_inline, content_id, content_location, attachment_type, last_modified_time, created_at, updated_at
             FROM calendar_attachment WHERE owner = ?1 AND parent_item_server_id = ?2"
        )
        .bind(owner)
        .bind(parent_item_server_id)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| crate::attachment::AttachmentRecord {
                id: r.get(0),
                parent_item_server_id: r.get(1),
                owner: r.get(2),
                name: r.get(3),
                content_type: r.get(4),
                content_size: r.get(5),
                content_base64: r.get(6),
                is_inline: r.get::<i32, _>(7) != 0,
                content_id: r.get(8),
                content_location: r.get(9),
                attachment_type: r
                    .get::<Option<String>, _>(10)
                    .map(|s| crate::attachment::AttachmentType::from(s.as_str()))
                    .unwrap_or_default(),
                last_modified_time: r.get(11),
                created_at: r.get(12),
                updated_at: r.get(13),
            })
            .collect())
    }

    pub async fn delete_calendar_attachment(&self, owner: &str, attachment_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM calendar_attachment WHERE owner = ?1 AND id = ?2")
            .bind(owner)
            .bind(attachment_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn upsert_room_list(&self, room_list: &crate::room::RoomListRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO room_list (id, email, name) VALUES (?1, ?2, ?3)
             ON CONFLICT(email) DO UPDATE SET name = ?3, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(&room_list.id)
        .bind(&room_list.email)
        .bind(&room_list.name)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_room_lists(&self, _owner: &str) -> Result<Vec<crate::room::RoomListRecord>> {
        let rows = sqlx::query(
            "SELECT id, email, name, created_at, updated_at FROM room_list ORDER BY name ASC",
        )
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| crate::room::RoomListRecord {
                id: r.get(0),
                email: r.get(1),
                name: r.get(2),
                created_at: r.get(3),
                updated_at: r.get(4),
            })
            .collect())
    }

    pub async fn delete_room_list(&self, _owner: &str, email: &str) -> Result<()> {
        sqlx::query("DELETE FROM room_list WHERE email = ?1")
            .bind(email)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_all_rooms(&self, _owner: &str) -> Result<Vec<crate::room::RoomRecord>> {
        let rows = sqlx::query("SELECT id, room_list_email, email, name, capacity, is_available, created_at, updated_at FROM room ORDER BY name ASC")
            .fetch_all(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| crate::room::RoomRecord {
                id: r.get(0),
                room_list_email: r.get(1),
                email: r.get(2),
                name: r.get(3),
                capacity: r.get(4),
                is_available: r.get::<i32, _>(5) != 0,
                created_at: r.get(6),
                updated_at: r.get(7),
            })
            .collect())
    }

    pub async fn delete_room(&self, _owner: &str, email: &str) -> Result<()> {
        sqlx::query("DELETE FROM room WHERE email = ?1")
            .bind(email)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn upsert_room(&self, room: &crate::room::RoomRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO room (id, room_list_email, email, name, capacity, is_available) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(email) DO UPDATE SET room_list_email = ?2, name = ?4, capacity = ?5, is_available = ?6, updated_at = CURRENT_TIMESTAMP"
        )
        .bind(&room.id)
        .bind(&room.room_list_email)
        .bind(&room.email)
        .bind(&room.name)
        .bind(room.capacity)
        .bind(room.is_available as i32)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    pub async fn get_rooms_for_list(
        &self,
        _owner: &str,
        room_list_email: &str,
    ) -> Result<Vec<crate::room::RoomRecord>> {
        let rows = sqlx::query(
            "SELECT id, room_list_email, email, name, capacity, is_available, created_at, updated_at FROM room WHERE room_list_email = ?1 ORDER BY name ASC"
        )
        .bind(room_list_email)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;

        Ok(rows
            .into_iter()
            .map(|r| crate::room::RoomRecord {
                id: r.get(0),
                room_list_email: r.get(1),
                email: r.get(2),
                name: r.get(3),
                capacity: r.get(4),
                is_available: r.get::<i32, _>(5) != 0,
                created_at: r.get(6),
                updated_at: r.get(7),
            })
            .collect())
    }

    // Contact storage methods using contact_map table

    /// Insert a new contact into contact_map, returning the assigned server_id.
    pub async fn insert_contact(
        &self,
        owner: &str,
        carddav_href: &str,
        server_id: &str,
        etag: Option<&str>,
        vcard: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO contact_map (owner, carddav_href, server_id, etag, vcard) VALUES (?1, ?2, ?3, ?4, ?5)"
        )
        .bind(owner)
        .bind(carddav_href)
        .bind(server_id)
        .bind(etag)
        .bind(vcard)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Update an existing contact's vcard and etag by server_id.
    pub async fn update_contact(
        &self,
        owner: &str,
        server_id: &str,
        etag: Option<&str>,
        vcard: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE contact_map SET etag = ?2, vcard = ?3, updated_at = CURRENT_TIMESTAMP WHERE owner = ?1 AND server_id = ?4"
        )
        .bind(owner)
        .bind(etag)
        .bind(vcard)
        .bind(server_id)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Upsert a contact mapping keyed by `owner` + `server_id` (the table's
    /// `UNIQUE(owner, server_id)` constraint). The `server_id` is derived
    /// deterministically from the backend href, so re-listing a contact updates
    /// its row in place instead of failing or duplicating.
    pub async fn upsert_contact(
        &self,
        owner: &str,
        carddav_href: &str,
        server_id: &str,
        etag: Option<&str>,
        vcard: Option<&str>,
    ) -> Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        // A backend resource is identified by its href. If the deterministic
        // ServerId derived from it changed (the resource moved, or the backend
        // id scheme changed), drop the stale mapping so exactly one row points
        // at the href and the old ServerId stops resolving.
        sqlx::query(
            "DELETE FROM contact_map WHERE owner = ?1 AND carddav_href = ?2 AND server_id <> ?3",
        )
        .bind(owner)
        .bind(carddav_href)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        sqlx::query(
            "INSERT INTO contact_map (owner, carddav_href, server_id, etag, vcard) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(owner, server_id) DO UPDATE SET \
             carddav_href = excluded.carddav_href, \
             etag = excluded.etag, \
             vcard = excluded.vcard, \
             updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(carddav_href)
        .bind(server_id)
        .bind(etag)
        .bind(vcard)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        Ok(())
    }

    /// Delete a contact by server_id.
    pub async fn delete_contact(&self, owner: &str, server_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM contact_map WHERE owner = ?1 AND server_id = ?2")
            .bind(owner)
            .bind(server_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Record a ContactCard id whose create was rolled back unsuccessfully so
    /// a later contact write can destroy it (AUDIT.MD §29). Idempotent: the
    /// same card id enqueued twice is one row.
    pub async fn enqueue_contact_cleanup(
        &self,
        owner: &str,
        card_id: &str,
        fingerprint: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO contact_cleanup (owner, card_id, fingerprint) VALUES (?1, ?2, ?3) \
             ON CONFLICT(owner, card_id) DO NOTHING",
        )
        .bind(owner)
        .bind(card_id)
        .bind(fingerprint)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(())
    }

    /// Oldest queued cleanup records for `owner`, bounded by `limit`: the card
    /// id plus the fingerprint it carried when the create was rolled back.
    pub async fn pending_contact_cleanup(
        &self,
        owner: &str,
        limit: u32,
    ) -> Result<Vec<(String, Option<String>)>> {
        sqlx::query_as(
            "SELECT card_id, fingerprint FROM contact_cleanup WHERE owner = ?1 \
             ORDER BY id ASC LIMIT ?2",
        )
        .bind(owner)
        .bind(limit)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// Drop a queued cleanup id once its card is gone.
    pub async fn delete_contact_cleanup(&self, owner: &str, card_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM contact_cleanup WHERE owner = ?1 AND card_id = ?2")
            .bind(owner)
            .bind(card_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(())
    }

    /// Move a still-pending cleanup id to the BACK of the queue.
    ///
    /// The sweep processes the oldest `SWEEP_LIMIT` ids; without rotation a
    /// permanently REFUSED record that sits in that window would be re-selected
    /// on every sweep and starve every later record. Delete+insert in one
    /// transaction gives the row a fresh (higher) `id` without losing it, so
    /// the next sweep starts with the never-attempted rows.
    pub async fn rotate_contact_cleanup(
        &self,
        owner: &str,
        card_id: &str,
        fingerprint: Option<&str>,
    ) -> Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| GatewayError::Storage(format!("DB transaction begin error: {}", e)))?;
        let deleted = sqlx::query("DELETE FROM contact_cleanup WHERE owner = ?1 AND card_id = ?2")
            .bind(owner)
            .bind(card_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        if deleted.rows_affected() == 0 {
            // A concurrent sweep already completed this record; re-inserting
            // would revive it and cost an extra re-read/destroy later. Dropping
            // the transaction rolls the empty DELETE back.
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO contact_cleanup (owner, card_id, fingerprint) VALUES (?1, ?2, ?3) \
             ON CONFLICT(owner, card_id) DO NOTHING",
        )
        .bind(owner)
        .bind(card_id)
        .bind(fingerprint)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("DB transaction commit error: {}", e)))?;
        Ok(())
    }

    /// The card a previous EAS `Add` with this `ClientId` produced, when the
    /// attempt's outcome was never confirmed: `(card_id, vCard UID)`.
    pub async fn get_contact_add(
        &self,
        owner: &str,
        client_id: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT card_id, card_uid FROM contact_add_map WHERE owner = ?1 AND client_id = ?2",
        )
        .bind(owner)
        .bind(client_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row)
    }

    /// Remember the card a `ClientId` produced, so a retried Add adopts it
    /// instead of creating a duplicate contact.
    pub async fn set_contact_add(
        &self,
        owner: &str,
        client_id: &str,
        card_id: &str,
        card_uid: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO contact_add_map (owner, client_id, card_id, card_uid)              VALUES (?1, ?2, ?3, ?4)              ON CONFLICT(owner, client_id) DO UPDATE SET card_id = ?3, card_uid = ?4",
        )
        .bind(owner)
        .bind(client_id)
        .bind(card_id)
        .bind(card_uid)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(())
    }

    /// Drop the Add ledger row once its outcome is settled.
    pub async fn delete_contact_add(&self, owner: &str, client_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM contact_add_map WHERE owner = ?1 AND client_id = ?2")
            .bind(owner)
            .bind(client_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(())
    }

    /// Fetch a contact by server_id.
    pub async fn get_contact(&self, owner: &str, server_id: &str) -> Result<Option<ContactRow>> {
        let row = sqlx::query_as::<_, ContactRow>(
            "SELECT id, owner, carddav_href, server_id, etag, vcard, updated_at FROM contact_map WHERE owner = ?1 AND server_id = ?2"
        )
        .bind(owner)
        .bind(server_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row)
    }

    /// Fetch a contact by its CardDAV href.
    pub async fn get_contact_by_href(
        &self,
        owner: &str,
        carddav_href: &str,
    ) -> Result<Option<ContactRow>> {
        let row = sqlx::query_as::<_, ContactRow>(
            "SELECT id, owner, carddav_href, server_id, etag, vcard, updated_at FROM contact_map WHERE owner = ?1 AND carddav_href = ?2"
        )
        .bind(owner)
        .bind(carddav_href)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row)
    }

    /// Get sync token for contacts collection (reuses the sync_state table with collection_id = "8").
    pub async fn get_contacts_sync_token(
        &self,
        owner: &str,
        device_id: &str,
    ) -> Result<Option<String>> {
        match self.get_sync_key(owner, &format!("8::{}", device_id)).await {
            Ok(Some((sync_key, _token))) => Ok(Some(sync_key)),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Set sync token for contacts collection.
    pub async fn set_contacts_sync_token(
        &self,
        owner: &str,
        device_id: &str,
        sync_key: &str,
    ) -> Result<()> {
        self.set_sync_key(owner, &format!("8::{}", device_id), sync_key, None)
            .await
    }

    /// Set the EAS Contacts sync state using the generic sync_state table.
    /// The collection_id for contacts is typically "8" scoped by device.
    pub async fn set_contacts_sync_state(
        &self,
        username: &str,
        state_collection_id: &str,
        sync_key: &str,
    ) -> Result<()> {
        self.set_sync_key(username, state_collection_id, sync_key, None)
            .await
    }

    /// Get all contacts for an owner (for sync diffing).
    pub async fn get_all_contacts_for_owner(&self, owner: &str) -> Result<Vec<ContactRow>> {
        let rows = sqlx::query_as::<_, ContactRow>(
            "SELECT id, owner, carddav_href, server_id, etag, vcard, updated_at FROM contact_map WHERE owner = ?1"
        )
        .bind(owner)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows)
    }

    /// Upsert a gateway-local task and record a change-journal event so EAS
    /// Ping/direct-push and change tracking observe the mutation.
    pub async fn upsert_task(
        &self,
        owner: &str,
        server_id: &str,
        fields: &TaskFields<'_>,
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        sqlx::query(
            "INSERT INTO task_map (owner, server_id, subject, importance, sensitivity, start_date, due_date, utc_start_date, utc_due_date, complete, date_completed, reminder_set, reminder_time, categories, body, caldav_href, etag, uid) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18) \
             ON CONFLICT(owner, server_id) DO UPDATE SET \
             subject = excluded.subject, importance = excluded.importance, sensitivity = excluded.sensitivity, \
             start_date = excluded.start_date, due_date = excluded.due_date, utc_start_date = excluded.utc_start_date, \
             utc_due_date = excluded.utc_due_date, complete = excluded.complete, date_completed = excluded.date_completed, \
             reminder_set = excluded.reminder_set, reminder_time = excluded.reminder_time, categories = excluded.categories, \
             body = excluded.body, caldav_href = excluded.caldav_href, etag = excluded.etag, uid = excluded.uid, \
             updated_at = CURRENT_TIMESTAMP"
        )
        .bind(owner)
        .bind(server_id)
        .bind(fields.subject)
        .bind(fields.importance)
        .bind(fields.sensitivity)
        .bind(fields.start_date)
        .bind(fields.due_date)
        .bind(fields.utc_start_date)
        .bind(fields.utc_due_date)
        .bind(fields.complete)
        .bind(fields.date_completed)
        .bind(fields.reminder_set)
        .bind(fields.reminder_time)
        .bind(fields.categories)
        .bind(fields.body)
        .bind(fields.caldav_href)
        .bind(fields.etag)
        .bind(fields.uid)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query(
            "INSERT INTO change_journal (owner, server_id, op, resource_href) VALUES (?1, ?2, 'upsert', 'task')"
        )
        .bind(owner)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Delete a gateway-local task and record a change-journal tombstone.
    ///
    /// Returns the number of rows actually deleted (0 if the `server_id` was
    /// unknown). The tombstone is only written when a row was removed, and is
    /// tagged with `resource_href = 'task'` so EAS Ping can scope change
    /// detection per content class without misclassifying deletes.
    pub async fn delete_task(&self, owner: &str, server_id: &str) -> Result<u64> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        let deleted = sqlx::query("DELETE FROM task_map WHERE owner = ?1 AND server_id = ?2")
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        if deleted.rows_affected() > 0 {
            sqlx::query(
                "INSERT INTO change_journal (owner, server_id, op, resource_href) VALUES (?1, ?2, 'delete', 'task')"
            )
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(deleted.rows_affected())
    }

    /// Fetch a single task by server_id.
    pub async fn get_task(&self, owner: &str, server_id: &str) -> Result<Option<TaskRow>> {
        let row = sqlx::query_as::<_, TaskRow>(
            "SELECT id, owner, server_id, subject, importance, sensitivity, start_date, due_date, utc_start_date, utc_due_date, complete, date_completed, reminder_set, reminder_time, categories, body, caldav_href, etag, uid, updated_at FROM task_map WHERE owner = ?1 AND server_id = ?2"
        )
        .bind(owner)
        .bind(server_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row)
    }

    /// Get all tasks for an owner.
    pub async fn get_all_tasks_for_owner(&self, owner: &str) -> Result<Vec<TaskRow>> {
        let rows = sqlx::query_as::<_, TaskRow>(
            "SELECT id, owner, server_id, subject, importance, sensitivity, start_date, due_date, utc_start_date, utc_due_date, complete, date_completed, reminder_set, reminder_time, categories, body, caldav_href, etag, uid, updated_at FROM task_map WHERE owner = ?1 ORDER BY server_id ASC"
        )
        .bind(owner)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows)
    }

    /// Update only the backend identity (caldav_href, etag, uid) of a task.
    ///
    /// This is mirror bookkeeping after the backing VTODO was created, moved,
    /// or rewritten server-side: the EAS-visible content projection did not
    /// change, so — unlike `upsert_task` — no change-journal event is written
    /// and clients are not told about a mutation they already have.
    pub async fn set_task_backend_ref(
        &self,
        owner: &str,
        server_id: &str,
        caldav_href: &str,
        etag: Option<&str>,
        uid: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE task_map SET caldav_href = ?3, etag = ?4, uid = COALESCE(?5, uid), updated_at = CURRENT_TIMESTAMP \
             WHERE owner = ?1 AND server_id = ?2",
        )
        .bind(owner)
        .bind(server_id)
        .bind(caldav_href)
        .bind(etag)
        .bind(uid)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Upsert a gateway-local note and record a change-journal event.
    pub async fn upsert_note(
        &self,
        owner: &str,
        server_id: &str,
        fields: &NoteFields<'_>,
    ) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        sqlx::query(
            "INSERT INTO note_map (owner, server_id, subject, message_class, body, categories, last_modified_date, caldav_href, etag, uid) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(owner, server_id) DO UPDATE SET \
             subject = excluded.subject, message_class = excluded.message_class, body = excluded.body, \
             categories = excluded.categories, last_modified_date = excluded.last_modified_date, \
             caldav_href = excluded.caldav_href, etag = excluded.etag, uid = excluded.uid, \
             updated_at = CURRENT_TIMESTAMP"
        )
        .bind(owner)
        .bind(server_id)
        .bind(fields.subject)
        .bind(fields.message_class)
        .bind(fields.body)
        .bind(fields.categories)
        .bind(fields.last_modified_date)
        .bind(fields.caldav_href)
        .bind(fields.etag)
        .bind(fields.uid)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        sqlx::query(
            "INSERT INTO change_journal (owner, server_id, op, resource_href) VALUES (?1, ?2, 'upsert', 'note')"
        )
        .bind(owner)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Delete a gateway-local note and record a change-journal tombstone.
    ///
    /// Returns the number of rows actually deleted (0 if the `server_id` was
    /// unknown). The tombstone is only written when a row was removed, and is
    /// tagged with `resource_href = 'note'` for class-scoped Ping detection.
    pub async fn delete_note(&self, owner: &str, server_id: &str) -> Result<u64> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        let deleted = sqlx::query("DELETE FROM note_map WHERE owner = ?1 AND server_id = ?2")
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        if deleted.rows_affected() > 0 {
            sqlx::query(
                "INSERT INTO change_journal (owner, server_id, op, resource_href) VALUES (?1, ?2, 'delete', 'note')"
            )
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(deleted.rows_affected())
    }

    /// Fetch a single note by server_id.
    pub async fn get_note(&self, owner: &str, server_id: &str) -> Result<Option<NoteRow>> {
        let row = sqlx::query_as::<_, NoteRow>(
            "SELECT id, owner, server_id, subject, message_class, body, categories, last_modified_date, caldav_href, etag, uid, updated_at FROM note_map WHERE owner = ?1 AND server_id = ?2"
        )
        .bind(owner)
        .bind(server_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row)
    }

    /// Get all notes for an owner.
    pub async fn get_all_notes_for_owner(&self, owner: &str) -> Result<Vec<NoteRow>> {
        let rows = sqlx::query_as::<_, NoteRow>(
            "SELECT id, owner, server_id, subject, message_class, body, categories, last_modified_date, caldav_href, etag, uid, updated_at FROM note_map WHERE owner = ?1 ORDER BY server_id ASC"
        )
        .bind(owner)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows)
    }

    /// Update only the backend identity (caldav_href, etag, uid) of a note.
    ///
    /// Mirror bookkeeping, not an EAS-visible mutation: no journal event is
    /// written (see `set_task_backend_ref`).
    pub async fn set_note_backend_ref(
        &self,
        owner: &str,
        server_id: &str,
        caldav_href: &str,
        etag: Option<&str>,
        uid: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE note_map SET caldav_href = ?3, etag = ?4, uid = COALESCE(?5, uid), updated_at = CURRENT_TIMESTAMP \
             WHERE owner = ?1 AND server_id = ?2",
        )
        .bind(owner)
        .bind(server_id)
        .bind(caldav_href)
        .bind(etag)
        .bind(uid)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Fetch the gateway-local photo for `owner` (normalized SMTP address).
    ///
    /// Returns `None` when no photo has been stored. This is an *opt-in* store:
    /// Stalwart exposes no avatar object, so only photos an operator (or a
    /// future `SetUserPhoto` surface) explicitly persisted are ever returned.
    /// It never consults the directory, preserving the disclosure-free
    /// `GetUserPhoto` behaviour (no account-set enumeration).
    pub async fn get_user_photo(&self, owner: &str) -> Result<Option<UserPhotoRow>> {
        let row = sqlx::query_as::<_, UserPhotoRow>(
            "SELECT owner, data, content_type, updated_at FROM user_photo WHERE owner = ?1",
        )
        .bind(owner)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(row)
    }

    /// Upsert a gateway-local photo for `owner`, replacing any existing blob.
    pub async fn set_user_photo(&self, owner: &str, data: &[u8], content_type: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO user_photo (owner, data, content_type, updated_at) \
             VALUES (?1, ?2, ?3, CURRENT_TIMESTAMP) \
             ON CONFLICT(owner) DO UPDATE SET data = excluded.data, \
               content_type = excluded.content_type, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(data)
        .bind(content_type)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(())
    }

    /// Record an EXPLICIT photo removal for `owner` by writing a tombstone row
    /// (empty blob, empty content type).
    ///
    /// Deleting the row would let the next `GetUserPhoto` store miss re-seed
    /// the photo from the owner's contact and undo the clear; the tombstone
    /// keeps the "the user removed it" fact so the lazy contact-photo path
    /// stays suppressed until an explicit upload replaces the row.
    pub async fn clear_user_photo(&self, owner: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO user_photo (owner, data, content_type, updated_at) \
             VALUES (?1, X'', '', CURRENT_TIMESTAMP) \
             ON CONFLICT(owner) DO UPDATE SET data = X'', content_type = '', \
               updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(())
    }

    /// Store a photo only when `owner` has none yet. Returns `true` when the
    /// row was inserted. The lazy contact-photo path uses this so a lookup
    /// that started before an explicit `SetUserPhoto` cannot overwrite it.
    pub async fn set_user_photo_if_absent(
        &self,
        owner: &str,
        data: &[u8],
        content_type: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "INSERT INTO user_photo (owner, data, content_type, updated_at) \
             VALUES (?1, ?2, ?3, CURRENT_TIMESTAMP) \
             ON CONFLICT(owner) DO NOTHING",
        )
        .bind(owner)
        .bind(data)
        .bind(content_type)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(result.rows_affected() > 0)
    }

    /// Upsert one harvested/S/MIME seed certificate keyed by the email
    /// identity it claims. Re-seeing the same certificate refreshes
    /// `last_seen` only; the DER blob and validity window are immutable by
    /// definition (the fingerprint keys the row).
    pub async fn put_smime_cert(&self, rec: &crate::smime::SmimeCertificate) -> Result<()> {
        sqlx::query(
            "INSERT INTO smime_cert (email, sha256, cert_der, not_before_unix, not_after_unix, last_seen) \
             VALUES (?1, ?2, ?3, ?4, ?5, CURRENT_TIMESTAMP) \
             ON CONFLICT(email, sha256) DO UPDATE SET last_seen = CURRENT_TIMESTAMP",
        )
        .bind(rec.email.to_lowercase())
        .bind(&rec.sha256)
        .bind(&rec.cert_der)
        .bind(rec.not_before_unix)
        .bind(rec.not_after_unix)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(())
    }

    /// All currently-valid stored certificates for `email` (lowercased),
    /// newest `not_after` first. Expired/not-yet-valid certificates are
    /// excluded — per MS-ASCMD §2.2.3.177.12 a recipient with no valid
    /// certificate must surface Certificates Status 7, not stale material.
    pub async fn get_smime_certs(&self, email: &str, now_unix: i64) -> Result<Vec<SmimeCertRow>> {
        let rows = sqlx::query_as::<_, SmimeCertRow>(
            "SELECT sha256, cert_der, not_before_unix, not_after_unix FROM smime_cert \
             WHERE email = ?1 AND not_before_unix <= ?2 AND not_after_unix >= ?2 \
             ORDER BY not_after_unix DESC",
        )
        .bind(email.to_lowercase())
        .bind(now_unix)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(rows)
    }

    /// All user-created folders owned by `owner`, stable by ServerId.
    pub async fn list_folders(&self, owner: &str) -> Result<Vec<FolderRow>> {
        sqlx::query_as::<_, FolderRow>(
            "SELECT server_id, parent_id, display_name, folder_type, backend_kind, backend_id \
             FROM folder_map WHERE owner = ?1 ORDER BY display_name ASC, server_id ASC",
        )
        .bind(owner)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// One user-created folder by its EAS ServerId.
    pub async fn get_folder(&self, owner: &str, server_id: &str) -> Result<Option<FolderRow>> {
        sqlx::query_as::<_, FolderRow>(
            "SELECT server_id, parent_id, display_name, folder_type, backend_kind, backend_id \
             FROM folder_map WHERE owner = ?1 AND server_id = ?2",
        )
        .bind(owner)
        .bind(server_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// Persist a user-created folder mapping AND its folder-hierarchy journal
    /// row in ONE transaction, so a mutation is acknowledged only once its
    /// journal row is durable. If the journal insert fails the whole
    /// transaction rolls back: the mapping is not written and the caller
    /// reports failure instead of returning a success an already-primed device
    /// could never learn about. `op` is `folder-add` or `folder-update`.
    ///
    /// The journal row is written only when the mapping actually CHANGES, so a
    /// retried mutation whose first attempt committed leaves the journal (and
    /// therefore the client's delta) untouched instead of replaying the same
    /// Add/Update. The row records the folder Type so a later delete can be
    /// routed to the front doors that advertise that family.
    pub async fn upsert_folder_journaled(&self, p: FolderUpsertParams<'_>, op: &str) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        // An IDENTICAL replay (a retried mutation whose first attempt committed)
        // must not append a second journal row: the client already received the
        // change, and replaying the same Add/Update is pure noise. Compare
        // against the stored row inside the same transaction so the decision and
        // the write cannot interleave with another mutation.
        let existing: Option<(String, String, i64, String, String)> = sqlx::query_as(
            "SELECT parent_id, display_name, folder_type, backend_kind, backend_id \
             FROM folder_map WHERE owner = ?1 AND server_id = ?2",
        )
        .bind(p.owner)
        .bind(p.server_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        let changed = match &existing {
            None => true,
            Some((parent_id, display_name, folder_type, backend_kind, backend_id)) => {
                parent_id != p.parent_id
                    || display_name != p.display_name
                    || *folder_type != p.folder_type
                    || backend_kind != p.backend_kind
                    || backend_id != p.backend_id
            }
        };

        sqlx::query(
            "INSERT INTO folder_map \
             (owner, server_id, parent_id, display_name, folder_type, backend_kind, backend_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(owner, server_id) DO UPDATE SET \
                 parent_id = ?3, display_name = ?4, folder_type = ?5, \
                 backend_kind = ?6, backend_id = ?7, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(p.owner)
        .bind(p.server_id)
        .bind(p.parent_id)
        .bind(p.display_name)
        .bind(p.folder_type)
        .bind(p.backend_kind)
        .bind(p.backend_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        if changed {
            sqlx::query(
                "INSERT INTO change_journal (owner, server_id, op, resource_href, instance_id) \
                 VALUES (?1, ?2, ?3, 'folder', ?4)",
            )
            .bind(p.owner)
            .bind(p.server_id)
            .bind(op)
            .bind(p.folder_type.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Update a folder mapping's `display_name` and/or `parent_id` AND journal
    /// a `folder-update` row in ONE transaction, writing ONLY the named columns
    /// on the EXISTING row. A `None` column is left untouched, so a rename never
    /// rewrites `parent_id` from a stale snapshot and a reparent never rewrites
    /// `display_name` (a concurrent rename therefore survives the reparent
    /// mirror). Unlike [`Storage::upsert_folder_journaled`], this performs a
    /// targeted `UPDATE ... WHERE` that affects zero rows when the mapping is
    /// gone, so a concurrent `folder-delete` is never resurrected. `server_id`,
    /// `folder_type`, `backend_kind`, and `backend_id` are left untouched.
    ///
    /// Returns `Ok(true)` when the row existed and was updated (its
    /// `folder-update` journaled), `Ok(false)` when no row matched (the mapping
    /// was deleted concurrently — nothing is written and no journal row is
    /// fabricated). A call with both columns `None` is a no-op returning
    /// `Ok(false)`.
    pub async fn update_folder_journaled(
        &self,
        owner: &str,
        server_id: &str,
        parent_id: Option<&str>,
        display_name: Option<&str>,
    ) -> Result<bool> {
        // The SET clause names only the columns the caller supplied; `?3`/`?4`
        // are bound in the same order they appear.
        let set = match (parent_id.is_some(), display_name.is_some()) {
            (true, true) => "parent_id = ?3, display_name = ?4, updated_at = CURRENT_TIMESTAMP",
            (true, false) => "parent_id = ?3, updated_at = CURRENT_TIMESTAMP",
            (false, true) => "display_name = ?3, updated_at = CURRENT_TIMESTAMP",
            (false, false) => return Ok(false),
        };
        let sql = format!("UPDATE folder_map SET {set} WHERE owner = ?1 AND server_id = ?2");

        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        let mut query = sqlx::query(&sql).bind(owner).bind(server_id);
        if let Some(parent) = parent_id {
            query = query.bind(parent);
        }
        if let Some(name) = display_name {
            query = query.bind(name);
        }
        let affected = query
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?
            .rows_affected();

        if affected == 0 {
            tx.rollback()
                .await
                .map_err(|e| GatewayError::Storage(format!("Rollback error: {}", e)))?;
            return Ok(false);
        }

        sqlx::query(
            "INSERT INTO change_journal (owner, server_id, op, resource_href) VALUES (?1, ?2, 'folder-update', 'folder')",
        )
        .bind(owner)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(true)
    }

    /// Remove one or more user-created folder mappings AND journal a
    /// `folder-delete` row for each in ONE transaction, so a delete is
    /// acknowledged only once every journal row is durable. If any statement
    /// fails the whole transaction rolls back and the caller reports failure.
    ///
    /// A `folder-delete` is journaled ONLY for ids that actually had a mapping
    /// row: an id with no row (e.g. a system folder whose EAS ServerId is never
    /// a backend mailbox id) is a no-op, so a caller that prunes a batch of
    /// destroyed backend mailboxes never fabricates a Delete for a folder the
    /// EAS surface never advertised.
    pub async fn delete_folders_journaled(&self, owner: &str, server_ids: &[String]) -> Result<()> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        for server_id in server_ids {
            // Read the Type BEFORE the delete: the journal row records it so a
            // consumer that advertises only SOME folder families (EWS advertises
            // Type 12 mail folders, never a Type 13 CalDAV collection) can still
            // tell what was deleted once the mapping is gone. Reading it after
            // the DELETE always yielded NULL and silently dropped every
            // journaled delete from those consumers.
            let folder_type: Option<String> = sqlx::query_scalar(
                "SELECT CAST(folder_type AS TEXT) FROM folder_map \
                 WHERE owner = ?1 AND server_id = ?2",
            )
            .bind(owner)
            .bind(server_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;

            let removed = sqlx::query("DELETE FROM folder_map WHERE owner = ?1 AND server_id = ?2")
                .bind(owner)
                .bind(server_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?
                .rows_affected();

            if removed > 0 {
                sqlx::query(
                    "INSERT INTO change_journal (owner, server_id, op, resource_href, instance_id) \
                     VALUES (?1, ?2, 'folder-delete', 'folder', ?3)",
                )
                .bind(owner)
                .bind(server_id)
                .bind(folder_type.as_deref())
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
            }

            // This id's `folder_map` state is now confirmed — pruned above, or
            // there was no mapping row to begin with — so clear any deferred-prune
            // record for it. A no-op for ids that were never recorded.
            sqlx::query("DELETE FROM pending_folder_prune WHERE owner = ?1 AND server_id = ?2")
                .bind(owner)
                .bind(server_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Record folder ids whose backend destroy has already succeeded but whose
    /// `folder_map` prune is still outstanding. Must be called BEFORE the prune
    /// (and, at the call site, in the same request that destroys the backend
    /// mailbox) so that if the prune fails, the ids are not lost: the destroyed
    /// mailboxes are gone from the live backend, so a retry cannot re-derive
    /// them, and for a deep subtree only the ids destroyed so far are known.
    /// Idempotent — a repeated id is a no-op.
    pub async fn record_pending_folder_prunes(
        &self,
        owner: &str,
        server_ids: &[String],
    ) -> Result<()> {
        if server_ids.is_empty() {
            return Ok(());
        }
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;

        for server_id in server_ids {
            sqlx::query(
                "INSERT INTO pending_folder_prune (owner, server_id) VALUES (?1, ?2)
                 ON CONFLICT(owner, server_id) DO NOTHING",
            )
            .bind(owner)
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        }

        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(())
    }

    /// Record intent to create a calendar collection at `href` before MKCALENDAR
    /// is sent. If the backend commits but its response is lost, a retry reaches
    /// MKCALENDAR again, gets 405, and can reconcile this pending intent instead
    /// of returning Status 2 for a collection that already exists.
    pub async fn record_pending_calendar_create(
        &self,
        owner: &str,
        href: &str,
        display_name: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO pending_calendar_create (owner, href, display_name) VALUES (?1, ?2, ?3)
             ON CONFLICT(owner, href) DO UPDATE SET display_name = ?3, created_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(href)
        .bind(display_name)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Read the pending calendar-create intent for `(owner, href)`, if any.
    ///
    /// Used on a MKCALENDAR 405 retry: if an intent is recorded and the
    /// collection still exists on the backend, the retry can upsert the
    /// mapping instead of returning Status 2 for an orphan.
    pub async fn get_pending_calendar_create(
        &self,
        owner: &str,
        href: &str,
    ) -> Result<Option<PendingCalendarCreate>> {
        // The intent stays replayable until `PENDING_CALENDAR_CREATE_TTL_SECS`
        // elapses (each successful replay refreshes it), so a lost-response
        // retry cannot fall out of the replay window while the client is still
        // retrying; expired rows are pruned here so the table stays bounded.
        let row = sqlx::query_as::<_, PendingCalendarCreateRow>(
            "SELECT owner, href, display_name FROM pending_calendar_create
             WHERE owner = ?1 AND href = ?2
               AND created_at >= datetime('now', ?3)",
        )
        .bind(owner)
        .bind(href)
        .bind(format!("-{PENDING_CALENDAR_CREATE_TTL_SECS} seconds"))
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        if row.is_none() {
            // Best-effort housekeeping: an expired intent can never justify an
            // adoption again.
            let _ =
                sqlx::query("DELETE FROM pending_calendar_create WHERE owner = ?1 AND href = ?2")
                    .bind(owner)
                    .bind(href)
                    .execute(self.pool.as_ref())
                    .await;
        }
        Ok(row.map(|r| PendingCalendarCreate {
            owner: r.owner,
            href: r.href,
            display_name: r.display_name,
        }))
    }

    /// Record the Bcc recipients of a MAPI-composed draft.
    ///
    /// They live outside the message on purpose: the stored MIME is what a
    /// submission transmits, and a `Bcc:` header there would disclose every
    /// Bcc address to every recipient (RFC 5322 §3.6.3). An empty list clears
    /// the row, so a draft whose Bcc recipients were removed forgets them.
    pub async fn set_mapi_draft_bcc(
        &self,
        owner: &str,
        draft_id: &str,
        bcc: &[String],
    ) -> Result<()> {
        if bcc.is_empty() {
            return self.delete_mapi_draft_bcc(owner, draft_id).await;
        }
        let encoded = serde_json::to_string(bcc)
            .map_err(|e| GatewayError::Storage(format!("Bcc encode error: {e}")))?;
        sqlx::query(
            "INSERT INTO mapi_draft_bcc (owner, draft_id, bcc) VALUES (?1, ?2, ?3)
             ON CONFLICT(owner, draft_id) DO UPDATE SET bcc = ?3",
        )
        .bind(owner)
        .bind(draft_id)
        .bind(encoded)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// The Bcc recipients recorded for a MAPI draft, or an empty list.
    ///
    /// A missing row and an undecodable one are both "no Bcc recipients": the
    /// table only ever holds gateway-written JSON, and a draft must stay
    /// readable (and sendable) even if that row is damaged.
    pub async fn get_mapi_draft_bcc(&self, owner: &str, draft_id: &str) -> Result<Vec<String>> {
        let row = sqlx::query("SELECT bcc FROM mapi_draft_bcc WHERE owner = ?1 AND draft_id = ?2")
            .bind(owner)
            .bind(draft_id)
            .fetch_optional(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        let Some(row) = row else {
            return Ok(Vec::new());
        };
        let encoded: String = row.get("bcc");
        match serde_json::from_str::<Vec<String>>(&encoded) {
            Ok(list) => Ok(list),
            Err(e) => {
                tracing::warn!(error = %e, draft_id, "undecodable mapi_draft_bcc row ignored");
                Ok(Vec::new())
            }
        }
    }

    /// Forget the Bcc recipients of a MAPI draft (sent, superseded or deleted).
    pub async fn delete_mapi_draft_bcc(&self, owner: &str, draft_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM mapi_draft_bcc WHERE owner = ?1 AND draft_id = ?2")
            .bind(owner)
            .bind(draft_id)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// The mailbox's persisted receive-folder table ([MS-OXCSTOR] §2.2.1.4),
    /// as `(case-folded class, explicit class, folder id, FILETIME)` rows.
    ///
    /// This is mailbox store state, not connection state: a client's
    /// registration must survive a reconnect and a gateway restart, so it lives
    /// here rather than in `Session`.
    pub async fn get_mapi_receive_folders(
        &self,
        owner: &str,
    ) -> Result<Vec<(String, String, u64, u64)>> {
        // Address the same mailbox regardless of the local-part case a client
        // authenticated with (the replica-GUID derivation already normalizes;
        // the receive-folder table must agree or a `Alice` registration is
        // invisible to a later `alice` logon).
        let owner = normalize_owner(owner);
        // A client may register an arbitrary number of message classes, so the
        // table is read with a cap: `LIMIT cap+1` distinguishes "exactly at the
        // cap" from "over it", and an over-cap table is a typed error rather
        // than a silent truncation that would drop a registration.
        let rows = sqlx::query(
            "SELECT message_class, explicit_class, folder_id, modified \
             FROM mapi_receive_folder WHERE owner = ?1 ORDER BY message_class LIMIT ?2",
        )
        .bind(&owner)
        .bind(i64::try_from(MAX_RECEIVE_FOLDER_ROWS + 1).unwrap_or(i64::MAX))
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        if rows.len() > MAX_RECEIVE_FOLDER_ROWS {
            return Err(GatewayError::Storage(format!(
                "receive-folder table for {owner} exceeds the {MAX_RECEIVE_FOLDER_ROWS}-row cap"
            )));
        }
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let key: String = row.get("message_class");
            let explicit: String = row.get("explicit_class");
            let folder_id: i64 = row.get("folder_id");
            let modified: i64 = row.get("modified");
            out.push((key, explicit, folder_id as u64, modified as u64));
        }
        Ok(out)
    }

    /// Insert or replace one receive-folder registration (§3.2.5.3). The
    /// "Last-modification Time" column is set to `modified` by the caller.
    ///
    /// A registration that would push the mailbox past
    /// `MAX_RECEIVE_FOLDER_ROWS` is refused: the row count is checked in the
    /// same transaction as the write, so concurrent registrations cannot both
    /// pass a stale count.
    pub async fn set_mapi_receive_folder(
        &self,
        owner: &str,
        message_class: &str,
        explicit_class: &str,
        folder_id: u64,
        modified: u64,
    ) -> Result<()> {
        let owner = normalize_owner(owner);
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        // ONE statement: the row count and the write happen under the same
        // write lock, so two concurrent sessions can never both read a count
        // and then have one fail to upgrade its read snapshot
        // (SQLITE_BUSY_SNAPSHOT). The count excludes the class being written,
        // so updating an existing row is always allowed at the cap.
        let affected = sqlx::query(
            "INSERT INTO mapi_receive_folder \
                (owner, message_class, explicit_class, folder_id, modified) \
             SELECT ?1, ?2, ?3, ?4, ?5 \
             WHERE (SELECT COUNT(*) FROM mapi_receive_folder \
                    WHERE owner = ?1 AND message_class <> ?2) < ?6 \
                OR EXISTS (SELECT 1 FROM mapi_receive_folder \
                    WHERE owner = ?1 AND message_class = ?2) \
             ON CONFLICT(owner, message_class) DO UPDATE SET \
                explicit_class = excluded.explicit_class, \
                folder_id = excluded.folder_id, \
                modified = excluded.modified",
        )
        .bind(&owner)
        .bind(message_class)
        .bind(explicit_class)
        .bind(folder_id as i64)
        .bind(modified as i64)
        .bind(MAX_RECEIVE_FOLDER_ROWS as i64)
        .execute(&mut *conn)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?
        .rows_affected();
        if affected == 0 {
            return Err(GatewayError::Storage(format!(
                "receive-folder table for {owner} is at the {MAX_RECEIVE_FOLDER_ROWS}-row cap"
            )));
        }
        Ok(())
    }

    /// Replace a receive-folder row ONLY if it still names `expected_folder_id`
    /// (a compare-and-swap). `seed_receive_folder` uses this to overwrite a row
    /// written with a foreign ObjectId layout: if a concurrent
    /// `SetReceiveFolder` already re-pointed the class to a valid folder, the
    /// CAS matches nothing and the WINNING row is returned instead, so the seed
    /// never clobbers a newer explicit registration. Returns the row now
    /// stored, or `None` if it was deleted concurrently.
    pub async fn replace_mapi_receive_folder_if_unchanged(
        &self,
        owner: &str,
        message_class: &str,
        explicit_class: &str,
        expected_folder_id: u64,
        folder_id: u64,
        modified: u64,
    ) -> Result<Option<(String, u64, u64)>> {
        let owner = normalize_owner(owner);
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        // `fetch_all` drains the single-row `RETURNING` statement to completion
        // before returning, so a failed commit/reset surfaces as a storage error
        // instead of being discarded after the first row (`fetch_optional`
        // would leave the commit error unobserved and answer a replacement the
        // CAS never durably wrote).
        let updated = sqlx::query(
            "UPDATE mapi_receive_folder \
             SET explicit_class = ?3, folder_id = ?4, modified = ?5 \
             WHERE owner = ?1 AND message_class = ?2 AND folder_id = ?6 \
             RETURNING explicit_class, folder_id, modified",
        )
        .bind(&owner)
        .bind(message_class)
        .bind(explicit_class)
        .bind(folder_id as i64)
        .bind(modified as i64)
        .bind(expected_folder_id as i64)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        if let Some(row) = updated.into_iter().next() {
            return Ok(Some((
                row.get::<String, _>("explicit_class"),
                row.get::<i64, _>("folder_id") as u64,
                row.get::<i64, _>("modified") as u64,
            )));
        }
        // The CAS lost (a concurrent writer changed the row) or the row is
        // gone: read the winner so the caller adopts it, never the stale seed.
        let row = sqlx::query(
            "SELECT explicit_class, folder_id, modified FROM mapi_receive_folder \
             WHERE owner = ?1 AND message_class = ?2",
        )
        .bind(&owner)
        .bind(message_class)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(row.map(|row| {
            (
                row.get::<String, _>("explicit_class"),
                row.get::<i64, _>("folder_id") as u64,
                row.get::<i64, _>("modified") as u64,
            )
        }))
    }

    /// Insert one receive-folder registration ONLY when the class has none,
    /// returning the row that is now stored (the caller's, or a concurrent
    /// writer's). Seeding a §3.2.3 default must never overwrite a registration
    /// the client made — and two sessions seeding the same default must not
    /// race each other's value.
    pub async fn insert_mapi_receive_folder_if_absent(
        &self,
        owner: &str,
        message_class: &str,
        explicit_class: &str,
        folder_id: u64,
        modified: u64,
    ) -> Result<(String, u64, u64)> {
        let owner = normalize_owner(owner);
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        // Seeding must respect the same cap as an explicit registration: a
        // table already at the cap refuses a NEW default row (an existing one
        // is a no-op, so it is never refused). The count and the insert share
        // one statement, so concurrent seeding cannot lose a snapshot upgrade.
        sqlx::query(
            "INSERT INTO mapi_receive_folder \
                (owner, message_class, explicit_class, folder_id, modified) \
             SELECT ?1, ?2, ?3, ?4, ?5 \
             WHERE (SELECT COUNT(*) FROM mapi_receive_folder \
                    WHERE owner = ?1 AND message_class <> ?2) < ?6 \
             ON CONFLICT(owner, message_class) DO NOTHING",
        )
        .bind(&owner)
        .bind(message_class)
        .bind(explicit_class)
        .bind(folder_id as i64)
        .bind(modified as i64)
        .bind(MAX_RECEIVE_FOLDER_ROWS as i64)
        .execute(&mut *conn)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        let row = sqlx::query(
            "SELECT explicit_class, folder_id, modified FROM mapi_receive_folder \
             WHERE owner = ?1 AND message_class = ?2",
        )
        .bind(&owner)
        .bind(message_class)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        match row {
            Some(row) => Ok((
                row.get::<String, _>("explicit_class"),
                row.get::<i64, _>("folder_id") as u64,
                row.get::<i64, _>("modified") as u64,
            )),
            None => {
                // No row means the cap refused the insert (a concurrent delete
                // would be the other cause; the cap message is the actionable
                // one and both are retryable).
                let count: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM mapi_receive_folder WHERE owner = ?1")
                        .bind(&owner)
                        .fetch_one(&mut *conn)
                        .await
                        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
                if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_RECEIVE_FOLDER_ROWS {
                    return Err(GatewayError::Storage(format!(
                        "receive-folder table for {owner} is at the {MAX_RECEIVE_FOLDER_ROWS}-row cap"
                    )));
                }
                Err(GatewayError::Storage(
                    "receive-folder seed vanished before it could be read back".to_string(),
                ))
            }
        }
    }

    /// Delete one receive-folder registration (`RopSetReceiveFolder` with a
    /// zero FolderId, [MS-OXCSTOR] §3.2.5.3).
    pub async fn delete_mapi_receive_folder(&self, owner: &str, message_class: &str) -> Result<()> {
        let owner = normalize_owner(owner);
        sqlx::query("DELETE FROM mapi_receive_folder WHERE owner = ?1 AND message_class = ?2")
            .bind(&owner)
            .bind(message_class)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Delete every receive-folder registration whose target is one of
    /// `folder_ids` (the deleted folder subtree). A registration pointing at a
    /// folder that no longer exists would otherwise be returned by
    /// `RopGetReceiveFolder` as a destination `RopOpenFolder` can never resolve.
    pub async fn delete_mapi_receive_folders_in(
        &self,
        owner: &str,
        folder_ids: &[u64],
    ) -> Result<()> {
        if folder_ids.is_empty() {
            return Ok(());
        }
        let owner = normalize_owner(owner);
        let placeholders = (2..2 + folder_ids.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "DELETE FROM mapi_receive_folder WHERE owner = ?1 AND folder_id IN ({placeholders})"
        );
        let mut query = sqlx::query(&sql).bind(&owner);
        for id in folder_ids {
            query = query.bind(*id as i64);
        }
        query
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Reserve `count` GIDs from the mailbox's durable counter
    /// ([MS-OXCROPS] §2.2.13.13), returning the first one. The counter lives in
    /// the CLIENT-GID half of the 48-bit space (bit 47 set) while every
    /// store-derived ObjectId keeps that bit clear, so a reserved range can
    /// never name an existing folder/message; it starts at a random value on
    /// first use, so ids are not guessable, and is persisted, so a restart
    /// never re-issues a range.
    ///
    /// The row is keyed by the SAME normalized address the mailbox `ReplGuid`
    /// is derived from (`logon::mailbox_identity` lowercases and trims), so
    /// two spellings of one mailbox share one counter instead of starting two
    /// random ranges that could overlap.
    pub async fn reserve_replica_gids(
        &self,
        owner: &str,
        count: u32,
    ) -> std::result::Result<u64, GidReserveError> {
        let owner = normalize_owner(owner);
        let batch = u64::from(count.max(1));
        // A first reservation starts at a random value in the CLIENT-GID half
        // so a GID from a previous gateway life is never handed out again; a
        // later one continues from the stored counter. The seed's own range
        // must fit, so it can never reject a mailbox that still has room (the
        // seed is only used when no counter row exists; the SQL `WHERE` below
        // is the real exhaustion check).
        let seed = gid_seed(&uuid::Uuid::new_v4().into_bytes(), batch);
        let first_end = seed + batch;
        let mut conn = self.pool.acquire().await.map_err(|e| {
            GidReserveError::Storage(GatewayError::Storage(format!("DB error: {}", e)))
        })?;
        // Reserve AND advance in ONE statement, so two concurrent callers can
        // never read the same counter and then have one fail to upgrade its
        // read snapshot (SQLITE_BUSY_SNAPSHOT). The `WHERE` refuses the
        // advance past the 48-bit space: no row is updated and `RETURNING`
        // yields nothing, which is the exhausted-space signal.
        // The stored counter MUST already live in the client-GID half
        // (`next_gid >= 2^47`). A row left below it (corruption, a
        // hand-edited DB) would otherwise hand out a start in the
        // store-derived half, aliasing an existing folder/message, so the
        // update refuses it (`next_gid >= ?5`) exactly as it refuses an
        // exhausted counter. On an empty `RETURNING` we re-read the row to
        // tell "corrupt" (a storage error, counter unchanged) from
        // "exhausted" (a permanent NotEnoughMemory).
        let rows: Vec<i64> = sqlx::query_scalar(
            "INSERT INTO mapi_gid_counter (owner, next_gid) VALUES (?1, ?2) \
             ON CONFLICT(owner) DO UPDATE SET next_gid = next_gid + ?3 \
             WHERE next_gid >= ?5 AND next_gid + ?3 <= ?4 \
             RETURNING next_gid - ?3",
        )
        .bind(owner.as_str())
        .bind(first_end as i64)
        .bind(batch as i64)
        .bind(1i64 << 48)
        .bind(1i64 << 47)
        // `fetch_all` drains the single-row `RETURNING` statement to completion
        // before returning, so a failed commit/reset (e.g. SQLITE_IOERR while
        // the WAL grows) surfaces as a storage error instead of being discarded
        // after the first row — `fetch_optional` would leave the commit error
        // unobserved and answer a range that was never durably reserved.
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| GidReserveError::Storage(GatewayError::Storage(format!("DB error: {}", e))))?;
        let start = match rows.into_iter().next() {
            Some(v) => v,
            None => {
                let current: Option<i64> =
                    sqlx::query_scalar("SELECT next_gid FROM mapi_gid_counter WHERE owner = ?1")
                        .bind(owner.as_str())
                        .fetch_optional(&mut *conn)
                        .await
                        .map_err(|e| {
                            GidReserveError::Storage(GatewayError::Storage(format!(
                                "DB error: {}",
                                e
                            )))
                        })?;
                return match current {
                    Some(v) if v < (1i64 << 47) => Err(GidReserveError::Storage(
                        GatewayError::Storage("GID counter is below the client half".to_string()),
                    )),
                    _ => Err(GidReserveError::Exhausted),
                };
            }
        };
        u64::try_from(start).map_err(|_| {
            GidReserveError::Storage(GatewayError::Storage("negative GID counter".to_string()))
        })
    }

    /// Drop the pending calendar-create intent for `(owner, href)`.
    ///
    /// Called once the intent has been reconciled (mapping persisted) so the
    /// intent does not linger and block a legitimate future create of the same
    /// href.
    pub async fn clear_pending_calendar_create(&self, owner: &str, href: &str) -> Result<()> {
        sqlx::query("DELETE FROM pending_calendar_create WHERE owner = ?1 AND href = ?2")
            .bind(owner)
            .bind(href)
            .execute(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(())
    }

    /// Record (or overwrite) the state of the SendMail request identified by
    /// `client_id` ([MS-ASCMD] §2.2.3.28). Rows older than a week are pruned on
    /// write so the ledger stays bounded.
    pub async fn set_email_submission_state(
        &self,
        owner: &str,
        client_id: &str,
        state: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO email_submission_log (owner, client_id, state, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(owner, client_id) DO UPDATE SET state = ?3, updated_at = ?4",
        )
        .bind(owner)
        .bind(client_id)
        .bind(state)
        .bind(now)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        // Retention housekeeping only: the ledger row IS written, so a failure
        // here must not turn a recorded submission into a client-visible error.
        if let Err(e) =
            sqlx::query("DELETE FROM email_submission_log WHERE owner = ?1 AND updated_at < ?2")
                .bind(owner)
                .bind(now - 7 * 24 * 3600)
                .execute(self.pool.as_ref())
                .await
        {
            tracing::warn!(error = %e, "SendMail: failed to prune the submission ledger");
        }
        Ok(())
    }

    /// Atomically claim the SendMail `client_id` for THIS request.
    ///
    /// One statement decides the whole race: an absent row is inserted, a
    /// `rejected` row (a definitive failure — a retry may resend) or a
    /// `pending` row older than `retry_after_secs` (the earlier attempt's
    /// outcome never arrived) is refreshed to a fresh `pending`, and anything
    /// else leaves the row untouched. Two concurrent retries of the same
    /// ClientId therefore cannot both reach the mail store: SQLite serializes
    /// the writers and the loser's conditional upsert matches no row.
    pub async fn claim_email_submission(
        &self,
        owner: &str,
        client_id: &str,
        retry_after_secs: i64,
    ) -> Result<EmailSubmissionClaim> {
        let now = chrono::Utc::now().timestamp();
        if self
            .try_claim_email_submission(owner, client_id, now, retry_after_secs)
            .await?
        {
            // Retention pruning is BEST-EFFORT: a failed DELETE must not fail
            // the claim we just wrote (the caller would answer retryably while
            // the fresh `pending` row stays behind, blocking the resend).
            if let Err(e) =
                sqlx::query("DELETE FROM email_submission_log WHERE owner = ?1 AND updated_at < ?2")
                    .bind(owner)
                    .bind(now - 7 * 24 * 3600)
                    .execute(self.pool.as_ref())
                    .await
            {
                tracing::warn!(error = %e, "Failed to prune old email submission records");
            }
            return Ok(EmailSubmissionClaim::Claimed);
        }
        let existing: Option<(String,)> = sqlx::query_as(
            "SELECT state FROM email_submission_log WHERE owner = ?1 AND client_id = ?2",
        )
        .bind(owner)
        .bind(client_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(match existing.as_ref().map(|(state,)| state.as_str()) {
            Some("submitted") => EmailSubmissionClaim::AlreadySubmitted,
            // The row vanished between the conditional upsert and this read (a
            // prune raced the claim): retry the upsert so `Claimed` is only
            // ever returned after THIS request wrote the claim.
            None => {
                if self
                    .try_claim_email_submission(owner, client_id, now, retry_after_secs)
                    .await?
                {
                    EmailSubmissionClaim::Claimed
                } else {
                    EmailSubmissionClaim::InFlight
                }
            }
            Some(_) => EmailSubmissionClaim::InFlight,
        })
    }

    /// The conditional claim upsert: `true` when THIS call wrote the `pending`
    /// row (a first attempt, a retry after a definitive rejection, or a retry
    /// after the unknown-outcome cool-down expired).
    async fn try_claim_email_submission(
        &self,
        owner: &str,
        client_id: &str,
        now: i64,
        retry_after_secs: i64,
    ) -> Result<bool> {
        let claimed: Option<(String,)> = sqlx::query_as(
            "INSERT INTO email_submission_log (owner, client_id, state, updated_at)
             VALUES (?1, ?2, 'pending', ?3)
             ON CONFLICT(owner, client_id) DO UPDATE SET state = 'pending', updated_at = ?3
             WHERE email_submission_log.state = 'rejected'
                OR (email_submission_log.state = 'pending'
                    AND email_submission_log.updated_at <= ?3 - ?4)
             RETURNING state",
        )
        .bind(owner)
        .bind(client_id)
        .bind(now)
        .bind(retry_after_secs)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(claimed.is_some())
    }

    /// The recorded SendMail state for `client_id`, with the age in seconds.
    pub async fn get_email_submission_state(
        &self,
        owner: &str,
        client_id: &str,
    ) -> Result<Option<(String, i64)>> {
        let row: Option<(String, i64)> = sqlx::query_as(
            "SELECT state, updated_at FROM email_submission_log
             WHERE owner = ?1 AND client_id = ?2",
        )
        .bind(owner)
        .bind(client_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?;
        Ok(row.map(|(state, updated_at)| {
            let age = chrono::Utc::now().timestamp().saturating_sub(updated_at);
            (state, age)
        }))
    }

    /// Is `server_id` the same folder as, or a descendant of,
    /// `root_server_id` in the owner's folder mirror?
    ///
    /// ONE bounded recursive query (a row per ANCESTOR) instead of reading the
    /// whole hierarchy and indexing it: the EAS FolderDelete walk calls this per
    /// candidate, so the cost must scale with the chain depth, not the tree size.
    /// The `depth` bound keeps a cyclic `parent_id` chain (which a corrupt
    /// mirror could hold) from looping forever.
    pub async fn folder_is_within_subtree(
        &self,
        owner: &str,
        root_server_id: &str,
        server_id: &str,
    ) -> Result<bool> {
        if server_id == root_server_id {
            return Ok(true);
        }
        let hit: Option<(i64,)> = sqlx::query_as(
            "WITH RECURSIVE chain(server_id, parent_id, depth) AS (
                 SELECT server_id, parent_id, 0
                   FROM folder_map WHERE owner = ?1 AND server_id = ?2
                 UNION ALL
                 SELECT f.server_id, f.parent_id, chain.depth + 1
                   FROM folder_map f
                   JOIN chain ON f.server_id = chain.parent_id AND f.owner = ?1
                  WHERE chain.depth < 1024
             )
             SELECT 1 FROM chain WHERE server_id = ?3 LIMIT 1",
        )
        .bind(owner)
        .bind(server_id)
        .bind(root_server_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        Ok(hit.is_some())
    }

    /// The folder ids with an outstanding prune for `owner`, oldest first.
    pub async fn list_pending_folder_prunes(&self, owner: &str) -> Result<Vec<String>> {
        sqlx::query_scalar::<_, String>(
            "SELECT server_id FROM pending_folder_prune WHERE owner = ?1 ORDER BY id ASC",
        )
        .bind(owner)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// Reconcile and replay the outstanding folder-map prunes for `owner`
    /// against the LIVE backend mailbox ids (`live_ids`), considering ONLY the
    /// `candidates` captured BEFORE the live query ran.
    ///
    /// A pending prune is recorded BEFORE its `Mailbox/set destroy` call so a
    /// crash mid-destroy still leaves a work list — which means a row can name
    /// a folder whose destroy is still in flight, or was later REFUSED. Blindly
    /// pruning every pending row would then strand a LIVE folder's mapping: EAS
    /// would stop advertising a folder that still exists. So each candidate is
    /// resolved against `live_ids`:
    ///
    /// * an id the backend STILL holds is live — the destroy has not committed
    ///   (refused, or still in flight) — so its mapping is preserved and its
    ///   intent is RETAINED. The intent is NOT cleared here: the initiating
    ///   destroy operation clears it on refusal or prunes-and-clears on success,
    ///   and dropping it here would lose the recovery record if that operation
    ///   then commits the destroy and stops before its direct prune (the
    ///   mailbox is gone from the live hierarchy, so a later read could not
    ///   re-derive it). A retained intent for a still-live folder is harmless:
    ///   it is re-evaluated on the next reconcile and never prunes a live row;
    /// * an id the backend no longer holds is a CONFIRMED deletion — its
    ///   mapping is pruned and a `folder-delete` journaled.
    ///
    /// `candidates` MUST be the pending set captured BEFORE `live_ids` was read.
    /// A concurrent request can record a NEW intent (and create its mailbox)
    /// after the live query; classifying that newer intent against the older
    /// `live_ids` would treat a live, just-created folder as absent and prune
    /// its mapping. Intents recorded after the live read are left for the next
    /// reconcile.
    ///
    /// Returns the number of ids pruned. An error leaves every candidate row in
    /// place, so a later call retries the whole set.
    ///
    /// `live_ids` MUST be the COMPLETE live mailbox set (e.g. from
    /// [`JmapClient::query_all_mailboxes`](crate::jmap::JmapClient::query_all_mailboxes),
    /// which pages). A caller that cannot obtain it must NOT call this: an
    /// incomplete set would treat a live folder as absent and prune it.
    /// Clear deferred-prune records for ids whose `folder_map` row no longer
    /// exists. The prune they were waiting on has already happened (the mapping
    /// is gone), so there is nothing left to reconcile — and, with no mapping,
    /// no `folder-delete` may be journaled. Idempotent; returns the number of
    /// rows removed.
    pub async fn clear_pending_folder_prunes(
        &self,
        owner: &str,
        server_ids: &[String],
    ) -> Result<u64> {
        if server_ids.is_empty() {
            return Ok(0);
        }
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        let mut removed = 0u64;
        for server_id in server_ids {
            removed +=
                sqlx::query("DELETE FROM pending_folder_prune WHERE owner = ?1 AND server_id = ?2")
                    .bind(owner)
                    .bind(server_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| GatewayError::Storage(format!("DB error: {}", e)))?
                    .rows_affected();
        }
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(removed)
    }

    pub async fn reconcile_pending_folder_prunes(
        &self,
        owner: &str,
        candidates: &[String],
        live_ids: &std::collections::HashSet<String>,
    ) -> Result<u64> {
        if candidates.is_empty() {
            return Ok(0);
        }
        // Only CONFIRMED deletions are pruned; a candidate the backend still
        // holds keeps its intent (see above). A candidate whose id is absent
        // from `live_ids` is dead; `delete_folders_journaled` also clears its
        // pending row. Normalize each candidate to the same percent-escaped form
        // as the `live_ids` entries (which come through `Url::path()` preserving
        // percent-encoding) so a collection whose href contains spaces or
        // non-ASCII is not mistaken for deleted.
        let dead: Vec<String> = candidates
            .iter()
            .filter(|id| !live_ids.contains(&normalize_caldav_path(id)))
            .cloned()
            .collect();
        if !dead.is_empty() {
            self.delete_folders_journaled(owner, &dead).await?;
        }
        Ok(dead.len() as u64)
    }

    /// Folder-hierarchy journal rows with `since < id <= until`. `until` is the
    /// journal head captured BEFORE the hierarchy is rendered, so a mutation
    /// journaled while rendering is never folded into the window the caller
    /// then acknowledges as its watermark.
    pub async fn list_folder_journal_since(
        &self,
        owner: &str,
        since: i64,
        until: i64,
    ) -> Result<Vec<JournalRow>> {
        sqlx::query_as::<_, JournalRow>(
            "SELECT id, server_id, op, resource_href, CAST(instance_id AS INTEGER) AS folder_type \
             FROM change_journal \
             WHERE owner = ?1 AND id > ?2 AND id <= ?3 AND resource_href = 'folder' ORDER BY id ASC",
        )
        .bind(owner)
        .bind(since)
        .bind(until)
        .fetch_all(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))
    }

    /// Read the journal head (latest change-seq), the folder journal rows for
    /// `(since, head]`, and the complete folder map within ONE SQLite read
    /// transaction, so FolderSync renders the hierarchy against a single
    /// consistent snapshot: a mutation journaled between the head read and the
    /// folder-map read is not folded into this response's watermark, and the
    /// initial folder list does not reflect a change newer than the captured
    /// journal head.
    pub async fn snapshot_folder_sync_data(
        &self,
        owner: &str,
        since: i64,
    ) -> Result<FolderSyncSnapshot> {
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("Transaction error: {}", e)))?;
        let head: i64 =
            sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(id), 0) FROM change_journal")
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        // The prune floor is read in the SAME transaction as the rows a delta
        // needs: reading it separately would let pruning advance between the
        // staleness decision and the snapshot, silently cutting rows out of a
        // window that was just declared intact.
        let pruned_through: i64 = sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(pruned_through, 0) FROM journal_prune_state WHERE owner = ?1",
        )
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?
        .unwrap_or(0);
        let journal = sqlx::query_as::<_, JournalRow>(
            "SELECT id, server_id, op, resource_href, CAST(instance_id AS INTEGER) AS folder_type \
             FROM change_journal \
             WHERE owner = ?1 AND id > ?2 AND id <= ?3 AND resource_href = 'folder' ORDER BY id ASC",
        )
        .bind(owner)
        .bind(since)
        .bind(head)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        let folders = sqlx::query_as::<_, FolderRow>(
            "SELECT server_id, parent_id, display_name, folder_type, backend_kind, backend_id \
             FROM folder_map WHERE owner = ?1 ORDER BY display_name ASC, server_id ASC",
        )
        .bind(owner)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("Query error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("Commit error: {}", e)))?;
        Ok(FolderSyncSnapshot {
            head,
            pruned_through,
            journal,
            folders,
        })
    }
}

/// One consistent folder-hierarchy snapshot — see
/// [`Storage::snapshot_folder_sync_data`].
pub struct FolderSyncSnapshot {
    /// The journal head captured BEFORE anything is rendered; it becomes the
    /// acknowledged watermark.
    pub head: i64,
    /// The owner's prune floor, read in the same transaction.
    pub pruned_through: i64,
    /// The `folder` journal rows in `(since, head]`.
    pub journal: Vec<JournalRow>,
    /// The complete folder map.
    pub folders: Vec<FolderRow>,
}

/// Parameters for [`Storage::upsert_folder_journaled`]. Grouped so the call
/// site stays under clippy's argument-count threshold.
pub struct FolderUpsertParams<'a> {
    pub owner: &'a str,
    pub server_id: &'a str,
    pub parent_id: &'a str,
    pub display_name: &'a str,
    pub folder_type: i64,
    pub backend_kind: &'a str,
    pub backend_id: &'a str,
}

/// A persisted user-created EAS folder ([MS-ASCMD] §2.2.1.3/§2.2.1.6),
/// mapping the EAS ServerId the client sees to its backend identity.
#[derive(FromRow, Clone)]
pub struct FolderRow {
    pub server_id: String,
    pub parent_id: String,
    pub display_name: String,
    pub folder_type: i64,
    /// Backend family: `"jmap"` (a JMAP Mailbox) or `"caldav"` (a CalDAV
    /// collection).
    pub backend_kind: String,
    /// Backend identity: the JMAP mailbox id or the CalDAV collection href.
    pub backend_id: String,
}

impl SafeDebug for FolderRow {
    fn safe_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FolderRow")
            .field("server_id", &self.server_id)
            .field("parent_id", &self.parent_id)
            .field("folder_type", &self.folder_type)
            .field("backend_kind", &self.backend_kind)
            .finish_non_exhaustive()
    }
}

/// Row of the gateway-local S/MIME certificate store.
#[derive(FromRow, Clone)]
pub struct SmimeCertRow {
    pub sha256: String,
    pub cert_der: Vec<u8>,
    pub not_before_unix: i64,
    pub not_after_unix: i64,
}

/// Column values for a task upsert (parsed EAS/MS-ASTASK projection of a
/// VTODO plus its backend identity).
#[derive(Default)]
pub struct TaskFields<'a> {
    pub subject: Option<&'a str>,
    pub importance: Option<i64>,
    pub sensitivity: Option<i64>,
    pub start_date: Option<&'a str>,
    pub due_date: Option<&'a str>,
    pub utc_start_date: Option<&'a str>,
    pub utc_due_date: Option<&'a str>,
    pub complete: i64,
    pub date_completed: Option<&'a str>,
    pub reminder_set: i64,
    pub reminder_time: Option<&'a str>,
    pub categories: Option<&'a str>,
    pub body: Option<&'a str>,
    /// CalDAV resource path of the backing VTODO (None until first pushed).
    pub caldav_href: Option<&'a str>,
    /// Server-issued ETag of the last observed VTODO revision.
    pub etag: Option<&'a str>,
    /// iCalendar UID of the backing VTODO.
    pub uid: Option<&'a str>,
}

/// Column values for a note upsert (parsed EAS/MS-ASNOTE projection of a
/// VJOURNAL plus its backend identity).
#[derive(Default)]
pub struct NoteFields<'a> {
    pub subject: Option<&'a str>,
    pub message_class: Option<&'a str>,
    pub body: Option<&'a str>,
    pub categories: Option<&'a str>,
    pub last_modified_date: Option<&'a str>,
    /// CalDAV resource path of the backing VJOURNAL (None until first pushed).
    pub caldav_href: Option<&'a str>,
    /// Server-issued ETag of the last observed VJOURNAL revision.
    pub etag: Option<&'a str>,
    /// iCalendar UID of the backing VJOURNAL.
    pub uid: Option<&'a str>,
}

/// Row for a persisted EWS UserConfiguration object (MS-OXWSUSRCFG).
pub struct UserConfigRow {
    pub folder_id: String,
    pub name: String,
    pub dictionary: Option<String>,
    pub xml_data: Option<String>,
    pub binary_data: Option<String>,
    pub change_key: i64,
}

/// Why a durable GID reservation failed. `Exhausted` is a PERMANENT condition
/// (the mailbox has handed out its whole 48-bit space) and must surface as a
/// typed `NotEnoughMemory`, never as a retryable storage/`DiskError`.
#[derive(Debug)]
pub enum GidReserveError {
    Exhausted,
    Storage(crate::error::GatewayError),
}

impl std::fmt::Display for GidReserveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exhausted => f.write_str("the mailbox exhausted its 48-bit GID space"),
            Self::Storage(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for GidReserveError {}

impl Storage {
    /// Fetch a persisted UserConfiguration object by (owner, folder, name).
    pub async fn get_user_config(
        &self,
        owner: &str,
        folder_id: &str,
        name: &str,
    ) -> Result<Option<UserConfigRow>> {
        let row = sqlx::query(
            "SELECT folder_id, name, dictionary, xml_data, binary_data, change_key
             FROM user_config WHERE owner = ?1 AND folder_id = ?2 AND name = ?3",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(name)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("user_config query error: {}", e)))?;
        Ok(row.map(|r| UserConfigRow {
            folder_id: r.get(0),
            name: r.get(1),
            dictionary: r.get(2),
            xml_data: r.get(3),
            binary_data: r.get(4),
            change_key: r.get(5),
        }))
    }

    /// Insert or replace a UserConfiguration object, bumping change_key.
    /// Returns the new change_key.
    pub async fn put_user_config(
        &self,
        owner: &str,
        folder_id: &str,
        name: &str,
        dictionary: Option<&str>,
        xml_data: Option<&str>,
        binary_data: Option<&str>,
    ) -> Result<i64> {
        // Upsert and change_key readback must be one transaction: a
        // concurrent writer committing in between would let us read its
        // change_key instead of the one this call produced.
        let mut tx = sqlx::Acquire::begin(self.pool.as_ref())
            .await
            .map_err(|e| GatewayError::Storage(format!("user_config transaction error: {}", e)))?;
        sqlx::query(
            "INSERT INTO user_config (owner, folder_id, name, dictionary, xml_data, binary_data, change_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)
             ON CONFLICT(owner, folder_id, name) DO UPDATE SET
               dictionary = ?4, xml_data = ?5, binary_data = ?6,
               change_key = change_key + 1, updated_at = CURRENT_TIMESTAMP",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(name)
        .bind(dictionary)
        .bind(xml_data)
        .bind(binary_data)
        .execute(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("user_config upsert error: {}", e)))?;
        let row: (i64,) = sqlx::query_as(
            "SELECT change_key FROM user_config WHERE owner = ?1 AND folder_id = ?2 AND name = ?3",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(name)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| GatewayError::Storage(format!("user_config readback error: {}", e)))?;
        tx.commit()
            .await
            .map_err(|e| GatewayError::Storage(format!("user_config commit error: {}", e)))?;
        Ok(row.0)
    }

    /// Delete a UserConfiguration object. Returns true when a row existed.
    pub async fn delete_user_config(
        &self,
        owner: &str,
        folder_id: &str,
        name: &str,
    ) -> Result<bool> {
        let res = sqlx::query(
            "DELETE FROM user_config WHERE owner = ?1 AND folder_id = ?2 AND name = ?3",
        )
        .bind(owner)
        .bind(folder_id)
        .bind(name)
        .execute(self.pool.as_ref())
        .await
        .map_err(|e| GatewayError::Storage(format!("user_config delete error: {}", e)))?;
        Ok(res.rows_affected() > 0)
    }
}

#[cfg(test)]
mod concurrency_tests;
#[cfg(test)]
mod tests;
