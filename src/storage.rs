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
            .busy_timeout(Self::BUSY_TIMEOUT)
            .synchronous(SqliteSynchronous::Full)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(Self::POOL_SIZE)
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
mod tests {
    use super::*;

    async fn mem_storage() -> Storage {
        let storage = Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        storage
    }

    /// P2-1: `get_item_owner` filters on `server_id` ALONE, and the
    /// `UNIQUE(owner, server_id)` index cannot serve that predicate (its
    /// leftmost column is `owner`), so before `idx_item_map_server` the query
    /// scanned every row of the covering index. Pin the PLAN, not just the
    /// result: a dropped index would still answer correctly, only slowly.
    #[tokio::test]
    async fn item_map_server_index_serves_get_item_owner_as_a_seek() {
        let storage = mem_storage().await;
        let plan =
            sqlx::query("EXPLAIN QUERY PLAN SELECT owner FROM item_map WHERE server_id = ?1")
                .bind("srv-1")
                .fetch_all(storage.pool.as_ref())
                .await
                .expect("query plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect::<Vec<_>>();
        assert!(
            plan.iter().any(
                |step| step.contains("SEARCH item_map") && step.contains("idx_item_map_server")
            ),
            "a server_id-only lookup must seek idx_item_map_server: {plan:?}"
        );

        storage
            .upsert_item_map(
                "owner@example.com",
                "res-1",
                "res-1",
                "srv-1",
                "uid-1",
                "etag-1",
            )
            .await
            .expect("mapping stored");
        assert_eq!(
            storage.get_item_owner("srv-1").await.expect("owner lookup"),
            Some("owner@example.com".to_string())
        );
    }

    /// A reminder action is keyed by (owner, item, occurrence): a Dismiss is
    /// stored as `snooze_until = NULL`, a later Snooze for the same occurrence
    /// replaces it in place, another occurrence of the same item is
    /// independent, and the listing is owner-scoped.
    #[tokio::test]
    async fn reminder_state_is_per_occurrence_and_upserts() {
        let storage = mem_storage().await;
        let owner = "reminders@example.com";

        storage
            .set_reminder_state(owner, "item-1", "2026-03-01T08:45:00+00:00", None)
            .await
            .expect("dismiss recorded");
        let rows = storage.list_reminder_state(owner).await.expect("listing");
        assert_eq!(
            rows,
            vec![(
                "item-1".to_string(),
                "2026-03-01T08:45:00+00:00".to_string(),
                None
            )]
        );

        // A snooze of the SAME occurrence replaces the dismissal …
        storage
            .set_reminder_state(
                owner,
                "item-1",
                "2026-03-01T08:45:00+00:00",
                Some("2026-03-01T09:10:00+00:00"),
            )
            .await
            .expect("snooze recorded");
        // … and the next occurrence of the same item is a separate row.
        storage
            .set_reminder_state(owner, "item-1", "2026-03-02T08:45:00+00:00", None)
            .await
            .expect("next occurrence dismissed");
        let mut rows = storage.list_reminder_state(owner).await.expect("listing");
        rows.sort();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            (
                "item-1".to_string(),
                "2026-03-01T08:45:00+00:00".to_string(),
                Some("2026-03-01T09:10:00+00:00".to_string())
            )
        );
        assert_eq!(rows[1].2, None);
        // Another owner sees nothing.
        assert!(
            storage
                .list_reminder_state("other@example.com")
                .await
                .expect("listing")
                .is_empty()
        );
    }

    async fn journal_len(storage: &Storage, owner: &str) -> usize {
        storage
            .list_journal_since_seq(owner, 0)
            .await
            .expect("journal listing")
            .len()
    }

    /// The per-scope calendar delivery ledger isolates one SyncKey stream from
    /// another: identical `server_id`s under two `scope_id`s are independent, an
    /// upsert replaces the recorded ETag, a targeted delete removes one row, and
    /// a full clear drops only the named scope.
    #[tokio::test]
    async fn calendar_delivery_ledger_is_scoped_and_idempotent() {
        let storage = mem_storage().await;
        let owner = "ledger-user@example.com";

        // Same event delivered under two device scopes.
        storage
            .upsert_calendar_delivery(owner, "1::devA", "srv-1", "etagA")
            .await
            .expect("upsert A");
        storage
            .upsert_calendar_delivery(owner, "1::devB", "srv-1", "etagB")
            .await
            .expect("upsert B");

        let a = storage
            .list_calendar_deliveries(owner, "1::devA")
            .await
            .unwrap();
        let b = storage
            .list_calendar_deliveries(owner, "1::devB")
            .await
            .unwrap();
        assert_eq!(a.get("srv-1").map(String::as_str), Some("etagA"));
        assert_eq!(b.get("srv-1").map(String::as_str), Some("etagB"));

        // Re-delivering to A with a new ETag updates only A's row.
        storage
            .upsert_calendar_delivery(owner, "1::devA", "srv-1", "etagA2")
            .await
            .expect("re-upsert A");
        let a2 = storage
            .list_calendar_deliveries(owner, "1::devA")
            .await
            .unwrap();
        assert_eq!(a2.get("srv-1").map(String::as_str), Some("etagA2"));
        assert_eq!(a2.len(), 1, "upsert must not duplicate the row");
        let b2 = storage
            .list_calendar_deliveries(owner, "1::devB")
            .await
            .unwrap();
        assert_eq!(
            b2.get("srv-1").map(String::as_str),
            Some("etagB"),
            "another scope's row is untouched"
        );

        // Targeted delete removes only the named scope's row.
        storage
            .delete_calendar_delivery(owner, "1::devA", "srv-1")
            .await
            .expect("delete A row");
        assert!(
            storage
                .list_calendar_deliveries(owner, "1::devA")
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            storage
                .list_calendar_deliveries(owner, "1::devB")
                .await
                .unwrap()
                .len(),
            1
        );

        // A fresh prime (initial_prime=true) drops B's whole ledger inside the
        // same atomic commit that advances its SyncKey; A's rows are untouched.
        storage
            .upsert_calendar_delivery(owner, "1::devA", "srv-2", "etagA2")
            .await
            .expect("seed A row for isolation check");
        storage
            .commit_calendar_sync(
                owner,
                "1::devB",
                "key-new",
                Some("t"),
                Some(0),
                true,
                &[],
                &[],
            )
            .await
            .expect("prime commit B");
        assert!(
            storage
                .list_calendar_deliveries(owner, "1::devB")
                .await
                .unwrap()
                .is_empty(),
            "a prime must clear the scope's ledger"
        );
        assert_eq!(
            storage
                .list_calendar_deliveries(owner, "1::devA")
                .await
                .unwrap()
                .len(),
            1,
            "another scope's ledger survives B's prime clear"
        );
    }

    /// A JMAP delivery of an event that already has a REAL CalDAV href must not
    /// replace that href's ETag with a JMAP-derived token: the stored ETag is
    /// the `If-Match` for an EAS client Change/Delete, and a JMAP hash is
    /// meaningless to CalDAV (every conditional request would 412). The token
    /// this delivery used belongs in the per-scope ledger, which is what the
    /// delta compares.
    #[tokio::test]
    async fn commit_calendar_sync_keeps_dav_etag_with_its_href() {
        let storage = mem_storage().await;
        let owner = "etag-user@example.com";
        let scope = "1::dev";
        storage
            .upsert_item_map(owner, "dav-href", "dav-href", "srv-1", "uid-1", "dav-etag")
            .await
            .unwrap();

        let deliveries = [CalendarDeliveryWrite {
            server_id: "srv-1",
            resource_href: "jmap://calendar/a/e1",
            uid: "uid-1",
            etag: "jmap-hash",
        }];
        storage
            .commit_calendar_sync(
                owner,
                scope,
                "key-1",
                Some("tok"),
                Some(1),
                false,
                &deliveries,
                &[],
            )
            .await
            .expect("commit");

        let row = storage
            .get_ews_item_by_server_id(owner, "srv-1")
            .await
            .unwrap()
            .expect("row survives");
        assert_eq!(
            row.resource_href, "dav-href",
            "the real DAV href must win over the JMAP pseudo-href"
        );
        assert_eq!(
            row.etag.as_deref(),
            Some("dav-etag"),
            "the ETag must stay paired with the DAV href it belongs to"
        );
        let ledger = storage
            .list_calendar_deliveries(owner, scope)
            .await
            .unwrap();
        assert_eq!(
            ledger.get("srv-1").map(String::as_str),
            Some("jmap-hash"),
            "the delivery's own token is recorded in the scoped ledger"
        );
    }

    #[tokio::test]
    async fn normalize_caldav_path_is_idempotent_and_keeps_encoded_delimiters() {
        // Raw → escaped.
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/My Calendar/"),
            "/dav/cal/u/My%20Calendar"
        );
        // Already escaped → unchanged (no `%` → `%25` double-encoding).
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/My%20Calendar/"),
            "/dav/cal/u/My%20Calendar"
        );
        // An encoded delimiter survives, so a live collection is not mistaken
        // for deleted.
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/Side%2FProject"),
            "/dav/cal/u/Side%2FProject"
        );
        // A bare `%` is still escaped.
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/100%"),
            "/dav/cal/u/100%25"
        );
        // Braces are escaped by every URL parser, so a RAW stored href and an
        // ESCAPED discovered href must normalize to the SAME form.
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/Plan{A}"),
            "/dav/cal/u/Plan%7BA%7D"
        );
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/Plan%7BA%7D"),
            "/dav/cal/u/Plan%7BA%7D"
        );
        // Non-ASCII is UTF-8 percent-encoded, so a RAW stored href and an
        // ESCAPED discovered href normalize to the SAME form — the invariant
        // that keeps a live collection from being mistaken for deleted. (A
        // fully unescaped form would not round-trip `%C3%9C`.)
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/Kalender Ü"),
            "/dav/cal/u/Kalender%20%C3%9C"
        );
        assert_eq!(
            normalize_caldav_path("/dav/cal/u/Kalender%20%C3%9C"),
            "/dav/cal/u/Kalender%20%C3%9C"
        );
    }

    /// `commit_calendar_sync` writes the delivered ledger rows, the emitted
    /// `<Delete>` removals, the new SyncKey + token and the watermark as ONE
    /// unit, so the ledger can never advance ahead of the SyncKey the client is
    /// told (the P1 fix): after the commit a later Sync sees exactly the state
    /// the client was handed.
    #[tokio::test]
    async fn commit_calendar_sync_records_deliveries_and_sync_key_atomically() {
        let storage = mem_storage().await;
        let owner = "commit-user@example.com";
        let scope = "1::dev";

        // Pre-existing item that this response deletes.
        storage
            .upsert_item_map(owner, "h-old", "h-old", "srv-old", "uid-old", "e0")
            .await
            .unwrap();
        storage
            .upsert_calendar_delivery(owner, scope, "srv-old", "e0")
            .await
            .unwrap();

        let deliveries = [CalendarDeliveryWrite {
            server_id: "srv-new",
            resource_href: "h-new",
            uid: "uid-new",
            etag: "e1",
        }];
        storage
            .commit_calendar_sync(
                owner,
                scope,
                "key-1",
                Some("tok"),
                Some(42),
                false,
                &deliveries,
                &["srv-old"],
            )
            .await
            .expect("commit");

        assert_eq!(
            storage.get_sync_key(owner, scope).await.unwrap(),
            Some(("key-1".to_string(), Some("tok".to_string())))
        );
        let ledger = storage
            .list_calendar_deliveries(owner, scope)
            .await
            .unwrap();
        assert_eq!(ledger.get("srv-new").map(String::as_str), Some("e1"));
        assert!(
            !ledger.contains_key("srv-old"),
            "the deleted event's ledger row is removed in the same commit"
        );
        let items = storage.list_ews_items(owner, 100, 0).await.unwrap();
        assert!(items.iter().any(|i| i.server_id == "srv-new"));
        assert!(
            !items.iter().any(|i| i.server_id == "srv-old"),
            "the deleted event's item_map row is removed in the same commit"
        );

        // The delivery ALSO journals an `op='upsert'` row (the invariant
        // `upsert_item_map` upholds) so every change-detection consumer sees it:
        // `list_changes_since_seq` (Ping, GetItemEstimate) and
        // `list_journal_since_seq` (EWS SyncFolderItems).
        assert!(
            storage
                .list_journal_since_seq(owner, 0)
                .await
                .unwrap()
                .iter()
                .any(|r| r.server_id == "srv-new" && r.op == "upsert"),
            "a delivered event must journal an upsert row (EWS path)"
        );
        assert!(
            storage
                .list_changes_since_seq(owner, 0, 100)
                .await
                .unwrap()
                .iter()
                .any(|i| i.server_id == "srv-new"),
            "a delivered event must journal an upsert row (Ping/GetItemEstimate path)"
        );
        // A held watermark (clipped window) is stored verbatim.
        assert_eq!(
            storage.journal_watermark(owner, scope).await.unwrap(),
            Some(42)
        );

        // A full drain (journal_seq None) instead advances the watermark to the
        // journal head AS OF the commit — covering the just-written delivery
        // row, so the device is not woken by the very rows it delivered.
        storage
            .commit_calendar_sync(owner, scope, "key-2", Some("tok2"), None, false, &[], &[])
            .await
            .expect("full-drain commit");
        assert_eq!(
            storage.journal_watermark(owner, scope).await.unwrap(),
            Some(storage.get_latest_change_seq().await.unwrap())
        );
    }

    #[tokio::test]
    async fn prune_change_journal_removes_rows_below_all_watermarks() {
        let storage = mem_storage().await;
        let owner = "prune-user@example.com";
        for i in 0..5 {
            storage
                .upsert_item_map(
                    owner,
                    &format!("http://cal/{i}"),
                    "calendar/",
                    &format!("cal-{i}"),
                    &format!("uid-{i}"),
                    "e",
                )
                .await
                .expect("journal upsert");
        }
        assert_eq!(journal_len(&storage, owner).await, 5);

        // Oldest device syncs at seq 3; everything at/below it is unreadable.
        storage
            .set_sync_key(owner, "1::device-b", "key-b", Some("seq:3"))
            .await
            .expect("store watermark");
        storage
            .set_sync_key(owner, "1::device-a", "key-a", Some("seq:5"))
            .await
            .expect("store watermark");
        // A non-seq token (JMAP state on the email folder) must not confuse
        // the watermark scan.
        storage
            .set_sync_key(owner, "4::device-a", "key-e", Some("s-1234"))
            .await
            .expect("store JMAP token");

        let removed = storage
            .prune_change_journal(owner)
            .await
            .expect("prune must succeed");
        assert_eq!(removed, 3, "rows 1..=3 are below every device watermark");
        assert_eq!(journal_len(&storage, owner).await, 2);

        // Ids keep advancing — AUTOINCREMENT never reuses pruned ids.
        storage
            .upsert_item_map(owner, "http://cal/9", "calendar/", "cal-9", "uid-9", "e9")
            .await
            .expect("journal upsert");
        assert_eq!(
            storage.get_latest_change_seq().await.expect("head"),
            6,
            "journal ids remain monotonic after pruning"
        );
    }

    #[tokio::test]
    async fn prune_change_journal_without_watermark_keeps_everything() {
        let storage = mem_storage().await;
        let owner = "never-synced@example.com";
        storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        // Malformed seq-shaped token (no digits) must also block pruning.
        storage
            .set_sync_key(owner, "1::dev", "key", Some("seq:"))
            .await
            .expect("store malformed watermark");
        assert_eq!(
            storage.prune_change_journal(owner).await.expect("prune"),
            0,
            "no usable watermark => full journal retained for restart replay"
        );
        assert_eq!(journal_len(&storage, owner).await, 1);
    }

    #[tokio::test]
    async fn prune_change_journals_only_touches_the_owning_mailbox() {
        let storage = mem_storage().await;
        for i in 0..3 {
            storage
                .upsert_item_map(
                    "a@example.com",
                    &format!("h{i}a"),
                    "calendar/",
                    &format!("a-{i}"),
                    "u",
                    "e",
                )
                .await
                .expect("journal a");
            storage
                .upsert_item_map(
                    "b@example.com",
                    &format!("h{i}b"),
                    "calendar/",
                    &format!("b-{i}"),
                    "u",
                    "e",
                )
                .await
                .expect("journal b");
        }
        storage
            .set_sync_key("a@example.com", "1::dev", "key", Some("seq:100"))
            .await
            .expect("watermark a");
        // b has no watermark: fully retained.
        let removed = storage.prune_change_journals().await.expect("prune all");
        assert_eq!(removed, 3, "only owner a's rows are removable");
        assert_eq!(journal_len(&storage, "b@example.com").await, 3);
    }

    #[tokio::test]
    async fn journal_watermark_combines_seq_token_and_column() {
        let storage = mem_storage().await;
        let owner = "wm-user@example.com";

        // No row at all.
        assert_eq!(
            storage
                .journal_watermark(owner, "1::dev")
                .await
                .expect("watermark query"),
            None
        );

        // Column-only watermark (provider state token — e.g. JMAP query_state).
        storage
            .set_sync_key(owner, "1::dev", "key", Some("query-state-x"))
            .await
            .expect("sync key");
        storage
            .set_journal_watermark(owner, "1::dev", 5)
            .await
            .expect("watermark");
        assert_eq!(
            storage
                .journal_watermark(owner, "1::dev")
                .await
                .expect("watermark query"),
            Some(5)
        );

        // Both present: the higher value wins (a stale seq token must not
        // resurrect already-journaled rows).
        storage
            .set_sync_key(owner, "1::dev", "key2", Some("seq:3"))
            .await
            .expect("sync key");
        assert_eq!(
            storage
                .journal_watermark(owner, "1::dev")
                .await
                .expect("watermark query"),
            Some(5)
        );
        // And seq tokens still count when higher than the column.
        storage
            .set_sync_key(owner, "1::dev", "key3", Some("seq:9"))
            .await
            .expect("sync key");
        assert_eq!(
            storage
                .journal_watermark(owner, "1::dev")
                .await
                .expect("watermark query"),
            Some(9)
        );
    }

    /// §16: pruning records the deleted floor per owner, and a sync resuming
    /// from below it is detected as stale (its delta window is gone). A
    /// watermark at exactly the floor is intact; the recorded floor only ever
    /// advances.
    #[tokio::test]
    async fn prune_records_floor_and_detects_stale_windows() {
        let storage = mem_storage().await;
        let owner = "stale-wm@example.com";
        for i in 0..5 {
            storage
                .upsert_item_map(
                    owner,
                    &format!("http://cal/{i}"),
                    "calendar/",
                    &format!("cal-{i}"),
                    &format!("uid-{i}"),
                    "e",
                )
                .await
                .expect("journal upsert");
        }

        // Nothing pruned yet: every position is replayable.
        assert_eq!(storage.pruned_through(owner).await.expect("floor"), 0);
        assert!(
            !storage
                .journal_window_stale(owner, 0)
                .await
                .expect("stale check")
        );

        // Oldest device syncs at seq 3; everything at/below it is pruned.
        storage
            .set_sync_key(owner, "1::dev", "key", Some("seq:3"))
            .await
            .expect("watermark");
        assert_eq!(storage.prune_change_journal(owner).await.expect("prune"), 3);
        assert_eq!(
            storage.pruned_through(owner).await.expect("floor"),
            3,
            "the deleted floor is recorded"
        );

        // A watermark below the floor can no longer reconstruct its delta.
        assert!(
            storage
                .journal_window_stale(owner, 0)
                .await
                .expect("stale check"),
            "seq 0 is below the pruned floor"
        );
        assert!(
            storage
                .journal_window_stale(owner, 2)
                .await
                .expect("stale check"),
            "seq 2 is below the pruned floor"
        );
        // Exactly at the floor the window is intact (rows > floor remain).
        assert!(
            !storage
                .journal_window_stale(owner, 3)
                .await
                .expect("stale check")
        );
        assert!(
            !storage
                .journal_window_stale(owner, 9)
                .await
                .expect("stale check")
        );

        // A later, LOWER-but-positive floor (a fresh device syncing from a low
        // position) must not erase the recorded high-water mark. A `seq:0`
        // watermark would make the second prune's floor 0 and never exercise
        // the `MAX` conflict update, so use a positive value strictly below 3.
        storage
            .set_sync_key(owner, "2::fresh", "k2", Some("seq:1"))
            .await
            .expect("fresh watermark");
        // Rows at id <= 1 were already removed by the first prune, so this one
        // deletes nothing new; the floor upsert still runs and must not lower
        // the recorded high-water mark.
        assert_eq!(
            storage
                .prune_change_journal(owner)
                .await
                .expect("prune again"),
            0,
            "the second prune has no new rows to remove"
        );
        assert_eq!(
            storage.pruned_through(owner).await.expect("floor"),
            3,
            "the recorded floor is monotonic under a lower positive floor"
        );
        assert!(
            storage
                .journal_window_stale(owner, 1)
                .await
                .expect("stale check"),
            "seq 1 is still below the retained floor of 3"
        );
    }

    /// §16: pruning that cannot run (no watermark) must not fabricate a floor;
    /// the full journal stays replayable and no window is reported stale.
    #[tokio::test]
    async fn prune_without_watermark_leaves_floor_unset() {
        let storage = mem_storage().await;
        let owner = "no-wm@example.com";
        storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        assert_eq!(storage.prune_change_journal(owner).await.expect("prune"), 0);
        assert_eq!(storage.pruned_through(owner).await.expect("floor"), 0);
        assert!(
            !storage
                .journal_window_stale(owner, 0)
                .await
                .expect("stale check"),
            "nothing pruned => nothing stale"
        );
    }

    #[tokio::test]
    async fn prune_respects_journal_seq_column_watermarks() {
        let storage = mem_storage().await;
        let owner = "col-wm@example.com";
        for i in 0..4 {
            storage
                .upsert_item_map(
                    owner,
                    &format!("http://cal/{i}"),
                    "calendar/",
                    &format!("cal-{i}"),
                    &format!("uid-{i}"),
                    "e",
                )
                .await
                .expect("journal upsert");
        }
        // Provider-state token plus a column watermark at 2: rows 1..=2 are
        // unreachable and prunable even though no `seq:` token exists.
        storage
            .set_sync_key(owner, "1::dev", "key", Some("jmap-query-state"))
            .await
            .expect("sync key");
        storage
            .set_journal_watermark(owner, "1::dev", 2)
            .await
            .expect("watermark");
        assert_eq!(storage.prune_change_journal(owner).await.expect("prune"), 2);
        assert_eq!(journal_len(&storage, owner).await, 2);
    }

    /// §16: the conditional cursor clear only removes the exact cursor it was
    /// asked to abandon; a cursor advanced (or replaced by a new prime) in the
    /// meantime is left intact, so a concurrent prime's continuation window is
    /// never dropped by a stale-watermark guard.
    #[tokio::test]
    async fn clear_local_sync_cursor_if_is_compare_and_set() {
        let storage = mem_storage().await;
        let owner = "cas-cursor@example.com";
        let coll = "3::dev";
        storage
            .set_local_sync_cursor(owner, coll, "task-010", 7)
            .await
            .expect("persist cursor");

        // A mismatch (stale observed key) leaves the cursor untouched.
        storage
            .clear_local_sync_cursor_if(owner, coll, "task-005", 7)
            .await
            .expect("conditional clear");
        assert_eq!(
            storage
                .get_local_sync_cursor(owner, coll)
                .await
                .expect("read"),
            Some(("task-010".to_string(), 7)),
            "a stale expected key must not clear a newer cursor"
        );
        // A mismatch on base_seq also leaves it intact.
        storage
            .clear_local_sync_cursor_if(owner, coll, "task-010", 6)
            .await
            .expect("conditional clear");
        assert!(
            storage
                .get_local_sync_cursor(owner, coll)
                .await
                .expect("read")
                .is_some(),
            "a stale expected base_seq must not clear the cursor"
        );
        // An exact match clears it.
        storage
            .clear_local_sync_cursor_if(owner, coll, "task-010", 7)
            .await
            .expect("conditional clear");
        assert!(
            storage
                .get_local_sync_cursor(owner, coll)
                .await
                .expect("read")
                .is_none(),
            "an exact match must clear the cursor"
        );
    }

    /// §16: the keyset enumeration used to re-prime a pruned client lists live
    /// `item_map` rows in server_id order, strictly after the cursor, bounded
    /// by the limit.
    #[tokio::test]
    async fn list_changes_after_server_id_paginates_live_set() {
        let storage = mem_storage().await;
        let owner = "keyset@example.com";
        for id in ["a", "b", "c", "d"] {
            storage
                .upsert_item_map(
                    owner,
                    &format!("http://cal/{id}"),
                    "calendar/",
                    id,
                    &format!("uid-{id}"),
                    "e",
                )
                .await
                .expect("upsert");
        }
        let all = storage
            .list_changes_after_server_id(owner, None, 10)
            .await
            .expect("list");
        let ids: Vec<&str> = all.iter().map(|r| r.server_id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c", "d"], "server_id ASC order");

        let page = storage
            .list_changes_after_server_id(owner, Some("b"), 10)
            .await
            .expect("list");
        let ids: Vec<&str> = page.iter().map(|r| r.server_id.as_str()).collect();
        assert_eq!(ids, ["c", "d"], "strictly after the cursor");

        let limited = storage
            .list_changes_after_server_id(owner, None, 2)
            .await
            .expect("list");
        let ids: Vec<&str> = limited.iter().map(|r| r.server_id.as_str()).collect();
        assert_eq!(ids, ["a", "b"], "bounded by the limit");
    }

    #[tokio::test]
    async fn local_sync_cursor_roundtrips_base_seq() {
        // Continuation windows read the journal base captured when the
        // initial sync started, so the cursor must persist and return it.
        let storage = mem_storage().await;
        let owner = "cursor-base@example.com";
        let coll = "7::dev";
        assert!(
            storage
                .get_local_sync_cursor(owner, coll)
                .await
                .expect("cursor read")
                .is_none()
        );
        storage
            .set_local_sync_cursor(owner, coll, "task-003", 42)
            .await
            .expect("cursor write");
        assert_eq!(
            storage
                .get_local_sync_cursor(owner, coll)
                .await
                .expect("cursor read"),
            Some(("task-003".to_string(), 42))
        );
        // Re-pointing the keyset cursor keeps updating base_seq atomically.
        storage
            .set_local_sync_cursor(owner, coll, "task-007", 42)
            .await
            .expect("cursor update");
        assert_eq!(
            storage
                .get_local_sync_cursor(owner, coll)
                .await
                .expect("cursor read"),
            Some(("task-007".to_string(), 42))
        );
        storage
            .clear_local_sync_cursor(owner, coll)
            .await
            .expect("cursor clear");
        assert!(
            storage
                .get_local_sync_cursor(owner, coll)
                .await
                .expect("cursor read")
                .is_none()
        );
    }

    #[tokio::test]
    async fn list_tasks_after_honors_limit_for_windowed_fetch() {
        // The continuation window asks for window + 1 rows to detect
        // <MoreAvailable/>; the storage layer must honor the bound instead of
        // loading the whole remaining set.
        let storage = mem_storage().await;
        let owner = "keyset-limit@example.com";
        for i in 0..5 {
            storage
                .upsert_task(
                    owner,
                    &format!("task-{i:03}"),
                    &TaskFields {
                        subject: Some(&format!("Task {i}")),
                        ..Default::default()
                    },
                )
                .await
                .expect("seed task");
        }

        let from_start = storage
            .list_tasks_after(owner, None, 3)
            .await
            .expect("keyset query");
        assert_eq!(from_start.len(), 3);
        assert_eq!(from_start[0].server_id, "task-000");
        assert_eq!(from_start[2].server_id, "task-002");

        let resumed = storage
            .list_tasks_after(owner, Some("task-002"), 3)
            .await
            .expect("keyset query");
        assert_eq!(resumed.len(), 2, "only the remaining rows exist");
        assert_eq!(resumed[0].server_id, "task-003");

        let exact = storage
            .list_tasks_after(owner, None, 5)
            .await
            .expect("keyset query");
        assert_eq!(exact.len(), 5, "a limit past the set size returns all rows");

        let oversized = storage
            .list_tasks_after(owner, None, 10)
            .await
            .expect("keyset query");
        assert_eq!(oversized.len(), 5);
    }

    #[tokio::test]
    async fn init_schema_migrates_pre_base_seq_cursors() {
        // Databases created before the base_seq column carried windowed
        // initial-sync cursors without the journal base; opening them must
        // add the column (defaulting legacy rows to 0) and keep them usable.
        let dir = std::env::temp_dir().join(format!(
            "gateway-storage-cursor-migrate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());

        // Pre-create local_sync_cursor in its pre-migration shape.
        {
            let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
            sqlx::query(
                "CREATE TABLE local_sync_cursor (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    last_key TEXT NOT NULL,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, collection_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy cursor table");
            sqlx::query(
                "INSERT INTO local_sync_cursor (owner, collection_id, last_key) VALUES ('o', '7::dev', 'task-042')",
            )
            .execute(&pool)
            .await
            .expect("legacy cursor row");
            pool.close().await;
        }

        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init migrates");
        // Running init twice must be safe (column now present).
        storage.init_schema().await.expect("re-init idempotent");
        assert_eq!(
            storage
                .get_local_sync_cursor("o", "7::dev")
                .await
                .expect("cursor after migration"),
            Some(("task-042".to_string(), 0)),
            "legacy cursor rows survive with the base_seq default"
        );
        // The migrated cursor stays fully functional.
        storage
            .set_local_sync_cursor("o", "7::dev", "task-050", 9)
            .await
            .expect("cursor update after migration");
        assert_eq!(
            storage
                .get_local_sync_cursor("o", "7::dev")
                .await
                .expect("cursor read"),
            Some(("task-050".to_string(), 9))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn init_schema_migrates_pre_journal_seq_databases() {
        let dir =
            std::env::temp_dir().join(format!("gateway-storage-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());

        // Pre-create sync_state in its pre-migration shape (no journal_seq).
        {
            let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
            sqlx::query(
                "CREATE TABLE sync_state (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    sync_key TEXT NOT NULL,
                    token TEXT,
                    protocol_version TEXT DEFAULT '16.1',
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, collection_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy table");
            sqlx::query(
                "INSERT INTO sync_state (owner, collection_id, sync_key, token) VALUES ('o', 'c', 'k', 'seq:4')",
            )
            .execute(&pool)
            .await
            .expect("legacy row");
            pool.close().await;
        }

        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init migrates");
        // Running init twice must be safe (column now present).
        storage.init_schema().await.expect("re-init idempotent");
        assert_eq!(
            storage
                .journal_watermark("o", "c")
                .await
                .expect("watermark after migration"),
            Some(4),
            "existing rows survive the migration"
        );
        storage
            .set_journal_watermark("o", "c", 7)
            .await
            .expect("watermark after migration");
        assert_eq!(
            storage
                .journal_watermark("o", "c")
                .await
                .expect("watermark after migration"),
            Some(7)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn init_schema_migrates_pre_backend_task_note_columns() {
        let dir = std::env::temp_dir().join(format!(
            "gateway-storage-tasknote-migrate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());

        // Pre-create task_map/note_map in their true pre-§15 shape (the DDL as
        // it stood before this PR): every projected column present, but no
        // caldav_href/etag/uid. The href/uid indexes must NOT be declared as
        // top-level CREATE INDEX statements in the schema file, or schema
        // execution would abort with "no such column" here before the ALTERs.
        {
            let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
            sqlx::query(
                "CREATE TABLE task_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    subject TEXT,
                    importance INTEGER,
                    sensitivity INTEGER,
                    start_date TEXT,
                    due_date TEXT,
                    utc_start_date TEXT,
                    utc_due_date TEXT,
                    complete INTEGER NOT NULL DEFAULT 0,
                    date_completed TEXT,
                    reminder_set INTEGER NOT NULL DEFAULT 0,
                    reminder_time TEXT,
                    categories TEXT,
                    body TEXT,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy task_map");
            sqlx::query(
                "CREATE TABLE note_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    subject TEXT,
                    message_class TEXT,
                    body TEXT,
                    categories TEXT,
                    last_modified_date TEXT,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy note_map");
            for table in ["task_map", "note_map"] {
                sqlx::query(&format!(
                    "INSERT INTO {table} (owner, server_id, subject) VALUES ('o', 's-1', 'legacy')"
                ))
                .execute(&pool)
                .await
                .expect("legacy row");
            }
            pool.close().await;
        }

        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init migrates");
        // Running init twice must be safe (columns now present).
        storage.init_schema().await.expect("re-init idempotent");

        // The three backend-identity columns now exist and the legacy row
        // survives with NULL identity (pushed by the first reconcile).
        let task = storage
            .get_task("o", "s-1")
            .await
            .expect("task read")
            .expect("legacy task survives");
        assert!(task.caldav_href.is_none());
        assert!(task.etag.is_none());
        assert!(task.uid.is_none());
        let note = storage
            .get_note("o", "s-1")
            .await
            .expect("note read")
            .expect("legacy note survives");
        assert!(note.caldav_href.is_none());

        // The href/uid indexes exist on both tables.
        for table in ["task_map", "note_map"] {
            let indexes: Vec<String> = sqlx::query(&format!("PRAGMA index_list({table})"))
                .fetch_all(storage.pool.as_ref())
                .await
                .expect("index list")
                .iter()
                .map(|row| row.get::<String, _>("name"))
                .collect();
            assert!(
                indexes.iter().any(|n| n == &format!("idx_{table}_href")),
                "{table} must have the href index: {indexes:?}"
            );
            assert!(
                indexes.iter().any(|n| n == &format!("idx_{table}_uid")),
                "{table} must have the uid index: {indexes:?}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A database created before the per-scope calendar delivery ledger existed
    /// must gain `calendar_delivery_map` on the next `init_schema` (the table is
    /// declared with `CREATE TABLE IF NOT EXISTS`, so it is created on any open
    /// that lacks it), and the re-init must stay idempotent.
    #[tokio::test]
    async fn init_schema_adds_calendar_delivery_map_to_legacy_db() {
        let dir =
            std::env::temp_dir().join(format!("gateway-storage-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());

        // Pre-create just `item_map` (a pre-ledger database shape) with a row.
        {
            let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
            sqlx::query(
                "CREATE TABLE item_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    caldav_href TEXT,
                    resource_href TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    uid TEXT,
                    etag TEXT,
                    instance_id TEXT,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy item_map");
            sqlx::query(
                "INSERT INTO item_map (owner, resource_href, server_id) VALUES ('o', 'href', 'srv-1')",
            )
            .execute(&pool)
            .await
            .expect("legacy row");
            pool.close().await;
        }

        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init migrates");
        storage.init_schema().await.expect("re-init idempotent");

        // The ledger table now exists and is usable; the legacy item_map row
        // survives untouched.
        storage
            .upsert_calendar_delivery("o", "1::dev", "srv-1", "etag")
            .await
            .expect("ledger usable after migration");
        assert_eq!(
            storage
                .list_calendar_deliveries("o", "1::dev")
                .await
                .expect("ledger read")
                .get("srv-1")
                .map(String::as_str),
            Some("etag")
        );
        assert!(
            storage
                .get_ews_item_by_server_id("o", "srv-1")
                .await
                .expect("item read")
                .is_some(),
            "the pre-existing item_map row must survive the migration"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A database created before `pending_folder_prune` existed must gain the
    /// table on `init_schema` (CREATE TABLE IF NOT EXISTS), be re-initialisable
    /// idempotently, and have the deferred-prune API usable afterwards.
    #[tokio::test]
    async fn init_schema_adds_pending_folder_prune_to_legacy_db() {
        let dir = std::env::temp_dir().join(format!(
            "gateway-storage-prune-migrate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());

        // Pre-create just `folder_map` (a pre-v13 database shape) with a row.
        {
            let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
            sqlx::query(
                "CREATE TABLE folder_map (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    server_id TEXT NOT NULL,
                    parent_id TEXT NOT NULL DEFAULT '0',
                    display_name TEXT NOT NULL,
                    folder_type INTEGER NOT NULL DEFAULT 12,
                    backend_kind TEXT NOT NULL DEFAULT 'jmap',
                    backend_id TEXT NOT NULL,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, server_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy folder_map");
            sqlx::query(
                "INSERT INTO folder_map (owner, server_id, display_name, backend_id) \
                 VALUES ('o', 'mb-1', 'Legacy', 'mb-1')",
            )
            .execute(&pool)
            .await
            .expect("legacy row");
            pool.close().await;
        }

        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init migrates");
        storage.init_schema().await.expect("re-init idempotent");

        // The deferred-prune API is usable and the legacy mapping survives.
        storage
            .record_pending_folder_prunes("o", &["mb-1".to_string()])
            .await
            .expect("record after migration");
        assert_eq!(
            storage
                .list_pending_folder_prunes("o")
                .await
                .expect("list after migration"),
            vec!["mb-1".to_string()]
        );
        assert_eq!(
            storage
                .reconcile_pending_folder_prunes(
                    "o",
                    &["mb-1".to_string()],
                    &std::collections::HashSet::new()
                )
                .await
                .expect("drain after migration"),
            1
        );
        assert!(
            storage
                .get_folder("o", "mb-1")
                .await
                .expect("folder read")
                .is_none(),
            "the drained prune must remove the legacy mapping row"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn email_keyword_baseline_rows_roundtrip_and_scan_position() {
        let storage = Storage::new("sqlite::memory:").await.expect("open db");
        storage.init_schema().await.expect("schema init");
        let owner = "u@example.com";
        let coll = "2::dev-1";

        // No rows yet: baseline absent, position starts at 0.
        assert!(
            storage
                .get_email_keyword_baseline(owner, coll)
                .await
                .expect("baseline read")
                .is_none()
        );
        assert_eq!(
            storage
                .get_email_keyword_scan_position(owner, coll)
                .await
                .expect("position read"),
            0
        );

        // Incremental upserts land as one row per message.
        storage
            .upsert_email_keyword(owner, coll, "m1", &["$seen".to_string()])
            .await
            .expect("upsert m1");
        storage
            .upsert_email_keyword(owner, coll, "m2", &[])
            .await
            .expect("upsert m2");
        assert_eq!(
            storage
                .get_email_keyword(owner, coll, "m1")
                .await
                .expect("get m1"),
            Some(vec!["$seen".to_string()])
        );
        // Upsert replaces rather than duplicating.
        storage
            .upsert_email_keyword(
                owner,
                coll,
                "m1",
                &["$seen".to_string(), "$flagged".to_string()],
            )
            .await
            .expect("re-upsert m1");
        assert_eq!(
            storage
                .get_email_keyword(owner, coll, "m1")
                .await
                .expect("get m1 again"),
            Some(vec!["$seen".to_string(), "$flagged".to_string()])
        );

        // The JSON baseline view assembles the per-message rows.
        let json = storage
            .get_email_keyword_baseline(owner, coll)
            .await
            .expect("baseline read")
            .expect("baseline present");
        let map: std::collections::BTreeMap<String, Vec<String>> =
            serde_json::from_str(&json).expect("baseline json");
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("m1").map(Vec::as_slice),
            Some(["$seen".to_string(), "$flagged".to_string()].as_slice())
        );

        // Whole-baseline replace clears dropped ids.
        storage
            .set_email_keyword_baseline(owner, coll, "{\"m3\":[\"$seen\"]}")
            .await
            .expect("replace baseline");
        assert!(
            storage
                .get_email_keyword(owner, coll, "m1")
                .await
                .expect("get m1 after replace")
                .is_none()
        );
        assert_eq!(
            storage
                .get_email_keyword(owner, coll, "m3")
                .await
                .expect("get m3"),
            Some(vec!["$seen".to_string()])
        );

        // Incremental delete drops a single row.
        storage
            .delete_email_keyword(owner, coll, "m3")
            .await
            .expect("delete m3");
        assert!(
            storage
                .get_email_keyword(owner, coll, "m3")
                .await
                .expect("get m3 after delete")
                .is_none()
        );

        // The rotating scan position round-trips and is collection-scoped.
        storage
            .set_email_keyword_scan_position(owner, coll, 1500)
            .await
            .expect("set position");
        assert_eq!(
            storage
                .get_email_keyword_scan_position(owner, coll)
                .await
                .expect("position read"),
            1500
        );
        assert_eq!(
            storage
                .get_email_keyword_scan_position(owner, "2::dev-2")
                .await
                .expect("other collection position"),
            0,
            "scan position is scoped per collection"
        );
    }

    /// A decode failure on a baseline row is a READ ERROR, not a missing row:
    /// `get_email_keyword` must return `Err`, so the caller cannot mistake it
    /// for "no baseline yet" and swallow a flag change.
    #[tokio::test]
    async fn get_email_keyword_propagates_decode_errors() {
        let storage = mem_storage().await;
        let owner = "decode@example.com";
        let coll = "2::dev-1";
        // A BLOB in the TEXT-affinity column cannot decode as `String`; SQLite
        // preserves BLOBs, so this reliably triggers the decode error.
        sqlx::query(
            "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json) \
             VALUES (?1, ?2, 'm1', x'00ff')",
        )
        .bind(owner)
        .bind(coll)
        .execute(storage.pool())
        .await
        .expect("seed blob row");
        assert!(
            storage.get_email_keyword(owner, coll, "m1").await.is_err(),
            "a decode failure must surface as Err, never a missing row"
        );
    }

    /// A row whose `keywords_json` is valid TEXT but not valid JSON is a READ
    /// ERROR too: treating it as `None` would re-capture the live keywords and
    /// silently swallow a flag-only change.
    #[tokio::test]
    async fn get_email_keyword_propagates_malformed_json() {
        let storage = mem_storage().await;
        let owner = "malformed@example.com";
        let coll = "2::dev-1";
        sqlx::query(
            "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json) \
             VALUES (?1, ?2, 'm1', 'not json')",
        )
        .bind(owner)
        .bind(coll)
        .execute(storage.pool())
        .await
        .expect("seed malformed row");
        assert!(
            storage.get_email_keyword(owner, coll, "m1").await.is_err(),
            "malformed baseline JSON must surface as Err, never a missing row"
        );
    }

    /// `upsert_folder_journaled` writes the folder mapping AND its
    /// folder-hierarchy journal row in ONE transaction, so an already-primed
    /// FolderSync can always learn about a create/rename. The atomic
    /// `delete_folders_journaled` mirrors this for deletes.
    #[tokio::test]
    async fn folder_mutations_journal_atomically_with_the_mapping() {
        let storage = mem_storage().await;
        let owner = "folders@example.com";

        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Inbox sub",
                    folder_type: 1,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .expect("journaled upsert");
        let row = storage
            .get_folder(owner, "mb-1")
            .await
            .expect("get folder")
            .expect("folder row present");
        assert_eq!(row.display_name, "Inbox sub");
        let journal = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("folder journal");
        assert_eq!(journal.len(), 1, "one folder-add journal row");
        assert_eq!(journal[0].op, "folder-add");
        assert_eq!(journal[0].server_id, "mb-1");

        // A rename journals a folder-update row alongside the mapping rewrite.
        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Renamed",
                    folder_type: 1,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-update",
            )
            .await
            .expect("journaled update");
        assert_eq!(
            storage
                .get_folder(owner, "mb-1")
                .await
                .expect("get folder")
                .expect("folder row")
                .display_name,
            "Renamed"
        );
        let journal = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("folder journal");
        assert_eq!(journal.len(), 2);
        assert_eq!(journal[1].op, "folder-update");

        // The atomic delete removes the mapping AND journals every removed id.
        storage
            .delete_folders_journaled(owner, &["mb-1".to_string()])
            .await
            .expect("journaled delete");
        assert!(
            storage
                .get_folder(owner, "mb-1")
                .await
                .expect("get folder")
                .is_none(),
            "the mapping is gone"
        );
        let journal = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("folder journal");
        assert_eq!(journal.len(), 3);
        assert_eq!(journal[2].op, "folder-delete");
        assert_eq!(journal[2].server_id, "mb-1");
    }

    /// If the journal insert fails the WHOLE transaction must roll back: the
    /// mapping is not written and the caller sees an error, so a mutation can
    /// never be acknowledged without a durable journal row an already-primed
    /// device can learn about. A regression that wrote the mapping first (or
    /// outside the transaction) would leave the row behind and pass a
    /// happy-path-only test.
    #[tokio::test]
    async fn upsert_folder_journaled_rolls_back_mapping_when_journal_insert_fails() {
        let storage = mem_storage().await;
        let owner = "rollback@example.com";
        // Force every `change_journal` insert to abort, so the journal half of
        // the transaction fails after the `folder_map` upsert has run.
        sqlx::query(
            "CREATE TRIGGER fail_folder_journal BEFORE INSERT ON change_journal \
             BEGIN SELECT RAISE(ABORT, 'journal insert refused'); END",
        )
        .execute(storage.pool())
        .await
        .expect("install failing trigger");

        let err = storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Rollback",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await;
        assert!(err.is_err(), "a failed journal insert must surface as Err");
        assert!(
            storage
                .get_folder(owner, "mb-1")
                .await
                .expect("get folder")
                .is_none(),
            "the mapping must roll back with the failed journal insert"
        );
        assert!(
            storage
                .list_folder_journal_since(owner, 0, i64::MAX)
                .await
                .expect("folder journal")
                .is_empty(),
            "no journal row may survive a rolled-back mutation"
        );
    }

    #[tokio::test]
    async fn init_schema_migrates_pre_bounded_keyword_baseline() {
        // Databases created before the bounded flag scan stored the keyword
        // baseline as one JSON blob per collection (`baseline_json`). Opening
        // them must reshape the table to one row per message and expand each
        // stored map, so the delta's per-id upsert path works afterwards.
        let dir = std::env::temp_dir().join(format!(
            "gateway-storage-keyword-migrate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());

        {
            let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
            sqlx::query(
                "CREATE TABLE email_keyword_baseline (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    collection_id TEXT NOT NULL,
                    baseline_json TEXT NOT NULL,
                    updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, collection_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy baseline table");
            sqlx::query(
                "INSERT INTO email_keyword_baseline (owner, collection_id, baseline_json)
                 VALUES ('o@example.com', '2::dev-1', '{\"m1\":[\"$seen\"],\"m2\":[]}')",
            )
            .execute(&pool)
            .await
            .expect("legacy baseline row");
            pool.close().await;
        }

        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init migrates");
        storage.init_schema().await.expect("re-init idempotent");

        // The legacy map expanded into per-message rows.
        assert_eq!(
            storage
                .get_email_keyword("o@example.com", "2::dev-1", "m1")
                .await
                .expect("get m1"),
            Some(vec!["$seen".to_string()])
        );
        assert_eq!(
            storage
                .get_email_keyword("o@example.com", "2::dev-1", "m2")
                .await
                .expect("get m2"),
            Some(Vec::<String>::new())
        );
        // The new per-id upsert path works on the migrated table.
        storage
            .upsert_email_keyword("o@example.com", "2::dev-1", "m3", &["$flagged".to_string()])
            .await
            .expect("upsert after migration");
        assert_eq!(
            storage
                .get_email_keyword("o@example.com", "2::dev-1", "m3")
                .await
                .expect("get m3"),
            Some(vec!["$flagged".to_string()])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn change_journal_survives_reopen_for_restart_replay() {
        let dir =
            std::env::temp_dir().join(format!("gateway-storage-restart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());
        let owner = "restart-user@example.com";

        {
            let storage = Storage::new(&url).await.expect("open db");
            storage.init_schema().await.expect("schema init");
            storage
                .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
                .await
                .expect("journal upsert");
            storage
                .add_delete_tombstone(owner, "cal-0")
                .await
                .expect("journal delete");
            // Watermark before any journal row: on restart the full state
            // must replay above it.
            storage
                .set_sync_key(owner, "1::dev", "key", Some("seq:0"))
                .await
                .expect("watermark");
        }

        // Simulated container restart: reopen the same database file and
        // replay the journal from the persisted watermark.
        {
            let storage = Storage::new(&url).await.expect("reopen db");
            storage.init_schema().await.expect("schema idempotent");
            assert_eq!(
                storage.get_latest_change_seq().await.expect("head"),
                2,
                "journal ids persist across restart"
            );
            let upserts = storage
                .list_changes_since_seq(owner, 0, 1000)
                .await
                .expect("replay upserts");
            assert_eq!(upserts.len(), 1, "rows after the watermark replay");
            let deletes = storage
                .list_deleted_since_seq(owner, 0)
                .await
                .expect("replay deletes");
            assert_eq!(deletes.len(), 1, "tombstones after the watermark replay");

            storage
                .prune_change_journals()
                .await
                .expect("prune after restart");
            assert_eq!(
                storage.get_latest_change_seq().await.expect("head"),
                2,
                "pruning keeps ids monotonic after restart"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// [MS-ASCMD] §2.2.1.11 duplicate-RSVP idempotence substrate: the store
    /// keys on (owner, uid, instance_key) so a whole-series response and
    /// per-instance responses for the same meeting coexist, a repeated
    /// decision reads back equal, and a changed decision overwrites. The
    /// recorded row also carries the REQUEST SEQUENCE the REPLY answered
    /// (RFC 5546 §3.2.1.4): a reschedule bumps the revision, so the
    /// (decision, sequence) pair — not the decision alone — is the
    /// duplicate-detection key.
    #[tokio::test]
    async fn meeting_rsvp_store_keys_uid_and_instance_and_owner() {
        let storage = mem_storage().await;
        let owner = "attendee@example.com";
        let uid = "evt-1234";

        // Whole-series accept at SEQUENCE 0.
        storage
            .upsert_meeting_rsvp(&MeetingRsvpRecord {
                owner,
                uid,
                instance_key: "",
                decision: 1,
                sequence: 0,
                message_id: Some("<m1@example.com>"),
                calendar_server_id: Some("cal-1"),
            })
            .await
            .expect("series upsert");

        // Same meeting, one instance declined — a separate key.
        storage
            .upsert_meeting_rsvp(&MeetingRsvpRecord {
                owner,
                uid,
                instance_key: "20260710T090000Z",
                decision: 3,
                sequence: 0,
                message_id: Some("<m2@example.com>"),
                calendar_server_id: None,
            })
            .await
            .expect("instance upsert");

        let series = storage
            .get_meeting_rsvp(owner, uid, "")
            .await
            .expect("series read")
            .expect("series row");
        assert_eq!(series.decision, 1);
        assert_eq!(series.sequence, 0);
        assert_eq!(series.message_id.as_deref(), Some("<m1@example.com>"));
        assert_eq!(series.calendar_server_id.as_deref(), Some("cal-1"));

        let instance = storage
            .get_meeting_rsvp(owner, uid, "20260710T090000Z")
            .await
            .expect("instance read")
            .expect("instance row");
        assert_eq!(instance.decision, 3, "instance key is independent");
        assert_eq!(instance.message_id.as_deref(), Some("<m2@example.com>"));

        // A changed decision overwrites the stored row for that key.
        storage
            .upsert_meeting_rsvp(&MeetingRsvpRecord {
                owner,
                uid,
                instance_key: "",
                decision: 2,
                sequence: 0,
                message_id: Some("<m3@example.com>"),
                calendar_server_id: Some("cal-1"),
            })
            .await
            .expect("decision change");
        let changed = storage
            .get_meeting_rsvp(owner, uid, "")
            .await
            .expect("changed read")
            .expect("changed row");
        assert_eq!(changed.decision, 2);
        assert_eq!(changed.message_id.as_deref(), Some("<m3@example.com>"));

        // An organizer reschedule (RFC 5546 §3.2.1.4) raises SEQUENCE: the
        // attendee's unchanged-decision reply to the new revision must
        // overwrite the row, not be swallowed by an equal-decision check.
        storage
            .upsert_meeting_rsvp(&MeetingRsvpRecord {
                owner,
                uid,
                instance_key: "",
                decision: 2,
                sequence: 1,
                message_id: Some("<m4@example.com>"),
                calendar_server_id: Some("cal-1"),
            })
            .await
            .expect("sequence bump");
        let rescheduled = storage
            .get_meeting_rsvp(owner, uid, "")
            .await
            .expect("rescheduled read")
            .expect("rescheduled row");
        assert_eq!(rescheduled.decision, 2);
        assert_eq!(rescheduled.sequence, 1, "sequence follows the revision");
        assert_eq!(rescheduled.message_id.as_deref(), Some("<m4@example.com>"));

        // Owner scoping: another user's RSVP never leaks across accounts.
        let other = storage
            .get_meeting_rsvp("other@example.com", uid, "")
            .await
            .expect("other read");
        assert!(other.is_none(), "no cross-account RSVP leak");
    }

    /// Databases created before the `sequence` column existed (v9 table
    /// created by an earlier build of this same PR's table) must be migrated
    /// in place: `init_schema` probes and ALTERs rather than assuming the
    /// CREATE TABLE from the current schema file ran.
    #[tokio::test]
    async fn meeting_rsvp_sequence_column_migrates_in_place() {
        let storage = mem_storage().await;
        // Simulate the pre-column table shape.
        sqlx::query("DROP TABLE meeting_rsvp")
            .execute(storage.pool.as_ref())
            .await
            .expect("drop");
        sqlx::query(
            "CREATE TABLE meeting_rsvp (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                owner TEXT NOT NULL,
                uid TEXT NOT NULL,
                instance_key TEXT NOT NULL DEFAULT '',
                decision INTEGER NOT NULL,
                message_id TEXT,
                calendar_server_id TEXT,
                responded_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(owner, uid, instance_key)
            )",
        )
        .execute(storage.pool.as_ref())
        .await
        .expect("legacy table");

        // A legacy row records a delivered RSVP with no sequence.
        sqlx::query("INSERT INTO meeting_rsvp (owner, uid, instance_key, decision, message_id) VALUES ('attendee@example.com', 'evt-9', '', 1, '<m@example.com>')")
            .execute(storage.pool.as_ref())
            .await
            .expect("legacy row");

        storage.init_schema().await.expect("migration");

        let columns = sqlx::query("PRAGMA table_info(meeting_rsvp)")
            .fetch_all(storage.pool.as_ref())
            .await
            .expect("probe");
        assert!(
            columns
                .iter()
                .any(|c| c.get::<String, _>("name") == "sequence"),
            "sequence column added"
        );

        // The legacy row survives with the default sequence.
        let legacy = storage
            .get_meeting_rsvp("attendee@example.com", "evt-9", "")
            .await
            .expect("legacy read")
            .expect("legacy row");
        assert_eq!(legacy.decision, 1);
        assert_eq!(legacy.sequence, 0);

        // And the store keeps working through the migrated table.
        storage
            .upsert_meeting_rsvp(&MeetingRsvpRecord {
                owner: "attendee@example.com",
                uid: "evt-9",
                instance_key: "",
                decision: 2,
                sequence: 3,
                message_id: Some("<new@example.com>"),
                calendar_server_id: None,
            })
            .await
            .expect("post-migration upsert");
        let updated = storage
            .get_meeting_rsvp("attendee@example.com", "evt-9", "")
            .await
            .expect("post-migration read")
            .expect("post-migration row");
        assert_eq!(updated.decision, 2);
        assert_eq!(updated.sequence, 3);
    }

    fn temp_db_url(tag: &str) -> (std::path::PathBuf, String) {
        let dir =
            std::env::temp_dir().join(format!("gateway-storage-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());
        (dir, url)
    }

    #[tokio::test]
    async fn new_pool_enables_wal_busy_timeout_and_foreign_keys_on_every_connection() {
        // busy_timeout and foreign_keys are PER-CONNECTION pragmas: the
        // sqlite_schema.sql PRAGMA lines only reach the single connection
        // that ran the schema, so the pool must set them via connect options
        // or later pooled connections lose the SQLITE_BUSY grace (AUDIT §19).
        // journal_mode=WAL is file-persistent; assert it took effect too.
        let (_dir, url) = temp_db_url("pragmas");
        let storage = Storage::new(&url).await.expect("storage");
        storage.init_schema().await.expect("init schema");

        // Occupy every pooled connection at once so each live connection —
        // not just the one init_schema happened to run on — is inspected.
        let mut conns = Vec::new();
        for _ in 0..Storage::POOL_SIZE {
            conns.push(storage.pool().acquire().await.expect("acquire"));
        }
        for conn in &mut conns {
            let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
                .fetch_one(&mut **conn)
                .await
                .expect("journal_mode");
            assert_eq!(journal_mode, "wal", "every pooled connection sees WAL");
            let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
                .fetch_one(&mut **conn)
                .await
                .expect("busy_timeout");
            assert_eq!(
                busy_timeout,
                Storage::BUSY_TIMEOUT.as_millis() as i64,
                "every pooled connection waits out the writer lock"
            );
            let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut **conn)
                .await
                .expect("foreign_keys");
            assert_eq!(foreign_keys, 1, "foreign keys enabled per connection");
        }
    }

    #[tokio::test]
    async fn concurrent_sync_writes_and_ping_reads_never_fail_or_stall() {
        // AUDIT §19 load test, modeled on the production call sites: the
        // Ping per-folder journal check only READS (`journal_watermark` +
        // `list_journal_since_seq`), while the Sync delta path performs all
        // the writes (journaled item upserts + sync-key + journal-watermark,
        // exactly as `render_delta_collection_xml` does). WAL therefore
        // guarantees Ping never waits on the writer lock at all; busy_timeout
        // covers the writer-vs-writer races on the Sync path. Every read
        // must also return CONSISTENT data — a reader that silently returned
        // an empty journal while rows exist must fail this test.
        let (_dir, url) = temp_db_url("load");
        let storage = Storage::new(&url).await.expect("storage");
        storage.init_schema().await.expect("init schema");

        const PINGERS: i64 = 16; // concurrent long-polled Ping loops
        const SYNCERS: i64 = 8; // concurrent Sync writers
        const SYNC_ITERS: i64 = 50; // sync mutations per folder during the poll
        const POLL_TICKS: i64 = 40; // journal re-reads per ping
        let owner = "user@example.com";
        for ping in 0..PINGERS {
            storage
                .set_sync_key(owner, &format!("folder-{ping}"), "0", None)
                .await
                .expect("prime sync key");
        }
        let total_rows = (SYNCERS * SYNC_ITERS) as usize;

        let start = std::time::Instant::now();
        let mut handles = Vec::new();
        // Ping loops: the exact read mix of the production Ping tick —
        // watermark lookup + journal list — with per-tick monotonicity
        // asserted so a broken reader returning fewer rows than before
        // (e.g. Ok(vec![]) despite existing rows) is caught immediately.
        for ping in 0..PINGERS {
            let storage = storage.clone();
            handles.push(tokio::spawn(async move {
                let folder = format!("folder-{ping}");
                let mut last_seen = 0usize;
                for _ in 0..POLL_TICKS {
                    storage
                        .journal_watermark(owner, &folder)
                        .await
                        .expect("ping watermark read");
                    let rows = storage
                        .list_journal_since_seq(owner, 0)
                        .await
                        .expect("ping journal read");
                    assert!(
                        rows.len() >= last_seen,
                        "journal read regressed: {} rows after having seen {}",
                        rows.len(),
                        last_seen
                    );
                    last_seen = rows.len();
                }
            }));
        }
        // Concurrent Sync loops: journaled item writes plus the sync-key and
        // journal-watermark writes the sync completion path performs. Each
        // iteration yields briefly: a real Sync request takes milliseconds of
        // backend round-trip between its writes — a lock-free busy loop
        // exercises nothing SQLite promises to survive (single-writer
        // fairness is not guaranteed) and confuses writer starvation with
        // a busy-timeout failure.
        for ping in 0..SYNCERS {
            let storage = storage.clone();
            handles.push(tokio::spawn(async move {
                let folder = format!("folder-{ping}");
                for i in 0..SYNC_ITERS {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    storage
                        .upsert_item_map(
                            owner,
                            "cal/user/evt.ics",
                            &format!("res-{ping}-{i}"),
                            &format!("srv-{ping}-{i}"),
                            "uid",
                            "\"etag\"",
                        )
                        .await
                        .expect("sync journal write");
                    storage
                        .set_sync_key(owner, &folder, &format!("key-{i}"), None)
                        .await
                        .expect("sync key write");
                    storage
                        .record_journal_watermark(owner, &folder)
                        .await
                        .expect("sync watermark write");
                }
            }));
        }
        for handle in handles {
            handle.await.expect("worker panicked");
        }
        let elapsed = start.elapsed();

        // Every journal row landed exactly once: no busy-error loss.
        let head = storage.get_latest_change_seq().await.expect("journal head");
        assert_eq!(head, SYNCERS * SYNC_ITERS);
        // And a complete read returns every one of them — the Ping-side read
        // path is verified, not just the Sync-side write path.
        let rows = storage
            .list_journal_since_seq(owner, 0)
            .await
            .expect("final journal read");
        assert_eq!(rows.len(), total_rows, "journal rows missing after load");
        // Busy_timeout is 5s; if writers serialized into real lock waits the
        // whole run lands in seconds, not tens of seconds. Generous bound to
        // stay true on loaded CI runners.
        assert!(
            elapsed < std::time::Duration::from_secs(30),
            "concurrent sync-state writes serialized into ping latency spikes: {:?}",
            elapsed
        );
    }

    /// `update_folder_journaled` writes ONLY the named columns on an EXISTING row
    /// and journals a `folder-update`; a missing row is a no-op (`Ok(false)`) that
    /// neither resurrects the mapping nor fabricates a journal row. This is the
    /// targeted update the EWS rename/parent-mirror use so a concurrent delete is
    /// never undone and unrelated columns are never clobbered.
    #[tokio::test]
    async fn update_folder_journaled_is_targeted_and_never_resurrects() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Old",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .expect("seed folder");

        // Rename only: parent_id and the other columns must be untouched.
        let updated = storage
            .update_folder_journaled(owner, "mb-1", None, Some("New"))
            .await
            .expect("rename");
        assert!(updated, "an existing row must be updated");
        let row = storage
            .get_folder(owner, "mb-1")
            .await
            .expect("db")
            .expect("row survives");
        assert_eq!(row.display_name, "New");
        assert_eq!(row.parent_id, "0", "a rename must not touch parent_id");
        assert_eq!(row.folder_type, 12, "a rename must not touch folder_type");
        assert_eq!(row.backend_id, "mb-1", "backend_id must be preserved");
        let journal = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("journal");
        assert_eq!(
            journal
                .iter()
                .filter(|r| r.op == "folder-update" && r.server_id == "mb-1")
                .count(),
            1,
            "a successful update must journal exactly one folder-update"
        );

        // Reparent only (display_name `None`): the name written by the rename
        // above must be preserved.
        let updated = storage
            .update_folder_journaled(owner, "mb-1", Some("mb-parent"), None)
            .await
            .expect("reparent");
        assert!(updated, "an existing row must be updated");
        let row = storage
            .get_folder(owner, "mb-1")
            .await
            .expect("db")
            .expect("row survives");
        assert_eq!(row.parent_id, "mb-parent", "the parent must move");
        assert_eq!(row.display_name, "New", "the name must be preserved");

        // A vanished row is a no-op: nothing written, nothing journaled.
        let before = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("journal")
            .len();
        let updated = storage
            .update_folder_journaled(owner, "mb-gone", None, Some("Ghost"))
            .await
            .expect("no-op update");
        assert!(!updated, "a missing row must report no update");
        assert!(
            storage
                .get_folder(owner, "mb-gone")
                .await
                .expect("db")
                .is_none(),
            "a missing row must never be resurrected"
        );
        let after = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("journal")
            .len();
        assert_eq!(
            before, after,
            "a no-op update must not fabricate a journal row"
        );
    }

    /// A deferred folder-map prune round-trips: recorded ids are listed and, on
    /// drain, each still-mapped id is pruned + journaled as `folder-delete` and
    /// its pending row cleared. Re-recording an id is idempotent.
    #[tokio::test]
    async fn pending_folder_prunes_roundtrip_and_drain() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        for server_id in ["mb-1", "mb-2"] {
            storage
                .upsert_folder_journaled(
                    FolderUpsertParams {
                        owner,
                        server_id,
                        parent_id: "0",
                        display_name: server_id,
                        folder_type: 12,
                        backend_kind: "jmap",
                        backend_id: server_id,
                    },
                    "folder-add",
                )
                .await
                .expect("seed folder");
        }

        // Nothing pending initially.
        assert!(
            storage
                .list_pending_folder_prunes(owner)
                .await
                .expect("list")
                .is_empty()
        );
        assert_eq!(
            storage
                .reconcile_pending_folder_prunes(owner, &[], &std::collections::HashSet::new())
                .await
                .expect("drain"),
            0,
            "an empty work list drains nothing"
        );

        // Record both ids; a duplicate record is a no-op.
        storage
            .record_pending_folder_prunes(owner, &["mb-1".to_string(), "mb-2".to_string()])
            .await
            .expect("record");
        storage
            .record_pending_folder_prunes(owner, &["mb-1".to_string()])
            .await
            .expect("re-record is idempotent");
        let pending = storage
            .list_pending_folder_prunes(owner)
            .await
            .expect("list");
        assert_eq!(pending, vec!["mb-1".to_string(), "mb-2".to_string()]);

        // Drain: both mappings pruned + journaled, work list cleared.
        assert_eq!(
            storage
                .reconcile_pending_folder_prunes(owner, &pending, &std::collections::HashSet::new())
                .await
                .expect("drain"),
            2
        );
        assert!(
            storage
                .get_folder(owner, "mb-1")
                .await
                .expect("db")
                .is_none(),
            "a drained prune must remove the mapping"
        );
        assert!(
            storage
                .get_folder(owner, "mb-2")
                .await
                .expect("db")
                .is_none()
        );
        assert!(
            storage
                .list_pending_folder_prunes(owner)
                .await
                .expect("list")
                .is_empty(),
            "the work list must be cleared once drained"
        );
        let deletes = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("journal")
            .into_iter()
            .filter(|r| r.op == "folder-delete")
            .map(|r| r.server_id)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(
            deletes,
            ["mb-1".to_string(), "mb-2".to_string()]
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
            "each drained prune must journal a folder-delete"
        );
    }

    /// A pending prune whose mapping row is already gone must still drain (a
    /// no-op delete) and clear its work-list row, so it is not retried forever.
    #[tokio::test]
    async fn pending_folder_prune_without_mapping_drains_cleanly() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        storage
            .record_pending_folder_prunes(owner, &["mb-ghost".to_string()])
            .await
            .expect("record");
        assert_eq!(
            storage
                .reconcile_pending_folder_prunes(
                    owner,
                    &["mb-ghost".to_string()],
                    &std::collections::HashSet::new()
                )
                .await
                .expect("drain"),
            1
        );
        assert!(
            storage
                .list_pending_folder_prunes(owner)
                .await
                .expect("list")
                .is_empty(),
            "an unmapped pending id must be cleared, not retried forever"
        );
        assert!(
            storage
                .list_folder_journal_since(owner, 0, i64::MAX)
                .await
                .expect("journal")
                .iter()
                .all(|r| r.op != "folder-delete"),
            "an unmapped pending id must not fabricate a folder-delete"
        );
    }

    /// `reconcile_pending_folder_prunes` must prune ONLY the intents whose
    /// backend mailbox is confirmed gone, and RETAIN the intent of a folder the
    /// live hierarchy still holds — a pending intent recorded before a destroy
    /// that was refused (or is still in flight) must never drop a live folder's
    /// mapping, nor lose the recovery record if that destroy then commits.
    #[tokio::test]
    async fn reconcile_pending_folder_prunes_spares_live_folders() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        for server_id in ["mb-live", "mb-dead"] {
            storage
                .upsert_folder_journaled(
                    FolderUpsertParams {
                        owner,
                        server_id,
                        parent_id: "0",
                        display_name: server_id,
                        folder_type: 12,
                        backend_kind: "jmap",
                        backend_id: server_id,
                    },
                    "folder-add",
                )
                .await
                .expect("seed folder");
        }
        storage
            .record_pending_folder_prunes(owner, &["mb-live".to_string(), "mb-dead".to_string()])
            .await
            .expect("record");
        let candidates = storage
            .list_pending_folder_prunes(owner)
            .await
            .expect("list");

        // The live hierarchy still holds `mb-live`; `mb-dead` is gone.
        let live: std::collections::HashSet<String> = ["mb-live".to_string()].into_iter().collect();
        assert_eq!(
            storage
                .reconcile_pending_folder_prunes(owner, &candidates, &live)
                .await
                .expect("reconcile"),
            1,
            "only the confirmed deletion is pruned"
        );
        assert!(
            storage
                .get_folder(owner, "mb-live")
                .await
                .expect("db")
                .is_some(),
            "a live folder's mapping must survive the reconcile"
        );
        assert!(
            storage
                .get_folder(owner, "mb-dead")
                .await
                .expect("db")
                .is_none(),
            "a confirmed deletion's mapping must be pruned"
        );
        assert_eq!(
            storage
                .list_pending_folder_prunes(owner)
                .await
                .expect("list"),
            vec!["mb-live".to_string()],
            "the live folder's intent must be RETAINED until its destroy resolves"
        );
        let deletes = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .expect("journal")
            .into_iter()
            .filter(|r| r.op == "folder-delete")
            .map(|r| r.server_id)
            .collect::<Vec<_>>();
        assert_eq!(
            deletes,
            vec!["mb-dead".to_string()],
            "only the confirmed deletion is journaled"
        );
    }

    /// Only the CANDIDATE set captured before the live query is reconciled: an
    /// intent recorded AFTER the live read (a newer create whose mailbox the
    /// older live set predates) must not be classified against that stale set.
    #[tokio::test]
    async fn reconcile_pending_folder_prunes_ignores_intents_after_capture() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        // `mb-new` is recorded as a pending intent but is LIVE; it was captured
        // after the live set used below was read, so it must NOT be pruned even
        // though the older `live` set omits it.
        for server_id in ["mb-new", "mb-dead"] {
            storage
                .upsert_folder_journaled(
                    FolderUpsertParams {
                        owner,
                        server_id,
                        parent_id: "0",
                        display_name: server_id,
                        folder_type: 12,
                        backend_kind: "jmap",
                        backend_id: server_id,
                    },
                    "folder-add",
                )
                .await
                .expect("seed folder");
        }
        storage
            .record_pending_folder_prunes(owner, &["mb-new".to_string()])
            .await
            .expect("record");
        storage
            .record_pending_folder_prunes(owner, &["mb-dead".to_string()])
            .await
            .expect("record");

        // The CANDIDATE set is captured BEFORE `mb-new` was recorded, so it
        // names only `mb-dead`. The live set predates `mb-new` as well. The
        // reconcile must therefore prune exactly `mb-dead` and leave the newer
        // intent AND its mapping untouched — an EMPTY candidate set would make
        // this vacuous (the fast path returns before classifying anything).
        let candidates = vec!["mb-dead".to_string()];
        assert_eq!(
            storage
                .reconcile_pending_folder_prunes(
                    owner,
                    &candidates,
                    &std::collections::HashSet::new()
                )
                .await
                .expect("reconcile"),
            1,
            "only the captured candidate is reconciled"
        );
        assert!(
            storage
                .get_folder(owner, "mb-dead")
                .await
                .expect("db")
                .is_none(),
            "the captured dead candidate's mapping is pruned"
        );
        assert!(
            storage
                .get_folder(owner, "mb-new")
                .await
                .expect("db")
                .is_some(),
            "the newer intent's mapping must survive"
        );
        assert_eq!(
            storage
                .list_pending_folder_prunes(owner)
                .await
                .expect("list"),
            vec!["mb-new".to_string()],
            "the newer intent must remain for a later reconcile"
        );
    }

    /// An empty `live_ids` set (a caller that could not enumerate the backend)
    /// prunes every candidate intent; the callers guard this by not calling with
    /// an incomplete set — see `reconcile_deferred_folder_prunes`.
    #[tokio::test]
    async fn reconcile_pending_folder_prunes_with_empty_live_set_prunes_all() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "mb-1",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .expect("seed folder");
        storage
            .record_pending_folder_prunes(owner, &["mb-1".to_string()])
            .await
            .expect("record");
        assert_eq!(
            storage
                .reconcile_pending_folder_prunes(
                    owner,
                    &["mb-1".to_string()],
                    &std::collections::HashSet::new()
                )
                .await
                .expect("reconcile"),
            1
        );
        assert!(
            storage
                .get_folder(owner, "mb-1")
                .await
                .expect("db")
                .is_none()
        );
    }

    /// The EWS delivered-membership ledger must track EXACTLY what the client
    /// holds: `set_ews_sync_state_with_seeds` records the ids it delivered as
    /// `Create` AND prunes the ids it delivered as `Delete`, in the SAME
    /// transaction as the new `SyncState`. A retained row for a departed id
    /// would make a later re-arrival look like an in-place `Update` (the overlap
    /// decision reads this ledger) instead of a `Create`.
    #[tokio::test]
    async fn ews_sync_state_records_and_prunes_delivered_membership() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        let folder = "inbox";

        // Prime-like delivery of `m1` (no departure).
        storage
            .set_ews_sync_state_with_seeds(
                owner,
                folder,
                "S1",
                &[("m1".to_string(), vec!["$seen".to_string()])],
                &["m1".to_string()],
                &[],
            )
            .await
            .expect("commit delivered");
        assert!(
            storage
                .has_email_delivered_membership(owner, folder, "m1")
                .await
                .expect("read"),
            "a delivered Create must be recorded"
        );

        // A later delta delivers `m1` as a Delete (it left the mailbox): the row
        // must be pruned in the same transaction.
        storage
            .set_ews_sync_state_with_seeds(owner, folder, "S2", &[], &[], &["m1".to_string()])
            .await
            .expect("commit departure");
        assert!(
            !storage
                .has_email_delivered_membership(owner, folder, "m1")
                .await
                .expect("read"),
            "a delivered Delete must prune its membership row"
        );
        assert_eq!(
            storage
                .get_ews_sync_state(owner, folder)
                .await
                .expect("state"),
            Some("S2".to_string()),
            "the prune commits with the new SyncState"
        );
    }

    /// A fresh EWS prime (`clear_email_delivered_membership`) drops the whole
    /// folder's ledger, so a re-arrival of a previously-delivered id after the
    /// client was told to forget the folder is a `Create`, not an `Update`.
    #[tokio::test]
    async fn clear_email_delivered_membership_resets_the_folder() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        let folder = "inbox";
        storage
            .record_email_delivered_membership(owner, folder, "m1")
            .await
            .expect("record");
        storage
            .record_email_delivered_membership(owner, folder, "m2")
            .await
            .expect("record");
        // A different folder's rows must be untouched.
        storage
            .record_email_delivered_membership(owner, "sent", "m9")
            .await
            .expect("record");

        storage
            .clear_email_delivered_membership(owner, folder)
            .await
            .expect("clear");

        assert!(
            !storage
                .has_email_delivered_membership(owner, folder, "m1")
                .await
                .expect("read")
        );
        assert!(
            !storage
                .has_email_delivered_membership(owner, folder, "m2")
                .await
                .expect("read")
        );
        assert!(
            storage
                .has_email_delivered_membership(owner, "sent", "m9")
                .await
                .expect("read"),
            "the clear is scoped to one folder"
        );
    }

    /// The shared folder-mutation lock must serialize two holders for the SAME
    /// `(owner, backend folder)` (so a rename/move's backend write and its
    /// `folder_map` mirror stay one ordered operation across ALL front doors),
    /// while a DIFFERENT folder never contends. A held guard makes the
    /// same-folder acquire Pending — deterministic, not timing-dependent.
    #[tokio::test]
    async fn folder_mutation_lock_serializes_same_folder_only() {
        let storage = mem_storage().await;
        let owner = "o@example.com";

        let held = storage.lock_folder_mutation(owner, "mb-1").await;
        let same = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            storage.lock_folder_mutation(owner, "mb-1"),
        )
        .await;
        assert!(
            same.is_err(),
            "the same folder's lock must block while held"
        );
        // A DIFFERENT folder (or owner) must not contend.
        let other = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            storage.lock_folder_mutation(owner, "mb-2"),
        )
        .await;
        assert!(other.is_ok(), "a different folder must not contend");
        let other_owner = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            storage.lock_folder_mutation("other@example.com", "mb-1"),
        )
        .await;
        assert!(other_owner.is_ok(), "a different owner must not contend");
        drop(held);
        // After release the same folder is acquirable again.
        let again = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            storage.lock_folder_mutation(owner, "mb-1"),
        )
        .await;
        assert!(again.is_ok(), "a released lock must be acquirable");
    }

    /// The EWS calendar prime's keyset cursor is written INSIDE the sync
    /// commit. A cursor advanced ahead of the committed SyncState would make
    /// the client's retry resume past the page it never received.
    #[tokio::test]
    async fn commit_ews_calendar_sync_applies_prime_cursor_atomically() {
        let storage = mem_storage().await;
        let owner = "ews-prime@example.com";
        let folder = "calendar";
        let scope = "calendar::dev-1";

        // A clipped prime: the continuation key lands with the state + ledger.
        storage
            .commit_ews_calendar_sync(
                owner,
                folder,
                scope,
                "state-1",
                true,
                &[("ev-1".to_string(), "etag-1".to_string())],
                &[],
                EwsPrimeCursor::Set {
                    last_key: "ev-1",
                    base_seq: 42,
                },
            )
            .await
            .expect("commit");
        assert_eq!(
            storage.get_ews_sync_state(owner, folder).await.unwrap(),
            Some("state-1".to_string())
        );
        assert_eq!(
            storage.get_local_sync_cursor(owner, folder).await.unwrap(),
            Some(("ev-1".to_string(), 42))
        );

        // A retry carrying Keep must NOT disturb the stored cursor.
        storage
            .commit_ews_calendar_sync(
                owner,
                folder,
                scope,
                "state-1",
                false,
                &[],
                &[],
                EwsPrimeCursor::Keep,
            )
            .await
            .expect("commit");
        assert_eq!(
            storage.get_local_sync_cursor(owner, folder).await.unwrap(),
            Some(("ev-1".to_string(), 42))
        );

        // A fully drained prime drops the continuation with the new state.
        storage
            .commit_ews_calendar_sync(
                owner,
                folder,
                scope,
                "state-2",
                false,
                &[],
                &[],
                EwsPrimeCursor::Clear,
            )
            .await
            .expect("commit");
        assert_eq!(
            storage.get_local_sync_cursor(owner, folder).await.unwrap(),
            None
        );
        assert_eq!(
            storage.get_ews_sync_state(owner, folder).await.unwrap(),
            Some("state-2".to_string())
        );
    }

    /// [MS-ASCMD] §2.2.3.28: the ClientId ledger is the ONLY thing preventing a
    /// retried SendMail from submitting twice, so its claim must be atomic and
    /// its cool-down must be refreshed by the resend it authorises.
    #[tokio::test]
    async fn claim_email_submission_is_atomic_and_honours_the_cool_down() {
        let storage = Storage::new("sqlite::memory:").await.unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";

        // A first attempt owns the send.
        assert_eq!(
            storage
                .claim_email_submission(owner, "cid", 300)
                .await
                .unwrap(),
            EmailSubmissionClaim::Claimed
        );
        // A repeat inside the cool-down does not.
        assert_eq!(
            storage
                .claim_email_submission(owner, "cid", 300)
                .await
                .unwrap(),
            EmailSubmissionClaim::InFlight
        );

        // A confirmed submission is never resent.
        storage
            .set_email_submission_state(owner, "cid", "submitted")
            .await
            .unwrap();
        assert_eq!(
            storage
                .claim_email_submission(owner, "cid", 300)
                .await
                .unwrap(),
            EmailSubmissionClaim::AlreadySubmitted
        );

        // A definitive failure may be retried immediately.
        storage
            .set_email_submission_state(owner, "cid", "rejected")
            .await
            .unwrap();
        assert_eq!(
            storage
                .claim_email_submission(owner, "cid", 300)
                .await
                .unwrap(),
            EmailSubmissionClaim::Claimed
        );

        // An unresolved attempt becomes retryable once the cool-down expires —
        // and the retry REFRESHES the window, so the next attempt is refused
        // instead of hammering the mail store on every client retry.
        sqlx::query(
            "UPDATE email_submission_log SET updated_at = ?1 WHERE owner = ?2 AND client_id = ?3",
        )
        .bind(chrono::Utc::now().timestamp() - 301)
        .bind(owner)
        .bind("cid")
        .execute(storage.pool())
        .await
        .unwrap();
        assert_eq!(
            storage
                .claim_email_submission(owner, "cid", 300)
                .await
                .unwrap(),
            EmailSubmissionClaim::Claimed
        );
        assert_eq!(
            storage
                .claim_email_submission(owner, "cid", 300)
                .await
                .unwrap(),
            EmailSubmissionClaim::InFlight
        );
        let (state, age) = storage
            .get_email_submission_state(owner, "cid")
            .await
            .unwrap()
            .expect("ledger row");
        assert_eq!(state, "pending");
        assert!(
            age <= 1,
            "the claim must refresh the timestamp, got age {age}"
        );
    }

    /// Two concurrent retries of one ClientId must not both reach the mail
    /// store: the conditional upsert is the arbitration point.
    #[tokio::test]
    async fn concurrent_email_submission_claims_yield_exactly_one_owner() {
        let storage = Arc::new(Storage::new("sqlite::memory:").await.unwrap());
        storage.init_schema().await.unwrap();
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let storage = storage.clone();
            set.spawn(async move {
                storage
                    .claim_email_submission("u@example.com", "burst", 300)
                    .await
                    .unwrap()
            });
        }
        let mut claimed = 0;
        while let Some(result) = set.join_next().await {
            if result.unwrap() == EmailSubmissionClaim::Claimed {
                claimed += 1;
            }
        }
        assert_eq!(
            claimed, 1,
            "exactly one concurrent retry may own the submission"
        );
    }

    /// A pending calendar-create intent must stay replayable across repeated
    /// lost responses (every successful replay refreshes the window) and only a
    /// retention EXPIRY may end it — otherwise a client retrying a create whose
    /// response was lost would fall out of reconciliation into a permanent
    /// Status 2 name collision for a collection that exists and is mapped.
    #[tokio::test]
    async fn pending_calendar_create_intents_expire_and_refresh() {
        let storage = Storage::new("sqlite::memory:").await.unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        let href = "/dav/cal/u/Foo/";
        storage
            .record_pending_calendar_create(owner, href, "Foo")
            .await
            .unwrap();
        assert!(
            storage
                .get_pending_calendar_create(owner, href)
                .await
                .unwrap()
                .is_some()
        );

        // Older than the retention window: no longer replayable, and pruned by
        // the read so the table stays bounded.
        sqlx::query(
            "UPDATE pending_calendar_create SET created_at = datetime('now', '-8 days') WHERE owner = ?1",
        )
        .bind(owner)
        .execute(storage.pool())
        .await
        .unwrap();
        assert!(
            storage
                .get_pending_calendar_create(owner, href)
                .await
                .unwrap()
                .is_none(),
            "an expired intent must not be replayed"
        );
        let remaining: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM pending_calendar_create WHERE owner = ?1")
                .bind(owner)
                .fetch_one(storage.pool())
                .await
                .unwrap();
        assert_eq!(remaining.0, 0, "the expired intent must be pruned");

        // Re-recording (a successful replay) restarts the window even for an
        // intent that had already aged out.
        sqlx::query(
            "INSERT INTO pending_calendar_create (owner, href, display_name, created_at)
             VALUES (?1, ?2, 'Foo', datetime('now', '-6 days'))",
        )
        .bind(owner)
        .bind(href)
        .execute(storage.pool())
        .await
        .unwrap();
        assert!(
            storage
                .get_pending_calendar_create(owner, href)
                .await
                .unwrap()
                .is_some(),
            "an intent inside the window is replayable"
        );
        storage
            .record_pending_calendar_create(owner, href, "Foo")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE pending_calendar_create SET created_at = datetime('now', '-6 days') WHERE owner = ?1",
        )
        .bind(owner)
        .execute(storage.pool())
        .await
        .unwrap();
        storage
            .record_pending_calendar_create(owner, href, "Foo")
            .await
            .unwrap();
        assert!(
            storage
                .get_pending_calendar_create(owner, href)
                .await
                .unwrap()
                .is_some(),
            "a refresh must restart the retention window"
        );
    }

    /// A malformed baseline payload must be REJECTED, not silently treated as
    /// an empty map: the empty branch DELETEs the stored baseline and reports
    /// success, which would make the next flag scan treat every tracked message
    /// as a first observation and swallow its flag change.
    #[tokio::test]
    async fn set_email_keyword_baseline_rejects_malformed_json() {
        let storage = mem_storage().await;
        let owner = "u@example.com";
        let collection = "1::device";
        storage
            .set_email_keyword_baseline(owner, collection, r#"{"m1":["$seen"]}"#)
            .await
            .expect("seed baseline");

        let err = storage
            .set_email_keyword_baseline(owner, collection, "not json")
            .await;
        assert!(err.is_err(), "malformed JSON must be a hard error");

        // The seeded baseline survives the rejected write.
        let row = storage
            .get_email_keyword(owner, collection, "m1")
            .await
            .expect("read baseline")
            .expect("the seeded row must survive");
        assert!(row.iter().any(|k| k == "$seen"));

        // `{}` is still the explicit way to clear it.
        storage
            .set_email_keyword_baseline(owner, collection, "{}")
            .await
            .expect("clear baseline");
        assert!(
            storage
                .get_email_keyword(owner, collection, "m1")
                .await
                .expect("read baseline")
                .is_none(),
            "an explicit empty map clears the baseline"
        );
    }
    #[tokio::test]
    async fn get_email_keywords_batches_rows_chunks_and_fails_closed() {
        let storage = Storage::new("sqlite::memory:").await.unwrap();
        storage.init_schema().await.unwrap();

        // Present ids come back; absent ones are simply not in the map.
        storage
            .upsert_email_keyword("o", "c", "a", &["$seen".to_string()])
            .await
            .unwrap();
        storage
            .upsert_email_keyword("o", "c", "b", &[])
            .await
            .unwrap();
        // Another collection / owner must never leak into the batch.
        storage
            .upsert_email_keyword("o", "other", "c", &["$flagged".to_string()])
            .await
            .unwrap();
        storage
            .upsert_email_keyword("other", "c", "c", &["$flagged".to_string()])
            .await
            .unwrap();

        let ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let rows = storage.get_email_keywords("o", "c", &ids).await.unwrap();
        assert_eq!(rows.len(), 2, "only this collection's rows: {rows:?}");
        assert_eq!(rows.get("a").unwrap(), &vec!["$seen".to_string()]);
        assert_eq!(rows.get("b").unwrap(), &Vec::<String>::new());
        assert!(!rows.contains_key("c"), "other owners/collections excluded");

        // Chunking: more ids than one `IN (...)` batch still reads every row.
        let mut many = Vec::new();
        for i in 0..(KEYWORD_BASELINE_QUERY_CHUNK + 25) {
            let id = format!("m{i}");
            storage
                .upsert_email_keyword("o", "big", &id, &[format!("k{i}")])
                .await
                .unwrap();
            many.push(id);
        }
        let rows = storage.get_email_keywords("o", "big", &many).await.unwrap();
        assert_eq!(rows.len(), many.len(), "every chunk must be read");
        let last = many.len() - 1;
        assert_eq!(rows.get(&many[last]).unwrap(), &vec![format!("k{last}")]);

        // A corrupt row is a READ ERROR for the batch, never "no baseline".
        sqlx::query(
            "UPDATE email_keyword_baseline SET keywords_json = 'not json' WHERE email_id = 'a'",
        )
        .execute(storage.pool.as_ref())
        .await
        .unwrap();
        let err = storage
            .get_email_keywords("o", "c", &ids)
            .await
            .expect_err("a decode failure must fail the batch");
        assert!(format!("{err}").contains("Decode error"), "{err}");
    }

    /// AUDIT.MD §28: an explicit photo clear writes a TOMBSTONE, not a row
    /// delete. A delete would let the next `GetUserPhoto` store miss re-seed
    /// the removed photo from the owner's contact; the tombstone keeps the
    /// lazy seed suppressed until an explicit upload replaces it.
    #[tokio::test]
    async fn clear_user_photo_tombstones_and_blocks_the_lazy_seed() {
        let storage = mem_storage().await;
        storage
            .set_user_photo("user@example.com", b"photo", "image/png")
            .await
            .unwrap();

        storage.clear_user_photo("user@example.com").await.unwrap();
        let row = storage
            .get_user_photo("user@example.com")
            .await
            .unwrap()
            .expect("a tombstone row must remain");
        assert!(row.data.is_empty());
        assert!(row.content_type.is_empty());

        // The lazy contact-photo seed (INSERT-if-absent) must NOT resurrect it.
        assert!(
            !storage
                .set_user_photo_if_absent("user@example.com", b"from-contact", "image/png")
                .await
                .unwrap(),
            "a tombstone must suppress the lazy contact seed"
        );
        assert!(
            storage
                .get_user_photo("user@example.com")
                .await
                .unwrap()
                .expect("row")
                .data
                .is_empty()
        );

        // An explicit upload replaces the tombstone.
        storage
            .set_user_photo("user@example.com", b"new", "image/jpeg")
            .await
            .unwrap();
        let row = storage
            .get_user_photo("user@example.com")
            .await
            .unwrap()
            .expect("row");
        assert_eq!(row.data, b"new");
        assert_eq!(row.content_type, "image/jpeg");
    }

    /// A database created before `contact_cleanup.fingerprint` existed must
    /// gain the column (the conditional sweep reads it) without losing its
    /// queued records, and a second init must stay safe.
    #[tokio::test]
    async fn init_schema_migrates_pre_fingerprint_contact_cleanup() {
        let dir = std::env::temp_dir().join(format!(
            "gateway-storage-cleanup-migrate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("gateway.db");
        let url = format!("sqlite://{}?mode=rwc", db.display());
        {
            let pool = sqlx::SqlitePool::connect(&url).await.expect("raw pool");
            sqlx::query(
                "CREATE TABLE contact_cleanup (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner TEXT NOT NULL,
                    card_id TEXT NOT NULL,
                    created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                    UNIQUE(owner, card_id)
                )",
            )
            .execute(&pool)
            .await
            .expect("legacy cleanup table");
            sqlx::query("INSERT INTO contact_cleanup (owner, card_id) VALUES ('o', 'legacy-card')")
                .execute(&pool)
                .await
                .expect("legacy cleanup row");
            pool.close().await;
        }

        let storage = Storage::new(&url).await.expect("open db");
        storage.init_schema().await.expect("schema init migrates");
        storage.init_schema().await.expect("re-init idempotent");
        assert_eq!(
            storage
                .pending_contact_cleanup("o", 10)
                .await
                .expect("queue after migration"),
            vec![("legacy-card".to_string(), None)],
            "a pre-fingerprint record survives with no fingerprint (unconditional sweep)"
        );
        storage
            .enqueue_contact_cleanup("o", "new-card", Some("etag"))
            .await
            .expect("enqueue on the migrated table");
        assert_eq!(
            storage
                .pending_contact_cleanup("o", 10)
                .await
                .expect("queue"),
            vec![
                ("legacy-card".to_string(), None),
                ("new-card".to_string(), Some("etag".to_string())),
            ]
        );
        drop(storage);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AUDIT.MD §28: the lazy contact-photo seed must never clobber a photo the
    /// owner uploaded explicitly, and the cleanup queue must survive a restart
    /// so a rolled-back contact create is not silently orphaned.
    #[tokio::test]
    async fn user_photo_insert_if_absent_and_contact_cleanup_queue() {
        let storage = mem_storage().await;

        assert!(
            storage
                .set_user_photo_if_absent("user@example.com", b"first", "image/jpeg")
                .await
                .unwrap(),
            "the first insert must win"
        );
        assert!(
            !storage
                .set_user_photo_if_absent("user@example.com", b"second", "image/png")
                .await
                .unwrap(),
            "an existing photo must not be overwritten"
        );
        let stored = storage
            .get_user_photo("user@example.com")
            .await
            .unwrap()
            .expect("photo");
        assert_eq!(stored.data, b"first");
        assert_eq!(stored.content_type, "image/jpeg");

        storage
            .enqueue_contact_cleanup("user@example.com", "card-a", Some("etag-a"))
            .await
            .unwrap();
        // Idempotent: the same orphan enqueued twice is one row, and the FIRST
        // fingerprint (the one describing the abandoned object) is kept.
        storage
            .enqueue_contact_cleanup("user@example.com", "card-a", Some("etag-later"))
            .await
            .unwrap();
        storage
            .enqueue_contact_cleanup("user@example.com", "card-b", None)
            .await
            .unwrap();
        storage
            .enqueue_contact_cleanup("other@example.com", "card-c", None)
            .await
            .unwrap();
        let pending = storage
            .pending_contact_cleanup("user@example.com", 10)
            .await
            .unwrap();
        assert_eq!(
            pending,
            vec![
                ("card-a".to_string(), Some("etag-a".to_string())),
                ("card-b".to_string(), None),
            ]
        );

        storage
            .delete_contact_cleanup("user@example.com", "card-a")
            .await
            .unwrap();
        let pending = storage
            .pending_contact_cleanup("user@example.com", 10)
            .await
            .unwrap();
        assert_eq!(pending, vec![("card-b".to_string(), None)]);
        // The limit is honoured oldest-first.
        assert_eq!(
            storage
                .pending_contact_cleanup("other@example.com", 1)
                .await
                .unwrap(),
            vec![("card-c".to_string(), None)]
        );
    }

    /// A refused cleanup must not starve the queue: rotating it moves it behind
    /// every never-attempted row (the sweep re-selects the oldest `limit` ids).
    #[tokio::test]
    async fn rotate_contact_cleanup_moves_a_refused_id_to_the_back() {
        let storage = mem_storage().await;
        for id in ["a", "b", "c"] {
            storage
                .enqueue_contact_cleanup("u@example.com", id, None)
                .await
                .unwrap();
        }
        storage
            .rotate_contact_cleanup("u@example.com", "a", Some("etag-a"))
            .await
            .unwrap();
        assert_eq!(
            storage
                .pending_contact_cleanup("u@example.com", 10)
                .await
                .unwrap(),
            vec![
                ("b".to_string(), None),
                ("c".to_string(), None),
                ("a".to_string(), Some("etag-a".to_string())),
            ],
            "a refused id goes to the back without being lost, keeping its fingerprint"
        );
        // Rotation is idempotent in effect and never duplicates the row.
        storage
            .rotate_contact_cleanup("u@example.com", "a", Some("etag-a"))
            .await
            .unwrap();
        assert_eq!(
            storage
                .pending_contact_cleanup("u@example.com", 10)
                .await
                .unwrap(),
            vec![
                ("b".to_string(), None),
                ("c".to_string(), None),
                ("a".to_string(), Some("etag-a".to_string())),
            ]
        );
    }

    /// Rotating an id a concurrent sweep already completed must not revive it.
    #[tokio::test]
    async fn rotate_contact_cleanup_does_not_revive_a_completed_record() {
        let storage = mem_storage().await;
        storage
            .enqueue_contact_cleanup("u@example.com", "a", None)
            .await
            .unwrap();
        storage
            .delete_contact_cleanup("u@example.com", "a")
            .await
            .unwrap();
        storage
            .rotate_contact_cleanup("u@example.com", "a", None)
            .await
            .unwrap();
        assert!(
            storage
                .pending_contact_cleanup("u@example.com", 10)
                .await
                .unwrap()
                .is_empty(),
            "a row deleted by another sweep must not be re-inserted"
        );
    }
}
