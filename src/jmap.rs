// src/jmap.rs
//
// JMAP (JSON Meta Application Protocol) client for email and calendar
// operations with Stalwart Mailserver v1.1.0.
//
// JMAP (RFC 8621) provides efficient email query/get/sync operations
// via a single HTTP endpoint. Stalwart v1.1.0 supports JMAP natively
// at the /jmap/ path with Basic authentication.
//
// This module implements:
// - Email query (search/list emails in a mailbox)
// - Email get (fetch full email content)
// - Email sync (delta updates via state tokens)
// - Email submission (send email via EmailSubmission/set, RFC 8621 §2.7)
// - Mailbox query/get (list email folders)
// - Calendar query/get (list calendars, draft-ietf-jmap-calendars-26)
// - CalendarEvent query/get/set/destroy (calendar CRUD)
// - CalendarEvent/parse (iCalendar → JSCalendar conversion)
// - Free-busy via Principal/getAvailability
//
// The gateway uses JMAP for email reading/syncing AND email submission,
// eliminating the need for SMTP between gateway and Stalwart.
// JMAP Calendar (urn:ietf:params:jmap:calendars) replaces CalDAV for
// calendar operations when available, with CalDAV as fallback.

use crate::auth::CredentialCheck;
use anyhow::{Result, anyhow};
use dashmap::DashMap;
use moka::Expiry;
use moka::sync::Cache;
use percent_encoding::percent_decode_str;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, trace, warn};

/// Default `maxChanges` for `Email/changes` calls (RFC 8621 §4.4) when a
/// caller does not request a specific bound. Matches the historical page
/// size used across the gateway's JMAP callers.
pub const DEFAULT_EMAIL_CHANGES_MAX: u32 = 500;

/// JMAP core capability URN (RFC 8620 §2). The session advertises the
/// server's request limits (`maxObjectsInGet`, `maxObjectsInSet`,
/// `maxSizeRequest`, …) under this key.
pub const JMAP_CORE_CAPABILITY: &str = "urn:ietf:params:jmap:core";

/// Fallback for the session's `maxObjectsInGet` when the server omits it.
/// RFC 8620 §2 requires the value, but a conforming client must not assume it
/// is present; 500 matches the value Stalwart v1.1.0 advertises, so an
/// absent capability degrades to the same behaviour as a present one.
pub const DEFAULT_MAX_OBJECTS_IN_GET: usize = 500;

/// Split an id list into consecutive slices of at most `max` ids.
///
/// `max` is clamped to at least 1 so a server advertising `0` (or a caller
/// passing `0`) yields single-id slices instead of spinning on an empty chunk
/// forever.
pub fn chunk_ids(ids: &[String], max: usize) -> Vec<&[String]> {
    ids.chunks(max.max(1)).collect()
}

/// SHA-256 (first 16 bytes, lowercase hex) over an event's JSCalendar object.
///
/// Stalwart v1.1.0 does not expose a JMAP `@etag` for `CalendarEvent`, so the
/// gateway derives a stable, content-addressed token instead: two reads of an
/// unchanged event yield the same value and any content change yields a new
/// one. The value is computed over the object's canonical
/// [`serde_json::to_string`] form, which is deterministic for `serde_json`'s
/// default `BTreeMap`-backed `Value::Object` (sorted keys). The JMAP `id` is
/// never included, so a re-created event with identical content keeps the same
/// token. `server_etag`, when the server *does* expose one, wins.
///
/// Used for both the change signal (a `CalendarEvent/changes` delta already
/// names its changed ids, so this only guards the initial snapshot diff) and
/// the EWS `ChangeKey`.
pub fn calendar_event_etag(event: &Value, server_etag: Option<&str>) -> String {
    if let Some(e) = server_etag.map(str::trim).filter(|s| !s.is_empty()) {
        return e.trim_matches('"').to_string();
    }
    use sha2::Digest as _;
    let bytes = serde_json::to_vec(event).unwrap_or_default();
    let digest = sha2::Sha256::digest(&bytes);
    const_hex::encode(&digest[..16])
}

/// `maxChanges` requested per `CalendarEvent/changes` page while draining a
/// change chain. Large enough to drain a realistic backlog in one or two
/// round-trips, small enough that a page is a bounded response.
const CALENDAR_CHANGES_PAGE_SIZE: u32 = 500;

/// Upper bound on ids accumulated across a `CalendarEvent/changes` drain, so a
/// pathological backend cannot loop forever. Anything past this bound stays
/// behind the intermediate `newState` and is drained by the next Sync's
/// follow-up delta (the intermediate state is persisted with
/// `has_more_changes = true` and the EAS response signals `<MoreAvailable/>`),
/// so nothing is lost.
const MAX_CALENDAR_CHANGE_ACCUMULATION: usize = 5000;

/// Upper bound on the number of `CalendarEvent/changes` pages drained in one
/// call, independent of the id count (a page may legitimately report
/// `hasMoreChanges` with few ids). Mirrors the accumulation bound's intent.
const MAX_CALENDAR_CHANGE_PAGES: usize = 100;

/// Remove duplicates from an id list, preserving first-seen order.
fn dedupe_ids(ids: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id.clone()) {
            out.push(id);
        }
    }
    out
}

/// Upper bound on `ContactCard/query` pages walked by
/// [`JmapClient::list_contact_cards`]; a server that ignores `position` would
/// otherwise loop forever.
const CONTACT_LIST_MAX_PAGES: usize = 200;

/// The server-advertised `maxObjectsInGet` for this session (RFC 8620 §2).
///
/// Falls back to [`DEFAULT_MAX_OBJECTS_IN_GET`] when the core capability is
/// missing or omits the value. A server that advertises `0` is treated as
/// advertising 1 (the value is a maximum, and 0 would be unsatisfiable).
pub fn session_max_objects_in_get(session: &JmapSession) -> usize {
    session
        .capabilities
        .get(JMAP_CORE_CAPABILITY)
        .and_then(|c| c.get("maxObjectsInGet"))
        .and_then(|v| v.as_u64())
        .map(|n| (n.max(1)) as usize)
        .unwrap_or(DEFAULT_MAX_OBJECTS_IN_GET)
}

/// Fallback `maxSizeUpload` when the server omits it (RFC 8620 §2's minimum).
pub const DEFAULT_MAX_SIZE_UPLOAD: usize = 10_000_000;
/// Fallback `maxSizeRequest` when the server omits it.
pub const DEFAULT_MAX_SIZE_REQUEST: usize = 10_000_000;
/// Fallback `maxConcurrentRequests` when the server omits it (Stalwart's
/// default session value, AUDIT.md §7).
pub const DEFAULT_MAX_CONCURRENT_REQUESTS: usize = 4;
/// Fallback `maxMethodCalls` when the server omits it (RFC 8620 §2 default).
pub const DEFAULT_MAX_METHOD_CALLS: usize = 32;

fn session_core_u64(session: &JmapSession, key: &str, default: usize) -> usize {
    session
        .capabilities
        .get(JMAP_CORE_CAPABILITY)
        .and_then(|c| c.get(key))
        .and_then(|v| v.as_u64())
        .map(|n| n.max(1) as usize)
        .unwrap_or(default)
}

/// The server-advertised `maxSizeUpload` (RFC 8620 §2) in bytes.
pub fn session_max_size_upload(session: &JmapSession) -> usize {
    session_core_u64(session, "maxSizeUpload", DEFAULT_MAX_SIZE_UPLOAD)
}

/// The server-advertised `maxSizeRequest` (RFC 8620 §2) in bytes.
pub fn session_max_size_request(session: &JmapSession) -> usize {
    session_core_u64(session, "maxSizeRequest", DEFAULT_MAX_SIZE_REQUEST)
}

/// The server-advertised `maxMethodCalls` (RFC 8620 §2).
pub fn session_max_method_calls(session: &JmapSession) -> usize {
    session_core_u64(session, "maxMethodCalls", DEFAULT_MAX_METHOD_CALLS)
}

/// The request limits that matter to bulk/binary uploads.
#[derive(Clone, Copy, Debug)]
pub struct SessionLimits {
    pub max_objects_in_get: usize,
    pub max_size_upload: usize,
    pub max_size_request: usize,
    pub max_concurrent_requests: usize,
    pub max_method_calls: usize,
}

impl SessionLimits {
    /// Derive the limits from a session document.
    pub fn from_session(session: &JmapSession) -> Self {
        Self {
            max_objects_in_get: session_max_objects_in_get(session),
            max_size_upload: session_max_size_upload(session),
            max_size_request: session_max_size_request(session),
            max_concurrent_requests: session_core_u64(session, "maxConcurrentRequests", 4),
            max_method_calls: session_core_u64(session, "maxCallsInRequest", 32),
        }
    }
}

/// Helper: deserialize a field that may be either a single object, an array, or null.
/// This accommodates servers that sometimes return a single object instead of an array
/// for address fields (from, to, cc, bcc, replyTo). Returns `None` for null, `Some(vec)` otherwise.
///
/// The type `T` must be `DeserializeOwned` because we materialize the JSON value locally
/// and then deserialize `T` from it; borrowing from the deserializer lifetime is not allowed.
fn one_or_array<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(None);
    }
    match value {
        Value::Array(arr) => arr
            .into_iter()
            .map(|v| T::deserialize(v).map_err(serde::de::Error::custom))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => {
            let single = T::deserialize(value).map_err(serde::de::Error::custom)?;
            Ok(Some(vec![single]))
        }
    }
}

/// Deserialize a JMAP `messageId` (RFC 8621 §4.1.3: `"String[]|null"`) into the
/// single value the gateway's consumers use.
///
/// The RFC type is an ARRAY, so a server that follows the contract (Stalwart
/// does) sends `["<id@host>"]`; a scalar `String` is still accepted because the
/// stubs and some older servers emit one. Anything that is neither (and any
/// non-string element) is an error: silently dropping the whole `Email/get`
/// page would make the collection look empty.
fn message_id_from_wire<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s)),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) => return Ok(Some(s)),
                    Value::Null => {}
                    other => {
                        return Err(serde::de::Error::custom(format!(
                            "messageId element is not a string: {other}"
                        )));
                    }
                }
            }
            Ok(None)
        }
        other => Err(serde::de::Error::custom(format!(
            "messageId is neither a string nor an array: {other}"
        ))),
    }
}

/// Exact `Message-ID` comparison. RFC 5322 §3.6.4 wraps the value in angle
/// brackets, while RFC 8621 §4.1.1 models it bare, and servers differ on which
/// form they return; the brackets and surrounding whitespace are therefore
/// ignored. The comparison itself is case-SENSITIVE: the JMAP `header` filter
/// already matched case-insensitively, and the whole point of this check is to
/// reject a different message that merely contained the id as a substring.
fn message_id_eq(a: &str, b: &str) -> bool {
    fn bare(raw: &str) -> &str {
        let t = raw.trim();
        t.strip_prefix('<')
            .and_then(|r| r.strip_suffix('>'))
            .unwrap_or(t)
            .trim()
    }
    bare(a) == bare(b)
}

/// Page size of the Sent-copy candidate scan
/// ([`JmapClient::sent_copy_by_message_id`]). One page is one JMAP batch
/// (`Email/query` + `Email/get`), so the common case — zero or one candidate —
/// costs exactly one round trip.
const SENT_CANDIDATE_PAGE: usize = 50;

/// Hard page cap for one Sent-copy reconciliation (500 candidates). Past it the
/// answer degrades to `Capped` rather than walking an unbounded result set.
const SENT_CANDIDATE_MAX_PAGES: usize = 10;

/// Outcome of the Sent-copy `Message-ID` reconciliation
/// ([`JmapClient::sent_copy_by_message_id`]).
///
/// The JMAP `header` filter (RFC 8621 §4.4.1) is a CASE-INSENSITIVE SUBSTRING
/// match, so a hit alone does not prove the same message; the candidate's own
/// `Message-ID` is read back and compared exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentCopyMatch {
    /// A candidate's `Message-ID` equals the requested id exactly.
    Exact(String),
    /// Candidates matched the server's substring filter but the server exposed
    /// no `Message-ID` to confirm an exact match. Treated as a match so a retry
    /// cannot append a duplicate Sent copy.
    Unconfirmed,
    /// No candidate matched at all.
    None,
    /// The page cap was reached without an exact match. This is NOT
    /// `Unconfirmed`: every readable candidate carried a DIFFERENT
    /// `Message-ID`, so no evidence of the earlier attempt exists. Callers
    /// that must decide whether to resend treat it as "unknown", not "sent".
    Capped,
}

/// JMAP session object (RFC 8621 §2.1)
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapSession {
    pub api_url: String,
    pub download_url: String,
    pub upload_url: String,
    pub event_source_url: String,
    pub state: String,
    pub username: String,
    pub accounts: HashMap<String, JmapAccount>,
    pub primary_accounts: HashMap<String, String>,
    pub capabilities: HashMap<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapAccount {
    pub name: String,
    pub is_personal: bool,
    pub is_read_only: bool,
    pub account_capabilities: HashMap<String, Value>,
}

/// Outcome of a successful windowed blob download for an EAS ItemOperations
/// Fetch ([MS-ASCMD] §2.2.1.10): the requested bytes plus the metadata the
/// response `Properties` element carries ([MS-ASCMD] §2.2.3.139.2).
#[derive(Clone, Debug)]
pub struct BlobRangeFetch {
    /// The bytes inside the requested window (already sliced; not the whole
    /// blob when a range was requested).
    pub data: Vec<u8>,
    /// `Content-Type` reported by the backend, for
    /// `AirSyncBase:ContentType` ([MS-ASAIRS] §2.2.2.18.2).
    pub content_type: String,
    /// Whole-blob size in bytes, for `Total` ([MS-ASCMD] §2.2.3.184.2).
    pub total_size: Option<u64>,
    /// Half-open absolute window `[start, end)` that `data` actually covers
    /// — the authoritative value for the response `Range` element
    /// ([MS-ASCMD] §2.2.3.143.2: "The byte-range that is specified by the
    /// server in the response is the authoritative value").
    pub window: (u64, u64),
    /// Whether the window was served in full. `false` means EOF was reached
    /// first, which maps to ItemOperations status 17 ("Partial success").
    pub complete: bool,
}

/// Typed failure of a windowed blob download, each variant mapping onto an
/// ItemOperations Fetch status ([MS-ASCMD] §2.2.3.177.8):
/// `InvalidBlobId`/`NotFound` → 15, `AccessDenied` → 16, `Server` → 3,
/// `TooLarge` → 11, `RangeTooLarge`/`RangeStartsPastEof` → 8.
#[derive(Debug)]
pub enum BlobFetchError {
    /// The blobId is not a legal RFC 8620 `Id`.
    InvalidBlobId,
    /// The backend has no such blob (404/410).
    NotFound(String),
    /// The backend refused the download (401/403).
    AccessDenied(String),
    /// Transport failure, backend 5xx, or a failed session lookup.
    Server(anyhow::Error),
    /// The whole item exceeds the per-request budget (no range requested).
    TooLarge { total: u64, limit: usize },
    /// The requested byte range exceeds the per-request window budget.
    RangeTooLarge { requested: u64, limit: usize },
    /// The requested range starts at or after the end of the item.
    RangeStartsPastEof { total: u64 },
}

impl std::fmt::Display for BlobFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBlobId => write!(f, "Invalid JMAP blobId"),
            Self::NotFound(msg) => write!(f, "{msg}"),
            Self::AccessDenied(msg) => write!(f, "{msg}"),
            Self::Server(e) => write!(f, "{e}"),
            Self::TooLarge { total, limit } => write!(
                f,
                "JMAP blob too large: {total} bytes exceeds the {limit}-byte budget"
            ),
            Self::RangeTooLarge { requested, limit } => write!(
                f,
                "Byte range too large: {requested} bytes exceeds the {limit}-byte window budget"
            ),
            Self::RangeStartsPastEof { total } => {
                write!(f, "Byte range starts at or past end of {total}-byte item")
            }
        }
    }
}

impl std::error::Error for BlobFetchError {}

/// Typed size-cap rejection from [`JmapClient::download_blob_capped`].
///
/// Callers that treat "too large" as "not served" (contact photos) must be
/// able to tell it apart from a real backend failure, which stays retryable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobTooLarge {
    pub limit: usize,
}

impl std::fmt::Display for BlobTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JMAP blob exceeds the {}-byte budget", self.limit)
    }
}

impl std::error::Error for BlobTooLarge {}

/// Whether an error from [`JmapClient::download_blob_capped`] is the size-cap
/// rejection (as opposed to a transport/backend failure).
pub fn is_blob_too_large(e: &anyhow::Error) -> bool {
    e.downcast_ref::<BlobTooLarge>().is_some()
}

/// JMAP API request (RFC 8621 §3.1)
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapRequest {
    pub using: Vec<String>,
    pub method_calls: Vec<JmapMethodCall>,
}

/// A JMAP method call, serialized as a 3-element array per RFC 8621 §3.2:
/// `["methodName", {arguments}, "id"]`.
///
/// Using a tuple representation is critical because JMAP servers (including
/// Stalwart) reject object-form method calls with a 400 `notRequest` error:
/// "invalid type: map, expected an array with 3 elements".
#[derive(Clone, Debug)]
pub struct JmapMethodCall {
    pub name: String,
    pub arguments: Value,
    pub id: String,
}

impl Serialize for JmapMethodCall {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // RFC 8621 §3.2: Each invocation is represented as an array of 3 elements:
        // [String:method name, {arguments}, String:method id]
        (&self.name, &self.arguments, &self.id).serialize(serializer)
    }
}

/// JMAP API response
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapResponse {
    pub method_responses: Vec<(String, Value, String)>,
}

/// A message copy that stopped partway through: `created` messages were already
/// copied before the failure. Reporting a bare error would make the caller treat
/// the whole request as failed and re-copy those messages on retry (duplicating
/// An `Email/set` move whose response left some patched ids UNACCOUNTED for
/// (neither `updated` nor `notUpdated`): the confirmed moves stand, the
/// unresolved ids may or may not have moved and must be reconciled before a
/// retry.
#[derive(Debug)]
pub struct MoveUnresolved {
    /// Ids the server confirmed as updated.
    pub updated: usize,
    /// Ids the response did not account for.
    pub unresolved: Vec<String>,
}

impl std::fmt::Display for MoveUnresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Email/set move left {} id(s) unaccounted for after {} confirmed",
            self.unresolved.len(),
            self.updated
        )
    }
}

impl std::error::Error for MoveUnresolved {}

/// them), so the count travels with the error.
#[derive(Debug)]
pub struct CopyPartialFailure {
    pub created: usize,
    pub source: anyhow::Error,
}

impl std::fmt::Display for CopyPartialFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "email copy stopped after {} copied message(s): {}",
            self.created, self.source
        )
    }
}

impl std::error::Error for CopyPartialFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// What one `JmapClient::copy_email_chunk` accomplished.
struct ChunkCopyOutcome {
    /// Copies the server CONFIRMED (`Email/import#created`).
    created: usize,
    /// Whether the `Email/import` request was actually sent. A chunk whose
    /// sources all vanished sends nothing, so a later failure is still a plain
    /// backend error rather than partial completion.
    imported: bool,
}

/// Why one copy chunk stopped. The distinction decides whether a retry is safe.
enum ChunkCopyError {
    /// Failed BEFORE `Email/import` was submitted: no copy of this chunk exists.
    BeforeImport(anyhow::Error),
    /// The import was submitted but did not account for every creation id:
    /// `confirmed` copies exist and the rest are unknown.
    Unconfirmed {
        confirmed: usize,
        source: anyhow::Error,
    },
}

/// One page of [`JmapClient::list_email_ids_with_keywords_page`].
pub struct EmailKeywordPage {
    /// `(jmap id, sorted keyword names)` for the page.
    pub entries: Vec<(String, Vec<String>)>,
    /// Absolute query position to resume at.
    pub next_position: u64,
    /// Mailbox size reported by the page (`calculateTotal: true`).
    pub total: u64,
    /// Whether a further page exists.
    pub more: bool,
    /// The `Email/query` state this page was computed from (RFC 8620 §5.5).
    pub query_state: String,
}

/// JMAP Email object (RFC 8621 §4.1)
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapEmail {
    pub id: Option<String>,
    #[serde(default)]
    pub blob_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub mailbox_ids: Option<HashMap<String, bool>>,
    #[serde(default)]
    pub keywords: Option<HashMap<String, bool>>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub received_at: Option<String>,
    #[serde(default)]
    pub sent_at: Option<String>,
    #[serde(default)]
    pub has_attachment: Option<bool>,
    #[serde(default, deserialize_with = "one_or_array")]
    pub from: Option<Vec<JmapEmailAddress>>,
    #[serde(default, deserialize_with = "one_or_array")]
    pub to: Option<Vec<JmapEmailAddress>>,
    #[serde(default, deserialize_with = "one_or_array")]
    pub cc: Option<Vec<JmapEmailAddress>>,
    #[serde(default, deserialize_with = "one_or_array")]
    pub bcc: Option<Vec<JmapEmailAddress>>,
    #[serde(default, deserialize_with = "one_or_array")]
    pub reply_to: Option<Vec<JmapEmailAddress>>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub preview: Option<String>,
    #[serde(default)]
    pub body_values: Option<HashMap<String, JmapBodyValue>>,
    #[serde(default)]
    pub text_body: Option<Vec<JmapBodyPart>>,
    #[serde(default)]
    pub html_body: Option<Vec<JmapBodyPart>>,
    #[serde(default)]
    pub attachments: Option<Vec<JmapAttachment>>,
    /// Full MIME structure (RFC 8621 §4.1.3 `bodyStructure`). Only populated
    /// when `bodyStructure` is requested via the Email/get property list. Kept
    /// as a generic JSON value because the structure is recursive and the
    /// gateway only needs it to locate attachment part ids, not full typing.
    #[serde(default)]
    pub body_structure: Option<Value>,
    /// Raw RFC 5322 message headers as a single CRLF-delimited blob (RFC 8621
    /// §4.1.3 `header:raw`). Only populated when explicitly requested.
    #[serde(default, rename = "header:raw")]
    pub header_raw: Option<String>,
    /// Sender envelope (RFC 8621 §4.1.3 `sender`).
    #[serde(default, deserialize_with = "one_or_array")]
    pub sender: Option<Vec<JmapEmailAddress>>,
    /// Message-ID header value, sans angle brackets (RFC 8621 §4.1.3 `messageId`).
    /// The wire type is `String[]|null`; the gateway keeps the first value.
    #[serde(default, deserialize_with = "message_id_from_wire")]
    pub message_id: Option<String>,
    /// In-Reply-To header value(s) (RFC 8621 §4.1.3 `inReplyTo`).
    #[serde(default)]
    pub in_reply_to: Option<Vec<String>>,
    /// References header value(s) (RFC 8621 §4.1.3 `references`).
    #[serde(default)]
    pub references: Option<Vec<String>>,
}

impl JmapEmail {
    /// True if the email has the `$draft` keyword (RFC 8621 §4.1.1).
    pub fn is_draft(&self) -> bool {
        self.keywords
            .as_ref()
            .is_some_and(|k| k.contains_key("$draft"))
    }

    /// Expose the user-defined keyword labels (those without the reserved `$`
    /// prefix used for JMAP system flags) for callers that surface them as EWS
    /// Categories. System keywords are not user categories and are excluded.
    pub fn category_labels(&self) -> Vec<String> {
        self.keywords
            .as_ref()
            .map(|k| k.keys().filter(|k| !k.starts_with('$')).cloned().collect())
            .unwrap_or_default()
    }

    /// The email's active keywords (those set to `true`), sorted — the same
    /// canonical form the EAS flag baseline stores (`list_email_ids_with_keywords_page`).
    pub fn sorted_active_keywords(&self) -> Vec<String> {
        let mut keywords: Vec<String> = self
            .keywords
            .as_ref()
            .map(|m| {
                m.iter()
                    .filter(|(_, v)| **v)
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
        keywords.sort();
        keywords
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapEmailAddress {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapBodyValue {
    pub value: String,
    #[serde(default)]
    pub is_encoding_problem: Option<bool>,
    /// RFC 8621 §4.1.4 `isTruncated`: true when the server returned fewer
    /// bytes than `maxBodyValueSize` ... i.e. the value was cut short. The
    /// EAS body renderer maps this to `<AirSyncBase:Truncated>`.
    #[serde(default)]
    pub is_truncated: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapBodyPart {
    pub part_id: String,
    #[serde(default)]
    pub blob_id: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(rename = "type")]
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub charset: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapAttachment {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub blob_id: Option<String>,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(rename = "type")]
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

/// JMAP Mailbox object (RFC 8621 §5.1)
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapMailbox {
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub sort_order: Option<u64>,
    #[serde(default)]
    pub total_emails: Option<u64>,
    #[serde(default)]
    pub unread_emails: Option<u64>,
    #[serde(default)]
    pub total_threads: Option<u64>,
    #[serde(default)]
    pub unread_threads: Option<u64>,
    #[serde(default)]
    pub is_subscribed: Option<bool>,
    /// JMAP sharing data (`shareWith`, draft-ietf-jmap-sharing; Stalwart
    /// exposes per-principal rights objects). Absent when the server does
    /// not advertise sharing or the mailbox is not shared.
    #[serde(default, rename = "shareWith")]
    pub share_with: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}

/// Result of an Email/query call
#[derive(Clone, Debug)]
pub struct EmailListResult {
    pub emails: Vec<JmapEmail>,
    pub total: u64,
    pub can_calculate_changes: bool,
    pub query_state: String,
    /// Current state of the Email data type (from Email/get response).
    /// Used as `sinceState` for subsequent `Email/changes` calls.
    pub state: String,
    /// RFC 8620 §5.5 `anchorNotFound`: the query carried an `anchor` that no
    /// longer exists in the result set. The result is empty; the caller falls
    /// back to numeric `position` paging.
    pub anchor_not_found: bool,
    /// RFC 8620 §5.5 response `position`: the zero-based index of the first
    /// returned id within the COMPLETE result set. This is the authoritative
    /// absolute progress of a paged walk — unlike a locally accumulated
    /// numeric offset, it stays correct when an `anchor` is used or when a
    /// concurrent deletion shifts the tail.
    pub query_position: u64,
    /// The final id in `Email/query`'s `/ids` order, NOT `Email/get`'s result
    /// order. RFC 8620 permits reordered get results, so the continuation
    /// anchor must come from query order to avoid re-delivering or skipping
    /// items across pages.
    pub query_last_id: Option<String>,
}

impl EmailListResult {
    /// An empty result (no emails, no state) for a folder that cannot be
    /// queried — an unmapped role, an Outbox, or a mailbox lookup that found
    /// nothing.
    pub fn empty() -> Self {
        EmailListResult {
            emails: Vec::new(),
            total: 0,
            can_calculate_changes: false,
            query_state: String::new(),
            state: String::new(),
            anchor_not_found: false,
            query_position: 0,
            query_last_id: None,
        }
    }
}

/// Result of an Email/changes call
#[derive(Clone, Debug)]
pub struct EmailChangesResult {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub destroyed: Vec<String>,
    pub new_state: String,
    pub has_more_changes: bool,
}

/// Result of a CalendarEvent/changes call
#[derive(Clone, Debug)]
pub struct CalendarChangesResult {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub destroyed: Vec<String>,
    pub new_state: String,
    pub has_more_changes: bool,
}

/// Result of a Mailbox/query call
#[derive(Clone, Debug)]
pub struct MailboxListResult {
    pub mailboxes: Vec<JmapMailbox>,
    pub total: u64,
}

/// Outcome of a JMAP `Mailbox/set` `destroy` (RFC 8621 §2.5). Distinguishes the
/// three cases a caller must react to differently: the mailbox is gone
/// (`Destroyed`), the mailbox was already absent so the desired end state holds
/// (`AlreadyGone`, RFC 8620 §5.3 `notFound`), or the server refused the destroy
/// for another reason (`Refused`: `mailboxHasEmail`, `mailboxHasChild`,
/// `forbidden`, …).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailboxDestroyOutcome {
    Destroyed,
    AlreadyGone,
    Refused,
}

impl MailboxDestroyOutcome {
    /// Whether the desired backend end state — the mailbox being absent — is
    /// known to hold. A transport/method error has no outcome value and must
    /// not be treated as gone by callers.
    pub const fn is_gone(self) -> bool {
        matches!(self, Self::Destroyed | Self::AlreadyGone)
    }
}

/// Outcome of a `ContactCard/set` destroy (RFC 9610 §3 / RFC 8620 §5.3).
///
/// Mirrors [`MailboxDestroyOutcome`]: an already-absent card is the desired end
/// state, so a queued cleanup must be dropped rather than retried forever.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactCardDestroyOutcome {
    /// The backend confirmed the destroy in `destroyed`.
    Destroyed,
    /// The backend answered `notFound` — the card is already absent.
    AlreadyGone,
    /// The backend refused, or the result was ambiguous: the card may exist.
    Refused,
    /// The `ifInState` guard was rejected with `stateMismatch` (RFC 8620
    /// §5.3): the card (or the collection) changed since the state the caller
    /// pinned, so the destroy was NOT applied and the card must be kept.
    Changed,
}

impl ContactCardDestroyOutcome {
    /// Whether the desired backend end state — the card being absent — is known
    /// to hold.
    pub const fn is_gone(self) -> bool {
        matches!(self, Self::Destroyed | Self::AlreadyGone)
    }
}

/// Outcome of an authoritative membership read for one message in one mailbox
/// (see [`JmapClient::email_mailbox_membership`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmailMailboxMembership {
    /// The message exists and belongs to the requested mailbox.
    Member,
    /// The message exists but does not belong to the requested mailbox.
    NotMember,
    /// The backend reports the message as `notFound` (deleted).
    Absent,
}

/// Parameters for querying emails via JMAP.
pub struct QueryEmailsParams<'a> {
    pub account_id: &'a str,
    pub filter: Option<Value>,
    pub sort: Option<Vec<Value>>,
    pub position: u64,
    pub limit: u64,
    /// RFC 8620 §5.5 `anchor`: an id at which the window starts instead of the
    /// numeric `position`. A caller resuming a paged walk pins the last item it
    /// delivered so a concurrent deletion cannot shift the tail below a stale
    /// numeric offset and skip a message. When set, `position` is ignored by
    /// the server (RFC 8620 §5.5) and a not-found anchor surfaces as
    /// [`EmailListResult::anchor_not_found`] so the caller can fall back.
    pub anchor: Option<&'a str>,
    /// RFC 8620 §5.5 `anchorOffset`: the index of the first result relative to
    /// the anchor. `0` includes the anchor itself; `1` starts immediately
    /// after it. Only meaningful when `anchor` is set.
    pub anchor_offset: i32,
    pub username: &'a str,
    pub password: &'a SecretString,
}

/// Parameters for submitting an email via JMAP EmailSubmission/set (RFC 8621 §2.7).
pub struct SubmitEmailParams<'a> {
    pub account_id: &'a str,
    pub from: &'a str,
    pub to: &'a [String],
    pub cc: &'a [String],
    pub bcc: &'a [String],
    pub subject: &'a str,
    pub text_body: &'a str,
    pub html_body: Option<&'a str>,
    /// In-Reply-To header values (message IDs without angle brackets,
    /// RFC 8621 §4.1.3), used by SmartReply/Reply cross-protocol threading.
    pub in_reply_to: Option<&'a [String]>,
    /// References header values (message IDs without angle brackets).
    pub references: Option<&'a [String]>,
    pub username: &'a str,
    pub password: &'a SecretString,
}

// ---------------------------------------------------------------------------
// JMAP Calendar data types (draft-ietf-jmap-calendars-26)
// ---------------------------------------------------------------------------

/// JMAP capability URN for calendar operations (draft-ietf-jmap-calendars §1.5.1).
pub const JMAP_CAL_CAPABILITY: &str = "urn:ietf:params:jmap:calendars";

/// JMAP capability URN for availability/free-busy (draft-ietf-jmap-calendars §1.5.2).
pub const JMAP_CAL_AVAILABILITY_CAPABILITY: &str = "urn:ietf:params:jmap:principals:availability";

/// JMAP capability URN for Stalwart's admin/directory extension. Stalwart
/// exposes the server-wide directory (accounts, groups, mailing lists, domains)
/// through a set of `x:Account/*`, `x:MailingList/*`, `x:Domain/*` and
/// `x:Directory/*` JMAP methods advertised under this capability. This is the
/// supported replacement for the deprecated Stalwart REST admin API
/// (`/api/{v1|v2|...}`); the gateway's directory service (GAL / ResolveNames /
/// OAB / NSPI) and OOF Sieve management talk to Stalwart exclusively through
/// JMAP and never through the legacy REST endpoints.
pub const JMAP_STALWART_CAPABILITY: &str = "urn:stalwart:jmap";

/// JMAP capability URN for Sieve Scripts (RFC 9661). Used by the inbox-rules
/// engine to store the user's filter script via `SieveScript/get`/`set`.
pub const JMAP_SIEVE_CAPABILITY: &str = "urn:ietf:params:jmap:sieve";

/// JMAP capability URN for the vacation response / OOF autoresponder
/// (RFC 8621 §8). Stalwart keeps this SEPARATE from the user's Sieve rules
/// script, so OOF and rules cannot clobber each other (AUDIT.md §3).
pub const JMAP_VACATION_CAPABILITY: &str = "urn:ietf:params:jmap:vacationresponse";

/// JMAP capability URN for email submission (RFC 8621 §7).
pub const JMAP_SUBMISSION_CAPABILITY: &str = "urn:ietf:params:jmap:submission";

/// JMAP capability URN for contacts (RFC 9610).
pub const JMAP_CONTACTS_CAPABILITY: &str = "urn:ietf:params:jmap:contacts";

/// Request-scoped inputs for a verified calendar-probe destroy
/// ([`JmapClient::probe_destroy_confirmed`]). Grouping them keeps the helper
/// under clippy's argument-count threshold.
struct DestroyProbeCtx<'a> {
    session: &'a JmapSession,
    method: &'a str,
    account_id: &'a str,
    ids: &'a [String],
    username: &'a str,
    password: &'a SecretString,
}

/// Result of the deploy-time JMAP Calendars capability verification
/// (`JmapClient::verify_calendar_capability_deploy`).
#[derive(Clone, Debug, Default)]
pub struct CalendarCapabilityReport {
    /// Whether the session advertises `urn:ietf:params:jmap:calendars`.
    pub capability_present: bool,
    /// Raw capability object advertised by the server.
    pub capability_details: Option<Value>,
    /// Primary account ID for the calendars capability.
    pub account_id: Option<String>,
    /// draft-ietf-jmap-calendars §1.5.1 fields extracted from the capability.
    pub max_calendars_per_event: Option<u64>,
    pub min_date_time: Option<String>,
    pub max_date_time: Option<String>,
    pub max_expanded_query_duration: Option<String>,
    pub max_participants_per_event: Option<u64>,
    pub may_create_calendar: Option<bool>,
    /// `Calendar/get` against the primary account succeeded.
    pub calendar_get_ok: bool,
    /// `CalendarEvent/query` against the primary account succeeded.
    pub calendar_event_query_ok: bool,
    /// The write probe succeeded: an ICS document converted to structured
    /// JSCalendar properties (via `ics_to_jscalendar_event` +
    /// `jscalendar_write_payload`, the exact helpers `set_calendar_event`
    /// uses) came back with its content applied. This is the write path the
    /// gateway uses for created events.
    pub ics_round_trip_ok: bool,
    /// The write probe succeeded for a structured event with
    /// `recurrenceRule` + `recurrenceOverrides` (an excluded occurrence),
    /// verified by read-back and by occurrence-window query expansion.
    pub structured_recurrence_ok: bool,
    /// All problems found, for deploy-time diagnostics. Empty when healthy.
    pub issues: Vec<String>,
    /// Informational gaps in the advertised capability object that do NOT
    /// affect gateway operation. draft-ietf-jmap-calendars §1.5.1 declares the
    /// `maxCalendarsPerEvent`/`maxParticipantsPerEvent`/`minDateTime`/
    /// `maxDateTime`/`maxExpandedQueryDuration`/`mayCreateCalendar` fields as
    /// required, but a backend that omits them still functions — Stalwart
    /// v1.1.0 advertises `urn:ietf:params:jmap:calendars` as `{}` and works
    /// correctly. These are surfaced for operators without failing the check.
    pub warnings: Vec<String>,
}

impl CalendarCapabilityReport {
    /// The verification passed with no functional issues. The capability
    /// object's optional/absent metadata fields are reported in `warnings`,
    /// not `issues` (see the `warnings` field docs).
    pub fn is_healthy(&self) -> bool {
        self.capability_present
            && self.calendar_get_ok
            && self.calendar_event_query_ok
            && self.structured_recurrence_ok
            && self.ics_round_trip_ok
            && self.issues.is_empty()
    }

    /// Extract draft-ietf-jmap-calendars §1.5.1 capability fields. The fields
    /// are declared required by the spec, but a backend may omit them and
    /// still work (Stalwart v1.1.0 advertises `{}`); an absent field is
    /// therefore recorded as a non-fatal WARNING, while a field advertised
    /// with the wrong TYPE is a fatal issue. `maxCalendarsPerEvent`/
    /// `maxParticipantsPerEvent` may explicitly be `null` ("no limit") — that
    /// is accepted and stored as `None`.
    fn extract_capability_details(&mut self, details: &Value) {
        self.capability_details = Some(details.clone());
        let Some(obj) = details.as_object() else {
            self.issues.push(format!(
                "calendars capability object is not a JSON object: {}",
                details
            ));
            return;
        };
        let take_u64 =
            |key: &str, issues: &mut Vec<String>, warnings: &mut Vec<String>| -> Option<u64> {
                match obj.get(key) {
                    None => {
                        warnings.push(format!(
                        "calendars capability does not advertise the §1.5.1 field {}; the server \
                         treats it as unset (no limit), which is safe",
                        key
                    ));
                        None
                    }
                    Some(v) if v.is_null() => None,
                    Some(v) => match v.as_u64() {
                        Some(n) => Some(n),
                        None => {
                            issues.push(format!(
                                "capability field {} is not an unsigned integer or null: {}",
                                key, v
                            ));
                            None
                        }
                    },
                }
            };
        let take_string =
            |key: &str, issues: &mut Vec<String>, warnings: &mut Vec<String>| -> Option<String> {
                match obj.get(key) {
                    None => {
                        warnings.push(format!(
                            "calendars capability does not advertise the §1.5.1 field {}; the \
                             gateway does not require it",
                            key
                        ));
                        None
                    }
                    Some(v) => match v.as_str() {
                        Some(s) => Some(s.to_string()),
                        None => {
                            issues.push(format!("capability field {} is not a string: {}", key, v));
                            None
                        }
                    },
                }
            };
        let mut issues = std::mem::take(&mut self.issues);
        let mut warnings = std::mem::take(&mut self.warnings);
        self.max_calendars_per_event = take_u64("maxCalendarsPerEvent", &mut issues, &mut warnings);
        self.max_participants_per_event =
            take_u64("maxParticipantsPerEvent", &mut issues, &mut warnings);
        self.min_date_time = take_string("minDateTime", &mut issues, &mut warnings);
        self.max_date_time = take_string("maxDateTime", &mut issues, &mut warnings);
        self.max_expanded_query_duration =
            take_string("maxExpandedQueryDuration", &mut issues, &mut warnings);
        match obj.get("mayCreateCalendar") {
            None => warnings.push(
                "calendars capability does not advertise the §1.5.1 field mayCreateCalendar; \
                 assuming calendar creation is permitted"
                    .to_string(),
            ),
            Some(v) => match v.as_bool() {
                Some(b) => self.may_create_calendar = Some(b),
                None => issues.push(format!(
                    "capability field mayCreateCalendar is not a boolean: {}",
                    v
                )),
            },
        }
        if self.may_create_calendar == Some(false) {
            issues.push(
                "server reports mayCreateCalendar=false — calendar creation via JMAP will fail"
                    .to_string(),
            );
        }
        self.issues = issues;
        self.warnings = warnings;
    }
}

/// A ContactCard record as returned by `ContactCard/get`, carrying the raw
/// JSCard JSON (RFC 9553) plus bookkeeping metadata used for change detection.
#[derive(Clone, Debug)]
pub struct JmapContactCard {
    pub id: String,
    /// Native ETag if the server exposes one (e.g. Stalwart `@etag`).
    pub etag: Option<String>,
    /// Raw JSCard document.
    pub card: Value,
}

/// JMAP Calendar object (draft-ietf-jmap-calendars §4).
/// Represents a named collection of CalendarEvents.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapCalendar {
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub sort_order: Option<u64>,
    #[serde(default)]
    pub is_subscribed: Option<bool>,
    #[serde(default)]
    pub is_visible: Option<bool>,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub default_alerts: Option<Value>,
    #[serde(default)]
    pub default_is_all_day: Option<bool>,
    #[serde(default)]
    pub default_uses_default_alerts: Option<bool>,
    #[serde(default, rename = "type")]
    pub calendar_type: Option<String>,
    #[serde(default)]
    pub scale: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
}

/// JMAP CalendarEvent object (draft-ietf-jmap-calendars §5).
/// Represents a calendar event in JSCalendar format.
/// The `iCalendar` property is requested for gateway compatibility —
/// the gateway needs ICS data to render EWS/EAS calendar items.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapCalendarEvent {
    pub id: Option<String>,
    #[serde(default)]
    pub uid: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub start: Option<Value>,
    #[serde(default)]
    pub end: Option<Value>,
    #[serde(default)]
    pub duration: Option<String>,
    #[serde(default)]
    pub location: Option<Value>,
    #[serde(default)]
    pub participants: Option<Value>,
    #[serde(default)]
    pub alerts: Option<Value>,
    #[serde(default)]
    pub calendar_ids: Option<HashMap<String, bool>>,
    #[serde(default)]
    pub is_all_day: Option<bool>,
    #[serde(default)]
    pub recurrence_rules: Option<Vec<Value>>,
    #[serde(default)]
    pub recurrence_overrides: Option<Value>,
    #[serde(default)]
    pub excluded: Option<Value>,
    #[serde(default)]
    pub sequence: Option<u64>,
    #[serde(default)]
    pub priority: Option<u64>,
    #[serde(default)]
    pub privacy: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub created: Option<String>,
    #[serde(default)]
    pub updated: Option<String>,
    /// The raw JSCalendar `iCalendar` property, requested via
    /// `CalendarEvent/get` with `properties: ["iCalendar"]`. Stalwart does
    /// NOT return an ICS string here — it returns the JSCalendar object for
    /// the source component (`{"convertedProperties":…,"name":"vevent"}`).
    /// It is retained as a [`Value`]; use [`Self::to_ics`] for iCalendar.
    #[serde(rename = "iCalendar")]
    #[serde(default)]
    pub i_calendar: Option<Value>,
    /// The complete raw `CalendarEvent/get` object this event was parsed from.
    /// The JSCalendar data needed to rebuild iCalendar is spread across the
    /// whole object (standard properties plus the `iCalendar` fragment), so
    /// the raw object is retained and converted on demand by
    /// [`Self::to_ics`]. Populated by the JMAP client; `None` for
    /// hand-constructed instances.
    #[serde(skip)]
    pub raw: Option<Value>,
    /// The ETag of the event (from the JMAP response). Used for concurrency
    /// and change tracking, replacing CalDAV's ETag handling.
    #[serde(rename = "@etag")]
    #[serde(default)]
    pub etag: Option<String>,
}

impl JmapCalendarEvent {
    /// iCalendar (ICS) for this event, reconstructed from the JSCalendar
    /// object Stalwart returned.
    ///
    /// Stalwart's `iCalendar` property is a JSCalendar object, not an ICS
    /// string, so this reassembles the whole event object and converts it
    /// with `calcard` (the library Stalwart itself uses). Returns `None` when
    /// no event data was fetched or the conversion yields no component.
    pub fn to_ics(&self) -> Option<String> {
        let ics = self
            .raw
            .as_ref()
            .and_then(crate::jscalendar::jscalendar_event_to_ics);
        if ics.is_none() && self.raw.is_some() {
            warn!(
                target: "jmap",
                event_id = self.id.as_deref().unwrap_or(""),
                "CalendarEvent could not be converted to iCalendar; event skipped"
            );
        }
        ics
    }
}

/// Deserialization mirror of [`JmapCalendarEvent`] that exists solely so the
/// whole server object can be retained in [`JmapCalendarEvent::raw`] on the
/// public serde path. `raw` is `#[serde(skip)]` on the public struct, so a
/// directly deserialized event would otherwise lose the JSCalendar data
/// `to_ics` needs. Kept in lockstep with the public struct's field list.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JmapCalendarEventShadow {
    id: Option<String>,
    #[serde(default)]
    uid: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    start: Option<Value>,
    #[serde(default)]
    end: Option<Value>,
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    location: Option<Value>,
    #[serde(default)]
    participants: Option<Value>,
    #[serde(default)]
    alerts: Option<Value>,
    #[serde(default)]
    calendar_ids: Option<HashMap<String, bool>>,
    #[serde(default)]
    is_all_day: Option<bool>,
    #[serde(default)]
    recurrence_rules: Option<Vec<Value>>,
    #[serde(default)]
    recurrence_overrides: Option<Value>,
    #[serde(default)]
    excluded: Option<Value>,
    #[serde(default)]
    sequence: Option<u64>,
    #[serde(default)]
    priority: Option<u64>,
    #[serde(default)]
    privacy: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    time_zone: Option<String>,
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    updated: Option<String>,
    #[serde(rename = "iCalendar")]
    #[serde(default)]
    i_calendar: Option<Value>,
    #[serde(rename = "@etag")]
    #[serde(default)]
    etag: Option<String>,
}

impl<'de> Deserialize<'de> for JmapCalendarEvent {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Value::deserialize(deserializer)?;
        let shadow = serde_json::from_value::<JmapCalendarEventShadow>(raw.clone())
            .map_err(serde::de::Error::custom)?;
        Ok(JmapCalendarEvent {
            id: shadow.id,
            uid: shadow.uid,
            title: shadow.title,
            description: shadow.description,
            start: shadow.start,
            end: shadow.end,
            duration: shadow.duration,
            location: shadow.location,
            participants: shadow.participants,
            alerts: shadow.alerts,
            calendar_ids: shadow.calendar_ids,
            is_all_day: shadow.is_all_day,
            recurrence_rules: shadow.recurrence_rules,
            recurrence_overrides: shadow.recurrence_overrides,
            excluded: shadow.excluded,
            sequence: shadow.sequence,
            priority: shadow.priority,
            privacy: shadow.privacy,
            status: shadow.status,
            time_zone: shadow.time_zone,
            created: shadow.created,
            updated: shadow.updated,
            i_calendar: shadow.i_calendar,
            raw: Some(raw),
            etag: shadow.etag,
        })
    }
}

/// JSCalendar properties the gateway requests from `CalendarEvent/get` so a
/// faithful iCalendar document can be reconstructed from the response.
///
/// Stalwart's `iCalendar` property holds only the converted-property mapping
/// (`{"convertedProperties":…,"name":"vevent"}`), NOT the event data, so every
/// standard property that maps to an iCalendar line must be requested
/// explicitly. The names are the JSCalendar (RFC 8984) spellings Stalwart
/// accepts; a name it does not recognize is silently dropped, which would lose
/// data — e.g. the JSCalendar spelling is `showWithoutTime`, not `isAllDay`,
/// and `duration` (with a `dtend` mapping in `convertedProperties`), not `end`.
const CALENDAR_EVENT_PROPERTIES: &[&str] = &[
    "uid",
    "title",
    "description",
    "start",
    "duration",
    "timeZone",
    "showWithoutTime",
    "locations",
    "keywords",
    "status",
    "privacy",
    "freeBusyStatus",
    "priority",
    "sequence",
    "created",
    "updated",
    "recurrenceRule",
    "recurrenceOverrides",
    "organizerCalendarAddress",
    "participants",
    "alerts",
    "links",
    "iCalendar",
    // `calendarIds` is the event's calendar-membership map. A scoped EAS/EWS
    // calendar folder filters a fetch by this property, so it MUST be
    // requested — an omitted property is never returned (RFC 8620 §5.1), which
    // would leave the membership map absent and the scope filter unable to
    // reject another calendar's events.
    "calendarIds",
    "@etag",
];

/// The `CalendarEvent/query` filter shared by the snapshot query and its
/// `queryState` stability probe (draft-ietf-jmap-calendars §5.11.1): a
/// half-open `[start, end)` window, optionally narrowed to one calendar.
fn calendar_query_filter(start: &str, end: &str, calendar_id: Option<&str>) -> Value {
    let mut filter = json!({
        "after": start,
        "before": end,
    });
    if let Some(cal_id) = calendar_id {
        filter["inCalendarIds"] = json!([cal_id]);
    }
    filter
}

/// Parse the `list` array of a `CalendarEvent/get` response into events,
/// retaining each raw object so iCalendar can be reconstructed on demand.
///
/// Returns the parsed events and the number of objects that failed to
/// deserialize. Parsing is per element: a single object that fails to
/// deserialize is skipped (and logged) instead of discarding the whole list —
/// the previous whole-list `from_value` turned one unexpected element into zero
/// events. The skip count lets callers avoid advancing sync state past an event
/// they could not process.
fn parse_calendar_event_list(data: &Value) -> (Vec<JmapCalendarEvent>, usize) {
    let Some(list) = data.get("list").and_then(|v| v.as_array()) else {
        return (Vec::new(), 0);
    };
    let mut events = Vec::with_capacity(list.len());
    let mut unparseable = 0usize;
    for item in list {
        match serde_json::from_value::<JmapCalendarEvent>(item.clone()) {
            Ok(event) => events.push(event),
            Err(e) => {
                unparseable += 1;
                warn!(target: "jmap", error = %e, "skipping unparseable CalendarEvent object");
            }
        }
    }
    (events, unparseable)
}

/// First event object from a `CalendarEvent/get` response carried in a batch
/// of JMAP method responses. Used by the write path to read back the event it
/// just created/updated (in the same request, via a `resultOf`/explicit-id
/// `CalendarEvent/get`) and verify the payload was applied.
fn first_calendar_event(response: &JmapResponse) -> Option<Value> {
    response
        .method_responses
        .iter()
        .find(|(m, _, _)| m == "CalendarEvent/get")
        .and_then(|(_, data, _)| data.get("list"))
        .and_then(|list| list.as_array())
        .and_then(|list| list.first())
        .cloned()
}

/// Result of a Calendar/get call.
#[derive(Clone, Debug)]
pub struct CalendarListResult {
    pub calendars: Vec<JmapCalendar>,
    pub total: u64,
}

/// Result of a CalendarEvent/query + CalendarEvent/get call.
#[derive(Clone, Debug)]
pub struct CalendarEventListResult {
    pub events: Vec<JmapCalendarEvent>,
    pub total: u64,
    pub query_state: String,
    /// The `CalendarEvent/get` data-type `state` (draft-ietf-jmap-calendars
    /// §5.7 / RFC 8620 §5.1), captured from the same request. This is the
    /// token `CalendarEvent/changes` accepts as `sinceState`, so it — not the
    /// `CalendarEvent/query` `query_state` — is what the sync path persists
    /// after an initial prime. Empty when the server omitted it.
    pub state: String,
    /// Number of `CalendarEvent/get` objects that failed to deserialize and
    /// were skipped. Callers must not advance sync state while this is non-zero,
    /// or the skipped event would be lost on the next delta.
    pub unparseable: usize,
}

/// A `CalendarEvent/changes` call that the server could not service
/// (RFC 8620 §5.2): the supplied `sinceState` is no longer usable — either
/// the server answered with the `cannotCalculateChanges` error, or it returned
/// no `newState`. The caller must re-prime from a full
/// `CalendarEvent/query` rather than persist a state that would skip changes.
#[derive(Debug, Clone, thiserror::Error)]
#[error("CalendarEvent/changes cannot calculate changes: {0}")]
pub struct CannotCalculateChanges(pub String);

/// The submission outcome is UNKNOWN: the request may have been accepted but no
/// confirmation came back. The caller must NOT retry over SMTP — the message may
/// already be on its way, so a fallback could deliver it twice.
#[derive(Debug)]
pub struct SubmissionUnconfirmed(pub String);

impl std::fmt::Display for SubmissionUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JMAP submission unconfirmed: {}", self.0)
    }
}

impl std::error::Error for SubmissionUnconfirmed {}

/// Result of a CalendarEvent/changes call.
#[derive(Clone, Debug)]
pub struct CalendarEventChangesResult {
    pub created: Vec<String>,
    pub updated: Vec<String>,
    pub destroyed: Vec<String>,
    pub new_state: String,
    pub has_more_changes: bool,
}

/// Parameters for querying calendar events via JMAP.
pub struct QueryCalendarEventsParams<'a> {
    pub account_id: &'a str,
    pub calendar_id: Option<&'a str>,
    pub start: &'a str,
    pub end: &'a str,
    /// RFC 8620 §5.1 `position`: zero-based offset into the sorted result
    /// set. Non-zero positions page through a result set larger than one
    /// `limit`-sized page; the prime path loops on it until every id is
    /// fetched so a truncated snapshot never advances the delta state.
    pub position: u64,
    pub limit: u64,
    pub username: &'a str,
    pub password: &'a SecretString,
}

/// Parameters for creating/updating a calendar event via JMAP.
pub struct SetCalendarEventParams<'a> {
    pub account_id: &'a str,
    pub ics: &'a str,
    pub event_id: Option<&'a str>,
    pub calendar_id: Option<&'a str>,
    pub username: &'a str,
    pub password: &'a SecretString,
}

/// Error returned by [`JmapClient::set_calendar_event`].
///
/// The [`CalendarWriteError::PayloadDiscarded`] variant is distinct so callers
/// can recognise the "the backend accepted the write but stored an empty
/// event" failure and permanently disable the JMAP calendar write path for the
/// process (a build that discards the payload will do so for every write). A
/// read-back that keeps the content marker but alters another written field is
/// reported as [`CalendarWriteError::Other`] instead — see
/// [`crate::jscalendar::WriteVerificationFailure`].
#[derive(Debug, thiserror::Error)]
pub enum CalendarWriteError {
    /// The server accepted `CalendarEvent/set` but the read-back carried no
    /// content marker (title, or start for a titleless event) — the write path
    /// is lossy on this backend.
    #[error("backend discarded the calendar event payload: {0}")]
    PayloadDiscarded(String),
    /// The write MAY have been applied but could not be confirmed: a lost
    /// response, a malformed `CalendarEvent/set` reply, or a read-back /
    /// round-trip failure whose compensating delete also failed. Creating the
    /// event again (the CalDAV fallback) could store a SECOND copy, so the
    /// caller must refuse and let the client retry instead.
    #[error("calendar write outcome unknown: {message}")]
    Ambiguous {
        message: String,
        /// The failure also proved the backend discards the payload, so the
        /// JMAP calendar write path must be disabled for the process.
        payload_discarded: bool,
    },
    /// Any other failure (session, `notCreated`/`notUpdated` rejection, a
    /// read-back content mismatch whose orphan was removed, …) — the backend
    /// provably holds nothing new, so the CalDAV fallback is safe.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl CalendarWriteError {
    /// Whether this failure proves the backend's JMAP calendar write path is
    /// lossy (a reason to fall back to CalDAV for the process lifetime).
    pub fn is_payload_discarded(&self) -> bool {
        match self {
            CalendarWriteError::PayloadDiscarded(_) => true,
            CalendarWriteError::Ambiguous {
                payload_discarded, ..
            } => *payload_discarded,
            CalendarWriteError::Other(_) => false,
        }
    }

    /// Whether the write may have been APPLIED despite the error. The caller
    /// must then refuse (a retryable error) instead of retrying the create on
    /// another backend, which would duplicate the item.
    pub fn may_be_committed(&self) -> bool {
        matches!(self, CalendarWriteError::Ambiguous { .. })
    }
}

/// Duration for which a cached JMAP session is considered valid.
/// Per RFC 8621 §2.1, the session state changes when capabilities or
/// accounts change, which is rare. A 5-minute TTL avoids stale sessions
/// while eliminating redundant HTTP GETs per method call.
const SESSION_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// How long a *positive* JMAP credential probe is trusted before the next
/// probe. Kept short so a password changed directly on Stalwart takes effect
/// within this window even before the gateway's own eviction kicks in.
const SESSION_AUTH_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// How long an *authoritatively rejected* credential probe is remembered,
/// bounding repeated bad-password probes against Stalwart. A successful login
/// for the same user evicts these immediately (`invalidate_other_session_auth`).
const SESSION_AUTH_NEGATIVE_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// Default capacity of the credential-probe cache when a `JmapClient` is built
/// via [`JmapClient::new`] (the `AppState` path injects the operator's
/// `GATEWAY_AUTH_CACHE_MAX_ENTRIES`). Bounds memory when many distinct
/// credentials are probed (e.g. a username scan that never logs in again).
const DEFAULT_SESSION_AUTH_MAX_ENTRIES: u64 = 10_000;

/// Build the `onSuccessUpdateEmail` patch (RFC 8621 §7.5) that moves a newly
/// submitted message out of every Drafts mailbox, into every Sent mailbox, and
/// clears its `$draft` keyword.
///
/// Returns an error if either mailbox-role list is empty: an empty result would
/// otherwise produce an `Email/set` patch that removes the message from Drafts
/// without adding it anywhere, leaving the Email with zero `mailboxIds`, which
/// RFC 8621 §4.1 forbids. Callers must therefore reject submission when either
/// role cannot be resolved.
fn build_submission_success_patch(
    drafts_ids: &[String],
    sent_ids: &[String],
) -> Result<serde_json::Value> {
    if drafts_ids.is_empty() {
        return Err(anyhow!("Cannot submit: no Drafts mailbox resolved"));
    }
    if sent_ids.is_empty() {
        return Err(anyhow!("Cannot submit: no Sent mailbox resolved"));
    }

    let mut patch = serde_json::Map::new();
    for mb in drafts_ids {
        patch.insert(format!("mailboxIds/{mb}"), json!(null));
    }
    for mb in sent_ids {
        patch.insert(format!("mailboxIds/{mb}"), json!(true));
    }
    patch.insert("keywords/$draft".to_string(), json!(null));
    Ok(serde_json::Value::Object(patch))
}

/// JMAP client for email and calendar operations via Stalwart Mailserver.
#[derive(Clone)]
pub struct JmapClient {
    base_url: String,
    client: reqwest::Client,
    /// Cached sessions keyed by username, with expiry time.
    session_cache: Arc<DashMap<String, (Instant, Arc<JmapSession>)>>,
    /// Credential-probe cache keyed by `username:sha256(password)`.
    ///
    /// The EAS/EWS front doors authenticate every request; without this, each
    /// one costs a full JMAP `GET /session` round-trip (see AUDIT.md §18). A
    /// positive entry short-circuits that probe for the configured positive
    /// TTL; a negative entry is held for the shorter negative TTL. Backend
    /// outages are never cached. This mirrors the higher-level
    /// `auth::AuthVerifier` cache and, crucially, collapses the burst of
    /// per-request probes fired on a cold start (container restart) into a
    /// single backend round-trip.
    ///
    /// The TTLs and capacity are injected by the owner (`AppState`) so the
    /// client cache can never outlive the verifier cache that governs the
    /// documented `GATEWAY_AUTH_CACHE_TTL_SECS` contract, and so the map is
    /// bounded (moka enforces both the per-entry TTL and `max_capacity`).
    session_auth: Cache<String, SessionAuthEntry>,
    /// Number of `health_check` probes handled by THIS client instance.
    /// Observability hook letting the readiness endpoint's tests prove the
    /// probe goes through the shared §18 client rather than a throwaway
    /// construction (AUDIT.md §20).
    health_probes: Arc<std::sync::atomic::AtomicU64>,
    /// In-flight cap on backend requests (AUDIT.md §7). Stalwart advertises
    /// `maxConcurrentRequests` and closes connections past it; queueing locally
    /// keeps a burst of EAS/EWS work from being answered with a reset.
    request_permits: Arc<tokio::sync::Semaphore>,
    /// Short-lived `Identity/get` cache keyed by `username:accountId`.
    ///
    /// `EmailSubmission/set` REQUIRES `identityId` (RFC 8621 §7.5); a missing
    /// one makes every submission a `notCreated` error (AUDIT.md §1). The
    /// identity set changes rarely, so it is cached per account for
    /// [`IDENTITY_CACHE_TTL`] to avoid a round-trip on every send.
    identity_cache: IdentityCache,
}

/// Per-account `Identity/get` cache: `username:accountId` → (fetched-at, list).
type IdentityCache = Arc<DashMap<String, (Instant, Arc<Vec<JmapIdentity>>)>>;

/// How long a resolved `Identity/get` list is reused for submission.
const IDENTITY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// A JMAP `Identity` object (RFC 8621 §6) — the properties the submission
/// path needs.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JmapIdentity {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
}

impl JmapIdentity {
    /// The address this identity sends from, lower-cased and without a
    /// `mailto:` scheme. `None` when the server supplied no `email`.
    pub fn email_lower(&self) -> Option<String> {
        self.email.as_deref().map(normalize_address)
    }
}

/// The `From` address the client asked to send as is not one of the account's
/// identities (RFC 8621 §7.5): the server will reject the submission, and a
/// SMTP fallback would reject the same envelope. This is a PERMANENT error —
/// callers must NOT fall back to another transport.
#[derive(Debug, Clone)]
pub struct FromAddressNotPermitted(pub String);

impl std::fmt::Display for FromAddressNotPermitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the From address {:?} is not one of this account's JMAP identities",
            self.0
        )
    }
}

impl std::error::Error for FromAddressNotPermitted {}

/// The message is too large for the JMAP upload path (RFC 8620 §2
/// `maxSizeUpload`/`maxSizeRequest`). Callers answer a protocol-specific
/// "message too large" status instead of a generic server error (AUDIT.md §8).
#[derive(Debug, Clone)]
pub struct MessageTooLarge {
    pub size: usize,
    pub limit: usize,
}

impl std::fmt::Display for MessageTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "message of {} bytes exceeds the JMAP backend limit of {} bytes",
            self.size, self.limit
        )
    }
}

impl std::error::Error for MessageTooLarge {}

/// Lower-case an address and strip a leading `mailto:` scheme.
fn normalize_address(addr: &str) -> String {
    let trimmed = addr.trim();
    let bare = trimmed
        .strip_prefix("mailto:")
        .or_else(|| trimmed.strip_prefix("MAILTO:"))
        .unwrap_or(trimmed);
    bare.trim().to_ascii_lowercase()
}

/// Vacation response (RFC 8621 §8, `urn:ietf:params:jmap:vacationresponse`).
///
/// Stalwart implements the OOF autoresponder as this singleton object, stored
/// as its own managed Sieve script — SEPARATE from the user's rules script.
/// OOF and inbox rules therefore cannot clobber each other (AUDIT.md §3).
#[derive(Clone, Debug, Default, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VacationResponse {
    #[serde(default)]
    pub is_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_body: Option<String>,
}

/// Cached outcome of a single JMAP credential probe.
#[derive(Clone, Copy, Debug)]
struct SessionAuthEntry {
    valid: bool,
}

/// Per-entry TTL for the JMAP credential-probe cache: positives live for the
/// configured positive TTL, negatives for the shorter negative TTL. Backend
/// errors are never inserted, so they need no lifetime.
#[derive(Clone, Copy)]
struct SessionAuthExpiry {
    positive: std::time::Duration,
    negative: std::time::Duration,
}

impl Expiry<String, SessionAuthEntry> for SessionAuthExpiry {
    fn expire_after_create(
        &self,
        _key: &String,
        value: &SessionAuthEntry,
        _created_at: Instant,
    ) -> Option<std::time::Duration> {
        Some(if value.valid {
            self.positive
        } else {
            self.negative
        })
    }
}

/// Outcome of a JMAP `Email/set` update, surfaced by
/// [`JmapClient::update_email_checked`]. Carries the ids the server reports
/// as `updated`, the (`id`, `description`) pairs it rejected with
/// `notUpdated`, and any method-level `error` rejection. Lets the MAPI
/// property-write handlers distinguish a real success from a silent
/// server-side rejection instead of masking failure as success
/// (qodo #3/#5, cubic #23).
#[derive(Debug, Clone, Default)]
pub struct EmailSetOutcome {
    /// Ids the server listed in the `updated` map (RFC 8621 §5.3). A write is
    /// acknowledged only when the target id appears here.
    pub updated: Vec<String>,
    /// (`id`, `description`) pairs the server refused to update
    /// (the `notUpdated` map, RFC 8621 §4.5).
    pub not_updated: Vec<(String, String)>,
    /// Non-empty when the server rejected the whole method (e.g. rate limit,
    /// `accountNotFound`). `None` means no method-level error.
    pub method_error: Option<String>,
    /// The method error's RFC 8620 §3.6.2 `type` (e.g. `serverFail`,
    /// `serverPartialFail`), when the server supplied a usable one. Callers use
    /// it to tell a TRANSIENT whole-method failure from a permanent rejection.
    pub method_error_type: Option<String>,
}

/// A stored Sieve script's identity, as returned by `SieveScript/get`.
#[derive(Clone, Debug)]
pub struct SieveScriptRef {
    id: String,
    blob_id: Option<String>,
    is_active: bool,
}

/// Interpreted outcome of a batch that carries an `EmailSubmission/set`.
///
/// RFC 8621 §7.5: a send is CONFIRMED only by a `created.s0.id` entry.
/// Everything else is either a definite rejection (the server answered and
/// did not accept the message — a retry is safe) or an UNKNOWN outcome (the
/// submission may have been applied, so a retry could deliver it twice).
#[derive(Debug, Default)]
struct SubmissionAck {
    /// `created.e0.id` from a batch `Email/set`, when the batch created one.
    email_id: String,
    /// The positive `created.s0.id` submission acknowledgment.
    submission_id: Option<String>,
    /// A definite per-id rejection (`notCreated`) from either method.
    rejected: Option<String>,
    /// A method-level `error` entry (call id, arguments).
    method_error: Option<(String, Value)>,
    /// Whether an `EmailSubmission/set` response entry was present.
    saw_submission: bool,
}

impl SubmissionAck {
    fn from_responses(responses: &[(String, Value, String)]) -> Self {
        let mut ack = Self::default();
        for (method, data, call_id) in responses {
            // RFC 8620 §3.6.2: a failed invocation is a method-level
            // `error`. Recorded, not decided here — the implicit `Email/set`
            // that files the message into Sent shares the submission's call
            // id, so an error can arrive AFTER the submission was accepted.
            if method == "error" {
                ack.method_error = Some((call_id.clone(), data.clone()));
                continue;
            }
            if method == "Email/set" {
                if let Some(not_created) = non_empty_not_created(data) {
                    ack.rejected = Some(format!("Email/set failed: {not_created}"));
                }
                // Only a real create result sets the id. The implicit Sent
                // filing shares the call id and reports `updated`, not
                // `created`; a `"created": null` there must not blank the id
                // the create already captured.
                if let Some(id) = data
                    .get("created")
                    .and_then(|c| c.get("e0"))
                    .and_then(|e0| e0.get("id"))
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
                {
                    ack.email_id = id.to_string();
                }
            }
            if method == "EmailSubmission/set" {
                ack.saw_submission = true;
                if let Some(not_created) = non_empty_not_created(data) {
                    ack.rejected = Some(format!("EmailSubmission/set failed: {not_created}"));
                }
                ack.submission_id = data
                    .get("created")
                    .and_then(|c| c.get("s0"))
                    .and_then(|c| c.get("id"))
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
            }
        }
        ack
    }

    /// Decide a batched create+submit (`submit_email`). Returns the created
    /// email id on a confirmed submission.
    fn confirm(self) -> Result<String> {
        // A confirmed submission is authoritative: the submission referenced
        // `#e0`, so the email exists, and any `Email/set` rejection in the same
        // batch describes the implicit Sent filing, not the send. Failing here
        // would make `send_email` fall back to SMTP and deliver twice.
        if self.submission_id.is_some() {
            // The message WAS accepted. A later invocation failure (the
            // implicit Sent filing) must not fail the send: the caller would
            // fall back to SMTP and deliver it twice.
            if let Some((call_id, data)) = self.method_error {
                tracing::warn!(
                    target: "jmap",
                    call_id = %call_id,
                    error = %data,
                    "JMAP submission was accepted but a later invocation failed; the message was sent, its Sent copy may be missing"
                );
            }
            if self.email_id.is_empty() {
                tracing::warn!(
                    target: "jmap",
                    "JMAP submission was accepted but the batch reported no created email id"
                );
            }
            return Ok(self.email_id);
        }
        if let Some(rejected) = self.rejected {
            return Err(anyhow!(rejected));
        }
        if self.method_error.is_some() {
            return Err(
                self.unconfirmed_error("JMAP EmailSubmission/set did not confirm the submission")
            );
        }
        if self.email_id.is_empty() {
            // The batch produced no created id and no explicit rejection:
            // the submission may still have been accepted, so this is an
            // UNKNOWN outcome, never a success.
            return Err(anyhow::Error::new(SubmissionUnconfirmed(
                "JMAP Email/set reported no created email for the submission".to_string(),
            )));
        }
        Err(self.unconfirmed_error("JMAP EmailSubmission/set did not confirm the submission"))
    }

    /// Decide a submit of an existing draft (`submit_existing_email`).
    fn confirm_existing(self) -> Result<()> {
        // See `confirm`: a confirmed submission is authoritative.
        if self.submission_id.is_some() {
            if let Some((call_id, data)) = self.method_error {
                tracing::warn!(
                    target: "jmap",
                    call_id = %call_id,
                    error = %data,
                    "JMAP submission was accepted but a later invocation failed; the message was sent, its Sent copy may be missing"
                );
            }
            return Ok(());
        }
        if let Some(rejected) = self.rejected {
            return Err(anyhow!(rejected));
        }
        Err(self.unconfirmed_error("JMAP EmailSubmission/set did not confirm the submission"))
    }

    /// Error for an unconfirmed submission. A non-partial method error is a
    /// definite rejection; `serverPartialFail`, a missing method response or
    /// a response without confirmation leaves the outcome UNKNOWN.
    fn unconfirmed_error(self, no_confirmation: &str) -> anyhow::Error {
        if let Some((call_id, data)) = self.method_error {
            // RFC 8620 §3.6.6 `serverPartialFail`: the server failed
            // partway through, so the submission may have been accepted.
            if data.get("type").and_then(|v| v.as_str()) == Some("serverPartialFail") {
                return anyhow::Error::new(SubmissionUnconfirmed(format!(
                    "JMAP invocation {call_id} failed partway through: {data}"
                )));
            }
            return anyhow!("JMAP invocation {call_id} failed: {data}");
        }
        if !self.saw_submission {
            return anyhow::Error::new(SubmissionUnconfirmed(
                "JMAP EmailSubmission/set returned no method response".to_string(),
            ));
        }
        anyhow::Error::new(SubmissionUnconfirmed(no_confirmation.to_string()))
    }
}

/// `notCreated` counts as a rejection only when it is non-empty: RFC 8621
/// §5.3 allows an empty object on success.
fn non_empty_not_created(data: &Value) -> Option<&Value> {
    data.get("notCreated")
        .filter(|v| !v.is_null())
        .filter(|v| v.as_object().is_none_or(|o| !o.is_empty()))
}

impl JmapClient {
    /// Standard Email/get property list (RFC 8621 §4.1.3) covering everything
    /// the gateway needs to render EWS/EAS: the metadata used by SyncFolderItems
    /// / FindItem / Sync plus the richer fields (`attachments`, `header:raw`,
    /// `bodyStructure`) required for full-fidelity GetItem rendering.
    pub(crate) const MAIL_PROPERTIES: &[&str] = &[
        "id",
        "blobId",
        "threadId",
        "mailboxIds",
        "keywords",
        "size",
        "receivedAt",
        "sentAt",
        "hasAttachment",
        "from",
        "sender",
        "to",
        "cc",
        "bcc",
        "replyTo",
        "subject",
        "preview",
        "bodyValues",
        "textBody",
        "htmlBody",
        "attachments",
        "bodyStructure",
        "messageId",
        "inReplyTo",
        "references",
        "header:raw",
    ];
    /// Create a new JMAP client pointing at the Stalwart JMAP endpoint.
    pub fn new(base_url: &str) -> Result<Self> {
        Self::with_session_auth(
            base_url,
            SESSION_AUTH_TTL,
            SESSION_AUTH_NEGATIVE_TTL,
            DEFAULT_SESSION_AUTH_MAX_ENTRIES,
        )
    }

    /// Test-only: a client whose HTTP timeout is short, so a stalled backend
    /// can be exercised without waiting the production 30 s.
    #[cfg(test)]
    pub(crate) fn with_http_timeout(base_url: &str, timeout: std::time::Duration) -> Result<Self> {
        let mut client = Self::new(base_url)?;
        client.client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|e| anyhow!("Failed to create JMAP HTTP client: {}", e))?;
        Ok(client)
    }

    /// Create a JMAP client whose credential-probe cache uses the given
    /// positive/negative TTLs and capacity.
    ///
    /// `AppState` derives `positive_ttl` from the verifier's
    /// `auth_cache_ttl_secs` so the client cache can never extend the
    /// documented auth-cache contract (AUDIT.md §18), and caps the cache size
    /// so a scan of usernames that never log in again cannot grow it without
    /// bound.
    pub fn with_session_auth(
        base_url: &str,
        positive_ttl: std::time::Duration,
        negative_ttl: std::time::Duration,
        max_entries: u64,
    ) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| anyhow!("Failed to create JMAP HTTP client: {}", e))?;

        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
            session_cache: Arc::new(DashMap::new()),
            session_auth: Cache::builder()
                .max_capacity(max_entries.max(1))
                .expire_after(SessionAuthExpiry {
                    positive: positive_ttl,
                    negative: negative_ttl,
                })
                .build(),
            health_probes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            request_permits: Arc::new(tokio::sync::Semaphore::new(DEFAULT_MAX_CONCURRENT_REQUESTS)),
            identity_cache: Arc::new(DashMap::new()),
        })
    }

    /// Get the base URL for this JMAP client.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Cap the number of in-flight backend requests (AUDIT.md §7). Called by
    /// `AppState` with `GATEWAY_JMAP_MAX_CONCURRENT_REQUESTS`.
    pub fn with_concurrency_limit(mut self, max: usize) -> Self {
        self.request_permits = Arc::new(tokio::sync::Semaphore::new(max.max(1)));
        self
    }

    /// How many `health_check` probes this client instance has handled.
    pub fn health_probe_count(&self) -> u64 {
        self.health_probes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Derive the JMAP base URL from the CalDAV base URL.
    ///
    /// Stalwart serves JMAP at the same host as CalDAV, replacing
    /// the /dav/ path with /jmap/. For example:
    ///   http://stalwart:8080/dav → http://stalwart:8080/jmap
    pub fn derive_from_caldav(caldav_base: &str) -> String {
        let url = caldav_base.trim_end_matches('/');
        // Replace /dav suffix with /jmap
        if let Some(idx) = url.rfind("/dav") {
            format!("{}/jmap", &url[..idx])
        } else {
            // Fallback: append /jmap
            format!("{}/jmap", url)
        }
    }

    /// Build the Basic Authorization header value.
    pub(crate) fn basic_auth_header(username: &str, password: &SecretString) -> String {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!(
            "{}:{}",
            username,
            password.expose_secret()
        ));
        format!("Basic {}", encoded)
    }

    /// Swap the scheme+host[+port] of a JMAP URL template (e.g. `downloadUrl`
    /// or `uploadUrl`) with the configured internal `base_url`, preserving the
    /// path, query, and `{accountId}`/`{blobId}` placeholders.
    ///
    /// Returns `None` if `template` is not a valid URL with a host part.
    fn internalize_template(template: &str, base_url: &str) -> Option<String> {
        // Find where the path begins (3rd '/' after the scheme, or first '/' overall).
        let scheme_end = template.find("://")?;
        let after_scheme = &template[scheme_end + 3..];
        let path_start = after_scheme.find('/').map(|p| scheme_end + 3 + p)?;
        let template_path = &template[path_start..];
        let base = base_url.trim_end_matches('/');
        Some(format!("{base}{template_path}"))
    }

    /// Build the download URL for a blob, validating that `blob_id` conforms
    /// to the RFC 8620 `Id` character set (URL-safe base64 alphabet without
    /// padding, `A-Za-z0-9_-`). `blob_id` reaches the handler from the
    /// client-supplied EAS `FileReference`; rejecting anything outside the
    /// allowed alphabet prevents `/`, `?`, `..` etc. from altering the
    /// request path or query of the URL constructed from `downloadUrl`.
    fn download_blob_url(
        &self,
        session: &JmapSession,
        account_id: &str,
        blob_id: &str,
    ) -> Result<String> {
        if blob_id.is_empty()
            || !blob_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(anyhow!("Invalid JMAP blobId: {:?}", blob_id));
        }
        let template = if session.download_url.is_empty() {
            format!(
                "{}/download/{{accountId}}/{{blobId}}",
                self.base_url.trim_end_matches('/')
            )
        } else {
            session.download_url.clone()
        };
        Ok(template
            .replace("{accountId}", account_id)
            .replace("{blobId}", blob_id))
    }

    /// Download a raw blob by `blobId` (RFC 8621 §4.1.3 `downloadUrl`).
    ///
    /// The session `downloadUrl` template contains `{accountId}` and
    /// `{blobId}` placeholders; Stalwart expects the path
    /// `/download/{accountId}/{blobId}` with optional `?name=`/`?type=`.
    /// Returns the raw bytes of the attachment (or the full MIME body when
    /// `blobId` is the email's own `blobId`).
    pub async fn download_blob(
        &self,
        account_id: &str,
        blob_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Vec<u8>> {
        let session = self.get_session(username, password).await?;
        let url = self.download_blob_url(&session, account_id, blob_id)?;
        let auth = Self::basic_auth_header(username, password);

        trace!(target: "jmap", url = %url, blob_id = %blob_id, "Downloading JMAP blob");

        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, &auth)
            .send()
            .await
            .map_err(|e| anyhow!("JMAP blob download failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("JMAP blob download returned {}: {}", status, body));
        }

        Ok(resp
            .bytes()
            .await
            .map_err(|e| anyhow!("JMAP blob download body read failed: {}", e))?
            .to_vec())
    }

    /// Download a blob like [`Self::download_blob`], but with a hard byte cap
    /// enforced *while streaming* the body.
    ///
    /// `download_blob` buffers the whole response via `resp.bytes()`; with a
    /// raised attachment size cap that would let an oversized blob be pulled
    /// fully into memory before any limit check runs. This variant instead
    /// consumes `bytes_stream()` chunk-by-chunk and aborts the transfer as
    /// soon as the accumulated bytes exceed `max_bytes`. The `Content-Length`
    /// header (when present) is checked up front so oversized blobs are
    /// rejected before the first body byte is transferred.
    ///
    /// Returns the blob bytes together with the `Content-Type` reported by the
    /// server (defaulting to `application/octet-stream` when absent), so
    /// callers can propagate it to EAS `AirSyncBase:ContentType`.
    pub async fn download_blob_capped(
        &self,
        account_id: &str,
        blob_id: &str,
        username: &str,
        password: &SecretString,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, String)> {
        let session = self.get_session(username, password).await?;
        let url = self.download_blob_url(&session, account_id, blob_id)?;
        let auth = Self::basic_auth_header(username, password);

        trace!(target: "jmap", url = %url, blob_id = %blob_id, max_bytes, "Downloading JMAP blob (capped, streaming)");

        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, &auth)
            .send()
            .await
            .map_err(|e| anyhow!("JMAP blob download failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("JMAP blob download returned {}: {}", status, body));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| "application/octet-stream".to_string());

        if let Some(len) = resp.content_length()
            && len > max_bytes as u64
        {
            return Err(anyhow::Error::new(BlobTooLarge { limit: max_bytes }));
        }

        let mut buf = Vec::with_capacity(
            usize::try_from(resp.content_length().unwrap_or(0).min(max_bytes as u64))
                .unwrap_or(max_bytes),
        );
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk.map_err(|e| anyhow!("JMAP blob download stream failed: {}", e))?;
            if buf.len() + chunk.len() > max_bytes {
                return Err(anyhow::Error::new(BlobTooLarge { limit: max_bytes }));
            }
            buf.extend_from_slice(&chunk);
        }

        Ok((buf, content_type))
    }
    /// Download a blob for an EAS ItemOperations Fetch
    /// ([MS-ASCMD] §2.2.1.10), honoring an optional client byte-range
    /// ([MS-ASCMD] §2.2.3.143.2: "For attachments, the range applies to the
    /// file content").
    ///
    /// Unlike [`Self::download_blob_capped`], which buffers the whole body,
    /// this variant only *retains* the bytes inside the requested window:
    /// bytes before the window are counted and discarded, and the transfer
    /// is aborted as soon as the last wanted byte has been received whenever
    /// the total size is already known from `Content-Length`. The window
    /// buffer is additionally bounded by `max_bytes`, which maps the
    /// gateway's per-request attachment budget onto the spec's checkpoint
    /// mechanism ("Facilitates a checkpoint to improve the reliability of
    /// large data downloads", [MS-ASCMD] §2.2.3.125.3): a client can pull an
    /// attachment larger than the budget in consecutive window requests.
    ///
    /// `range` is a half-open `[start, end)` window in absolute blob
    /// coordinates. `None` fetches the whole item, subject to `max_bytes`.
    ///
    /// The returned `total_size` is the whole blob's size when the server
    /// advertises it via `Content-Length` or the transfer reached EOF while
    /// scanning; it is `None` only when a windowed transfer was cut short
    /// before EOF with no `Content-Length` available — in that case the
    /// response omits the optional `Total` element rather than reporting a
    /// wrong value ([MS-ASCMD] §2.2.3.184.2: Total "indicates the total size
    /// of an item on the server").
    pub async fn download_blob_range(
        &self,
        account_id: &str,
        blob_id: &str,
        username: &str,
        password: &SecretString,
        range: Option<std::ops::Range<u64>>,
        max_bytes: usize,
    ) -> std::result::Result<BlobRangeFetch, BlobFetchError> {
        if blob_id.is_empty()
            || !blob_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            // [MS-ASCMD] §2.2.3.177.8 status 15: "Attachment fetch provider -
            // Attachment or attachment ID is invalid."
            return Err(BlobFetchError::InvalidBlobId);
        }
        let range = range.filter(|r| r.start < r.end);
        let window_len = match &range {
            Some(r) => {
                let len = r.end - r.start;
                if len > max_bytes as u64 {
                    // Status 8: "The byte-range is invalid or too large."
                    return Err(BlobFetchError::RangeTooLarge {
                        requested: len,
                        limit: max_bytes,
                    });
                }
                len
            }
            None => 0,
        };

        let session = self
            .get_session(username, password)
            .await
            .map_err(BlobFetchError::Server)?;
        let url = self
            .download_blob_url(&session, account_id, blob_id)
            .map_err(|_| BlobFetchError::InvalidBlobId)?;
        let auth = Self::basic_auth_header(username, password);

        trace!(target: "jmap", url = %url, blob_id = %blob_id, ?range, max_bytes, "Downloading JMAP blob (windowed)");

        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, &auth)
            .send()
            .await
            .map_err(|e| BlobFetchError::Server(anyhow!("JMAP blob download failed: {}", e)))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(match status.as_u16() {
                401 | 403 => BlobFetchError::AccessDenied(format!(
                    "JMAP blob download returned {}: {}",
                    status, body
                )),
                404 | 410 => BlobFetchError::NotFound(format!(
                    "JMAP blob download returned {}: {}",
                    status, body
                )),
                _ => BlobFetchError::Server(anyhow!(
                    "JMAP blob download returned {}: {}",
                    status,
                    body
                )),
            });
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let content_length = resp.content_length();
        if let (Some(len), None) = (content_length, &range)
            && len > max_bytes as u64
        {
            // [MS-ASCMD] §2.2.3.177.8 status 11: "The requested data size is
            // too large." The client can retry with explicit windowed ranges.
            return Err(BlobFetchError::TooLarge {
                total: len,
                limit: max_bytes,
            });
        }
        if let (Some(len), Some(r)) = (content_length, &range) {
            // A window entirely past EOF has no bytes to serve: status 8
            // ("The byte-range is invalid or too large").
            if r.start >= len {
                return Err(BlobFetchError::RangeStartsPastEof { total: len });
            }
        }

        // The transfer needs to continue past the window's last byte only
        // while the total size is still unknown; with `Content-Length`
        // present the stream is cut as soon as the window is complete. The
        // declared length travels with the stop position so the early return
        // names the authoritative total without re-reading headers.
        let stop_after = match (&range, content_length) {
            (Some(r), Some(total)) => Some((r.end, total)),
            _ => None,
        };

        let mut data: Vec<u8> = Vec::with_capacity(usize::try_from(window_len).unwrap_or(0));
        let mut position: u64 = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk.map_err(|e| {
                BlobFetchError::Server(anyhow!("JMAP blob download stream failed: {}", e))
            })?;
            let chunk_start = position;
            let chunk_end = position + chunk.len() as u64;
            match &range {
                // One chunk can straddle the window boundaries: copy only
                // the intersection of [chunk_start, chunk_end) with the
                // requested window.
                Some(want) => {
                    let copy_from = chunk_start.max(want.start).saturating_sub(chunk_start);
                    let copy_to = chunk_end.min(want.end).saturating_sub(chunk_start);
                    if copy_to > copy_from {
                        data.extend_from_slice(&chunk[copy_from as usize..copy_to as usize]);
                    }
                }
                None => {
                    data.extend_from_slice(&chunk);
                    if data.len() > max_bytes {
                        return Err(BlobFetchError::TooLarge {
                            total: chunk_end,
                            limit: max_bytes,
                        });
                    }
                }
            }
            position = chunk_end;
            if let Some((stop, total)) = stop_after
                && position >= stop
            {
                // The window is fully covered and the total is known from
                // Content-Length — nothing more to learn from the stream.
                let (start, end) = range
                    .as_ref()
                    .map(|r| (r.start, r.end))
                    .expect("stop implies a range");
                return Ok(BlobRangeFetch {
                    data,
                    content_type,
                    total_size: Some(total),
                    window: (start, end),
                    complete: true,
                });
            }
        }
        // EOF: the whole body has been seen, so the total is exact — the
        // declared Content-Length when the server sent one, otherwise the
        // bytes actually received. A windowed request that hit EOF before
        // covering its full span served fewer bytes than requested
        // ([MS-ASCMD] §2.2.3.177.8 status 17: "Partial success").
        let total_size = content_length.unwrap_or(position);
        if let Some(r) = &range
            && r.start >= position
        {
            // The stream ended before the window's first byte, so no byte of
            // the window exists — the same semantics the Content-Length
            // precheck applies ([MS-ASCMD] §2.2.3.177.8 status 8: "The
            // byte-range is invalid or too large"). Without this, a streamed
            // body would build an inverted (start > end) window that renders
            // as a nonsensical Range and underflows the inclusive-end
            // conversion.
            return Err(BlobFetchError::RangeStartsPastEof { total: position });
        }
        let (window, complete) = match &range {
            Some(r) => ((r.start, position.min(r.end)), position >= r.end),
            None => ((0, position), true),
        };
        Ok(BlobRangeFetch {
            data,
            content_type,
            total_size: Some(total_size),
            window,
            complete,
        })
    }

    /// Upload a raw blob to JMAP (RFC 8621 §4.1.2 `uploadUrl`).
    ///
    /// Uploads raw bytes as a JMAP blob and returns the assigned `blobId`.
    /// The caller typically then uses `Email/set` with `create` or `update`
    /// to associate the blob with an email (e.g. as `textBody`, `htmlBody`,
    /// or an attachment via `blobId` in the `blobId` property).
    /// The `name` parameter is optional; if provided it sets the suggested
    /// filename for the blob.
    ///
    /// Implementation note: Per RFC 8621 and RFC 9404, blob upload is performed
    /// by POSTing raw bytes to the session's `uploadUrl` (with `{accountId}`
    /// substituted), not via a JSON `Blob/upload` method call. The `blobId` is
    /// derived from the response (typically from a `Location` header or body).
    pub async fn upload_blob(
        &self,
        account_id: &str,
        data: &[u8],
        _name: Option<&str>,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let session = self.get_session(username, password).await?;
        // RFC 8620 §3.2: the session uploadUrl is a URI Template containing
        // {accountId}; substitute it. Fall back to the legacy path layout if
        // the template is absent.
        let url = {
            let template = session.upload_url.trim();
            if template.is_empty() {
                format!(
                    "{}/upload/{}/",
                    self.base_url.trim_end_matches('/'),
                    urlencoding::encode(account_id)
                )
            } else if template.contains("{accountId}") {
                template.replace("{accountId}", &urlencoding::encode(account_id))
            } else {
                template
                    .parse::<url::Url>()
                    .map(|_| template.to_string())
                    .map_err(|_| anyhow!("Invalid JMAP upload URL template: {}", template))?
            }
        };
        // Credentials must never be sent to a host other than the configured
        // JMAP base: the session-advertised uploadUrl is pinned to the same
        // origin (scheme/host/port) as the configured base URL.
        fn same_origin(a: &str, b: &str) -> Result<()> {
            let pa = url::Url::parse(a)?;
            let pb = url::Url::parse(b)?;
            if pa.scheme() == pb.scheme()
                && pa.host_str() == pb.host_str()
                && pa.port_or_known_default() == pb.port_or_known_default()
            {
                Ok(())
            } else {
                Err(anyhow!(
                    "Refusing to send credentials to JMAP upload URL on a different origin: {} (base: {})",
                    pa.origin().ascii_serialization(),
                    pb.origin().ascii_serialization()
                ))
            }
        }
        same_origin(&url, self.base_url.trim_end_matches('/'))?;
        let auth = Self::basic_auth_header(username, password);

        // AUDIT.md §7: uploads share the backend's connection budget. Streaming
        // blob DOWNLOADS are deliberately not capped here — a slow client
        // downloading an attachment must not consume the slots every EAS/EWS
        // request needs.
        let _permit = self
            .request_permits
            .acquire()
            .await
            .map_err(|e| anyhow!("JMAP concurrency limiter closed: {e}"))?;

        // Per RFC 8621, upload the raw bytes directly
        let resp = self
            .client
            .post(&url)
            .body(data.to_vec())
            .header("Content-Type", "application/octet-stream")
            .header(AUTHORIZATION, &auth)
            .send()
            .await
            .map_err(|e| anyhow!("JMAP blob upload request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!("JMAP blob upload returned {}: {}", status, body));
        }

        // Derive blobId from response - JMAP typically returns it in the body
        // or via a Location header. RFC 8620 §3.2 defines the response as a
        // JSON object `{"accountId", "blobId", "type", "size"}`; a quoted
        // string or a bare id is also accepted for older servers.
        let response_body = resp.text().await.unwrap_or_default();
        let trimmed = response_body.trim();
        let blob_id = match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(serde_json::Value::String(s)) => s,
            Ok(serde_json::Value::Object(obj)) => obj
                .get("blobId")
                .and_then(|b| b.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| trimmed.to_string()),
            _ => trimmed.to_string(),
        };

        if blob_id.is_empty() {
            return Err(anyhow!("JMAP blob upload returned empty blobId"));
        }

        Ok(blob_id)
    }

    /// Fetch the JMAP session object (RFC 8621 §2.1).
    ///
    /// The session provides the API URL, account IDs, and capabilities.
    /// Results are cached per-username for `SESSION_CACHE_TTL` (5 minutes)
    /// to avoid redundant HTTP GETs on every method call.
    pub async fn get_session(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<Arc<JmapSession>> {
        // Check the cache first — return if not expired.
        if let Some(entry) = self.session_cache.get(username)
            && entry.key().as_str() == username
            && entry.value().0 > Instant::now()
        {
            return Ok(entry.value().1.clone());
        }

        let url = format!("{}/session", self.base_url);
        let auth = Self::basic_auth_header(username, password);

        trace!(target: "jmap", url = %url, "Fetching JMAP session");

        let resp = self
            .client
            .get(&url)
            .header(AUTHORIZATION, &auth)
            .send()
            .await
            .map_err(|e| anyhow!("JMAP session request failed: {}", e))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "JMAP session request returned {}: {}",
                status,
                body
            ));
        }

        let mut session: JmapSession = resp
            .json()
            .await
            .map_err(|e| anyhow!("Failed to parse JMAP session: {}", e))?;
        // Override the API URL with the configured base URL.
        // Stalwart's session returns the external apiUrl (e.g.
        // https://stalwart.example.com/jmap/) but the gateway should use its
        // configured internal base_url (e.g. http://stalwart:8080/jmap) for
        // API calls. This ensures traffic stays within the Docker network and
        // avoids errors when the external URL routes through a reverse proxy
        // that may modify or reject JMAP POST requests.
        if session.api_url != self.base_url {
            debug!(
                target: "jmap",
                session_api_url = %session.api_url,
                configured_base_url = %self.base_url,
                "Overriding session apiUrl with configured base_url for internal routing"
            );
            session.api_url = self.base_url.clone();
        }

        // Likewise override the download URL host with the configured internal
        // base_url so attachment/blob downloads (RFC 8621 §4.1.3 `downloadUrl`,
        // `Email/get` `attachments[].blobId`) stay on the Docker network. The
        // session `downloadUrl` template has the shape
        //   https://stalwart.example.com/jmap/download/{accountId}/{blobId}[?type=...&name=...]
        // We only swap the scheme+host+port with the configured base, keeping
        // the path and (encoded) query intact.
        if let Some(internal) = Self::internalize_template(&session.download_url, &self.base_url)
            && internal != session.download_url
        {
            debug!(
                target: "jmap",
                session_download_url = %session.download_url,
                "Overriding session downloadUrl with internal base for blob downloads"
            );
            session.download_url = internal;
        }

        // Likewise pin the EventSource push URL (RFC 8620 §7.3 `eventSourceUrl`)
        // to the configured internal `base_url`. The push monitor attaches the
        // mailbox's Basic `Authorization` header to this URL, so it must never
        // resolve to the server-advertised external host — that would transmit
        // the credential to an out-of-network address (CWE-319 cleartext
        // transmission). Only swap the scheme+host[+port]; the path/query
        // (`/jmap/eventsource?...`) is preserved verbatim.
        if !session.event_source_url.is_empty()
            && let Some(internal) =
                Self::internalize_template(&session.event_source_url, &self.base_url)
            && internal != session.event_source_url
        {
            debug!(
                target: "jmap",
                session_event_source_url = %session.event_source_url,
                "Overriding session eventSourceUrl with internal base for push"
            );
            session.event_source_url = internal;
        }

        // Cache the session with expiry
        let expires = Instant::now() + SESSION_CACHE_TTL;
        let session = Arc::new(session);
        self.session_cache
            .insert(username.to_string(), (expires, session.clone()));

        Ok(session)
    }

    /// Make a JMAP API call (RFC 8621 §3.2).
    pub async fn api_call(
        &self,
        api_url: &str,
        using: &[&str],
        method_calls: Vec<(&str, Value, &str)>,
        username: &str,
        password: &SecretString,
    ) -> Result<JmapResponse> {
        self.api_call_impl(api_url, using, method_calls, username, password, false)
            .await
    }

    /// [`Self::api_call`] with an explicit transport-failure classification.
    ///
    /// When `unconfirmed_on_transport` is set (a batch that CREATES an
    /// `EmailSubmission`), any failure that may have happened AFTER the request
    /// reached the server — a mid-flight transport error, a 5xx, or an
    /// undecodable 2xx body — is reported as [`SubmissionUnconfirmed`] rather
    /// than a plain error. The submission may have been accepted, and a caller
    /// that treats it as a definite failure would re-deliver the message over
    /// SMTP (a duplicate). A CONNECT failure (the request never left the
    /// gateway) and a 4xx (the server rejected it outright) stay plain errors so
    /// a safe fallback still works.
    async fn api_call_impl(
        &self,
        api_url: &str,
        using: &[&str],
        method_calls: Vec<(&str, Value, &str)>,
        username: &str,
        password: &SecretString,
        unconfirmed_on_transport: bool,
    ) -> Result<JmapResponse> {
        let auth = Self::basic_auth_header(username, password);

        let calls: Vec<JmapMethodCall> = method_calls
            .into_iter()
            .map(|(name, arguments, id)| JmapMethodCall {
                name: name.to_string(),
                arguments,
                id: id.to_string(),
            })
            .collect();

        let request = JmapRequest {
            using: using.iter().map(|s| s.to_string()).collect(),
            method_calls: calls,
        };

        let body = serde_json::to_string(&request)
            .map_err(|e| anyhow!("Failed to serialize JMAP request: {}", e))?;

        // AUDIT.md §7: gate every batch on the limits the backend advertises.
        // An oversized `methodCalls` array or request body is rejected by the
        // server with an opaque error; answering a typed `MessageTooLarge`
        // keeps the failure diagnosable (EAS maps it to "message too large",
        // EWS to ErrorItemTooLarge).
        let session = self.get_session(username, password).await?;
        let max_calls = session_max_method_calls(&session);
        if request.method_calls.len() > max_calls {
            return Err(anyhow!(
                "JMAP batch of {} method calls exceeds the backend's maxMethodCalls of {}",
                request.method_calls.len(),
                max_calls
            ));
        }
        let max_request = session_max_size_request(&session);
        if body.len() > max_request {
            return Err(anyhow::Error::new(MessageTooLarge {
                size: body.len(),
                limit: max_request,
            }));
        }

        trace!(target: "jmap", api_url = %api_url, body = %body, "JMAP API call");

        // AUDIT.md §7: the backend closes connections past
        // `maxConcurrentRequests`; hold a permit so a burst queues here.
        let _permit = self
            .request_permits
            .acquire()
            .await
            .map_err(|e| anyhow!("JMAP concurrency limiter closed: {e}"))?;

        let resp = self
            .client
            .post(api_url)
            .header(AUTHORIZATION, &auth)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                if unconfirmed_on_transport && !e.is_connect() {
                    anyhow::Error::new(SubmissionUnconfirmed(format!(
                        "JMAP submission request failed in flight (the batch may have been applied): {e}"
                    )))
                } else {
                    anyhow!("JMAP API call failed: {}", e)
                }
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if unconfirmed_on_transport && status.is_server_error() {
                return Err(anyhow::Error::new(SubmissionUnconfirmed(format!(
                    "JMAP submission returned {status} (the batch may have been applied): {body}"
                ))));
            }
            return Err(anyhow!("JMAP API call returned {}: {}", status, body));
        }

        resp.json::<JmapResponse>().await.map_err(|e| {
            if unconfirmed_on_transport {
                anyhow::Error::new(SubmissionUnconfirmed(format!(
                    "JMAP submission response could not be decoded (the batch may have been applied): {e}"
                )))
            } else {
                anyhow!("Failed to parse JMAP response: {}", e)
            }
        })
    }

    /// Query emails in a mailbox.
    ///
    /// Maps to `Email/query` (RFC 8621 §4.3). Batches Email/query and
    /// Email/get in a single JMAP request using back-references (RFC 8621 §3.6)
    /// to avoid two separate network round-trips.
    pub async fn query_emails(&self, params: QueryEmailsParams<'_>) -> Result<EmailListResult> {
        let session = self.get_session(params.username, params.password).await?;
        let api_url = &session.api_url;

        let filter_val = params.filter.unwrap_or_else(|| json!({}));
        let sort_val = params
            .sort
            .unwrap_or_else(|| vec![json!({"property": "receivedAt", "isAscending": false})]);

        let properties = json!(Self::MAIL_PROPERTIES);

        // RFC 8620 §5.5: an `anchor` (with `anchorOffset`) pins the window to
        // an item instead of a numeric offset; `position` is then ignored by
        // the server. A `null` anchor is the server default and must not be
        // sent, and `anchorOffset` is only meaningful alongside an anchor.
        // RFC 8620 §2 `maxObjectsInGet`: the batch below fetches the page by
        // BACK-REFERENCE, and a server that caps the referenced id list rejects
        // the whole Email/get when the page is larger. Clamp the page to the
        // same cap the keyword scan uses; `total` (calculateTotal) still reports
        // the full match set, so the caller can page on.
        let page_limit = params
            .limit
            .min(session_max_objects_in_get(&session).max(1) as u64);
        let mut query_args = json!({
            "accountId": params.account_id,
            "filter": filter_val,
            "sort": sort_val,
            "position": params.position,
            "limit": page_limit,
            "calculateTotal": true,
        });
        if let Some(anchor) = params.anchor {
            query_args["anchor"] = json!(anchor);
            query_args["anchorOffset"] = json!(params.anchor_offset);
        }

        // Batch Email/query + Email/get in a single request (RFC 8621 §3.6).
        // The Email/get ids are a back-reference to Email/query's /ids result.
        let method_calls = vec![
            ("Email/query", query_args, "q0"),
            (
                "Email/get",
                json!({
                    "accountId": params.account_id,
                    "#ids": {
                        "resultOf": "q0",
                        "name": "Email/query",
                        "path": "/ids",
                    },
                    "properties": properties,
                    "bodyProperties": ["partId", "blobId", "size", "type", "charset", "value"],
                    // RFC 8621 §4.4.1: without these arguments the server only
                    // returns body values for text/plain parts. Requesting both
                    // text and HTML values lets the gateway serve Type 2 (HTML)
                    // bodies natively for clients whose BodyPreference chain
                    // starts with HTML — Outlook for Android and Classic Outlook
                    // both request HTML first.
                    "fetchTextBodyValues": true,
                    "fetchHTMLBodyValues": true,
                }),
                "g0",
            ),
        ];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                params.username,
                params.password,
            )
            .await?;

        let mut query_state = String::new();
        let mut total: u64 = 0;
        let mut can_calc = false;
        let mut emails: Vec<JmapEmail> = Vec::new();
        let mut state = String::new();
        let mut method_errors: Vec<Value> = Vec::new();
        let mut query_position: u64 = 0;
        let mut query_last_id: Option<String> = None;
        let mut get_not_found: std::collections::HashSet<String> = std::collections::HashSet::new();
        // The `Email/query` page's ids, in query order. Every one must be
        // accounted for by the `Email/get` below — either hydrated or listed in
        // its `notFound` — or the page is a malformed/truncated response.
        let mut query_ids: Vec<String> = Vec::new();
        // A response for each requested call is mandatory (RFC 8620 §3.6.2). A
        // missing `Email/query` entry would otherwise leave `query_ids_len` at 0
        // and report a successful EMPTY page with no query state — the caller
        // would then store that empty state as its delta base and never deliver
        // the mailbox. Only a WELL-FORMED response for both calls counts.
        let mut saw_query = false;
        let mut saw_get = false;

        for (method, data, _) in response.method_responses {
            if method == "Email/query" {
                // The request sets `calculateTotal: true`, so RFC 8620 §5.5
                // REQUIRES `total` in the response. A page without a usable
                // total must not be accepted: `total` defaults to 0, the caller
                // computes `remaining == 0`, and the prime would store the
                // pre-page query state — permanently skipping the rest of the
                // mailbox. An explicit total of 0 with an empty `ids` array is a
                // legitimate empty mailbox and still counts.
                let page_total = data.get("total").and_then(|v| v.as_u64());
                saw_query = data.get("ids").is_some_and(|v| v.is_array()) && page_total.is_some();
                total = page_total.unwrap_or(0);
                can_calc = data
                    .get("canCalculateChanges")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                query_state = data
                    .get("queryState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                query_ids = data
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                // RFC 8620 §5.5: the authoritative absolute index of the first
                // returned id. Absent only on a malformed response; 0 is then a
                // safe floor.
                query_position = data.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                // The final id in query order — this, not the Email/get result
                // order, is the correct continuation anchor (RFC 8620 permits
                // reordered get results).
                query_last_id = data
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.last())
                    .and_then(|v| v.as_str())
                    .map(String::from);
            } else if method == "Email/get" {
                saw_get = data.get("list").is_some_and(|v| v.is_array());
                if let Some(missing) = data.get("notFound").and_then(|v| v.as_array()) {
                    get_not_found.extend(
                        missing
                            .iter()
                            .filter_map(|v| v.as_str())
                            .map(str::to_string),
                    );
                }
                emails = data
                    .get("list")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                state = data
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
            } else if method == "error" {
                method_errors.push(data);
            }
        }

        // RFC 8620 §5.5: an `anchor` no longer in the result set is a distinct,
        // recoverable condition — the caller falls back to numeric `position`.
        // A failed `q0` also fails the `Email/get` that back-references it
        // (RFC 8620 §3.7), so when the anchor is the cause BOTH calls carry an
        // error; that cascade must not mask the recoverable case. Any other
        // method error still propagates.
        let anchor_not_found = method_errors
            .iter()
            .any(|e| e.get("type").and_then(|v| v.as_str()) == Some("anchorNotFound"));
        if !anchor_not_found && let Some(err) = method_errors.into_iter().next() {
            return Err(anyhow!("Email/query returned method error: {}", err));
        }

        // RFC 8620 §3.6.2: every invocation produces a response. A batch that
        // omits one of them is malformed, and treating it as an empty result
        // would make "the backend never answered" indistinguishable from "the
        // mailbox is empty" — the caller would then acknowledge an empty page
        // and store a state it never received. Fail closed so it retries.
        if !anchor_not_found && (!saw_query || !saw_get) {
            return Err(anyhow!(
                "Email/query batch response is missing a usable {} response; retrying",
                if saw_query {
                    "Email/get"
                } else {
                    "Email/query"
                }
            ));
        }

        // The query returned ids but `Email/get` returned an empty `list`: every
        // id vanished between the two calls (they were removed concurrently).
        // This is NOT "the mailbox is empty" — the query result itself is
        // authoritative and still holds the ids. Returning an empty success here
        // would let an initial sync compute `remaining == 0` and store the
        // pre-removal query state as the delta base, permanently skipping the
        // undelivered tail that sits behind that state. Fail so the caller
        // answers a retryable error and re-queries. An `anchorNotFound` result
        // is genuinely empty and is excluded.
        if !anchor_not_found && !query_ids.is_empty() {
            // Every queried id must be accounted for: hydrated by `Email/get`
            // or explicitly `notFound`. A partial/truncated get would otherwise
            // look like "these messages no longer exist" and the caller would
            // advance past them — losing them permanently.
            let hydrated: std::collections::HashSet<&str> =
                emails.iter().filter_map(|e| e.id.as_deref()).collect();
            let unaccounted = query_ids
                .iter()
                .find(|id| !hydrated.contains(id.as_str()) && !get_not_found.contains(*id));
            if let Some(id) = unaccounted {
                return Err(anyhow!(
                    "Email/get did not account for queried id {id} ({} queried, {} hydrated, {} notFound); retrying",
                    query_ids.len(),
                    hydrated.len(),
                    get_not_found.len()
                ));
            }
        }

        Ok(EmailListResult {
            emails,
            total,
            can_calculate_changes: can_calc,
            query_state,
            state,
            anchor_not_found,
            query_position,
            query_last_id,
        })
    }

    /// Whether a Sent copy carrying `message_id` already exists in
    /// `mailbox_id`. Used to reconcile a SendMail retry whose earlier
    /// attempt's outcome was lost, without fetching any message body.
    ///
    /// The `header` filter is a SUBSTRING match, so the exact candidate can sit
    /// behind false positives; `limit` bounds a PAGE, not the result set, so
    /// the scan walks pages until it either finds an exact match, exhausts the
    /// result, or hits `SENT_CANDIDATE_MAX_PAGES` (then the answer is
    /// `Capped`: an unbounded walk would cost O(Sent) requests).
    pub async fn sent_copy_by_message_id(
        &self,
        account_id: &str,
        mailbox_id: &str,
        message_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<SentCopyMatch> {
        let session = self.get_session(username, password).await?;
        // The back-referenced `Email/get` resolves as many ids as the query
        // returned, so the page must also respect the server's
        // `maxObjectsInGet` or a large page is rejected with `requestTooLarge`.
        let page_limit = SENT_CANDIDATE_PAGE.min(session_max_objects_in_get(&session));
        let mut unconfirmed = false;
        let mut first_query_state: Option<String> = None;
        let mut position = 0usize;
        for _ in 0..SENT_CANDIDATE_MAX_PAGES {
            let response = self
                .api_call(
                    &session.api_url,
                    &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                    vec![
                        (
                            "Email/query",
                            json!({
                                "accountId": account_id,
                                "filter": { "inMailbox": mailbox_id, "header": ["Message-ID", message_id] },
                                "limit": page_limit,
                                "position": position,
                            }),
                            "q0",
                        ),
                        (
                            "Email/get",
                            json!({
                                "accountId": account_id,
                                "#ids": {
                                    "resultOf": "q0",
                                    "name": "Email/query",
                                    "path": "/ids",
                                },
                                "properties": ["messageId"],
                            }),
                            "g0",
                        ),
                    ],
                    username,
                    password,
                )
                .await?;
            let mut query_ids: Option<Vec<String>> = None;
            // RFC 8620 §5.5: `position` is an OFFSET into the result set, so a
            // mailbox that changes between pages shifts every later page and a
            // short page would then look like the end of the set ("no copy",
            // which lets the caller resend a delivered message). `queryState`
            // pins the snapshot; a different value means the scan cannot
            // conclude absence.
            let mut query_state: Option<String> = None;
            let mut hydrated: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut not_found: std::collections::HashSet<String> = std::collections::HashSet::new();
            // Rows whose Message-ID matched, validated against the query page
            // AFTER the loop: an Email/get row that the query did not return is
            // not evidence of the copy (a malformed/over-broad response must not
            // let the caller skip a resend).
            let mut exact_candidates: Vec<String> = Vec::new();
            let mut saw_get = false;
            // RFC 8621 §5.5: the server reports the limit it ACTUALLY applied
            // when it differs from the request. A page shorter than the
            // requested limit may therefore be a clamped page, not the end.
            let mut effective_limit = page_limit;
            for (method, data, _) in response.method_responses {
                match method.as_str() {
                    "error" => return Err(anyhow!("Sent-copy Message-ID probe failed: {}", data)),
                    "Email/query" => {
                        let Some(ids) = data.get("ids").and_then(|v| v.as_array()) else {
                            return Err(anyhow!(
                                "Email/query (Message-ID) returned no usable ids: {}",
                                data
                            ));
                        };
                        query_ids = Some(
                            ids.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect(),
                        );
                        if let Some(limit) = data.get("limit").and_then(|v| v.as_u64()) {
                            effective_limit = (limit as usize).max(1);
                        }
                        // RFC 8620 §5.5: a page without a `queryState` cannot
                        // be pinned to a snapshot, so a short page could be the
                        // tail of a result set that shifted under the cursor (a
                        // deletion moving the exact match behind `position`).
                        // Reject it rather than concluding absence — a false
                        // absence lets the caller resend a delivered message.
                        query_state = Some(
                            data.get("queryState")
                                .and_then(|v| v.as_str())
                                .ok_or_else(|| {
                                    anyhow!(
                                        "Email/query (Message-ID) page returned no queryState: {data}"
                                    )
                                })?
                                .to_string(),
                        );
                    }
                    "Email/get" => {
                        let Some(list) = data.get("list").and_then(|v| v.as_array()) else {
                            return Err(anyhow!(
                                "Email/get (Message-ID) returned no usable list: {}",
                                data
                            ));
                        };
                        saw_get = true;
                        // Only a row the SENT QUERY returned can prove anything
                        // about the copy; a foreign row the get includes must
                        // never raise `unconfirmed` (it would make the caller
                        // treat an unrelated email as a delivered copy).
                        let queried: std::collections::HashSet<&str> = query_ids
                            .as_ref()
                            .map(|q| q.iter().map(String::as_str).collect())
                            .unwrap_or_default();
                        for email in list {
                            let Some(id) = email.get("id").and_then(|v| v.as_str()) else {
                                continue;
                            };
                            let in_query = queried.contains(id);
                            hydrated.insert(id.to_string());
                            match email.get("messageId") {
                                Some(Value::Array(values)) => {
                                    let mut any_value = false;
                                    for value in values.iter().filter_map(|v| v.as_str()) {
                                        any_value = true;
                                        if message_id_eq(value, message_id) {
                                            exact_candidates.push(id.to_string());
                                            break;
                                        }
                                    }
                                    // An EMPTY (or non-string) array cannot
                                    // rule the queried candidate out: treating
                                    // it as a differing Message-ID would report
                                    // a false absence and let the caller resend.
                                    if !any_value && in_query {
                                        unconfirmed = true;
                                    }
                                }
                                Some(Value::String(value)) => {
                                    if message_id_eq(value, message_id) {
                                        exact_candidates.push(id.to_string());
                                    }
                                }
                                // A server that omits `messageId` cannot confirm
                                // a QUERIED candidate; keep the conservative
                                // answer, but ignore a foreign row.
                                _ => {
                                    if in_query {
                                        unconfirmed = true;
                                    }
                                }
                            }
                        }
                        if let Some(nf) = data.get("notFound").and_then(|v| v.as_array()) {
                            not_found
                                .extend(nf.iter().filter_map(|v| v.as_str().map(str::to_string)));
                        }
                    }
                    _ => {}
                }
            }
            // A missing `Email/query` response leaves the page size unknown;
            // guessing "0" would report a false absence and let the caller
            // resend a delivered message.
            let Some(ids) = query_ids else {
                return Err(anyhow!(
                    "Sent-copy Message-ID probe returned no Email/query response"
                ));
            };
            if !ids.is_empty() {
                // Every queried id must be accounted for: hydrated by
                // `Email/get` or explicitly `notFound`. A missing/truncated get
                // would otherwise look like "the candidate is absent".
                if !saw_get {
                    return Err(anyhow!(
                        "Sent-copy Message-ID probe returned no Email/get response for {} queried id(s)",
                        ids.len()
                    ));
                }
                if let Some(id) = ids
                    .iter()
                    .find(|id| !hydrated.contains(*id) && !not_found.contains(*id))
                {
                    return Err(anyhow!(
                        "Email/get did not account for queried id {id} ({} queried, {} hydrated, {} notFound); retrying",
                        ids.len(),
                        hydrated.len(),
                        not_found.len()
                    ));
                }
                // Only a row the QUERY actually returned may prove the copy
                // exists: an Email/get row outside the page is not evidence.
                if let Some(id) = exact_candidates.iter().find(|id| ids.contains(id)) {
                    return Ok(SentCopyMatch::Exact(id.clone()));
                }
                // The query FOUND a candidate but `Email/get` could not return
                // it: the copy may exist and be unreadable (or have just been
                // expunged), so this is not a confirmed absence.
                if ids.iter().any(|id| not_found.contains(id)) {
                    unconfirmed = true;
                }
                // Candidates are page-scoped: one not returned by THIS page's
                // query is discarded rather than re-checked against a later one.
                exact_candidates.clear();
            }
            match &first_query_state {
                None => first_query_state = query_state.clone(),
                Some(first) => {
                    if query_state.as_deref() != Some(first.as_str()) {
                        let state = query_state.as_deref().unwrap_or("");
                        return Err(anyhow!(
                            "Sent-copy Message-ID scan: the result set changed between pages \
                             (queryState {first} -> {state}); the earlier attempt cannot be ruled out"
                        ));
                    }
                }
            }
            // A page shorter than the effective limit is the last page.
            if ids.len() < effective_limit {
                return Ok(if unconfirmed {
                    SentCopyMatch::Unconfirmed
                } else {
                    SentCopyMatch::None
                });
            }
            position += ids.len();
        }
        // The cap was reached, but a candidate whose `messageId` the server
        // never exposed is still unexplained: prefer the conservative
        // "cannot rule it out" answer over "no evidence of a copy".
        Ok(if unconfirmed {
            SentCopyMatch::Unconfirmed
        } else {
            SentCopyMatch::Capped
        })
    }

    /// Query only the message ids in a mailbox (no `Email/get`).
    ///
    /// Maps to `Email/query` (RFC 8621 §4.3) and returns the bare id list.
    /// This is the cheap sibling of [`JmapClient::query_emails`] for callers
    /// that only need to reverse-map a MAPI mid to a JMAP id: it avoids
    /// downloading `MAIL_PROPERTIES`, `bodyStructure`, and `bodyValues` for
    /// every page, which `query_emails` batches in.
    pub async fn query_email_ids(&self, params: QueryEmailsParams<'_>) -> Result<Vec<String>> {
        let session = self.get_session(params.username, params.password).await?;
        let api_url = &session.api_url;

        let filter_val = params.filter.unwrap_or_else(|| json!({}));
        let sort_val = params
            .sort
            .unwrap_or_else(|| vec![json!({"property": "receivedAt", "isAscending": false})]);

        let method_calls = vec![(
            "Email/query",
            {
                let mut args = json!({
                    "accountId": params.account_id,
                    "filter": filter_val,
                    "sort": sort_val,
                    "position": params.position,
                    "limit": params.limit,
                    "calculateTotal": false,
                });
                if let Some(anchor) = params.anchor {
                    args["anchor"] = json!(anchor);
                    args["anchorOffset"] = json!(params.anchor_offset);
                }
                args
            },
            "q0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                params.username,
                params.password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Email/query" {
                let ids = data
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                return Ok(ids);
            }
            // RFC 8620 §3.6.2: a failed invocation comes back as a method-level
            // `error` entry with no `Email/query` result. Returning an empty
            // page for it would let a caller (the MAPI folder-copy inventory
            // walks) treat a backend error as the END of the inventory and
            // report a successful empty copy for a non-empty source.
            if method == "error" {
                return Err(anyhow!("Email/query failed: {data}"));
            }
        }

        Err(anyhow!("Email/query returned no method response"))
    }

    /// Fetch one `Thread` (RFC 8621 §4.2) and return its member email ids.
    ///
    /// This is the STANDARD way to enumerate a conversation: `Email/query`'s
    /// `FilterCondition` (§4.4.1) has no thread selector, so a `threadId`
    /// filter is ignored by a conforming server and yields the whole mailbox.
    /// `Ok(None)` when the server reports the thread as `notFound`.
    pub async fn get_thread(
        &self,
        account_id: &str,
        thread_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Option<Vec<String>>> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                vec![(
                    "Thread/get",
                    json!({ "accountId": account_id, "ids": [thread_id] }),
                    "t0",
                )],
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Thread/get" {
                let Some(found) = data.get("list").and_then(|l| l.as_array()) else {
                    return Err(anyhow!("Thread/get response carries no list: {}", data));
                };
                let Some(thread) = found
                    .iter()
                    .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(thread_id))
                else {
                    // Only an explicit `notFound` entry proves the thread is
                    // gone; a list that merely omits it (or a truncated
                    // response) must not be reported as "no such thread".
                    let not_found = data
                        .get("notFound")
                        .and_then(|v| v.as_array())
                        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(thread_id)));
                    return if not_found {
                        Ok(None)
                    } else {
                        Err(anyhow!(
                            "Thread/get did not return thread {} nor report it as notFound: {}",
                            thread_id,
                            data
                        ))
                    };
                };
                let Some(ids) = thread.get("emailIds").and_then(|v| v.as_array()) else {
                    // A returned thread without `emailIds` is not an empty
                    // thread: RFC 8621 §5.2 requires the property, and treating
                    // its absence as "no members" would let the caller report a
                    // successful but EMPTY conversation. Fail so the caller's
                    // retryable error path runs.
                    return Err(anyhow!(
                        "Thread/get returned thread {} without an emailIds array: {}",
                        thread_id,
                        thread
                    ));
                };
                let ids: Vec<String> = ids
                    .iter()
                    .map(|v| {
                        v.as_str().map(str::to_string).ok_or_else(|| {
                            anyhow!(
                                "Thread/get returned a non-string emailIds entry for thread {}: {}",
                                thread_id,
                                v
                            )
                        })
                    })
                    .collect::<Result<Vec<String>>>()?;
                return Ok(Some(ids));
            }
        }
        Err(anyhow!("Unexpected JMAP response structure for Thread/get"))
    }

    /// Get specific emails by ID.
    ///
    /// Maps to `Email/get` (RFC 8621 §4.1). `fetch_bodies` opts in to the
    /// RFC 8621 §4.4.1 `fetchTextBodyValues`/`fetchHTMLBodyValues` flags;
    /// only body-rendering callers (Sync change rendering, ItemOperations
    /// Fetch, EWS GetItem/SyncFolderItems) should pass `true` — a caller
    /// that reads only metadata (`mailboxIds`, `references`, `blobId`, …)
    /// would otherwise download full HTML/plain bodies it never uses.
    pub async fn get_emails(
        &self,
        account_id: &str,
        ids: &[String],
        properties: Option<Value>,
        username: &str,
        password: &SecretString,
        fetch_bodies: bool,
    ) -> Result<Vec<JmapEmail>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let props = properties.unwrap_or_else(|| json!(Self::MAIL_PROPERTIES));

        // RFC 8620 §2: `Email/get` with an explicit `ids` array is bounded by
        // the session's `maxObjectsInGet`. An id list over the cap is rejected
        // whole with `requestTooLarge`, so it must be split into conforming
        // batches. Callers such as the push monitor accumulate an unbounded
        // union of changed ids, which routinely exceeds the cap on a busy
        // mailbox.
        let max = session_max_objects_in_get(&session);

        let mut emails = Vec::with_capacity(ids.len());
        for chunk in chunk_ids(ids, max) {
            let mut arguments = json!({
                "accountId": account_id,
                "ids": chunk,
                "properties": props,
                "bodyProperties": ["partId", "blobId", "size", "type", "charset", "value"],
            });
            if fetch_bodies {
                // RFC 8621 §4.4.1: without these arguments the server returns
                // no body values at all — delta Sync and ItemOperations, which
                // fetch through this method rather than query_emails, would
                // render empty bodies. Both flags mirror query_emails so
                // Type 1 (plain) and Type 2 (HTML) bodies resolve natively.
                arguments["fetchTextBodyValues"] = json!(true);
                arguments["fetchHTMLBodyValues"] = json!(true);
            }
            let method_calls = vec![("Email/get", arguments, "g0")];

            let response = self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                    method_calls,
                    username,
                    password,
                )
                .await?;

            let mut found = false;
            for (method, data, _) in response.method_responses {
                if method == "Email/get" {
                    found = true;
                    let list: Vec<JmapEmail> = data
                        .get("list")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    emails.extend(list);
                }
            }
            if !found {
                return Err(anyhow!("Unexpected JMAP response structure for Email/get"));
            }
        }

        Ok(emails)
    }

    /// Get a single email by ID. `fetch_bodies` selects the RFC 8621 §4.4.1
    /// body-value fetch flags; pass `false` for metadata-only reads
    /// (threading headers, `blobId`, `mailboxIds`).
    pub async fn get_email(
        &self,
        account_id: &str,
        email_id: &str,
        username: &str,
        password: &SecretString,
        fetch_bodies: bool,
    ) -> Result<Option<JmapEmail>> {
        let emails = self
            .get_emails(
                account_id,
                &[email_id.to_string()],
                Some(json!(Self::MAIL_PROPERTIES)),
                username,
                password,
                fetch_bodies,
            )
            .await?;
        Ok(emails.into_iter().next())
    }

    /// Authoritative membership of ONE message in ONE mailbox.
    ///
    /// [`JmapClient::get_email`] cannot answer this: a `list` row whose
    /// `mailboxIds` fail to decode is silently dropped by the typed decode, so a
    /// live message with a malformed payload is indistinguishable from a deleted
    /// one. A caller that treated the two alike would report a permanent
    /// "object not found" for a message that still exists (EAS Sync answers
    /// Status 8, and the client drops it from its view).
    ///
    /// Fail-closed: a method-level error, a missing `list`, a row without usable
    /// `mailboxIds`, and an id that is neither returned nor in `notFound` are all
    /// `Err`, so the caller answers a retryable server error instead of guessing.
    pub async fn email_mailbox_membership(
        &self,
        account_id: &str,
        email_id: &str,
        mailbox_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<EmailMailboxMembership> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let method_calls = vec![(
            "Email/get",
            json!({
                "accountId": account_id,
                "ids": [email_id],
                "properties": ["id", "mailboxIds"],
            }),
            "g0",
        )];
        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;
        for (method, data, _) in &response.method_responses {
            if method == "error" {
                return Err(anyhow!(
                    "Email/get failed while reading membership of {email_id}: {data}"
                ));
            }
            if method != "Email/get" {
                continue;
            }
            let list = data
                .get("list")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("Email/get response has no usable list"))?;
            for row in list {
                let id = row.get("id").and_then(|v| v.as_str()).unwrap_or_default();
                if id != email_id {
                    continue;
                }
                let mailboxes = row
                    .get("mailboxIds")
                    .and_then(|v| v.as_object())
                    .ok_or_else(|| anyhow!("Email/get row {email_id} has no usable mailboxIds"))?;
                // RFC 8621 §4.1.1: `mailboxIds` is `Id[Boolean]`. A PRESENT key
                // with a non-boolean value is a malformed response, not a
                // non-membership — silently reading it as `false` would report a
                // delivered message as removed. Fail so the caller retries.
                let membership = match mailboxes.get(mailbox_id) {
                    None => false,
                    Some(value) => value.as_bool().ok_or_else(|| {
                        anyhow!(
                            "Email/get row {email_id} has a non-boolean mailboxIds value for {mailbox_id}"
                        )
                    })?,
                };
                return Ok(if membership {
                    EmailMailboxMembership::Member
                } else {
                    EmailMailboxMembership::NotMember
                });
            }
            // RFC 8620 §5.1: `notFound` lists the requested ids that do not
            // exist. Its absence means none were missing, so an id in neither
            // place is a malformed response, not a deletion.
            if data
                .get("notFound")
                .and_then(|v| v.as_array())
                .is_some_and(|nf| nf.iter().any(|v| v.as_str() == Some(email_id)))
            {
                return Ok(EmailMailboxMembership::Absent);
            }
            return Err(anyhow!(
                "Email/get response omitted the requested id {email_id}"
            ));
        }
        // Every in-loop path returns, so reaching here means the response
        // carried no `Email/get` entry at all.
        Err(anyhow!(
            "Email/get returned no method response while reading membership of {email_id}"
        ))
    }

    /// Sync email changes since a given state token.
    ///
    /// Maps to `Email/changes` (RFC 8621 §4.4).
    ///
    /// `max_changes` bounds the server's `maxChanges` property so callers
    /// that paginate (the EAS Sync path, which must obey the client's
    /// `WindowSize`) get bounded batches; `None` keeps the historical
    /// default of 500. The result's `has_more_changes` reflects the JMAP
    /// `hasMoreChanges` property: when true, more changes exist beyond
    /// `new_state` and the caller can chain another call with
    /// `sinceState = new_state` until it drains.
    pub async fn sync_email_changes(
        &self,
        account_id: &str,
        old_state: &str,
        username: &str,
        password: &SecretString,
        max_changes: Option<u32>,
    ) -> Result<EmailChangesResult> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "Email/changes",
            json!({
                "accountId": account_id,
                "sinceState": old_state,
                "maxChanges": max_changes.unwrap_or(crate::jmap::DEFAULT_EMAIL_CHANGES_MAX),
            }),
            "c0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Email/changes" {
                let old_state = data
                    .get("oldState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let new_state = data
                    .get("newState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let has_more: bool = data
                    .get("hasMoreChanges")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let created: Vec<String> = data
                    .get("created")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let updated: Vec<String> = data
                    .get("updated")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let destroyed: Vec<String> = data
                    .get("destroyed")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();

                debug!(
                    target: "jmap",
                    old_state = %old_state,
                    new_state = %new_state,
                    created = created.len(),
                    updated = updated.len(),
                    destroyed = destroyed.len(),
                    has_more = has_more,
                    "Email changes synced"
                );

                return Ok(EmailChangesResult {
                    created,
                    updated,
                    destroyed,
                    new_state,
                    has_more_changes: has_more,
                });
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for Email/changes"
        ))
    }

    /// Mailbox-scoped email change feed via `Email/queryChanges`
    /// (RFC 8620 §5.6).
    ///
    /// `Email/changes` reports changes account-wide, so using it to drive one
    /// EAS collection would leak mail from every folder into a folder-scoped
    /// Sync. `Email/queryChanges` re-runs the mailbox query at `since_state`
    /// and returns only the ids added to or removed from *that* mailbox. The
    /// `inMailbox` filter is immutable (RFC 8620 §5.6), so the server can
    /// answer it from its change log.
    ///
    /// Returns the added and removed id lists plus the new query state. The
    /// `removed` ids precede the `added` ids in the response (RFC 8620 §5.6
    /// guarantees this, and Stalwart emits it), so a windowed delivery never
    /// applies an add before its preceding remove of the same id.
    pub async fn query_email_changes(
        &self,
        account_id: &str,
        mailbox_id: &str,
        since_state: &str,
        username: &str,
        password: &SecretString,
        max_changes: Option<u32>,
    ) -> Result<EmailChangesResult> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "Email/queryChanges",
            json!({
                "accountId": account_id,
                // RFC 8620 §5.6: the `filter` and `sort` MUST be identical to
                // those of the query that produced `since_state`, or the server
                // may reject the state. The initial prime runs `Email/query`
                // with the `receivedAt` descending default, so the delta must
                // repeat it.
                "filter": { "inMailbox": mailbox_id },
                "sort": [{ "property": "receivedAt", "isAscending": false }],
                "sinceQueryState": since_state,
                "maxChanges": max_changes.unwrap_or(crate::jmap::DEFAULT_EMAIL_CHANGES_MAX),
                "calculateTotal": false,
            }),
            "qc0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            // RFC 8620 §3.6.2: a method-level error is reported as a separate
            // `error` response, NOT as a field on the method's own response.
            if method == "error" {
                // RFC 8620 §5.6 method errors, all mapped to the typed
                // `CannotCalculateChanges` so the caller re-primes from a full
                // snapshot rather than storing a state that would silently skip
                // changes:
                //  * `cannotCalculateChanges` — the server cannot compute the
                //    delta.
                //  * `tooManyChanges` — more than `maxChanges` changes are
                //    pending. RFC 8620 §5.6 defines no `hasMoreChanges` flag for
                //    this method, so there is no page to advance; the client may
                //    only retry with a higher `maxChanges` or invalidate its
                //    cache. Re-priming is the recoverable choice (an
                //    unbounded `maxChanges` is not), and it keeps the Ping probe
                //    waking the folder instead of silently deferring.
                //  * `invalidArguments` — Stalwart reports an unresumable
                //    `sinceQueryState` as this ("invalid JMAP State", observed
                //    against v1.1.0) rather than `cannotCalculateChanges`. A
                //    re-prime is self-healing whereas a frozen delta is not, so
                //    it is a deliberate choice to treat the rejection of our
                //    stored opaque state as a re-prime trigger.
                match data.get("type").and_then(|v| v.as_str()) {
                    Some("cannotCalculateChanges") => {
                        return Err(anyhow::Error::new(CannotCalculateChanges(format!(
                            "Email/queryChanges cannot calculate changes from {since_state}"
                        ))));
                    }
                    Some("tooManyChanges") => {
                        return Err(anyhow::Error::new(CannotCalculateChanges(format!(
                            "Email/queryChanges from {since_state} exceeds maxChanges"
                        ))));
                    }
                    Some("invalidArguments") => {
                        return Err(anyhow::Error::new(CannotCalculateChanges(format!(
                            "Email/queryChanges rejected the query state {since_state}: {data}"
                        ))));
                    }
                    _ => {}
                }
                return Err(anyhow!("Email/queryChanges error: {}", data));
            }
            if method == "Email/queryChanges" {
                let old_state = data
                    .get("oldQueryState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let new_state = data
                    .get("newQueryState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let removed: Vec<String> = data
                    .get("removed")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                // `added` is a list of `{id, index}` objects (RFC 8620 §5.6);
                // preserve result order.
                let added: Vec<String> = data
                    .get("added")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                item.get("id").and_then(|v| v.as_str()).map(String::from)
                            })
                            .collect()
                    })
                    .unwrap_or_default();

                // `updated` is an array of id strings (RFC 8620 §5.6): flag/
                // read edits that don't change membership. Parse them so the
                // Ping probe can wake on keyword-only edits.
                let updated: Vec<String> = data
                    .get("updated")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();

                // A response without a `newQueryState` cannot advance the
                // delta: treat it like `cannotCalculateChanges` (as
                // `changes_calendar_events` does for a missing `newState`) so
                // the caller re-primes instead of storing a state that would
                // replay or skip changes.
                if new_state.is_empty() {
                    return Err(anyhow::Error::new(CannotCalculateChanges(format!(
                        "Email/queryChanges returned no newQueryState (oldState {old_state})"
                    ))));
                }

                debug!(
                    target: "jmap",
                    since = %since_state,
                    new_state = %new_state,
                    added = added.len(),
                    removed = removed.len(),
                    "Email query changes synced"
                );

                // `Email/queryChanges` has no `hasMoreChanges` flag (RFC 8620
                // §5.6); a page that came back exactly at the `maxChanges` cap
                // was almost certainly clipped, so signal the caller to
                // re-query from `newQueryState` to drain the remainder.
                let page_len = added.len() + removed.len();
                let has_more_changes = page_len
                    >= max_changes.unwrap_or(crate::jmap::DEFAULT_EMAIL_CHANGES_MAX) as usize;
                return Ok(EmailChangesResult {
                    created: added,
                    updated,
                    destroyed: removed,
                    new_state,
                    has_more_changes,
                });
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for Email/queryChanges"
        ))
    }

    /// Get calendar event changes via CalendarEvent/changes
    /// (draft-ietf-jmap-calendars §5.13).
    ///
    /// Returns created, updated, destroyed event IDs and the new state token.
    ///
    /// `max_changes` bounds the server's `maxChanges` property so callers that
    /// drain a long change chain can page through it; `None` keeps the
    /// historical default of 500. When the server answers with the RFC 8620
    /// §5.2 `cannotCalculateChanges` error (or returns no `newState`), the
    /// error downcasts to [`CannotCalculateChanges`] so the caller re-primes
    /// from a full query instead of persisting an unusable state.
    pub async fn changes_calendar_events(
        &self,
        account_id: &str,
        old_state: &str,
        username: &str,
        password: &SecretString,
        max_changes: Option<u32>,
    ) -> Result<CalendarChangesResult> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "CalendarEvent/changes",
            json!({
                "accountId": account_id,
                "sinceState": old_state,
                "maxChanges": max_changes.unwrap_or(500),
            }),
            "cc0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "error" {
                let err_type = data
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                if err_type == "cannotCalculateChanges" {
                    return Err(anyhow::Error::new(CannotCalculateChanges(format!(
                        "sinceState {old_state:?} rejected"
                    ))));
                }
                return Err(anyhow!(
                    "CalendarEvent/changes returned method error: {}",
                    data
                ));
            }
            if method == "CalendarEvent/changes" {
                let old_state = data
                    .get("oldState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let new_state = data
                    .get("newState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let has_more: bool = data
                    .get("hasMoreChanges")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let created: Vec<String> = data
                    .get("created")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let updated: Vec<String> = data
                    .get("updated")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let destroyed: Vec<String> = data
                    .get("destroyed")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();

                debug!(
                    target: "jmap",
                    old_state = %old_state,
                    new_state = %new_state,
                    created = created.len(),
                    updated = updated.len(),
                    destroyed = destroyed.len(),
                    has_more = has_more,
                    "Calendar changes synced"
                );

                // A `newState` is mandatory (RFC 8620 §5.2). Its absence means
                // the token the caller would store is unusable, so treat it the
                // same as `cannotCalculateChanges` and force a re-prime.
                if new_state.is_empty() {
                    return Err(anyhow::Error::new(CannotCalculateChanges(format!(
                        "sinceState {old_state:?} produced no newState"
                    ))));
                }

                return Ok(CalendarChangesResult {
                    created,
                    updated,
                    destroyed,
                    new_state,
                    has_more_changes: has_more,
                });
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for CalendarEvent/changes"
        ))
    }

    /// Drain a `CalendarEvent/changes` chain while the server reports
    /// `hasMoreChanges` (RFC 8620 §5.2), exactly as the email path's
    /// `accumulate_email_changes` does.
    ///
    /// Returns the union of created/updated/destroyed ids across every page
    /// plus the final `newState` — the ONLY token safe to persist, because a
    /// stored intermediate `newState` would make the next delta start after the
    /// undrained pages and silently skip those events. Ids are de-duplicated
    /// while preserving first-seen order; an id that appears in both `created`
    /// and `updated` across pages keeps its earliest classification, and any id
    /// that is destroyed wins (a later create followed by a destroy is a net
    /// deletion).
    ///
    /// The id cap ([`MAX_CALENDAR_CHANGE_ACCUMULATION`]) and the page cap
    /// ([`MAX_CALENDAR_CHANGE_PAGES`]) bound a pathological backend. If
    /// either bound is hit while the server still reports
    /// `hasMoreChanges`, the result preserves that flag (and the
    /// intermediate `newState`) so the sync caller can persist the
    /// intermediate token and signal `<MoreAvailable/>`: the delivered
    /// accumulated changes are consumed, and the next delta resumes from the
    /// intermediate state to drain the remainder.
    pub async fn accumulate_calendar_changes(
        &self,
        account_id: &str,
        old_state: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<CalendarEventChangesResult> {
        let mut created: Vec<String> = Vec::new();
        let mut updated: Vec<String> = Vec::new();
        let mut destroyed: Vec<String> = Vec::new();
        let mut since = old_state.to_string();
        let mut pages = 0usize;
        let more = loop {
            let batch = self
                .changes_calendar_events(
                    account_id,
                    &since,
                    username,
                    password,
                    Some(CALENDAR_CHANGES_PAGE_SIZE),
                )
                .await?;
            created.extend(batch.created);
            updated.extend(batch.updated);
            destroyed.extend(batch.destroyed);
            since = batch.new_state;
            pages += 1;
            if !batch.has_more_changes
                || created.len() + updated.len() + destroyed.len()
                    >= MAX_CALENDAR_CHANGE_ACCUMULATION
                || pages >= MAX_CALENDAR_CHANGE_PAGES
            {
                break batch.has_more_changes;
            }
        };
        // A destroyed id wins over created/updated: across chained pages an id
        // can be created on one page and destroyed on a later one, and the net
        // effect for the client is a deletion.
        let destroyed = dedupe_ids(destroyed);
        let destroyed_set: std::collections::HashSet<&str> =
            destroyed.iter().map(String::as_str).collect();
        let mut created = dedupe_ids(created);
        created.retain(|id| !destroyed_set.contains(id.as_str()));
        let mut updated = dedupe_ids(updated);
        updated.retain(|id| !destroyed_set.contains(id.as_str()));
        Ok(CalendarEventChangesResult {
            created,
            updated,
            destroyed,
            new_state: since,
            has_more_changes: more,
        })
    }

    /// Update email properties via JMAP Email/set (RFC 8621 §4.5).
    ///
    /// `update` is a JSON object mapping email IDs to patch objects.
    /// Example: `{"email-123": {"keywords": {"$seen": true}}}`
    pub async fn update_email(
        &self,
        account_id: &str,
        update: &serde_json::Value,
        username: &str,
        password: &SecretString,
    ) -> Result<()> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "Email/set",
            serde_json::json!({
                "accountId": account_id,
                "update": update,
            }),
            "es0",
        )];

        let _resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        Ok(())
    }

    /// Copy an email into the given mailboxes, leaving the source email's own
    /// mailbox membership untouched, and return the id of the NEW email.
    ///
    /// JMAP has no same-account copy: `Email/copy` (RFC 8621 §4.7) requires
    /// `fromAccountId` to DIFFER from `accountId`, and `copyFrom` is not a
    /// property of `Email/set` `create` at all (RFC 8621 §4.6 lists only the
    /// Email object's own properties; Stalwart v1.1.0 rejects an unknown create
    /// property with `invalidProperties`). A copy is therefore
    /// `Email/import` (RFC 8621 §4.8) of the source's own raw blob
    /// (`blobId`), which creates an INDEPENDENT message carrying the same
    /// MIME content and attachments, with the source's keywords and
    /// `receivedAt` preserved so the copy keeps its read/flag state and its
    /// place in the mailbox order.
    ///
    /// FAIL-CLOSED: a source lookup/import method-level `error`, a missing
    /// source, a missing `blobId`, a per-item `notCreated` entry and a missing
    /// id all propagate. Returning the SOURCE id (as a mailbox-membership edit
    /// would) hands the client an ItemId for an object it never created — every
    /// later Get/Update on it hits the wrong message.
    pub async fn copy_email(
        &self,
        account_id: &str,
        email_id: &str,
        mailbox_ids: &[String],
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        if mailbox_ids.is_empty() {
            return Err(anyhow!(
                "Email copy requires at least one destination mailbox"
            ));
        }
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let source = self
            .copy_source(&session.api_url, account_id, email_id, username, password)
            .await?;

        let mut ids = serde_json::Map::new();
        for mb in mailbox_ids {
            ids.insert(mb.clone(), serde_json::Value::Bool(true));
        }
        let entry = copy_import_entry(&source, serde_json::Value::Object(ids))?;
        let method_calls = vec![(
            "Email/import",
            serde_json::json!({
                "accountId": account_id,
                "emails": { "i0": entry },
            }),
            "ei0",
        )];

        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in resp.method_responses {
            if method == "error" {
                return Err(anyhow!("Email copy failed: {}", data));
            }
            if method == "Email/import" {
                if let Some(id) = data
                    .get("created")
                    .and_then(|c| c.get("i0"))
                    .and_then(|c| c.get("id"))
                    .and_then(|v| v.as_str())
                {
                    return Ok(id.to_string());
                }
                if let Some(rejected) = data.get("notCreated").and_then(|c| c.get("i0")) {
                    return Err(anyhow!("Email copy was rejected: {}", rejected));
                }
                return Err(anyhow!("Email copy created no object: {}", data));
            }
        }
        Err(anyhow!("Email copy returned no method response"))
    }

    /// Read the properties an `Email/import` copy must carry over from the
    /// source message: its raw `blobId`, `keywords` and `receivedAt`.
    async fn copy_source(
        &self,
        api_url: &str,
        account_id: &str,
        email_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Value> {
        let method_calls = vec![(
            "Email/get",
            json!({
                "accountId": account_id,
                "ids": [email_id],
                "properties": ["id", "blobId", "keywords", "receivedAt"],
            }),
            "g0",
        )];
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;
        for (method, data, _) in &resp.method_responses {
            if method == "error" {
                return Err(anyhow!("Email copy source lookup failed: {}", data));
            }
            if method != "Email/get" {
                continue;
            }
            let list = data
                .get("list")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("Email copy source lookup returned no usable list"))?;
            if let Some(row) = list
                .iter()
                .find(|row| row.get("id").and_then(|v| v.as_str()) == Some(email_id))
            {
                return Ok(row.clone());
            }
            return Err(anyhow!("Email copy source {email_id} was not found"));
        }
        // Every in-loop path returns, so reaching here means the response
        // carried no `Email/get` entry at all.
        Err(anyhow!(
            "Email copy source lookup returned no method response"
        ))
    }

    /// Inspectable `Email/set` update: returns an [`EmailSetOutcome`] so the
    /// MAPI property-write handlers can detect a per-id `notUpdated`
    /// rejection or a method-level `error` instead of masking every `Ok` as
    /// success. The parsing is delegated to the pure module-level
    /// [`parse_email_set_outcome`] helper so unit tests can exercise the
    /// rejection-handling without a live server (qodo #3/#5, cubic #23).
    pub async fn update_email_checked(
        &self,
        account_id: &str,
        update: &serde_json::Value,
        username: &str,
        password: &SecretString,
    ) -> Result<EmailSetOutcome> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "Email/set",
            serde_json::json!({
                "accountId": account_id,
                "update": update,
            }),
            "es0",
        )];

        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        Ok(parse_email_set_outcome(resp.method_responses))
    }

    /// Bulk toggle `$seen` for a set of MAPI message ids within one mailbox
    /// (`RopSetReadFlags`, MS-OXCROPS §2.2.6.12). The MAPI ids are FNV-1a
    /// hashes of the JMAP email id (see `mapi::store::message_id_from_jmap`),
    /// so the method pages the mailbox once to reverse-map them, then issues a
    /// single `Email/set` `update` patch. Returns `Ok(true)` when at least one
    /// id resolved and was patched, `Ok(false)` when none resolved (every id
    /// stale), and an `Err` when the Email/set call itself failed.
    pub async fn set_read_flags(
        &self,
        account_id: &str,
        mailbox_id: &str,
        message_ids: &[u64],
        want_read: bool,
        username: &str,
        password: &SecretString,
    ) -> Result<bool> {
        if message_ids.is_empty() {
            return Ok(false);
        }
        // Reverse-map the MAPI mids to JMAP email ids by paging the mailbox.
        let want: std::collections::HashSet<u64> = message_ids.iter().copied().collect();
        let mut patch = serde_json::Map::new();
        const PAGE: u64 = 256;
        const MAX_PAGES: u64 = 64;
        let mut position: u64 = 0;
        for _ in 0..MAX_PAGES {
            let params = QueryEmailsParams {
                account_id,
                filter: Some(json!({"inMailbox": mailbox_id})),
                sort: None,
                position,
                limit: PAGE,
                anchor: None,
                anchor_offset: 0,
                username,
                password,
            };
            let ids = self.query_email_ids(params).await?;
            if ids.is_empty() {
                break;
            }
            let received = ids.len() as u64;
            for jid in ids {
                if want.contains(&crate::mapi::store::message_id_from_jmap(&jid)) {
                    patch.insert(
                        jid,
                        json!({
                            "keywords/$seen": if want_read { json!(true) } else { json!(null) },
                        }),
                    );
                }
            }
            // All targeted mids resolved; stop paging early instead of walking
            // the remaining mailbox pages for nothing.
            if patch.len() == want.len() {
                break;
            }
            if received < PAGE {
                break;
            }
            position += PAGE;
        }
        if patch.is_empty() {
            return Ok(false);
        }
        let outcome = self
            .update_email_checked(
                account_id,
                &serde_json::Value::Object(patch),
                username,
                password,
            )
            .await?;
        if let Some(err) = &outcome.method_error {
            tracing::warn!(
                target: "jmap",
                error = %err,
                "Email/set set_read_flags rejected at method level"
            );
            return Err(anyhow::anyhow!("Email/set set_read_flags rejected: {err}"));
        }
        for (id, desc) in &outcome.not_updated {
            tracing::warn!(
                target: "jmap",
                email_id = %id,
                reason = %desc,
                "set_read_flags notUpdated"
            );
        }
        // `true` only when the server actually accepted at least one patch;
        // an empty `updated` set means every id was stale or rejected.
        Ok(!outcome.updated.is_empty())
    }

    /// Destroy emails via JMAP `Email/set` `destroy` (RFC 8621 §4.5). Returns
    /// the count of ids the server reports as `destroyed` (i.e. successfully
    /// removed). Per-item failures land in `notDestroyed`; they are NOT a hard
    /// error here so the `RopDeleteMessages` dispatcher can encode a partial
    /// completion (`PartialCompletion=1`) for the subset that didn't delete,
    /// matching MS-OXCROPS §2.2.4.11.2 semantics — previously `Ok(())` hid
    /// partial server-side failures as a full success.
    pub async fn destroy_emails(
        &self,
        account_id: &str,
        destroy: &[String],
        username: &str,
        password: &SecretString,
    ) -> Result<usize> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "Email/set",
            serde_json::json!({
                "accountId": account_id,
                "destroy": destroy,
            }),
            "es0",
        )];

        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        let mut destroyed = 0usize;
        for (method, data, _) in resp.method_responses {
            if method == "Email/set" {
                if let Some(arr) = data.get("destroyed").and_then(|v| v.as_array()) {
                    destroyed = arr.len();
                }
                if let Some(not_destroyed) = data.get("notDestroyed")
                    && !not_destroyed.is_null()
                    && not_destroyed.as_object().is_none_or(|o| !o.is_empty())
                {
                    tracing::warn!(
                        "JMAP Email/destroy partial failure: {} of {} not destroyed: {}",
                        destroy.len().saturating_sub(destroyed),
                        destroy.len(),
                        not_destroyed
                    );
                }
            }
        }
        Ok(destroyed)
    }

    /// Create a draft email via JMAP `Email/set` (RFC 8621 §4.5), returning
    /// the server-assigned email id. `email_obj` is the full Email object;
    /// the caller supplies the draft `mailboxIds`, `keywords`, headers and
    /// bodyValues. This is the backend op `RopCreateMessage`/
    /// `RopSaveChangesMessage` use to persist a Classic Outlook compose.
    pub async fn create_email(
        &self,
        account_id: &str,
        email_obj: Value,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let method_calls = vec![(
            "Email/set",
            json!({
                "accountId": account_id,
                "create": { "d0": email_obj },
            }),
            "es0",
        )];
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;
        for (method, data, _) in resp.method_responses {
            if method == "Email/set" {
                if let Some(not_created) = data.get("notCreated")
                    && !not_created.is_null()
                    && not_created.as_object().is_none_or(|o| !o.is_empty())
                {
                    return Err(anyhow!("Email/set create failed: {}", not_created));
                }
                if let Some(created) = data.get("created")
                    && let Some(d0) = created.get("d0")
                {
                    let id = d0
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !id.is_empty() {
                        return Ok(id);
                    }
                }
            }
        }
        Err(anyhow!("Email/set create returned no id"))
    }

    /// Map JMAP email ids to MAPI message ids is a one-way FNV hash, so to
    /// resolve the JMAP ids for a set of MAPI ids the caller enumerates the
    /// source folder via `Email/query`+`Email/get` and we match. This helper
    /// returns the `(jmap_id, mailbox_ids)` pair for every message currently
    /// in `mailbox_id`, keyed by the MAPI id derived via
    /// `store::message_id_from_jmap`. Used by `RopDeleteMessages` /
    /// `RopMoveCopyMessages` to translate the client's MAPI ids back to JMAP.
    pub async fn list_email_ids_in_mailbox(
        &self,
        account_id: &str,
        mailbox_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Vec<(String, Vec<String>)>> {
        // Page through the mailbox until it is fully drained. `Email/query`
        // pages with `position`+`limit`; a single 500-item page silently drops
        // the remainder of a larger folder (and worse, an empty-folder caller
        // would report success while leaving messages behind), so loop while
        // the server reports more than the current page.
        const PAGE: u64 = 500;
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        let mut position: u64 = 0;
        // The query state of the FIRST page pins the paged walk. `position` is a
        // sliding index into a LIVE result set: if the mailbox changes mid-walk,
        // the tail shifts and an id can be skipped or returned twice. The
        // inventory would then be wrong (a MAPI delete/move would silently miss
        // a message), so a changed state fails the walk for a retry instead.
        let mut pinned_state: Option<String> = None;
        loop {
            let params = QueryEmailsParams {
                account_id,
                filter: Some(json!({"inMailbox": mailbox_id})),
                sort: None,
                position,
                limit: PAGE,
                anchor: None,
                anchor_offset: 0,
                username,
                password,
            };
            let list = self.query_emails(params).await?;
            match pinned_state.as_deref() {
                None => pinned_state = Some(list.query_state.clone()),
                Some(pinned) if pinned != list.query_state => {
                    return Err(anyhow!(
                        "mailbox {mailbox_id} changed while it was being enumerated (query state {pinned} -> {}); retry the walk",
                        list.query_state
                    ));
                }
                Some(_) => {}
            }
            let fetched = list.emails.len() as u64;
            for e in list.emails {
                let Some(jid) = e.id.clone() else {
                    continue;
                };
                let mids = e
                    .mailbox_ids
                    .as_ref()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                out.push((jid, mids));
            }
            if fetched == 0 {
                // A zero-item page BEFORE the reported end means the walk
                // stalled (the server ignored `position`): fail so the caller
                // retries instead of reporting a truncated inventory as
                // complete.
                if position < list.total {
                    return Err(anyhow!(
                        "Email/query returned no ids at position {position} of {} while listing mailbox {mailbox_id}",
                        list.total
                    ));
                }
                break;
            }
            position += fetched;
            // Completion is decided by the reported TOTAL, never by a short
            // page: a server that clamps `limit` below the requested page would
            // otherwise end the walk early and drop the remainder.
            if position >= list.total {
                break;
            }
        }
        Ok(out)
    }

    /// The `(jmap_id, sorted keyword names)` pair for up to `limit` messages
    /// currently in `mailbox_id`, starting at query `position`. A lightweight
    /// `Email/query` + `Email/get` (`properties: ["keywords"]` only — no body
    /// fetch), used by the email delta's flag-only change detector. Callers
    /// page with the returned `position`/`total`/`more` so a delta never scans
    /// the whole mailbox in one shot.
    ///
    /// Returns `(entries, position, total, more)`: `position` is the next query
    /// position to resume at, `total` the mailbox size, and `more` whether a
    /// further page exists.
    pub async fn list_email_ids_with_keywords_page(
        &self,
        account_id: &str,
        mailbox_id: &str,
        position: u64,
        limit: u64,
        username: &str,
        password: &SecretString,
    ) -> Result<EmailKeywordPage> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        // The back-referenced `Email/get` is subject to the session's
        // `maxObjectsInGet` (RFC 8620 §5.3) — result references become ordinary
        // arguments before method processing, so a page larger than the get
        // limit is rejected whole with `requestTooLarge`. Cap the query page at
        // the advertised limit (floor 1) so the walk never fails on a server
        // that advertises a cap below `KEYWORD_SCAN_PAGE`.
        let limit = limit
            .max(1)
            .min(session_max_objects_in_get(&session).max(1) as u64);
        let calls = vec![
            (
                "Email/query",
                json!({
                    "accountId": account_id,
                    "filter": { "inMailbox": mailbox_id },
                    "sort": [{ "property": "receivedAt", "isAscending": false }],
                    "position": position,
                    "limit": limit,
                    "calculateTotal": true,
                }),
                "q0",
            ),
            (
                "Email/get",
                json!({
                    "accountId": account_id,
                    "#ids": {
                        "resultOf": "q0",
                        "name": "Email/query",
                        "path": "/ids",
                    },
                    "properties": ["keywords"],
                }),
                "g0",
            ),
        ];
        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                username,
                password,
            )
            .await?;
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        let mut total: u64 = 0;
        let mut fetched: u64 = 0;
        let mut saw_query = false;
        // RFC 8620 §5.5: the query state this page was computed from. Offset
        // paging is only sound while it is stable across pages — a caller that
        // saves a COMPLETE baseline compares it page to page.
        let mut query_state = String::new();
        for (method, data, _) in response.method_responses {
            if method == "error" {
                return Err(anyhow!("Email/query error: {}", data));
            }
            if method == "Email/query" {
                saw_query = true;
                total = data.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
                query_state = data
                    .get("queryState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                fetched = data
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len() as u64)
                    .unwrap_or(0);
            } else if method == "Email/get" {
                let list = data
                    .get("list")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for item in list {
                    let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    // A row whose `keywords` is missing or not an object is
                    // NOT "no keywords": treating it as an empty set would make
                    // the flag baseline record "unread" for a read message and
                    // re-report a bogus `<Change>` forever. Reject the page so
                    // the caller retries (or serves the mirror) instead.
                    let Some(keyword_map) = item.get("keywords").and_then(|v| v.as_object()) else {
                        return Err(anyhow!(
                            "Email/get returned an email without a usable keywords map: {item}"
                        ));
                    };
                    let mut keywords: Vec<String> = keyword_map
                        .iter()
                        .filter(|(_, v)| v.as_bool().unwrap_or(false))
                        .map(|(n, _)| n.clone())
                        .collect();
                    keywords.sort();
                    out.push((id.to_string(), keywords));
                }
            }
        }
        if !saw_query {
            return Err(anyhow!(
                "Email/query returned no method response while listing mailbox keywords"
            ));
        }
        let next_position = position + fetched;
        let more = fetched > 0 && next_position < total;
        Ok(EmailKeywordPage {
            entries: out,
            next_position,
            total,
            more,
            query_state,
        })
    }

    /// Move emails from their current mailbox(es) to a target mailbox by
    /// patching `mailboxIds`: `add {target: true}` and `remove` every current
    /// mailbox id. RFC 8621 §4.5 `Email/set` `update` semantics. Returns the
    /// count of emails whose mailboxIds were actually patched.
    pub async fn move_emails(
        &self,
        account_id: &str,
        email_ids: &[String],
        target_mailbox_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<usize> {
        if email_ids.is_empty() {
            return Ok(0);
        }
        // We need the current mailboxIds for each id to construct the patch
        // (RFC 8621 update merges; to *move* we must clear the old ids).
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        // The explicit `ids` array is bounded by the session's
        // `maxObjectsInGet` (RFC 8620 §2); an over-cap list is rejected whole
        // with `requestTooLarge`, so it must be read in conforming batches.
        let max = session_max_objects_in_get(&session);
        let mut current: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        // Ids the backend authoritatively reported as `notFound` (RFC 8620
        // §5.1). They are the ONLY ids allowed to be absent from `current`;
        // an id in neither place is an incomplete response, not a deletion.
        let mut not_found: std::collections::HashSet<String> = std::collections::HashSet::new();
        for chunk in chunk_ids(email_ids, max) {
            let ids_args: Vec<Value> = chunk.iter().map(|i| json!(i)).collect();
            let get_calls = vec![(
                "Email/get",
                json!({
                    "accountId": account_id,
                    "ids": ids_args,
                    "properties": ["id", "mailboxIds"],
                }),
                "g0",
            )];
            let resp = self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                    get_calls,
                    username,
                    password,
                )
                .await?;
            // A method-level `Email/get` error (e.g. `requestTooLarge` from a
            // server that clamps `maxObjectsInGet` below our batch) says
            // NOTHING about whether those messages exist: treating the chunk as
            // "absent" would silently drop them from the move and report a
            // partial success the client never retries. Fail so the caller's
            // retryable path runs. Genuinely missing ids come back as
            // `notFound` and are still skipped by
            // `build_move_update_patch`.
            let mut saw_get = false;
            for (method, data, _) in &resp.method_responses {
                if method == "error" {
                    return Err(anyhow!(
                        "Email/get failed while resolving move sources: {}",
                        data
                    ));
                }
                if method == "Email/get"
                    && let Some(list) = data.get("list").and_then(|v| v.as_array())
                {
                    saw_get = true;
                    for e in list {
                        let e_id = e.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        if e_id.is_empty() {
                            continue;
                        }
                        // A live row with a missing/malformed `mailboxIds` must
                        // NOT default to "no memberships": the patch would then
                        // carry no `mailboxIds/<old>: null` entries and the
                        // server would replace the whole membership map with
                        // just the target — silently removing the message from
                        // every other folder. Fail closed instead.
                        let Some(obj) = e.get("mailboxIds").and_then(|v| v.as_object()) else {
                            return Err(anyhow!(
                                "Email/get row {e_id} has no usable mailboxIds while resolving move sources"
                            ));
                        };
                        current.insert(e_id.to_string(), obj.keys().cloned().collect());
                    }
                    if let Some(nf) = data.get("notFound").and_then(|v| v.as_array()) {
                        for id in nf {
                            if let Some(id) = id.as_str() {
                                not_found.insert(id.to_string());
                            }
                        }
                    }
                } else if method == "Email/get" {
                    saw_get = true;
                }
            }
            if !saw_get {
                return Err(anyhow!(
                    "Email/get returned no method response while resolving move sources"
                ));
            }
        }
        // Every requested id must be accounted for. A row the response simply
        // omits (neither returned nor `notFound`) is a truncated/malformed
        // reply; skipping it would report a partial move for a message that was
        // never examined.
        let unresolved: Vec<&String> = email_ids
            .iter()
            .filter(|id| !current.contains_key(*id) && !not_found.contains(*id))
            .collect();
        if !unresolved.is_empty() {
            return Err(anyhow!(
                "Email/get omitted {} requested id(s) while resolving move sources",
                unresolved.len()
            ));
        }
        // Build the update patch keyed BY email id (not by response order). A
        // naive `zip(email_ids, current)` would silently mis-associate patches
        // (or drop them) when Email/get returns fewer entries than requested
        // or in a different order — see PR #1825 review. `build_move_update_patch`
        // is a pure helper so the partial/reorder-safe semantics are unit-tested
        // in `build_move_update_patch_skips_missing_and_keys_by_id`.
        let update = build_move_update_patch(email_ids, &current, target_mailbox_id);
        if update.is_empty() {
            // None of the requested ids were found on the server; nothing to
            // move. Report zero (the dispatcher encodes Success with
            // PartialCompletion reflecting the gap), NOT a hard error — a hard
            // error here would turn a benign "messages already gone" into a
            // DiskError.
            return Ok(0);
        }
        let patched: std::collections::HashSet<String> = update.keys().cloned().collect();
        let set_calls = vec![(
            "Email/set",
            json!({
                "accountId": account_id,
                "update": Value::Object(update),
            }),
            "es0",
        )];
        let set_resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                set_calls,
                username,
                password,
            )
            .await?;
        let mut updated = 0usize;
        let mut updated_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut not_updated_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut saw_set = false;
        for (method, data, _) in set_resp.method_responses {
            if method == "error" {
                // A method-level `Email/set` error moved NOTHING; reporting the
                // zero count as a partial success would tell the caller the
                // messages were examined and refused, so it would never retry.
                return Err(anyhow!("Email/set move failed: {}", data));
            }
            if method == "Email/set" {
                saw_set = true;
                if let Some(u) = data.get("updated").and_then(|v| v.as_object()) {
                    updated = u.len();
                    updated_ids.extend(u.keys().cloned());
                }
                if let Some(not_updated) = data.get("notUpdated")
                    && !not_updated.is_null()
                    && not_updated.as_object().is_none_or(|o| !o.is_empty())
                {
                    if let Some(o) = not_updated.as_object() {
                        not_updated_ids.extend(o.keys().cloned());
                    }
                    // Per-item failures are NOT a hard error: return the
                    // partial `updated` count so the dispatcher encodes
                    // PartialCompletion=1 (MS-OXCROPS §2.2.4.6.4) instead of a
                    // DiskError that hides the ids that did move.
                    tracing::warn!(
                        "JMAP Email/set move partial failure: {} of {} not updated: {}",
                        email_ids.len().saturating_sub(updated),
                        email_ids.len(),
                        not_updated
                    );
                }
            }
        }
        if !saw_set {
            return Err(anyhow!(
                "Email/set returned no method response for the move"
            ));
        }
        // Every id the patch touched must be accounted for as updated or
        // explicitly rejected. An id in NEITHER place means the response was
        // truncated, and the caller would treat an unexamined message as a
        // partial success.
        let unresolved: Vec<String> = patched
            .iter()
            .filter(|id| !updated_ids.contains(*id) && !not_updated_ids.contains(*id))
            .cloned()
            .collect();
        if !unresolved.is_empty() {
            // The ids the server CONFIRMED moved must not be lost: a bare error
            // would make the caller retry the whole batch and move them a
            // second time. Report the confirmed count with the unresolved ids
            // so the caller can answer PartialCompletion and reconcile only the
            // remainder.
            return Err(anyhow::Error::new(MoveUnresolved {
                updated,
                unresolved,
            }));
        }
        Ok(updated)
    }

    /// Copy emails to a target mailbox by re-importing each source's raw blob
    /// (`Email/import`, RFC 8621 §4.8) — see [`Self::copy_email`] for why a
    /// same-account `Email/copy`/`copyFrom` cannot express this. Returns the
    /// count of NEW emails created (per-item failures are partial completion).
    pub async fn copy_emails(
        &self,
        account_id: &str,
        email_ids: &[String],
        target_mailbox_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<usize> {
        if email_ids.is_empty() {
            return Ok(0);
        }
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let mut created = 0usize;
        // Chunked so neither `Email/get` nor `Email/import` exceeds the
        // server's advertised `maxObjectsInGet`/`maxObjectsInSet` (RFC 8620
        // §2); a server advertising a lower cap than `COPY_BATCH` would reject
        // the whole explicit-id lookup.
        let batch = Self::COPY_BATCH.min(session_max_objects_in_get(&session).max(1));
        let mut import_sent = false;
        for chunk in email_ids.chunks(batch) {
            match self
                .copy_email_chunk(
                    account_id,
                    api_url,
                    chunk,
                    target_mailbox_id,
                    username,
                    password,
                )
                .await
            {
                Ok(outcome) => {
                    created += outcome.created;
                    import_sent |= outcome.imported;
                }
                // The import reached the server but did not account for every
                // submitted creation: some copies exist and at least one is
                // UNKNOWN. Carry the confirmed count with the failure — the
                // caller must report partial completion, or its retry would
                // copy the confirmed messages a second time.
                Err(ChunkCopyError::Unconfirmed { confirmed, source }) => {
                    return Err(anyhow::Error::new(CopyPartialFailure {
                        created: created + confirmed,
                        source,
                    }));
                }
                // A failure BEFORE any `Email/import` was accepted is a plain
                // backend error for the FIRST chunk (nothing was copied, a retry
                // is safe). Once an earlier chunk copied anything, it is partial
                // completion: re-running would duplicate those copies.
                Err(ChunkCopyError::BeforeImport(source)) => {
                    return if import_sent || created > 0 {
                        Err(anyhow::Error::new(CopyPartialFailure { created, source }))
                    } else {
                        Err(source)
                    };
                }
            }
        }
        Ok(created)
    }

    /// One chunk of [`Self::copy_emails`]: look the sources up by id, then
    /// `Email/import` them into `target_mailbox_id`.
    async fn copy_email_chunk(
        &self,
        account_id: &str,
        api_url: &str,
        chunk: &[String],
        target_mailbox_id: &str,
        username: &str,
        password: &SecretString,
    ) -> std::result::Result<ChunkCopyOutcome, ChunkCopyError> {
        let mut created_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut not_created_ids: Vec<String> = Vec::new();
        // Source lookup: one `Email/get` for the chunk, keyed by id so a
        // reordered or partial response cannot mis-associate a blob.
        let calls = vec![(
            "Email/get",
            json!({
                "accountId": account_id,
                "ids": chunk,
                "properties": ["id", "blobId", "keywords", "receivedAt"],
            }),
            "g0",
        )];
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                username,
                password,
            )
            .await
            .map_err(ChunkCopyError::BeforeImport)?;
        let mut sources: std::collections::HashMap<String, Value> =
            std::collections::HashMap::new();
        let mut not_found: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut saw_get = false;
        for (method, data, _) in &resp.method_responses {
            if method == "error" {
                return Err(ChunkCopyError::BeforeImport(anyhow!(
                    "Email copy source lookup failed: {}",
                    data
                )));
            }
            if method != "Email/get" {
                continue;
            }
            saw_get = true;
            let Some(list) = data.get("list").and_then(|v| v.as_array()) else {
                return Err(ChunkCopyError::BeforeImport(anyhow!(
                    "Email copy source lookup returned no usable list"
                )));
            };
            for row in list {
                if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                    sources.insert(id.to_string(), row.clone());
                }
            }
            if let Some(missing) = data.get("notFound").and_then(|v| v.as_array()) {
                not_found.extend(
                    missing
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(str::to_string),
                );
            }
        }
        // RFC 8620 §3.6.2: an invocation always answers. A batch with no
        // `Email/get` is a failed lookup, not an empty one.
        if !saw_get {
            return Err(ChunkCopyError::BeforeImport(anyhow!(
                "Email copy source lookup returned no Email/get response"
            )));
        }

        let mut imports = serde_json::Map::new();
        for (i, src) in chunk.iter().enumerate() {
            let Some(source) = sources.get(src) else {
                // A source the server EXPLICITLY reported as `notFound`
                // vanished between the caller's read and the copy: partial
                // completion, never a silent success. An id that is in NEITHER
                // the list nor `notFound` is an unaccounted response — the copy
                // must not proceed as if that message did not exist.
                if not_found.contains(src) {
                    tracing::warn!(email_id = %src, "Email copy source was not found");
                    continue;
                }
                return Err(ChunkCopyError::BeforeImport(anyhow!(
                    "Email copy source lookup did not account for {src}"
                )));
            };
            let entry = copy_import_entry(source, json!({ (target_mailbox_id): true }))
                .map_err(ChunkCopyError::BeforeImport)?;
            imports.insert(format!("i{i}"), entry);
        }
        if imports.is_empty() {
            return Ok(ChunkCopyOutcome {
                created: 0,
                imported: false,
            });
        }
        // The submitted creation ids, collected before the map is moved into
        // the request: each one must come back in `created` or `notCreated`.
        let submitted: Vec<String> = imports.keys().cloned().collect();
        let calls = vec![(
            "Email/import",
            json!({
                "accountId": account_id,
                "emails": Value::Object(imports),
            }),
            "ei0",
        )];
        // The import request itself reached the server: every failure below is
        // "unconfirmed" territory, never "nothing was copied".
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                username,
                password,
            )
            .await
            .map_err(|e| ChunkCopyError::Unconfirmed {
                confirmed: 0,
                source: e,
            })?;
        for (method, data, _) in resp.method_responses {
            if method == "error" {
                return Err(ChunkCopyError::Unconfirmed {
                    confirmed: 0,
                    source: anyhow!("Email copy import failed: {}", data),
                });
            }
            if method == "Email/import" {
                if let Some(c) = data.get("created").and_then(|v| v.as_object()) {
                    // An entry without a usable id is NOT a confirmed copy: it
                    // must fall through to the unconfirmed path rather than
                    // inflate the confirmed count (a retry would then skip a
                    // message that was never copied).
                    for (creation_id, created) in c {
                        if created
                            .get("id")
                            .and_then(|v| v.as_str())
                            .is_some_and(|id| !id.is_empty())
                        {
                            created_ids.insert(creation_id.clone());
                        }
                    }
                }
                if let Some(nc) = data.get("notCreated").and_then(|v| v.as_object()) {
                    not_created_ids.extend(nc.keys().cloned());
                    // Per-item copy failures are partial completion, not a
                    // hard error, matching RopMoveCopyMessages semantics.
                    if !nc.is_empty() {
                        tracing::warn!(
                            "JMAP Email/import copy partial failure: {} not created: {}",
                            nc.len(),
                            nc.keys().cloned().collect::<Vec<_>>().join(",")
                        );
                    }
                }
            }
        }
        // An id the response did NOT mention in either collection is
        // UNCONFIRMED: the server may or may not have created the copy, so
        // neither counting it as created (a duplicate on a retry) nor as
        // refused (a lost message) is safe.
        let unconfirmed: Vec<&String> = submitted
            .iter()
            .filter(|k| !created_ids.contains(*k) && !not_created_ids.contains(k))
            .collect();
        if !unconfirmed.is_empty() {
            return Err(ChunkCopyError::Unconfirmed {
                confirmed: created_ids.len(),
                source: anyhow!(
                    "Email/import did not account for {} submitted creation(s): {}",
                    unconfirmed.len(),
                    unconfirmed
                        .iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            });
        }
        Ok(ChunkCopyOutcome {
            created: created_ids.len(),
            imported: true,
        })
    }

    /// Create a mailbox via JMAP `Mailbox/set` (RFC 8621 §5.2). Returns the
    /// server-assigned mailbox id on success. Backs `RopCreateFolder` and the
    /// "copy folder" ROP (`RopCopyFolder` needs to first materialise an empty
    /// mailbox under the destination parent before the message copy fills it).
    ///
    /// `parent_id` may be `None` to create a top-level mailbox; `name` is the
    /// display name (RFC 8621 requires a non-empty `name` and rejects a set
    /// with neither `parentId` nor `name`).
    pub async fn create_mailbox(
        &self,
        account_id: &str,
        name: &str,
        parent_id: Option<&str>,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let mut create_args = serde_json::Map::new();
        create_args.insert("name".to_string(), json!(name));
        if let Some(p) = parent_id {
            create_args.insert("parentId".to_string(), json!(p));
        }

        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let calls = vec![(
            "Mailbox/set",
            json!({
                "accountId": account_id,
                "create": { "c0": Value::Object(create_args) },
            }),
            "ms0",
        )];
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in resp.method_responses {
            if method != "Mailbox/set" {
                continue;
            }
            if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
                let desc = err
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Mailbox/set method rejected");
                return Err(anyhow!("Mailbox/set create rejected: {desc}"));
            }
            if let Some(not_created) = data.get("notCreated")
                && !not_created.is_null()
                && let Some(obj) = not_created.as_object()
                && !obj.is_empty()
            {
                let desc = obj
                    .values()
                    .next()
                    .and_then(|v| v.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                return Err(anyhow!("Mailbox/set create failed: {desc}"));
            }
            if let Some(created) = data.get("created").and_then(|v| v.as_object())
                && let Some(id) = created
                    .get("c0")
                    .and_then(|v| v.get("id"))
                    .and_then(|v| v.as_str())
                && !id.is_empty()
            {
                return Ok(id.to_string());
            }
        }
        Err(anyhow!("Mailbox/set response missing created mailbox id"))
    }

    /// Update a mailbox via JMAP `Mailbox/set` `update` (RFC 8621 §5.2). Used
    /// for folder *rename* (patch `name`) and folder *move* (patch
    /// `parentId`). Returns true when the mailbox was updated.
    pub async fn update_mailbox(
        &self,
        account_id: &str,
        mailbox_id: &str,
        name: Option<&str>,
        parent_id: Option<Option<&str>>,
        username: &str,
        password: &SecretString,
    ) -> Result<bool> {
        let mut patch = serde_json::Map::new();
        if let Some(n) = name {
            patch.insert("name".to_string(), json!(n));
        }
        // `parent_id` is an `Option<Option<&str>>`: `Some(Some(id))` sets the
        // parent, `Some(None)` clears it (top-level mailbox). `None` means
        // "don't touch parentId".
        if let Some(p) = parent_id {
            patch.insert(
                "parentId".to_string(),
                match p {
                    Some(id) => json!(id),
                    None => json!(null),
                },
            );
        }
        if patch.is_empty() {
            return Ok(true);
        }

        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let mut update = serde_json::Map::new();
        update.insert(mailbox_id.to_string(), Value::Object(patch));
        let calls = vec![(
            "Mailbox/set",
            json!({
                "accountId": account_id,
                "update": Value::Object(update),
            }),
            "ms1",
        )];
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in resp.method_responses {
            if method != "Mailbox/set" {
                continue;
            }
            if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
                let desc = err
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Mailbox/set method rejected");
                return Err(anyhow!("Mailbox/set update rejected: {desc}"));
            }
            if let Some(not_updated) = data.get("notUpdated")
                && !not_updated.is_null()
                && let Some(obj) = not_updated.as_object()
                && obj.contains_key(mailbox_id)
            {
                let desc = obj
                    .get(mailbox_id)
                    .and_then(|v| v.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                return Err(anyhow!("Mailbox/set update failed: {desc}"));
            }
            if let Some(updated) = data.get("updated").and_then(|v| v.as_object()) {
                return Ok(updated.contains_key(mailbox_id));
            }
        }
        Err(anyhow!("Mailbox/set response missing update outcome"))
    }

    /// Destroy a mailbox via JMAP `Mailbox/set` `destroy` (RFC 8621 §2.5).
    /// Backs `RopDeleteFolder` and the EAS/EWS folder-delete paths.
    ///
    /// `remove_emails` sets `onDestroyRemoveEmails` (RFC 8621 §2.5): without it
    /// the server rejects destroying a mailbox that still contains emails with
    /// `mailboxHasEmail`. The EAS `FolderDelete` semantics remove the folder and
    /// its contents, so the EAS path passes `true`; a caller that must not
    /// destroy mail passes `false`.
    ///
    /// Returns a [`MailboxDestroyOutcome`] so a caller can tell an already-absent
    /// mailbox (RFC 8620 §5.3 `notFound` SetError — the desired end state) from a
    /// refusal (`mailboxHasEmail`/`mailboxHasChild`/`forbidden`/…) and from a
    /// backend failure. A JMAP method-level `error` response, a missing
    /// `Mailbox/set` response, and a missing/malformed `destroyed` field are all
    /// returned as `Err` (fail-closed) rather than being mistaken for a
    /// completed destroy.
    pub async fn destroy_mailbox(
        &self,
        account_id: &str,
        mailbox_id: &str,
        remove_emails: bool,
        username: &str,
        password: &SecretString,
    ) -> Result<MailboxDestroyOutcome> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let calls = vec![(
            "Mailbox/set",
            json!({
                "accountId": account_id,
                "destroy": [mailbox_id],
                "onDestroyRemoveEmails": remove_emails,
            }),
            "ms2",
        )];
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in resp.method_responses {
            // RFC 8620 §3.6.2: a method-level error is a separate `error`
            // response, not a `Mailbox/set` result. Reject it rather than
            // falling through to a success outcome.
            if method == "error" {
                return Err(anyhow!(
                    "Mailbox/set destroy returned method error: {}",
                    data
                ));
            }
            if method != "Mailbox/set" {
                continue;
            }
            // A per-id SetError (RFC 8620 §5.3): a `notFound` type means the id
            // is already gone (the desired end state); any other type is a
            // refusal the caller must not report as a completed delete.
            if let Some(not_destroyed) = data.get("notDestroyed")
                && !not_destroyed.is_null()
                && let Some(obj) = not_destroyed.as_object()
                && let Some(entry) = obj.get(mailbox_id)
            {
                if entry.get("type").and_then(|v| v.as_str()) == Some("notFound") {
                    return Ok(MailboxDestroyOutcome::AlreadyGone);
                }
                return Ok(MailboxDestroyOutcome::Refused);
            }
            let destroyed = data
                .get("destroyed")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("Mailbox/set destroy response missing `destroyed`"))?;
            return Ok(
                if destroyed.iter().any(|v| v.as_str() == Some(mailbox_id)) {
                    MailboxDestroyOutcome::Destroyed
                } else {
                    MailboxDestroyOutcome::Refused
                },
            );
        }
        Err(anyhow!("Mailbox/set response missing destroy outcome"))
    }

    /// Replace a mailbox's `shareWith` map (JMAP sharing, persisted via
    /// `Mailbox/set` `update`). `share_with` maps a Stalwart principal id to
    /// the rights object produced by `mapi::rules::mapi_rights_to_jmap`.
    /// Backs `RopModifyPermissions` (MS-OXCPERM §2.2.6.1).
    pub async fn update_mailbox_share_with(
        &self,
        account_id: &str,
        mailbox_id: &str,
        share_with: serde_json::Value,
        username: &str,
        password: &SecretString,
    ) -> Result<()> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let mut update = serde_json::Map::new();
        update.insert(mailbox_id.to_string(), json!({ "shareWith": share_with }));
        let calls = vec![(
            "Mailbox/set",
            json!({
                "accountId": account_id,
                "update": Value::Object(update),
            }),
            "ms3",
        )];
        let resp = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in resp.method_responses {
            if method != "Mailbox/set" {
                continue;
            }
            if let Some(err) = data.get("error").filter(|v| !v.is_null()) {
                let desc = err
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Mailbox/set method rejected");
                return Err(anyhow!("Mailbox/set shareWith rejected: {desc}"));
            }
            if let Some(not_updated) = data.get("notUpdated")
                && !not_updated.is_null()
                && let Some(obj) = not_updated.as_object()
                && obj.contains_key(mailbox_id)
            {
                let desc = obj
                    .get(mailbox_id)
                    .and_then(|v| v.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                return Err(anyhow!("Mailbox/set shareWith failed: {desc}"));
            }
            return Ok(());
        }
        Err(anyhow!("Mailbox/set response missing shareWith outcome"))
    }

    /// Name the gateway gives the Sieve script it owns. A user has exactly one
    /// active script in Stalwart; the gateway creates its own named script the
    /// first time it stores inbox rules (AUDIT.md §4).
    pub const SIEVE_SCRIPT_NAME: &'static str = "exchange-gateway";

    /// List the account's Sieve scripts (`SieveScript/get`, RFC 9661 §2.4).
    ///
    /// `SieveScript/get` is called WITHOUT an `ids` argument: script ids are
    /// server-assigned, so requesting `username` always answered `notFound` and
    /// every rule read looked empty (AUDIT.md §4).
    async fn list_sieve_scripts(
        &self,
        account_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Vec<SieveScriptRef>> {
        let resp = self
            .api_call(
                self.base_url(),
                &["urn:ietf:params:jmap:core", JMAP_SIEVE_CAPABILITY],
                vec![(
                    "SieveScript/get",
                    json!({
                        "accountId": account_id,
                        "properties": ["id", "name", "isActive", "blobId"],
                    }),
                    "sg0",
                )],
                username,
                password,
            )
            .await?;
        let (name, value, _id) = resp
            .method_responses
            .first()
            .ok_or_else(|| anyhow!("SieveScript/get returned no method response"))?;
        if name == "error" {
            let desc = value
                .get("description")
                .and_then(|v| v.as_str())
                .or_else(|| value.get("detail").and_then(|v| v.as_str()))
                .unwrap_or("unknown JMAP error");
            return Err(anyhow!("SieveScript/get rejected: {desc}"));
        }
        let list = value
            .get("list")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("SieveScript/get response missing `list`"))?;
        Ok(list
            .iter()
            .filter_map(|entry| {
                let id = entry.get("id").and_then(|v| v.as_str())?.to_string();
                Some(SieveScriptRef {
                    id,
                    blob_id: entry
                        .get("blobId")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    is_active: entry
                        .get("isActive")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                })
            })
            .collect())
    }

    /// Fetch a blob's textual content (`Blob/get` with `data:asText`).
    async fn get_blob_text(
        &self,
        account_id: &str,
        blob_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let resp = self
            .api_call(
                self.base_url(),
                &["urn:ietf:params:jmap:core"],
                vec![(
                    "Blob/get",
                    json!({
                        "accountId": account_id,
                        "ids": [blob_id],
                        "properties": ["data:asText"],
                    }),
                    "bg0",
                )],
                username,
                password,
            )
            .await?;
        let (name, value, _id) = resp
            .method_responses
            .first()
            .ok_or_else(|| anyhow!("Blob/get returned no method response"))?;
        if name == "error" {
            let desc = value
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown JMAP error");
            return Err(anyhow!("Blob/get rejected: {desc}"));
        }
        let entry = value
            .get("list")
            .and_then(|v| v.as_array())
            .and_then(|l| l.first())
            .ok_or_else(|| anyhow!("Blob/get returned no blob {blob_id}"))?;
        // Servers may report a binary blob as `data` (base64) rather than
        // `data:asText`. A Sieve script is always UTF-8 text, so accept either.
        if let Some(text) = entry.get("data:asText").and_then(|v| v.as_str()) {
            return Ok(text.to_string());
        }
        if let Some(b64) = entry.get("data").and_then(|v| v.as_str()) {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| anyhow!("Blob/get `data` was not valid base64: {e}"))?;
            return String::from_utf8(bytes)
                .map_err(|e| anyhow!("Sieve script blob is not UTF-8: {e}"));
        }
        Err(anyhow!("Blob/get returned blob {blob_id} without data"))
    }

    /// Fetch the user's active Sieve script (`SieveScript/get` + `Blob/get`,
    /// RFC 9661). Returns `Ok(None)` only when the account has no script at
    /// all; a transport failure, a method-level `error`, or an incomplete
    /// response is `Err` so a caller writing rules back never mistakes a
    /// failed read for "no rules configured".
    pub async fn get_sieve_script(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<Option<String>> {
        let account_id = self.get_account_id(username, password).await?;
        let scripts = self
            .list_sieve_scripts(&account_id, username, password)
            .await?;
        if scripts.is_empty() {
            return Ok(None);
        }
        // Prefer the active script (Stalwart evaluates exactly one); fall back
        // to the gateway-owned script, then the first.
        let chosen = scripts
            .iter()
            .find(|s| s.is_active)
            .or_else(|| scripts.iter().find(|s| s.id == Self::SIEVE_SCRIPT_NAME))
            .or_else(|| scripts.first())
            .expect("non-empty");
        match &chosen.blob_id {
            Some(blob_id) => Ok(Some(
                self.get_blob_text(&account_id, blob_id, username, password)
                    .await?,
            )),
            // A script object with no content yet: an empty script is the
            // correct "no rules" answer, not a read failure.
            None => Ok(Some(String::new())),
        }
    }

    /// Write the user's active Sieve script (`SieveScript/set`, RFC 9661).
    ///
    /// The content is uploaded as a blob and the script's `blobId` is set. A
    /// script is created on first use (and activated); an existing script is
    /// updated in place and re-activated so Stalwart evaluates it.
    pub async fn set_sieve_script(
        &self,
        script: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<()> {
        let account_id = self.get_account_id(username, password).await?;
        let blob_id = self
            .upload_blob(
                &account_id,
                script.as_bytes(),
                Some("sieve"),
                username,
                password,
            )
            .await?;
        let scripts = self
            .list_sieve_scripts(&account_id, username, password)
            .await?;
        // Prefer updating the active script; else the gateway-owned one.
        let target = scripts
            .iter()
            .find(|s| s.is_active)
            .or_else(|| scripts.iter().find(|s| s.id == Self::SIEVE_SCRIPT_NAME));
        let mut args = json!({
            "accountId": account_id,
            "onSuccessActivateScript": target
                .map(|s| s.id.clone())
                .unwrap_or_else(|| "#s0".to_string()),
        });
        if let Some(existing) = target {
            args["update"] = json!({ existing.id.clone(): { "blobId": blob_id } });
        } else {
            args["create"] = json!({
                "s0": { "name": Self::SIEVE_SCRIPT_NAME, "blobId": blob_id }
            });
        }
        let resp = self
            .api_call(
                self.base_url(),
                &["urn:ietf:params:jmap:core", JMAP_SIEVE_CAPABILITY],
                vec![("SieveScript/set", args, "ss0")],
                username,
                password,
            )
            .await?;
        let (_name, value, _id) = resp
            .method_responses
            .first()
            .ok_or_else(|| anyhow!("SieveScript/set returned no method response"))?;
        if let Some(err) = value.get("error").filter(|v| !v.is_null()) {
            let desc = err
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("SieveScript/set rejected");
            return Err(anyhow!("SieveScript/set rejected: {desc}"));
        }
        for key in ["notCreated", "notUpdated"] {
            if let Some(entry) = value
                .get(key)
                .and_then(|v| v.as_object())
                .and_then(|o| o.values().next())
            {
                let desc = entry
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                return Err(anyhow!("SieveScript/set failed ({key}): {desc}"));
            }
        }
        Ok(())
    }

    /// The session's advertised request limits (RFC 8620 §2).
    pub async fn session_limits(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<SessionLimits> {
        let session = self.get_session(username, password).await?;
        Ok(SessionLimits::from_session(&session))
    }

    /// The account's JMAP identities (`Identity/get`, RFC 8621 §6), cached
    /// per `username:accountId` for [`IDENTITY_CACHE_TTL`].
    pub async fn get_identities(
        &self,
        account_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Arc<Vec<JmapIdentity>>> {
        let key = format!("{username}:{account_id}");
        if let Some(entry) = self.identity_cache.get(&key)
            && entry.0.elapsed() < IDENTITY_CACHE_TTL
        {
            return Ok(entry.1.clone());
        }
        let resp = self
            .api_call(
                self.base_url(),
                &[
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:submission",
                ],
                vec![("Identity/get", json!({ "accountId": account_id }), "ig0")],
                username,
                password,
            )
            .await?;
        let (name, value, _id) = resp
            .method_responses
            .first()
            .ok_or_else(|| anyhow!("Identity/get returned no method response"))?;
        if name == "error" {
            let desc = value
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown JMAP error");
            return Err(anyhow!("Identity/get rejected: {desc}"));
        }
        let list: Vec<JmapIdentity> = value
            .get("list")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .ok_or_else(|| anyhow!("Identity/get response missing a decodable `list`"))?;
        if list.is_empty() {
            return Err(anyhow!("Identity/get returned no identities for account"));
        }
        let list = Arc::new(list);
        self.identity_cache
            .insert(key, (Instant::now(), list.clone()));
        Ok(list)
    }

    /// Resolve the submission identity for a `From` address (RFC 8621 §7.5).
    ///
    /// Returns the identity whose `email` matches (case-insensitive, `mailto:`
    /// stripped). When no identity matches, returns [`FromAddressNotPermitted`]
    /// — a permanent error, not a transient one, because the backend will
    /// reject the submission and an SMTP fallback would reject the same
    /// envelope.
    pub async fn resolve_identity(
        &self,
        account_id: &str,
        from: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<JmapIdentity> {
        let wanted = normalize_address(from);
        let identities = self.get_identities(account_id, username, password).await?;
        if let Some(id) = identities
            .iter()
            .find(|i| i.email_lower().as_deref() == Some(wanted.as_str()))
        {
            return Ok(id.clone());
        }
        Err(anyhow::Error::new(FromAddressNotPermitted(
            from.to_string(),
        )))
    }

    /// Read the account's vacation response / OOF singleton (RFC 8621 §8).
    pub async fn get_vacation_response(
        &self,
        account_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<VacationResponse> {
        let resp = self
            .api_call(
                self.base_url(),
                &["urn:ietf:params:jmap:core", JMAP_VACATION_CAPABILITY],
                vec![(
                    "VacationResponse/get",
                    json!({ "accountId": account_id, "ids": ["singleton"] }),
                    "vg0",
                )],
                username,
                password,
            )
            .await?;
        let (name, value, _id) = resp
            .method_responses
            .first()
            .ok_or_else(|| anyhow!("VacationResponse/get returned no method response"))?;
        if name == "error" {
            let desc = value
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown JMAP error");
            return Err(anyhow!("VacationResponse/get rejected: {desc}"));
        }
        let entry = value
            .get("list")
            .and_then(|v| v.as_array())
            .and_then(|l| l.first())
            .ok_or_else(|| anyhow!("VacationResponse/get returned no singleton"))?;
        serde_json::from_value(entry.clone())
            .map_err(|e| anyhow!("VacationResponse/get returned an undecodable singleton: {e}"))
    }

    /// Write the account's vacation response / OOF singleton (RFC 8621 §8).
    ///
    /// The caller supplies the COMPLETE desired state for every field a
    /// protocol front door can express. RFC 8621 §8.1 defines an OMITTED
    /// property as "unchanged", so an absent optional field travels as an
    /// explicit `null` — dropping the key kept a stale reply or schedule alive
    /// after the client cleared it.
    ///
    /// `subject` is the one exception. Neither EAS `OofMessage`
    /// ([MS-ASCMD] §2.2.3.122) nor EWS `UserOofSettings` ([MS-OXWOOF]
    /// §3.1.4.1) carries a subject, so no front door can ask for it to be
    /// cleared: an absent subject is written as "unchanged" and only a value
    /// the caller actually supplies replaces it. Clearing a custom subject set
    /// in another client would otherwise be an unavoidable side effect of
    /// every OOF edit.
    pub async fn set_vacation_response(
        &self,
        account_id: &str,
        settings: &VacationResponse,
        username: &str,
        password: &SecretString,
    ) -> Result<()> {
        let mut patch = serde_json::to_value(settings)?;
        if let Some(obj) = patch.as_object_mut() {
            for key in ["fromDate", "toDate", "textBody", "htmlBody"] {
                obj.entry(key).or_insert(serde_json::Value::Null);
            }
        }
        let resp = self
            .api_call(
                self.base_url(),
                &["urn:ietf:params:jmap:core", JMAP_VACATION_CAPABILITY],
                vec![(
                    "VacationResponse/set",
                    json!({
                        "accountId": account_id,
                        "update": { "singleton": patch },
                    }),
                    "vs0",
                )],
                username,
                password,
            )
            .await?;
        let (name, value, _id) = resp
            .method_responses
            .first()
            .ok_or_else(|| anyhow!("VacationResponse/set returned no method response"))?;
        // A method-level error (`["error", {"type":"serverFail"}, "vs0"]`) has
        // NO `notUpdated`/`updated` payload, so the checks below would all pass
        // and the OOF manager would report the settings as saved. Reject it
        // explicitly before inspecting the (absent) response payload.
        if name == "error" {
            let desc = value
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("VacationResponse/set rejected");
            return Err(anyhow!("VacationResponse/set rejected: {desc}"));
        }
        if let Some(err) = value.get("error").filter(|v| !v.is_null()) {
            let desc = err
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("VacationResponse/set rejected");
            return Err(anyhow!("VacationResponse/set rejected: {desc}"));
        }
        if let Some(entry) = value
            .get("notUpdated")
            .and_then(|v| v.as_object())
            .and_then(|o| o.get("singleton"))
        {
            let desc = entry
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            return Err(anyhow!("VacationResponse/set failed: {desc}"));
        }
        // Success MUST be acknowledged by an `updated.singleton` entry (its
        // value is `null` when nothing changed, RFC 8621 §8): a bare response
        // that names neither `updated` nor `notUpdated` proves nothing.
        let acknowledged = value
            .get("updated")
            .and_then(|v| v.as_object())
            .is_some_and(|o| o.contains_key("singleton"));
        if !acknowledged {
            return Err(anyhow!(
                "VacationResponse/set did not acknowledge the singleton update"
            ));
        }
        Ok(())
    }

    /// Submit a COMPLETE raw RFC 5322 message through JMAP (AUDIT.md §8):
    /// `Blob/upload` → `Email/import` into Drafts → `EmailSubmission/set`
    /// with the resolved `identityId`. This is the JMAP-first path for a
    /// message that cannot be re-expressed as structured `Email/set` fields
    /// (attachments, S/MIME, TNEF), replacing the SMTP relay. Returns the
    /// imported email id.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_raw_mime(
        &self,
        account_id: &str,
        raw: &[u8],
        from: &str,
        to: &[String],
        cc: &[String],
        bcc: &[String],
        save_in_sent: bool,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let limits = self.session_limits(username, password).await?;
        if raw.len() > limits.max_size_upload {
            return Err(anyhow::Error::new(MessageTooLarge {
                size: raw.len(),
                limit: limits.max_size_upload,
            }));
        }
        // The blob is uploaded out-of-band, but a base64 inflation bound still
        // guards any server that expects the message inline in a request.
        let inflated = raw.len().saturating_mul(4) / 3 + 1024;
        if inflated > limits.max_size_request {
            return Err(anyhow::Error::new(MessageTooLarge {
                size: inflated,
                limit: limits.max_size_request,
            }));
        }
        let identity = self
            .resolve_identity(account_id, from, username, password)
            .await?;
        let identity_email = identity.email.clone().unwrap_or_else(|| from.to_string());
        let (drafts_ids, sent_ids) = self
            .resolve_submission_mailboxes(account_id, username, password)
            .await?;
        let patch = build_submission_success_patch(&drafts_ids, &sent_ids)?;

        let blob_id = self
            .upload_blob(account_id, raw, Some("message"), username, password)
            .await?;
        let email_id = self
            .import_email_with_keywords(
                account_id,
                &blob_id,
                &drafts_ids,
                &["$draft"],
                username,
                password,
            )
            .await?;

        let rcpt: Vec<String> = to
            .iter()
            .chain(cc.iter())
            .chain(bcc.iter())
            .filter(|a| !a.trim().is_empty())
            .cloned()
            .collect();
        if rcpt.is_empty() {
            return Err(anyhow!("raw MIME submission has no recipients"));
        }
        // A lost transport here does not prove the submission failed; the
        // typed error keeps the caller from delivering it again over SMTP.
        let resp = self
            .api_call_impl(
                self.base_url(),
                &[
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:mail",
                    JMAP_SUBMISSION_CAPABILITY,
                ],
                vec![(
                    "EmailSubmission/set",
                    json!({
                        "accountId": account_id,
                        "create": {
                            "s0": {
                                "identityId": identity.id,
                                "emailId": email_id,
                                "envelope": {
                                    "mailFrom": { "email": identity_email },
                                    "rcptTo": rcpt.iter().map(|a| json!({ "email": a })).collect::<Vec<_>>(),
                                },
                            },
                        },
                        "onSuccessUpdateEmail": { "#s0": patch },
                    }),
                    "ess0",
                )],
                username,
                password,
                true,
            )
            .await?;
        // The same acknowledgment rules as every other send path: only
        // `created.s0` confirms; a definite rejection is a plain error; an
        // unknown outcome is `SubmissionUnconfirmed`.
        SubmissionAck::from_responses(&resp.method_responses).confirm_existing()?;
        // The submission patch always leaves the message in a real mailbox
        // (RFC 8621 forbids zero `mailboxIds`), so a send the client did not
        // ask to keep is removed AFTER the server confirmed the submission —
        // a failure here leaves at most a stray copy, never a lost message.
        if !save_in_sent
            && let Err(e) = self
                .destroy_emails(
                    account_id,
                    std::slice::from_ref(&email_id),
                    username,
                    password,
                )
                .await
        {
            tracing::warn!(
                target: "jmap",
                email_id = %email_id,
                error = %e,
                "Sent copy removal after an unsaved raw-MIME send failed"
            );
        }
        Ok(email_id)
    }

    /// Submit an already-saved email (draft) for delivery via JMAP
    /// `EmailSubmission/set` (RFC 8621 §2.7), referencing the existing
    /// `email_id`. `envelope_to` is the recipient address list for the
    /// envelope (`rcptTo`). This is the `RopSubmitMessage` / `RopTransportSend`
    /// backend op.
    ///
    /// The result is fail-closed: only a positive `created.s0.id`
    /// acknowledgment is `Ok`. A definite rejection is a plain error (a retry
    /// is safe); an unknown outcome is [`SubmissionUnconfirmed`] so the caller
    /// never resubmits a message that may already be on its way.
    pub async fn submit_existing_email(
        &self,
        account_id: &str,
        email_id: &str,
        envelope_from: &str,
        envelope_to: &[String],
        username: &str,
        password: &SecretString,
    ) -> Result<()> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        // Resolve the Drafts and Sent mailboxes so that, on *successful*
        // submission only, the draft is moved out of Drafts and into Sent (and
        // its `$draft` keyword cleared). This mirrors RFC 8621 §7.5.1: the
        // onSuccessUpdateEmail patch is keyed by the EmailSubmission creation
        // id, and only runs after the submission has been accepted by the
        // server — a failed send therefore never leaves a "ghost" copy in Sent.
        // Lookup failures propagate (rather than degrade to an empty set) and
        // absent mailbox roles are rejected, ensuring the patch can never leave
        // the Email with zero mailboxIds (forbidden by RFC 8621 §4.1).
        let (drafts_ids, sent_ids) = self
            .resolve_submission_mailboxes(account_id, username, password)
            .await?;
        let patch = build_submission_success_patch(&drafts_ids, &sent_ids)?;

        // RFC 8621 §7.5: `identityId` is required. Resolve it from the envelope
        // sender and pin the envelope `mailFrom` to the identity's own address
        // (AUDIT.md §1).
        let identity = self
            .resolve_identity(account_id, envelope_from, username, password)
            .await?;
        let mail_from = identity
            .email
            .clone()
            .unwrap_or_else(|| envelope_from.to_string());

        let calls = vec![(
            "EmailSubmission/set",
            json!({
                "accountId": account_id,
                "create": {
                    "s0": {
                        "identityId": identity.id,
                        "emailId": email_id,
                        "envelope": {
                            "mailFrom": { "email": mail_from },
                            "rcptTo": envelope_to.iter().map(|a| json!({ "email": a })).collect::<Vec<_>>(),
                        },
                    },
                },
                "onSuccessUpdateEmail": {
                    "#s0": patch,
                },
            }),
            "ess0",
        )];
        // A lost response does NOT prove the submission failed: classifying a
        // mid-flight transport error, a 5xx or an undecodable 2xx as
        // `SubmissionUnconfirmed` is what keeps the caller from retrying a send
        // that may already be on its way (RFC 8621 §7.5).
        let resp = self
            .api_call_impl(
                api_url,
                &[
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:mail",
                    "urn:ietf:params:jmap:submission",
                ],
                calls,
                username,
                password,
                true,
            )
            .await?;
        SubmissionAck::from_responses(&resp.method_responses).confirm_existing()
    }

    /// Was `email_id` already submitted? Used to resolve an UNCONFIRMED send
    /// retry before resubmitting — a duplicate delivery is worse than a failed
    /// retry. `Some(true)` means delivered (never resend), `Some(false)` means
    /// definitely not delivered, and `None` means the backend could not prove
    /// either way (the caller's cool-down policy decides). An `Err` means the
    /// backend could not be asked at all and must never be read as "not sent".
    ///
    /// The authoritative check is `EmailSubmission/query` filtered by
    /// `emailIds` (RFC 8621 §7.2). A backend that does not implement it falls
    /// back to the observable effect of a confirmed submission: the
    /// `onSuccessUpdateEmail` patch filed the message into Sent.
    pub async fn email_submission_reconcile(
        &self,
        account_id: &str,
        email_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Option<bool>> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let resp = self
            .api_call(
                api_url,
                &[
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:submission",
                ],
                vec![(
                    "EmailSubmission/query",
                    json!({
                        "accountId": account_id,
                        "filter": { "emailIds": [email_id] },
                    }),
                    "esq0",
                )],
                username,
                password,
            )
            .await?;
        for (method, data, _) in &resp.method_responses {
            if method == "error" {
                return self
                    .email_submission_reconcile_by_mailbox(account_id, email_id, username, password)
                    .await;
            }
            if method == "EmailSubmission/query" {
                let Some(ids) = data.get("ids").and_then(|v| v.as_array()) else {
                    return Ok(None);
                };
                if ids.is_empty() {
                    return Ok(Some(false));
                }
                let submission_ids: Vec<String> = ids
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                // Verify the submissions actually reference THIS email: a
                // backend that silently ignores the `emailIds` filter would
                // otherwise report a false "sent" and the message would never
                // be delivered.
                // Only a POSITIVE match proves delivery. A non-matching page
                // cannot prove the opposite: a backend that ignored the
                // `emailIds` filter may have returned an unrelated, truncated
                // list, so fall back to the Sent-membership signal instead of
                // releasing a resend.
                if matches!(
                    self.email_submissions_reference_email(
                        account_id,
                        &submission_ids,
                        email_id,
                        username,
                        password,
                    )
                    .await?,
                    Some(true)
                ) {
                    return Ok(Some(true));
                }
                return self
                    .email_submission_reconcile_by_mailbox(account_id, email_id, username, password)
                    .await;
            }
        }
        Ok(None)
    }

    /// Does any of `submission_ids` reference `email_id`? `Ok(None)` when the
    /// backend answer cannot prove it either way.
    async fn email_submissions_reference_email(
        &self,
        account_id: &str,
        submission_ids: &[String],
        email_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Option<bool>> {
        if submission_ids.is_empty() {
            return Ok(None);
        }
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let resp = self
            .api_call(
                api_url,
                &[
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:submission",
                ],
                vec![(
                    "EmailSubmission/get",
                    json!({
                        "accountId": account_id,
                        "ids": submission_ids,
                        "properties": ["emailId"],
                    }),
                    "esg0",
                )],
                username,
                password,
            )
            .await?;
        for (method, data, _) in &resp.method_responses {
            if method == "error" {
                return Ok(None);
            }
            if method == "EmailSubmission/get" {
                let Some(list) = data.get("list").and_then(|v| v.as_array()) else {
                    return Ok(None);
                };
                // `Some(true)` only on a positive match; no match is
                // ambiguous (the page may not cover this email) and must fall
                // back to the Sent-membership signal.
                return Ok(list
                    .iter()
                    .any(|entry| entry.get("emailId").and_then(|v| v.as_str()) == Some(email_id))
                    .then_some(true));
            }
        }
        Ok(None)
    }

    /// Fallback for [`Self::email_submission_reconcile`]: a confirmed
    /// submission moved the draft into Sent, so a message still in Drafts was
    /// not delivered. Anything else (moved elsewhere, vanished) is ambiguous.
    async fn email_submission_reconcile_by_mailbox(
        &self,
        account_id: &str,
        email_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Option<bool>> {
        let sent_ids = self
            .get_mailbox_ids_for_role(account_id, "sent", username, password)
            .await?;
        if sent_ids.is_empty() {
            return Err(anyhow!(
                "no Sent mailbox to reconcile an unconfirmed submission"
            ));
        }
        let Some(email) = self
            .get_email(account_id, email_id, username, password, false)
            .await?
        else {
            return Ok(None);
        };
        let Some(mailbox_ids) = email.mailbox_ids else {
            return Ok(None);
        };
        if sent_ids.iter().any(|id| mailbox_ids.contains_key(id)) {
            return Ok(Some(true));
        }
        let drafts_ids = self
            .get_mailbox_ids_for_role(account_id, "drafts", username, password)
            .await?;
        if drafts_ids.iter().any(|id| mailbox_ids.contains_key(id)) {
            return Ok(Some(false));
        }
        Ok(None)
    }

    /// Get the current JMAP Email data state token.
    ///
    /// Per RFC 8621 §4.1, `Email/get` with `ids: []` returns the current
    /// `state` property without fetching any email data. This state token
    /// is required as `sinceState` for subsequent `Email/changes` calls.
    ///
    /// Returns the state string on success.
    pub async fn get_email_state(
        &self,
        account_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        // Per RFC 8621 §4.1, Email/get with empty ids returns just the state
        let method_calls = vec![(
            "Email/get",
            json!({
                "accountId": account_id,
                "ids": [],
            }),
            "g0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Email/get" {
                let state = data
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if state.is_empty() {
                    return Err(anyhow!("JMAP Email/get returned empty state token"));
                }
                return Ok(state);
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for Email/get state"
        ))
    }
    /// Submit an email via JMAP EmailSubmission/set (RFC 8621 §2.7).
    ///
    /// This replaces SMTP submission. The flow per RFC 8621 §7.5.1 is:
    /// 1. Create the draft Email via Email/set in the Drafts mailbox with the
    ///    `$draft` keyword set.
    /// 2. Create an EmailSubmission via EmailSubmission/set referencing the
    ///    created email, with an `onSuccessUpdateEmail` patch that moves the
    ///    message out of Drafts into Sent and clears `$draft` — this patch runs
    ///    only after the server has accepted the submission, so a failed send
    ///    never leaves a "ghost" copy in Sent.
    ///
    /// Returns the created email ID on success.
    pub async fn submit_email(&self, params: SubmitEmailParams<'_>) -> Result<String> {
        let session = self.get_session(params.username, params.password).await?;
        let api_url = &session.api_url;

        // Resolve the Drafts and Sent mailboxes. The message is initially placed
        // in Drafts and moved to Sent by the server only on successful submission.
        // Lookup failures propagate and absent roles are rejected, so the email
        // can never be created in (or patched into) an invalid mailbox state.
        let (drafts_ids, sent_ids) = self
            .resolve_submission_mailboxes(params.account_id, params.username, params.password)
            .await?;
        let success_patch = build_submission_success_patch(&drafts_ids, &sent_ids)?;

        // Resolve the submission identity (RFC 8621 §7.5). A missing
        // `identityId` makes EVERY submission fail with `notCreated`, so this
        // is the first hard requirement of the send path (AUDIT.md §1). The
        // envelope `mailFrom` is pinned to the SAME identity address so the
        // header and the envelope can never disagree.
        let identity = self
            .resolve_identity(
                params.account_id,
                params.from,
                params.username,
                params.password,
            )
            .await?;
        let identity_email = identity
            .email
            .clone()
            .unwrap_or_else(|| params.from.to_string());

        // Build the email object per RFC 8621 §4.1. The message is created in
        // every resolved Drafts mailbox (normally exactly one) as a draft.
        let mailbox_ids = drafts_ids
            .iter()
            .map(|mb_id| (mb_id.clone(), json!(true)))
            .collect::<serde_json::Map<String, serde_json::Value>>();

        let mut email_obj = json!({
            "mailboxIds": serde_json::Value::Object(mailbox_ids),
            "keywords": { "$draft": true },
            "from": [{ "email": identity_email }],
            "to": params.to.iter().map(|addr| json!({ "email": addr })).collect::<Vec<_>>(),
            "subject": params.subject,
        });

        if !params.cc.is_empty() {
            email_obj["cc"] = json!(
                params
                    .cc
                    .iter()
                    .map(|addr| json!({ "email": addr }))
                    .collect::<Vec<_>>()
            );
        }
        if !params.bcc.is_empty() {
            email_obj["bcc"] = json!(
                params
                    .bcc
                    .iter()
                    .map(|addr| json!({ "email": addr }))
                    .collect::<Vec<_>>()
            );
        }

        // Threading headers (RFC 8621 §4.1.3). JMAP normalises both to lists of
        // message IDs without angle brackets.
        if let Some(irt) = params.in_reply_to
            && !irt.is_empty()
        {
            email_obj["inReplyTo"] = json!(irt);
        }
        if let Some(refs) = params.references
            && !refs.is_empty()
        {
            email_obj["references"] = json!(refs);
        }

        // Construct bodyValues, textBody, and htmlBody per RFC 8621 §4.1.4.
        // When both text and HTML are present, we provide both alternatives.
        // When only one is present, we provide only that one.

        let mut body_values = serde_json::Map::new();
        let mut text_body = None;
        let mut html_body = None;

        // Always include the provided text_body as text/plain
        if !params.text_body.is_empty() {
            body_values.insert(
                "text".to_string(),
                json!({
                    "value": params.text_body,
                    "type": "text/plain",
                    "charset": "utf-8",
                    "isEncodingProblem": false,
                    "isTruncated": false,
                }),
            );
            text_body = Some(json!([{ "partId": "text", "type": "text/plain" }]));
        }

        // If HTML body provided, include it
        if let Some(html) = params.html_body {
            body_values.insert(
                "html".to_string(),
                json!({
                    "value": html,
                    "type": "text/html",
                    "charset": "utf-8",
                    "isEncodingProblem": false,
                    "isTruncated": false,
                }),
            );
            html_body = Some(json!([{ "partId": "html", "type": "text/html" }]));
        }

        // If at least one body exists, attach bodyValues and corresponding *Body arrays
        if !body_values.is_empty() {
            email_obj["bodyValues"] = serde_json::Value::Object(body_values);
            if let Some(tb) = text_body {
                email_obj["textBody"] = tb;
            }
            if let Some(hb) = html_body {
                email_obj["htmlBody"] = hb;
            }
        }

        // Step 1: Create the Email via Email/set (as a draft).
        // Step 2: Create EmailSubmission referencing the created email, with an
        //         onSuccessUpdateEmail patch that moves drafts -> sent and clears
        //         `$draft` only after the submission is accepted.
        // Both calls are batched in a single JMAP request for atomicity.
        let method_calls = vec![
            (
                "Email/set",
                json!({
                    "accountId": params.account_id,
                    "create": {
                        "e0": email_obj,
                    },
                }),
                "es0",
            ),
            (
                "EmailSubmission/set",
                json!({
                    "accountId": params.account_id,
                    "create": {
                        "s0": {
                            "identityId": identity.id,
                            "emailId": "#e0",
                            "envelope": {
                                "mailFrom": { "email": identity_email },
                                "rcptTo": params.to.iter()
                                    .chain(params.cc.iter())
                                    .chain(params.bcc.iter())
                                    .map(|addr| json!({ "email": addr }))
                                    .collect::<Vec<_>>(),
                            },
                        },
                    },
                    "onSuccessUpdateEmail": {
                        "#s0": success_patch,
                    },
                }),
                "ess0",
            ),
        ];

        let response = self
            .api_call_impl(
                api_url,
                &[
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:mail",
                    "urn:ietf:params:jmap:submission",
                ],
                method_calls,
                params.username,
                params.password,
                // A lost transport/response here does NOT prove the submission
                // failed: reporting a plain error would make `send_email` fall
                // back to SMTP and deliver the message twice.
                true,
            )
            .await?;

        // A send is confirmed ONLY by a `created.s0` entry in the
        // `EmailSubmission/set` response (RFC 8621 §7.5). A response that
        // reports no `notCreated` but also no `created` — or no
        // `EmailSubmission/set` entry at all — has NOT accepted the message, and
        // reporting success would make SendItem delete the source draft: the
        // message is then lost with no copy anywhere.
        SubmissionAck::from_responses(&response.method_responses).confirm()
    }

    /// Get all mailbox IDs for a given JMAP role (e.g., "inbox", "sent").
    /// This is used to filter emails via `mailboxIds` instead of `inMailboxRole`,
    /// which is not supported by some JMAP servers (e.g., older Stalwart versions).
    pub async fn get_mailbox_ids_for_role(
        &self,
        account_id: &str,
        role: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Vec<String>> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "Mailbox/query",
            json!({
                "accountId": account_id,
                "filter": { "role": role },
            }),
            "mq0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        let mut ids = Vec::new();
        let mut found = false;
        for (method, data, _) in response.method_responses {
            if method == "Mailbox/query" {
                found = true;
                if let Some(arr) = data.get("ids").and_then(|v| v.as_array()) {
                    for id_val in arr {
                        if let Some(s) = id_val.as_str() {
                            ids.push(s.to_string());
                        }
                    }
                } else {
                    tracing::warn!(role = %role, "Mailbox/query response missing 'ids' array");
                    return Err(anyhow!(
                        "Malformed Mailbox/query response: missing ids array"
                    ));
                }
            }
        }

        if !found {
            tracing::warn!(role = %role, "No Mailbox/query response present");
            return Err(anyhow!("Mailbox/query response missing"));
        }

        Ok(ids)
    }

    /// Import a raw RFC 5322 message into a mailbox via Email/import
    /// (RFC 8621 §4.1.9). Used to honour EAS `SaveInSentItems` when a message
    /// was relayed as verbatim raw MIME over SMTP (attachments, S/MIME,
    /// TNEF), so the copy in Sent Items is byte-identical to what was sent.
    ///
    /// Returns the created email ID.
    pub async fn import_email(
        &self,
        account_id: &str,
        blob_id: &str,
        mailbox_ids: &[String],
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        self.import_email_with_keywords(
            account_id,
            blob_id,
            mailbox_ids,
            &["$seen"],
            username,
            password,
        )
        .await
    }

    /// Import a raw RFC 5322 blob into `mailbox_ids` with the given keyword
    /// set. Used by the raw-MIME submission path to stage a draft (`$draft`).
    pub async fn import_email_with_keywords(
        &self,
        account_id: &str,
        blob_id: &str,
        mailbox_ids: &[String],
        keywords: &[&str],
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        if mailbox_ids.is_empty() {
            return Err(anyhow!("Email/import requires at least one mailbox"));
        }
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let mailbox_json: serde_json::Map<String, serde_json::Value> = mailbox_ids
            .iter()
            .map(|id| (id.clone(), json!(true)))
            .collect();
        let keyword_json: serde_json::Map<String, serde_json::Value> = keywords
            .iter()
            .map(|k| ((*k).to_string(), json!(true)))
            .collect();

        let method_calls = vec![(
            "Email/import",
            json!({
                "accountId": account_id,
                "emails": {
                    "i0": {
                        "blobId": blob_id,
                        "mailboxIds": serde_json::Value::Object(mailbox_json),
                        "keywords": serde_json::Value::Object(keyword_json),
                        "receivedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    },
                },
            }),
            "ei0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Email/import" {
                if let Some(not_created) = data.get("notCreated")
                    && !not_created.is_null()
                    && not_created.as_object().is_none_or(|o| !o.is_empty())
                {
                    return Err(anyhow!("Email/import failed: {}", not_created));
                }
                if let Some(created) = data.get("created")
                    && let Some(i0) = created.get("i0")
                    && let Some(id) = i0.get("id").and_then(|v| v.as_str())
                {
                    return Ok(id.to_string());
                }
                return Err(anyhow!("Email/import returned no created id"));
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for Email/import"
        ))
    }

    /// Resolve the Drafts and Sent mailboxes required to submit an email.
    ///
    /// Returns an error (rather than an empty set) if either role cannot be
    /// resolved or maps to zero mailboxes. This guarantees a subsequent
    /// `onSuccessUpdateEmail` patch can always move the message out of Drafts
    /// and into Sent without ever leaving it with zero `mailboxIds`, which
    /// RFC 8621 §4.1 forbids.
    async fn resolve_submission_mailboxes(
        &self,
        account_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let drafts_ids = self
            .get_mailbox_ids_for_role(account_id, "drafts", username, password)
            .await?;
        let sent_ids = self
            .get_mailbox_ids_for_role(account_id, "sent", username, password)
            .await?;
        if drafts_ids.is_empty() {
            return Err(anyhow!("No Drafts mailbox found for account {account_id}"));
        }
        if sent_ids.is_empty() {
            return Err(anyhow!("No Sent mailbox found for account {account_id}"));
        }
        Ok((drafts_ids, sent_ids))
    }

    /// Query mailboxes for an account.
    ///
    /// Maps to `Mailbox/query` (RFC 8621 §5.3).
    pub async fn query_mailboxes(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<MailboxListResult> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        // Find the primary account
        let account_id = session
            .primary_accounts
            .get("urn:ietf:params:jmap:mail")
            .ok_or_else(|| anyhow!("No primary mail account found in JMAP session"))?;

        let method_calls = vec![
            (
                "Mailbox/query",
                json!({
                    "accountId": account_id,
                    "calculateTotal": true,
                }),
                "mq0",
            ),
            (
                "Mailbox/get",
                json!({
                    "accountId": account_id,
                    "#ids": {
                        "resultOf": "mq0",
                        "name": "Mailbox/query",
                        "path": "/ids",
                    },
                    "properties": [
                        "id", "name", "parentId", "role", "sortOrder",
                        "totalEmails", "unreadEmails", "totalThreads", "unreadThreads",
                        "isSubscribed", "shareWith"
                    ],
                }),
                "mg0",
            ),
        ];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Mailbox/get" {
                let list: Vec<JmapMailbox> = data
                    .get("list")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let total: u64 = list.len() as u64;
                return Ok(MailboxListResult {
                    mailboxes: list,
                    total,
                });
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for Mailbox/get"
        ))
    }

    /// Page size for [`Self::query_all_mailboxes`]'s `Mailbox/query` walk.
    const MAILBOX_QUERY_PAGE: u64 = 500;

    /// Objects per `Email/get` / `Email/import` call on the copy path, kept
    /// within the RFC 8620 §2 minimum `maxObjectsInGet`/`maxObjectsInSet`.
    const COPY_BATCH: usize = 500;

    /// Enumerate **every** mailbox of the primary account, paging
    /// `Mailbox/query` by `position`/`limit` until the full list is drained.
    ///
    /// `query_mailboxes` issues a single unpaged `Mailbox/query`; a server may
    /// clamp `limit` (RFC 8620 §5.5) and return only a prefix, so a caller that
    /// needs the complete set (the subtree walks behind `RopDeleteFolder` and
    /// EWS `DeleteFolder` hard delete) must paginate — otherwise a large
    /// hierarchy leaves descendants unvisited and the parent destroy fails with
    /// `mailboxHasChild`.
    pub async fn query_all_mailboxes(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<MailboxListResult> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get("urn:ietf:params:jmap:mail")
            .ok_or_else(|| anyhow!("No primary mail account found in JMAP session"))?;

        let mut all: Vec<JmapMailbox> = Vec::new();
        let mut position: u64 = 0;
        // RFC 8620 §5.5: a server MAY apply a lower `limit` than requested, and
        // the back-referenced `Mailbox/get` is subject to `maxObjectsInGet`
        // (§5.3) — result references become ordinary arguments before method
        // processing, so a page larger than the get limit is rejected with
        // `requestTooLarge`. Cap the page at the SMALLER of the query page and
        // the advertised get limit so neither limit can fail the walk.
        let page = Self::MAILBOX_QUERY_PAGE.min(session_max_objects_in_get(&session).max(1) as u64);
        // RFC 8620 §5.5: a cached query result is only valid while its
        // `queryState` is unchanged. Paging a `Mailbox/query` whose state
        // changed mid-walk (a concurrent create/destroy) can return a
        // non-authoritative set — a page at `position` may skip ids that a
        // deletion shifted, so the caller would treat a PARTIAL list as the
        // complete inventory (and, in `reconcile_deferred_folder_prunes`, prune a
        // live folder). Capture the first page's state and refuse to return a
        // complete inventory when a later page reports a different one.
        let mut query_state: Option<String> = None;
        loop {
            let method_calls = vec![
                (
                    "Mailbox/query",
                    json!({
                        "accountId": account_id,
                        "position": position,
                        "limit": page,
                        "calculateTotal": true,
                    }),
                    "mq0",
                ),
                (
                    "Mailbox/get",
                    json!({
                        "accountId": account_id,
                        "#ids": {
                            "resultOf": "mq0",
                            "name": "Mailbox/query",
                            "path": "/ids",
                        },
                        "properties": [
                            "id", "name", "parentId", "role", "sortOrder",
                            "totalEmails", "unreadEmails", "totalThreads", "unreadThreads",
                            "isSubscribed", "shareWith"
                        ],
                    }),
                    "mg0",
                ),
            ];
            let response = self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail"],
                    method_calls,
                    username,
                    password,
                )
                .await?;

            let mut page_len: u64 = 0;
            let mut total: Option<u64> = None;
            let mut saw_get = false;
            for (method, data, _) in response.method_responses {
                if method == "error" {
                    return Err(anyhow!("Mailbox/query returned method error: {}", data));
                }
                if method == "Mailbox/query" {
                    page_len = data
                        .get("ids")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len() as u64)
                        .unwrap_or(0);
                    total = data.get("total").and_then(|v| v.as_u64());
                    // RFC 8620 §5.5: the query state must not change across the
                    // walk, or the pages are not a single consistent result set.
                    let page_state = data
                        .get("queryState")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    if let Some(s) = page_state {
                        match query_state.as_deref() {
                            None => query_state = Some(s),
                            Some(first) if first != s.as_str() => {
                                return Err(anyhow!(
                                    "Mailbox/query state changed mid-walk; refusing to return a partial inventory"
                                ));
                            }
                            Some(_) => {}
                        }
                    }
                } else if method == "Mailbox/get" {
                    saw_get = true;
                    // A `Mailbox/get` whose `list` is missing or cannot be
                    // deserialized must FAIL the walk, not silently contribute an
                    // empty page: `reconcile_deferred_folder_prunes` treats the
                    // returned set as the authoritative live hierarchy and would
                    // prune (and journal a false deletion for) a live mailbox the
                    // undecodable page actually contained.
                    let list_value = data.get("list").ok_or_else(|| {
                        anyhow!("Mailbox/get response is missing its `list` array")
                    })?;
                    let mut list: Vec<JmapMailbox> = serde_json::from_value(list_value.clone())
                        .map_err(|e| {
                            anyhow!("Mailbox/get returned an undecodable mailbox list: {e}")
                        })?;
                    // Every mailbox must carry a usable id: an id-less object
                    // cannot be matched against a pending prune, so a live
                    // mailbox would look absent and be pruned.
                    if list
                        .iter()
                        .any(|m| m.id.as_deref().is_none_or(str::is_empty))
                    {
                        return Err(anyhow!(
                            "Mailbox/get returned a mailbox without a usable id"
                        ));
                    }
                    all.append(&mut list);
                }
            }
            if !saw_get {
                return Err(anyhow!(
                    "Unexpected JMAP response structure for Mailbox/get"
                ));
            }
            // A zero-length page means the walk is complete. Otherwise advance
            // by the page's actual length and stop once the requested `total`
            // (calculateTotal) is reached. Using the server's own `total` rather
            // than a "short page" heuristic keeps the walk correct even when the
            // server clamps `limit` below `MAILBOX_QUERY_PAGE` — a short page
            // then does NOT mean the mailbox set is exhausted.
            if page_len == 0 {
                break;
            }
            position += page_len;
            match total {
                Some(t) => {
                    if all.len() as u64 >= t {
                        break;
                    }
                }
                // The server omitted `total` despite `calculateTotal: true`
                // (non-conforming). Fall back to the short-page heuristic so the
                // walk TERMINATES: a server that also ignores `position` would
                // otherwise return the same page forever and grow `all` without
                // bound.
                None => {
                    if page_len < page {
                        break;
                    }
                }
            }
        }

        let total = all.len() as u64;
        Ok(MailboxListResult {
            mailboxes: all,
            total,
        })
    }

    /// Get the primary mail account ID from the JMAP session.
    pub async fn get_account_id(&self, username: &str, password: &SecretString) -> Result<String> {
        let session = self.get_session(username, password).await?;
        session
            .primary_accounts
            .get("urn:ietf:params:jmap:mail")
            .cloned()
            .ok_or_else(|| anyhow!("No primary mail account found in JMAP session"))
    }

    /// Resolve the JMAP EventSource push endpoint (`urn:ietf:params:jmap:push`,
    /// RFC 8620 §7.2) and the matching Basic `Authorization` header for
    /// `username`, enabling a live push monitor to subscribe to server-side
    /// state changes without polling. Returns an error when the server did not
    /// advertise an `eventSourceUrl` (i.e. push is unavailable/supported).
    pub async fn push_endpoint(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<(String, String)> {
        let session = self.get_session(username, password).await?;
        if session.event_source_url.is_empty() {
            return Err(anyhow!(
                "JMAP server did not advertise eventSourceUrl (push unsupported)"
            ));
        }
        Ok((
            session.event_source_url.clone(),
            Self::basic_auth_header(username, password),
        ))
    }

    /// Verify JMAP credentials by fetching the session.
    pub async fn verify_credentials(&self, username: &str, password: &SecretString) -> Result<()> {
        self.get_session(username, password).await?;
        Ok(())
    }

    /// Startup warm path (AUDIT.md §18): fetch and cache the JMAP session for
    /// `username` so the first authenticated API call after a container restart
    /// (directory GAL lookups, OOF, calendar capability probes) does not pay a
    /// cold session round-trip. Also primes the shared HTTP connection pool.
    ///
    /// Returns the session so the caller can log/validate it. Failures are
    /// surfaced (not swallowed) so the startup path can report a down backend.
    pub async fn warm_session(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<Arc<JmapSession>> {
        self.get_session(username, password).await
    }

    /// Cache key for a credential probe: the username plus a SHA-256 of the
    /// password (never the password itself, so the map never retains a secret).
    fn session_auth_key(username: &str, password: &SecretString) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(password.expose_secret().as_bytes());
        format!("{username}:{}", const_hex::encode(h.finalize()))
    }

    /// Probe JMAP credentials, consulting a short-lived per-credential cache
    /// so the per-request Basic-auth probe that fronts EAS/EWS does not hit
    /// Stalwart on every request (AUDIT.md §18).
    ///
    /// Semantics match the higher-level `auth::AuthVerifier` cache:
    /// * a positive result is remembered for the configured positive TTL;
    /// * an authoritative rejection (`Invalid`) for the shorter negative TTL;
    /// * a backend outage (`BackendError`) is **never** cached, so recovery is
    ///   observed by the very next request.
    ///
    /// A successful verification evicts *all other* cached credentials for the
    /// same username, so a changed Stalwart password takes effect on first use.
    pub async fn probe_auth(&self, username: &str, password: &SecretString) -> CredentialCheck {
        let key = Self::session_auth_key(username, password);
        if let Some(entry) = self.session_auth.get(&key) {
            return if entry.valid {
                CredentialCheck::Valid
            } else {
                CredentialCheck::Invalid
            };
        }
        let outcome = self.check_credentials(username, password).await;
        match &outcome {
            CredentialCheck::Valid => {
                self.invalidate_other_session_auth(username, &key);
                self.session_auth
                    .insert(key, SessionAuthEntry { valid: true });
            }
            CredentialCheck::Invalid => {
                self.session_auth
                    .insert(key, SessionAuthEntry { valid: false });
            }
            CredentialCheck::BackendError(_) => {
                // Never cache an outage: the next request must re-probe so a
                // recovered Stalwart is observed immediately.
            }
        }
        outcome
    }

    /// Evict every cached credential probe for `username` other than `keep_key`.
    ///
    /// Called only after a *successful* verification, so a changed password
    /// stops working at the gateway as soon as the new one is first used rather
    /// than lingering for the (short) negative TTL.
    fn invalidate_other_session_auth(&self, username: &str, keep_key: &str) {
        let prefix = format!("{username}:");
        let stale: Vec<String> = self
            .session_auth
            .iter()
            .map(|(k, _)| k.as_str().to_string())
            .filter(|k| k.starts_with(&prefix) && k != keep_key)
            .collect();
        for key in stale {
            self.session_auth.invalidate(&key);
        }
    }

    /// Drop the cached probe outcome for exactly ONE credential.
    ///
    /// Used when a verification is superseded by a newer one for the same user:
    /// the losing probe inserts its outcome into this cache inside
    /// [`Self::probe_auth`], i.e. BEFORE the verifier's generation check runs,
    /// so a still-fresh positive here would shadow the newer login even though
    /// the verifier correctly refused to cache it (AUDIT.md §17).
    pub fn invalidate_session_auth(&self, username: &str, password: &SecretString) {
        self.session_auth
            .invalidate(&Self::session_auth_key(username, password));
    }

    /// Drop every cached session-auth outcome for `username` (all passwords).
    ///
    /// Used by `AuthVerifier::invalidate_user` so an explicit invalidation —
    /// e.g. after a password change or an operator reset — is not shadowed by a
    /// still-fresh positive in this cache.
    pub fn invalidate_user_session_auth(&self, username: &str) {
        let prefix = format!("{username}:");
        let stale: Vec<String> = self
            .session_auth
            .iter()
            .map(|(k, _)| k.as_str().to_string())
            .filter(|k| k.starts_with(&prefix))
            .collect();
        for key in stale {
            self.session_auth.invalidate(&key);
        }
    }

    /// Probe the JMAP session to classify the credential state, preserving the
    /// 401/403 vs 5xx/transport distinction (AUDIT.md §17).
    ///
    /// Unlike [`JmapClient::verify_credentials`], which collapses every failure
    /// into an `Err`, this returns [`CredentialCheck::Invalid`] only for an
    /// authoritative auth rejection and [`CredentialCheck::BackendError`] for a
    /// backend outage, so the caller never turns a Stalwart hiccup into a
    /// password prompt.
    pub async fn check_credentials(
        &self,
        username: &str,
        password: &SecretString,
    ) -> CredentialCheck {
        let url = format!("{}/session", self.base_url);
        let auth = Self::basic_auth_header(username, password);
        let resp = match self
            .client
            .get(&url)
            .header(AUTHORIZATION, &auth)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return CredentialCheck::BackendError(format!(
                    "JMAP session request failed: {}",
                    e
                ));
            }
        };
        let status = resp.status();
        if status.is_success() {
            // A bare 2xx is not proof of valid credentials: a 204, a proxy's
            // HTML 200, or any other non-JMAP responder can return one without
            // ever having authenticated anyone. Require the body to be a real
            // RFC 8621 §2 JMAP session object; a parse failure is a backend
            // error (retryable), never a cached positive.
            match resp.json::<JmapSession>().await {
                Ok(_) => CredentialCheck::Valid,
                Err(e) => CredentialCheck::BackendError(format!(
                    "JMAP session response was not a valid session object: {}",
                    e
                )),
            }
        } else if status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
        {
            // A 403 is treated as an authoritative rejection of THIS backend so
            // the verifier can still arbitrate to CalDAV: Stalwart may deny the
            // JMAP session for an account whose credentials are valid. This
            // deliberately differs from `CaldavClient::check_credentials`
            // (where 403 is a backend error) because a CalDAV-only deployment
            // would otherwise lock a valid user out with a 503. With no CalDAV
            // configured the outcome is a 401 to the client — Stalwart's own
            // answer for rejected credentials — and the short-lived negative
            // cache entry expires on its own.
            CredentialCheck::Invalid
        } else {
            let body = resp.text().await.unwrap_or_default();
            CredentialCheck::BackendError(format!(
                "JMAP session request returned {}: {}",
                status, body
            ))
        }
    }

    /// Health check: verify JMAP endpoint is reachable.
    pub async fn health_check(&self) -> Result<()> {
        self.health_probes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let url = format!("{}/session", self.base_url);
        let resp = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| anyhow!("JMAP health check failed: {}", e))?;

        match resp.status().as_u16() {
            200..=299 | 401 | 403 => {
                debug!(target: "jmap", url = %url, "JMAP health check passed");
                Ok(())
            }
            status => {
                warn!(target: "jmap", url = %url, status = status, "JMAP health check failed");
                Err(anyhow!("JMAP endpoint returned status {}", status))
            }
        }
    }

    // -----------------------------------------------------------------------
    // JMAP Calendar methods (draft-ietf-jmap-calendars-26)
    // -----------------------------------------------------------------------

    /// Get the primary calendar account ID from the JMAP session.
    ///
    /// Per draft-ietf-jmap-calendars §1.5.1, the capability URN is
    /// `urn:ietf:params:jmap:calendars`. The primary_accounts map in
    /// the session object maps this URN to the account ID.
    pub async fn get_calendar_account_id(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let session = self.get_session(username, password).await?;
        session
            .primary_accounts
            .get(JMAP_CAL_CAPABILITY)
            .cloned()
            .ok_or_else(|| anyhow!("No primary calendar account found in JMAP session"))
    }

    /// Check whether the JMAP server supports calendar operations.
    ///
    /// Returns true if `urn:ietf:params:jmap:calendars` appears in
    /// the session's top-level capabilities.
    pub async fn supports_calendar(&self, username: &str, password: &SecretString) -> bool {
        match self.get_session(username, password).await {
            Ok(session) => session.capabilities.contains_key(JMAP_CAL_CAPABILITY),
            Err(_) => false,
        }
    }

    /// Check whether the JMAP server advertises the principals-availability
    /// capability (`urn:ietf:params:jmap:principals:availability`). When it
    /// does, free/busy is served by `Principal/getAvailability` (the correct
    /// JMAP free/busy primitive); when it does not, callers fall back to the
    /// calendar-event query path. A session-fetch error is `false` (the
    /// caller then falls back and surfaces its own backend error).
    pub async fn supports_availability(&self, username: &str, password: &SecretString) -> bool {
        match self.get_session(username, password).await {
            Ok(session) => session
                .capabilities
                .contains_key(JMAP_CAL_AVAILABILITY_CAPABILITY),
            Err(_) => false,
        }
    }

    /// Deploy-time verification of the JMAP Calendars capability
    /// (`urn:ietf:params:jmap:calendars`, draft-ietf-jmap-calendars §1.5.1)
    /// against the configured backend.
    ///
    /// Unlike `supports_calendar` (a boolean probe used in hot sync paths),
    /// this performs an exhaustive, diagnostics-oriented check intended to run
    /// once at container startup/deploy time:
    ///   1. the session advertises the calendars capability;
    ///   2. the capability object is parsed and every draft §1.5.1 field is
    ///      extracted (`maxCalendarsPerEvent`, `minDateTime`, `maxDateTime`,
    ///      `maxExpandedQueryDuration`, `maxParticipantsPerEvent`,
    ///      `mayCreateCalendar`);
    ///   3. `Calendar/get` and `CalendarEvent/query` succeed against the
    ///      primary account, proving the server accepts the calendar method
    ///      family the gateway relies on (including `CalendarEvent/set`,
    ///      which shares the capability).
    ///
    /// All problems are collected into `report.issues` instead of failing on
    /// the first error so a deployment log shows the full picture. The
    /// network/session failure to even reach JMAP is returned as `Err`.
    pub async fn verify_calendar_capability_deploy(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<CalendarCapabilityReport> {
        let session = self.get_session(username, password).await?;

        let mut report = CalendarCapabilityReport {
            capability_present: session.capabilities.contains_key(JMAP_CAL_CAPABILITY),
            ..Default::default()
        };

        if !report.capability_present {
            report.issues.push(format!(
                "session does not advertise {} — the gateway will fall back to CalDAV, losing JMAP-native features",
                JMAP_CAL_CAPABILITY
            ));
            return Ok(report);
        }

        let details = session
            .capabilities
            .get(JMAP_CAL_CAPABILITY)
            .cloned()
            .unwrap_or(Value::Null);
        report.extract_capability_details(&details);

        report.account_id = session.primary_accounts.get(JMAP_CAL_CAPABILITY).cloned();
        let Some(account_id) = report.account_id.clone() else {
            report
                .issues
                .push("no primary account for the calendars capability".to_string());
            return Ok(report);
        };

        // Probe Calendar/get.
        match self
            .api_call(
                &session.api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                vec![(
                    "Calendar/get",
                    json!({ "accountId": account_id, "ids": null, "properties": ["id", "name"] }),
                    "c0",
                )],
                username,
                password,
            )
            .await
        {
            Ok(resp)
                if resp
                    .method_responses
                    .iter()
                    .any(|(m, _, _)| m == "Calendar/get") =>
            {
                report.calendar_get_ok = true;
            }
            Ok(resp) => {
                report.issues.push(format!(
                    "Calendar/get returned no success response: {:?}",
                    resp.method_responses
                ));
            }
            Err(e) => {
                report.issues.push(format!("Calendar/get failed: {}", e));
            }
        }

        // Probe CalendarEvent/query (exercises the event read family).
        match self
            .api_call(
                &session.api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                vec![(
                    "CalendarEvent/query",
                    json!({ "accountId": account_id, "filter": {}, "limit": 1 }),
                    "c1",
                )],
                username,
                password,
            )
            .await
        {
            Ok(resp)
                if resp
                    .method_responses
                    .iter()
                    .any(|(m, _, _)| m == "CalendarEvent/query") =>
            {
                report.calendar_event_query_ok = true;
            }
            Ok(resp) => {
                report.issues.push(format!(
                    "CalendarEvent/query returned no success response: {:?}",
                    resp.method_responses
                ));
            }
            Err(e) => {
                report
                    .issues
                    .push(format!("CalendarEvent/query failed: {}", e));
            }
        }

        // Write probes. Verified live against stalwartlabs/stalwart:v1.1.0
        // and v1.1.0:
        //  - RFC-form `recurrenceRules` arrays are REJECTED with
        //    `invalidProperties`; the implementation speaks the older-draft
        //    form `recurrenceRule` (single object) + `recurrenceOverrides`.
        //  - An event written with a raw `iCalendar` payload comes back with
        //    NO content (title/start/duration dropped), which is why
        //    `set_calendar_event` converts the ICS to structured JSCalendar
        //    properties (`ics_to_jscalendar_event`) before writing. Both
        //    behaviours are fatal to gateway event creation and must be
        //    detected at deploy time, so probe both.
        self.probe_write_paths(&session, &account_id, username, password, &mut report)
            .await;

        Ok(report)
    }

    /// Probe the two write paths the gateway can use to create events:
    /// structured JSCalendar properties (with a recurrence + an excluded
    /// occurrence) and the ICS→structured conversion the gateway actually
    /// writes (`ics_to_jscalendar_event` + `jscalendar_write_payload`). The
    /// first catches a build that rejects the structured form; the second
    /// catches a build that silently drops event content.
    async fn probe_write_paths(
        &self,
        session: &JmapSession,
        account_id: &str,
        username: &str,
        password: &SecretString,
        report: &mut CalendarCapabilityReport,
    ) {
        let using = ["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY];

        // The probes write and destroy events. They must never touch a real
        // user calendar: when cleanup fails (backend outage mid-probe, auth
        // expiry, process kill), leftovers in a personal calendar would
        // accumulate on every container start. Run everything inside a
        // dedicated, uniquely-named probe calendar instead, so any leftover
        // is isolated, identifiable by name, and removable as one object.
        if report.may_create_calendar == Some(false) {
            // Already flagged as an issue by extract_capability_details.
            report.issues.push(
                "write probe: skipped — server reports mayCreateCalendar=false, \
                 cannot create an isolated probe calendar"
                    .to_string(),
            );
            return;
        }
        let probe_calendar_name = format!("exchange-gateway-deploy-probe-{}", uuid::Uuid::new_v4());
        let probe_calendar_id = match self
            .api_call(
                &session.api_url,
                &using,
                vec![(
                    "Calendar/set",
                    json!({
                        "accountId": account_id,
                        "create": { "probe": { "name": probe_calendar_name } }
                    }),
                    "p0",
                )],
                username,
                password,
            )
            .await
        {
            Ok(resp) => {
                let created_id = resp
                    .method_responses
                    .iter()
                    .find(|(m, _, _)| m == "Calendar/set")
                    .and_then(|(_, a, _)| a.get("created"))
                    .and_then(|c| c.get("probe"))
                    .and_then(|p| p.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                match created_id {
                    Some(id) => id,
                    None => {
                        report.issues.push(format!(
                            "write probe: could not create an isolated probe calendar (responses: {:?}); skipping write probes rather than writing into a real user calendar",
                            resp.method_responses
                        ));
                        return;
                    }
                }
            }
            Err(e) => {
                report.issues.push(format!(
                    "write probe: could not create an isolated probe calendar: {}; skipping write probes rather than writing into a real user calendar",
                    e
                ));
                return;
            }
        };
        let calendar_id = probe_calendar_id.clone();

        // --- Probe 1: structured recurring event with one excluded occurrence.
        let struct_uid = format!("gateway-cal-probe-struct-{}", uuid::Uuid::new_v4());
        let id1 = self
            .probe_create(
                session,
                account_id,
                username,
                password,
                json!({
                    "calendarIds": { calendar_id.clone(): true },
                    "uid": struct_uid,
                    "title": struct_uid,
                    "start": "2026-03-02T09:00:00",
                    "timeZone": "Europe/Berlin",
                    "duration": "PT1H",
                    "recurrenceRule": { "frequency": "weekly" },
                    "recurrenceOverrides": {
                        "2026-03-09T09:00:00": { "excluded": true }
                    }
                }),
                report,
            )
            .await;
        if let Some(id1) = id1.as_deref() {
            match self
                .probe_get(session, account_id, username, password, id1)
                .await
            {
                Some(ev) => {
                    let rule_ok = ev
                        .get("recurrenceRule")
                        .and_then(|r| r.get("frequency"))
                        .and_then(|v| v.as_str())
                        == Some("weekly");
                    let override_ok = ev
                        .get("recurrenceOverrides")
                        .and_then(|o| o.get("2026-03-09T09:00:00"))
                        .and_then(|o| o.get("excluded"))
                        .and_then(|v| v.as_bool())
                        == Some(true);
                    if rule_ok && override_ok {
                        report.structured_recurrence_ok = true;
                    } else {
                        report.issues.push(format!(
                            "write probe: recurring event did not round-trip (recurrenceRule ok: {}, override ok: {}): {}",
                            rule_ok, override_ok, ev
                        ));
                    }
                }
                None => report
                    .issues
                    .push("write probe: structured event missing on read-back".to_string()),
            }
            // It must also appear in its first-occurrence time-range query.
            if !self
                .probe_in_window(session, account_id, username, password, id1)
                .await
            {
                report.issues.push(
                    "write probe: recurring event not found in its first-occurrence time-range query"
                        .to_string(),
                );
                report.structured_recurrence_ok = false;
            }
        }

        // --- Probe 2: the gateway's actual create path — an ICS document
        // converted to structured JSCalendar properties via the same helper
        // `set_calendar_event` uses (`ics_to_jscalendar_event` +
        // `jscalendar_write_payload`). This is what must round-trip: a raw
        // `iCalendar` payload is discarded by Stalwart, which is precisely why
        // the gateway converts before writing.
        let ics_uid = format!("gateway-cal-probe-ics-{}", uuid::Uuid::new_v4());
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//exchange-gateway//deploy-check//EN\r\n\
             BEGIN:VEVENT\r\nUID:{ics_uid}\r\nDTSTAMP:20260301T000000Z\r\n\
             DTSTART;TZID=Europe/Berlin:20260302T090000\r\nDTEND;TZID=Europe/Berlin:20260302T100000\r\n\
             SUMMARY:{ics_uid}\r\nRRULE:FREQ=WEEKLY\r\nEXDATE;TZID=Europe/Berlin:20260309T090000\r\n\
             END:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        let id2 = match crate::jscalendar::ics_to_jscalendar_event(&ics) {
            Some(entry) => {
                let mut payload = crate::jscalendar::jscalendar_write_payload(&entry, false);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("calendarIds".to_string(), json!({ (calendar_id): true }));
                }
                let id2 = self
                    .probe_create(session, account_id, username, password, payload, report)
                    .await;
                if let Some(id2) = id2.as_deref() {
                    match self
                        .probe_get(session, account_id, username, password, id2)
                        .await
                    {
                        Some(ev) => match crate::jscalendar::verify_write_round_trip(&ev, &entry) {
                            Ok(()) => report.ics_round_trip_ok = true,
                            Err(e) => {
                                let detail = if e.is_discarded() {
                                    "the backend discarded the event payload"
                                } else {
                                    "the backend stored the event but altered its content"
                                };
                                report.issues.push(format!(
                                    "write probe: CalendarEvent/set accepted the structured \
                                     payload but {detail} ({}); a server build with this \
                                     behaviour silently loses gateway-created event data",
                                    e
                                ));
                            }
                        },
                        None => report
                            .issues
                            .push("write probe: iCalendar event missing on read-back".to_string()),
                    }
                }
                id2
            }
            None => {
                report.issues.push(
                    "write probe: could not convert the probe ICS into a JSCalendar payload"
                        .to_string(),
                );
                None
            }
        };

        // Cleanup. Destroy the probe events first (Calendar/set refuses to
        // destroy a non-empty calendar), then the probe calendar itself. Both
        // destroys are verified against the `destroyed` list and retried —
        // a 200 response can still carry `notDestroyed` — and any leftover
        // is reported as a health-affecting issue naming the exact ids, the
        // probe calendar id, and its unique name, so an operator can locate
        // and remove the residue manually instead of it accumulating
        // invisibly on every container restart.
        let to_destroy: Vec<String> = [id1, id2].into_iter().flatten().collect();
        if !to_destroy.is_empty() {
            self.probe_destroy_confirmed(
                DestroyProbeCtx {
                    session,
                    method: "CalendarEvent/set",
                    account_id,
                    ids: &to_destroy,
                    username,
                    password,
                },
                report,
            )
            .await;
        }
        let calendar_leftover = !self
            .probe_destroy_confirmed(
                DestroyProbeCtx {
                    session,
                    method: "Calendar/set",
                    account_id,
                    ids: std::slice::from_ref(&probe_calendar_id),
                    username,
                    password,
                },
                report,
            )
            .await;
        if calendar_leftover {
            report.issues.push(format!(
                "write probe: probe calendar '{}' (id {}) could not be removed; \
                 delete it manually in the {} account",
                probe_calendar_name, probe_calendar_id, account_id
            ));
        }
    }

    /// Destroy `ids` via `method` (`CalendarEvent/set` or `Calendar/set`),
    /// confirming every id against the returned `destroyed` list and
    /// retrying transient failures. Returns true when every id was
    /// confirmed destroyed; otherwise records a report issue naming the
    /// ids that remain on the server.
    async fn probe_destroy_confirmed(
        &self,
        ctx: DestroyProbeCtx<'_>,
        report: &mut CalendarCapabilityReport,
    ) -> bool {
        let DestroyProbeCtx {
            session,
            method,
            account_id,
            ids,
            username,
            password,
        } = ctx;
        let using = ["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY];
        let mut remaining: Vec<String> = ids.to_vec();
        let mut last_error = String::new();
        // One attempt plus two retries for transient failures.
        for attempt in 0..3 {
            if remaining.is_empty() {
                break;
            }
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            match self
                .api_call(
                    &session.api_url,
                    &using,
                    vec![(
                        method,
                        json!({ "accountId": account_id, "destroy": remaining }),
                        "pd",
                    )],
                    username,
                    password,
                )
                .await
            {
                Ok(resp) => match resp
                    .method_responses
                    .iter()
                    .find(|(m, _, _)| *m == method)
                    .and_then(|(_, a, _)| a.get("destroyed"))
                    .and_then(|d| d.as_array())
                {
                    Some(destroyed) => {
                        let destroyed: Vec<&str> =
                            destroyed.iter().filter_map(|v| v.as_str()).collect();
                        remaining.retain(|id| !destroyed.contains(&id.as_str()));
                        if !remaining.is_empty() {
                            let not_destroyed = resp
                                .method_responses
                                .iter()
                                .find(|(m, _, _)| *m == method)
                                .and_then(|(_, a, _)| a.get("notDestroyed"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            last_error = format!("notDestroyed: {}", not_destroyed);
                        }
                    }
                    None => {
                        last_error = format!(
                            "no `{}` response carrying a `destroyed` list: {:?}",
                            method, resp.method_responses
                        );
                    }
                },
                Err(e) => {
                    last_error = format!("transport error: {}", e);
                }
            }
        }
        if remaining.is_empty() {
            return true;
        }
        report.issues.push(format!(
            "write probe: cleanup via {} could not destroy {} object(s) after retries \
             ({}); leftover ids on the server: {:?}",
            method,
            remaining.len(),
            last_error,
            remaining
        ));
        false
    }

    /// Create one probe event; returns the assigned id or None (issue pushed).
    async fn probe_create(
        &self,
        session: &JmapSession,
        account_id: &str,
        username: &str,
        password: &SecretString,
        event: Value,
        report: &mut CalendarCapabilityReport,
    ) -> Option<String> {
        let using = ["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY];
        match self
            .api_call(
                &session.api_url,
                &using,
                vec![(
                    "CalendarEvent/set",
                    json!({ "accountId": account_id, "create": { "probe": event } }),
                    "p1",
                )],
                username,
                password,
            )
            .await
        {
            Ok(resp) => {
                let args = resp
                    .method_responses
                    .iter()
                    .find(|(m, _, _)| m == "CalendarEvent/set")
                    .map(|(_, a, _)| a)
                    .cloned();
                let created_id = args
                    .as_ref()
                    .and_then(|a| a.get("created"))
                    .and_then(|c| c.get("probe"))
                    .and_then(|p| p.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                match created_id {
                    Some(id) => Some(id),
                    None => {
                        // A method-level `error` response never matches the
                        // `CalendarEvent/set` name, so `args`/`notCreated`
                        // alone can miss the server's actual failure —
                        // include the complete method responses.
                        report.issues.push(format!(
                            "write probe: CalendarEvent/set create rejected: {:?} (responses: {:?})",
                            args.as_ref()
                                .and_then(|a| a.get("notCreated")?.get("probe").cloned()),
                            resp.method_responses
                        ));
                        None
                    }
                }
            }
            Err(e) => {
                report
                    .issues
                    .push(format!("write probe: CalendarEvent/set failed: {}", e));
                None
            }
        }
    }

    /// Fetch one probe event with all properties.
    async fn probe_get(
        &self,
        session: &JmapSession,
        account_id: &str,
        username: &str,
        password: &SecretString,
        id: &str,
    ) -> Option<Value> {
        let using = ["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY];
        let resp = self
            .api_call(
                &session.api_url,
                &using,
                vec![(
                    "CalendarEvent/get",
                    json!({ "accountId": account_id, "ids": [id], "properties": null }),
                    "p2",
                )],
                username,
                password,
            )
            .await
            .ok()?;
        resp.method_responses
            .iter()
            .find(|(m, _, _)| m == "CalendarEvent/get")
            .and_then(|(_, d, _)| d.get("list")?.as_array()?.first().cloned())
    }

    /// Whether `id` appears in the 2026-03-02 occurrence window.
    async fn probe_in_window(
        &self,
        session: &JmapSession,
        account_id: &str,
        username: &str,
        password: &SecretString,
        id: &str,
    ) -> bool {
        let using = ["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY];
        let Ok(resp) = self
            .api_call(
                &session.api_url,
                &using,
                vec![(
                    "CalendarEvent/query",
                    json!({
                        "accountId": account_id,
                        "filter": {
                            "after": "2026-03-02T00:00:00Z",
                            "before": "2026-03-03T00:00:00Z"
                        }
                    }),
                    "p3",
                )],
                username,
                password,
            )
            .await
        else {
            return false;
        };
        resp.method_responses
            .iter()
            .find(|(m, _, _)| m == "CalendarEvent/query")
            .and_then(|(_, d, _)| d.get("ids")?.as_array().cloned())
            .map(|ids| ids.iter().any(|i| i.as_str() == Some(id)))
            .unwrap_or(false)
    }

    /// List calendars for the user via Calendar/get
    /// (draft-ietf-jmap-calendars §4.1).
    ///
    /// Replaces CalDAV `find_user_calendars` (PROPFIND).
    /// Returns the list of Calendar objects with their IDs and names.
    pub async fn query_calendars(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<CalendarListResult> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get(JMAP_CAL_CAPABILITY)
            .ok_or_else(|| anyhow!("No primary calendar account found in JMAP session"))?;

        let method_calls = vec![(
            "Calendar/get",
            json!({
                "accountId": account_id,
                "properties": [
                    "id", "name", "color", "description", "sortOrder",
                    "isSubscribed", "isVisible", "href", "timeZone"
                ],
            }),
            "cg0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Calendar/get" {
                let list: Vec<JmapCalendar> = data
                    .get("list")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let total = list.len() as u64;
                return Ok(CalendarListResult {
                    calendars: list,
                    total,
                });
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for Calendar/get"
        ))
    }

    /// Get the default calendar ID for a user.
    /// Returns the first available calendar (sorted by `sortOrder` then `id`).
    /// This is used as the target for calendar CreateItem operations.
    pub async fn get_default_calendar_id(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let result = self.query_calendars(username, password).await?;
        let mut calendars = result.calendars;
        // Sort by sortOrder ascending, then by id for deterministic selection
        calendars.sort_by(|a, b| {
            a.sort_order
                .cmp(&b.sort_order)
                .then_with(|| a.id.cmp(&b.id))
        });
        calendars
            .first()
            .and_then(|c| c.id.clone())
            .ok_or_else(|| anyhow!("No calendars found for user"))
    }

    /// Resolve a JMAP calendar id from a stored CalDAV collection href.
    ///
    /// A user-created calendar-family EAS folder (Types 13/15/16/17) is backed
    /// by a CalDAV collection whose href is stored in `folder_map` and used as
    /// the folder's EAS ServerId; when a client Syncs that folder, its
    /// `CollectionId` is that href. Stalwart exposes the same collection to JMAP
    /// as a `Calendar` whose `href` property ends with the collection path, so
    /// matching on a path-suffix basis scopes `CalendarEvent/query` to exactly
    /// that collection. Returns `None` when no calendar matches (an
    /// unknown/foreign href), so the caller can decline to serve rather than
    /// leak every calendar's events.
    pub async fn resolve_calendar_id_for_href(
        &self,
        username: &str,
        password: &SecretString,
        href: &str,
    ) -> Result<Option<String>> {
        let wanted = href.trim_end_matches('/');
        if wanted.is_empty() {
            return Ok(None);
        }
        // Percent-decode both sides before comparing: the stored href may use
        // raw characters (e.g. `@`, space) while Stalwart reports them
        // percent-encoded (`%40`, `%20`). Without decoding, `h == wanted`
        // fails and the sync path cannot resolve the folder.
        let wanted_decoded = percent_decode_str(wanted).decode_utf8_lossy().into_owned();
        let result = self.query_calendars(username, password).await?;
        Ok(result
            .calendars
            .into_iter()
            .find(|c| {
                c.href
                    .as_deref()
                    .map(|h| {
                        let h = h.trim_end_matches('/');
                        let h_decoded = percent_decode_str(h).decode_utf8_lossy().into_owned();
                        h_decoded == wanted_decoded || h_decoded.ends_with(&wanted_decoded)
                    })
                    .unwrap_or(false)
            })
            .and_then(|c| c.id))
    }

    /// Query calendar events in a time range via CalendarEvent/query
    /// + CalendarEvent/get (draft-ietf-jmap-calendars §5.11, §5.7).
    ///
    /// Replaces CalDAV `query_events` (REPORT calendar-query).
    /// The `start`/`end` parameters are iCalendar UTC datetime strings
    /// (e.g. "20260101T000000Z").
    ///
    /// Events are fetched with the `iCalendar` property so the gateway
    /// can use the ICS data directly for EWS/EAS rendering.
    pub async fn query_calendar_events(
        &self,
        params: QueryCalendarEventsParams<'_>,
    ) -> Result<CalendarEventListResult> {
        let session = self.get_session(params.username, params.password).await?;
        let api_url = &session.api_url;

        // Build filter per draft-ietf-jmap-calendars §5.11.1
        let filter = calendar_query_filter(params.start, params.end, params.calendar_id);

        let method_calls = vec![
            (
                "CalendarEvent/query",
                json!({
                    "accountId": params.account_id,
                    "filter": filter,
                    "sort": [{ "property": "start", "isAscending": true }],
                    "position": params.position,
                    "limit": params.limit,
                    "calculateTotal": true,
                }),
                "eq0",
            ),
            (
                "CalendarEvent/get",
                json!({
                    "accountId": params.account_id,
                    "#ids": {
                        "resultOf": "eq0",
                        "name": "CalendarEvent/query",
                        "path": "/ids",
                    },
                    "properties": CALENDAR_EVENT_PROPERTIES,
                }),
                "eg0",
            ),
        ];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                method_calls,
                params.username,
                params.password,
            )
            .await?;

        let mut events = Vec::new();
        let mut total: u64 = 0;
        let mut query_state = String::new();
        let mut state = String::new();
        let mut unparseable = 0usize;
        let mut saw_query = false;
        let mut saw_get = false;

        for (method, data, _) in response.method_responses {
            // RFC 8620 §3.3: a failed method is an ["error", {...}, id]
            // response. Reporting it as an EMPTY successful page would be
            // indistinguishable from "this calendar has no events", and the
            // prime path treats an empty snapshot as authoritative — it would
            // tombstone every stored event on the client. Fail so the caller
            // falls back to CalDAV (or answers a retryable error).
            if method == "error" {
                let err_type = data
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                return Err(anyhow!(
                    "CalendarEvent/query or CalendarEvent/get returned method error: {}",
                    err_type
                ));
            }
            if method == "CalendarEvent/query" {
                // RFC 8620 §5.5: `ids`, `total` and `queryState` are the
                // authoritative result of a `calculateTotal` query. A missing
                // one is a malformed response — treating a missing `total` as 0
                // would report an EMPTY calendar and the prime would tombstone
                // every stored event.
                let Some(ids) = data.get("ids").and_then(|v| v.as_array()) else {
                    return Err(anyhow!(
                        "CalendarEvent/query returned no usable ids array: {data}"
                    ));
                };
                let Some(reported_total) = data.get("total").and_then(|v| v.as_u64()) else {
                    return Err(anyhow!(
                        "CalendarEvent/query returned no usable total: {data}"
                    ));
                };
                let Some(reported_state) = data
                    .get("queryState")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                else {
                    return Err(anyhow!(
                        "CalendarEvent/query returned no usable queryState: {data}"
                    ));
                };
                if reported_total == 0 && !ids.is_empty() {
                    return Err(anyhow!(
                        "CalendarEvent/query reported total 0 with {} ids: {data}",
                        ids.len()
                    ));
                }
                saw_query = true;
                total = reported_total;
                query_state = reported_state.to_string();
            }
            if method == "CalendarEvent/get" {
                let Some(list) = data.get("list").and_then(|v| v.as_array()) else {
                    return Err(anyhow!("CalendarEvent/get returned no usable list: {data}"));
                };
                saw_get = true;
                state = data
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let (parsed, skipped) = parse_calendar_event_list(&data);
                if parsed.len() + skipped != list.len() {
                    return Err(anyhow!(
                        "CalendarEvent/get list of {} yielded {} events and {} skips",
                        list.len(),
                        parsed.len(),
                        skipped
                    ));
                }
                events = parsed;
                unparseable = skipped;
            }
        }
        if !saw_query || !saw_get {
            return Err(anyhow!(
                "CalendarEvent/query or CalendarEvent/get response missing from the batch"
            ));
        }

        Ok(CalendarEventListResult {
            events,
            total,
            query_state,
            state,
            unparseable,
        })
    }

    /// The `queryState` (RFC 8620 §5.5) of the calendar-event QUERY for the same
    /// filter [`Self::query_calendar_events`] uses, without fetching any event.
    ///
    /// A prime takes its id set from `CalendarEvent/query` and its delta
    /// baseline from the `CalendarEvent/get` `state`. A change committed on the
    /// server between those two method invocations of the same batch is folded
    /// into the baseline while its id never reaches the snapshot, so no later
    /// `CalendarEvent/changes` would ever report it. Re-reading the query state
    /// after the snapshot proves the result set did not move.
    pub async fn query_calendar_event_query_state(
        &self,
        account_id: &str,
        calendar_id: Option<&str>,
        start: &str,
        end: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let method_calls = vec![(
            "CalendarEvent/query",
            json!({
                "accountId": account_id,
                "filter": calendar_query_filter(start, end, calendar_id),
                "sort": [{ "property": "start", "isAscending": true }],
                "position": 0,
                "limit": 0,
                "calculateTotal": false,
            }),
            "eq0",
        )];
        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;
        for (method, data, _) in response.method_responses {
            if method == "error" {
                return Err(anyhow!(
                    "CalendarEvent/query state probe returned method error: {}",
                    data.get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                ));
            }
            if method == "CalendarEvent/query" {
                return Ok(data
                    .get("queryState")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string());
            }
        }
        Err(anyhow!(
            "CalendarEvent/query state probe response missing from the batch"
        ))
    }

    /// Get a single calendar event by ID via CalendarEvent/get
    /// (draft-ietf-jmap-calendars §5.7).
    ///
    /// Replaces CalDAV `get_event` (GET).
    /// Returns the ICS data, the JMAP event ID, and the ETag.
    /// The ICS data comes from the `iCalendar` property returned by
    /// Stalwart when requested.
    pub async fn get_calendar_event(
        &self,
        account_id: &str,
        event_id: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<(String, String, String)> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "CalendarEvent/get",
            json!({
                "accountId": account_id,
                "ids": [event_id],
                "properties": CALENDAR_EVENT_PROPERTIES,
            }),
            "eg0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "CalendarEvent/get" {
                let (mut events, unparseable) = parse_calendar_event_list(&data);
                if unparseable > 0 {
                    return Err(anyhow!(
                        "CalendarEvent/get returned an unparseable event object for ID {}",
                        event_id
                    ));
                }
                if let Some(event) = events.pop() {
                    let ics = event.to_ics().ok_or_else(|| {
                        anyhow!(
                            "failed to convert JMAP calendar event {} to iCalendar",
                            event.id.as_deref().unwrap_or(event_id)
                        )
                    })?;
                    let id = event.id.unwrap_or_default();
                    let etag = match event.raw.as_ref() {
                        Some(raw) => calendar_event_etag(raw, event.etag.as_deref()),
                        None => event.etag.clone().unwrap_or_default(),
                    };
                    return Ok((ics, id, etag));
                }
            }
            if method == "CalendarEvent/get"
                && let Some(not_found) = data.get("notFound")
                && !not_found.is_null()
                && not_found.as_array().is_none_or(|a| !a.is_empty())
            {
                return Err(anyhow!("CalendarEvent not found: {}", event_id));
            }
        }

        Err(anyhow!(
            "CalendarEvent/get returned no data for ID {}",
            event_id
        ))
    }

    /// Batch fetch multiple calendar events by IDs via CalendarEvent/get.
    /// Returns a HashMap mapping event ID to (ics, etag).
    ///
    /// When `calendar_id` is `Some`, only events that belong to that calendar
    /// (its `calendarIds` map carries the id) are returned. The JMAP
    /// `CalendarEvent/changes` feed is account-wide, so a scoped EAS calendar
    /// folder must filter the delta's fetched events by its own calendar id —
    /// otherwise events from every other calendar are delivered into it.
    ///
    /// The explicit `ids` array is chunked at the session's `maxObjectsInGet`
    /// (RFC 8620 §2): Stalwart rejects an over-cap explicit id list whole with
    /// `requestTooLarge`, so a large delta (the sync path unions every
    /// created+updated id) must be fetched in conforming batches.
    pub async fn get_calendar_events(
        &self,
        account_id: &str,
        event_ids: &[String],
        calendar_id: Option<&str>,
        username: &str,
        password: &SecretString,
    ) -> Result<HashMap<String, (String, String)>> {
        if event_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let max = session_max_objects_in_get(&session);
        let mut map = HashMap::new();
        for chunk in chunk_ids(event_ids, max) {
            let method_calls = vec![(
                "CalendarEvent/get",
                json!({
                    "accountId": account_id,
                    "ids": chunk,
                    "properties": CALENDAR_EVENT_PROPERTIES,
                }),
                "eg0",
            )];
            let response = self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                    method_calls,
                    username,
                    password,
                )
                .await?;
            // A method-level error response (RFC 8620 §3.6.2) is named
            // "error", not "CalendarEvent/get", so it never enters the branch
            // below. Without this guard a failed chunk would be skipped and the
            // method would return an incomplete map as `Ok`, making the EWS and
            // sync callers omit events instead of activating their CalDAV
            // fallback. Mirror the per-chunk check `get_emails` performs.
            let mut found = false;
            for (method, data, _) in response.method_responses {
                if method == "CalendarEvent/get" {
                    found = true;
                    let (events, unparseable) = parse_calendar_event_list(&data);
                    if unparseable > 0 {
                        return Err(anyhow!(
                            "CalendarEvent/get returned {unparseable} unparseable event object(s)"
                        ));
                    }
                    for event in events {
                        if let Some(id) = event.id.clone()
                            && !id.is_empty()
                        {
                            // A scoped folder receives only its own calendar's
                            // events: skip a fetched event whose `calendarIds`
                            // does not carry the requested calendar. A scope
                            // filter was requested, so an event object that
                            // carries no `calendarIds` map cannot be proven to
                            // belong to this calendar — reject it rather than
                            // admit another calendar's event into the scope.
                            if let Some(cal_id) = calendar_id
                                && !event
                                    .calendar_ids
                                    .as_ref()
                                    .is_some_and(|ids| ids.contains_key(cal_id))
                            {
                                continue;
                            }
                            let ics = event.to_ics().ok_or_else(|| {
                                anyhow!("failed to convert CalendarEvent {id} to iCalendar")
                            })?;
                            let etag = match event.raw.as_ref() {
                                Some(raw) => calendar_event_etag(raw, event.etag.as_deref()),
                                None => event.etag.clone().unwrap_or_default(),
                            };
                            map.insert(id, (ics, etag));
                        }
                    }
                }
            }
            if !found {
                return Err(anyhow!(
                    "Unexpected JMAP response structure for CalendarEvent/get"
                ));
            }
        }
        Ok(map)
    }

    /// Create or update a calendar event via CalendarEvent/set
    /// (draft-ietf-jmap-calendars §5.9).
    ///
    /// Replaces CalDAV `put_event` (PUT).
    ///
    /// The write payload is the **structured JSCalendar** event produced from
    /// the rendered iCalendar by `crate::jscalendar::ics_to_jscalendar_event`,
    /// NOT the raw ICS string in the `iCalendar` property. Stalwart v1.1.0
    /// accepts a raw-`iCalendar` create but silently discards its content
    /// (verified live: the stored event carries no title/start/duration), so
    /// the ICS is converted to the property form Stalwart actually persists.
    /// Updates send the full replacement property set, with every optional
    /// property the new event does not carry explicitly nulled, because
    /// `CalendarEvent/set` update is a partial patch on Stalwart.
    ///
    /// The write is **fail-closed**: the created/updated event is read back in
    /// the same request and its content is compared with what was sent. If the
    /// backend did not apply the payload, an error is returned so the caller
    /// falls back to CalDAV instead of reporting success over a lost event.
    ///
    /// For creates (event_id is None), the event is placed in the
    /// specified calendar_id.
    /// For updates (event_id is Some), the existing event is replaced.
    ///
    /// Returns (jmap_event_id, uid, etag) on success.
    /// Whether a JMAP method-level `error` for a `CalendarEvent/set` call
    /// PROVES nothing was applied. Only a valid error type other than
    /// `serverPartialFail` does: a missing or malformed type, and
    /// `serverPartialFail` (RFC 8620 §3.6.6), leave the outcome unknown — the
    /// server may have created the event before failing, so a CalDAV fallback
    /// would duplicate it.
    fn is_definitive_set_error(err: &Value) -> bool {
        err.get("type")
            .and_then(|v| v.as_str())
            .is_some_and(|t| !t.is_empty() && t != "serverPartialFail")
    }

    pub async fn set_calendar_event(
        &self,
        params: SetCalendarEventParams<'_>,
    ) -> std::result::Result<(String, String, String), CalendarWriteError> {
        let session = self.get_session(params.username, params.password).await?;
        let api_url = &session.api_url;

        let entry = match crate::jscalendar::ics_to_jscalendar_event(params.ics) {
            Some(e) => e,
            None => {
                tracing::warn!(
                    "JMAP calendar write: rendered iCalendar could not be converted to JSCalendar"
                );
                return Err(anyhow!(
                    "failed to convert rendered iCalendar into a JSCalendar event payload"
                )
                .into());
            }
        };

        if let Some(existing_id) = params.event_id {
            let payload = crate::jscalendar::jscalendar_write_payload(&entry, true);
            let method_calls = vec![
                (
                    "CalendarEvent/set",
                    json!({
                        "accountId": params.account_id,
                        "update": { (existing_id): payload },
                    }),
                    "es0",
                ),
                (
                    "CalendarEvent/get",
                    json!({
                        "accountId": params.account_id,
                        "ids": [existing_id],
                        "properties": CALENDAR_EVENT_PROPERTIES,
                    }),
                    "eg0",
                ),
            ];

            let response = match self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                    method_calls,
                    params.username,
                    params.password,
                )
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    return Err(CalendarWriteError::Other(e));
                }
            };

            let set_args = match response
                .method_responses
                .iter()
                .find(|(m, _, _)| m == "CalendarEvent/set")
                .map(|(_, a, _)| a)
            {
                Some(args) => args,
                None => {
                    return Err(anyhow!("CalendarEvent/set returned no response").into());
                }
            };
            if let Some(not_updated) = set_args.get("notUpdated")
                && !not_updated.is_null()
                && not_updated.as_object().is_none_or(|o| !o.is_empty())
            {
                return Err(anyhow!("CalendarEvent/set update failed: {}", not_updated).into());
            }

            let read_back = first_calendar_event(&response).ok_or_else(|| {
                CalendarWriteError::Other(anyhow!(
                    "CalendarEvent/set update could not be verified: read-back returned no event"
                ))
            })?;
            crate::jscalendar::verify_write_round_trip(&read_back, &entry).map_err(|e| {
                if e.is_discarded() {
                    CalendarWriteError::PayloadDiscarded(e.to_string())
                } else {
                    CalendarWriteError::Other(anyhow!("{e}"))
                }
            })?;

            let uid = entry
                .get("uid")
                .and_then(|v| v.as_str())
                .or_else(|| read_back.get("uid").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            let etag =
                calendar_event_etag(&read_back, read_back.get("@etag").and_then(|v| v.as_str()));
            Ok((existing_id.to_string(), uid, etag))
        } else {
            let Some(calendar_id) = params.calendar_id else {
                return Err(anyhow!("calendar_id required for create").into());
            };
            let mut payload = crate::jscalendar::jscalendar_write_payload(&entry, false);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("calendarIds".to_string(), json!({ (calendar_id): true }));
            }
            let method_calls = vec![
                (
                    "CalendarEvent/set",
                    json!({
                        "accountId": params.account_id,
                        "create": { "e0": payload },
                    }),
                    "es0",
                ),
                (
                    "CalendarEvent/get",
                    json!({
                        "accountId": params.account_id,
                        "#ids": {
                            "resultOf": "es0",
                            "name": "CalendarEvent/set",
                            "path": "/created/e0/id",
                        },
                        "properties": CALENDAR_EVENT_PROPERTIES,
                    }),
                    "eg0",
                ),
            ];

            let response = match self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                    method_calls,
                    params.username,
                    params.password,
                )
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    // The request was sent but no usable reply came back: the
                    // create may have been applied. Falling back to CalDAV
                    // could then store a second copy, so the outcome is
                    // reported as unknown and the caller refuses.
                    return Err(CalendarWriteError::Ambiguous {
                        message: format!("CalendarEvent/set create got no usable reply: {e}"),
                        payload_discarded: false,
                    });
                }
            };

            // RFC 8620 §3.6.2: an invocation that fails produces an `error`
            // response INSTEAD of the method response, carrying the failed call
            // id. A DEFINITIVE method error means nothing was created, so the
            // CalDAV fallback cannot duplicate the event; only `serverPartialFail`
            // leaves the outcome unknown (the server may have applied part of the
            // call before failing).
            let set_method_error = response
                .method_responses
                .iter()
                .find(|(m, _, call_id)| m == "error" && call_id == "es0")
                .map(|(_, args, _)| args);
            let set_args = match response
                .method_responses
                .iter()
                .find(|(m, _, _)| m == "CalendarEvent/set")
                .map(|(_, a, _)| a)
            {
                Some(args) => args,
                // No `CalendarEvent/set` entry: the same "may have applied"
                // uncertainty as a lost reply (RFC 8620 §3.6.2) — UNLESS the
                // batch carries a definitive error for this call.
                None => {
                    if let Some(err) = set_method_error
                        && Self::is_definitive_set_error(err)
                    {
                        return Err(anyhow!("CalendarEvent/set failed: {}", err).into());
                    }
                    return Err(CalendarWriteError::Ambiguous {
                        message: "CalendarEvent/set returned no response".to_string(),
                        payload_discarded: false,
                    });
                }
            };
            if let Some(not_created) = set_args.get("notCreated")
                && !not_created.is_null()
                && not_created.as_object().is_none_or(|o| !o.is_empty())
            {
                // An explicit rejection: nothing was created, the fallback is
                // safe.
                return Err(anyhow!("CalendarEvent/set create failed: {}", not_created).into());
            }
            let Some(id) = set_args
                .get("created")
                .and_then(|c| c.get("e0"))
                .and_then(|e| e.get("id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
            else {
                // A success claim with no created id: ambiguous, unless the batch
                // also carries a definitive method error for this call.
                if let Some(err) = set_method_error
                    && Self::is_definitive_set_error(err)
                {
                    return Err(anyhow!("CalendarEvent/set failed: {}", err).into());
                }
                return Err(CalendarWriteError::Ambiguous {
                    message: "CalendarEvent/set create returned no created event".to_string(),
                    payload_discarded: false,
                });
            };

            let read_back = match first_calendar_event(&response) {
                Some(ev) => ev,
                None => {
                    // The create was accepted but the read-back is missing;
                    // remove the orphan so a retry or the CalDAV fallback does
                    // not leave a duplicate behind. If it cannot be removed,
                    // the event is KNOWN to exist and must not be created
                    // again through CalDAV.
                    let removed = self
                        .destroy_calendar_events(
                            params.account_id,
                            std::slice::from_ref(&id),
                            params.username,
                            params.password,
                        )
                        .await
                        .is_ok();
                    let message = "CalendarEvent/set create could not be verified: read-back returned no event";
                    return Err(if removed {
                        CalendarWriteError::Other(anyhow!("{message}"))
                    } else {
                        CalendarWriteError::Ambiguous {
                            message: format!("{message}; the created event could not be removed"),
                            payload_discarded: false,
                        }
                    });
                }
            };
            if let Err(e) = crate::jscalendar::verify_write_round_trip(&read_back, &entry) {
                // Whatever the class, the created event must be removed before
                // the caller falls back to CalDAV: the fallback PUTs a fresh
                // `{uuid}.ics` resource, so leaving the JMAP event behind would
                // surface a duplicate to the client. Best-effort cleanup — the
                // write is already failing.
                let removed = self
                    .destroy_calendar_events(
                        params.account_id,
                        std::slice::from_ref(&id),
                        params.username,
                        params.password,
                    )
                    .await
                    .is_ok();
                if e.is_discarded() {
                    return Err(if removed {
                        CalendarWriteError::PayloadDiscarded(e.to_string())
                    } else {
                        CalendarWriteError::Ambiguous {
                            message: format!("{e}; the created event could not be removed"),
                            payload_discarded: true,
                        }
                    });
                }
                // A content-field mismatch is not proof of a lossy write path
                // (a backend may normalise a value the gateway cannot
                // enumerate), so it must not disable JMAP writes — but the
                // event is still removed and the failure surfaced.
                return Err(if removed {
                    CalendarWriteError::Other(anyhow!("{e}"))
                } else {
                    CalendarWriteError::Ambiguous {
                        message: format!("{e}; the created event could not be removed"),
                        payload_discarded: false,
                    }
                });
            }

            let uid = entry
                .get("uid")
                .and_then(|v| v.as_str())
                .or_else(|| read_back.get("uid").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            let etag =
                calendar_event_etag(&read_back, read_back.get("@etag").and_then(|v| v.as_str()));
            Ok((id, uid, etag))
        }
    }

    /// Destroy calendar events via CalendarEvent/set
    /// (draft-ietf-jmap-calendars §5.9).
    ///
    /// Replaces CalDAV `delete_event` (DELETE).
    /// JMAP uses state-based concurrency, so there is no
    /// If-Match/ETag requirement — optimistic concurrency is
    /// handled by the state token.
    pub async fn destroy_calendar_events(
        &self,
        account_id: &str,
        event_ids: &[String],
        username: &str,
        password: &SecretString,
    ) -> Result<()> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;

        let method_calls = vec![(
            "CalendarEvent/set",
            json!({
                "accountId": account_id,
                "destroy": event_ids,
            }),
            "es0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CAL_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in &response.method_responses {
            // RFC 8620 §3.3: a method-level error is an ["error", {...}, id]
            // response, not a "CalendarEvent/set" result — reject it rather
            // than falling through to Ok, or the caller (e.g. EWS DeleteItem)
            // would skip the CalDAV fallback and report a deletion that
            // never happened.
            if method == "error" {
                let err_type = data
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                return Err(anyhow!(
                    "CalendarEvent/set returned method error: {}",
                    err_type
                ));
            }
            if method != "CalendarEvent/set" {
                continue;
            }
            if let Some(not_destroyed) = data.get("notDestroyed")
                && !not_destroyed.is_null()
                && not_destroyed.as_object().is_none_or(|o| !o.is_empty())
            {
                return Err(anyhow!(
                    "CalendarEvent/set destroy failed: {}",
                    not_destroyed
                ));
            }
            // Success only when every requested id is confirmed in
            // `destroyed` — an empty/partial `destroyed` array or a missing
            // one means the server silently did nothing, which must fail
            // the same way a method error does.
            let destroyed_ok = data
                .get("destroyed")
                .and_then(|d| d.as_array())
                .map(|list| {
                    event_ids
                        .iter()
                        .all(|id| list.iter().any(|v| v.as_str() == Some(id.as_str())))
                })
                .unwrap_or(false);
            if !destroyed_ok {
                return Err(anyhow!(
                    "CalendarEvent/set destroy: requested ids absent from `destroyed`"
                ));
            }
            return Ok(());
        }

        Err(anyhow!(
            "CalendarEvent/set returned no method response for destroy"
        ))
    }

    /// Check whether the JMAP server supports contacts (RFC 9610), reporting a
    /// backend outage distinctly from a genuine capability miss.
    ///
    /// Returns `Ok(true)` when the session advertises the contacts capability,
    /// `Ok(false)` when the server answered but does not advertise it, and
    /// `Err` when the session could not be fetched. Contact read paths must
    /// treat the error case as a transient backend failure (retryable) rather
    /// than silently switching backends, which would churn the client-visible
    /// contact identity.
    pub async fn contacts_capability(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<bool> {
        let session = self.get_session(username, password).await?;
        Ok(session.capabilities.contains_key(JMAP_CONTACTS_CAPABILITY))
    }

    /// Check whether the JMAP server supports contacts (RFC 9610).
    pub async fn supports_contacts(&self, username: &str, password: &SecretString) -> bool {
        self.contacts_capability(username, password)
            .await
            .unwrap_or(false)
    }

    /// Get the primary contacts account id from the JMAP session.
    pub async fn get_contacts_account_id(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let session = self.get_session(username, password).await?;
        session
            .primary_accounts
            .get(JMAP_CONTACTS_CAPABILITY)
            .cloned()
            .ok_or_else(|| anyhow!("No primary contacts account found in JMAP session"))
    }

    /// Get the default address book (AddressBook/get, first entry).
    pub async fn get_default_address_book_id(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<String> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get(JMAP_CONTACTS_CAPABILITY)
            .ok_or_else(|| anyhow!("No primary contacts account found in JMAP session"))?;

        let method_calls = vec![(
            "AddressBook/get",
            json!({
                "accountId": account_id,
                "properties": ["id", "name", "isDefault", "myRights"],
            }),
            "ab0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CONTACTS_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "AddressBook/get" {
                let list: Vec<Value> = data
                    .get("list")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                let default_book = list
                    .iter()
                    .find(|b| b.get("isDefault").and_then(|v| v.as_bool()) == Some(true))
                    .or_else(|| list.first())
                    .and_then(|b| b.get("id").and_then(|v| v.as_str()));
                if let Some(id) = default_book {
                    return Ok(id.to_string());
                }
                return Err(anyhow!("No address books found for contacts account"));
            }
        }

        Err(anyhow!("AddressBook/get returned no list"))
    }

    /// List all contact cards for the user via ContactCard/get (RFC 9610 §4).
    ///
    /// No `sinceState` is sent, so the server answers the WHOLE address book
    /// and the returned token is the account-wide ContactCard `state`. Per
    /// RFC 8620 §5.5 that state IS a valid `sinceState` for a later
    /// `ContactCard/changes` — reading every card does not make it a different
    /// kind of token. The gateway nonetheless derives contact changes by FULL
    /// DIFF and does not consume the token for deltas; callers use it only to
    /// tell whether anything changed.
    ///
    /// Returns the cards plus the server state token for change detection.
    pub async fn list_contact_cards(
        &self,
        username: &str,
        password: &SecretString,
    ) -> Result<(Vec<JmapContactCard>, String)> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get(JMAP_CONTACTS_CAPABILITY)
            .ok_or_else(|| anyhow!("No primary contacts account found in JMAP session"))?;

        // An id-less `ContactCard/get` is only legal while the address book
        // fits in `maxObjectsInGet` (RFC 8620 §5.1); Stalwart answers
        // `requestTooLarge` past it, which would kill EVERY contact listing
        // (EWS, MAPI, EAS) for a large address book. Page the ids through
        // `ContactCard/query` (which honours `position`/`limit`) and fetch
        // each page with an explicit `ids` list bounded by the same limit.
        let page = session_max_objects_in_get(&session).max(1);
        let mut cards: Vec<JmapContactCard> = Vec::new();
        let mut state = String::new();
        let mut position: i64 = 0;
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > CONTACT_LIST_MAX_PAGES {
                return Err(anyhow!(
                    "ContactCard/query did not advance past {CONTACT_LIST_MAX_PAGES} pages"
                ));
            }
            let query = self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", JMAP_CONTACTS_CAPABILITY],
                    vec![(
                        "ContactCard/query",
                        json!({
                            "accountId": account_id,
                            "position": position,
                            "limit": page,
                        }),
                        "cq0",
                    )],
                    username,
                    password,
                )
                .await?;
            let mut ids: Vec<String> = Vec::new();
            let mut query_answered = false;
            for (method, data, _) in query.method_responses {
                if method == "ContactCard/query" {
                    // A response without a usable `ids` array is not an empty
                    // address book: treating it as one would silently hide
                    // every card behind a backend fault.
                    let list = data.get("ids").and_then(|v| v.as_array()).ok_or_else(|| {
                        anyhow!("ContactCard/query returned no usable ids: {data}")
                    })?;
                    ids = list
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    query_answered = true;
                } else if method == "error" {
                    return Err(anyhow!("ContactCard/query failed: {data}"));
                }
            }
            if !query_answered {
                return Err(anyhow!(
                    "Unexpected JMAP response structure for ContactCard/query"
                ));
            }
            if ids.is_empty() {
                break;
            }
            let fetched = ids.len();

            let response = self
                .api_call(
                    api_url,
                    &["urn:ietf:params:jmap:core", JMAP_CONTACTS_CAPABILITY],
                    vec![(
                        "ContactCard/get",
                        json!({ "accountId": account_id, "ids": ids }),
                        "cg0",
                    )],
                    username,
                    password,
                )
                .await?;

            let mut get_answered = false;
            for (method, data, _) in response.method_responses {
                if method == "ContactCard/get" {
                    if state.is_empty() {
                        state = data
                            .get("state")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_default();
                    }
                    let list = data.get("list").and_then(|v| v.as_array()).ok_or_else(|| {
                        anyhow!("ContactCard/get returned no usable list: {data}")
                    })?;
                    cards.reserve(list.len());
                    for item in list {
                        let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let etag = item
                            .get("@etag")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim_matches('"').to_string());
                        cards.push(JmapContactCard {
                            id: id.to_string(),
                            etag,
                            card: item.clone(),
                        });
                    }
                    get_answered = true;
                } else if method == "error" {
                    return Err(anyhow!("ContactCard/get failed: {data}"));
                }
            }
            if !get_answered {
                return Err(anyhow!(
                    "Unexpected JMAP response structure for ContactCard/get"
                ));
            }

            if fetched < page {
                break;
            }
            position += fetched as i64;
        }
        Ok((cards, state))
    }

    /// Get a single contact card by id via `ContactCard/get` (RFC 9610 §4).
    ///
    /// Returns the raw JSCard document when the id exists, `None` when the
    /// server reports it as not found.
    pub async fn get_contact_card(
        &self,
        username: &str,
        password: &SecretString,
        id: &str,
    ) -> Result<Option<Value>> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get(JMAP_CONTACTS_CAPABILITY)
            .ok_or_else(|| anyhow!("No primary contacts account found in JMAP session"))?;

        let method_calls = vec![(
            "ContactCard/get",
            json!({ "accountId": account_id, "ids": [id] }),
            "cg0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CONTACTS_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "ContactCard/get" {
                // An explicit `notFound` for the requested id IS an
                // authoritative absence.
                if let Some(not_found) = data.get("notFound").and_then(|v| v.as_array())
                    && not_found.iter().any(|v| v.as_str() == Some(id))
                {
                    return Ok(None);
                }
                // Otherwise the response must contain the REQUESTED card. An
                // absent `list`, or a `list` holding only a DIFFERENT card,
                // does not establish what happened to the requested id — a
                // create verifier must not treat that as "the card is gone"
                // and start a rollback on an indeterminate read.
                let Some(list) = data.get("list").and_then(|v| v.as_array()) else {
                    return Err(anyhow!(
                        "ContactCard/get returned neither the requested card {id} nor an explicit notFound"
                    ));
                };
                match list
                    .iter()
                    .find(|card| card.get("id").and_then(|v| v.as_str()) == Some(id))
                {
                    Some(card) => return Ok(Some(card.clone())),
                    None => {
                        return Err(anyhow!(
                            "ContactCard/get did not return the requested card {id} or an explicit notFound"
                        ));
                    }
                }
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for ContactCard/get"
        ))
    }

    /// Create a new contact card via ContactCard/set.
    ///
    /// `card` is the JSCard JSON (with `addressBookIds` set by the caller).
    /// Returns the new contact id and the ETag if returned.
    pub async fn create_contact_card(
        &self,
        username: &str,
        password: &SecretString,
        card: &Value,
    ) -> Result<(String, Option<String>, Option<String>)> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get(JMAP_CONTACTS_CAPABILITY)
            .ok_or_else(|| anyhow!("No primary contacts account found in JMAP session"))?;

        let method_calls = vec![(
            "ContactCard/set",
            json!({
                "accountId": account_id,
                "create": { "c0": card },
            }),
            "cs0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CONTACTS_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "ContactCard/set" {
                if let Some(not_created) = data.get("notCreated")
                    && let Some(err) = not_created.get("c0")
                {
                    return Err(anyhow!("ContactCard/set create failed: {}", err));
                }
                if let Some(created) = data.get("created")
                    && let Some(c0) = created.get("c0")
                {
                    let id = c0
                        .get("id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow!("ContactCard/set returned no id"))?
                        .to_string();
                    let etag = c0
                        .get("@etag")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim_matches('"').to_string());
                    // The collection state AFTER this create. A rollback that
                    // pins it as `ifInState` can never destroy a card that
                    // changed since (RFC 8620 §5.3).
                    let new_state = data
                        .get("newState")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    return Ok((id, etag, new_state));
                }
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for ContactCard/set (create)"
        ))
    }

    /// Update an existing contact card via ContactCard/set (full-field patch
    /// with null-outs for removed properties handled by the caller).
    pub async fn update_contact_card(
        &self,
        username: &str,
        password: &SecretString,
        id: &str,
        patch: &Value,
    ) -> Result<Option<String>> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get(JMAP_CONTACTS_CAPABILITY)
            .ok_or_else(|| anyhow!("No primary contacts account found in JMAP session"))?;

        let method_calls = vec![(
            "ContactCard/set",
            json!({
                "accountId": account_id,
                "update": { id: patch },
            }),
            "cs0",
        )];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CONTACTS_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "ContactCard/set" {
                if let Some(not_updated) = data.get("notUpdated")
                    && let Some(err) = not_updated.get(id)
                {
                    return Err(anyhow!("ContactCard/set update failed for {}: {}", id, err));
                }
                if let Some(updated) = data.get("updated")
                    && updated.get(id).is_some()
                {
                    // The updated map entry may be null when no properties
                    // changed; success is established by the key being present.
                    let etag = updated
                        .get(id)
                        .and_then(|u| u.get("@etag"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim_matches('"').to_string());
                    return Ok(etag);
                }
                // An id in neither `updated` nor `notUpdated` means the server
                // never processed our update: report failure so the caller can
                // fall back instead of persisting an unconfirmed state.
                return Err(anyhow!(
                    "ContactCard/set: id {} absent from both updated and notUpdated",
                    id
                ));
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for ContactCard/set (update)"
        ))
    }

    /// Destroy one `ContactCard` (RFC 9610 §3 `ContactCard/set`) and report a
    /// typed [`ContactCardDestroyOutcome`] so a caller can tell an already-absent
    /// card (RFC 8620 §5.3 `notFound` SetError — the desired end state) from a
    /// refusal or an ambiguous result.
    pub async fn destroy_contact_card_outcome(
        &self,
        username: &str,
        password: &SecretString,
        id: &str,
        if_in_state: Option<&str>,
    ) -> Result<ContactCardDestroyOutcome> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let account_id = session
            .primary_accounts
            .get(JMAP_CONTACTS_CAPABILITY)
            .ok_or_else(|| anyhow!("No primary contacts account found in JMAP session"))?;

        let mut set_args = json!({
            "accountId": account_id,
            "destroy": [id],
        });
        // RFC 8620 §5.3: `ifInState` makes the destroy conditional on the
        // collection state, so a card (or sibling) changed since the caller
        // observed `if_in_state` is never destroyed on stale information.
        if let Some(state) = if_in_state {
            set_args["ifInState"] = json!(state);
        }
        let method_calls = vec![("ContactCard/set", set_args, "cs0")];

        let response = self
            .api_call(
                api_url,
                &["urn:ietf:params:jmap:core", JMAP_CONTACTS_CAPABILITY],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "error" {
                // RFC 8620 §5.3: a failed `ifInState` check answers
                // `stateMismatch` and applies NOTHING.
                if data.get("type").and_then(|v| v.as_str()) == Some("stateMismatch") {
                    return Ok(ContactCardDestroyOutcome::Changed);
                }
                continue;
            }
            if method == "ContactCard/set" {
                if let Some(err) = data.get("notDestroyed").and_then(|d| d.get(id)) {
                    // RFC 8620 §5.3: a `notFound` SetError means the id is
                    // already absent — the destroy's desired end state.
                    let kind = err.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if kind == "notFound" {
                        return Ok(ContactCardDestroyOutcome::AlreadyGone);
                    }
                    return Ok(ContactCardDestroyOutcome::Refused);
                }
                // Success only if the id is confirmed in `destroyed`.
                if data
                    .get("destroyed")
                    .and_then(|d| d.as_array())
                    .map(|list| list.iter().any(|v| v.as_str() == Some(id)))
                    .unwrap_or(false)
                {
                    return Ok(ContactCardDestroyOutcome::Destroyed);
                }
                // Absent from both arrays: the outcome is ambiguous, so the card
                // may still exist — never report it as gone.
                return Ok(ContactCardDestroyOutcome::Refused);
            }
        }

        Err(anyhow!(
            "Unexpected JMAP response structure for ContactCard/set (destroy)"
        ))
    }

    /// Destroy a contact card, reporting success when the card is known to be
    /// gone (`Destroyed` or already `notFound`). Callers that need to
    /// distinguish the two use [`JmapClient::destroy_contact_card_outcome`].
    pub async fn destroy_contact_card(
        &self,
        username: &str,
        password: &SecretString,
        id: &str,
    ) -> Result<()> {
        match self
            .destroy_contact_card_outcome(username, password, id, None)
            .await?
        {
            ContactCardDestroyOutcome::Destroyed | ContactCardDestroyOutcome::AlreadyGone => Ok(()),
            ContactCardDestroyOutcome::Refused => Err(anyhow!(
                "ContactCard/set destroy refused for {}: the card may still exist",
                id
            )),
            // Only reachable with an `ifInState` guard, which this helper
            // never passes; treat it as "not destroyed" so a caller cannot
            // mistake it for success.
            ContactCardDestroyOutcome::Changed => Err(anyhow!(
                "ContactCard/set destroy of {} was skipped: the collection state changed",
                id
            )),
        }
    }

    /// Resolve the Principal `id` for `account_id` (the caller's own
    /// mailbox account) via `Principal/query` filtered on `accountIds`, so
    /// `Principal/getAvailability` can be called with the draft-ietf-jmap-
    /// calendars §2.2 argument shape (`id`, not the account id). Falls back
    /// to `account_id` itself when the query cannot be used — for a caller
    /// authenticated as the principal owner the account id and principal id
    /// denote the same account on Stalwart, and `get_availability`'s callers
    /// already treat any unusable payload as "fall back", so the fallback can
    /// only lose the fast path, never correctness.
    pub async fn get_principal_id(
        &self,
        account_id: &str,
        username: &str,
        password: &SecretString,
    ) -> String {
        let Ok(session) = self.get_session(username, password).await else {
            return account_id.to_string();
        };
        let api_url = &session.api_url;

        let method_calls = vec![(
            "Principal/query",
            json!({
                "accountId": account_id,
                "filter": {
                    "accountIds": [account_id],
                },
            }),
            "pq0",
        )];

        let Ok(response) = self
            .api_call(
                api_url,
                &[
                    "urn:ietf:params:jmap:core",
                    "urn:ietf:params:jmap:principals",
                    JMAP_CAL_AVAILABILITY_CAPABILITY,
                ],
                method_calls,
                username,
                password,
            )
            .await
        else {
            return account_id.to_string();
        };

        for (method, data, _) in response.method_responses {
            if method == "Principal/query"
                && let Some(id) = data
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .and_then(|ids| ids.first())
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            {
                return id.to_string();
            }
        }
        account_id.to_string()
    }

    /// Get free-busy availability via Principal/getAvailability
    /// (draft-ietf-jmap-calendars §2.2).
    ///
    /// Replaces CalDAV `get_freebusy` (REPORT free-busy-query).
    /// Returns the raw JSON response (`{"list": [...]}`) for the caller to
    /// parse. `account_id` is the calendars account; the Principal `id` is
    /// resolved from it via [`Self::get_principal_id`], because draft §2.2
    /// takes `id` (the Principal), `utcStart`, `utcEnd` — not `principalIds`
    /// / `duration` — and returns `list` entries with `utcStart`, `utcEnd`,
    /// and `busyStatus`.
    pub async fn get_availability(
        &self,
        account_id: &str,
        start: &str,
        end: &str,
        username: &str,
        password: &SecretString,
    ) -> Result<Value> {
        let session = self.get_session(username, password).await?;
        let api_url = &session.api_url;
        let principal_id = self.get_principal_id(account_id, username, password).await;

        let method_calls = vec![(
            "Principal/getAvailability",
            json!({
                "accountId": account_id,
                "id": principal_id,
                "utcStart": start,
                "utcEnd": end,
                "showDetails": true,
            }),
            "pa0",
        )];

        let response = self
            .api_call(
                api_url,
                &[
                    "urn:ietf:params:jmap:core",
                    JMAP_CAL_AVAILABILITY_CAPABILITY,
                ],
                method_calls,
                username,
                password,
            )
            .await?;

        for (method, data, _) in response.method_responses {
            if method == "Principal/getAvailability" {
                return Ok(data);
            }
        }

        Err(anyhow!("Principal/getAvailability returned no data"))
    }

    /// Render a draft-ietf-jmap-calendars §2.2 `Principal/getAvailability`
    /// result (`{"list": [...]}` of `{utcStart, utcEnd, busyStatus, event?}`
    /// BusyPeriods) into the gateway's merged free/busy string (`0`/`1`/`2`/`3`
    /// per `safe_interval`-minute slot, worst-wins) plus the detailed-event XML
    /// rows (EWS `<t:CalendarEvent>` shape, with a `<t:CalendarEventDetails>`
    /// child when the period carries a JSCalendar `event` object — the
    /// `showDetails: true` request). The legacy `availability[].busy[]`
    /// (non-standard) payload is also accepted so an older backend shape still
    /// renders instead of silently falling back.
    ///
    /// Returns `None` when no usable busy period exists, so the caller falls
    /// back to the calendar-event query / CalDAV paths rather than publishing
    /// a fabricated all-free view; also `None` for a non-positive
    /// `safe_interval`.
    ///
    /// Merged-slot mapping (draft `busyStatus` → EWS digits): `confirmed`
    /// and the default `unavailable` → `2` (Busy), `tentative` → `1`, `free`
    /// (legacy `type` only) → `0`, and legacy `type` `oof` → `3`; any other
    /// legacy `type` value → `2`. Per the draft, `unavailable` is the default
    /// when `busyStatus` is omitted.
    pub fn availability_to_merged_freebusy(
        data: &Value,
        start: chrono::DateTime<chrono::Utc>,
        end: chrono::DateTime<chrono::Utc>,
        safe_interval: i64,
    ) -> Option<(String, String)> {
        if safe_interval <= 0 {
            return None;
        }
        let slot_count = (((end - start).num_seconds().max(0) + (safe_interval * 60 - 1))
            / (safe_interval * 60)) as usize;
        if slot_count == 0 {
            return None;
        }
        // Collect (block, busy status) tuples from both wire shapes.
        let mut blocks: Vec<(&Value, &str, bool)> = Vec::new();
        for period in data
            .get("list")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            blocks.push((
                period,
                period
                    .get("busyStatus")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
                true,
            ));
        }
        for principal in data
            .get("availability")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            if let Some(busy) = principal.get("busy").and_then(|v| v.as_array()) {
                for block in busy {
                    blocks.push((
                        block,
                        block.get("type").and_then(|v| v.as_str()).unwrap_or(""),
                        false,
                    ));
                }
            }
        }
        let mut merged = vec!['0'; slot_count];
        let mut events_xml = String::new();
        let mut saw_usable_block = false;
        for (block, status, from_draft) in blocks {
            let Some(block_start) = block
                .get("utcStart")
                .or_else(|| block.get("start"))
                .and_then(|v| v.as_str())
                .and_then(crate::calendar::parse_datetime)
            else {
                continue;
            };
            let Some(block_end) = block
                .get("utcEnd")
                .or_else(|| block.get("end"))
                .and_then(|v| v.as_str())
                .and_then(crate::calendar::parse_datetime)
            else {
                continue;
            };
            if block_end <= block_start {
                continue;
            }
            // `free` exists only in the legacy `type` field; the draft
            // `busyStatus` set is confirmed/tentative/unavailable, with
            // `unavailable` the default when omitted (→ Busy).
            let sd = match status {
                "tentative" => '1',
                "oof" => '3',
                "free" if !from_draft => '0',
                _ => '2',
            };
            saw_usable_block = true;
            for (i, slot) in merged.iter_mut().enumerate() {
                let ss = start + chrono::Duration::minutes((i as i64) * safe_interval);
                let se = ss + chrono::Duration::minutes(safe_interval);
                if block_start < se && block_end > ss && sd > *slot {
                    *slot = sd;
                }
            }
            let busy_type = match sd {
                '0' => "Free",
                '1' => "Tentative",
                '3' => "OOF",
                _ => "Busy",
            };
            let details_xml = block
                .get("event")
                .and_then(crate::jscalendar::jscalendar_event_to_ics)
                .and_then(|ics| crate::calendar::parse_ics_event(&ics))
                .map(|item| {
                    format!(
                        "<t:CalendarEventDetails><t:Subject>{}</t:Subject><t:Location>{}</t:Location><t:IsMeeting>{}</t:IsMeeting><t:IsRecurring>{}</t:IsRecurring><t:IsException>false</t:IsException><t:IsReminderSet>{}</t:IsReminderSet><t:IsPrivate>{}</t:IsPrivate></t:CalendarEventDetails>",
                        crate::util::xml_escape(&item.subject),
                        crate::util::xml_escape(&item.location),
                        if item.attendees.is_empty() { "false" } else { "true" },
                        if item.rrule.is_some() { "true" } else { "false" },
                        if item.reminder.is_some() { "true" } else { "false" },
                        if item.sensitivity.map(|v| v >= 2).unwrap_or(false) { "true" } else { "false" },
                    )
                })
                .unwrap_or_default();
            let _ = write!(
                events_xml,
                "<t:CalendarEvent><t:StartTime>{}</t:StartTime><t:EndTime>{}</t:EndTime><t:BusyType>{}</t:BusyType>{}</t:CalendarEvent>",
                crate::util::format_ews_datetime(&block_start),
                crate::util::format_ews_datetime(&block_end),
                busy_type,
                details_xml
            );
        }
        if !saw_usable_block {
            return None;
        }
        Some((merged.into_iter().collect(), events_xml))
    }
}

/// Pure parser: extract `updated` / `notUpdated` / method-level `error` from
/// the Email/set method responses into an [`EmailSetOutcome`]. Pure (no I/O)
/// so unit tests exercise the rejection-handling without a live server or
/// mock — invoked by [`JmapClient::update_email_checked`]. (qodo #3/#5,
/// cubic #23.)
pub fn parse_email_set_outcome(
    method_responses: Vec<(String, serde_json::Value, String)>,
) -> EmailSetOutcome {
    let mut out = EmailSetOutcome::default();
    for (method, data, _) in method_responses {
        if method != "Email/set" {
            continue;
        }
        if let Some(updated) = data.get("updated").and_then(|v| v.as_object()) {
            // RFC 8621 §5.3: `updated` is a map of id -> (optional) null.
            out.updated = updated.keys().cloned().collect();
        } else if let Some(arr) = data.get("updated").and_then(|v| v.as_array()) {
            // Defensive: a few servers echo the requested ids as an array.
            out.updated = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if let Some(nu) = data.get("notUpdated")
            && !nu.is_null()
            && let Some(obj) = nu.as_object()
        {
            for (id, err) in obj {
                let desc = err
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                out.not_updated.push((id.clone(), desc));
            }
        }
        if let Some(err) = data.get("error")
            && !err.is_null()
        {
            let desc = err
                .get("description")
                .and_then(|v| v.as_str())
                .or_else(|| err.as_str())
                .unwrap_or("Email/set method rejected")
                .to_string();
            out.method_error_type = err
                .get("type")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            out.method_error = Some(desc);
        }
    }
    out
}

/// Build the JMAP `Email/set` `update` patch for a mailbox *move*, keyed by
/// email id (NOT by response order). For each requested id present in
/// `current` it nulls every existing `mailboxIds/<old>` and sets
/// `mailboxIds/<target>=true`; ids missing from `current` are silently
/// skipped (the caller reports partial completion).
///
/// This is a pure helper extracted from `move_emails` so the
/// partial/reorder-safe semantics — fixing the `zip`-mis-association bug
/// flagged in PR #1825 — are unit-testable without a live JMAP server.
/// RFC 8621 §4.5 mailboxIds patch:
///   `{ id: { "mailboxIds/<oldid>": null, "mailboxIds/<newid>": true } }`
fn build_move_update_patch(
    email_ids: &[String],
    current: &std::collections::HashMap<String, Vec<String>>,
    target_mailbox_id: &str,
) -> serde_json::Map<String, Value> {
    let mut update = serde_json::Map::new();
    for eid in email_ids {
        let Some(mids) = current.get(eid) else {
            continue;
        };
        let mut patch = serde_json::Map::new();
        for old in mids {
            patch.insert(format!("mailboxIds/{old}"), json!(null));
        }
        patch.insert(format!("mailboxIds/{target_mailbox_id}"), json!(true));
        update.insert(eid.clone(), Value::Object(patch));
    }
    update
}

/// Build one `Email/import` entry for a copy: the source message's raw
/// `blobId`, the destination `mailboxIds`, and the source's `keywords` /
/// `receivedAt` when present (RFC 8621 §4.8 `EmailImport`).
///
/// A source row without a usable `blobId` is an error: importing without it
/// would either create an empty message or be rejected by the server, and
/// silently returning the SOURCE id instead (the previous membership-edit
/// behavior) reports a copy the client never received.
fn copy_import_entry(source: &Value, mailbox_ids: Value) -> Result<Value> {
    let blob_id = source
        .get("blobId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Email copy source has no blobId"))?;
    let mut entry = serde_json::Map::new();
    entry.insert("blobId".to_string(), json!(blob_id));
    entry.insert("mailboxIds".to_string(), mailbox_ids);
    if let Some(keywords) = source.get("keywords").and_then(|v| v.as_object())
        && !keywords.is_empty()
    {
        entry.insert("keywords".to_string(), Value::Object(keywords.clone()));
    }
    if let Some(received_at) = source.get("receivedAt").and_then(|v| v.as_str())
        && !received_at.is_empty()
    {
        entry.insert("receivedAt".to_string(), json!(received_at));
    }
    Ok(Value::Object(entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn test_derive_from_caldav_basic() {
        let result = JmapClient::derive_from_caldav("http://stalwart:8080/dav");
        assert_eq!(result, "http://stalwart:8080/jmap");
    }

    #[test]
    fn test_derive_from_caldav_with_trailing_slash() {
        let result = JmapClient::derive_from_caldav("http://stalwart:8080/dav/");
        assert_eq!(result, "http://stalwart:8080/jmap");
    }

    #[test]
    fn test_derive_from_caldav_no_dav_suffix() {
        let result = JmapClient::derive_from_caldav("http://stalwart:8080/api");
        assert_eq!(result, "http://stalwart:8080/api/jmap");
    }

    #[test]
    fn test_jmap_client_new_strips_trailing_slash() {
        let client = JmapClient::new("http://stalwart:8080/jmap/").unwrap();
        assert_eq!(client.base_url, "http://stalwart:8080/jmap");
    }

    #[test]
    fn test_basic_auth_header_format() {
        let auth =
            JmapClient::basic_auth_header("user@example.com", &SecretString::from("pass123"));
        assert!(auth.starts_with("Basic "));
        // Base64 of "user@example.com:pass123"
        let expected_b64 =
            base64::engine::general_purpose::STANDARD.encode("user@example.com:pass123");
        assert_eq!(auth, format!("Basic {}", expected_b64));
    }

    #[test]
    fn test_jmap_cal_capability_urn() {
        assert_eq!(JMAP_CAL_CAPABILITY, "urn:ietf:params:jmap:calendars");
    }

    #[test]
    fn test_jmap_cal_availability_capability_urn() {
        assert_eq!(
            JMAP_CAL_AVAILABILITY_CAPABILITY,
            "urn:ietf:params:jmap:principals:availability"
        );
    }

    #[test]
    fn availability_to_merged_freebusy_renders_busy_slots() {
        // AUDIT3 #14: a Principal/getAvailability payload must render the
        // same merged string the calendar-event path renders — worst-wins
        // per slot, with the busy block's type mapped onto the slot digit.
        use chrono::TimeZone as _;
        let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 11, 0, 0).unwrap();
        let data = json!({
            "availability": [{
                "id": "p1",
                "busy": [
                    {"start": "2026-01-05T09:30:00", "end": "2026-01-05T10:30:00", "type": "busy"},
                    {"start": "2026-01-05T10:00:00", "end": "2026-01-05T10:15:00", "type": "tentative"}
                ]
            }]
        });
        let (merged, events_xml) =
            JmapClient::availability_to_merged_freebusy(&data, start, end, 30).unwrap();
        // 4 slots (09:00, 09:30, 10:00, 10:30): 09:00 free, 09:30 busy,
        // 10:00 busy (busy beats tentative), 10:30 free (busy ends 10:30).
        assert_eq!(merged, "0220");
        assert!(events_xml.contains("<t:BusyType>Busy</t:BusyType>"));
        assert!(events_xml.contains("<t:BusyType>Tentative</t:BusyType>"));
        assert!(events_xml.contains("2026-01-05T09:30:00Z"));
    }

    #[test]
    fn availability_to_merged_freebusy_empty_payload_is_none() {
        // No availability array (or an empty one) must yield None so the
        // caller falls back instead of publishing an all-free view.
        use chrono::TimeZone as _;
        let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
        assert!(JmapClient::availability_to_merged_freebusy(&json!({}), start, end, 30).is_none());
        assert!(
            JmapClient::availability_to_merged_freebusy(
                &json!({"availability": []}),
                start,
                end,
                30
            )
            .is_none()
        );
        assert!(
            JmapClient::availability_to_merged_freebusy(
                &json!({"availability": [{"id": "p1"}]}),
                start,
                end,
                30
            )
            .is_none()
        );
    }

    #[test]
    fn availability_to_merged_freebusy_standard_list_payload() {
        // draft-ietf-jmap-calendars §2.2: `{"list": [...]}` of
        // `{utcStart, utcEnd, busyStatus, event?}` BusyPeriods is what a
        // conforming server returns, and showDetails periods must render
        // <t:CalendarEventDetails> for DetailedMerged views.
        use chrono::TimeZone as _;
        let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 11, 0, 0).unwrap();
        let data = json!({
            "list": [
                {
                    "utcStart": "2026-01-05T09:30:00Z",
                    "utcEnd": "2026-01-05T10:30:00Z",
                    "busyStatus": "confirmed",
                    "event": {
                        "@type": "Event",
                        "uid": "avail-1",
                        "title": "Focus Time",
                        "start": "2026-01-05T09:30:00",
                        "duration": "PT1H",
                        "locations": { "l1": { "@type": "Location", "name": "Room 9" } },
                        "iCalendar": {
                            "convertedProperties": { "duration": { "name": "dtend" } },
                            "name": "vevent"
                        }
                    }
                },
                {
                    "utcStart": "2026-01-05T10:00:00Z",
                    "utcEnd": "2026-01-05T10:15:00Z",
                    "busyStatus": "tentative"
                }
            ]
        });
        let (merged, events_xml) =
            JmapClient::availability_to_merged_freebusy(&data, start, end, 30).unwrap();
        assert_eq!(merged, "0220");
        assert!(events_xml.contains("<t:BusyType>Busy</t:BusyType>"));
        assert!(events_xml.contains("<t:BusyType>Tentative</t:BusyType>"));
        assert!(events_xml.contains("2026-01-05T09:30:00Z"));
        // The confirmed period carries an event: DetailedMerged keeps the
        // subject/location rendered through the JSCalendar→ICS chain.
        assert!(events_xml.contains("<t:Subject>Focus Time</t:Subject>"));
        assert!(events_xml.contains("<t:Location>Room 9</t:Location>"));
        // The tentative period carries none — no details element for it.
        assert_eq!(
            events_xml.matches("<t:CalendarEventDetails>").count(),
            1,
            "only the event-carrying period renders details: {events_xml}"
        );
    }

    #[test]
    fn availability_to_merged_freebusy_unparseable_blocks_is_none() {
        // A payload whose only periods are unparseable (or end <= start)
        // must yield None so the caller falls back, never an all-free string.
        use chrono::TimeZone as _;
        let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
        assert!(
            JmapClient::availability_to_merged_freebusy(
                &json!({"list": [{"utcStart": "bogus", "utcEnd": "2026-01-05T10:00:00Z", "busyStatus": "confirmed"}]}),
                start,
                end,
                30
            )
            .is_none()
        );
        assert!(
            JmapClient::availability_to_merged_freebusy(
                &json!({"list": [{"utcStart": "2026-01-05T10:00:00Z", "utcEnd": "2026-01-05T09:00:00Z", "busyStatus": "confirmed"}]}),
                start,
                end,
                30
            )
            .is_none()
        );
        assert!(
            JmapClient::availability_to_merged_freebusy(
                &json!({"availability": [{"busy": [{"start": "bogus", "end": "bogus"}]}]}),
                start,
                end,
                30
            )
            .is_none()
        );
    }

    #[test]
    fn availability_to_merged_freebusy_rejects_nonpositive_interval() {
        use chrono::TimeZone as _;
        let start = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let end = chrono::Utc.with_ymd_and_hms(2026, 1, 5, 10, 0, 0).unwrap();
        let data = json!({
            "list": [{"utcStart": "2026-01-05T09:00:00Z", "utcEnd": "2026-01-05T10:00:00Z", "busyStatus": "confirmed"}]
        });
        assert!(JmapClient::availability_to_merged_freebusy(&data, start, end, 0).is_none());
        assert!(JmapClient::availability_to_merged_freebusy(&data, start, end, -5).is_none());
    }

    #[test]
    fn test_jmap_calendar_deserialization() {
        let cal_json = json!({
            "id": "cal-abc123",
            "name": "Personal",
            "color": "#FF0000",
            "description": "My calendar",
            "sortOrder": 1,
            "isSubscribed": true,
            "isVisible": true,
            "timeZone": "America/New_York"
        });
        let cal: JmapCalendar = serde_json::from_value(cal_json).unwrap();
        assert_eq!(cal.id.as_deref(), Some("cal-abc123"));
        assert_eq!(cal.name.as_deref(), Some("Personal"));
        assert_eq!(cal.color.as_deref(), Some("#FF0000"));
        assert!(cal.is_subscribed.unwrap());
        assert_eq!(cal.sort_order.unwrap(), 1);
    }

    #[test]
    fn test_jmap_calendar_event_deserialization() {
        let event_json = json!({
            "id": "evt-xyz789",
            "uid": "19970901T130000Z-123401@example.com",
            "title": "Team Meeting",
            "iCalendar": "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:19970901T130000Z-123401@example.com\r\nSUMMARY:Team Meeting\r\nEND:VEVENT\r\nEND:VCALENDAR",
            "isAllDay": false,
            "calendarIds": {"cal-abc123": true}
        });
        let event: JmapCalendarEvent = serde_json::from_value(event_json).unwrap();
        assert_eq!(event.id.as_deref(), Some("evt-xyz789"));
        assert_eq!(
            event.uid.as_deref(),
            Some("19970901T130000Z-123401@example.com")
        );
        assert_eq!(event.title.as_deref(), Some("Team Meeting"));
        assert!(event.i_calendar.is_some());
        assert!(!event.is_all_day.unwrap());
    }

    #[test]
    fn test_jmap_calendar_event_minimal() {
        // Minimal event with just id — all other fields should default to None
        let event_json = json!({"id": "evt-minimal"});
        let event: JmapCalendarEvent = serde_json::from_value(event_json).unwrap();
        assert_eq!(event.id.as_deref(), Some("evt-minimal"));
        assert!(event.uid.is_none());
        assert!(event.title.is_none());
        assert!(event.i_calendar.is_none());
        assert!(event.calendar_ids.is_none());
    }

    #[test]
    fn test_parse_calendar_event_list_skips_unparseable_element() {
        // Stalwart returns `iCalendar` as a JSCalendar object. The old
        // whole-list `from_value` failed on the first such element and
        // yielded ZERO events; per-element parsing must keep the rest.
        let data = json!({
            "list": [
                {
                    "id": "e1",
                    "uid": "u1",
                    "title": "Good",
                    "start": "2026-01-05T09:00:00",
                    "timeZone": "Etc/UTC",
                    "duration": "PT1H",
                    "iCalendar": {"convertedProperties": {}, "name": "vevent"}
                },
                {
                    // Not an object: cannot deserialize into an event.
                    "id": 12345
                },
                {
                    "id": "e3",
                    "uid": "u3",
                    "title": "Also Good",
                    "start": "2026-01-06T09:00:00",
                    "timeZone": "Etc/UTC",
                    "duration": "PT1H",
                    "iCalendar": {"name": "vevent"}
                }
            ]
        });
        let (events, unparseable) = parse_calendar_event_list(&data);
        assert_eq!(events.len(), 2, "one bad element must not drop the list");
        assert_eq!(unparseable, 1, "the skipped element must be counted");
        assert_eq!(events[0].id.as_deref(), Some("e1"));
        assert_eq!(events[1].id.as_deref(), Some("e3"));
        // Each parsed event retains its raw object for iCalendar rebuild.
        assert!(events[0].raw.is_some());
        assert!(events[1].raw.is_some());
    }

    #[test]
    fn test_calendar_event_to_ics_reconstructs_from_stalwart_object() {
        let event_json = json!({
            "id": "e1",
            "uid": "u-1",
            "title": "Team Sync",
            "start": "2026-01-05T09:00:00",
            "timeZone": "Europe/Berlin",
            "duration": "PT1H",
            "iCalendar": {
                "convertedProperties": { "duration": { "name": "dtend" } },
                "name": "vevent"
            }
        });
        let mut event: JmapCalendarEvent = serde_json::from_value(event_json.clone()).unwrap();
        // `raw` is populated by the client; mirror that here.
        event.raw = Some(event_json);
        let ics = event.to_ics().expect("reconstructed ICS");
        assert!(ics.contains("BEGIN:VEVENT"), "{ics}");
        assert!(ics.contains("UID:u-1"), "{ics}");
        assert!(ics.contains("SUMMARY:Team Sync"), "{ics}");
        assert!(
            ics.contains("DTSTART;TZID=Europe/Berlin:20260105T090000"),
            "{ics}"
        );
        assert!(
            ics.contains("DTEND;TZID=Europe/Berlin:20260105T100000"),
            "{ics}"
        );
        // The JSCalendar object must never leak through as an ICS string.
        assert!(!ics.contains("convertedProperties"), "{ics}");
    }

    #[test]
    fn test_calendar_event_to_ics_none_without_raw() {
        let event = JmapCalendarEvent {
            id: Some("e1".to_string()),
            i_calendar: Some(json!({"name": "vevent"})),
            ..Default::default()
        };
        assert!(event.to_ics().is_none());
    }

    #[test]
    fn test_jmap_session_calendar_capability_detection() {
        let session_json = json!({
            "username": "test@example.com",
            "apiUrl": "https://stalwart.example.com/jmap/api/",
            "downloadUrl": "https://stalwart.example.com/jmap/download/{blobId}",
            "uploadUrl": "https://stalwart.example.com/jmap/upload/{accountId}",
            "eventSourceUrl": "https://stalwart.example.com/jmap/eventsource",
            "state": "state-1",
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "acct-mail-123",
                "urn:ietf:params:jmap:calendars": "acct-cal-456"
            },
            "capabilities": {
                "urn:ietf:params:jmap:core": {},
                "urn:ietf:params:jmap:mail": {},
                "urn:ietf:params:jmap:calendars": {},
                "urn:ietf:params:jmap:submission": {}
            },
            "accounts": {}
        });
        let session: JmapSession = serde_json::from_value(session_json).unwrap();
        assert!(session.capabilities.contains_key(JMAP_CAL_CAPABILITY));
        assert_eq!(
            session.primary_accounts.get(JMAP_CAL_CAPABILITY),
            Some(&"acct-cal-456".to_string())
        );
    }

    #[test]
    fn test_jmap_session_no_calendar_capability() {
        let session_json = json!({
            "username": "test@example.com",
            "apiUrl": "https://stalwart.example.com/jmap/api/",
            "downloadUrl": "https://stalwart.example.com/jmap/download/{blobId}",
            "uploadUrl": "https://stalwart.example.com/jmap/upload/{accountId}",
            "eventSourceUrl": "https://stalwart.example.com/jmap/eventsource",
            "state": "state-1",
            "primaryAccounts": {
                "urn:ietf:params:jmap:mail": "acct-mail-123"
            },
            "capabilities": {
                "urn:ietf:params:jmap:core": {},
                "urn:ietf:params:jmap:mail": {}
            },
            "accounts": {}
        });
        let session: JmapSession = serde_json::from_value(session_json).unwrap();
        assert!(!session.capabilities.contains_key(JMAP_CAL_CAPABILITY));
        assert!(!session.primary_accounts.contains_key(JMAP_CAL_CAPABILITY));
    }

    #[test]
    fn test_calendar_capability_report_full_stalwart_details() {
        // Stalwart v1.1.0 advertises the full draft-ietf-jmap-calendars
        // §1.5.1 capability object.
        let details = json!({
            "maxCalendarsPerEvent": 1,
            "minDateTime": "0000-01-01T00:00:00Z",
            "maxDateTime": "9999-12-31T23:59:59Z",
            "maxExpandedQueryDuration": "P36500D",
            "maxParticipantsPerEvent": 500,
            "mayCreateCalendar": true
        });
        let mut report = CalendarCapabilityReport {
            capability_present: true,
            calendar_get_ok: true,
            calendar_event_query_ok: true,
            structured_recurrence_ok: true,
            ics_round_trip_ok: true,
            ..Default::default()
        };
        report.extract_capability_details(&details);
        assert_eq!(report.max_calendars_per_event, Some(1));
        assert_eq!(
            report.min_date_time.as_deref(),
            Some("0000-01-01T00:00:00Z")
        );
        assert_eq!(
            report.max_date_time.as_deref(),
            Some("9999-12-31T23:59:59Z")
        );
        assert_eq!(
            report.max_expanded_query_duration.as_deref(),
            Some("P36500D")
        );
        assert_eq!(report.max_participants_per_event, Some(500));
        assert_eq!(report.may_create_calendar, Some(true));
        assert!(report.issues.is_empty());
        assert!(report.is_healthy());
    }

    #[test]
    fn test_calendar_capability_report_flags_may_create_calendar_false() {
        let details = json!({"mayCreateCalendar": false});
        let mut report = CalendarCapabilityReport::default();
        report.extract_capability_details(&details);
        assert_eq!(report.may_create_calendar, Some(false));
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.contains("mayCreateCalendar"))
        );
    }

    #[test]
    fn test_calendar_capability_report_flags_wrong_types() {
        let details = json!({
            "maxCalendarsPerEvent": "one",
            "minDateTime": 42,
            "mayCreateCalendar": "yes"
        });
        let mut report = CalendarCapabilityReport::default();
        report.extract_capability_details(&details);
        // Only the three wrong-TYPE fields are fatal issues; the absent
        // metadata fields are non-fatal warnings (Stalwart advertises `{}`).
        assert_eq!(report.issues.len(), 3);
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.contains("maxCalendarsPerEvent") && !i.contains("missing"))
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.contains("minDateTime") && !i.contains("missing"))
        );
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.contains("mayCreateCalendar") && !i.contains("missing"))
        );
        // The three absent fields are warnings, not issues.
        assert_eq!(report.warnings.len(), 3);
        assert!(report.warnings.iter().any(|i| i.contains("maxDateTime")));
        assert!(
            report
                .warnings
                .iter()
                .any(|i| i.contains("maxExpandedQueryDuration"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|i| i.contains("maxParticipantsPerEvent"))
        );
    }

    #[test]
    fn test_calendar_capability_report_empty_object_is_healthy_with_warnings() {
        // Stalwart v1.1.0 advertises `urn:ietf:params:jmap:calendars` as `{}`
        // and works correctly; an empty capability object must not fail the
        // functional health check — the gaps are surfaced as warnings.
        let mut report = CalendarCapabilityReport {
            capability_present: true,
            calendar_get_ok: true,
            calendar_event_query_ok: true,
            structured_recurrence_ok: true,
            ics_round_trip_ok: true,
            ..Default::default()
        };
        report.extract_capability_details(&json!({}));
        assert!(report.issues.is_empty(), "issues: {:?}", report.issues);
        assert_eq!(report.warnings.len(), 6);
        assert!(report.is_healthy());
    }

    #[test]
    fn test_calendar_capability_report_accepts_null_max_limits() {
        // The §1.5.1 max*PerEvent limits may be explicit null ("no limit").
        let details = json!({
            "maxCalendarsPerEvent": null,
            "minDateTime": "0000-01-01T00:00:00Z",
            "maxDateTime": "9999-12-31T23:59:59Z",
            "maxExpandedQueryDuration": "P36500D",
            "maxParticipantsPerEvent": null,
            "mayCreateCalendar": true
        });
        let mut report = CalendarCapabilityReport {
            capability_present: true,
            calendar_get_ok: true,
            calendar_event_query_ok: true,
            structured_recurrence_ok: true,
            ics_round_trip_ok: true,
            ..Default::default()
        };
        report.extract_capability_details(&details);
        assert_eq!(report.max_calendars_per_event, None);
        assert_eq!(report.max_participants_per_event, None);
        assert!(report.issues.is_empty(), "issues: {:?}", report.issues);
        assert!(report.is_healthy());
    }

    #[test]
    fn test_calendar_capability_report_non_object_details() {
        let mut report = CalendarCapabilityReport::default();
        report.extract_capability_details(&json!(null));
        assert_eq!(report.issues.len(), 1);
        assert!(report.issues[0].contains("not a JSON object"));
    }

    #[test]
    fn test_calendar_capability_report_is_healthy() {
        let mut report = CalendarCapabilityReport::default();
        assert!(!report.is_healthy());
        report.capability_present = true;
        report.calendar_get_ok = true;
        report.calendar_event_query_ok = true;
        assert!(!report.is_healthy());
        report.structured_recurrence_ok = true;
        assert!(!report.is_healthy());
        report.ics_round_trip_ok = true;
        // The functional probes are what determine health: an empty capability
        // object (Stalwart v1.1.0) is healthy as long as the probes pass.
        assert!(report.is_healthy());
        report.extract_capability_details(&json!({
            "maxCalendarsPerEvent": 1,
            "minDateTime": "0000-01-01T00:00:00Z",
            "maxDateTime": "9999-12-31T23:59:59Z",
            "maxExpandedQueryDuration": "P36500D",
            "maxParticipantsPerEvent": 500,
            "mayCreateCalendar": true
        }));
        assert!(report.is_healthy());
        report.issues.push("any issue".to_string());
        assert!(!report.is_healthy());
    }

    #[test]
    fn test_jmap_email_address_camel_case_serde() {
        // Verify that JmapEmailAddress uses camelCase serialization
        let addr = JmapEmailAddress {
            name: Some("John Doe".to_string()),
            email: Some("john@example.com".to_string()),
        };
        let json = serde_json::to_value(&addr).unwrap();
        assert_eq!(json["name"], "John Doe");
        assert_eq!(json["email"], "john@example.com");

        // Roundtrip: serialize then deserialize
        let roundtrip: JmapEmailAddress = serde_json::from_value(json).unwrap();
        assert_eq!(roundtrip.name, Some("John Doe".to_string()));
        assert_eq!(roundtrip.email, Some("john@example.com".to_string()));
    }

    #[test]
    fn test_category_labels_excludes_all_system_keywords() {
        // Every reserved `$`-prefixed JMAP keyword is a system flag, not a user
        // category, and must never surface as an EWS Category — not just the
        // well-known four (`$draft`/`$seen`/`$important`/`$recent`).
        let mut keywords = HashMap::new();
        for k in [
            "$draft",
            "$seen",
            "$important",
            "$recent",
            "$flagged",
            "$answered",
            "$junk",
            "$notjunk",
            "$forwarded",
            "$phishing",
        ] {
            keywords.insert(k.to_string(), true);
        }
        // User labels pass through untouched.
        keywords.insert("Project X".to_string(), true);
        keywords.insert("urgent".to_string(), true);

        let email = JmapEmail {
            keywords: Some(keywords),
            ..Default::default()
        };
        let mut labels = email.category_labels();
        labels.sort();
        assert_eq!(labels, vec!["Project X".to_string(), "urgent".to_string()]);
    }

    #[test]
    fn test_category_labels_none_returns_empty() {
        let email = JmapEmail {
            keywords: None,
            ..Default::default()
        };
        assert!(email.category_labels().is_empty());
    }

    #[test]
    fn test_jmap_method_call_serializes_as_array_per_rfc8621() {
        // RFC 8621 §3.2: Each method invocation is a 3-element array
        // ["methodName", {arguments}, "id"], NOT an object.
        // Stalwart rejects object-form with 400 notRequest:
        // "invalid type: map, expected an array with 3 elements"
        let call = JmapMethodCall {
            name: "Email/query".to_string(),
            arguments: serde_json::json!({"accountId": "u123"}),
            id: "e0".to_string(),
        };
        let json = serde_json::to_value(&call).unwrap();
        assert!(
            json.is_array(),
            "JmapMethodCall must serialize as array, got: {json}"
        );
        let arr = json.as_array().unwrap();
        assert_eq!(arr.len(), 3, "JmapMethodCall array must have 3 elements");
        assert_eq!(arr[0], "Email/query");
        assert_eq!(arr[1]["accountId"], "u123");
        assert_eq!(arr[2], "e0");
    }

    #[test]
    fn test_jmap_request_method_calls_serializes_as_array_of_arrays() {
        let request = JmapRequest {
            using: vec!["urn:ietf:params:jmap:core".to_string()],
            method_calls: vec![
                JmapMethodCall {
                    name: "Email/query".to_string(),
                    arguments: serde_json::json!({"accountId": "u1"}),
                    id: "e0".to_string(),
                },
                JmapMethodCall {
                    name: "Email/get".to_string(),
                    arguments: serde_json::json!({"accountId": "u1", "#ids": {}}),
                    id: "e1".to_string(),
                },
            ],
        };
        let json = serde_json::to_string(&request).unwrap();
        // Verify methodCalls contains arrays, not objects
        let parsed: Value = serde_json::from_str(&json).unwrap();
        let method_calls = &parsed["methodCalls"];
        assert!(method_calls.is_array());
        let calls = method_calls.as_array().unwrap();
        assert_eq!(calls.len(), 2);
        // Each call must be a 3-element array, not an object
        assert!(
            calls[0].is_array(),
            "First methodCall must be array, got: {}",
            calls[0]
        );
        assert!(
            calls[1].is_array(),
            "Second methodCall must be array, got: {}",
            calls[1]
        );
        assert_eq!(calls[0][0], "Email/query");
        assert_eq!(calls[0][2], "e0");
        assert_eq!(calls[1][0], "Email/get");
        assert_eq!(calls[1][2], "e1");
    }

    #[test]
    fn test_one_or_array() {
        // Helper type for testing
        #[derive(Deserialize, PartialEq, Debug)]
        struct Wrapper {
            #[serde(default, deserialize_with = "super::one_or_array")]
            pub values: Option<Vec<String>>,
        }

        // Single object becomes Some(vec![value])
        let json_single = r#"{"values": "a"}"#;
        let w: Wrapper = serde_json::from_str(json_single).unwrap();
        assert_eq!(w.values, Some(vec!["a".to_string()]));

        // Array becomes Some(vec![...])
        let json_array = r#"{"values": ["a", "b"]}"#;
        let w: Wrapper = serde_json::from_str(json_array).unwrap();
        assert_eq!(w.values, Some(vec!["a".to_string(), "b".to_string()]));

        // null becomes None
        let json_null = r#"{"values": null}"#;
        let w: Wrapper = serde_json::from_str(json_null).unwrap();
        assert_eq!(w.values, None);

        // Missing field becomes None (due to #[serde(default)])
        let json_missing = r#"{}"#;
        let w: Wrapper = serde_json::from_str(json_missing).unwrap();
        assert_eq!(w.values, None);

        // Empty array becomes Some(empty vec)
        let json_empty = r#"{"values": []}"#;
        let w: Wrapper = serde_json::from_str(json_empty).unwrap();
        assert_eq!(w.values, Some(vec![] as Vec<String>));
    }

    /// Regression for PR #1825 review: `move_emails` must key the `Email/set`
    /// update patch by email id — NOT zip `email_ids` with the `Email/get`
    /// response list. When the response is partial (an id is missing) or
    /// reordered, the old `zip` either swapped mailboxIds patches between
    /// unrelated emails or silently dropped ids. The pure helper builds the
    /// patch keyed-by-id and skips missing ids.
    #[test]
    fn build_move_update_patch_skips_missing_and_keys_by_id() {
        use std::collections::HashMap;
        // Client wants to move a, b, c.
        let email_ids = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        // Server's Email/get returned only a and c, AND in reversed order
        // (c before a). "b" is missing entirely.
        let mut current: HashMap<String, Vec<String>> = HashMap::new();
        current.insert("a".to_string(), vec!["inbox".to_string()]);
        current.insert("c".to_string(), vec!["drafts".to_string()]);
        // (no "b")

        let update = super::build_move_update_patch(&email_ids, &current, "archive");

        // Exactly the two present ids are patched; the missing id is skipped
        // (no silent drop of the others, no entry for "b").
        assert_eq!(update.len(), 2);
        assert!(update.contains_key("a"));
        assert!(update.contains_key("c"));
        assert!(!update.contains_key("b"));

        // And the patches are associated with the CORRECT current mailboxIds
        // — the zip bug would have applied c's "drafts" removal to a.
        let patch_a = update.get("a").and_then(|v| v.as_object()).unwrap();
        assert_eq!(patch_a.get("mailboxIds/inbox"), Some(&json!(null)));
        assert_eq!(patch_a.get("mailboxIds/archive"), Some(&json!(true)));
        assert!(
            patch_a.get("mailboxIds/drafts").is_none(),
            "a's patch must not pick up c's drafts id"
        );

        let patch_c = update.get("c").and_then(|v| v.as_object()).unwrap();
        assert_eq!(patch_c.get("mailboxIds/drafts"), Some(&json!(null)));
        assert_eq!(patch_c.get("mailboxIds/archive"), Some(&json!(true)));
        assert!(
            patch_c.get("mailboxIds/inbox").is_none(),
            "c's patch must not pick up a's inbox id"
        );
    }

    /// All requested ids absent → empty update (move_emails returns Ok(0),
    /// dispatch encodes PartialCompletion rather than a hard error).
    #[test]
    fn build_move_update_patch_empty_when_no_ids_resolved() {
        use std::collections::HashMap;
        let email_ids = vec!["x".to_string(), "y".to_string()];
        let current: HashMap<String, Vec<String>> = HashMap::new();
        let update = super::build_move_update_patch(&email_ids, &current, "archive");
        assert!(update.is_empty());
    }

    /// A removed-from-everything move still adds the target, so the email is
    /// only in the target mailbox afterwards.
    #[test]
    fn build_move_update_patch_multi_mailbox_source() {
        use std::collections::HashMap;
        let email_ids = vec!["m".to_string()];
        let mut current: HashMap<String, Vec<String>> = HashMap::new();
        current.insert("m".to_string(), vec!["i1".to_string(), "i2".to_string()]);
        let update = super::build_move_update_patch(&email_ids, &current, "t");
        assert_eq!(update.len(), 1);
        let patch = update.get("m").and_then(|v| v.as_object()).unwrap();
        assert_eq!(patch.get("mailboxIds/i1"), Some(&json!(null)));
        assert_eq!(patch.get("mailboxIds/i2"), Some(&json!(null)));
        assert_eq!(patch.get("mailboxIds/t"), Some(&json!(true)));
    }

    #[test]
    fn parse_email_set_outcome_success_records_updated() {
        // A clean Email/set reply with `updated` => fully-applied success.
        // RFC 8621 §5.3 defines `updated` as a map of id -> null, which is what
        // Stalwart returns; the legacy array form is still tolerated.
        let resp = vec![(
            "Email/set".to_string(),
            json!({ "accountId": "a", "updated": { "M-1": null } }),
            "es0".to_string(),
        )];
        let o = super::parse_email_set_outcome(resp);
        assert_eq!(o.updated, vec!["M-1"]);
        assert!(o.not_updated.is_empty());
        assert!(o.method_error.is_none());

        let resp_arr = vec![(
            "Email/set".to_string(),
            json!({ "accountId": "a", "updated": ["M-1"] }),
            "es0".to_string(),
        )];
        assert_eq!(
            super::parse_email_set_outcome(resp_arr).updated,
            vec!["M-1"]
        );
    }

    #[test]
    fn parse_email_set_outcome_records_per_id_rejection() {
        // `notUpdated` => the server refused an id; the MAPI property-write
        // handlers must NOT mask this as success.
        let resp = vec![(
            "Email/set".to_string(),
            json!({
                "accountId": "a",
                "updated": {},
                "notUpdated": {
                    "M-2": { "type": "notFound", "description": "no such email" }
                }
            }),
            "es0".to_string(),
        )];
        let o = super::parse_email_set_outcome(resp);
        assert!(o.updated.is_empty());
        assert_eq!(o.not_updated.len(), 1);
        assert_eq!(o.not_updated[0].0, "M-2");
        assert_eq!(o.not_updated[0].1, "no such email");
        assert!(o.method_error.is_none());
    }

    #[test]
    fn parse_email_set_outcome_records_method_error() {
        // A method-level `error` (rate limit / serverFail) => the whole
        // apply failed.
        let resp = vec![(
            "Email/set".to_string(),
            json!({ "accountId": "a", "error": { "type": "serverFail", "description": "boom" } }),
            "es0".to_string(),
        )];
        let o = super::parse_email_set_outcome(resp);
        assert!(o.updated.is_empty());
        assert!(o.not_updated.is_empty());
        assert_eq!(o.method_error.as_deref(), Some("boom"));
    }

    #[test]
    fn parse_email_set_outcome_ignores_other_methods() {
        // A non-Email/set response must not pollute the outcome.
        let resp = vec![
            ("error".to_string(), json!(""), "es0".to_string()),
            (
                "Email/set".to_string(),
                json!({ "accountId": "a", "updated": { "M-9": null } }),
                "es0".to_string(),
            ),
        ];
        let o = super::parse_email_set_outcome(resp);
        assert_eq!(o.updated, vec!["M-9"]);
    }

    #[test]
    fn build_submission_success_patch_moves_drafts_to_sent() {
        let patches = ["draft-1".to_string()];
        let sent = ["sent-1".to_string()];
        let value = super::build_submission_success_patch(&patches, &sent).unwrap();

        let obj = value.as_object().expect("patch must be an object");
        assert_eq!(obj["mailboxIds/draft-1"], json!(null));
        assert_eq!(obj["mailboxIds/sent-1"], json!(true));
        assert_eq!(obj["keywords/$draft"], json!(null));
    }

    #[test]
    fn build_submission_success_patch_handles_multiple_mailboxes() {
        let patches = ["draft-1".to_string(), "draft-2".to_string()];
        let sent = ["sent-1".to_string(), "sent-2".to_string()];
        let value = super::build_submission_success_patch(&patches, &sent).unwrap();

        let obj = value.as_object().expect("patch must be an object");
        assert_eq!(obj["mailboxIds/draft-1"], json!(null));
        assert_eq!(obj["mailboxIds/draft-2"], json!(null));
        assert_eq!(obj["mailboxIds/sent-1"], json!(true));
        assert_eq!(obj["mailboxIds/sent-2"], json!(true));
    }

    #[test]
    fn build_submission_success_patch_rejects_empty_drafts() {
        let patches: Vec<String> = Vec::new();
        let sent = vec!["sent-1".to_string()];
        let result = super::build_submission_success_patch(&patches, &sent);
        assert!(result.is_err(), "must reject when Drafts is empty");
    }

    #[test]
    fn build_submission_success_patch_rejects_empty_sent() {
        let patches = vec!["draft-1".to_string()];
        let sent: Vec<String> = Vec::new();
        let result = super::build_submission_success_patch(&patches, &sent);
        assert!(result.is_err(), "must reject when Sent is empty");
    }

    #[test]
    fn build_submission_success_patch_rejects_both_empty() {
        let patches: Vec<String> = Vec::new();
        let sent: Vec<String> = Vec::new();
        let result = super::build_submission_success_patch(&patches, &sent);
        assert!(result.is_err(), "must reject when both roles are empty");
    }

    fn session_json(base: &str) -> Value {
        json!({
            "apiUrl": base,
            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
            "uploadUrl": format!("{base}/upload/{{accountId}}"),
            "eventSourceUrl": format!("{base}/eventsource"),
            "state": "s",
            "username": "u",
            "accounts": {},
            "primaryAccounts": {},
            "capabilities": {}
        })
    }

    /// Spawn a stub JMAP server; blob sizes and Content-Length behaviour are
    /// selected by the blobId path segment:
    /// `exact-{n}` = n bytes, `chunked-{n}` = n bytes with no Content-Length,
    /// `long-{n}` = n bytes with Content-Length, `missing` = 404, `denied` = 403.
    async fn spawn_stub_jmap_server() -> String {
        use axum::extract::Path as AxumPath;
        use axum::response::Response;
        use axum::routing::get;

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(session_json(&base))
        }
        async fn download(AxumPath((_account, blob)): AxumPath<(String, String)>) -> Response {
            if blob == "missing" {
                return Response::builder()
                    .status(axum::http::StatusCode::NOT_FOUND)
                    .body(axum::body::Body::empty())
                    .unwrap();
            }
            if blob == "denied" {
                return Response::builder()
                    .status(axum::http::StatusCode::FORBIDDEN)
                    .body(axum::body::Body::empty())
                    .unwrap();
            }
            let (n, with_length) = if let Some(rest) = blob.strip_prefix("exact-") {
                (rest.parse::<usize>().unwrap(), true)
            } else if let Some(rest) = blob.strip_prefix("chunked-") {
                (rest.parse::<usize>().unwrap(), false)
            } else {
                (6_000_000, true)
            };
            let payload = vec![b'x'; n];
            let bytes = axum::body::Bytes::from(payload);
            if with_length {
                Response::builder()
                    .header("content-length", n.to_string())
                    .body(axum::body::Body::from(bytes))
                    .unwrap()
            } else {
                // Wrap in a stream so no Content-Length is set and the body is
                // delivered in multiple chunks mid-transfer.
                let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = bytes
                    .chunks(64 * 1024)
                    .map(|c| Ok(axum::body::Bytes::copy_from_slice(c)))
                    .collect();
                let stream = futures_util::stream::iter(chunks);
                Response::new(axum::body::Body::from_stream(stream))
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/download/{account}/{blob}", get(download))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    #[tokio::test]
    async fn get_session_returns_cached_arc_without_recloning() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let first = client.get_session("u", &pw).await.unwrap();
        let second = client.get_session("u", &pw).await.unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "cached session must be shared by handle, not deep-cloned"
        );
        assert_eq!(first.api_url, base);
    }

    #[tokio::test]
    async fn download_blob_capped_succeeds_at_exact_cap() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let (out, _ct) = client
            .download_blob_capped("a", "exact-1024", "u", &pw, 1024)
            .await
            .expect("exact-cap download must succeed");
        assert_eq!(out.len(), 1024);
    }

    #[tokio::test]
    async fn download_blob_capped_rejects_invalid_blob_id() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        for bad in ["../../session", "../x", "a?b=1", "a/b", "a%2f..", ""] {
            let err = client
                .download_blob_capped("a", bad, "u", &pw, 1024)
                .await
                .expect_err("must reject non-RFC-8620 blobId characters");
            assert!(err.to_string().contains("Invalid JMAP blobId"));
        }
    }

    #[tokio::test]
    async fn download_blob_capped_bails_on_content_length() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_capped("a", "long-6000000", "u", &pw, 1024)
            .await
            .expect_err("must reject when Content-Length exceeds cap");
        assert!(super::is_blob_too_large(&err));
    }

    #[tokio::test]
    async fn download_blob_capped_aborts_oversized_stream() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_capped("a", "chunked-6000000", "u", &pw, 272_144)
            .await
            .expect_err("must abort mid-stream once cap exceeded");
        assert!(super::is_blob_too_large(&err));
    }

    // --- download_blob_range ([MS-ASCMD] §2.2.3.143.2 byte ranges) ---

    #[tokio::test]
    async fn download_blob_range_serves_whole_item() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let fetch = client
            .download_blob_range("a", "exact-1000", "u", &pw, None, 1024)
            .await
            .expect("whole-item download must succeed");
        assert_eq!(fetch.data.len(), 1000);
        assert_eq!(fetch.total_size, Some(1000));
        assert_eq!(fetch.window, (0, 1000));
        assert!(fetch.complete);
    }

    #[tokio::test]
    async fn download_blob_range_serves_window_with_content_length() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let fetch = client
            .download_blob_range("a", "exact-1000", "u", &pw, Some(100..300), 1024)
            .await
            .expect("windowed download must succeed");
        assert_eq!(fetch.data.len(), 200, "window 100-299 = 200 bytes");
        assert_eq!(fetch.window, (100, 300));
        assert_eq!(fetch.total_size, Some(1000));
        assert!(fetch.complete);
    }

    #[tokio::test]
    async fn download_blob_range_clamps_window_at_eof() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        // No Content-Length: the true total is only learned at EOF, and EOF
        // cuts the requested window short — status 17 territory. The
        // window's *requested* span stays within the budget; what's
        // actually served is fewer bytes.
        let fetch = client
            .download_blob_range("a", "chunked-600", "u", &pw, Some(500..1500), 1024)
            .await
            .expect("clamped window must succeed");
        assert_eq!(fetch.data.len(), 100, "only bytes 500-599 exist");
        assert_eq!(fetch.window, (500, 600));
        assert_eq!(fetch.total_size, Some(600));
        assert!(
            !fetch.complete,
            "short window maps to ItemOperations status 17"
        );
    }

    #[tokio::test]
    async fn download_blob_range_rejects_range_past_eof() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_range("a", "exact-100", "u", &pw, Some(100..200), 1024)
            .await
            .expect_err("a range starting at EOF has no bytes");
        assert!(matches!(
            err,
            super::BlobFetchError::RangeStartsPastEof { total: 100 }
        ));
    }

    #[tokio::test]
    async fn download_blob_range_reports_total_for_multichunk_stream() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        // No Content-Length: the total is only known at EOF, and the 200 KiB
        // body arrives as four stream chunks. The reported Total must be the
        // whole item's size, not the first chunk's end — a client planning
        // follow-up windows from <Total> would otherwise under-fetch.
        let fetch = client
            .download_blob_range("a", "chunked-200000", "u", &pw, None, 262_144)
            .await
            .expect("multi-chunk whole-item download must succeed");
        assert_eq!(fetch.data.len(), 200_000);
        assert_eq!(fetch.total_size, Some(200_000));
        assert_eq!(fetch.window, (0, 200_000));
        assert!(fetch.complete);

        let fetch = client
            .download_blob_range(
                "a",
                "chunked-200000",
                "u",
                &pw,
                Some(150_000..150_100),
                262_144,
            )
            .await
            .expect("windowed multi-chunk download must succeed");
        assert_eq!(fetch.data.len(), 100);
        assert_eq!(fetch.window, (150_000, 150_100));
        assert_eq!(fetch.total_size, Some(200_000));
        assert!(fetch.complete);
    }

    #[tokio::test]
    async fn download_blob_range_rejects_range_past_eof_without_content_length() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        // Streamed body, no Content-Length: EOF is the first moment the
        // range's invalidity is provable, and the error must carry the bytes
        // actually observed — not an inverted window that would render as a
        // nonsensical <Range> or underflow the inclusive-end conversion.
        let err = client
            .download_blob_range("a", "chunked-300", "u", &pw, Some(500..600), 1024)
            .await
            .expect_err("a streamed range starting past EOF has no bytes");
        assert!(matches!(
            err,
            super::BlobFetchError::RangeStartsPastEof { total: 300 }
        ));
    }

    #[tokio::test]
    async fn download_blob_range_rejects_oversized_window() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_range("a", "exact-100000", "u", &pw, Some(0..2000), 1024)
            .await
            .expect_err("window over the per-request budget must fail");
        assert!(matches!(
            err,
            super::BlobFetchError::RangeTooLarge {
                requested: 2000,
                limit: 1024
            }
        ));
    }

    #[tokio::test]
    async fn download_blob_range_rejects_whole_item_over_cap_via_content_length() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_range("a", "exact-6000000", "u", &pw, None, 1024)
            .await
            .expect_err("whole-item over the budget must fail");
        assert!(matches!(
            err,
            super::BlobFetchError::TooLarge {
                total: 6_000_000,
                limit: 1024
            }
        ));
    }

    #[tokio::test]
    async fn download_blob_range_aborts_chunked_item_over_cap_mid_stream() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_range("a", "chunked-6000000", "u", &pw, None, 272_144)
            .await
            .expect_err("chunked oversized item must abort mid-stream");
        assert!(matches!(err, super::BlobFetchError::TooLarge { .. }));
    }

    #[tokio::test]
    async fn download_blob_range_rejects_invalid_blob_id() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        for bad in ["../../session", "a/b", "a?b", ""] {
            let err = client
                .download_blob_range("a", bad, "u", &pw, None, 1024)
                .await
                .expect_err("must reject non-RFC-8620 blobId characters");
            assert!(matches!(err, super::BlobFetchError::InvalidBlobId));
        }
    }

    #[tokio::test]
    async fn download_blob_range_classifies_not_found_as_invalid_attachment() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_range("a", "missing", "u", &pw, None, 1024)
            .await
            .expect_err("404 must classify as NotFound (ItemOperations status 15)");
        assert!(matches!(err, super::BlobFetchError::NotFound(_)));
    }

    #[tokio::test]
    async fn download_blob_range_classifies_forbidden_as_access_denied() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .download_blob_range("a", "denied", "u", &pw, None, 1024)
            .await
            .expect_err("403 must classify as AccessDenied (ItemOperations status 16)");
        assert!(matches!(err, super::BlobFetchError::AccessDenied(_)));
    }

    #[tokio::test]
    async fn download_blob_range_single_byte_window() {
        let base = spawn_stub_jmap_server().await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        // "m-n" with m == n names exactly one byte.
        let fetch = client
            .download_blob_range("a", "exact-1000", "u", &pw, Some(7..8), 1024)
            .await
            .expect("single-byte window must succeed");
        assert_eq!(fetch.data.len(), 1);
        assert_eq!(fetch.window, (7, 8));
        assert!(fetch.complete);
    }

    /// Spawn a stub whose `/session` always returns `status` (200 serves a
    /// valid session body). Used to exercise `check_credentials`' real
    /// classification path.
    async fn spawn_auth_stub_server(status: axum::http::StatusCode) -> String {
        use axum::response::Response;
        use axum::routing::get;

        let status_slot = status;
        let handler = move || {
            let status = status_slot;
            async move {
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&session_json("http://stub")).unwrap(),
                    ))
                    .unwrap()
            }
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new().route("/session", get(handler));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// A stub auth server with a mutable status, a request counter, and a
    /// mutable "accepted password" for password-sensitive scenarios, used to
    /// prove the session-auth cache collapses probes (AUDIT.md §18). When
    /// `accept_password` is `Some`, the handler answers 200 only for that
    /// Basic-auth password and 401 otherwise; when `None` it answers with the
    /// configured `status` verbatim.
    struct CountingStub {
        base: String,
        status: std::sync::Arc<std::sync::atomic::AtomicU16>,
        hits: std::sync::Arc<std::sync::atomic::AtomicU32>,
        accept_password: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    }

    impl CountingStub {
        async fn spawn(initial: axum::http::StatusCode) -> Self {
            use axum::response::Response;
            use axum::routing::get;
            use std::sync::Arc;
            use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};

            #[derive(Clone)]
            struct Ctl {
                status: Arc<AtomicU16>,
                hits: Arc<AtomicU32>,
                accept_password: Arc<std::sync::Mutex<Option<String>>>,
            }
            async fn handler(
                axum::Extension(ctl): axum::Extension<Ctl>,
                headers: axum::http::HeaderMap,
            ) -> Response {
                use axum::http::StatusCode;
                ctl.hits.fetch_add(1, Ordering::SeqCst);
                let accepted = ctl.accept_password.lock().unwrap().clone();
                let status = match accepted {
                    Some(expected) => {
                        if basic_auth_password(&headers).as_deref() == Some(expected.as_str()) {
                            StatusCode::OK.as_u16()
                        } else {
                            StatusCode::UNAUTHORIZED.as_u16()
                        }
                    }
                    None => ctl.status.load(Ordering::SeqCst),
                };
                Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&session_json("http://stub")).unwrap(),
                    ))
                    .unwrap()
            }

            let status = Arc::new(AtomicU16::new(initial.as_u16()));
            let hits = Arc::new(AtomicU32::new(0));
            let accept_password = Arc::new(std::sync::Mutex::new(None));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let base = format!("http://127.0.0.1:{port}");
            let app = axum::Router::new().route(
                "/session",
                get(handler).layer(axum::Extension(Ctl {
                    status: status.clone(),
                    hits: hits.clone(),
                    accept_password: accept_password.clone(),
                })),
            );
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                base,
                status,
                hits,
                accept_password,
            }
        }

        fn hits(&self) -> u32 {
            self.hits.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Decode the password from a Basic `Authorization` header, if present.
    fn basic_auth_password(headers: &axum::http::HeaderMap) -> Option<String> {
        use base64::Engine;
        let value = headers.get(axum::http::header::AUTHORIZATION)?;
        let encoded = value.to_str().ok()?.strip_prefix("Basic ")?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        let text = String::from_utf8(decoded).ok()?;
        text.split_once(':').map(|(_, pw)| pw.to_string())
    }

    #[tokio::test]
    async fn probe_auth_caches_positive_until_ttl() {
        use axum::http::StatusCode;
        let stub = CountingStub::spawn(StatusCode::OK).await;
        // Short positive TTL so expiry is observable quickly.
        let client = JmapClient::with_session_auth(
            &stub.base,
            std::time::Duration::from_millis(150),
            std::time::Duration::from_secs(30),
            10_000,
        )
        .unwrap();
        let pw = SecretString::from("pw");

        // First probe hits the backend; the next two are cache hits.
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        assert_eq!(stub.hits(), 1, "positive result must be cached");

        // After the TTL the next probe re-hits the backend.
        tokio::time::sleep(std::time::Duration::from_millis(220)).await;
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        assert_eq!(stub.hits(), 2, "an expired positive entry must re-probe");
    }

    #[tokio::test]
    async fn probe_auth_negative_is_cached_and_evicted_on_login() {
        use axum::http::StatusCode;
        let stub = CountingStub::spawn(StatusCode::UNAUTHORIZED).await;
        let client = JmapClient::with_session_auth(
            &stub.base,
            std::time::Duration::from_secs(300),
            std::time::Duration::from_millis(500),
            10_000,
        )
        .unwrap();
        let pw = SecretString::from("pw");

        // Two bad-password probes collapse onto one backend hit.
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Invalid);
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Invalid);
        assert_eq!(stub.hits(), 1, "negative result must be cached");

        // Only "new-pw" is accepted from here on. A successful login with it
        // must evict every other cached credential for the user, so the stale
        // bad-password negative stops short-circuiting the old password.
        *stub.accept_password.lock().unwrap() = Some("new-pw".to_string());
        assert_eq!(
            client.probe_auth("u", &SecretString::from("new-pw")).await,
            CredentialCheck::Valid
        );
        let before = stub.hits();
        assert_eq!(
            client.probe_auth("u", &pw).await,
            CredentialCheck::Invalid,
            "the stale bad-password negative must have been evicted"
        );
        assert!(
            stub.hits() > before,
            "eviction must force a fresh probe for the old password"
        );
    }

    #[tokio::test]
    async fn probe_auth_cache_is_capacity_bounded() {
        use axum::http::StatusCode;
        // Tiny capacity so the bound is observable without a large loop.
        let stub = CountingStub::spawn(StatusCode::OK).await;
        let client = JmapClient::with_session_auth(
            &stub.base,
            std::time::Duration::from_secs(300),
            std::time::Duration::from_secs(30),
            8,
        )
        .unwrap();

        // Probe more distinct credentials than the cache can hold; each is a
        // valid login with its own password (the stub accepts any password).
        for i in 0..40 {
            let pw = SecretString::from(format!("pw-{i}"));
            assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        }
        // moka evicts lazily; force pending maintenance before counting.
        client.session_auth.run_pending_tasks();
        assert!(
            client.session_auth.entry_count() <= 8,
            "cache must stay within its configured capacity, got {}",
            client.session_auth.entry_count()
        );
    }

    #[tokio::test]
    async fn session_auth_positive_ttl_is_injected_not_hardcoded() {
        use axum::http::StatusCode;
        // A very short injected positive TTL must actually govern the entry, so
        // the client cache cannot silently extend the verifier's configured
        // `GATEWAY_AUTH_CACHE_TTL_SECS` contract.
        let stub = CountingStub::spawn(StatusCode::OK).await;
        let client = JmapClient::with_session_auth(
            &stub.base,
            std::time::Duration::from_millis(80),
            std::time::Duration::from_secs(30),
            10_000,
        )
        .unwrap();
        let pw = SecretString::from("pw");
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        // Within the injected TTL: served from cache.
        assert_eq!(stub.hits(), 1);
        // Past the injected TTL: re-probe (proving 300s was NOT hardcoded).
        tokio::time::sleep(std::time::Duration::from_millis(140)).await;
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        assert_eq!(
            stub.hits(),
            2,
            "the injected positive TTL must govern expiry, not a hardcoded 300s"
        );
    }

    #[tokio::test]
    async fn probe_auth_backend_error_is_never_cached() {
        use axum::http::StatusCode;
        let stub = CountingStub::spawn(StatusCode::SERVICE_UNAVAILABLE).await;
        let client = JmapClient::new(&stub.base).unwrap();
        let pw = SecretString::from("pw");

        assert!(matches!(
            client.probe_auth("u", &pw).await,
            CredentialCheck::BackendError(_)
        ));
        // Recovery must be observed by the very next request: no caching of the
        // outage means the next probe tries again and succeeds.
        stub.status
            .store(StatusCode::OK.as_u16(), std::sync::atomic::Ordering::SeqCst);
        assert_eq!(client.probe_auth("u", &pw).await, CredentialCheck::Valid);
        assert_eq!(
            stub.hits(),
            2,
            "an outage must never be cached; the next probe must hit the backend"
        );
    }

    #[tokio::test]
    async fn check_credentials_classification_matrix() {
        use axum::http::StatusCode;
        let pw = SecretString::from("pw");

        let valid = JmapClient::new(&spawn_auth_stub_server(StatusCode::OK).await).unwrap();
        assert_eq!(
            valid.check_credentials("u", &pw).await,
            CredentialCheck::Valid
        );

        for rejected in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            let client = JmapClient::new(&spawn_auth_stub_server(rejected).await).unwrap();
            assert_eq!(
                client.check_credentials("u", &pw).await,
                CredentialCheck::Invalid,
                "{rejected} must classify as Invalid"
            );
        }

        for backend_error in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let client = JmapClient::new(&spawn_auth_stub_server(backend_error).await).unwrap();
            assert!(
                matches!(
                    client.check_credentials("u", &pw).await,
                    CredentialCheck::BackendError(_)
                ),
                "{backend_error} must classify as BackendError (not cached, no password prompt)"
            );
        }
    }

    #[tokio::test]
    async fn check_credentials_rejects_non_session_2xx_body() {
        use axum::response::Response;
        use axum::routing::get;

        // Any 2xx that is not a JMAP session object (here an HTML 200, as a
        // proxy or login portal might return) must not authenticate anyone.
        let handler = || async {
            Response::builder()
                .status(200)
                .header("content-type", "text/html")
                .body(axum::body::Body::from("<html>sign in</html>"))
                .unwrap()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new().route("/session", get(handler));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        assert!(
            matches!(
                client.check_credentials("u", &pw).await,
                CredentialCheck::BackendError(_)
            ),
            "a non-session 2xx body must be a BackendError, not Valid"
        );
    }

    #[tokio::test]
    async fn check_credentials_rejects_empty_204() {
        use axum::response::Response;
        use axum::routing::get;

        let handler = || async {
            Response::builder()
                .status(204)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new().route("/session", get(handler));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        assert!(
            matches!(
                client.check_credentials("u", &pw).await,
                CredentialCheck::BackendError(_)
            ),
            "a 204 with no session body must be a BackendError, not Valid"
        );
    }

    #[tokio::test]
    async fn check_credentials_maps_transport_failure_to_backend_error() {
        // Port 1 is never listening: the connection is refused.
        let client = JmapClient::new("http://127.0.0.1:1").unwrap();
        let pw = SecretString::from("pw");
        let check = client.check_credentials("u", &pw).await;
        assert!(
            matches!(check, CredentialCheck::BackendError(_)),
            "transport failure must be BackendError, got {:?}",
            check
        );
    }

    #[test]
    fn public_deserialize_retains_raw_so_to_ics_works() {
        // The public serde path must retain the whole object in `raw`, or a
        // directly deserialized event loses the JSCalendar data `to_ics` needs.
        let event_json = json!({
            "id": "e1",
            "uid": "u-1",
            "title": "Team Sync",
            "start": "2026-01-05T09:00:00",
            "timeZone": "Europe/Berlin",
            "duration": "PT1H",
            "iCalendar": { "convertedProperties": { "duration": { "name": "dtend" } }, "name": "vevent" }
        });
        let event: JmapCalendarEvent = serde_json::from_value(event_json).unwrap();
        assert!(event.raw.is_some(), "raw must be captured on deserialize");
        let ics = event.to_ics().expect("ICS from deserialized event");
        assert!(ics.contains("SUMMARY:Team Sync"), "{ics}");
        assert!(ics.contains("UID:u-1"), "{ics}");
    }

    /// Spawn a stub JMAP server that serves `/session` and answers every API
    /// call (`POST /`) with `api_response`.
    async fn spawn_stub_jmap_api_server(api_response: Value) -> String {
        use axum::routing::{get, post};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(session_json(&base))
        }
        async fn api(axum::Extension(response): axum::Extension<Value>) -> axum::Json<Value> {
            axum::Json(response)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(api_response))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// Like [`spawn_stub_jmap_api_server`] but the session advertises the
    /// calendar capability with a primary calendar account, so calls that read
    /// `primaryAccounts[urn:ietf:params:jmap:calendars]` (e.g.
    /// `query_calendars`) work.
    async fn spawn_stub_calendar_jmap_server(api_response: Value) -> String {
        use axum::routing::{get, post};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {},
                "primaryAccounts": { JMAP_CAL_CAPABILITY: "acct-cal" },
                "capabilities": {
                    "urn:ietf:params:jmap:core": {},
                    JMAP_CAL_CAPABILITY: {}
                }
            }))
        }
        async fn api(axum::Extension(response): axum::Extension<Value>) -> axum::Json<Value> {
            axum::Json(response)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(api_response))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    #[tokio::test]
    async fn query_calendar_events_counts_unparseable_objects() {
        let response = json!({
            "methodResponses": [
                ["CalendarEvent/query", { "ids": ["e1", "e2"], "total": 2, "queryState": "s1" }, "eq0"],
                ["CalendarEvent/get", { "list": [
                    { "id": "e1", "uid": "u1", "title": "Good", "start": "2026-01-05T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H", "iCalendar": {"name":"vevent"} },
                    { "id": 12345 }
                ] }, "eg0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_calendar_events(QueryCalendarEventsParams {
                account_id: "acct",
                calendar_id: None,
                start: "2026-01-01T00:00:00Z",
                end: "2026-12-31T00:00:00Z",
                position: 0,
                limit: 100,
                username: "u",
                password: &pw,
            })
            .await
            .expect("query result");
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.unparseable, 1, "skip count must reach the caller");
    }

    #[tokio::test]
    async fn resolve_calendar_id_for_href_matches_by_path_suffix() {
        // A user-created calendar folder's CollectionId is the stored CalDAV
        // collection href; Stalwart reports the same collection to JMAP with a
        // path-suffixed `href`. Resolution must map the href to the calendar id
        // (scoping the Sync query) and must NOT resolve an unknown href to an
        // arbitrary calendar.
        let response = json!({
            "methodResponses": [
                ["Calendar/get", { "list": [
                    { "id": "cal-default", "name": "Default", "href": "/dav/cal/u%40example.com/default/" },
                    { "id": "cal-projects", "name": "Projects", "href": "/dav/cal/u%40example.com/Projects/" }
                ] }, "cg0"]
            ]
        });
        let base = spawn_stub_calendar_jmap_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let hit = client
            .resolve_calendar_id_for_href("u", &pw, "/dav/cal/u%40example.com/Projects/")
            .await
            .expect("query ok");
        assert_eq!(hit.as_deref(), Some("cal-projects"));
        let miss = client
            .resolve_calendar_id_for_href("u", &pw, "/dav/cal/u%40example.com/Ghost/")
            .await
            .expect("query ok");
        assert_eq!(miss, None, "an unknown href must not resolve to a calendar");
    }

    #[tokio::test]
    async fn get_calendar_event_errors_when_conversion_fails() {
        // An event the server returns with no event data at all cannot be
        // converted; the single-event getter must surface that as an error so
        // callers activate their CalDAV fallback, not an empty success.
        let response = json!({
            "methodResponses": [
                ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client.get_calendar_event("acct", "e1", "u", &pw).await;
        assert!(result.is_err(), "unconvertible event must be Err");
    }

    #[tokio::test]
    async fn get_calendar_events_errors_when_conversion_fails() {
        let response = json!({
            "methodResponses": [
                ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let ids = vec!["e1".to_string()];
        let result = client
            .get_calendar_events("acct", &ids, None, "u", &pw)
            .await;
        assert!(result.is_err(), "unconvertible batch event must be Err");
    }

    #[tokio::test]
    async fn get_calendar_event_reconstructs_ics_from_stalwart_object() {
        // End-to-end over the wire: Stalwart's object form must produce ICS.
        let response = json!({
            "methodResponses": [
                ["CalendarEvent/get", { "list": [ {
                    "id": "e1",
                    "uid": "u-1",
                    "title": "Team Sync",
                    "start": "2026-01-05T09:00:00",
                    "timeZone": "Etc/UTC",
                    "duration": "PT1H",
                    "iCalendar": { "convertedProperties": { "duration": { "name": "dtend" } }, "name": "vevent" }
                } ] }, "eg0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let (ics, id, _etag) = client
            .get_calendar_event("acct", "e1", "u", &pw)
            .await
            .expect("ICS reconstructed");
        assert_eq!(id, "e1");
        assert!(ics.contains("SUMMARY:Team Sync"), "{ics}");
        assert!(ics.contains("BEGIN:VEVENT"), "{ics}");
    }

    /// Spawn a stub JMAP server that returns `responses[i]` for the i-th
    /// `POST /` call and records every request body, so a test can assert the
    /// exact sequence of `CalendarEvent/set` calls the write path made.
    type RecordingState = (
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    );

    async fn spawn_recording_stub(
        responses: Vec<Value>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        use axum::routing::{get, post};
        use std::sync::{Arc, Mutex};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(session_json(&base))
        }
        async fn api(
            axum::Extension(state): axum::Extension<RecordingState>,
            axum::Json(body): axum::Json<Value>,
        ) -> axum::Json<Value> {
            let (responses, recorded) = &state;
            let idx = {
                let mut rec = recorded.lock().unwrap();
                let i = rec.len();
                rec.push(body);
                i
            };
            let responses = responses.lock().unwrap();
            axum::Json(
                responses
                    .get(idx)
                    .or_else(|| responses.last())
                    .cloned()
                    .unwrap_or_else(|| json!({ "methodResponses": [] })),
            )
        }

        let responses = Arc::new(Mutex::new(responses));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension((responses, recorded.clone())))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, recorded)
    }

    fn ics_with_description() -> String {
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VEVENT\r\nUID:u1\r\n\
         DTSTAMP:20260301T000000Z\r\nDTSTART:20260401T090000Z\r\nDTEND:20260401T100000Z\r\n\
         SUMMARY:Kept\r\nDESCRIPTION:body\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            .to_string()
    }

    /// RFC 8621 §8.1: an OMITTED property is left UNCHANGED. The caller passes
    /// the COMPLETE desired state, so an absent optional field must travel as
    /// an explicit null — dropping the key (the previous behaviour) kept a
    /// stale reply or schedule alive after the client cleared it. `subject` is
    /// the exception: no EAS/EWS front door can express it, so an absent
    /// subject is omitted (unchanged) and a supplied one is written.
    #[tokio::test]
    async fn set_vacation_response_clears_omitted_fields_with_explicit_null() {
        let ok = json!({ "methodResponses": [
            ["VacationResponse/set", { "accountId": "acct", "updated": { "singleton": null } }, "s0"]
        ]});
        let (base, recorded) = spawn_recording_stub(vec![ok.clone(), ok]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let vr = VacationResponse {
            is_enabled: false,
            from_date: None,
            to_date: None,
            subject: None,
            text_body: None,
            html_body: None,
        };
        client
            .set_vacation_response("acct", &vr, "u", &pw)
            .await
            .expect("set");
        let rec = recorded.lock().unwrap().clone();
        assert_eq!(rec[0]["methodCalls"][0][0], json!("VacationResponse/set"));
        let args = &rec[0]["methodCalls"][0][1]["update"]["singleton"];
        for key in ["fromDate", "toDate", "textBody", "htmlBody"] {
            assert!(
                args.get(key).is_some_and(serde_json::Value::is_null),
                "{key} must be an explicit null to clear it: {args}"
            );
        }
        assert!(
            args.get("subject").is_none(),
            "an absent subject must stay omitted so a custom one survives: {args}"
        );
        assert_eq!(args["isEnabled"], json!(false));

        // A subject the caller DOES supply replaces the stored one.
        let with_subject = VacationResponse {
            subject: Some("Out of office".to_string()),
            ..vr
        };
        client
            .set_vacation_response("acct", &with_subject, "u", &pw)
            .await
            .expect("set");
        let rec = recorded.lock().unwrap().clone();
        assert_eq!(
            rec[1]["methodCalls"][0][1]["update"]["singleton"]["subject"],
            json!("Out of office")
        );
    }

    /// A method-level `error` response (`["error", {...}, "s0"]`) carries NO
    /// `updated`/`notUpdated` payload, and a bare `VacationResponse/set` with
    /// neither is not proof of success: both must be reported as failures so
    /// the OOF manager never claims the settings were saved.
    #[tokio::test]
    async fn set_vacation_response_rejects_method_error_and_unacknowledged_success() {
        let vr = VacationResponse {
            is_enabled: true,
            from_date: None,
            to_date: None,
            subject: None,
            text_body: Some("away".into()),
            html_body: None,
        };
        let pw = SecretString::from("pw");

        let method_error = json!({ "methodResponses": [
            ["error", { "type": "serverFail", "description": "boom" }, "s0"]
        ]});
        let (base, _) = spawn_recording_stub(vec![method_error]).await;
        let client = JmapClient::new(&base).unwrap();
        assert!(
            client
                .set_vacation_response("acct", &vr, "u", &pw)
                .await
                .is_err(),
            "a method-level error must fail the set"
        );

        let unacknowledged = json!({ "methodResponses": [
            ["VacationResponse/set", { "accountId": "acct" }, "s0"]
        ]});
        let (base, _) = spawn_recording_stub(vec![unacknowledged]).await;
        let client = JmapClient::new(&base).unwrap();
        assert!(
            client
                .set_vacation_response("acct", &vr, "u", &pw)
                .await
                .is_err(),
            "a set that acknowledges no singleton update must fail"
        );
    }

    /// Spawn a stub JMAP server whose session advertises a contacts account and
    /// whose only method response is the given `ContactCard/get` payload.
    async fn spawn_contacts_card_get_stub(payload: Value) -> String {
        use axum::routing::{get, post};
        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {},
                "primaryAccounts": { crate::jmap::JMAP_CONTACTS_CAPABILITY: "acct" },
                "capabilities": { crate::jmap::JMAP_CONTACTS_CAPABILITY: {} }
            }))
        }
        async fn api(axum::Extension(payload): axum::Extension<Value>) -> axum::Json<Value> {
            axum::Json(json!({
                "methodResponses": [["ContactCard/get", payload, "cg0"]],
                "sessionState": "s"
            }))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(payload))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// `get_contact_card` must prove what happened to the REQUESTED id: an
    /// explicit `notFound` is an authoritative absence, the requested card is a
    /// hit, but a `list` holding only a DIFFERENT card (or no `list` at all) is
    /// indeterminate and must be an error — never a silent wrong-card answer
    /// that a create verifier would read as "the created card vanished".
    #[tokio::test]
    async fn get_contact_card_requires_the_requested_card_or_explicit_notfound() {
        let pw = SecretString::from("pw");

        let base = spawn_contacts_card_get_stub(json!({
            "accountId": "acct", "list": [], "notFound": ["c1"]
        }))
        .await;
        let client = JmapClient::new(&base).unwrap();
        assert!(
            client
                .get_contact_card("u", &pw, "c1")
                .await
                .unwrap()
                .is_none(),
            "an explicit notFound is an authoritative absence"
        );

        let base = spawn_contacts_card_get_stub(json!({
            "accountId": "acct", "list": [{"id": "c2"}], "notFound": []
        }))
        .await;
        let client = JmapClient::new(&base).unwrap();
        assert!(
            client.get_contact_card("u", &pw, "c1").await.is_err(),
            "a list with only a different card is indeterminate"
        );

        let base =
            spawn_contacts_card_get_stub(json!({ "accountId": "acct", "notFound": [] })).await;
        let client = JmapClient::new(&base).unwrap();
        assert!(
            client.get_contact_card("u", &pw, "c1").await.is_err(),
            "a response without a list does not establish absence"
        );

        let base = spawn_contacts_card_get_stub(json!({
            "accountId": "acct",
            "list": [{"id": "c2"}, {"id": "c1", "fullName": "X"}],
            "notFound": []
        }))
        .await;
        let client = JmapClient::new(&base).unwrap();
        let got = client
            .get_contact_card("u", &pw, "c1")
            .await
            .unwrap()
            .expect("the requested card is present");
        assert_eq!(got["fullName"], json!("X"));
    }

    /// A value the caller DOES provide must survive as-is, and only the absent
    /// optional fields become nulls.
    #[tokio::test]
    async fn set_vacation_response_keeps_provided_values() {
        let ok = json!({ "methodResponses": [
            ["VacationResponse/set", { "accountId": "acct", "updated": { "singleton": null } }, "s0"]
        ]});
        let (base, recorded) = spawn_recording_stub(vec![ok]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let vr = VacationResponse {
            is_enabled: true,
            from_date: Some("2026-01-01T00:00:00Z".to_string()),
            to_date: Some("2026-01-05T00:00:00Z".to_string()),
            subject: None,
            text_body: Some("away".to_string()),
            html_body: None,
        };
        client
            .set_vacation_response("acct", &vr, "u", &pw)
            .await
            .expect("set");
        let rec = recorded.lock().unwrap().clone();
        let args = &rec[0]["methodCalls"][0][1]["update"]["singleton"];
        assert_eq!(args["isEnabled"], json!(true));
        assert_eq!(args["fromDate"], json!("2026-01-01T00:00:00Z"));
        assert_eq!(args["toDate"], json!("2026-01-05T00:00:00Z"));
        assert_eq!(args["textBody"], json!("away"));
        // An OOF edit cannot express a subject, so it must be OMITTED (leave
        // any custom subject unchanged), not nulled.
        assert!(
            args.get("subject").is_none(),
            "subject must be omitted to preserve a custom one: {args}"
        );
        assert!(args.get("htmlBody").is_some_and(serde_json::Value::is_null));
    }

    /// A create whose read-back is missing AND whose orphan cannot be removed
    /// is an UNKNOWN outcome: the event may exist, so the caller must refuse
    /// the CalDAV fallback (a second create would duplicate it) rather than
    /// treat the failure as "not committed".
    #[tokio::test]
    async fn set_calendar_event_unverifiable_and_unremovable_is_ambiguous() {
        let set_without_read_back = json!({ "methodResponses": [
            ["CalendarEvent/set", { "created": { "e0": { "id": "e1" } } }, "es0"]
        ]});
        let destroy_fails = json!({ "methodResponses": [
            ["error", { "type": "serverFail" }, "es1"]
        ]});
        let (base, recorded) =
            spawn_recording_stub(vec![set_without_read_back, destroy_fails]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .set_calendar_event(SetCalendarEventParams {
                account_id: "acct",
                calendar_id: Some("cal"),
                event_id: None,
                ics: &ics_with_description(),
                username: "u",
                password: &pw,
            })
            .await
            .expect_err("an unremovable orphan must not read as 'not committed'");
        assert!(err.may_be_committed(), "{err:?}");
        assert!(!err.is_payload_discarded(), "{err:?}");
        // The compensation WAS attempted (a second CalendarEvent/set).
        assert_eq!(recorded.lock().unwrap().len(), 2);
    }

    /// A read-back whose title is empty proves the backend discarded the
    /// payload: the error must be `PayloadDiscarded` and the orphaned create
    /// must be destroyed (a second `CalendarEvent/set` carrying `destroy`).
    #[tokio::test]
    async fn set_calendar_event_create_discarded_payload_disables_and_destroys() {
        let set_and_get = json!({ "methodResponses": [
            ["CalendarEvent/set", { "created": { "e0": { "id": "e1" } } }, "es0"],
            ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
        ]});
        let destroy = json!({ "methodResponses": [
            ["CalendarEvent/set", { "destroyed": ["e1"] }, "es1"]
        ]});
        let (base, recorded) = spawn_recording_stub(vec![set_and_get, destroy]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .set_calendar_event(SetCalendarEventParams {
                account_id: "acct",
                calendar_id: Some("cal"),
                event_id: None,
                ics: &ics_with_description(),
                username: "u",
                password: &pw,
            })
            .await
            .unwrap_err();
        assert!(err.is_payload_discarded(), "{err:?}");
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 2, "discarded create must issue a cleanup call");
        assert!(
            rec[1].to_string().contains("destroy"),
            "cleanup must destroy the orphan: {}",
            rec[1]
        );
    }

    /// A read-back that keeps the title but drops the description is a content
    /// MISMATCH, not a discarded payload: the error must NOT be
    /// `PayloadDiscarded` (so JMAP writes stay enabled), but the orphaned
    /// create must still be destroyed so the CalDAV fallback cannot duplicate
    /// it.
    #[tokio::test]
    async fn set_calendar_event_create_mismatch_is_not_payload_discarded() {
        let set_and_get = json!({ "methodResponses": [
            ["CalendarEvent/set", { "created": { "e0": { "id": "e1" } } }, "es0"],
            ["CalendarEvent/get", { "list": [ {
                "id": "e1",
                "uid": "u1",
                "title": "Kept",
                "start": "2026-04-01T09:00:00",
                "timeZone": "Etc/UTC",
                "duration": "PT1H"
            } ] }, "eg0"]
        ]});
        let destroy = json!({ "methodResponses": [
            ["CalendarEvent/set", { "destroyed": ["e1"] }, "es1"]
        ]});
        let (base, recorded) = spawn_recording_stub(vec![set_and_get, destroy]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .set_calendar_event(SetCalendarEventParams {
                account_id: "acct",
                calendar_id: Some("cal"),
                event_id: None,
                ics: &ics_with_description(),
                username: "u",
                password: &pw,
            })
            .await
            .unwrap_err();
        assert!(
            !err.is_payload_discarded(),
            "a content mismatch must not disable the JMAP write path: {err:?}"
        );
        let rec = recorded.lock().unwrap();
        assert_eq!(
            rec.len(),
            2,
            "a mismatch must still destroy the orphan to avoid a duplicate"
        );
        assert!(rec[1].to_string().contains("destroy"), "{}", rec[1]);
    }

    /// The same distinction on the update path: an empty read-back is
    /// `PayloadDiscarded`, a partial read-back is not.
    #[tokio::test]
    async fn set_calendar_event_update_classifies_discard_vs_mismatch() {
        let discarded = json!({ "methodResponses": [
            ["CalendarEvent/set", { "updated": { "e1": {} } }, "es0"],
            ["CalendarEvent/get", { "list": [ { "id": "e1" } ] }, "eg0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![discarded]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .set_calendar_event(SetCalendarEventParams {
                account_id: "acct",
                calendar_id: None,
                event_id: Some("e1"),
                ics: &ics_with_description(),
                username: "u",
                password: &pw,
            })
            .await
            .unwrap_err();
        assert!(err.is_payload_discarded(), "{err:?}");

        let partial = json!({ "methodResponses": [
            ["CalendarEvent/set", { "updated": { "e1": {} } }, "es0"],
            ["CalendarEvent/get", { "list": [ {
                "id": "e1", "uid": "u1", "title": "Kept",
                "start": "2026-04-01T09:00:00", "timeZone": "Etc/UTC", "duration": "PT1H"
            } ] }, "eg0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![partial]).await;
        let client = JmapClient::new(&base).unwrap();
        let err = client
            .set_calendar_event(SetCalendarEventParams {
                account_id: "acct",
                calendar_id: None,
                event_id: Some("e1"),
                ics: &ics_with_description(),
                username: "u",
                password: &pw,
            })
            .await
            .unwrap_err();
        assert!(!err.is_payload_discarded(), "{err:?}");
    }

    /// A JMAP method-level `error` response to CalendarEvent/set (RFC 8620
    /// §3.3) must be rejected, not treated as a successful destroy — the
    /// caller (EWS DeleteItem) relies on the Err to fall back to CalDAV.
    #[tokio::test]
    async fn destroy_calendar_events_rejects_method_error() {
        let resp = json!({ "methodResponses": [
            ["error", { "type": "forbidden", "description": "denied" }, "es0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![resp]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .destroy_calendar_events("acct", &["e1".to_string()], "u", &pw)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("method error"), "{err:?}");
    }

    /// A `CalendarEvent/set` response whose `destroyed` array omits the
    /// requested id (silently did nothing) must also fail — only a fully
    /// confirmed destroy is success.
    #[tokio::test]
    async fn destroy_calendar_events_rejects_missing_destroyed() {
        let empty = json!({ "methodResponses": [
            ["CalendarEvent/set", { "destroyed": [] }, "es0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![empty]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .destroy_calendar_events("acct", &["e1".to_string()], "u", &pw)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("absent from `destroyed`"),
            "{err:?}"
        );
    }

    /// A response with no `CalendarEvent/set` method answer at all is an
    /// error, not success.
    #[tokio::test]
    async fn destroy_calendar_events_rejects_no_method_response() {
        let resp = json!({ "methodResponses": [
            ["CalendarEvent/query", { "ids": [] }, "q0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![resp]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .destroy_calendar_events("acct", &["e1".to_string()], "u", &pw)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no method response"), "{err:?}");
    }

    /// A `CalendarEvent/set` response that confirms every requested id in
    /// `destroyed` is the one success shape.
    #[tokio::test]
    async fn destroy_calendar_events_succeeds_only_when_confirmed() {
        let resp = json!({ "methodResponses": [
            ["CalendarEvent/set", { "destroyed": ["e1", "e2"] }, "es0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![resp]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        client
            .destroy_calendar_events("acct", &["e1".to_string(), "e2".to_string()], "u", &pw)
            .await
            .unwrap();
    }

    #[test]
    fn chunk_ids_splits_into_conforming_batches() {
        let ids: Vec<String> = (0..5).map(|i| format!("id{i}")).collect();
        let chunks = chunk_ids(&ids, 2);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0], &ids[0..2]);
        assert_eq!(chunks[1], &ids[2..4]);
        assert_eq!(chunks[2], &ids[4..5]);
    }

    #[test]
    fn chunk_ids_exact_multiple_has_no_empty_tail() {
        let ids: Vec<String> = (0..4).map(|i| format!("id{i}")).collect();
        let chunks = chunk_ids(&ids, 2);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 2);
        assert_eq!(chunks[1].len(), 2);
    }

    #[test]
    fn chunk_ids_cap_at_or_above_len_is_one_chunk() {
        let ids: Vec<String> = (0..3).map(|i| format!("id{i}")).collect();
        assert_eq!(chunk_ids(&ids, 3).len(), 1);
        assert_eq!(chunk_ids(&ids, 500).len(), 1);
        // An empty id list yields no chunk at all (callers short-circuit, but
        // the helper must not fabricate a request for zero ids).
        assert!(chunk_ids(&[], 500).is_empty());
    }

    #[test]
    fn chunk_ids_zero_cap_is_clamped_to_one() {
        // A server advertising `0` must not make the helper spin: clamp to 1.
        let ids: Vec<String> = (0..3).map(|i| format!("id{i}")).collect();
        let chunks = chunk_ids(&ids, 0);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.len() == 1));
    }

    #[test]
    fn session_max_objects_in_get_reads_advertised_cap() {
        let mut session: JmapSession =
            serde_json::from_value(session_json("http://x")).expect("session");
        assert_eq!(
            session_max_objects_in_get(&session),
            DEFAULT_MAX_OBJECTS_IN_GET,
            "absent core capability falls back to the default"
        );
        session.capabilities.insert(
            JMAP_CORE_CAPABILITY.to_string(),
            json!({ "maxObjectsInGet": 250 }),
        );
        assert_eq!(session_max_objects_in_get(&session), 250);
        session.capabilities.insert(
            JMAP_CORE_CAPABILITY.to_string(),
            json!({ "maxObjectsInGet": 0 }),
        );
        assert_eq!(
            session_max_objects_in_get(&session),
            1,
            "an advertised zero is treated as one"
        );
        session.capabilities.insert(
            JMAP_CORE_CAPABILITY.to_string(),
            json!({ "maxSizeRequest": 1000 }),
        );
        assert_eq!(
            session_max_objects_in_get(&session),
            DEFAULT_MAX_OBJECTS_IN_GET,
            "a core capability without the value falls back to the default"
        );
    }

    /// State shared with the capped stub server: the session base URL, the
    /// advertised `maxObjectsInGet`, the recorded request bodies, and any ids
    /// whose containing chunk must be answered with a method-level error.
    #[derive(Clone)]
    struct CappedStubState {
        base: String,
        max: usize,
        recorded: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        error_ids: Vec<String>,
    }

    /// Stub JMAP server that enforces `maxObjectsInGet` on the explicit-`ids`
    /// `.../get` methods exactly as Stalwart does: an over-cap id array is
    /// answered with the RFC 8620 §3.6.2 `requestTooLarge` error and no data.
    /// A client that does not chunk therefore cannot retrieve the objects.
    /// Records every request body so the test can assert batch sizes.
    async fn spawn_capped_get_stub(
        max_objects_in_get: usize,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        spawn_capped_get_stub_with_errors(max_objects_in_get, Vec::new()).await
    }

    /// As [`spawn_capped_get_stub`], but any request whose `ids` array contains
    /// one of `error_ids` is answered with a method-level `serverFail` error
    /// (RFC 8620 §3.6.2) instead of a `list`. Used to prove that a *later*
    /// chunk failing after earlier chunks succeeded surfaces as `Err`.
    async fn spawn_capped_get_stub_with_errors(
        max_objects_in_get: usize,
        error_ids: Vec<String>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        use axum::routing::{get, post};
        use std::sync::{Arc, Mutex};

        async fn session(
            axum::Extension(state): axum::Extension<CappedStubState>,
        ) -> axum::Json<Value> {
            let mut s = session_json(&state.base);
            s["capabilities"] = json!({
                JMAP_CORE_CAPABILITY: { "maxObjectsInGet": state.max },
            });
            axum::Json(s)
        }
        async fn api(
            axum::Extension(state): axum::Extension<CappedStubState>,
            axum::Json(body): axum::Json<Value>,
        ) -> axum::Json<Value> {
            let max = state.max;
            state.recorded.lock().unwrap().push(body.clone());
            let calls = body
                .get("methodCalls")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            let mut responses = Vec::new();
            for call in calls {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("x");
                let ids: Vec<&str> = args
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                if ids.iter().any(|i| state.error_ids.iter().any(|e| e == i)) {
                    responses.push(json!([
                        "error",
                        { "type": "serverFail", "description": "injected failure" },
                        id
                    ]));
                    continue;
                }
                if ids.len() > max {
                    responses.push(json!([
                        "error",
                        { "type": "requestTooLarge", "description": "too many ids" },
                        id
                    ]));
                    continue;
                }
                let list: Vec<Value> = ids
                    .iter()
                    .map(|id| match name {
                        "CalendarEvent/get" => json!({
                            "id": id,
                            "uid": format!("uid-{id}"),
                            "title": "Event",
                            "start": "2026-01-05T09:00:00",
                            "timeZone": "Etc/UTC",
                            "duration": "PT1H",
                            "iCalendar": { "name": "vevent" }
                        }),
                        _ => json!({ "id": id, "mailboxIds": { "inbox": true } }),
                    })
                    .collect();
                if name == "Email/set" {
                    let updated: serde_json::Map<String, Value> = args
                        .get("update")
                        .and_then(|v| v.as_object())
                        .map(|o| o.keys().map(|k| (k.clone(), Value::Null)).collect())
                        .unwrap_or_default();
                    responses.push(json!([name, { "accountId": "acct", "updated": updated }, id]));
                } else {
                    responses.push(json!([
                        name,
                        { "accountId": "acct", "state": "s", "list": list, "notFound": [] },
                        id
                    ]));
                }
            }
            axum::Json(json!({ "methodResponses": responses }))
        }

        let recorded = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(CappedStubState {
                base: base.clone(),
                max: max_objects_in_get,
                recorded: recorded.clone(),
                error_ids,
            }))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, recorded)
    }

    /// Every `ids` array in a recorded request for `method` must respect the
    /// cap, and the number of such requests must equal `expected_requests`.
    fn assert_ids_batches(
        recorded: &[Value],
        method: &str,
        cap: usize,
        expected_requests: usize,
    ) -> usize {
        let mut seen = 0;
        for body in recorded {
            let calls = body
                .get("methodCalls")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            for call in calls {
                if call.get(0).and_then(|v| v.as_str()) != Some(method) {
                    continue;
                }
                let n = call
                    .get(1)
                    .and_then(|a| a.get("ids"))
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                assert!(
                    n <= cap,
                    "request for {method} sent {n} ids, over the {cap} cap"
                );
                seen += 1;
            }
        }
        assert_eq!(
            seen, expected_requests,
            "{method} must be issued once per conforming batch"
        );
        seen
    }

    #[tokio::test]
    async fn get_emails_chunks_over_max_objects_in_get() {
        // Cap of 2 with 5 ids: an unchunked request would be rejected whole.
        let (base, recorded) = spawn_capped_get_stub(2).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
        let emails = client
            .get_emails("acct", &ids, None, "u", &pw, false)
            .await
            .expect("chunked get must succeed");
        assert_eq!(emails.len(), 5, "every id must be delivered");
        let rec = recorded.lock().unwrap().clone();
        assert_ids_batches(&rec, "Email/get", 2, 3);
    }

    #[tokio::test]
    async fn get_emails_single_request_when_under_cap() {
        let (base, recorded) = spawn_capped_get_stub(500).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
        let emails = client
            .get_emails("acct", &ids, None, "u", &pw, false)
            .await
            .expect("under-cap get must succeed");
        assert_eq!(emails.len(), 5);
        let rec = recorded.lock().unwrap().clone();
        assert_ids_batches(&rec, "Email/get", 500, 1);
    }

    #[tokio::test]
    async fn get_emails_empty_ids_makes_no_request() {
        let (base, recorded) = spawn_capped_get_stub(2).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let emails = client
            .get_emails("acct", &[], None, "u", &pw, false)
            .await
            .expect("empty id list is a no-op");
        assert!(emails.is_empty());
        assert!(
            recorded.lock().unwrap().is_empty(),
            "an empty id list must not issue a JMAP request"
        );
    }

    #[tokio::test]
    async fn get_calendar_events_chunks_over_max_objects_in_get() {
        let (base, recorded) = spawn_capped_get_stub(2).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let ids: Vec<String> = (0..5).map(|i| format!("e{i}")).collect();
        let map = client
            .get_calendar_events("acct", &ids, None, "u", &pw)
            .await
            .expect("chunked calendar get must succeed");
        assert_eq!(map.len(), 5, "every event must be delivered");
        for id in &ids {
            assert!(map.contains_key(id), "missing event {id}");
        }
        let rec = recorded.lock().unwrap().clone();
        assert_ids_batches(&rec, "CalendarEvent/get", 2, 3);
    }

    #[tokio::test]
    async fn get_calendar_events_errors_on_method_error_chunk() {
        // A chunk answered with a method-level error must fail the whole call,
        // not silently drop those events into an incomplete `Ok` map (which
        // would make the EWS/sync callers skip events instead of falling back
        // to CalDAV). Cap 2 with 5 ids → 3 chunks; the 3rd chunk carries `e4`.
        let (base, _recorded) = spawn_capped_get_stub_with_errors(2, vec!["e4".to_string()]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let ids: Vec<String> = (0..5).map(|i| format!("e{i}")).collect();
        let result = client
            .get_calendar_events("acct", &ids, None, "u", &pw)
            .await;
        assert!(
            result.is_err(),
            "a method-level error on any chunk must surface as Err"
        );
    }

    #[tokio::test]
    async fn get_emails_errors_on_method_error_chunk() {
        // The push monitor relies on this: a later failing chunk must be an
        // error (so it does not advance the change state), never an empty Ok.
        let (base, _recorded) = spawn_capped_get_stub_with_errors(2, vec!["m4".to_string()]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
        let result = client.get_emails("acct", &ids, None, "u", &pw, false).await;
        assert!(
            result.is_err(),
            "a method-level error on any chunk must surface as Err"
        );
    }

    #[tokio::test]
    async fn move_emails_chunks_over_max_objects_in_get() {
        // move_emails reads current mailboxIds with an explicit id list, so it
        // is subject to the same cap as any other Email/get.
        let (base, recorded) = spawn_capped_get_stub(2).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let ids: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
        let moved = client
            .move_emails("acct", &ids, "archive", "u", &pw)
            .await
            .expect("chunked move must succeed");
        assert_eq!(moved, 5, "every email must be moved");
        let rec = recorded.lock().unwrap().clone();
        assert_ids_batches(&rec, "Email/get", 2, 3);
    }

    /// `calendar_event_etag` is content-addressed: identical content yields the
    /// same token regardless of key order, a content change yields a new one,
    /// and a server-provided `@etag` wins over the hash (finding #6).
    #[test]
    fn calendar_event_etag_is_stable_and_content_addressed() {
        let a = json!({ "title": "X", "start": "2026-01-05T09:00:00", "duration": "PT1H" });
        // Same content, different key insertion order: serde_json::Value::Object
        // is BTreeMap-backed, so the canonical form (and thus the hash) matches.
        let b = json!({ "duration": "PT1H", "start": "2026-01-05T09:00:00", "title": "X" });
        let ea = calendar_event_etag(&a, None);
        assert_eq!(ea, calendar_event_etag(&b, None), "order-insensitive");
        assert_eq!(ea.len(), 32, "first 16 bytes as hex");

        let changed = json!({ "title": "Y", "start": "2026-01-05T09:00:00", "duration": "PT1H" });
        assert_ne!(ea, calendar_event_etag(&changed, None), "content change");

        // A server-provided etag wins, with surrounding quotes trimmed.
        assert_eq!(calendar_event_etag(&a, Some("\"abc\"")), "abc");
        // An empty/whitespace server etag falls back to the hash.
        assert_eq!(calendar_event_etag(&a, Some("  ")), ea);
    }

    /// Draining `CalendarEvent/changes` follows `hasMoreChanges` until the
    /// final page and returns the FINAL `newState` (finding #5). Storing an
    /// intermediate state would make the next delta skip the undrained pages.
    #[tokio::test]
    async fn accumulate_calendar_changes_drains_has_more_changes() {
        let page1 = json!({ "methodResponses": [
            ["CalendarEvent/changes", {
                "accountId": "acct", "oldState": "s0", "newState": "s1",
                "hasMoreChanges": true,
                "created": ["a", "b"], "updated": [], "destroyed": []
            }, "cc0"]
        ]});
        let page2 = json!({ "methodResponses": [
            ["CalendarEvent/changes", {
                "accountId": "acct", "oldState": "s1", "newState": "s2",
                "hasMoreChanges": false,
                "created": ["c"], "updated": ["d"], "destroyed": ["e"]
            }, "cc0"]
        ]});
        let (base, recorded) = spawn_recording_stub(vec![page1, page2]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let changes = client
            .accumulate_calendar_changes("acct", "s0", "u", &pw)
            .await
            .expect("drain must succeed");
        assert_eq!(changes.created, vec!["a", "b", "c"]);
        assert_eq!(changes.updated, vec!["d"]);
        assert_eq!(changes.destroyed, vec!["e"]);
        assert_eq!(
            changes.new_state, "s2",
            "final state, never an intermediate"
        );
        assert!(!changes.has_more_changes);
        let rec = recorded.lock().unwrap().clone();
        assert_eq!(rec.len(), 2, "both pages drained");
        assert!(
            rec[0].to_string().contains("\"maxChanges\":500"),
            "pages are bounded by maxChanges: {}",
            rec[0]
        );
    }

    /// An id created on one page and destroyed on a later one nets to a
    /// deletion, and duplicate ids collapse to a single occurrence.
    #[tokio::test]
    async fn accumulate_calendar_changes_destroyed_wins_and_dedupes() {
        let page1 = json!({ "methodResponses": [
            ["CalendarEvent/changes", {
                "accountId": "acct", "oldState": "s0", "newState": "s1",
                "hasMoreChanges": true,
                "created": ["a", "a", "b"], "updated": [], "destroyed": []
            }, "cc0"]
        ]});
        let page2 = json!({ "methodResponses": [
            ["CalendarEvent/changes", {
                "accountId": "acct", "oldState": "s1", "newState": "s2",
                "hasMoreChanges": false,
                "created": [], "updated": ["b"], "destroyed": ["b"]
            }, "cc0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![page1, page2]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let changes = client
            .accumulate_calendar_changes("acct", "s0", "u", &pw)
            .await
            .expect("drain must succeed");
        // `a` was created twice → one occurrence. `b` was created then updated
        // then destroyed → it is a deletion only.
        assert_eq!(changes.created, vec!["a"]);
        assert!(changes.updated.is_empty(), "b is a deletion, not an update");
        assert_eq!(changes.destroyed, vec!["b"]);
        assert_eq!(changes.new_state, "s2");
    }

    /// A `cannotCalculateChanges` method error surfaces as a typed error so the
    /// sync path can re-prime from a full query instead of falling back to
    /// CalDAV (finding #7).
    #[tokio::test]
    async fn accumulate_calendar_changes_surfaces_cannot_calculate_changes() {
        let err_page = json!({ "methodResponses": [
            ["error", { "type": "cannotCalculateChanges", "description": "too old" }, "cc0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![err_page]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .accumulate_calendar_changes("acct", "stale", "u", &pw)
            .await
            .expect_err("cannotCalculateChanges must surface as Err");
        assert!(
            err.downcast_ref::<CannotCalculateChanges>().is_some(),
            "must be typed CannotCalculateChanges: {err:?}"
        );
    }

    /// A `CalendarEvent/changes` response with no `newState` is unusable: the
    /// token the caller would store is empty, so it is treated as
    /// `cannotCalculateChanges` to force a re-prime rather than persisting a
    /// token that skips changes (finding #7).
    #[tokio::test]
    async fn accumulate_calendar_changes_missing_new_state_is_cannot_calculate() {
        let no_state = json!({ "methodResponses": [
            ["CalendarEvent/changes", {
                "accountId": "acct", "oldState": "s0",
                "created": ["a"], "updated": [], "destroyed": []
            }, "cc0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![no_state]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .accumulate_calendar_changes("acct", "s0", "u", &pw)
            .await
            .expect_err("missing newState must surface as Err");
        assert!(
            err.downcast_ref::<CannotCalculateChanges>().is_some(),
            "must be typed CannotCalculateChanges: {err:?}"
        );
    }

    /// A Stalwart `Email/queryChanges` method error is a SEPARATE `error`
    /// response (RFC 8620 §3.6.2), not a field on the method's own response.
    /// An unresumable `sinceQueryState` comes back as `invalidArguments`; it
    /// must downcast to `CannotCalculateChanges` so the EAS/EWS delta re-primes
    /// from a full snapshot instead of freezing the feed.
    #[tokio::test]
    async fn query_email_changes_invalid_arguments_surfaces_cannot_calculate() {
        let err_page = json!({ "methodResponses": [
            ["error", { "type": "invalidArguments", "description": "invalid JMAP State" }, "qc0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![err_page]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .query_email_changes("acct", "mbx", "stale", "u", &pw, None)
            .await
            .expect_err("invalidArguments must surface as Err");
        assert!(
            err.downcast_ref::<CannotCalculateChanges>().is_some(),
            "must be typed CannotCalculateChanges: {err:?}"
        );
    }

    /// A `cannotCalculateChanges` method error maps the same way.
    #[tokio::test]
    async fn query_email_changes_cannot_calculate_surfaces_typed_error() {
        let err_page = json!({ "methodResponses": [
            ["error", { "type": "cannotCalculateChanges", "description": "too old" }, "qc0"]
        ]});
        let (base, _rec) = spawn_recording_stub(vec![err_page]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .query_email_changes("acct", "mbx", "stale", "u", &pw, None)
            .await
            .expect_err("cannotCalculateChanges must surface as Err");
        assert!(
            err.downcast_ref::<CannotCalculateChanges>().is_some(),
            "must be typed CannotCalculateChanges: {err:?}"
        );
    }

    /// A successful mailbox-scoped page: `added` → created, `removed` →
    /// destroyed, and the wire call carries the `inMailbox` filter and the
    /// caller's `maxChanges`.
    #[tokio::test]
    async fn query_email_changes_scopes_to_mailbox_and_classifies() {
        let page = json!({ "methodResponses": [
            ["Email/queryChanges", {
                "accountId": "acct", "oldQueryState": "s0", "newQueryState": "s1",
                "added": [{"id": "m1", "index": 0}], "removed": ["m2"]
            }, "qc0"]
        ]});
        let (base, rec) = spawn_recording_stub(vec![page]).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_email_changes("acct", "mbx-inbox", "s0", "u", &pw, Some(25))
            .await
            .expect("queryChanges must succeed");
        assert_eq!(result.created, vec!["m1"]);
        assert_eq!(result.destroyed, vec!["m2"]);
        assert_eq!(result.new_state, "s1");
        let sent = rec.lock().unwrap();
        let args = &sent[0]["methodCalls"][0][1];
        assert_eq!(args["filter"]["inMailbox"], "mbx-inbox");
        assert_eq!(args["sinceQueryState"], "s0");
        assert_eq!(args["maxChanges"], 25);
    }

    /// The initial prime captures the `CalendarEvent/get` data-type `state` —
    /// the token `CalendarEvent/changes` accepts — rather than the query's
    /// `queryState` (finding #7).
    #[tokio::test]
    async fn query_calendar_events_captures_get_state() {
        let response = json!({
            "methodResponses": [
                ["CalendarEvent/query", { "ids": ["e1"], "total": 1, "queryState": "query-7" }, "eq0"],
                ["CalendarEvent/get", { "state": "get-9", "list": [
                    { "id": "e1", "uid": "u1", "title": "Good", "start": "2026-01-05T09:00:00",
                      "timeZone": "Etc/UTC", "duration": "PT1H", "iCalendar": {"name":"vevent"} }
                ] }, "eg0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_calendar_events(QueryCalendarEventsParams {
                account_id: "acct",
                calendar_id: None,
                start: "2026-01-01T00:00:00Z",
                end: "2027-01-01T00:00:00Z",
                position: 0,
                limit: 100,
                username: "u",
                password: &pw,
            })
            .await
            .expect("query must succeed");
        assert_eq!(result.state, "get-9", "the data-type state, not queryState");
        assert_eq!(result.query_state, "query-7");
    }

    /// A query that returned ids whose messages ALL vanished before the
    /// back-referenced `Email/get` (an empty `list`) is NOT an empty mailbox:
    /// returning an empty success would let an initial sync store the
    /// pre-removal query state as the delta base and permanently skip the
    /// undelivered tail behind it. The call must FAIL so the caller retries.
    #[tokio::test]
    async fn query_emails_fails_when_query_ids_vanish_before_get() {
        let response = json!({
            "methodResponses": [
                ["Email/query", { "ids": ["m1", "m2"], "total": 3, "queryState": "q-1", "position": 0 }, "q0"],
                ["Email/get", { "state": "s1", "list": [] }, "g0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .query_emails(QueryEmailsParams {
                account_id: "a",
                filter: Some(json!({"inMailbox": "mbx-inbox"})),
                sort: None,
                position: 0,
                limit: 100,
                anchor: None,
                anchor_offset: 0,
                username: "u",
                password: &pw,
            })
            .await
            .expect_err(
                "a query whose ids all vanished before Email/get must fail, not answer empty",
            );
        assert!(
            err.to_string().contains("did not account for queried id"),
            "{err}"
        );
    }

    /// A query that genuinely returns NO ids (an empty mailbox) is a legitimate
    /// empty result and must NOT be treated as the vanished-ids failure.
    #[tokio::test]
    async fn query_emails_allows_genuinely_empty_query() {
        let response = json!({
            "methodResponses": [
                ["Email/query", { "ids": [], "total": 0, "queryState": "q-0", "position": 0 }, "q0"],
                ["Email/get", { "state": "s0", "list": [] }, "g0"]
            ]
        });
        let base = spawn_stub_jmap_api_server(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_emails(QueryEmailsParams {
                account_id: "a",
                filter: Some(json!({"inMailbox": "mbx-inbox"})),
                sort: None,
                position: 0,
                limit: 100,
                anchor: None,
                anchor_offset: 0,
                username: "u",
                password: &pw,
            })
            .await
            .expect("an empty query is a legitimate empty result");
        assert!(result.emails.is_empty());
    }

    /// Spawn a stub JMAP server whose `Mailbox/set` `destroy` reply is the
    /// supplied scripted `methodResponses` entry, so the `destroy_mailbox`
    /// outcome mapping can be driven directly.
    async fn spawn_mailbox_set_stub(api_response: Value) -> String {
        spawn_stub_jmap_api_server(api_response).await
    }

    #[tokio::test]
    async fn destroy_mailbox_reports_destroyed() {
        let response = json!({
            "methodResponses": [
                ["Mailbox/set", { "accountId": "a", "destroyed": ["mb-1"] }, "ms2"]
            ]
        });
        let base = spawn_mailbox_set_stub(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let outcome = client
            .destroy_mailbox("a", "mb-1", true, "u", &pw)
            .await
            .unwrap();
        assert_eq!(outcome, MailboxDestroyOutcome::Destroyed);
    }

    #[tokio::test]
    async fn destroy_mailbox_maps_notfound_to_already_gone() {
        // RFC 8620 §5.3: a destroy of an id that cannot be found is rejected
        // with the `notFound` SetError. That is the desired end state, so the
        // outcome is `AlreadyGone`, not an error and not a refusal.
        let response = json!({
            "methodResponses": [
                ["Mailbox/set", {
                    "accountId": "a",
                    "notDestroyed": { "mb-1": { "type": "notFound" } }
                }, "ms2"]
            ]
        });
        let base = spawn_mailbox_set_stub(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let outcome = client
            .destroy_mailbox("a", "mb-1", true, "u", &pw)
            .await
            .unwrap();
        assert_eq!(outcome, MailboxDestroyOutcome::AlreadyGone);
    }

    #[tokio::test]
    async fn destroy_mailbox_maps_mailbox_has_email_to_refused() {
        // RFC 8621 §2.5: a non-empty mailbox without `onDestroyRemoveEmails`
        // is rejected with `mailboxHasEmail`. That is a refusal — the mailbox
        // still exists — and must not be mistaken for a completed delete.
        let response = json!({
            "methodResponses": [
                ["Mailbox/set", {
                    "accountId": "a",
                    "notDestroyed": { "mb-1": { "type": "mailboxHasEmail" } }
                }, "ms2"]
            ]
        });
        let base = spawn_mailbox_set_stub(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let outcome = client
            .destroy_mailbox("a", "mb-1", false, "u", &pw)
            .await
            .unwrap();
        assert_eq!(outcome, MailboxDestroyOutcome::Refused);
    }

    #[tokio::test]
    async fn destroy_mailbox_errors_on_method_error() {
        // RFC 8620 §3.6.2: a method-level error is a separate `error` response.
        // It must be a hard error, never `Ok(false)`.
        let response = json!({
            "methodResponses": [
                ["error", { "type": "serverFail", "description": "boom" }, "ms2"]
            ]
        });
        let base = spawn_mailbox_set_stub(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .destroy_mailbox("a", "mb-1", true, "u", &pw)
            .await
            .expect_err("a method-level error must be a hard error");
        assert!(err.to_string().contains("method error"), "{err}");
    }

    #[tokio::test]
    async fn destroy_mailbox_errors_when_destroyed_missing() {
        // A `Mailbox/set` result without a `destroyed` array is malformed and
        // must be a hard error rather than silently reported as not-destroyed.
        let response = json!({
            "methodResponses": [
                ["Mailbox/set", { "accountId": "a" }, "ms2"]
            ]
        });
        let base = spawn_mailbox_set_stub(response).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .destroy_mailbox("a", "mb-1", true, "u", &pw)
            .await
            .expect_err("a missing `destroyed` must be a hard error");
        assert!(err.to_string().contains("missing `destroyed`"), "{err}");
    }

    /// Spawn a stub JMAP server whose `Mailbox/query` honours `position`/`limit`
    /// over a fixed id list (clamped to `page_cap`) so `query_all_mailboxes`
    /// pagination can be exercised, and whose `Mailbox/get` echoes the queried
    /// ids with a `parentId` derived from the id suffix. `get_cap` advertises
    /// the session's `maxObjectsInGet`; the stub REJECTS a `Mailbox/get` whose
    /// id list exceeds it (RFC 8620 §5.3 `requestTooLarge`), so a page bounded
    /// only by the query cap would fail the walk.
    async fn spawn_paged_mailbox_stub(
        total: usize,
        page_cap: usize,
    ) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>) {
        spawn_paged_mailbox_stub_with_get_cap(total, page_cap, DEFAULT_MAX_OBJECTS_IN_GET).await
    }

    async fn spawn_paged_mailbox_stub_with_get_cap(
        total: usize,
        page_cap: usize,
        get_cap: usize,
    ) -> (String, std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>) {
        use axum::routing::{get, post};

        #[derive(Clone)]
        struct PagedCtl {
            base: String,
            total: usize,
            page_cap: usize,
            get_cap: usize,
            queries: std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>,
        }

        async fn session(axum::Extension(ctl): axum::Extension<PagedCtl>) -> axum::Json<Value> {
            let mut s = session_json(&ctl.base);
            s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
            s["capabilities"] = json!({
                JMAP_CORE_CAPABILITY: { "maxObjectsInGet": ctl.get_cap }
            });
            axum::Json(s)
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<PagedCtl>,
            body: String,
        ) -> axum::Json<Value> {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            let mut last_query_ids: Vec<String> = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => {
                        let position =
                            args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let limit =
                            args.get("limit").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        ctl.queries.lock().await.push(position as u64);
                        // The server clamps the requested limit to its own cap.
                        let eff = limit.min(ctl.page_cap).max(1);
                        let end = (position + eff).min(ctl.total);
                        last_query_ids = (position..end).map(|i| format!("mb-{i}")).collect();
                        json!({
                            "accountId": "a",
                            "ids": last_query_ids,
                            "total": ctl.total,
                            "position": position,
                        })
                    }
                    "Mailbox/get" => {
                        // RFC 8620 §5.3: the back-referenced id list is an
                        // ordinary argument, so a page larger than
                        // `maxObjectsInGet` is rejected whole with a method-level
                        // error.
                        if last_query_ids.len() > ctl.get_cap {
                            responses.push(json!([
                                "error",
                                {"type": "requestTooLarge"},
                                cid
                            ]));
                            continue;
                        }
                        let list: Vec<Value> = last_query_ids
                            .iter()
                            .map(|id| json!({ "id": id, "name": id, "parentId": Value::Null }))
                            .collect();
                        json!({ "accountId": "a", "list": list })
                    }
                    _ => json!({ "accountId": "a" }),
                };
                responses.push(json!([name, result, cid]));
            }
            axum::Json(json!({ "methodResponses": responses, "sessionState": "s" }))
        }

        let queries = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let ctl = PagedCtl {
            base: base.clone(),
            total,
            page_cap,
            get_cap,
            queries: queries.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, queries)
    }

    #[tokio::test]
    async fn query_all_mailboxes_pages_until_exhausted() {
        // 1200 mailboxes with a server page cap of 500: the walk must issue
        // three pages (0, 500, 1000) and return every mailbox.
        let (base, queries) = spawn_paged_mailbox_stub(1200, 500).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_all_mailboxes("u", &pw)
            .await
            .expect("paged walk must succeed");
        assert_eq!(result.mailboxes.len(), 1200);
        assert_eq!(result.total, 1200);
        assert_eq!(
            *queries.lock().await,
            vec![0, 500, 1000],
            "the walk must page at the server's effective limit"
        );
    }

    #[tokio::test]
    async fn query_all_mailboxes_single_page_when_under_cap() {
        let (base, queries) = spawn_paged_mailbox_stub(10, 500).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_all_mailboxes("u", &pw)
            .await
            .expect("single-page walk must succeed");
        assert_eq!(result.mailboxes.len(), 10);
        assert_eq!(*queries.lock().await, vec![0], "one page suffices");
    }

    #[tokio::test]
    async fn query_all_mailboxes_pages_when_server_clamps_limit() {
        // The server clamps every page to 200 (< the requested 500). A "short
        // page means done" heuristic would stop after one page; the walk must
        // instead use the requested `total` and page until it is reached.
        let (base, queries) = spawn_paged_mailbox_stub(1200, 200).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_all_mailboxes("u", &pw)
            .await
            .expect("clamped walk must succeed");
        assert_eq!(result.mailboxes.len(), 1200);
        assert_eq!(
            *queries.lock().await,
            vec![0, 200, 400, 600, 800, 1000],
            "the walk must not stop at the first short page"
        );
    }

    /// RFC 8620 §5.3/§5.5: a page bounded only by the query page size would
    /// exceed a smaller advertised `maxObjectsInGet` on the back-referenced
    /// `Mailbox/get`, which the server rejects whole (`requestTooLarge`),
    /// failing the walk. The page must be the SMALLER of the two limits.
    #[tokio::test]
    async fn query_all_mailboxes_bounds_page_by_max_objects_in_get() {
        // Query cap 500 but a get cap of 256: each page must be <= 256, else the
        // stub rejects the get and the walk errors.
        let (base, queries) = spawn_paged_mailbox_stub_with_get_cap(600, 500, 256).await;
        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let result = client
            .query_all_mailboxes("u", &pw)
            .await
            .expect("the walk must page within maxObjectsInGet");
        assert_eq!(result.mailboxes.len(), 600);
        assert_eq!(
            *queries.lock().await,
            vec![0, 256, 512],
            "each page must be bounded by the advertised get limit"
        );
    }

    /// RFC 8620 §5.5: a `Mailbox/query` whose `queryState` changes between
    /// pages is NOT a single consistent result set — the walk must fail rather
    /// than return a partial inventory a caller could mistake for complete
    /// (which would prune a live folder's mapping in
    /// `reconcile_deferred_folder_prunes`).
    #[tokio::test]
    async fn query_all_mailboxes_rejects_query_state_change_mid_walk() {
        use axum::routing::{get, post};

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }
        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            let mut s = session_json(&ctl.base);
            s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
            axum::Json(s)
        }
        async fn api(body: String) -> axum::Json<Value> {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            let mut last_ids: Vec<String> = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => {
                        let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                        // A DIFFERENT queryState per page — the walk must abort.
                        let state = format!("state-{position}");
                        let end = position + 2;
                        last_ids = (position..end).map(|i| format!("mb-{i}")).collect();
                        json!({
                            "accountId": "a",
                            "ids": last_ids,
                            "total": 6,
                            "position": position,
                            "queryState": state,
                        })
                    }
                    "Mailbox/get" => {
                        let list: Vec<Value> = last_ids
                            .iter()
                            .map(|id| json!({ "id": id, "name": id, "parentId": Value::Null }))
                            .collect();
                        json!({ "accountId": "a", "list": list })
                    }
                    _ => json!({ "accountId": "a" }),
                };
                responses.push(json!([name, result, cid]));
            }
            axum::Json(json!({ "methodResponses": responses, "sessionState": "s" }))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let err = client
            .query_all_mailboxes("u", &pw)
            .await
            .expect_err("a mid-walk queryState change must fail the walk");
        assert!(err.to_string().contains("state changed"), "{err}");
    }

    /// A `Mailbox/get` whose `list` cannot be deserialized must FAIL the walk
    /// rather than contribute an empty page: `reconcile_deferred_folder_prunes`
    /// treats the returned set as the authoritative live hierarchy, so a
    /// silently-dropped page would prune (and journal a false deletion for) a
    /// live mailbox it actually contained.
    #[tokio::test]
    async fn query_all_mailboxes_rejects_undecodable_list() {
        let err = query_all_mailboxes_with_get(json!({
            "accountId": "a",
            "list": [{ "id": 5, "name": "bad" }],
        }))
        .await
        .expect_err("an undecodable mailbox list must fail the walk");
        assert!(
            err.to_string().contains("undecodable mailbox list"),
            "{err}"
        );
    }

    /// A `Mailbox/get` with no `list` array at all must FAIL the walk, not be
    /// read as an empty page.
    #[tokio::test]
    async fn query_all_mailboxes_rejects_missing_list() {
        let err = query_all_mailboxes_with_get(json!({ "accountId": "a" }))
            .await
            .expect_err("a missing mailbox list must fail the walk");
        assert!(err.to_string().contains("missing its `list`"), "{err}");
    }

    /// A `Mailbox/get` entry without a usable id cannot be matched against a
    /// pending prune, so a live mailbox would look absent and be pruned. Reject
    /// the whole walk.
    #[tokio::test]
    async fn query_all_mailboxes_rejects_mailbox_without_id() {
        let err = query_all_mailboxes_with_get(json!({
            "accountId": "a",
            "list": [{ "name": "no-id" }],
        }))
        .await
        .expect_err("an id-less mailbox must fail the walk");
        assert!(err.to_string().contains("without a usable id"), "{err}");
    }

    /// Drive `query_all_mailboxes` against a stub whose `Mailbox/get` returns
    /// exactly `get_result`, so the inventory-validation branches can be pinned.
    async fn query_all_mailboxes_with_get(get_result: Value) -> anyhow::Result<MailboxListResult> {
        use axum::routing::{get, post};

        #[derive(Clone)]
        struct Ctl {
            base: String,
            get_result: Value,
        }
        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            let mut s = session_json(&ctl.base);
            s["primaryAccounts"] = json!({ "urn:ietf:params:jmap:mail": "a" });
            axum::Json(s)
        }
        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::Json<Value> {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    // One live mailbox A, so the walk issues a `Mailbox/get`.
                    "Mailbox/query" => json!({
                        "accountId": "a",
                        "ids": ["mb-a"],
                        "total": 1,
                        "position": 0,
                        "queryState": "q",
                    }),
                    "Mailbox/get" => ctl.get_result.clone(),
                    _ => json!({ "accountId": "a" }),
                };
                responses.push(json!([name, result, cid]));
            }
            axum::Json(json!({ "methodResponses": responses, "sessionState": "s" }))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let ctl = Ctl {
            base: base.clone(),
            get_result,
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        client.query_all_mailboxes("u", &pw).await
    }

    // --- submit_email: a send is confirmed only by `created.s0` ---
    //
    // RFC 8621 §7.5: `EmailSubmission/set` reports acceptance through
    // `created`. SendItem deletes the source draft on success, so an
    // UNCONFIRMED submission reported as success loses the message outright.

    /// Spawn a JMAP stub answering the submission batch. `mode` selects the
    /// `EmailSubmission/set` outcome: "confirmed" (`created.s0`), "empty"
    /// (`created: {}`), or "absent" (no `EmailSubmission/set` response at all).
    async fn spawn_submit_stub(mode: &'static str) -> String {
        use axum::routing::{get, post};
        use serde_json::{Value, json};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(mode: &'static str, body: String) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => {
                        let role = args
                            .get("filter")
                            .and_then(|f| f.get("role"))
                            .and_then(|r| r.as_str())
                            .unwrap_or("");
                        let ids = match role {
                            "drafts" => json!(["mb-drafts"]),
                            "sent" => json!(["mb-sent"]),
                            _ => json!([]),
                        };
                        json!({"accountId": "a", "ids": ids})
                    }
                    "Identity/get" => json!({
                        "accountId": "a",
                        "list": [{"id": "i1", "name": "U", "email": "u@example.com"}],
                    }),
                    "Email/set" => json!({
                        "accountId": "a",
                        "created": {"e0": {"id": "email-1"}},
                    }),
                    "EmailSubmission/set" => {
                        if mode == "absent" {
                            continue;
                        }
                        let created = if mode.starts_with("confirmed") {
                            json!({"s0": {"id": "sub-1"}})
                        } else {
                            json!({})
                        };
                        json!({"accountId": "a", "created": created})
                    }
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            // RFC 8620 §3.6.2 / RFC 8621 §7.5: the implicit `Email/set` that
            // files the submitted message into Sent reports under the SAME call
            // id, and its failure arrives as a method-level `error` entry. The
            // gateway must not treat that as "the send failed".
            if mode == "confirmed_implicit_error" {
                responses.push(json!([
                    "error",
                    {"type": "serverFail", "description": "Sent copy failed"},
                    "ess0"
                ]));
            } else if mode == "rejected_error" {
                responses
                    .retain(|r| r.get(0).and_then(|v| v.as_str()) != Some("EmailSubmission/set"));
                responses.push(json!([
                    "error",
                    {"type": "forbiddenToSend", "description": "no sending rights"},
                    "ess0"
                ]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(move |body: String| api(mode, body)))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// A method-level error arriving AFTER the submission was accepted (the
    /// implicit Sent-filing `Email/set`) must NOT fail the send: `send_email`
    /// would fall back to SMTP and deliver the message twice. An error with no
    /// confirmed submission is still a failure.
    #[tokio::test]
    async fn submit_email_confirmed_submission_survives_later_method_error() {
        let pw = SecretString::from("pw");
        let to = vec!["to@example.com".to_string()];
        let run = |base: String, pw: &'static SecretString, to: &'static [String]| async move {
            let client = JmapClient::new(&base).unwrap();
            client
                .submit_email(SubmitEmailParams {
                    account_id: "a",
                    from: "u@example.com",
                    to,
                    cc: &[],
                    bcc: &[],
                    subject: "s",
                    text_body: "t",
                    html_body: None,
                    in_reply_to: None,
                    references: None,
                    username: "u",
                    password: pw,
                })
                .await
        };
        let to: &'static [String] = Box::leak(to.into_boxed_slice());
        let pw: &'static SecretString = Box::leak(Box::new(pw));

        let base = spawn_submit_stub("confirmed_implicit_error").await;
        let id = run(base, pw, to)
            .await
            .expect("an accepted submission must not be re-sent");
        assert_eq!(id, "email-1");

        // No `created.s0` and an error entry: nothing was sent, so the caller
        // must fail (and may safely retry).
        let base = spawn_submit_stub("rejected_error").await;
        let err = run(base, pw, to)
            .await
            .expect_err("rejected send must fail");
        assert!(
            err.to_string().contains("forbiddenToSend"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn submit_email_requires_created_submission() {
        let pw = SecretString::from("pw");
        let to = vec!["to@example.com".to_string()];
        async fn run(base: String, pw: &SecretString, to: &[String]) -> anyhow::Result<String> {
            let client = JmapClient::new(&base).unwrap();
            client
                .submit_email(SubmitEmailParams {
                    account_id: "a",
                    from: "u@example.com",
                    to,
                    cc: &[],
                    bcc: &[],
                    subject: "s",
                    text_body: "t",
                    html_body: None,
                    in_reply_to: None,
                    references: None,
                    username: "u",
                    password: pw,
                })
                .await
        }

        let base = spawn_submit_stub("confirmed").await;
        let id = run(base, &pw, &to).await.expect("confirmed send");
        assert_eq!(id, "email-1");

        // `created: {}` — nothing was accepted, so nothing may be reported as
        // sent (SendItem would delete the draft and lose the message).
        let base = spawn_submit_stub("empty").await;
        let err = run(base, &pw, &to)
            .await
            .expect_err("empty created must fail");
        assert!(
            err.to_string().contains("did not confirm the submission"),
            "unexpected error: {err}"
        );

        // No `EmailSubmission/set` response at all is a malformed batch, not a
        // send (RFC 8620 §3.6.2).
        let base = spawn_submit_stub("absent").await;
        let err = run(base, &pw, &to)
            .await
            .expect_err("missing response must fail");
        assert!(
            err.to_string().contains("no method response"),
            "unexpected error: {err}"
        );
    }

    // ---- submit_existing_email: fail-closed send acknowledgment ----------

    fn is_submission_unconfirmed(e: &anyhow::Error) -> bool {
        e.downcast_ref::<super::SubmissionUnconfirmed>().is_some()
    }

    /// Spawn a JMAP stub for the submit-an-existing-draft batch. `mode` selects
    /// the `EmailSubmission/set` outcome; the returned counter counts the
    /// submission POSTs, so a test can assert the gateway never resubmitted.
    async fn spawn_submit_existing_stub(
        mode: &'static str,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use axum::body::Body;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicUsize, Ordering};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            mode: &'static str,
            counter: std::sync::Arc<AtomicUsize>,
            body: String,
        ) -> axum::response::Response {
            use axum::response::Response;
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let calls = req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let has_submission = calls
                .iter()
                .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("EmailSubmission/set"));
            if has_submission {
                counter.fetch_add(1, Ordering::SeqCst);
                if mode == "timeout" {
                    // Stall past the test client's short timeout: the request
                    // was written, so the outcome is UNKNOWN.
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                // Whole-response failures: the submission may have been
                // applied, so the classification must be UNCONFIRMED.
                match mode {
                    "status500" => {
                        return Response::builder()
                            .status(500)
                            .body(Body::from("backend down"))
                            .unwrap();
                    }
                    "malformed" => {
                        return Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(Body::from("{\"methodResponses\":"))
                            .unwrap();
                    }
                    "disconnect" => {
                        // Headers sent, then the body stream fails: a
                        // transport error AFTER the request was written.
                        let stream = futures_util::stream::once(async {
                            Err::<bytes::Bytes, std::io::Error>(std::io::Error::new(
                                std::io::ErrorKind::ConnectionReset,
                                "reset after write",
                            ))
                        });
                        return Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(Body::from_stream(stream))
                            .unwrap();
                    }
                    _ => {}
                }
            }
            let mut responses = Vec::new();
            for call in calls {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                if name == "EmailSubmission/set" {
                    match mode {
                        "absent" => {}
                        "not_created" => responses.push(json!([
                            "EmailSubmission/set",
                            {"accountId": "a", "notCreated": {"s0": {"type": "invalidProperties", "description": "bad"}}},
                            cid
                        ])),
                        "empty_created" => responses.push(json!([
                            "EmailSubmission/set",
                            {"accountId": "a", "created": {}},
                            cid
                        ])),
                        "method_error" => responses.push(json!([
                            "error",
                            {"type": "forbiddenToSend", "description": "no sending rights"},
                            cid
                        ])),
                        "partial" => responses.push(json!([
                            "error",
                            {"type": "serverPartialFail", "description": "partial"},
                            cid
                        ])),
                        _ => responses.push(json!([
                            "EmailSubmission/set",
                            {"accountId": "a", "created": {"s0": {"id": "sub-1"}}},
                            cid
                        ])),
                    }
                    continue;
                }
                let result = match name {
                    "Mailbox/query" => {
                        let role = args
                            .get("filter")
                            .and_then(|f| f.get("role"))
                            .and_then(|r| r.as_str())
                            .unwrap_or("");
                        let ids = match role {
                            "drafts" => json!(["mb-drafts"]),
                            "sent" => json!(["mb-sent"]),
                            _ => json!([]),
                        };
                        json!({"accountId": "a", "ids": ids})
                    }
                    "Identity/get" => json!({
                        "accountId": "a",
                        "list": [{"id": "i1", "name": "U", "email": "u@example.com"}],
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "list": [{
                            "id": "email-1",
                            "mailboxIds": {"mb-drafts": true},
                            "from": [{"email": "u@example.com"}],
                            "to": [{"email": "to@example.com"}],
                        }],
                    }),
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let counter = std::sync::Arc::new(AtomicUsize::new(0));
        let handler_counter = counter.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = axum::Router::new()
            .route("/session", get(session))
            .route(
                "/",
                post(move |body: String| api(mode, handler_counter.clone(), body)),
            )
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, counter)
    }

    async fn submit_existing(base: &str, pw: &SecretString) -> anyhow::Result<()> {
        let client = JmapClient::new(base).unwrap();
        client
            .submit_existing_email(
                "a",
                "email-1",
                "u@example.com",
                &["to@example.com".to_string()],
                "u",
                pw,
            )
            .await
    }

    #[tokio::test]
    async fn submit_existing_email_requires_created_s0() {
        let pw = SecretString::from("pw");

        let (base, calls) = spawn_submit_existing_stub("confirmed").await;
        submit_existing(&base, &pw).await.expect("confirmed send");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A definite `notCreated` is a rejection, not an unknown outcome: the
        // caller may safely retry.
        let (base, calls) = spawn_submit_existing_stub("not_created").await;
        let err = submit_existing(&base, &pw)
            .await
            .expect_err("notCreated must fail");
        assert!(!is_submission_unconfirmed(&err), "unexpected: {err}");
        assert!(
            err.to_string().contains("EmailSubmission/set failed"),
            "unexpected: {err}"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A method-level rejection (nothing was created) is definite too.
        let (base, _calls) = spawn_submit_existing_stub("method_error").await;
        let err = submit_existing(&base, &pw)
            .await
            .expect_err("method error must fail");
        assert!(!is_submission_unconfirmed(&err), "unexpected: {err}");
        assert!(
            err.to_string().contains("forbiddenToSend"),
            "unexpected: {err}"
        );

        // Every remaining outcome is UNKNOWN: reporting success would lose the
        // message, and a plain error would let a caller resubmit it twice.
        for mode in [
            "absent",
            "empty_created",
            "partial",
            "malformed",
            "status500",
            "disconnect",
        ] {
            let (base, _calls) = spawn_submit_existing_stub(mode).await;
            let err = submit_existing(&base, &pw).await.unwrap_err();
            assert!(
                is_submission_unconfirmed(&err),
                "mode {mode} must be unconfirmed, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn submit_existing_email_timeout_is_unconfirmed() {
        let pw = SecretString::from("pw");
        let (base, _calls) = spawn_submit_existing_stub("timeout").await;
        // A short HTTP timeout so the stalled submission does not wait the
        // production 30 s. A timeout is a transport failure AFTER the request
        // was written, so the outcome is UNKNOWN, never "not sent".
        let client =
            JmapClient::with_http_timeout(&base, std::time::Duration::from_millis(100)).unwrap();
        let err = client
            .submit_existing_email(
                "a",
                "email-1",
                "u@example.com",
                &["to@example.com".to_string()],
                "u",
                &pw,
            )
            .await
            .unwrap_err();
        assert!(is_submission_unconfirmed(&err), "unexpected: {err}");
    }

    /// The implicit Sent-filing `Email/set` shares the submission's call id
    /// and reports `updated` (often with `"created": null`). It must not blank
    /// the id the real create already captured, or the caller receives an
    /// empty server id for a sent message.
    #[test]
    fn submission_ack_implicit_update_does_not_blank_the_created_id() {
        let responses = vec![
            (
                "Email/set".to_string(),
                serde_json::json!({"accountId": "a", "created": {"e0": {"id": "e1"}}}),
                "es0".to_string(),
            ),
            (
                "EmailSubmission/set".to_string(),
                serde_json::json!({"accountId": "a", "created": {"s0": {"id": "sub-1"}}}),
                "ess0".to_string(),
            ),
            (
                "Email/set".to_string(),
                serde_json::json!({"accountId": "a", "created": null, "updated": {"e1": null}}),
                "ess0".to_string(),
            ),
        ];
        let ack = SubmissionAck::from_responses(&responses);
        assert_eq!(ack.confirm().unwrap(), "e1");
    }

    /// A confirmed submission is authoritative: a same-batch `Email/set`
    /// rejection (the implicit Sent filing) must not fail a send that already
    /// happened — `send_email` would then fall back to SMTP and deliver twice.
    #[test]
    fn submission_ack_confirmed_submission_beats_email_set_rejection() {
        let responses = vec![
            (
                "Email/set".to_string(),
                serde_json::json!({"accountId": "a", "notCreated": {"e0": {"type": "invalidProperties"}}}),
                "es0".to_string(),
            ),
            (
                "EmailSubmission/set".to_string(),
                serde_json::json!({"accountId": "a", "created": {"s0": {"id": "sub-1"}}}),
                "ess0".to_string(),
            ),
        ];
        assert!(SubmissionAck::from_responses(&responses).confirm().is_ok());
    }

    /// Without `created.s0` a `notCreated` is a definite rejection, and an
    /// empty `created` is UNKNOWN — never success.
    #[test]
    fn submission_ack_rejection_and_unknown_are_not_success() {
        let rejected = vec![(
            "EmailSubmission/set".to_string(),
            serde_json::json!({"accountId": "a", "notCreated": {"s0": {"type": "invalidProperties"}}}),
            "ess0".to_string(),
        )];
        let err = SubmissionAck::from_responses(&rejected)
            .confirm()
            .unwrap_err();
        assert!(
            !is_submission_unconfirmed(&err),
            "definite rejection expected"
        );

        let unknown = vec![(
            "EmailSubmission/set".to_string(),
            serde_json::json!({"accountId": "a", "created": {}}),
            "ess0".to_string(),
        )];
        let err = SubmissionAck::from_responses(&unknown)
            .confirm()
            .unwrap_err();
        assert!(is_submission_unconfirmed(&err), "unknown outcome expected");
    }

    // ---- email_submission_reconcile ---------------------------------------

    /// Spawn a stub answering `EmailSubmission/query` and the Sent-membership
    /// fallback. `mode` selects: `query_hit`, `query_miss`,
    /// `query_error_sent`, `query_error_draft`, `query_error_vanished`,
    /// `query_transport_error`.
    async fn spawn_reconcile_stub(mode: &'static str) -> String {
        use axum::routing::{get, post};
        use serde_json::{Value, json};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(mode: &'static str, body: String) -> axum::response::Response {
            use axum::response::Response;
            if mode == "query_transport_error" {
                return Response::builder()
                    .status(500)
                    .body(axum::body::Body::from("down"))
                    .unwrap();
            }
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "EmailSubmission/query" => {
                        if mode.starts_with("query_error") {
                            responses.push(json!([
                                "error",
                                {"type": "unknownMethod", "description": "no query"},
                                cid
                            ]));
                            continue;
                        }
                        let ids = if matches!(
                            mode,
                            "query_hit" | "query_hit_wrong_email" | "query_hit_wrong_email_sent"
                        ) {
                            json!(["sub-1"])
                        } else {
                            json!([])
                        };
                        let total = ids.as_array().map(Vec::len).unwrap_or(0);
                        json!({"accountId": "a", "ids": ids, "total": total})
                    }
                    "EmailSubmission/get" => {
                        let list = match mode {
                            "query_hit" => json!([{"id": "sub-1", "emailId": "email-1"}]),
                            "query_hit_wrong_email" | "query_hit_wrong_email_sent" => {
                                json!([{"id": "sub-1", "emailId": "other@example.com"}])
                            }
                            _ => json!([]),
                        };
                        json!({"accountId": "a", "list": list})
                    }
                    "Mailbox/query" => {
                        let role = args
                            .get("filter")
                            .and_then(|f| f.get("role"))
                            .and_then(|r| r.as_str())
                            .unwrap_or("");
                        let ids = match role {
                            "drafts" => json!(["mb-drafts"]),
                            "sent" => json!(["mb-sent"]),
                            _ => json!([]),
                        };
                        json!({"accountId": "a", "ids": ids})
                    }
                    "Email/get" => {
                        let list = match mode {
                            "query_error_sent" | "query_hit_wrong_email_sent" => {
                                json!([{"id": "email-1", "mailboxIds": {"mb-sent": true}}])
                            }
                            "query_error_draft" => {
                                json!([{"id": "email-1", "mailboxIds": {"mb-drafts": true}}])
                            }
                            _ => json!([]),
                        };
                        json!({"accountId": "a", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(move |body: String| api(mode, body)))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    #[tokio::test]
    async fn email_submission_reconcile_matrix() {
        let pw = SecretString::from("pw");
        async fn reconcile(base: &str, pw: &SecretString) -> anyhow::Result<Option<bool>> {
            JmapClient::new(base)
                .unwrap()
                .email_submission_reconcile("a", "email-1", "u", pw)
                .await
        }

        let base = spawn_reconcile_stub("query_hit").await;
        assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(true));

        // A backend that ignores the `emailIds` filter returns some OTHER
        // submission. That page cannot prove non-delivery, so the answer is
        // AMBIGUOUS (None), never a false "not sent" that would release a
        // resend.
        let base = spawn_reconcile_stub("query_hit_wrong_email").await;
        assert_eq!(reconcile(&base, &pw).await.unwrap(), None);

        // Same ignored-filter page, but the message is in Sent: the
        // membership fallback must prove delivery and block the resend.
        let base = spawn_reconcile_stub("query_hit_wrong_email_sent").await;
        assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(true));

        let base = spawn_reconcile_stub("query_miss").await;
        assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(false));

        // A backend without `EmailSubmission/query` falls back to the effect
        // of a confirmed submission (the draft was filed into Sent).
        let base = spawn_reconcile_stub("query_error_sent").await;
        assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(true));

        let base = spawn_reconcile_stub("query_error_draft").await;
        assert_eq!(reconcile(&base, &pw).await.unwrap(), Some(false));

        // A vanished draft cannot prove either way.
        let base = spawn_reconcile_stub("query_error_vanished").await;
        assert_eq!(reconcile(&base, &pw).await.unwrap(), None);

        // A transport failure is an ERROR, never "not sent".
        let base = spawn_reconcile_stub("query_transport_error").await;
        assert!(reconcile(&base, &pw).await.is_err());
    }

    // --- copy_import_entry: RFC 8621 §4.8 EmailImport payload ---

    #[test]
    fn copy_import_entry_requires_blob_id() {
        use serde_json::json;
        // A source row without a usable `blobId` cannot be imported: falling
        // back to the source id (the old membership-edit behavior) would report
        // a copy the client never received.
        for source in [json!({"id": "e1"}), json!({"id": "e1", "blobId": ""})] {
            let err = super::copy_import_entry(&source, json!({"mb": true}))
                .expect_err("a source without blobId must not import");
            assert!(err.to_string().contains("no blobId"), "got: {err}");
        }
    }

    #[test]
    fn copy_import_entry_carries_keywords_and_received_at() {
        use serde_json::json;
        let source = json!({
            "id": "e1",
            "blobId": "b1",
            "keywords": {"$seen": true},
            "receivedAt": "2026-02-03T04:05:06Z",
            "threadId": "t1",
        });
        let entry = super::copy_import_entry(&source, json!({"mb": true}))
            .expect("a well-formed source imports");
        assert_eq!(entry["blobId"], json!("b1"));
        assert_eq!(entry["mailboxIds"], json!({"mb": true}));
        assert_eq!(entry["keywords"], json!({"$seen": true}));
        assert_eq!(entry["receivedAt"], json!("2026-02-03T04:05:06Z"));
        // JMAP-only properties are not EmailImport arguments.
        assert!(entry.get("id").is_none());
        assert!(entry.get("threadId").is_none());

        // Absent keywords/receivedAt are omitted rather than sent as null.
        let bare = super::copy_import_entry(&json!({"blobId": "b2"}), json!({"mb": true}))
            .expect("minimal source imports");
        assert!(bare.get("keywords").is_none());
        assert!(bare.get("receivedAt").is_none());
    }

    /// RFC 8621 §4.1.3 types `messageId` as `String[]|null`. A server that
    /// follows the contract (Stalwart does) must not make the whole `Email/get`
    /// page unparseable — which the previous `Option<String>` did, silently
    /// yielding an empty email list.
    #[test]
    fn email_message_id_accepts_the_rfc_array_form_and_a_scalar() {
        let arr: JmapEmail = serde_json::from_value(json!({
            "id": "m1",
            "messageId": ["<abc@example.com>"],
        }))
        .expect("an RFC 8621 messageId array parses");
        assert_eq!(arr.message_id.as_deref(), Some("<abc@example.com>"));

        let scalar: JmapEmail = serde_json::from_value(json!({
            "id": "m1",
            "messageId": "<abc@example.com>",
        }))
        .expect("a scalar messageId still parses");
        assert_eq!(scalar.message_id.as_deref(), Some("<abc@example.com>"));

        let empty: JmapEmail = serde_json::from_value(json!({
            "id": "m1",
            "messageId": [],
        }))
        .expect("an empty array parses");
        assert_eq!(empty.message_id, None);

        let null: JmapEmail = serde_json::from_value(json!({
            "id": "m1",
            "messageId": null,
        }))
        .expect("null parses");
        assert_eq!(null.message_id, None);

        let absent: JmapEmail =
            serde_json::from_value(json!({"id": "m1"})).expect("an absent messageId parses");
        assert_eq!(absent.message_id, None);

        // A page mixing both wire forms must decode as a whole: one message
        // with an array messageId may not empty the batch.
        let page: Vec<JmapEmail> = serde_json::from_value(json!([
            {"id": "m1", "messageId": ["<a@example.com>"]},
            {"id": "m2", "messageId": "<b@example.com>"},
            {"id": "m3"}
        ]))
        .expect("a mixed page parses");
        assert_eq!(page.len(), 3);
        assert_eq!(page[0].message_id.as_deref(), Some("<a@example.com>"));
        assert_eq!(page[1].message_id.as_deref(), Some("<b@example.com>"));

        // A structurally wrong value is an ERROR, never a silently emptied page.
        assert!(
            serde_json::from_value::<JmapEmail>(json!({"id": "m1", "messageId": 7})).is_err(),
            "a non-string messageId must fail loudly"
        );
    }

    /// The JMAP `header` filter is a case-insensitive SUBSTRING match, so a
    /// Sent-copy reconciliation must read each candidate's `Message-ID` back
    /// and compare it exactly; a server that hides `messageId` stays
    /// conservative (a duplicate Sent copy is worse than none).
    #[tokio::test]
    async fn sent_copy_by_message_id_requires_an_exact_match() {
        let pw = SecretString::from("pw");
        let cases = [
            (
                json!({ "methodResponses": [
                    ["Email/query", { "queryState": "s1", "ids": ["e1"] }, "q0"],
                    ["Email/get", { "list": [ { "id": "e1", "messageId": ["<abc@example.com>"] } ] }, "g0"]
                ]}),
                SentCopyMatch::Exact("e1".into()),
            ),
            (
                // Filter hit, but a DIFFERENT message id (case differs).
                json!({ "methodResponses": [
                    ["Email/query", { "queryState": "s1", "ids": ["e2"] }, "q0"],
                    ["Email/get", { "list": [ { "id": "e2", "messageId": ["<ABC@example.com>"] } ] }, "g0"]
                ]}),
                SentCopyMatch::None,
            ),
            (
                // A bare (bracket-less) id still matches exactly.
                json!({ "methodResponses": [
                    ["Email/query", { "queryState": "s1", "ids": ["e4"] }, "q0"],
                    ["Email/get", { "list": [ { "id": "e4", "messageId": "abc@example.com" } ] }, "g0"]
                ]}),
                SentCopyMatch::Exact("e4".into()),
            ),
            (
                // The server exposes no messageId: cannot confirm, so keep the
                // duplicate-avoiding answer.
                json!({ "methodResponses": [
                    ["Email/query", { "queryState": "s1", "ids": ["e3"] }, "q0"],
                    ["Email/get", { "list": [ { "id": "e3" } ] }, "g0"]
                ]}),
                SentCopyMatch::Unconfirmed,
            ),
            (
                // An EMPTY `messageId` array is not a differing id: the
                // candidate cannot be ruled out, so the answer stays
                // conservative.
                json!({ "methodResponses": [
                    ["Email/query", { "queryState": "s1", "ids": ["e5"] }, "q0"],
                    ["Email/get", { "list": [ { "id": "e5", "messageId": [] } ] }, "g0"]
                ]}),
                SentCopyMatch::Unconfirmed,
            ),
            (
                // A FOREIGN row the get includes (e2, not returned by the
                // query) must NOT raise `unconfirmed`: only a queried
                // candidate can prove anything about the copy, else an
                // unrelated unreadable email would read as a delivered copy.
                json!({ "methodResponses": [
                    ["Email/query", { "queryState": "s1", "ids": ["e1"] }, "q0"],
                    ["Email/get", { "list": [
                        { "id": "e1", "messageId": ["<other@example.com>"] },
                        { "id": "e2", "messageId": [] }
                    ] }, "g0"]
                ]}),
                SentCopyMatch::None,
            ),
            (
                json!({ "methodResponses": [
                    ["Email/query", { "queryState": "s1", "ids": [] }, "q0"],
                    ["Email/get", { "list": [] }, "g0"]
                ]}),
                SentCopyMatch::None,
            ),
        ];
        for (response, want) in cases {
            let (base, recorded) = spawn_recording_stub(vec![response]).await;
            let client = JmapClient::new(&base).unwrap();
            let got = client
                .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
                .await
                .expect("probe");
            assert_eq!(got, want);
            // The probe asks for `messageId` through an `#ids` back-reference
            // so it never downloads a message body.
            let body = recorded.lock().unwrap()[0].clone();
            let calls = body["methodCalls"].as_array().expect("methodCalls");
            let get = &calls[1];
            assert_eq!(get[0], "Email/get");
            assert_eq!(get[1]["#ids"]["resultOf"], "q0");
            assert_eq!(get[1]["properties"], json!(["messageId"]));
        }
    }

    /// The `header` filter is a SUBSTRING match, so a page full of
    /// non-matching candidates must not end the scan: the exact candidate can
    /// sit behind it. The scan walks pages (RFC 8620 §5.5 `position`) until the
    /// result set is exhausted.
    #[tokio::test]
    async fn sent_copy_by_message_id_pages_past_substring_false_positives() {
        let pw = SecretString::from("pw");
        let page = SENT_CANDIDATE_PAGE;
        let filler_ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
        let filler_list: Vec<Value> = (0..page)
            .map(|i| json!({ "id": format!("f{i}"), "messageId": "<abc@example.com>.extra" }))
            .collect();
        let first_page = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": filler_ids }, "q0"],
            ["Email/get", { "list": filler_list }, "g0"]
        ]});
        let second_page = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": ["m2"] }, "q0"],
            ["Email/get", { "list": [ { "id": "m2", "messageId": "abc@example.com" } ] }, "g0"]
        ]});
        let (base, recorded) = spawn_recording_stub(vec![first_page, second_page]).await;
        let client = JmapClient::new(&base).unwrap();
        let got = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect("probe");
        assert_eq!(got, SentCopyMatch::Exact("m2".into()));

        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded.len(), 2, "the scan must page, not stop at page 1");
        let calls = recorded[1]["methodCalls"].as_array().expect("methodCalls");
        assert_eq!(calls[0][0], "Email/query");
        assert_eq!(calls[0][1]["position"], json!(page));
    }

    /// Exhausting the page cap without an exact match is NOT "no copy": the
    /// scan never read the rest of the result set, so the answer is `Capped`
    /// and a retrying SendMail must not treat it as either "delivered" or
    /// "absent".
    #[tokio::test]
    async fn sent_copy_by_message_id_reports_capped_after_max_pages() {
        let pw = SecretString::from("pw");
        let page = SENT_CANDIDATE_PAGE;
        let ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
        let list: Vec<Value> = (0..page)
            .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
            .collect();
        let full_page = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": ids }, "q0"],
            ["Email/get", { "list": list }, "g0"]
        ]});
        // The stub repeats its last response, so every page is full.
        let (base, recorded) = spawn_recording_stub(vec![full_page]).await;
        let client = JmapClient::new(&base).unwrap();
        let got = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect("probe");
        assert_eq!(got, SentCopyMatch::Capped);
        assert_eq!(
            recorded.lock().unwrap().len(),
            SENT_CANDIDATE_MAX_PAGES,
            "the walk must stop at the page cap"
        );
    }

    /// RFC 8620 §5.5: `position` is an offset, so a mailbox that changes
    /// between pages shifts the remaining candidates. A short page then means
    /// "the set moved", not "the set ended": reporting `None` would let a
    /// delivered message be resent. A changed `queryState` must be an error.
    #[tokio::test]
    async fn sent_copy_by_message_id_rejects_a_result_set_that_changes_between_pages() {
        let pw = SecretString::from("pw");
        let page = SENT_CANDIDATE_PAGE;
        let ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
        let list: Vec<Value> = (0..page)
            .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
            .collect();
        let page_one = json!({ "methodResponses": [
            ["Email/query", { "ids": ids, "queryState": "s1" }, "q0"],
            ["Email/get", { "list": list }, "g0"]
        ]});
        let page_two = json!({ "methodResponses": [
            ["Email/query", { "ids": ids, "queryState": "s2" }, "q0"],
            ["Email/get", { "list": list }, "g0"]
        ]});
        let (base, _recorded) = spawn_recording_stub(vec![page_one, page_two]).await;
        let client = JmapClient::new(&base).unwrap();
        let err = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect_err("a shifting result set must not be reported as absent");
        assert!(format!("{err}").contains("queryState"), "{err}");
    }

    /// RFC 8620 §5.5 makes `queryState` a REQUIRED `Email/query` response
    /// argument. A page without it cannot be pinned to a snapshot, so a short
    /// page could be the tail of a set that shifted under the cursor. The scan
    /// must reject such a page rather than conclude absence (which would let a
    /// delivered message be resent).
    #[tokio::test]
    async fn sent_copy_by_message_id_rejects_a_page_without_query_state() {
        let pw = SecretString::from("pw");
        let response = json!({ "methodResponses": [
            ["Email/query", { "ids": [] }, "q0"],
            ["Email/get", { "list": [] }, "g0"]
        ]});
        let (base, _recorded) = spawn_recording_stub(vec![response]).await;
        let client = JmapClient::new(&base).unwrap();
        let err = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect_err("a page without queryState must not be reported as absent");
        assert!(format!("{err}").contains("queryState"), "{err}");
    }

    /// A candidate whose `messageId` the server never exposed is still
    /// UNEXPLAINED when the page cap is reached: the answer must be the
    /// duplicate-avoiding `Unconfirmed`, not `Capped` ("no evidence of a copy").
    #[tokio::test]
    async fn sent_copy_by_message_id_reports_unconfirmed_when_capped_with_unreadable_candidate() {
        let pw = SecretString::from("pw");
        let page = SENT_CANDIDATE_PAGE;
        let ids: Vec<String> = (0..page).map(|i| format!("f{i}")).collect();
        let mut list: Vec<Value> = (0..page)
            .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
            .collect();
        // One candidate exposes no Message-ID at all.
        list[0] = json!({ "id": "f0" });
        let full_page = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": ids }, "q0"],
            ["Email/get", { "list": list }, "g0"]
        ]});
        let (base, _recorded) = spawn_recording_stub(vec![full_page]).await;
        let client = JmapClient::new(&base).unwrap();
        let got = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect("probe");
        assert_eq!(got, SentCopyMatch::Unconfirmed);
    }

    /// RFC 8620 §5.5: a server reports the limit it ACTUALLY applied. A page
    /// shorter than the REQUESTED limit can therefore be a clamped page, not
    /// the end of the result set — stopping there would miss an exact match
    /// sitting on the next page and let a delivered message be resent.
    #[tokio::test]
    async fn sent_copy_by_message_id_honours_the_effective_limit() {
        let pw = SecretString::from("pw");
        let clamped: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
        let clamped_list: Vec<Value> = (0..10)
            .map(|i| json!({ "id": format!("f{i}"), "messageId": format!("<other{i}@example.com>") }))
            .collect();
        let first = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": clamped, "limit": 10 }, "q0"],
            ["Email/get", { "list": clamped_list }, "g0"]
        ]});
        let second = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": ["m9"] }, "q0"],
            ["Email/get", { "list": [ { "id": "m9", "messageId": "<abc@example.com>" } ] }, "g0"]
        ]});
        let (base, recorded) = spawn_recording_stub(vec![first, second]).await;
        let client = JmapClient::new(&base).unwrap();
        let got = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect("probe");
        assert_eq!(got, SentCopyMatch::Exact("m9".into()));
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), 2, "a clamped page is not the last page");
        assert_eq!(rec[1]["methodCalls"][0][1]["position"], json!(10));
    }

    /// A queried id that the `Email/get` response neither hydrated nor listed
    /// in `notFound` is UNKNOWN, not absent: reporting `None` would let a
    /// retrying SendMail resend an already-delivered message.
    #[tokio::test]
    async fn sent_copy_by_message_id_fails_when_a_queried_id_is_unaccounted() {
        let pw = SecretString::from("pw");
        let response = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": ["e1", "e2"] }, "q0"],
            ["Email/get", { "list": [ { "id": "e1", "messageId": "<other@example.com>" } ] }, "g0"]
        ]});
        let (base, _recorded) = spawn_recording_stub(vec![response]).await;
        let client = JmapClient::new(&base).unwrap();
        let err = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect_err("an unaccounted queried id must fail the probe");
        assert!(err.to_string().contains("did not account"), "{err}");
    }

    /// A missing `Email/get` response leaves every candidate unknown; guessing
    /// "absent" would report a false absence.
    #[tokio::test]
    async fn sent_copy_by_message_id_fails_without_a_get_response() {
        let pw = SecretString::from("pw");
        let response = json!({ "methodResponses": [
            ["Email/query", { "queryState": "s1", "ids": ["e1"] }, "q0"]
        ]});
        let (base, _recorded) = spawn_recording_stub(vec![response]).await;
        let client = JmapClient::new(&base).unwrap();
        let err = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect_err("a missing get response must fail the probe");
        assert!(err.to_string().contains("no Email/get response"), "{err}");
    }

    /// The `Email/get` back-reference resolves every queried id, so the page
    /// must respect the server's advertised `maxObjectsInGet` — an over-cap
    /// batch is answered with `requestTooLarge` and would block a pending
    /// SendMail on every retry.
    #[tokio::test]
    async fn sent_copy_by_message_id_bounds_the_page_by_max_objects_in_get() {
        use axum::routing::{get, post};

        #[derive(Clone)]
        struct CapStub {
            recorded: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        }

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            let mut s = session_json(&base);
            s["capabilities"] = json!({ JMAP_CORE_CAPABILITY: { "maxObjectsInGet": 3 } });
            axum::Json(s)
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<CapStub>,
            axum::Json(body): axum::Json<Value>,
        ) -> axum::Json<Value> {
            ctl.recorded.lock().unwrap().push(body.clone());
            let query = &body["methodCalls"][0];
            let limit = query[1]["limit"].as_u64().unwrap_or(0) as usize;
            let position = query[1]["position"].as_u64().unwrap_or(0) as usize;
            let ids: Vec<Value> = (0..limit)
                .map(|i| json!(format!("p{position}-{i}")))
                .collect();
            let list: Vec<Value> = (0..limit)
                .map(|i| {
                    json!({
                        "id": format!("p{position}-{i}"),
                        "messageId": format!("<other{position}-{i}@example.com>")
                    })
                })
                .collect();
            axum::Json(json!({ "methodResponses": [
                ["Email/query", { "queryState": "s1", "ids": ids, "limit": limit }, "q0"],
                ["Email/get", { "list": list }, "g0"]
            ]}))
        }

        let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(CapStub {
                recorded: recorded.clone(),
            }))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        let got = client
            .sent_copy_by_message_id("acct", "sent", "<abc@example.com>", "u", &pw)
            .await
            .expect("probe");
        assert_eq!(got, SentCopyMatch::Capped);
        let rec = recorded.lock().unwrap();
        assert_eq!(rec.len(), SENT_CANDIDATE_MAX_PAGES);
        for body in rec.iter() {
            assert_eq!(
                body["methodCalls"][0][1]["limit"],
                json!(3),
                "the query page must not exceed maxObjectsInGet"
            );
        }
    }

    /// A `ContactCard/set` destroy must classify an already-absent card
    /// (RFC 8620 §5.3 `notFound`) as the desired end state, and only a real
    /// refusal as a failure.
    #[tokio::test]
    async fn destroy_contact_card_outcome_classifies_not_found_as_already_gone() {
        /// Stub JMAP server whose session advertises the RFC 9610 contacts
        /// capability (the destroy resolves its account from that map) and
        /// whose `/` answers the canned `ContactCard/set` response.
        async fn spawn(api_response: Value) -> String {
            use axum::routing::{get, post};

            async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
                axum::Json(json!({
                    "apiUrl": base,
                    "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                    "uploadUrl": format!("{base}/upload/{{accountId}}"),
                    "eventSourceUrl": format!("{base}/eventsource"),
                    "state": "s",
                    "username": "u",
                    "accounts": {},
                    "primaryAccounts": { JMAP_CONTACTS_CAPABILITY: "acct" },
                    "capabilities": { JMAP_CONTACTS_CAPABILITY: {} }
                }))
            }
            async fn api(axum::Extension(response): axum::Extension<Value>) -> axum::Json<Value> {
                axum::Json(response)
            }

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let base = format!("http://127.0.0.1:{port}");
            let app = axum::Router::new()
                .route("/session", get(session))
                .route("/", post(api))
                .layer(axum::Extension(api_response))
                .layer(axum::Extension(base.clone()));
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            base
        }

        let pw = SecretString::from("pw");

        let not_found = json!({ "methodResponses": [
            ["ContactCard/set", { "notDestroyed": { "c9": { "type": "notFound" } } }, "s"]
        ]});
        let base = spawn(not_found).await;
        let client = JmapClient::new(&base).unwrap();
        assert_eq!(
            client
                .destroy_contact_card_outcome("u", &pw, "c9", None)
                .await
                .expect("probe"),
            ContactCardDestroyOutcome::AlreadyGone
        );
        // The thin wrapper treats "already gone" as success.
        client
            .destroy_contact_card("u", &pw, "c9")
            .await
            .expect("already-gone destroy is a success");

        let refused = json!({ "methodResponses": [
            ["ContactCard/set", { "notDestroyed": { "c9": { "type": "forbidden" } } }, "s"]
        ]});
        let base = spawn(refused).await;
        let client = JmapClient::new(&base).unwrap();
        assert_eq!(
            client
                .destroy_contact_card_outcome("u", &pw, "c9", None)
                .await
                .expect("probe"),
            ContactCardDestroyOutcome::Refused
        );
        assert!(
            client.destroy_contact_card("u", &pw, "c9").await.is_err(),
            "a refused destroy must not be reported as success"
        );

        // Neither array: ambiguous, so the card may still exist.
        let ambiguous = json!({ "methodResponses": [["ContactCard/set", {}, "s"]] });
        let base = spawn(ambiguous).await;
        let client = JmapClient::new(&base).unwrap();
        assert_eq!(
            client
                .destroy_contact_card_outcome("u", &pw, "c9", None)
                .await
                .expect("probe"),
            ContactCardDestroyOutcome::Refused
        );
    }

    /// RFC 8620 §5.3: an `ifInState` that no longer matches answers
    /// `stateMismatch` and applies NOTHING. The caller must see `Changed` (the
    /// card was kept), never `Refused`/`Destroyed`.
    #[tokio::test]
    async fn destroy_contact_card_outcome_reports_state_mismatch_as_changed() {
        use axum::routing::{get, post};

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                "uploadUrl": format!("{base}/upload/{{accountId}}"),
                "eventSourceUrl": format!("{base}/eventsource"),
                "state": "s",
                "username": "u",
                "accounts": {},
                "primaryAccounts": { JMAP_CONTACTS_CAPABILITY: "acct" },
                "capabilities": { JMAP_CONTACTS_CAPABILITY: {} }
            }))
        }
        async fn api(
            axum::Extension(recorded): axum::Extension<
                std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
            >,
            axum::Json(body): axum::Json<Value>,
        ) -> axum::Json<Value> {
            recorded.lock().unwrap().push(body);
            axum::Json(json!({ "methodResponses": [
                ["error", { "type": "stateMismatch" }, "cs0"]
            ]}))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let recorded: std::sync::Arc<std::sync::Mutex<Vec<Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(recorded.clone()))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = JmapClient::new(&base).unwrap();
        let pw = SecretString::from("pw");
        assert_eq!(
            client
                .destroy_contact_card_outcome("u", &pw, "c9", Some("st-1"))
                .await
                .expect("probe"),
            ContactCardDestroyOutcome::Changed
        );
        let sent = recorded.lock().unwrap();
        assert_eq!(
            sent[0]["methodCalls"][0][1]["ifInState"],
            json!("st-1"),
            "the guard must travel as ifInState: {sent:?}"
        );
    }
}
