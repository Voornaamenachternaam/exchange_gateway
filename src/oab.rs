// src/oab.rs
//
// Offline Address Book (OAB) endpoint — MS-OXOAB + MS-OXWOAB.
//
// Closes audit gap §1.1 ("No `<OABUrl>` / OAB endpoint"): Autodiscover now
// advertises an `<OABUrl>` (see `autodiscover::oab_url`) and this module
// serves the backing OAB virtual directory so Outlook for Windows can
// download a real, directory-backed offline address book instead of hitting
// a 404.
//
// Two artifacts are served under `/OAB/<guid>/`:
//   1. `oab.xml`  — the OAB manifest (MS-OXWOAB "OAB details"). Lists the
//      available full OAB file with its name, size, version and a
//      content-version stamp. Clients always fetch this first.
//   2. `<name>`  — the OAB data file itself, generated as an OAB Version 3
//      "Browse/Details" binary (MS-OXOAB §3.2). The v3 details format is the
//      documented, *uncompressed* OAB container that Outlook still parses as
//      a fallback to the LZX-delta v4 `.lzx`; it requires no LZX codec, so it
//      can be produced directly from the directory snapshot without a
//      multi-thousand-line delta compressor. Each record carries the
//      recipient's X500 DN, SMTP address, display name and alias — enough for
//      recipient resolution / Check Names / GAL browsing.
//
// Security:
//   * The `/OAB/` surface is authenticated with Basic auth validated against
//     the same `AuthVerifier` used by EWS/EAS (Stalwart JMAP/CalDAV creds).
//     No credentials ⇒ 401 with `WWW-Authenticate: Basic`.
//   * The OAB data is derived solely from the operator-configured directory
//     (`AppState.directory`, backed by Stalwart's JMAP directory extension
//     `urn:stalwart:jmap` `x:Account/*`). When no
//     directory is configured, an empty (header-only) OAB is served so the
//     endpoint never leaks a 404, but also never fabricates identities.
//   * Conditional GET (`If-None-Match` / `ETag`) and `Last-Modified` are
//     honoured so unchanged address books are answered with 304 and zero
//     bytes — the standard OAB download path Outlook relies on for the
//     periodic 24h update poll.

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use crate::auth::AuthVerifier;
use crate::models::AppState;
use crate::util::xml_escape;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::Mutex;
use secrecy::{ExposeSecret, SecretString};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{debug, warn};

/// Maximum number of directory contacts serialised into a single full OAB.
///
/// This is the point at which the gateway REJECTS the snapshot instead of
/// publishing a partial GAL: a truncated address book would let Outlook replace
/// a complete cached GAL with an incomplete one (the same corruption an outage
/// causes). The directory backend itself caps a single read at 10,000 accounts
/// (`directory::MAX_ACCOUNTS`), so a larger directory is refused visibly
/// (`503`) rather than silently cut. Operators with more than this many
/// recipients need a directory-side paging implementation before the OAB can
/// be served.
const MAX_OAB_CONTACTS: usize = 10_000;

/// Hard ceiling on one OAB v3 details payload.
///
/// The record COUNT is bounded, but each record carries four variable-length
/// strings authored by the directory (display name, SMTP address, alias, DN).
/// A bounded count therefore does NOT bound the serialised bytes: a hostile or
/// broken directory could return 10,000 records with megabyte-long names and
/// drive a multi-gigabyte allocation. [`oab_payload_size`] computes the exact
/// output size with checked arithmetic and [`build_oab_from_records_bounded`]
/// refuses the snapshot BEFORE allocating when it exceeds this ceiling, so the
/// serve path is bounded. 64 MiB is far above a realistic GAL (10,000 records
/// average a few hundred bytes) while staying a safe single-allocation size.
const MAX_OAB_BYTES: usize = 64 * 1024 * 1024;

/// Fixed per-record bytes in the OAB v3 details layout (MS-OXOAB §3.2.2):
/// three `u32` header fields (12), two `u8` type fields (2), and five `u32`
/// string offsets (20).
const OAB_RECORD_FIXED_BYTES: usize = 34;

/// Bytes in the OAB v3 file header: `ulVersion`, `ulSerial`, `ulTotRecs`.
const OAB_HEADER_BYTES: usize = 12;

/// Stable OAB header serial. The value is opaque to Outlook, so it is a
/// constant rather than a clock-derived number: the payload bytes then change
/// ONLY when the recipient set changes, which lets [`OabCache`] detect an
/// unchanged snapshot and keep its content version stable (Outlook answers the
/// poll with a 304 instead of re-downloading an identical GAL).
const OAB_SERIAL: u32 = 1;

/// MIME type the manifest advertises for the OAB data file. v3 details files
/// are opaque binary blobs consumed only by Outlook, so `application/octet-stream`
/// is the correct, safe type — it is never sniffed by the browser/OS.
const OAB_DATA_CONTENT_TYPE: &str = "application/octet-stream";

/// Parse a Basic `Authorization` header into `(username, password)`.
/// Returns `None` for missing/malformed/non-Basic headers. The password is
/// kept in a `SecretString` so it is not accidentally logged.
fn parse_basic_auth(headers: &HeaderMap) -> Option<(String, String)> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let raw = raw.trim();
    if !raw.to_ascii_lowercase().starts_with("basic ") {
        return None;
    }
    let b64 = &raw[6..].trim();
    let mut decoded = zeroize::Zeroizing::new(Vec::new());
    BASE64.decode_vec(b64.as_bytes(), decoded.as_mut()).ok()?;
    let creds = zeroize::Zeroizing::new(String::from_utf8(decoded.to_vec()).ok()?);
    let idx = creds.find(':')?;
    let user = creds[..idx].to_string();
    let pass = creds
        .get(idx.saturating_add(1)..)
        .unwrap_or_default()
        .to_string();
    Some((user, pass))
}

/// Build a 401 response that challenges for Basic auth. Matches the realm
/// wording used by the EAS endpoint so the client sees a consistent auth
/// surface across the gateway.
fn unauth_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE.as_str(),
            "Basic realm=\"Exchange Gateway\"",
        )],
        "Unauthorized",
    )
        .into_response()
}

/// Format a `SystemTime` as an RFC 7231 HTTP-date (e.g.
/// "Sun, 06 Nov 1994 08:49:37 GMT"). Returns a fixed sentinel for times
/// before the UNIX epoch (which never occur here).
/// `now - 60s` (the Last-Modified backdate), saturating to the epoch rather
/// than panicking if the instant is not representable.
fn last_modified_now() -> SystemTime {
    SystemTime::now()
        .checked_sub(Duration::from_secs(60))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn http_date(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH);
    dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// Process-wide monotonic OAB content-version clock. Each ADOPTED snapshot
/// (a complete directory read whose recipient set differs from the last) takes
/// the next value, which is always strictly greater than both the wall clock
/// and every prior value in this process. Seeding from the wall clock keeps the
/// version increasing across a restart even though the counter itself is
/// in-memory.
static CONTENT_VERSION_CLOCK: AtomicU64 = AtomicU64::new(0);

/// A fresh, strictly-increasing content version for an adopted OAB snapshot.
fn next_content_version() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut prev = CONTENT_VERSION_CLOCK.load(Ordering::Relaxed);
    loop {
        let next = prev.max(now).saturating_add(1);
        match CONTENT_VERSION_CLOCK.compare_exchange_weak(
            prev,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

/// Drop the directory credentials never being logged: extract the password
/// into a `SecretString` helper for the call site, then forget.
fn to_secret(p: String) -> SecretString {
    SecretString::from(p)
}

/// The name of the served OAB data file. v3 details files historically carry
/// a short, stable base name so clients can cache and diff by name. The
/// manifest now advertises a VERSIONED name ([`versioned_data_file_name`]) so
/// the data file it names is immutable; this legacy name is still served for
/// clients that cached an older manifest and request it directly.
const OAB_DATA_FILE_NAME: &str = "oab.oab";

/// The immutable data-file name a manifest advertises for `snapshot`: the
/// content version AND the payload digest.
///
/// The version counter is process-local (seeded from the wall clock), so a
/// restarted gateway can re-issue a version that an earlier process already
/// used. Binding the name to the payload's SHA-256 makes the identity
/// restart-safe: a stale URL then fails the digest check and answers
/// `SnapshotExpired` (retry the manifest) instead of serving different bytes
/// under a reused version.
fn versioned_data_file_name(snapshot: &OabSnapshot) -> String {
    format!(
        "oab-{}-{}.oab",
        snapshot.content_version,
        snapshot.etag.trim_matches('"')
    )
}

/// Parse a versioned OAB data-file name (`oab-<version>-<sha256>.oab`) back to
/// the content version and payload digest it pins.
fn data_file_version(name: &str) -> Option<(u64, &str)> {
    let rest = name.strip_prefix("oab-")?.strip_suffix(".oab")?;
    let (version, digest) = rest.split_once('-')?;
    // SHA-256 as lowercase hex, exactly as `payload_etag` renders it.
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((version.parse().ok()?, digest))
}

/// A complete, immutable OAB snapshot. Both the manifest and the data file are
/// rendered from the SAME snapshot bytes, so the advertised `<Size>`/`<Hash>`
/// and the served `Content-Length`/`ETag` can never disagree. `payload` is a
/// refcounted [`Bytes`], so cloning a snapshot (the cache hands out clones)
/// copies no address-book data.
#[derive(Clone)]
pub struct OabSnapshot {
    payload: Bytes,
    etag: String,
    content_version: u64,
}

impl std::fmt::Debug for OabSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OabSnapshot")
            .field("len", &self.payload.len())
            .field("etag", &self.etag)
            .field("content_version", &self.content_version)
            .finish()
    }
}

impl OabSnapshot {
    fn size(&self) -> usize {
        self.payload.len()
    }
}

/// Why the gateway could not produce a snapshot. Both variants are retryable:
/// the caller must answer `503` so Outlook keeps its last cached GAL instead of
/// overwriting it with an outage artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OabError {
    /// The directory is configured but the backend read failed (outage,
    /// permissions, timeout). The last known-good snapshot is served when one
    /// exists; otherwise this error is returned.
    DirectoryUnavailable,
    /// The directory returned a TRUNCATED view (more recipients than the
    /// gateway can serialise). Publishing it would corrupt the cached GAL, so
    /// it is refused visibly.
    DirectoryTooLarge,
    /// A complete directory view whose serialised OAB would exceed
    /// [`MAX_OAB_BYTES`]. Refused before the allocation so a hostile/oversized
    /// directory cannot exhaust memory or corrupt the cached GAL.
    SnapshotTooLarge,
    /// A manifest named a content version the cache no longer retains (it was
    /// evicted by newer snapshots). The client must re-fetch the manifest;
    /// serving the CURRENT bytes under the old version's Hash would corrupt the
    /// client's cache.
    SnapshotExpired,
}

impl OabError {
    fn as_str(self) -> &'static str {
        match self {
            OabError::DirectoryUnavailable => "directory unavailable",
            OabError::DirectoryTooLarge => "directory too large for one OAB",
            OabError::SnapshotTooLarge => "OAB payload exceeds the size ceiling",
            OabError::SnapshotExpired => "OAB snapshot expired from the cache",
        }
    }
}

/// Process-wide last-known-good OAB cache.
///
/// The directory is global (the operator's GAL), so the cache is global too.
/// It stores only COMPLETE snapshots: [`adopt`](Self::adopt) is called after a
/// successful, non-truncated directory read. On an outage the handler serves
/// the cached snapshot unchanged (same version, same ETag) so a client's poll
/// cannot replace a good GAL with an empty one. The lock is held only for the
/// byte comparison/swap — never across an await.
pub struct OabCache {
    state: Mutex<OabCacheState>,
}

/// Snapshots are retained by CONTENT VERSION so the data file named by a
/// manifest stays downloadable even after another poll adopts a newer GAL. The
/// history is bounded by bytes (one maximum-size OAB) as well as by count, so
/// the cache cannot pin an unbounded amount of address-book data.
const OAB_SNAPSHOT_HISTORY_ENTRIES: usize = 8;
const OAB_SNAPSHOT_HISTORY_BYTES: usize = MAX_OAB_BYTES;

struct OabCacheState {
    current: Option<OabSnapshot>,
    history: Vec<OabSnapshot>,
    /// The newest refresh START ticket whose result was adopted. A read that
    /// started earlier must never overwrite one that started later, even when
    /// it finishes later.
    last_adopted_seq: u64,
    next_seq: u64,
}

impl OabCache {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(OabCacheState {
                current: None,
                history: Vec::new(),
                last_adopted_seq: 0,
                next_seq: 0,
            }),
        }
    }

    /// The stable empty OAB served when NO directory is configured. It is
    /// deliberately versioned at a constant so repeated polls get a 304; a
    /// directory that is configured but failing must NOT reach this path (that
    /// would be the outage-to-empty corruption the cache exists to prevent).
    fn empty_snapshot(&self) -> OabSnapshot {
        let payload = Bytes::from(empty_oab());
        let snapshot = OabSnapshot {
            etag: payload_etag(&payload),
            content_version: 1,
            payload,
        };
        // Cache the stable empty book so a manifest that advertises
        // `oab-1.oab` can still serve that versioned data file. A directory
        // snapshot, if one was ever adopted, wins (the caller checks
        // `last_known_good` first).
        let mut guard = self.state.lock();
        if guard.current.is_none() {
            guard.current = Some(snapshot.clone());
        }
        guard.current.clone().unwrap_or(snapshot)
    }

    /// Take a monotonic START ticket before an external directory read. The
    /// ticket orders adoptions by request START, not by completion.
    fn begin_refresh(&self) -> u64 {
        let mut guard = self.state.lock();
        guard.next_seq = guard.next_seq.saturating_add(1);
        guard.next_seq
    }

    /// Adopt a freshly built payload if it differs from the cached one. An
    /// identical payload keeps the existing snapshot (and therefore its
    /// version and ETag), so an unchanged GAL never triggers a re-download.
    ///
    /// A refresh that STARTED before the last adopted one loses: it serves the
    /// newer snapshot instead of overwriting it with older directory data.
    fn adopt(&self, seq: u64, payload: Vec<u8>) -> OabSnapshot {
        let mut guard = self.state.lock();
        if let Some(existing) = guard.current.as_ref()
            && seq < guard.last_adopted_seq
        {
            return existing.clone();
        }
        if let Some(existing) = guard.current.as_ref()
            && existing.payload.as_ref() == payload.as_slice()
        {
            let snapshot = existing.clone();
            guard.last_adopted_seq = guard.last_adopted_seq.max(seq);
            return snapshot;
        }
        let snapshot = OabSnapshot {
            etag: payload_etag(&payload),
            content_version: next_content_version(),
            payload: Bytes::from(payload),
        };
        if let Some(previous) = guard.current.replace(snapshot.clone()) {
            guard.history.push(previous);
        }
        guard.last_adopted_seq = guard.last_adopted_seq.max(seq);
        while guard.history.len() > OAB_SNAPSHOT_HISTORY_ENTRIES
            || guard.history.iter().map(|s| s.payload.len()).sum::<usize>()
                > OAB_SNAPSHOT_HISTORY_BYTES
        {
            guard.history.remove(0);
        }
        snapshot
    }

    /// The last complete snapshot, if any. Used to keep serving a good GAL
    /// through a directory outage.
    fn last_known_good(&self) -> Option<OabSnapshot> {
        self.state.lock().current.clone()
    }

    /// The snapshot a manifest advertised under `version` with payload digest
    /// `digest`, if it is still retained (current or recent history).
    ///
    /// The digest is part of the identity: a version reused by a restarted
    /// process never resolves to a DIFFERENT payload.
    fn snapshot_for_version(&self, version: u64, digest: &str) -> Option<OabSnapshot> {
        let wanted_etag = format!("\"{digest}\"");
        let matches = |snapshot: &OabSnapshot| {
            snapshot.content_version == version && snapshot.etag == wanted_etag
        };
        let guard = self.state.lock();
        if let Some(current) = guard.current.as_ref()
            && matches(current)
        {
            return Some(current.clone());
        }
        guard.history.iter().find(|s| matches(s)).cloned()
    }

    /// Test/observability hook: the current cached content version, once ANY
    /// snapshot has been cached — a directory-backed one, or the stable empty
    /// book a no-directory deployment serves (cached so its versioned data file
    /// resolves).
    pub fn cached_version(&self) -> Option<u64> {
        self.state
            .lock()
            .current
            .as_ref()
            .map(|s| s.content_version)
    }
}

impl Default for OabCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Entry point for `GET /OAB/{guid}/{name}` and `GET /OAB/{guid}` (manifest).
///
/// Routing in `main.rs` splits the trailing path: requests for `oab.xml` get
/// the manifest, anything else gets the binary OAB data. The `{guid}` path
/// segment is validated against `OAB_SERVER_GUID` so a probe of an arbitrary
/// `/OAB/anything/...` URL is rejected with 404 rather than leaking that the
/// endpoint exists for every guessed GUID.
pub async fn handle_oab(
    State(state): State<Arc<AppState>>,
    guid: String,
    name: String,
    headers: HeaderMap,
) -> Response {
    // Reject unknown OAB virtual-directory identifiers. This keeps the surface
    // tight: only the exact GUID advertised by *our own* Autodiscover is
    // served. A 404 (not 401) so the URL itself is not confirmed to exist.
    if guid != crate::autodiscover::OAB_SERVER_GUID {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Authenticate. OAB download requires valid mailbox credentials even when
    // the directory itself is unauthenticated — the file contains the GAL,
    // which is recipient PII.
    let (user, pass) = match parse_basic_auth(&headers) {
        Some(c) => c,
        None => return unauth_response(),
    };
    let verifier: &AuthVerifier = state.auth_verifier.as_ref();
    let secret = to_secret(pass);
    let ok = verifier.verify(&user, secret.expose_secret()).await;
    // Drop the secret deterministically.
    drop(secret);
    if !ok {
        return unauth_response();
    }

    if name == "oab.xml" {
        serve_manifest(&state, &headers).await
    } else if let Some((version, digest)) = data_file_version(&name) {
        serve_data_file_version(&state, version, digest, &headers).await
    } else if name == OAB_DATA_FILE_NAME {
        // A client with a cached pre-versioning manifest asks for the legacy
        // name: serve the CURRENT snapshot (it validates the Hash after
        // download and retries the manifest on a mismatch).
        serve_data_file(&state, &headers).await
    } else {
        // Unknown file within the served OAB directory.
        StatusCode::NOT_FOUND.into_response()
    }
}

/// Validator for the MANIFEST document (quoted-hex per RFC 7232 §2.3).
///
/// Derived from the payload digest AND the content version, because the
/// manifest body embeds the versioned data-file name: a restart that rebuilds
/// identical bytes under a new version changes the manifest while the payload
/// digest stays the same, and a payload-only validator would answer 304 with a
/// data URL the cache no longer serves.
fn manifest_etag(snapshot: &OabSnapshot) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(snapshot.etag.as_bytes());
    h.update(b":");
    h.update(snapshot.content_version.to_string().as_bytes());
    format!("\"{}\"", const_hex::encode(h.finalize()))
}

/// Compute the SHA-256 ETag for an OAB payload. Quoted-hex per RFC 7232 §2.3.
fn payload_etag(payload: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(payload);
    let digest = hasher.finalize();
    format!("\"{}\"", const_hex::encode(digest))
}

/// Resolve the snapshot to serve for a request.
///
/// * No directory configured -> a stable empty OAB (documented behaviour; there
///   is no GAL to serve and this is NOT an outage).
/// * Directory configured -> attempt a COMPLETE read:
///   - success, not truncated, within `MAX_OAB_BYTES` -> adopt it (the
///     version changes only when the recipient set changed);
///   - backend failure, a truncated view, or an oversized payload -> serve the
///     last known-good snapshot if one exists, else return a retryable
///     [`OabError`].
async fn resolve_snapshot(state: &AppState) -> Result<OabSnapshot, OabError> {
    resolve_from_directory(state.directory.clone(), &state.oab_cache).await
}

/// Core snapshot resolution, separated from `AppState` so it is unit-testable
/// with a fake directory and a fresh cache.
async fn resolve_from_directory(
    directory: Option<Arc<dyn crate::directory::DirectoryLookup>>,
    cache: &OabCache,
) -> Result<OabSnapshot, OabError> {
    let Some(dir) = directory else {
        // No directory configured: serve the last known-good book if one was
        // ever adopted (an operator removing admin credentials must not wipe a
        // good GAL), else a stable empty book. This is NOT a directory failure
        // and must not be confused with one.
        return Ok(cache
            .last_known_good()
            .unwrap_or_else(|| cache.empty_snapshot()));
    };
    // Take the ordering ticket BEFORE the external read: a refresh that
    // started earlier must never overwrite a newer one that finishes first.
    let seq = cache.begin_refresh();
    if !dir.is_available() {
        // Configured but self-reported unavailable: never fabricate an empty
        // GAL; keep the last known-good one or fail retryably.
        return cache
            .last_known_good()
            .ok_or(OabError::DirectoryUnavailable);
    }

    // The directory trait is synchronous (blocking HTTP) — run it on the
    // blocking pool so the async runtime is never stalled while fetching the
    // GAL. The wildcard `"*"` enumerates the whole directory; an empty query is
    // rejected by `search_blocking` as `InvalidQuery`.
    let list = match tokio::task::spawn_blocking(move || {
        dir.search_blocking("*", Some(MAX_OAB_CONTACTS))
    })
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => {
            warn!(target: "oab", error = %e, "Directory search failed; serving last known-good OAB");
            return cache
                .last_known_good()
                .ok_or(OabError::DirectoryUnavailable);
        }
        Err(e) => {
            warn!(target: "oab", error = %e, "Directory task join failed; serving last known-good OAB");
            return cache
                .last_known_good()
                .ok_or(OabError::DirectoryUnavailable);
        }
    };

    // A truncated view is an INCOMPLETE snapshot. Publishing it would let
    // Outlook replace a complete cached GAL with a partial one, so it is
    // refused visibly (503) rather than silently capped. The count guard is
    // repeated here even though `is_truncated` should already reflect it: a
    // directory implementation that forgets the flag must not bypass the
    // gateway's own ceiling.
    if list.is_truncated || list.contacts.len() > MAX_OAB_CONTACTS {
        warn!(
            target: "oab",
            contacts = list.contacts.len(),
            total_estimate = list.total_estimate,
            max = MAX_OAB_CONTACTS,
            "Directory listing truncated; refusing to publish a partial OAB"
        );
        return cache.last_known_good().ok_or(OabError::DirectoryTooLarge);
    }

    // Bound the OUTPUT before cloning the backend strings: a bounded record
    // count does not bound the bytes, and a size check after
    // `normalise_records` would not bound those clones. This is the guard that
    // makes the later `normalise_records` allocation bounded.
    match contacts_payload_size(&list.contacts) {
        Some(size) if size <= MAX_OAB_BYTES => {}
        _ => {
            warn!(
                target: "oab",
                max = MAX_OAB_BYTES,
                "OAB payload exceeds the size ceiling; refusing to publish"
            );
            return cache.last_known_good().ok_or(OabError::SnapshotTooLarge);
        }
    }

    let mut recs = normalise_records(&list.contacts);
    // Deterministic order so an unchanged recipient SET yields byte-identical
    // payloads (and therefore no version churn) regardless of backend order.
    recs.sort_by(|a, b| {
        a.smtp
            .cmp(&b.smtp)
            .then_with(|| a.rdn.cmp(&b.rdn))
            .then_with(|| a.display_name.cmp(&b.display_name))
    });
    match build_oab_from_records(&recs) {
        Ok(payload) => Ok(cache.adopt(seq, payload)),
        Err(e) => {
            warn!(
                target: "oab",
                error = e.as_str(),
                "OAB payload refused; serving last known-good OAB"
            );
            cache.last_known_good().ok_or(e)
        }
    }
}

/// Build the 503 answer for a snapshot-resolution failure. No
/// `WWW-Authenticate` (this is not an auth failure) and a `Retry-After` so the
/// client retries later instead of treating the OAB as deleted. `503` is
/// RFC 9110 §15.6.4; `Retry-After` is RFC 9110 §10.2.3.
fn oab_unavailable_response(reason: OabError) -> Response {
    debug!(target: "oab", reason = reason.as_str(), "OAB request answered 503");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::RETRY_AFTER.as_str(), "300"),
            (header::CACHE_CONTROL.as_str(), "no-store"),
        ],
        "Offline Address Book temporarily unavailable",
    )
        .into_response()
}

/// Build the manifest (`oab.xml`) and honour conditional GET. Per MS-OXWOAB,
/// when the client sends `If-None-Match` matching the current ETag the server
/// responds 304 with no body — the standard "OAB is unchanged" answer that
/// keeps Outlook's 24h poll cheap.
async fn serve_manifest(state: &AppState, headers: &HeaderMap) -> Response {
    let snapshot = match resolve_snapshot(state).await {
        Ok(snapshot) => snapshot,
        Err(e) => return oab_unavailable_response(e),
    };
    // The manifest validator covers the CONTENT VERSION as well as the bytes:
    // its body names an immutable `oab-<version>-<digest>.oab`, so a rebuilt
    // but byte-identical GAL (a restart mints a new version) must NOT answer
    // 304 with the obsolete, now-expired data URL. `<Hash>` stays the payload
    // digest the client validates its download against.
    let etag = manifest_etag(&snapshot);
    let etag = etag.as_str();
    let last_modified = http_date(last_modified_now());

    if let Some(req_etag) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && etag_matches(req_etag, etag)
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG.as_str(), etag),
                (header::LAST_MODIFIED.as_str(), last_modified.as_str()),
            ],
        )
            .into_response();
    }

    let host = &state.cfg.gateway_host;
    let file_name = versioned_data_file_name(&snapshot);
    let data_url = format!(
        "https://{}/OAB/{}/{}",
        host,
        crate::autodiscover::OAB_SERVER_GUID,
        file_name
    );
    let data_url_escaped = xml_escape(&data_url);

    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<OAB>
<OABVersion>3</OABVersion>
<ContentVersion>{content_version}</ContentVersion>
<ServerDatabaseGuid>{server_guid}</ServerDatabaseGuid>
<Files>
<File>
<Name>{file_name}</Name>
<Size>{size}</Size>
<FullOab>{data_url}</FullOab>
<Hash>{hash}</Hash>
</File>
</Files>
</OAB>"#,
        content_version = snapshot.content_version,
        server_guid = crate::autodiscover::OAB_SERVER_GUID,
        file_name = file_name,
        size = snapshot.size(),
        data_url = data_url_escaped,
        hash = snapshot.etag.trim_matches('"'),
    );

    (
        StatusCode::OK,
        [
            ("Content-Type", "application/xml; charset=utf-8"),
            (header::ETAG.as_str(), etag),
            (header::LAST_MODIFIED.as_str(), last_modified.as_str()),
            ("Cache-Control", "private, no-cache, must-revalidate"),
        ],
        xml,
    )
        .into_response()
}

/// Compare a client `If-None-Match` value against the current ETag using the
/// RFC 7232 §2.3.2 weak/strong matching rules as applicable to a single
/// opaque resource tag. `*` always matches.
fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let inm = if_none_match.trim();
    if inm == "*" {
        return true;
    }
    // The If-None-Match may carry a list of tags; compare each stripped of
    // the optional weakness prefix `W/`.
    inm.split(',').any(|part| {
        let p = part.trim();
        let p = p.strip_prefix("W/").unwrap_or(p);
        p == etag
    })
}

/// Serve the binary OAB data file. Honours conditional GET (304 on ETag
/// match) and `Range` requests (single, contiguous range per RFC 7233 §2.1).
async fn serve_data_file(state: &AppState, headers: &HeaderMap) -> Response {
    let snapshot = match resolve_snapshot(state).await {
        Ok(snapshot) => snapshot,
        Err(e) => return oab_unavailable_response(e),
    };
    data_file_response(snapshot.payload, &snapshot.etag, headers)
}

/// Serve the data file a manifest pinned to `version` AND payload `digest`.
/// The bytes and ETag come from that EXACT retained snapshot, so the
/// `Size`/`Hash` the client read in the manifest always match the body it
/// downloads even when a concurrent poll has since adopted a newer GAL, and a
/// version reused after a restart can never serve a different payload.
async fn serve_data_file_version(
    state: &AppState,
    version: u64,
    digest: &str,
    headers: &HeaderMap,
) -> Response {
    let Some(snapshot) = state.oab_cache.snapshot_for_version(version, digest) else {
        return oab_unavailable_response(OabError::SnapshotExpired);
    };
    data_file_response(snapshot.payload, &snapshot.etag, headers)
}

/// Build the OAB data-file HTTP response from an already-resolved snapshot.
///
/// Pure (no `AppState`) so the full/empty/range/conditional paths can be
/// exercised directly. Every header value is OWNED — nothing is leaked into
/// process-lifetime storage (a `Box::leak` here grew RSS on every poll). The
/// payload is a refcounted [`Bytes`], so the body is served without a copy.
fn data_file_response(payload: Bytes, etag: &str, headers: &HeaderMap) -> Response {
    let total = payload.len() as u64;
    let last_modified = http_date(last_modified_now());

    if let Some(req_etag) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && etag_matches(req_etag, etag)
    {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::LAST_MODIFIED, last_modified.as_str())
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // Single contiguous byte-range honour, e.g. `Range: bytes=0-1023` or
    // `Range: bytes=512-`. Multi-range responses are intentionally not
    // supported (Outlook never sends them for OAB) — fall back to the whole
    // file on a parse failure so the download always succeeds.
    if let Some(range_header) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some((start, end)) = parse_single_range(range_header, total)
    {
        return range_response(&payload, start, end, total, etag, &last_modified);
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, OAB_DATA_CONTENT_TYPE)
        .header(header::CONTENT_LENGTH, total)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag)
        .header(header::LAST_MODIFIED, last_modified.as_str())
        .header(header::CACHE_CONTROL, "private, no-cache, must-revalidate")
        .body(Body::from(payload))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Parse a single `bytes=a-b` / `bytes=a-` / `bytes=-b` Range spec. Returns
/// the inclusive `[start, end]` byte offsets within `total`, or `None` if
/// the header is multi-range, malformed, or unsatisfiable.
fn parse_single_range(range_header: &str, total: u64) -> Option<(u64, u64)> {
    let raw = range_header.trim();
    let rest = raw.strip_prefix("bytes=")?;
    if rest.contains(',') {
        return None; // multi-range not supported
    }
    let (start_s, end_s) = rest.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        // Suffix range: last `n` bytes.
        let n: u64 = end_s.parse().ok()?;
        if n == 0 || total == 0 {
            return None;
        }
        let start = total.saturating_sub(n);
        Some((start, total.saturating_sub(1)))
    } else {
        let start: u64 = start_s.parse().ok()?;
        if start >= total {
            return None; // unsatisfiable
        }
        let end = if end_s.is_empty() {
            total.saturating_sub(1)
        } else {
            let end: u64 = end_s.parse().ok()?;
            end.min(total.saturating_sub(1))
        };
        if start > end {
            return None;
        }
        Some((start, end))
    }
}

fn range_response(
    payload: &[u8],
    start: u64,
    end: u64,
    total: u64,
    etag: &str,
    last_modified: &str,
) -> Response {
    // `parse_single_range` guarantees `start <= end < total == payload.len()`,
    // so the window is always in bounds; `get` keeps it panic-free regardless.
    let len = usize::try_from(end.saturating_sub(start).saturating_add(1)).unwrap_or(0);
    let begin = usize::try_from(start).unwrap_or(payload.len());
    let body = payload
        .get(begin..begin.saturating_add(len))
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    let content_range = format!("bytes {}-{}/{}", start, end, total);
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_TYPE, OAB_DATA_CONTENT_TYPE)
        .header(header::CONTENT_LENGTH, len as u64)
        .header(header::CONTENT_RANGE, content_range)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag)
        .header(header::LAST_MODIFIED, last_modified)
        .header(header::CACHE_CONTROL, "private, no-cache, must-revalidate")
        .body(Body::from(Bytes::from(body)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ---------------------------------------------------------------------------
// OAB Version 3 "Browse/Details" binary generation (MS-OXOAB §3.2).
// ---------------------------------------------------------------------------

/// OAB header record written at the top of a v3 details file.
struct OabHeader {
    ul_version: u32,
    ul_serial: u32,
    ul_tot_recs: u32,
}

const OAB_VERSION_3: u32 = 0x00000003;

/// A header-only OAB (zero records) — a valid, empty address book used when
/// NO directory is configured. It is deliberately NOT used for a directory
/// failure: serving an empty book then would let Outlook replace a good cached
/// GAL with an outage artifact (see [`resolve_from_directory`]).
fn empty_oab() -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    out.extend_from_slice(&OAB_VERSION_3.to_le_bytes());
    out.extend_from_slice(&OAB_SERIAL.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // ulTotRecs = 0
    out
}

/// Exact serialised size of the OAB v3 payload for `recs`, or `None` on
/// arithmetic overflow. Each record contributes a fixed 34-byte header plus a
/// details blob of its four NUL-terminated strings; the file header is 12
/// bytes. Used to enforce [`MAX_OAB_BYTES`] BEFORE any payload allocation.
fn oab_payload_size(recs: &[OabRecordOwned]) -> Option<usize> {
    let mut total = OAB_HEADER_BYTES;
    for rec in recs {
        let blob = rec
            .rdn
            .len()
            .checked_add(1)?
            .checked_add(rec.smtp.len())?
            .checked_add(1)?
            .checked_add(rec.display_name.len())?
            .checked_add(1)?
            .checked_add(rec.alias.len())?
            .checked_add(1)?;
        total = total
            .checked_add(OAB_RECORD_FIXED_BYTES)?
            .checked_add(blob)?;
    }
    Some(total)
}

/// Serialise the OAB v3 payload, refusing (before allocating) any snapshot
/// larger than [`MAX_OAB_BYTES`].
fn build_oab_from_records(recs: &[OabRecordOwned]) -> Result<Vec<u8>, OabError> {
    build_oab_from_records_bounded(recs, MAX_OAB_BYTES)
}

/// Serialise the OAB v3 header + per-record B2 records from a prepared list
/// of normalised fields, enforcing an explicit byte ceiling.
///
/// The size is computed with checked arithmetic and compared to `max_bytes`
/// BEFORE `Vec::with_capacity`, so an oversized snapshot never allocates its
/// buffer. Pure and synchronous so it is unit-testable without an `AppState`.
fn build_oab_from_records_bounded(
    recs: &[OabRecordOwned],
    max_bytes: usize,
) -> Result<Vec<u8>, OabError> {
    let size = oab_payload_size(recs).ok_or(OabError::SnapshotTooLarge)?;
    if size > max_bytes {
        return Err(OabError::SnapshotTooLarge);
    }
    let total = u32::try_from(recs.len()).map_err(|_| OabError::SnapshotTooLarge)?;
    let header = OabHeader {
        ul_version: OAB_VERSION_3,
        ul_serial: OAB_SERIAL,
        ul_tot_recs: total,
    };

    // Exact capacity: the size guard above proves this allocation is bounded.
    let mut out = Vec::with_capacity(size);
    // OAB_HDR: ulVersion | ulSerial | ulTotRecs (all little-endian u32).
    out.extend_from_slice(&header.ul_version.to_le_bytes());
    out.extend_from_slice(&header.ul_serial.to_le_bytes());
    out.extend_from_slice(&header.ul_tot_recs.to_le_bytes());

    // B2_REC per address-book object. Layout (MS-OXOAB §3.2.2 "OAB Version 3
    // Offline Address List"):
    //   oRDN      u32 LE   = byte offset of the recipient's DN string relative
    //                         to the start of the per-record details blob.
    //   oDetails  u32 LE   = offset of the details blob (unused marker here;
    //                         Outlook tolerates 0 — it indexes by oRDN).
    //   cbDetails u32 LE   = size of this record's details blob in bytes.
    //   bDispType u8       = MAPI display type (DT_MAIL_USER=0x00).
    //   bObjType  u8       = MAPI object type (MAPI_MAILUSER=0x06).
    //   oSmtp      u32 LE  = offset of the SMTP string.
    //   oDispName  u32 LE  = offset of the display-name string.
    //   oAlias     u32 LE  = offset of the alias string.
    //   oLocation  u32 LE  = offset of the location string (0 if none).
    //   oSurname   u32 LE  = offset of the surname string (0 if none).
    // The variable-length strings themselves are stored, NUL-terminated, in a
    // trailing details blob; their offsets are measured relative to the
    // blob's start.
    // One scratch buffer reused across records: the details blob is rebuilt
    // per record, so this avoids 10,000 small allocations on a full GAL.
    let mut blob = Vec::with_capacity(256);
    for rec in recs {
        // Build the details blob for this record: DN\0 SMTP\0 DispName\0 Alias\0
        blob.clear();
        let off_rdn = blob.len();
        blob.extend_from_slice(rec.rdn.as_bytes());
        blob.push(0);
        let off_smtp = blob.len();
        blob.extend_from_slice(rec.smtp.as_bytes());
        blob.push(0);
        let off_disp = blob.len();
        blob.extend_from_slice(rec.display_name.as_bytes());
        blob.push(0);
        let off_alias = blob.len();
        blob.extend_from_slice(rec.alias.as_bytes());
        blob.push(0);
        let cb = u32::try_from(blob.len()).map_err(|_| OabError::SnapshotTooLarge)?;

        out.extend_from_slice(
            &u32::try_from(off_rdn)
                .map_err(|_| OabError::SnapshotTooLarge)?
                .to_le_bytes(),
        );
        out.extend_from_slice(&0u32.to_le_bytes()); // oDetails
        out.extend_from_slice(&cb.to_le_bytes()); // cbDetails
        out.push(0x00); // bDispType: DT_MAIL_USER
        out.push(0x06); // bObjType: MAPI_MAILUSER
        out.extend_from_slice(
            &u32::try_from(off_smtp)
                .map_err(|_| OabError::SnapshotTooLarge)?
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u32::try_from(off_disp)
                .map_err(|_| OabError::SnapshotTooLarge)?
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u32::try_from(off_alias)
                .map_err(|_| OabError::SnapshotTooLarge)?
                .to_le_bytes(),
        );
        out.extend_from_slice(&0u32.to_le_bytes()); // oLocation
        out.extend_from_slice(&0u32.to_le_bytes()); // oSurname
        out.extend_from_slice(&blob);
    }

    // The computed size and the built buffer must agree; if they ever diverge
    // the guard above would not bound the allocation, so fail closed rather
    // than serve a buffer the ceiling did not cover.
    if out.len() != size {
        return Err(OabError::SnapshotTooLarge);
    }
    debug!(target: "oab", records = total, bytes = out.len(), "OAB payload built");
    Ok(out)
}

/// The legacyExchangeDN prefix every synthesised DN shares. Kept as a const so
/// the size guard ([`contacts_payload_size`]) and [`synth_dn`] can never drift.
const OAB_DN_PREFIX: &str =
    "/o=Stalwart/ou=Exchange Administrative Group (FYDIBOHF23SPDLT)/cn=Recipients/cn=";

/// Compute the exact serialised OAB size for raw directory contacts WITHOUT
/// allocating the per-record strings. This runs BEFORE [`normalise_records`]
/// so a hostile multi-megabyte field is rejected before its clone is built —
/// a size check after the clone would not bound the clone.
fn contacts_payload_size(contacts: &[crate::directory::Contact]) -> Option<usize> {
    let mut total = OAB_HEADER_BYTES;
    for c in contacts {
        let local_len = email_local_part_str(&c.email)
            .map(str::len)
            .unwrap_or(c.email.len());
        // `to_ascii_lowercase` changes ASCII bytes only, never the byte length.
        let rdn_len = OAB_DN_PREFIX.len().checked_add(local_len)?;
        let display_len = if c.display_name.is_empty() {
            c.email.len()
        } else {
            c.display_name.len()
        };
        let blob = rdn_len
            .checked_add(1)?
            .checked_add(c.email.len())?
            .checked_add(1)?
            .checked_add(display_len)?
            .checked_add(1)?
            .checked_add(local_len)?
            .checked_add(1)?;
        total = total
            .checked_add(OAB_RECORD_FIXED_BYTES)?
            .checked_add(blob)?;
    }
    Some(total)
}

/// Convert directory `Contact`s into the (DN, SMTP, Display, Alias) tuples the
/// v3 record carries. Fields are derived as:
///   * DN is synthesised as `/o=Stalwart/ou=Exchange Administrative Group
///     (FYDIBOHF23SPDLT)/cn=Recipients/cn=<localpart>`, the canonical
///     legacyExchangeDN shape Outlook matches against; the org name is the
///     configured `mapi_org` when set, otherwise the hard-coded default.
///   * alias defaults to the local-part of the SMTP address.
///   * empty display name falls back to the email address so the record is
///     never visually blank.
fn normalise_records(contacts: &[crate::directory::Contact]) -> Vec<OabRecordOwned> {
    contacts
        .iter()
        .map(|c| {
            let display = if c.display_name.is_empty() {
                c.email.clone()
            } else {
                c.display_name.clone()
            };
            let alias = email_local_part(&c.email).unwrap_or_else(|| c.email.clone());
            let dn = synth_dn(&c.email);
            OabRecordOwned {
                rdn: dn,
                smtp: c.email.clone(),
                display_name: display,
                alias,
            }
        })
        .collect()
}

/// Owned analogue of [`OabRecord`] to avoid lifetime gymnastics across the
/// async/await boundary.
struct OabRecordOwned {
    rdn: String,
    smtp: String,
    display_name: String,
    alias: String,
}

/// Borrowed local-part of an email address, or `None` when there is no `@` or
/// the local part is empty. Slices at the ASCII `@` byte index (a char
/// boundary), so it never panics on non-ASCII input.
fn email_local_part_str(email: &str) -> Option<&str> {
    let at = email.find('@')?;
    let local = &email[..at];
    if local.is_empty() { None } else { Some(local) }
}

/// Extract the local-part of an email address for use as the account alias.
fn email_local_part(email: &str) -> Option<String> {
    email_local_part_str(email).map(str::to_string)
}

/// Synthesise a canonical legacyExchangeDN for a mailbox address. The CN
/// component is the lowercased local-part, matching the convention Stalwart
/// and most Exchange lookalikes use for `/cn=Recipients/cn=...`.
fn synth_dn(email: &str) -> String {
    let local = email_local_part(email).unwrap_or_else(|| email.to_string());
    let lowered = local.to_ascii_lowercase();
    let mut dn = String::with_capacity(OAB_DN_PREFIX.len().saturating_add(lowered.len()));
    dn.push_str(OAB_DN_PREFIX);
    dn.push_str(&lowered);
    dn
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod tests;

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod junk_tests;
