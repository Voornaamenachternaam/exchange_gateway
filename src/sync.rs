// src/sync.rs
use crate::attachment::{FileAttachment, ParsedEasAttachmentAdd, PreparedAttachment};
use crate::calendar::{
    Attendee, CalendarException, CalendarItem, EasSyncMutation, parse_datetime,
    parse_eas_sync_mutations, parse_ics_event, render_ics,
};
use crate::models::AppState;
use crate::storage::CalendarDeliveryWrite;
use crate::util::{resolve_xml_reference, xml_escape};
use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{Duration, Utc};
use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// [MS-ASCMD] §2.2.3.177.17: Sync collection status 3 = "Invalid
/// synchronization key". (FolderSync uses 9; GetItemEstimate uses 4.)
pub const INVALID_SYNC_KEY_STATUS: &str = "3";
const DEFAULT_WINDOW_SIZE: usize = 100;
const MAX_WINDOW_SIZE: usize = 512;

pub struct PerformSyncParams<'a> {
    pub state: Arc<AppState>,
    pub owner: &'a str,
    pub collection_id: &'a str,
    pub state_collection_id: &'a str,
    pub incoming_sync_key: &'a str,
    pub content_class: &'a str,
    pub opts: SyncOptions,
    pub username: &'a str,
    pub password: &'a str,
    pub client_mutation_responses: &'a str,
    /// Request-scoped identity cache: a Sync request with several calendar
    /// collections loads the owner identity once instead of once per
    /// collection (see [`SyncIdentityCache`]).
    pub identity_cache: Option<&'a SyncIdentityCache>,
}

#[derive(Clone, Debug)]
pub enum ClientMutationResult {
    Add {
        client_id: Option<String>,
        server_id: Option<String>,
        status: &'static str,
        /// Added attachments echoed back as `ClientId` + `FileReference`
        /// ([MS-ASAIRS] §2.2.2.7/§2.2.2.14), so the client learns the
        /// reference it needs to delete the attachment later.
        attachments: Vec<AttachmentEcho>,
    },
    Change {
        server_id: String,
        status: &'static str,
        attachments: Vec<AttachmentEcho>,
    },
    Delete {
        server_id: String,
        status: &'static str,
    },
}

/// One `Attachment` echo in a Sync `Responses` element ([MS-ASAIRS] §2.2.2.7):
/// the only two children a response-side attachment carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentEcho {
    pub client_id: String,
    pub file_reference: String,
}

pub fn generate_server_id(secret: &str, resource_href: &str) -> String {
    // `hmac` 0.13 accepts keys of any length, so `new_from_slice` is infallible
    // in practice. Fall back to a domain-separated SHA-256 rather than panic if
    // a future version ever tightens that contract.
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        let mut hasher = Sha256::new();
        hasher.update(b"exchange-gateway-server-id\0");
        hasher.update(secret.as_bytes());
        hasher.update(b"\0");
        hasher.update(resource_href.as_bytes());
        return URL_SAFE_NO_PAD.encode(hasher.finalize());
    };
    mac.update(resource_href.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

fn sync_seq_to_token(seq: i64) -> String {
    format!("seq:{}", seq.max(0))
}

/// The canonical identity of a calendar event across backend representations.
///
/// The SAME event reaches the gateway through two paths that derive DIFFERENT
/// ServerIds: a client `Add`/`Change` writes it through CalDAV and keys the
/// delivery ledger on `generate_server_id(caldav_href)`, while a JMAP Sync reads
/// it back under `generate_server_id("jmap://calendar/{account}/{id}")`. The
/// per-scope ledger lookup then misses and EAS emits a duplicate `<Add>` for an
/// event the client already holds.
///
/// The iCalendar UID is backend-agnostic, so it is the canonical join key:
/// every event that has been written through either backend has an `item_map`
/// row carrying its UID, and the stored ServerId for that UID is treated as
/// canonical. Because the join collapses the CalDAV and JMAP representations of
/// one event onto a SINGLE `item_map` row (the delivery upsert keys on the
/// joined ServerId), a UID that instead maps to MORE THAN ONE stored ServerId
/// names two DISTINCT events — typically the same UID in two calendar
/// collections, or a forged duplicate. Joining those would make the client see
/// two events as one item and hide one of them, so an ambiguous UID is NOT
/// joined: the href-derived identity is used instead. `by_resource` maps an
/// explicit `resource_href` to the ServerId its mapping was stored under, so an
/// explicitly destroyed JMAP id resolves to the same identity.
/// The comparison identity of a resource href: the PATH (+query) of an absolute
/// `http(s)` URL, else the href verbatim.
///
/// The same resource is addressed both absolutely (a stored CalDAV href, or the
/// URL a REPORT echoes back) and path-only (what `put_event` returns), so keying
/// the identity map on the full string would mint a SECOND ServerId for one
/// event. JMAP pseudo-hrefs (`jmap://…`) are opaque ids and stay verbatim.
fn resource_identity(href: &str) -> std::borrow::Cow<'_, str> {
    let rest = href
        .strip_prefix("https://")
        .or_else(|| href.strip_prefix("http://"));
    match rest {
        None => std::borrow::Cow::Borrowed(href),
        Some(rest) => match rest.find('/') {
            Some(idx) => std::borrow::Cow::Borrowed(&rest[idx..]),
            // A bare origin (`https://host`) has the identity `/`.
            None => std::borrow::Cow::Borrowed("/"),
        },
    }
}

/// [`resource_identity`] for a href the caller already OWNS: a path-only href
/// (the CalDAV common case) is MOVED into the key instead of copied, and only
/// an absolute href allocates — and then only its stripped form.
fn resource_identity_owned(href: String) -> Box<str> {
    // `resource_identity` always returns a SLICE of its input (or the static
    // `/`), so "already path-only" is exactly "the identity is the whole
    // string".
    let stripped = {
        let identity = resource_identity(&href);
        if identity.as_ref() == href.as_str() {
            None
        } else {
            Some(identity.into_owned())
        }
    };
    match stripped {
        Some(stripped) => stripped.into_boxed_str(),
        None => href.into_boxed_str(),
    }
}

struct CalendarIdentity {
    /// UID → `(ServerId, stored_href_is_jmap)`. The href KIND is kept so a UID
    /// join happens ONLY across backends (see [`CalendarIdentity::for_event`]).
    by_uid: HashMap<String, (String, bool)>,
    /// UIDs that map to more than one stored ServerId (distinct events sharing
    /// a UID); never used for a UID join.
    ambiguous_uids: HashSet<String>,
    /// Comparison identity → ServerId. Keys are `Box<str>` so a stored row's
    /// own href string can be moved in rather than copied.
    by_resource: HashMap<Box<str>, String>,
}

impl CalendarIdentity {
    async fn load(state: &Arc<AppState>, owner: &str) -> Result<Self> {
        let mut by_uid: HashMap<String, (String, bool)> = HashMap::new();
        let mut ambiguous_uids: HashSet<String> = HashSet::new();
        let mut by_resource: HashMap<Box<str>, String> = HashMap::new();
        for (uid, resource_href, server_id) in state.storage.list_item_map_identities(owner).await?
        {
            if let Some(uid) = uid.filter(|u| !u.is_empty()) {
                let is_jmap = resource_href.starts_with("jmap://");
                match by_uid.entry(uid) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert((server_id.clone(), is_jmap));
                    }
                    std::collections::hash_map::Entry::Occupied(slot) => {
                        // A second, DIFFERENT ServerId for the same UID means two
                        // distinct events share the UID; the join is unsafe.
                        if slot.get().0 != server_id {
                            ambiguous_uids.insert(slot.key().clone());
                        }
                    }
                }
            }
            by_resource
                .entry(resource_identity_owned(resource_href))
                .or_insert(server_id);
        }
        // The durable JMAP alias table links a JMAP pseudo-href to the canonical
        // ServerId an event was delivered under (a CalDAV-created event read back
        // through JMAP). It overrides the item_map href entry, which after a
        // preserved real href no longer carries the pseudo-href.
        for (resource_href, server_id) in state.storage.list_jmap_id_aliases(owner).await? {
            by_resource.insert(resource_identity_owned(resource_href), server_id);
        }
        Ok(Self {
            by_uid,
            ambiguous_uids,
            by_resource,
        })
    }

    /// The canonical ServerId for a fetched event: the stored identity for its
    /// UID when one exists, is unambiguous, AND comes from the OTHER backend
    /// (the join exists to bridge the JMAP and CalDAV representations of one
    /// event, so a stored CalDAV href pairs only with a fetched `jmap://` href
    /// and vice versa). A UID already stored under the SAME href KIND names a
    /// DISTINCT resource — two events in different collections that happen to
    /// share a UID (CalDAV requires UID uniqueness per collection, not per
    /// account) — so the href-derived identity is used instead; joining them
    /// would collapse B's mapping onto A's and later Change/Delete operations
    /// would target the wrong resource. Otherwise the ServerId derived from
    /// `href`.
    fn for_event(&self, secret: &str, uid: &str, href: &str) -> String {
        let fetched_is_jmap = href.starts_with("jmap://");
        if !uid.is_empty()
            && !self.ambiguous_uids.contains(uid)
            && let Some((existing, stored_is_jmap)) = self.by_uid.get(uid)
            && *stored_is_jmap != fetched_is_jmap
        {
            return existing.clone();
        }
        self.for_href(secret, href)
    }

    /// The canonical ServerId for a bare `href` (an event with no parsed UID,
    /// e.g. an explicitly destroyed JMAP id): the stored identity for that
    /// resource when one exists, else the derived ServerId.
    fn for_href(&self, secret: &str, href: &str) -> String {
        self.by_resource
            .get(resource_identity(href).as_ref())
            .cloned()
            .unwrap_or_else(|| generate_server_id(secret, href))
    }
}

/// Per-request cache of [`CalendarIdentity`] snapshots.
///
/// One EAS `Sync` request can carry several `<Collection>` blocks, and each
/// `perform_sync` would otherwise re-run the two owner-wide scans
/// [`CalendarIdentity::load`] performs — C·O(N) rows for a device syncing C
/// calendars. The cache is scoped to the REQUEST, not the process, because the
/// identity is a snapshot of `item_map` and `jmap_id_alias`: [`invalidate`]
/// MUST be called after any write to either table. A stale snapshot could
/// resolve one event to two different ServerIds, and the client keys its
/// objects by ServerId ([MS-ASCMD]) — a changed ServerId is a Delete+Add on the
/// device.
#[derive(Default)]
pub struct SyncIdentityCache {
    entries: std::sync::Mutex<HashMap<String, Arc<CalendarIdentity>>>,
}

impl SyncIdentityCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every cached snapshot. Call after ANY `item_map` or alias write.
    pub fn invalidate(&self) {
        self.lock().clear();
    }

    async fn get_or_load(
        &self,
        state: &Arc<AppState>,
        owner: &str,
    ) -> Result<Arc<CalendarIdentity>> {
        if let Some(hit) = self.lock().get(owner).cloned() {
            return Ok(hit);
        }
        // The lock is released before the await: it must never be held across
        // the two storage round trips.
        let loaded = Arc::new(CalendarIdentity::load(state, owner).await?);
        self.lock().insert(owner.to_string(), Arc::clone(&loaded));
        Ok(loaded)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<CalendarIdentity>>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn sync_since_from_token(token: Option<&str>) -> i64 {
    token
        .and_then(|raw| raw.strip_prefix("seq:"))
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0)
}

pub fn filter_type_to_start(filter_type: u8) -> chrono::DateTime<Utc> {
    let now = Utc::now();
    match filter_type {
        0 => now - Duration::weeks(520),
        1 => now - Duration::days(1),
        2 => now - Duration::days(3),
        3 => now - Duration::weeks(1),
        4 => now - Duration::weeks(2),
        5 => now - Duration::days(30),
        6 => now - Duration::days(90),
        7 => now - Duration::days(180),
        _ => now - Duration::weeks(52),
    }
}

pub fn invalid_sync_key_response(collection_id: &str, content_class: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:">
  <Collections>
    <Collection>
      <Class>{}</Class>
      <SyncKey>0</SyncKey>
      <CollectionId>{}</CollectionId>
      <Status>{}</Status>
    </Collection>
  </Collections>
</Sync>"#,
        xml_escape(content_class),
        xml_escape(collection_id),
        INVALID_SYNC_KEY_STATUS
    )
}

/// Resolve the CalDAV collection href backing a user-created calendar-family
/// EAS folder from its `CollectionId`, or `None` for a system folder (which
/// keeps the default-calendar behavior).
///
/// A `folder_map` READ failure is propagated as an error, never flattened to
/// `None`: `None` means "system or genuinely unmapped", and the callers treat
/// it as an unscoped collection (the default calendar, or account-wide JMAP
/// events). Conflating a transient storage error with that would let a custom
/// folder Sync leak the default calendar's events; the caller must instead fail
/// retryably.
async fn collection_folder_href(
    state: &Arc<AppState>,
    owner: &str,
    collection_id: &str,
) -> Result<Option<String>> {
    // Callers may pass either the visible CollectionId (the calendar Sync
    // path) or its device-scoped form `{visible}::{device}` (the client-mutation
    // path); `folder_map` is keyed by the visible id. A CalDAV collection href
    // is a valid CollectionId that may itself contain `::`, so the COMPLETE id
    // is looked up first and the device suffix is stripped only when that
    // fails — otherwise `Foo::Bar/` would resolve to `Foo`.
    if let Some(href) = folder_caldav_href(state, owner, collection_id).await? {
        return Ok(Some(href));
    }
    match collection_id.rsplit_once("::") {
        Some((visible, _)) => match folder_caldav_href(state, owner, visible).await? {
            Some(href) => Ok(Some(href)),
            None => unmapped_calendar_collection(visible),
        },
        None => unmapped_calendar_collection(collection_id),
    }
}

/// Classify a calendar CollectionId that has no `folder_map` row.
///
/// A SYSTEM folder (a numeric EAS id, or the distinguished `calendar` alias)
/// keeps the default-calendar behavior. Any OTHER id is a user-created folder
/// whose mapping is gone (deleted, or a stale client) — treating it as
/// "unscoped" would silently sync the DEFAULT calendar into that folder, and an
/// `<Add>` would write into the default calendar instead of the requested one.
/// Fail closed instead: the caller answers a retryable error and the client's
/// next FolderSync drops the vanished folder.
fn unmapped_calendar_collection(collection_id: &str) -> Result<Option<String>> {
    if crate::eas_folders::is_system_folder_id(collection_id)
        || collection_id.eq_ignore_ascii_case("calendar")
    {
        Ok(None)
    } else {
        Err(anyhow!(
            "calendar collection {collection_id} is not mapped to a CalDAV collection"
        ))
    }
}

/// The CalDAV collection href a `folder_map` row backs, or `None` for a system
/// folder or an unmapped id. A storage read failure is an error (see
/// [`collection_folder_href`]).
async fn folder_caldav_href(
    state: &Arc<AppState>,
    owner: &str,
    server_id: &str,
) -> Result<Option<String>> {
    if crate::eas_folders::is_system_folder_id(server_id) {
        return Ok(None);
    }
    match state.storage.get_folder(owner, server_id).await {
        Ok(Some(row)) if row.backend_kind == "caldav" => Ok(Some(row.backend_id)),
        Ok(_) => Ok(None),
        Err(e) => Err(anyhow!(
            "failed to resolve calendar folder {server_id}: {e}"
        )),
    }
}

/// Validate and decode every EAS attachment add up front, before any backend
/// write. A malformed or oversized attachment therefore fails the mutation
/// without creating an event that can never carry its content.
fn prepare_attachments(
    state: &AppState,
    adds: Vec<ParsedEasAttachmentAdd>,
) -> Result<Vec<PreparedAttachment>> {
    // The prepared batch holds every base64 payload in memory until the event
    // PUT, so bound the SUM (not just each attachment): the request body is
    // capped at `max_body_bytes`, and the aggregate must not exceed it. Without
    // this a batch of many small attachments could still hold more than one
    // attachment's worth of bytes.
    let budget = state.cfg.max_body_bytes;
    let mut total = 0usize;
    let mut prepared = Vec::with_capacity(adds.len());
    for att in adds {
        total = total.saturating_add(att.content_base64.len());
        if total > budget {
            return Err(anyhow!(
                "prepared attachment batch ({total} bytes) exceeds the request budget ({budget})"
            ));
        }
        prepared.push(state.attachment_manager.prepare_eas_attachment(att)?);
    }
    Ok(prepared)
}

/// Delete the attachments a Change removed. `delete_attachment` is idempotent
/// (a missing id is `Ok(None)`), so replaying the request is safe.
async fn apply_attachment_deletes(state: &AppState, owner: &str, ids: &[String]) -> Result<()> {
    for id in ids {
        state
            .attachment_manager
            .delete_attachment(owner, id)
            .await?;
    }
    Ok(())
}

pub async fn apply_client_sync_mutations(
    state: Arc<AppState>,
    owner: &str,
    collection_id: &str,
    username: &str,
    password: &str,
    xml: &str,
) -> Result<Vec<ClientMutationResult>> {
    let mutations = parse_eas_sync_mutations(xml)?;
    if mutations.is_empty() {
        return Ok(Vec::new());
    }

    let caldav = state
        .caldav()
        .map_err(|e| anyhow!("CalDAV client unavailable: {e}"))?;
    // Scope mutations to the folder the client is syncing: a custom
    // calendar-family folder ([MS-ASCMD] §2.2.3.186.2 Types 13/15/16/17) has
    // its CalDAV collection href as its CollectionId, so an Add there must land
    // in that collection, not the first calendar returned. A system Calendar
    // folder (CollectionId "1") keeps the default-calendar behavior.
    let collection_href = match collection_folder_href(&state, owner, collection_id).await? {
        Some(href) => caldav.absolute_url(&href)?,
        None => {
            let calendars = caldav.find_user_calendars(username, password).await?;
            calendars
                .first()
                .ok_or_else(|| anyhow!("no calendars found"))?
                .clone()
        }
    };
    let mut results = Vec::new();

    for mutation in mutations {
        match mutation {
            EasSyncMutation::Add {
                client_id,
                item,
                attachment_adds,
            } => {
                // A completed prior attempt answers Status 1 without re-PUTting.
                // An UNFINISHED one (the backend PUT committed but a local write
                // failed) is resumed against the SAME resource: replaying Status
                // 1 there would skip `item_map`, the delivery ledger, and the
                // attachments for an event the client believes it created.
                let mut resume: Option<(String, String)> = None;
                if let Some(client_id) = client_id.as_deref() {
                    match state
                        .storage
                        .get_client_sync_command(owner, collection_id, client_id)
                        .await?
                    {
                        Some((server_id, status)) if status == "1" => {
                            // A completed replay: recompute each attachment's
                            // deterministic FileReference so a client whose first
                            // response was lost still learns the mapping.
                            let attachments = replay_attachment_echoes(
                                owner,
                                server_id.as_deref().unwrap_or_default(),
                                &attachment_adds,
                            );
                            results.push(ClientMutationResult::Add {
                                client_id: Some(client_id.to_string()),
                                server_id,
                                status: "1",
                                attachments,
                            });
                            continue;
                        }
                        Some(_) => {
                            resume = state
                                .storage
                                .get_client_sync_add_pending(owner, collection_id, client_id)
                                .await?;
                        }
                        None => {}
                    }
                }
                // Validate and decode every attachment BEFORE writing the event:
                // a malformed or oversized attachment fails the mutation without
                // creating an event that can never carry its content.
                let prepared = match prepare_attachments(&state, attachment_adds) {
                    Ok(prepared) => prepared,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            client_id = client_id.as_deref().unwrap_or_default(),
                            "EAS calendar Add: attachment rejected"
                        );
                        results.push(ClientMutationResult::Add {
                            client_id,
                            server_id: None,
                            status: "6",
                            attachments: Vec::new(),
                        });
                        continue;
                    }
                };
                let mut item = item;
                if item.uid.is_empty() {
                    item.uid = client_id
                        .clone()
                        .unwrap_or_else(|| Uuid::new_v4().to_string());
                }
                // A1: default ORGANIZER to the user's primary SMTP for meetings.
                let owner_email = crate::util::user_primary_email(username, &state.cfg.mail_domain);
                crate::calendar::ensure_organizer_for_scheduling(&mut item, owner_email.as_deref());
                let ics = render_ics(&item);
                // A resumed Add reuses the resource the earlier attempt already
                // created: re-PUTting the ORIGINAL payload would clobber an edit
                // another client made in between, so its CURRENT etag is taken
                // instead. A resource that vanished (None) falls through to a
                // fresh create.
                let created: Option<(String, String, String)> = match resume {
                    Some((server_id, resource_href)) => {
                        match caldav.get_etag(&resource_href, username, password).await {
                            Ok(Some(etag)) => Some((server_id, resource_href, etag)),
                            Ok(None) => None,
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    client_id = client_id.as_deref().unwrap_or_default(),
                                    "EAS calendar Add resume: failed to read the pending resource; retrying later"
                                );
                                return Err(e);
                            }
                        }
                    }
                    None => None,
                };
                let created = match created {
                    Some(done) => done,
                    None => match caldav
                        .put_event(&collection_href, None, &ics, username, password, None)
                        .await
                    {
                        Ok((resource_href, etag)) => {
                            let server_id =
                                generate_server_id(state.cfg.hmac_secret(), &resource_href);
                            // The backend object now exists and every later step
                            // below can fail. Record the identity as PENDING (with
                            // the resource href) so the client's retry resumes
                            // this item instead of PUTting a SECOND resource under
                            // a fresh href — a duplicated event the user can see.
                            // Failing to record it is fatal: a retry could
                            // otherwise duplicate the event.
                            if let Some(client_id) = client_id.as_deref()
                                && let Err(e) = state
                                    .storage
                                    .put_client_sync_add_pending(
                                        owner,
                                        collection_id,
                                        client_id,
                                        &server_id,
                                        &resource_href,
                                    )
                                    .await
                            {
                                tracing::error!(
                                    error = %e,
                                    client_id,
                                    server_id = %server_id,
                                    "EAS calendar Add: failed to record the pending replay identity; a retry may duplicate the event"
                                );
                                return Err(e.into());
                            }
                            (server_id, resource_href, etag)
                        }
                        Err(_) => {
                            if let Some(client_id) = client_id.as_deref() {
                                let _ = state
                                    .storage
                                    .put_client_sync_command(
                                        owner,
                                        collection_id,
                                        client_id,
                                        None,
                                        "6",
                                    )
                                    .await;
                            }
                            results.push(ClientMutationResult::Add {
                                client_id,
                                server_id: None,
                                status: "6",
                                attachments: Vec::new(),
                            });
                            continue;
                        }
                    },
                };
                let (server_id, resource_href, etag) = created;
                // Persist the attachments BEFORE the item_map, the delivery
                // ledger and the durable completion record. A failure here must
                // NOT be acknowledged as Status 1 (the content is not durable
                // yet); Status 5 is retryable and the write is idempotent per
                // attachment ClientId, so a retry completes the set without
                // creating a duplicate.
                let persisted = match state
                    .attachment_manager
                    .persist_prepared_attachments(owner, &server_id, &prepared)
                    .await
                {
                    Ok(persisted) => persisted,
                    Err(e) => {
                        tracing::error!(
                            error = %e,
                            client_id = client_id.as_deref().unwrap_or_default(),
                            server_id = %server_id,
                            "EAS calendar Add: failed to persist attachments; retryable"
                        );
                        results.push(ClientMutationResult::Add {
                            client_id,
                            server_id: None,
                            status: "5",
                            attachments: Vec::new(),
                        });
                        continue;
                    }
                };
                let attachments = attachment_echoes(&prepared, &persisted);
                state
                    .storage
                    .upsert_item_map(
                        owner,
                        &collection_href,
                        &resource_href,
                        &server_id,
                        &item.uid,
                        &etag,
                    )
                    .await?;
                // The client already holds this item (it just created it), so
                // record it in this scope's ledger: the follow-up Sync must
                // filter it out instead of re-emitting `<Add>`.
                state
                    .storage
                    .upsert_calendar_delivery(owner, collection_id, &server_id, &etag)
                    .await?;
                // Only now is the whole logical mutation durable. Writing the
                // completion record last means a crash before this point is
                // resumed (and the idempotent attachment writes complete the
                // set) instead of being acknowledged with attachments missing.
                if let Some(client_id) = client_id.as_deref()
                    && let Err(e) = state
                        .storage
                        .put_client_sync_command(
                            owner,
                            collection_id,
                            client_id,
                            Some(&server_id),
                            "1",
                        )
                        .await
                {
                    tracing::error!(
                        error = %e,
                        client_id,
                        server_id = %server_id,
                        "EAS calendar Add: failed to mark the item complete; a retry resumes the local writes"
                    );
                    return Err(e.into());
                }
                results.push(ClientMutationResult::Add {
                    client_id,
                    server_id: Some(server_id),
                    status: "1",
                    attachments,
                });
            }
            EasSyncMutation::Change {
                server_id,
                patch,
                attachment_adds,
                attachment_deletes,
                ..
            } => {
                // Validate and decode every attachment BEFORE touching the
                // event, so a malformed or oversized attachment fails the whole
                // Change instead of being dropped after the event was written.
                let prepared = match prepare_attachments(&state, attachment_adds) {
                    Ok(prepared) => prepared,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            server_id = %server_id,
                            "EAS calendar Change: attachment rejected"
                        );
                        results.push(ClientMutationResult::Change {
                            server_id,
                            status: "6",
                            attachments: Vec::new(),
                        });
                        continue;
                    }
                };
                let Some(existing) = state
                    .storage
                    .get_ews_item_by_server_id(owner, &server_id)
                    .await?
                else {
                    results.push(ClientMutationResult::Change {
                        server_id,
                        status: "6",
                        attachments: Vec::new(),
                    });
                    continue;
                };
                let event_href = existing.resource_href.as_str();
                let (existing_ics, existing_etag) =
                    caldav.get_event(event_href, username, password).await?;
                let mut item = parse_ics_event(&existing_ics)
                    .ok_or_else(|| anyhow!("failed parsing existing calendar item"))?;
                if let Some(v) = patch.uid {
                    item.uid = v;
                }
                if let Some(v) = patch.subject {
                    item.subject = v;
                }
                if let Some(v) = patch.description {
                    item.description = v;
                }
                if let Some(v) = patch.location {
                    item.location = v;
                }
                if let Some(v) = patch.start {
                    item.start = v;
                }
                if let Some(v) = patch.end {
                    item.end = v;
                }
                if let Some(v) = patch.all_day {
                    item.all_day = v;
                }
                if let Some(v) = patch.dtstamp {
                    item.dtstamp = Some(v);
                }
                if let Some(v) = patch.timezone {
                    item.timezone = Some(v);
                }
                if let Some(v) = patch.timezone_blob {
                    item.timezone_blob = Some(v);
                }
                if let Some(v) = patch.rrule {
                    item.rrule = Some(v);
                }
                if let Some(v) = patch.exdates {
                    item.exdates = v;
                }
                if let Some(v) = patch.organizer_name {
                    item.organizer_name = Some(v);
                }
                if let Some(v) = patch.organizer_email {
                    item.organizer_email = Some(v);
                }
                if let Some(v) = patch.attendees {
                    item.attendees = v;
                }
                if let Some(v) = patch.categories {
                    item.categories = v;
                }
                if let Some(v) = patch.busy_status {
                    item.busy_status = Some(v);
                }
                if let Some(v) = patch.sensitivity {
                    item.sensitivity = Some(v);
                }
                if let Some(v) = patch.reminder {
                    item.reminder = Some(v);
                }
                if let Some(v) = patch.response_requested {
                    item.response_requested = Some(v);
                }
                if let Some(v) = patch.disallow_new_time_proposal {
                    item.disallow_new_time_proposal = Some(v);
                }
                if let Some(v) = patch.appointment_reply_time {
                    item.appointment_reply_time = Some(v);
                }
                if let Some(v) = patch.meeting_status {
                    item.meeting_status = Some(v);
                }
                if let Some(v) = patch.response_type {
                    item.response_type = Some(v);
                }
                if let Some(v) = patch.online_meeting_conf_link {
                    item.online_meeting_conf_link = Some(v);
                }
                if let Some(v) = patch.online_meeting_external_link {
                    item.online_meeting_external_link = Some(v);
                }
                if let Some(v) = patch.client_uid {
                    item.client_uid = Some(v);
                }
                if let Some(v) = patch.exceptions {
                    item.exceptions = v;
                }
                // A1: default ORGANIZER to the user's primary SMTP for meetings.
                let owner_email = crate::util::user_primary_email(username, &state.cfg.mail_domain);
                crate::calendar::ensure_organizer_for_scheduling(&mut item, owner_email.as_deref());
                let ics = render_ics(&item);
                match caldav
                    .put_event(
                        event_href,
                        Some(event_href),
                        &ics,
                        username,
                        password,
                        existing_etag.as_deref().or(existing.etag.as_deref()),
                    )
                    .await
                {
                    Ok((resource_href, etag)) => {
                        // Apply attachment changes BEFORE the item_map and the
                        // delivery ledger: a failure must not be acknowledged as
                        // Status 1. Both operations are idempotent (a missing
                        // delete id is `Ok(None)` and an add is upserted by its
                        // ClientId), so a retry completes the set without
                        // duplicating.
                        if let Err(e) =
                            apply_attachment_deletes(&state, owner, &attachment_deletes).await
                        {
                            tracing::error!(
                                error = %e,
                                server_id = %server_id,
                                "EAS calendar Change: failed to delete attachments; retryable"
                            );
                            results.push(ClientMutationResult::Change {
                                server_id,
                                status: "5",
                                attachments: Vec::new(),
                            });
                            continue;
                        }
                        let persisted = match state
                            .attachment_manager
                            .persist_prepared_attachments(owner, &server_id, &prepared)
                            .await
                        {
                            Ok(persisted) => persisted,
                            Err(e) => {
                                tracing::error!(
                                    error = %e,
                                    server_id = %server_id,
                                    "EAS calendar Change: failed to persist attachments; retryable"
                                );
                                results.push(ClientMutationResult::Change {
                                    server_id,
                                    status: "5",
                                    attachments: Vec::new(),
                                });
                                continue;
                            }
                        };
                        let attachments = attachment_echoes(&prepared, &persisted);
                        state
                            .storage
                            .upsert_item_map(
                                owner,
                                event_href,
                                &resource_href,
                                &server_id,
                                &item.uid,
                                &etag,
                            )
                            .await?;
                        // The client just applied this change locally; record the
                        // new ETag so the follow-up Sync does not re-emit
                        // `<Change>` for it.
                        state
                            .storage
                            .upsert_calendar_delivery(owner, collection_id, &server_id, &etag)
                            .await?;
                        results.push(ClientMutationResult::Change {
                            server_id,
                            status: "1",
                            attachments,
                        });
                    }
                    Err(_) => results.push(ClientMutationResult::Change {
                        server_id,
                        status: "6",
                        attachments: Vec::new(),
                    }),
                }
            }
            EasSyncMutation::Delete { server_id, .. } => {
                let Some(existing) = state
                    .storage
                    .get_ews_item_by_server_id(owner, &server_id)
                    .await?
                else {
                    results.push(ClientMutationResult::Delete {
                        server_id,
                        status: "6",
                    });
                    continue;
                };
                let event_href = existing.resource_href.as_str();
                match caldav
                    .delete_event(event_href, username, password, existing.etag.as_deref())
                    .await
                {
                    Ok(()) => {
                        // Commit the tombstone, journal delete, item_map,
                        // delivery-ledger and attachment removals in ONE
                        // transaction: a partial failure must not acknowledge
                        // the delete while leaving the item's content behind.
                        if let Err(e) = state
                            .storage
                            .delete_calendar_item_cascade(owner, collection_id, &server_id)
                            .await
                        {
                            tracing::error!(
                                error = %e,
                                server_id = %server_id,
                                "EAS calendar Delete: failed to commit the local delete; retryable"
                            );
                            results.push(ClientMutationResult::Delete {
                                server_id,
                                status: "5",
                            });
                            continue;
                        }
                        results.push(ClientMutationResult::Delete {
                            server_id,
                            status: "1",
                        });
                    }
                    Err(_) => results.push(ClientMutationResult::Delete {
                        server_id,
                        status: "6",
                    }),
                }
            }
        }
    }
    Ok(results)
}

pub fn render_client_mutation_responses(results: &[ClientMutationResult]) -> String {
    if results.is_empty() {
        return String::new();
    }
    let mut xml = String::with_capacity(512);
    xml.push_str("<Responses>");
    for result in results {
        match result {
            ClientMutationResult::Add {
                client_id,
                server_id,
                status,
                attachments,
            } => {
                xml.push_str("<Add>");
                if let Some(client_id) = client_id {
                    let _ = write!(xml, "<ClientId>{}</ClientId>", xml_escape(client_id));
                }
                if let Some(server_id) = server_id {
                    let _ = write!(xml, "<ServerId>{}</ServerId>", xml_escape(server_id));
                }
                render_attachment_echoes(&mut xml, attachments);
                let _ = write!(xml, "<Status>{}</Status></Add>", status);
            }
            ClientMutationResult::Change {
                server_id,
                status,
                attachments,
            } => {
                let _ = write!(
                    xml,
                    "<Change><ServerId>{}</ServerId>",
                    xml_escape(server_id)
                );
                render_attachment_echoes(&mut xml, attachments);
                let _ = write!(xml, "<Status>{}</Status></Change>", status);
            }
            ClientMutationResult::Delete { server_id, status } => {
                let _ = write!(
                    xml,
                    "<Delete><ServerId>{}</ServerId><Status>{}</Status></Delete>",
                    xml_escape(server_id),
                    status
                );
            }
        }
    }
    xml.push_str("</Responses>");
    xml
}

/// Render the `ClientId` + `FileReference` echo for added attachments
/// ([MS-ASAIRS] §2.2.2.7: the only two children of a response-side
/// `Attachment`). The `AirSyncBase` prefix is declared on every Sync response
/// root that carries this string.
fn render_attachment_echoes(xml: &mut String, attachments: &[AttachmentEcho]) {
    if attachments.is_empty() {
        return;
    }
    xml.push_str("<ApplicationData><AirSyncBase:Attachments>");
    for attachment in attachments {
        let _ = write!(
            xml,
            "<AirSyncBase:Attachment><AirSyncBase:ClientId>{}</AirSyncBase:ClientId>\
<AirSyncBase:FileReference>{}</AirSyncBase:FileReference></AirSyncBase:Attachment>",
            xml_escape(&attachment.client_id),
            xml_escape(&attachment.file_reference)
        );
    }
    xml.push_str("</AirSyncBase:Attachments></ApplicationData>");
}

/// Pair each persisted attachment with its client id, in the order they were
/// persisted.
fn attachment_echoes(
    prepared: &[PreparedAttachment],
    persisted: &[FileAttachment],
) -> Vec<AttachmentEcho> {
    prepared
        .iter()
        .zip(persisted.iter())
        .filter_map(|(prepared, persisted)| {
            prepared
                .client_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| AttachmentEcho {
                    client_id: id.to_string(),
                    file_reference: persisted.id.clone(),
                })
        })
        .collect()
}

/// Recompute the deterministic `FileReference` for each attachment of a
/// completed (replayed) Add, so a client whose first response was lost still
/// learns the mapping.
fn replay_attachment_echoes(
    owner: &str,
    server_id: &str,
    adds: &[ParsedEasAttachmentAdd],
) -> Vec<AttachmentEcho> {
    adds.iter()
        .filter_map(|add| {
            add.client_id
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| AttachmentEcho {
                    client_id: id.to_string(),
                    file_reference: crate::attachment::attachment_file_reference(
                        owner, server_id, id,
                    ),
                })
        })
        .collect()
}

fn class_placeholder_app_data(content_class: &str, owner: &str) -> String {
    match content_class.to_ascii_lowercase().as_str() {
        "contacts" => format!(
            "<Contacts:FirstName>Exchange</Contacts:FirstName><Contacts:LastName>User</Contacts:LastName><Contacts:Email1Address>{}</Contacts:Email1Address><Contacts:CompanyName>Stalwart</Contacts:CompanyName>",
            xml_escape(owner)
        ),
        "tasks" => "<Tasks:Subject>Welcome Task</Tasks:Subject><Tasks:Importance>1</Tasks:Importance><Tasks:Complete>0</Tasks:Complete>".to_string(),
        "notes" => "<Notes:Subject>Welcome Note</Notes:Subject><Notes:MessageClass>IPM.StickyNote</Notes:MessageClass><Notes:Body>Exchange Gateway notes class sync profile.</Notes:Body>".to_string(),
        "documentlibrary" | "documents" => "<DocumentLibrary:DisplayName>Gateway Document</DocumentLibrary:DisplayName><DocumentLibrary:IsFolder>0</DocumentLibrary:IsFolder>".to_string(),
        "sms" | "text" => "<AirSyncBase:Body><AirSyncBase:Type>1</AirSyncBase:Type><AirSyncBase:Data>SMS profile enabled</AirSyncBase:Data></AirSyncBase:Body>".to_string(),
        "rightsmanagement" => "<RightsManagement:RightsManagementSupport>1</RightsManagement:RightsManagementSupport>".to_string(),
        _ => String::new(),
    }
}

pub(crate) fn map_rrule_to_recurrence_xml(rrule: &str) -> Option<String> {
    let parts: Vec<&str> = rrule.split(';').collect();
    let mut freq: Option<u8> = None;
    let mut interval = 1u32;
    let mut day_of_week = String::new();
    let mut day_of_month = 1u32;
    let mut month_of_year = 1u32;
    let mut week_of_month = 0i32;
    let mut until: Option<String> = None;
    let mut occurrences: Option<u32> = None;
    let mut first_day_of_week: Option<u32> = None;
    for part in parts {
        if let Some(idx) = part.find('=') {
            let k = &part[..idx];
            let v = &part[idx + 1..];
            match k {
                "FREQ" => match v {
                    "DAILY" => freq = Some(0),
                    "WEEKLY" => freq = Some(1),
                    "MONTHLY" => freq = Some(2),
                    "YEARLY" => freq = Some(5),
                    _ => {}
                },
                "INTERVAL" => interval = v.parse().unwrap_or(1),
                "BYDAY" => {
                    let mut mask = 0u8;
                    for d in v.split(',') {
                        let (ordinal, day_code) = if d.len() > 2 {
                            (&d[..d.len() - 2], &d[d.len() - 2..])
                        } else {
                            ("", d)
                        };
                        if !ordinal.is_empty() {
                            week_of_month = ordinal.parse::<i32>().unwrap_or(0);
                        }
                        match day_code {
                            "SU" => mask |= 1,
                            "MO" => mask |= 2,
                            "TU" => mask |= 4,
                            "WE" => mask |= 8,
                            "TH" => mask |= 16,
                            "FR" => mask |= 32,
                            "SA" => mask |= 64,
                            _ => {}
                        }
                    }
                    day_of_week = mask.to_string();
                }
                "BYMONTHDAY" => day_of_month = v.parse().unwrap_or(1),
                "BYMONTH" => month_of_year = v.parse().unwrap_or(1),
                "UNTIL" => {
                    if let Some(dt) = parse_datetime(v) {
                        until = Some(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string());
                    }
                }
                "COUNT" => occurrences = v.parse().ok(),
                "WKST" => {
                    first_day_of_week = Some(match v {
                        "SU" => 1,
                        "MO" => 2,
                        "TU" => 3,
                        "WE" => 4,
                        "TH" => 5,
                        "FR" => 6,
                        "SA" => 7,
                        _ => 2,
                    })
                }
                _ => {}
            }
        }
    }
    let mut freq_val = freq?;
    if week_of_month != 0 {
        freq_val = match freq_val {
            2 => 3,
            5 => 6,
            other => other,
        };
    }
    let mut xml = String::with_capacity(512);
    xml.push_str("<Calendar:Recurrence>");
    let _ = write!(xml, "<Calendar:Type>{freq_val}</Calendar:Type>");
    let _ = write!(xml, "<Calendar:Interval>{interval}</Calendar:Interval>");
    if !day_of_week.is_empty() {
        let _ = write!(
            xml,
            "<Calendar:DayOfWeek>{}</Calendar:DayOfWeek>",
            day_of_week
        );
    }
    if matches!(freq_val, 2 | 3 | 5 | 6) {
        let _ = write!(
            xml,
            "<Calendar:DayOfMonth>{}</Calendar:DayOfMonth>",
            day_of_month
        );
    }
    if matches!(freq_val, 3 | 6) && week_of_month != 0 {
        let normalized = if week_of_month < 0 {
            5
        } else {
            week_of_month as u32
        };
        let _ = write!(
            xml,
            "<Calendar:WeekOfMonth>{}</Calendar:WeekOfMonth>",
            normalized
        );
    }
    if matches!(freq_val, 5 | 6) {
        let _ = write!(
            xml,
            "<Calendar:MonthOfYear>{}</Calendar:MonthOfYear>",
            month_of_year
        );
    }
    if matches!(freq_val, 2 | 3 | 5 | 6) {
        xml.push_str("<Calendar:CalendarType>0</Calendar:CalendarType>");
    }
    if let Some(v) = until {
        let _ = write!(xml, "<Calendar:Until>{}</Calendar:Until>", xml_escape(&v));
    }
    if let Some(v) = occurrences {
        let _ = write!(xml, "<Calendar:Occurrences>{}</Calendar:Occurrences>", v);
    }
    if let Some(v) = first_day_of_week {
        let _ = write!(
            xml,
            "<Calendar:FirstDayOfWeek>{}</Calendar:FirstDayOfWeek>",
            v
        );
    }
    // NOTE: <Calendar:StartTimeZone>/<EndTimeZone> are item-level calendar
    // properties (rendered standalone from the item's zone in
    // `render_calendar_app_data`), NOT legal children of <Calendar:Recurrence>
    // per MS-ASCAL §2.2.3.8. The recurrence time-zone is conveyed by the
    // parent <Calendar:Timezone> blob; emitting StartTimeZone/EndTimeZone here
    // (as the legacy code did, with a raw IANA string) was both malformed and
    // drifted from the authoritative iCalendar RRULE boundaries, so it is no
    // longer produced inside the Recurrence body.
    xml.push_str("</Calendar:Recurrence>");
    Some(xml)
}

fn render_attendee_xml(attendee: &Attendee) -> String {
    let mut xml = String::with_capacity(256);
    xml.push_str("<Calendar:Attendee>");
    if !attendee.email.is_empty() {
        let _ = write!(
            xml,
            "<Calendar:Email>{}</Calendar:Email>",
            xml_escape(&attendee.email)
        );
    }
    if let Some(name) = attendee.name.as_deref().filter(|v| !v.is_empty()) {
        let _ = write!(xml, "<Calendar:Name>{}</Calendar:Name>", xml_escape(name));
    } else if !attendee.email.is_empty() {
        let _ = write!(
            xml,
            "<Calendar:Name>{}</Calendar:Name>",
            xml_escape(&attendee.email)
        );
    }
    if let Some(v) = attendee.attendee_type {
        let _ = write!(xml, "<Calendar:AttendeeType>{}</Calendar:AttendeeType>", v);
    }
    if let Some(v) = attendee.attendee_status {
        let _ = write!(
            xml,
            "<Calendar:AttendeeStatus>{}</Calendar:AttendeeStatus>",
            v
        );
    }
    xml.push_str("</Calendar:Attendee>");
    xml
}

fn derived_meeting_status(item: &CalendarItem) -> u8 {
    if let Some(v) = item.meeting_status {
        return v;
    }
    let is_meeting = !item.attendees.is_empty();
    let organizer = item
        .organizer_email
        .as_deref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    if !is_meeting {
        0
    } else if organizer {
        1
    } else {
        3
    }
}

fn derived_response_type(item: &CalendarItem) -> Option<u8> {
    if let Some(v) = item.response_type {
        return Some(v);
    }
    if derived_meeting_status(item) == 1 {
        return Some(1);
    }
    item.attendees.iter().find_map(|a| match a.attendee_status {
        Some(2) => Some(2),
        Some(3) => Some(3),
        Some(4) => Some(4),
        Some(5) => Some(5),
        _ => None,
    })
}

fn render_exception_xml(
    exception: &CalendarException,
    item: &CalendarItem,
    options: &crate::eas_sync_options::EasSyncCollectionOptions,
) -> String {
    let mut xml = String::with_capacity(1024);
    xml.push_str("<Calendar:Exception>");
    let _ = write!(
        xml,
        "<Calendar:ExceptionStartTime>{}</Calendar:ExceptionStartTime>",
        exception.exception_start.format("%Y-%m-%dT%H:%M:%SZ")
    );
    if exception.deleted {
        xml.push_str("<Calendar:Deleted>1</Calendar:Deleted></Calendar:Exception>");
        return xml;
    }
    if let Some(v) = &exception.subject {
        let _ = write!(
            xml,
            "<Calendar:Subject>{}</Calendar:Subject>",
            xml_escape(v)
        );
    }
    if let Some(v) = exception.start {
        let _ = write!(
            xml,
            "<Calendar:StartTime>{}</Calendar:StartTime>",
            v.format("%Y-%m-%dT%H:%M:%SZ")
        );
    }
    if let Some(v) = exception.end {
        let _ = write!(
            xml,
            "<Calendar:EndTime>{}</Calendar:EndTime>",
            v.format("%Y-%m-%dT%H:%M:%SZ")
        );
    }
    if let Some(v) = exception.all_day {
        xml.push_str(if v {
            "<Calendar:AllDayEvent>1</Calendar:AllDayEvent>"
        } else {
            "<Calendar:AllDayEvent>0</Calendar:AllDayEvent>"
        });
    }
    if let Some(v) = &exception.location {
        let _ = write!(
            xml,
            "<AirSyncBase:Location><AirSyncBase:DisplayName>{}</AirSyncBase:DisplayName></AirSyncBase:Location>",
            xml_escape(v)
        );
    }
    if let Some(v) = exception.busy_status {
        let _ = write!(xml, "<Calendar:BusyStatus>{}</Calendar:BusyStatus>", v);
    }
    if let Some(v) = exception.sensitivity {
        let _ = write!(xml, "<Calendar:Sensitivity>{}</Calendar:Sensitivity>", v);
    }
    if let Some(v) = exception.reminder {
        let _ = write!(xml, "<Calendar:Reminder>{}</Calendar:Reminder>", v);
    }
    if let Some(v) = exception.appointment_reply_time {
        let _ = write!(
            xml,
            "<Calendar:AppointmentReplyTime>{}</Calendar:AppointmentReplyTime>",
            v.format("%Y-%m-%dT%H:%M:%SZ")
        );
    }
    if let Some(v) = exception.meeting_status {
        let _ = write!(
            xml,
            "<Calendar:MeetingStatus>{}</Calendar:MeetingStatus>",
            v
        );
    } else {
        let _ = write!(
            xml,
            "<Calendar:MeetingStatus>{}</Calendar:MeetingStatus>",
            derived_meeting_status(item)
        );
    }
    if let Some(v) = exception
        .response_type
        .or_else(|| derived_response_type(item))
    {
        let _ = write!(xml, "<Calendar:ResponseType>{}</Calendar:ResponseType>", v);
    }
    if let Some(cats) = &exception.categories
        && !cats.is_empty()
    {
        xml.push_str("<Calendar:Categories>");
        for cat in cats {
            let _ = write!(
                xml,
                "<Calendar:Category>{}</Calendar:Category>",
                xml_escape(cat)
            );
        }
        xml.push_str("</Calendar:Categories>");
    } else if !item.categories.is_empty() {
        xml.push_str("<Calendar:Categories>");
        for cat in &item.categories {
            let _ = write!(
                xml,
                "<Calendar:Category>{}</Calendar:Category>",
                xml_escape(cat)
            );
        }
        xml.push_str("</Calendar:Categories>");
    }
    if let Some(attendees) = &exception.attendees
        && !attendees.is_empty()
    {
        xml.push_str("<Calendar:Attendees>");
        for a in attendees {
            xml.push_str(&render_attendee_xml(a));
        }
        xml.push_str("</Calendar:Attendees>");
    }
    if let Some(desc) = &exception.description {
        // The negotiated options apply to exception bodies exactly as to the
        // parent item's body ([MS-ASCMD] §2.2.3.125.6 options are
        // collection-scoped, not item-scoped).
        xml.push_str(&render_calendar_body_xml(desc, options));
    }
    xml.push_str("</Calendar:Exception>");
    xml
}

/// True when `tz` is a UTC (zero-offset, no-DST) id, i.e. an event whose
/// wall-clock equals its UTC instant and needs no EAS `Timezone` blob. EAS
/// clients treat a UTC event's times as absolute instants; emitting a TZI
/// blob for UTC is redundant and several clients render it as an
/// unspecified-failure when the blob's transitions are all zeroed, so the
/// canonical UTC ids are omitted (MS-ASCAL §2.2.3.9: the `Timezone` element
/// is "OPTIONAL" and only present for non-UTC events).
fn is_utc_zone(tz: &str) -> bool {
    matches!(
        tz,
        "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" | "Etc/GMT0" | "Etc/GMT+0" | "Etc/GMT-0"
    )
}

/// Render the `<AirSyncBase:Body>` element for a calendar item, honoring the
/// negotiated BodyPreference chain ([MS-ASAIRS] §2.2.2.12, §2.2.2.3.2).
///
/// The native storage format of a calendar description is plain text
/// ([MS-ASAIRS] §2.2.2.41.1). For protocol versions 16.0 and 16.1 the only
/// valid Type values for calendar items are 1 (plain text) and 2 (HTML), so
/// RTF/MIME preferences fall back to plain text.
fn render_calendar_body_xml(
    description: &str,
    options: &crate::eas_sync_options::EasSyncCollectionOptions,
) -> String {
    use crate::eas_sync_options::{NativeBodyType, negotiate_body, truncate_utf8_bytes};

    let negotiated = negotiate_body(options, NativeBodyType::PlainText, description.len());
    let mut body_type = match negotiated.body_type {
        1 | 2 => negotiated.body_type,
        _ => 1,
    };
    let mut full_content = if body_type == 2 {
        crate::email::plain_to_minimal_html(description)
    } else {
        description.to_string()
    };
    // Conversion can grow the content (the minimal-HTML wrapper):
    // AllOrNone compares against the bytes actually returned, so
    // re-negotiate with the converted size — and honor the type the
    // re-negotiation selects. A Type 2 chain that fit the plain
    // description can be AllOrNone-skipped once converted; the
    // re-negotiation then falls back exactly like the email renderer,
    // and the served format must follow the selected preference so the
    // emitted <Type>, the truncation limit, and the content all come
    // from the same negotiated entry.
    let mut negotiated = negotiated;
    if body_type == 2 {
        negotiated = negotiate_body(options, NativeBodyType::PlainText, full_content.len());
        let renegotiated_type = match negotiated.body_type {
            1 | 2 => negotiated.body_type,
            _ => body_type,
        };
        if renegotiated_type != body_type {
            body_type = renegotiated_type;
            full_content = if body_type == 2 {
                crate::email::plain_to_minimal_html(description)
            } else {
                description.to_string()
            };
        }
    }
    let true_size = full_content.len();
    let (data, truncated) = if negotiated.data_withheld {
        (String::new(), false)
    } else {
        match negotiated.truncation_size {
            Some(limit) => {
                let (slice, cut) = truncate_utf8_bytes(&full_content, limit);
                (slice.to_owned(), cut)
            }
            None => (full_content.clone(), false),
        }
    };

    let mut xml = String::with_capacity(256);
    let _ = write!(
        xml,
        "<AirSyncBase:Body><AirSyncBase:Type>{}</AirSyncBase:Type>",
        body_type
    );
    let _ = write!(
        xml,
        "<AirSyncBase:EstimatedDataSize>{}</AirSyncBase:EstimatedDataSize>",
        true_size
    );
    if truncated {
        xml.push_str("<AirSyncBase:Truncated>1</AirSyncBase:Truncated>");
    }
    if !data.is_empty() {
        // Data is XML character data ([MS-ASDTYPE] §2.3): strip the
        // characters XML 1.0 forbids even in escaped form before escaping
        // the remainder. A withheld body (data_withheld) emits no Data.
        let _ = write!(
            xml,
            "<AirSyncBase:Data>{}</AirSyncBase:Data>",
            xml_escape(&crate::email::sanitize_for_xml(&data))
        );
    }
    // [MS-ASAIRS] §2.2.2.35.1: no Preview alongside a Type 1 body carrying
    // valid Data — the body itself is the preview source. The preview is
    // always cut from the FULL body ([MS-ASAIRS] §2.2.2.35.1: the element
    // "specifies a preview of the message body"), not from the truncated
    // Data slice, so the client's `Preview` length setting keeps its meaning
    // even when TruncationSize cut the body to less.
    if let Some(chars) = negotiated.preview
        && !(body_type == 1 && !data.is_empty())
    {
        let preview_source = if body_type == 2 {
            crate::eas_sync_options::html_to_plain_text(&full_content)
        } else {
            full_content.clone()
        };
        let _ = write!(
            xml,
            "<AirSyncBase:Preview>{}</AirSyncBase:Preview>",
            xml_escape(&crate::eas_sync_options::preview_text(
                &crate::email::sanitize_for_xml(&preview_source),
                chars
            ))
        );
    }
    xml.push_str("</AirSyncBase:Body>");
    xml
}

/// Options-aware calendar AppData: the `<AirSyncBase:Body>` block follows the
/// negotiated BodyPreference chain ([MS-ASAIRS] §2.2.2.12); with no
/// preferences the native plain-text rendition is served untruncated.
pub(crate) fn render_calendar_app_data_with_options(
    item: &CalendarItem,
    options: &crate::eas_sync_options::EasSyncCollectionOptions,
) -> String {
    let mut xml = String::with_capacity(2048);
    xml.push_str(&render_calendar_app_data_prefix(item));
    xml.push_str(&render_calendar_body_xml(&item.description, options));
    xml.push_str("<AirSyncBase:NativeBodyType>1</AirSyncBase:NativeBodyType>");
    xml.push_str(&render_calendar_app_data_suffix(item, options));
    xml
}

/// Everything `<ApplicationData>` emits before the `<AirSyncBase:Body>`
/// block for a calendar item.
fn render_calendar_app_data_prefix(item: &CalendarItem) -> String {
    let mut xml = String::with_capacity(1024);
    let _ = write!(
        xml,
        "<Calendar:Subject>{}</Calendar:Subject>",
        xml_escape(&item.subject)
    );
    let _ = write!(
        xml,
        "<Calendar:StartTime>{}</Calendar:StartTime>",
        item.start.format("%Y-%m-%dT%H:%M:%SZ")
    );
    let _ = write!(
        xml,
        "<Calendar:EndTime>{}</Calendar:EndTime>",
        item.end.format("%Y-%m-%dT%H:%M:%SZ")
    );
    let _ = write!(
        xml,
        "<Calendar:DtStamp>{}</Calendar:DtStamp>",
        item.dtstamp
            .unwrap_or_else(Utc::now)
            .format("%Y-%m-%dT%H:%M:%SZ")
    );
    xml.push_str(if item.all_day {
        "<Calendar:AllDayEvent>1</Calendar:AllDayEvent>"
    } else {
        "<Calendar:AllDayEvent>0</Calendar:AllDayEvent>"
    });
    if !item.all_day
        && let Some(v) = &item.timezone
        && !is_utc_zone(v)
    {
        // EAS `Calendar:Timezone` is a base64 Windows TZI blob (MS-ASSETTINGS
        // / MS-ASCAL §2.2.3.9). Convert from the stored IANA id; if unmappable
        // omit the element (Android then interprets times as UTC, matching the
        // prior behaviour). UTC events carry no offset/DST so the blob is
        // omitted for them too (`is_utc_zone`), keeping the element OPTIONAL
        // per spec and avoiding a zeroed-TZI that some clients reject.
        if let Some(blob) = crate::timezone::iana_to_eas_timezone_blob(v) {
            let _ = write!(
                xml,
                "<Calendar:Timezone>{}</Calendar:Timezone>",
                xml_escape(&blob)
            );
        }
    }
    if let Some(v) = item.busy_status {
        let _ = write!(xml, "<Calendar:BusyStatus>{}</Calendar:BusyStatus>", v);
    }
    if let Some(v) = item.sensitivity {
        let _ = write!(xml, "<Calendar:Sensitivity>{}</Calendar:Sensitivity>", v);
    }
    if let Some(v) = item.reminder {
        let _ = write!(xml, "<Calendar:Reminder>{}</Calendar:Reminder>", v);
    }
    if !item.location.is_empty() {
        let _ = write!(
            xml,
            "<AirSyncBase:Location><AirSyncBase:DisplayName>{}</AirSyncBase:DisplayName></AirSyncBase:Location>",
            xml_escape(&item.location)
        );
    }
    if let Some(v) = &item.organizer_name {
        let _ = write!(
            xml,
            "<Calendar:OrganizerName>{}</Calendar:OrganizerName>",
            xml_escape(v)
        );
    }
    if let Some(v) = &item.organizer_email {
        let _ = write!(
            xml,
            "<Calendar:OrganizerEmail>{}</Calendar:OrganizerEmail>",
            xml_escape(v)
        );
    }
    if !item.attendees.is_empty() {
        xml.push_str("<Calendar:Attendees>");
        for a in &item.attendees {
            xml.push_str(&render_attendee_xml(a));
        }
        xml.push_str("</Calendar:Attendees>");
    }
    if !item.categories.is_empty() {
        xml.push_str("<Calendar:Categories>");
        for c in &item.categories {
            let _ = write!(
                xml,
                "<Calendar:Category>{}</Calendar:Category>",
                xml_escape(c)
            );
        }
        xml.push_str("</Calendar:Categories>");
    }
    xml
}

/// Everything `<ApplicationData>` emits after the `<AirSyncBase:Body>` and
/// `<AirSyncBase:NativeBodyType>` blocks for a calendar item.
fn render_calendar_app_data_suffix(
    item: &CalendarItem,
    options: &crate::eas_sync_options::EasSyncCollectionOptions,
) -> String {
    let mut xml = String::with_capacity(1024);
    // NOTE: <Calendar:StartTimeZone>/<EndTimeZone> are deliberately NOT
    // emitted. [MS-ASWBXML] code page 4 (Calendar) has NO token slots for
    // them — its only time-zone representation is the <Calendar:Timezone>
    // byte-array blob (§2.2.3.9), which `render_calendar_app_data_prefix`
    // already emits. In a WBXML response these elements would have to be
    // written as literal inline text, which the target clients do not parse
    // as structured calendar data ([MS-ASCAL] §2.2.3.12/§2.2.3.13 define the
    // elements for protocols that carry them, but nothing in the 16.0/16.1
    // client wire shape consumes them here).
    let _ = write!(
        xml,
        "<Calendar:UID>{}</Calendar:UID>",
        xml_escape(&item.uid)
    );
    if let Some(rrule) = &item.rrule
        && let Some(rec_xml) = map_rrule_to_recurrence_xml(rrule)
    {
        xml.push_str(&rec_xml);
    }
    if !item.exceptions.is_empty() {
        xml.push_str("<Calendar:Exceptions>");
        for ex in &item.exceptions {
            xml.push_str(&render_exception_xml(ex, item, options));
        }
        xml.push_str("</Calendar:Exceptions>");
    }
    xml.push_str("<Calendar:FirstDayOfWeek>1</Calendar:FirstDayOfWeek>");
    let _ = write!(
        xml,
        "<Calendar:MeetingStatus>{}</Calendar:MeetingStatus>",
        derived_meeting_status(item)
    );
    if let Some(v) = item.response_requested {
        let _ = write!(
            xml,
            "<Calendar:ResponseRequested>{}</Calendar:ResponseRequested>",
            if v { 1 } else { 0 }
        );
    }
    if let Some(v) = item.disallow_new_time_proposal {
        let _ = write!(
            xml,
            "<Calendar:DisallowNewTimeProposal>{}</Calendar:DisallowNewTimeProposal>",
            if v { 1 } else { 0 }
        );
    }
    if let Some(v) = item.appointment_reply_time {
        let _ = write!(
            xml,
            "<Calendar:AppointmentReplyTime>{}</Calendar:AppointmentReplyTime>",
            v.format("%Y-%m-%dT%H:%M:%SZ")
        );
    }
    if let Some(v) = derived_response_type(item) {
        let _ = write!(xml, "<Calendar:ResponseType>{}</Calendar:ResponseType>", v);
    }
    if let Some(v) = &item.online_meeting_conf_link {
        let _ = write!(
            xml,
            "<Calendar:OnlineMeetingConfLink>{}</Calendar:OnlineMeetingConfLink>",
            xml_escape(v)
        );
    }
    if let Some(v) = &item.online_meeting_external_link {
        let _ = write!(
            xml,
            "<Calendar:OnlineMeetingExternalLink>{}</Calendar:OnlineMeetingExternalLink>",
            xml_escape(v)
        );
    }
    if let Some(v) = &item.client_uid {
        let _ = write!(
            xml,
            "<Calendar:ClientUid>{}</Calendar:ClientUid>",
            xml_escape(v)
        );
    }
    xml
}

/// Legacy calendar AppData: no negotiated options, so the native plain-text
/// body is served untruncated ([MS-ASAIRS] §2.2.2.3.2 pass 3). Test-only: the
/// production paths always render with negotiated options.
/// Deleted per AUDIT2.md §30 — no non-test caller remains; tests call
/// `render_calendar_app_data_with_options` directly with default options.
pub struct SyncOptions {
    pub window_size: usize,
    pub get_changes: bool,
    pub filter_start: chrono::DateTime<Utc>,
    /// The sticky-resolved per-collection `<Options>` block
    /// ([MS-ASCMD] §2.2.3.125.6) driving body negotiation
    /// ([MS-ASAIRS] §2.2.2.12) for the items rendered in this response.
    pub body_options: crate::eas_sync_options::EasSyncCollectionOptions,
}

impl Default for SyncOptions {
    fn default() -> Self {
        SyncOptions {
            window_size: DEFAULT_WINDOW_SIZE,
            get_changes: true,
            filter_start: Utc::now() - Duration::weeks(52),
            body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
        }
    }
}

/// Whether a stored calendar event absent from the current JMAP response should
/// be tombstoned (deleted).
///
/// A `CalendarEvent/changes` delta is a PARTIAL change set: an event missing
/// from it is merely unchanged and must survive. Only a full snapshot (initial
/// sync, or the CalDAV fallback) is authoritative enough to treat an omission
/// as a deletion, and within a delta only an explicitly `destroyed` id is
/// removed.
fn calendar_event_deleted(
    delta_partial: bool,
    destroyed_server_ids: &HashSet<String>,
    server_id: &str,
) -> bool {
    !delta_partial || destroyed_server_ids.contains(server_id)
}

/// A CalDAV href (absolute URL or path-only) reduced to its path with no
/// trailing slash, so an event href and a collection href are comparable
/// regardless of which form the server returned.
fn canonical_resource_path(href: &str) -> String {
    let path = reqwest::Url::parse(href)
        .map(|u| u.path().to_string())
        .unwrap_or_else(|_| href.to_string());
    path.trim_end_matches('/').to_string()
}

/// Whether a CalDAV-fallback deletion candidate is CONFIRMED absent.
///
/// The fallback snapshot answers a `calendar-query` REPORT bounded by the
/// sync's time filter, so an event outside that window is merely omitted from
/// it. Only the collection's UNBOUNDED href inventory can prove a deletion:
///
/// * an inventory read that FAILED proves nothing (`false` — the tombstone is
///   suppressed and the next fallback re-evaluates it);
/// * a stored href still present in the inventory is a live event (`false`);
/// * an href absent from the inventory is a confirmed deletion (`true`);
/// * a candidate with no stored href (`item_map` row already removed by another
///   scope's confirmed deletion) is authoritative here (`true`).
fn fallback_absence_confirmed(
    inventory_failed: bool,
    live: Option<&HashSet<String>>,
    item_href: Option<&str>,
) -> bool {
    if inventory_failed {
        return false;
    }
    match (live, item_href) {
        (Some(live), Some(href)) => !live.contains(&canonical_resource_path(href)),
        _ => true,
    }
}

/// Whether a stored event's `resource_href` names a resource INSIDE
/// `collection_path` (a path from [`canonical_resource_path`]). A JMAP
/// pseudo-href (`jmap://calendar/…`) never matches, which is intended: a CalDAV
/// REPORT says nothing about a JMAP-backed event.
fn href_within_collection(href: Option<&str>, collection_path: &str) -> bool {
    let Some(href) = href else {
        return false;
    };
    let path = canonical_resource_path(href);
    path.len() > collection_path.len()
        && path.starts_with(collection_path)
        && path.as_bytes()[collection_path.len()] == b'/'
}

/// Sync-state token stored while a snapshot prime is still being delivered
/// in clipped windows: `prime-cursor:<last-delivered-href>`. The href
/// ordering matches the deterministic `events.sort_by(href)` delivery order,
/// so the continuation can resume strictly after the delivered prefix and —
/// crucially — force-deliver the remainder even when a shared `item_map`
/// row already exists (another device's completed prime may have populated
/// the map with events this device never saw). A JMAP delta token never
/// takes this shape, so `previous_state` is a prime continuation only when
/// it resolves under this prefix and the SyncKey matches (checked by the
/// caller before the prime/delta dispatch).
fn prime_cursor_token(last_href: &str) -> String {
    format!("prime-cursor:{last_href}")
}

fn prime_cursor_from_token(token: Option<&str>) -> Option<String> {
    token
        .and_then(|t| t.strip_prefix("prime-cursor:"))
        .filter(|h| !h.is_empty())
        .map(str::to_string)
}

/// Fetch the complete calendar snapshot for the wide prime window by paging
/// `CalendarEvent/query` with `position` until every reported id has been
/// seen. The page size is deliberately small (100) so a backend that caps
/// query results per page is drained incrementally rather than truncated.
/// The loop terminates when the accumulated distinct-id count reaches the
/// first page's `total`, when a page returns no event, or when a page
/// contributes zero NEW ids (the backend stopped making progress and the
/// caller-visible snapshot is incomplete — surfaced via `total > len`). The
/// delta `state`/`query_state` and the merged `total` are taken from the
/// FIRST page: they describe the snapshot as of the initial query and must
/// not drift across pages.
const PRIME_QUERY_PAGE_SIZE: u64 = 100;

async fn query_all_calendar_events(
    jmap: &crate::jmap::JmapClient,
    account_id: &str,
    calendar_id: Option<&str>,
    start: &str,
    end: &str,
    username: &str,
    password: &SecretString,
) -> Result<crate::jmap::CalendarEventListResult> {
    // A snapshot assembled across pages is only coherent if the query result
    // set did not change while it was paged: `queryState` is the JMAP contract
    // for exactly that (RFC 8620 §5.5). A walk that observed a change would
    // persist a `state`/`queryState` pair that does not describe the assembled
    // set, and the next delta could then skip an event that arrived (or kept an
    // event that left) mid-walk. Restart the whole walk on drift and give up
    // after a bounded number of attempts so the caller falls back to CalDAV.
    const MAX_SNAPSHOT_ATTEMPTS: usize = 3;
    for _attempt in 0..MAX_SNAPSHOT_ATTEMPTS {
        let first = jmap
            .query_calendar_events(crate::jmap::QueryCalendarEventsParams {
                account_id,
                calendar_id,
                start,
                end,
                position: 0,
                limit: PRIME_QUERY_PAGE_SIZE,
                username,
                password,
            })
            .await?;
        let total = first.total;
        let query_state = first.query_state.clone();
        let mut events = first.events;
        let mut seen: HashSet<String> = events.iter().filter_map(|e| e.id.clone()).collect();
        let mut drifted = false;
        // Page while more ids remain behind the accumulated distinct set.
        loop {
            if (events.len() as u64) >= total {
                break;
            }
            let page = jmap
                .query_calendar_events(crate::jmap::QueryCalendarEventsParams {
                    account_id,
                    calendar_id,
                    start,
                    end,
                    position: events.len() as u64,
                    limit: PRIME_QUERY_PAGE_SIZE,
                    username,
                    password,
                })
                .await?;
            if page.query_state != query_state {
                drifted = true;
                break;
            }
            if page.events.is_empty() {
                break;
            }
            let new_ids: Vec<_> = page
                .events
                .into_iter()
                .filter(|e| e.id.as_ref().is_some_and(|id| seen.insert(id.clone())))
                .collect();
            if new_ids.is_empty() {
                // The backend stopped making progress: surface an incomplete
                // snapshot (`total > len`) so the caller never persists a
                // state that would skip the unseen events.
                break;
            }
            events.extend(new_ids);
            if (events.len() as u64) >= total {
                break;
            }
        }
        if drifted {
            continue;
        }
        // Prove the result set did not move while the pages were read. A
        // creation that commits between a page's `CalendarEvent/query` and its
        // `CalendarEvent/get` is folded into the get's `state` (the stored delta
        // baseline) while its id never enters the snapshot, and no later
        // `CalendarEvent/changes` from that baseline would report it — the event
        // would stay invisible until something else edited it. Re-reading the
        // query state closes that window for a single-page prime too (the
        // per-page drift check above only runs while paging).
        if !query_state.is_empty() {
            let confirmed = jmap
                .query_calendar_event_query_state(
                    account_id,
                    calendar_id,
                    start,
                    end,
                    username,
                    password,
                )
                .await?;
            if confirmed != query_state {
                tracing::debug!(
                    target: "sync",
                    "JMAP calendar prime queryState moved between the snapshot and its confirmation; retrying"
                );
                continue;
            }
        }
        return Ok(crate::jmap::CalendarEventListResult {
            events,
            total,
            query_state,
            state: first.state,
            unparseable: first.unparseable,
        });
    }
    Err(anyhow!(
        "calendar snapshot kept changing while paging (queryState drifted on every attempt)"
    ))
}

pub async fn perform_sync(params: &PerformSyncParams<'_>) -> Result<String> {
    let storage = &params.state.storage;
    let window_size = params.opts.window_size.clamp(1, MAX_WINDOW_SIZE);

    if !params.content_class.eq_ignore_ascii_case("Calendar") {
        let class_name = params.content_class.trim();
        let normalized = if class_name.is_empty() {
            "Calendar"
        } else {
            class_name
        };
        let new_sync_key = Uuid::new_v4().to_string();
        storage
            .set_sync_key(
                params.owner,
                params.state_collection_id,
                &new_sync_key,
                Some("token"),
            )
            .await?;
        storage
            .record_journal_watermark(params.owner, params.state_collection_id)
            .await?;
        let pseudo_resource = format!(
            "class://{}/{}",
            params.owner,
            normalized.to_ascii_lowercase()
        );
        let server_id = generate_server_id(params.state.cfg.hmac_secret(), &pseudo_resource);
        let app_data = class_placeholder_app_data(normalized, params.owner);
        let commands = if app_data.is_empty() {
            String::new()
        } else {
            format!(
                "<Add><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Add>",
                xml_escape(&server_id),
                app_data
            )
        };
        return Ok(format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:" xmlns:Contacts="Contacts:" xmlns:Contacts2="Contacts2:" xmlns:Tasks="Tasks:" xmlns:Notes="Notes:" xmlns:DocumentLibrary="DocumentLibrary:" xmlns:RightsManagement="RightsManagement:" xmlns:AirSyncBase="AirSyncBase:">
<Collections><Collection>
<Class>{}</Class>
<SyncKey>{}</SyncKey>
<CollectionId>{}</CollectionId>
<Status>1</Status>
{}<Commands>{}</Commands>
</Collection></Collections>
</Sync>"#,
            xml_escape(normalized),
            new_sync_key,
            xml_escape(params.collection_id),
            params.client_mutation_responses,
            commands
        ));
    }

    let previous_state = storage
        .get_sync_key(params.owner, params.state_collection_id)
        .await?;
    if params.incoming_sync_key != "0" {
        match previous_state.as_ref() {
            Some((expected_sync_key, _)) if expected_sync_key == params.incoming_sync_key => {}
            _ => return Ok(invalid_sync_key_response(params.collection_id, "Calendar")),
        }
    }

    // The calendar delta is derived from the backend snapshot diffed against
    // `item_map` (etag comparison), never from the client's stored watermark —
    // so §16 journal pruning cannot cut a window out from under a calendar
    // client, and no stale-watermark guard applies here (the stored token is
    // frequently an opaque JMAP `query_state`, which would make a naive guard
    // fire forever).
    let _since = if params.incoming_sync_key == "0" {
        0
    } else {
        sync_since_from_token(
            previous_state
                .as_ref()
                .and_then(|(_, token)| token.as_deref()),
        )
    };

    if !params.opts.get_changes && params.incoming_sync_key != "0" {
        let latest_seq = storage.get_latest_change_seq().await.unwrap_or(0);
        let new_sync_key = Uuid::new_v4().to_string();
        storage
            .set_sync_key(
                params.owner,
                params.state_collection_id,
                &new_sync_key,
                Some(&sync_seq_to_token(latest_seq)),
            )
            .await?;
        storage
            .set_journal_watermark(params.owner, params.state_collection_id, latest_seq)
            .await?;
        return Ok(format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:" xmlns:Calendar="Calendar:" xmlns:AirSyncBase="AirSyncBase:">
<Collections><Collection>
<Class>Calendar</Class>
<SyncKey>{}</SyncKey>
<CollectionId>{}</CollectionId>
<Status>1</Status>
{}<Commands></Commands>
</Collection></Collections>
</Sync>"#,
            new_sync_key, params.collection_id, params.client_mutation_responses
        ));
    }

    let start_db_seq = storage.get_latest_change_seq().await.unwrap_or(0);

    // The owner-global `item_map` snapshot the DELETE SWEEP diffs the backend
    // view against, captured BEFORE the backend read. A mapping written by a
    // concurrent request DURING the backend read belongs to an event the read
    // could not have seen: reading the map afterwards would make that event
    // look "missing from the snapshot" and tombstone a live event on the client.
    let existing_map = storage.list_ews_item_server_ids(params.owner).await?;

    // Canonical identity map: resolves the SAME event to ONE ServerId across the
    // CalDAV and JMAP representations, so this scope's ledger lookup and
    // Add-vs-Change decision are consistent no matter which backend delivered the
    // event first (a client Add through CalDAV and a later JMAP Sync otherwise
    // derive different ServerIds and re-emit `<Add>` for an event the client
    // already holds).
    let identity = match params.identity_cache {
        Some(cache) => cache.get_or_load(&params.state, params.owner).await?,
        None => Arc::new(CalendarIdentity::load(&params.state, params.owner).await?),
    };

    // EventItem struct used by both JMAP and CalDAV paths
    #[derive(Clone)]
    struct EventItem {
        href: String,
        etag: String,
        ics: String,
        item: CalendarItem,
    }

    // Try JMAP Calendar first (urn:ietf:params:jmap:calendars).
    // Falls back to CalDAV if JMAP Calendar is unavailable or fails.
    let mut events = Vec::new();
    let mut jmap_failed = false;
    let mut token_to_store: Option<String> = None;
    // True when `events` is a partial JMAP delta (CalendarEvent/changes) rather
    // than a complete view of the calendar. Stored events absent from a partial
    // delta are merely unchanged and must NOT be tombstoned.
    let mut calendar_delta_partial = false;
    // Track delta change ids scoped OUT of this calendar (a scoped folder's
    // delta is account-wide; an event whose calendarIds no longer matches this
    // folder's calendar is silently skipped by `get_calendar_events`). Stored as
    // ServerIds so the deletion sweep can match them directly without needing
    // `account_id` in scope.
    let mut scoped_out_server_ids: HashSet<String> = HashSet::new();
    // True when the snapshot below came from the CalDAV fallback, which queries
    // exactly ONE collection (the folder's own, or the default/first calendar).
    // Such a snapshot is authoritative ONLY for that collection, so the deletion
    // sweep must be bounded to events THIS scope delivered (its ledger) rather
    // than the owner-global `item_map`: otherwise an empty single-calendar
    // snapshot would queue `<Delete>`s for every other calendar's events.
    let mut caldav_single_collection = false;
    // The single collection a CalDAV fallback REPORT covered, normalized to a
    // path, plus each stored event's own resource href. The fallback is
    // authoritative ONLY for events inside that collection: an event of another
    // calendar (or a JMAP-backed `jmap://calendar/…` event) is outside its
    // scope, so its absence from the REPORT proves nothing.
    let mut fallback_collection_path: Option<String> = None;
    // The UNBOUNDED live inventory (hrefs only) of the collection a CalDAV
    // fallback REPORT covered. The fallback REPORT is itself bounded by the
    // sync's time filter, so an event outside that window is absent from it
    // without being deleted; only this complete set can prove deletion.
    let mut fallback_live_paths: Option<HashSet<String>> = None;
    // The unbounded inventory could not be read: absence from the time-filtered
    // snapshot then proves nothing, so NO fallback deletion is queued (fail
    // closed — a real deletion is re-evaluated by the next fallback).
    let mut fallback_inventory_failed = false;
    let mut item_hrefs: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    // Server IDs the delta explicitly reported as destroyed.
    let mut jmap_destroyed_server_ids: HashSet<String> = HashSet::new();
    // True when the JMAP drain stopped at its accumulation/page cap with
    // `hasMoreChanges` still set: the response must signal
    // `<MoreAvailable/>` even when it fits the EAS window, and the
    // intermediate state is persisted so the next delta drains the rest.
    let mut drain_has_more = false;
    // Delivery cursor for an in-progress snapshot prime: `Some(href)` when
    // `previous_state` carries a `prime-cursor:` token (per-device, since
    // `state_collection_id` is device-scoped). A prime continuation resumes
    // after this href and force-delivers the remainder.
    let prime_cursor: Option<String> = if params.incoming_sync_key == "0" {
        // SyncKey 0 means "forget everything": a `prime-cursor:` token left by
        // an EARLIER clipped prime must not survive, or the restarted stream
        // would skip every href at/before the stale cursor and never deliver
        // the head of the snapshot.
        None
    } else {
        prime_cursor_from_token(previous_state.as_ref().and_then(|(_, t)| t.as_deref()))
    };

    // Folder scoping: a user-created calendar folder (Type 13,
    // [MS-ASCMD] §2.2.3.186.2) has its CalDAV collection href as its EAS
    // CollectionId. Without scoping, the Calendar Sync path would query with
    // `calendar_id: None` (every calendar) and the CalDAV fallback would use
    // the FIRST calendar returned, so the client would receive events from
    // other calendars. Resolve the href to its JMAP calendar id and scope both
    // backends to it. `Some(None)` marks a custom folder whose calendar could
    // not be resolved: the JMAP path is skipped and the CalDAV fallback below
    // queries the folder's own collection (from `scoped_calendar_href`) rather
    // than leaking the default calendar's events.
    let mut scoped_calendar_href: Option<String> = None;
    let calendar_scope: Option<Option<String>> =
        match collection_folder_href(&params.state, params.owner, params.collection_id).await? {
            None => None,
            Some(href) => {
                let resolved = match &params.state.jmap_client {
                    Some(jmap) => {
                        let pw = SecretString::from(params.password.to_string());
                        jmap.resolve_calendar_id_for_href(params.username, &pw, &href)
                            .await
                            .unwrap_or(None)
                    }
                    None => None,
                };
                scoped_calendar_href = Some(href);
                Some(resolved)
            }
        };
    let scoped_calendar_id: Option<&str> = calendar_scope.as_ref().and_then(|s| s.as_deref());
    let scope_unresolved = matches!(calendar_scope, Some(None));

    if params.state.cfg.prefer_jmap_calendar && !scope_unresolved {
        if let Some(jmap) = &params.state.jmap_client {
            let password_secret = SecretString::from(params.password.to_string());
            if jmap
                .supports_calendar(params.username, &password_secret)
                .await
            {
                // Get JMAP Calendar account ID
                let account_id = match jmap
                    .get_calendar_account_id(params.username, &password_secret)
                    .await
                {
                    Ok(id) => id,
                    Err(e) => {
                        tracing::debug!(target: "sync", error = %e, "JMAP Calendar account ID lookup failed, falling back to CalDAV");
                        jmap_failed = true;
                        String::new()
                    }
                };
                if !jmap_failed {
                    // Resume token for a `CalendarEvent/changes` delta. `None`
                    // means "prime from a full snapshot": either SyncKey 0, a
                    // delta the server refused with `cannotCalculateChanges`
                    // (finding #7), or an in-progress windowed prime carrying a
                    // `prime-cursor:` token — the prime below then re-issues the
                    // query resuming past the cursor and stores the resulting
                    // state once the live set is fully delivered.
                    let resume: Option<String> =
                        if params.incoming_sync_key == "0" || prime_cursor.is_some() {
                            None
                        } else {
                            previous_state
                                .as_ref()
                                .and_then(|(_, token)| token.as_deref())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        };
                    let mut done = false;

                    if let Some(old_state_str) = resume.as_deref() {
                        // Delta sync: drain the whole `CalendarEvent/changes`
                        // chain (finding #5) so the stored token is the final
                        // `newState`, never an intermediate one whose remaining
                        // pages would be skipped.
                        match jmap
                            .accumulate_calendar_changes(
                                &account_id,
                                old_state_str,
                                params.username,
                                &password_secret,
                            )
                            .await
                        {
                            Ok(changes) => {
                                let mut all_ids: Vec<String> = changes
                                    .created
                                    .iter()
                                    .chain(changes.updated.iter())
                                    .cloned()
                                    .collect();
                                // An id can appear as created on one page and
                                // updated on another; fetch each once.
                                {
                                    let mut seen = HashSet::with_capacity(all_ids.len());
                                    all_ids.retain(|id| seen.insert(id.clone()));
                                }
                                // A delta is a PARTIAL change set: events
                                // absent from it are unchanged, not gone.
                                calendar_delta_partial = true;
                                // The `CalendarEvent/changes` feed is
                                // ACCOUNT-wide, so a destroyed id may belong to
                                // ANY calendar. `item_map` is owner-global (no
                                // collection column), so tombstoning a
                                // destroyed id here removes a SHARED row. A
                                // scoped folder must therefore delete only the
                                // events IT delivered: the deletion sweep below
                                // consults this scope's delivery ledger and
                                // emits `<Delete>` for a destroyed id the scope
                                // holds, leaving foreign events untouched. An
                                // unscoped (default) calendar folder owns the
                                // whole account feed and tombstones normally.
                                // Record EVERY explicitly destroyed id; the
                                // sweep decides which are this scope's to
                                // deliver.
                                for id in &changes.destroyed {
                                    let href = format!("jmap://calendar/{}/{}", account_id, id);
                                    jmap_destroyed_server_ids.insert(
                                        identity.for_href(params.state.cfg.hmac_secret(), &href),
                                    );
                                }
                                let mut conversion_failed = false;
                                // Track delta change ids scoped OUT of this
                                // calendar (a scoped folder's delta is
                                // account-wide; an event whose calendarIds no
                                // longer matches this folder's calendar is
                                // silently skipped by `get_calendar_events`).
                                // These are confirmed departures from this
                                // scope and must receive a scope-local Delete
                                // rather than lingering as stale entries.
                                // Stored as ServerIds (derived from the full
                                // `jmap://calendar/{account}/{id}` href) so the
                                // deletion sweep can match them directly
                                // without needing `account_id` in scope.
                                if !all_ids.is_empty() {
                                    match jmap
                                        .get_calendar_events(
                                            &account_id,
                                            &all_ids,
                                            scoped_calendar_id,
                                            params.username,
                                            &password_secret,
                                        )
                                        .await
                                    {
                                        Ok(event_map) => {
                                            for id in all_ids {
                                                match event_map.get(&id) {
                                                    Some((ics, etag)) => match parse_ics_event(ics)
                                                    {
                                                        Some(item) => {
                                                            events.push(EventItem {
                                                                href: format!(
                                                                    "jmap://calendar/{}/{}",
                                                                    account_id, id
                                                                ),
                                                                etag: etag.clone(),
                                                                ics: ics.clone(),
                                                                item,
                                                            });
                                                        }
                                                        None => {
                                                            conversion_failed = true;
                                                            tracing::warn!(
                                                                target: "sync",
                                                                event_id = %id,
                                                                "changed JMAP calendar event could not be parsed; not advancing sync state"
                                                            );
                                                        }
                                                    },
                                                    None => {
                                                        // Scoped out (no longer belongs to this
                                                        // calendar) — a confirmed departure for a
                                                        // scoped folder. For an unscoped fetch this
                                                        // is a fetch failure instead.
                                                        if scoped_calendar_id.is_none() {
                                                            conversion_failed = true;
                                                            tracing::warn!(
                                                                target: "sync",
                                                                event_id = %id,
                                                                "changed JMAP calendar event could not be fetched; not advancing sync state"
                                                            );
                                                        } else {
                                                            let href = format!(
                                                                "jmap://calendar/{}/{}",
                                                                account_id, id
                                                            );
                                                            scoped_out_server_ids.insert(
                                                                identity.for_href(
                                                                    params.state.cfg.hmac_secret(),
                                                                    &href,
                                                                ),
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            tracing::debug!(target: "sync", error = %e, "Failed to fetch changed calendar events from JMAP, falling back to CalDAV");
                                            jmap_failed = true;
                                        }
                                    }
                                }
                                if !jmap_failed && conversion_failed {
                                    // The delta named events we could not turn
                                    // into items; storing its state would skip
                                    // them forever. Re-read via CalDAV instead.
                                    jmap_failed = true;
                                }
                                if !jmap_failed {
                                    drain_has_more = changes.has_more_changes;
                                    token_to_store = Some(changes.new_state);
                                    done = true;
                                }
                            }
                            Err(e) => {
                                if e.downcast_ref::<crate::jmap::CannotCalculateChanges>()
                                    .is_some()
                                {
                                    // The server no longer has the state we
                                    // stored; fall through to a full re-prime
                                    // rather than erroring out to CalDAV.
                                    tracing::warn!(
                                        target: "sync",
                                        error = %e,
                                        "JMAP CalendarEvent/changes cannot calculate changes; re-priming from a full query"
                                    );
                                } else {
                                    tracing::debug!(target: "sync", error = %e, "JMAP Calendar changes failed, falling back to CalDAV");
                                    jmap_failed = true;
                                }
                            }
                        }
                    }

                    if !jmap_failed && !done {
                        // Initial full sync (or re-prime after
                        // `cannotCalculateChanges`) with a wide time window.
                        let start = params
                            .opts
                            .filter_start
                            .format("%Y-%m-%dT%H:%M:%SZ")
                            .to_string();
                        let end = (Utc::now() + Duration::weeks(104))
                            .format("%Y-%m-%dT%H:%M:%SZ")
                            .to_string();
                        match query_all_calendar_events(
                            jmap,
                            &account_id,
                            scoped_calendar_id,
                            &start,
                            &end,
                            params.username,
                            &password_secret,
                        )
                        .await
                        {
                            Ok(result) => {
                                let mut conversion_failed = false;
                                for event in &result.events {
                                    match event.to_ics().and_then(|ics| {
                                        parse_ics_event(&ics).map(|item| (ics, item))
                                    }) {
                                        Some((ics, item)) => {
                                            let href = format!(
                                                "jmap://calendar/{}/{}",
                                                account_id,
                                                event.id.as_deref().unwrap_or("")
                                            );
                                            // A stable content-addressed token:
                                            // Stalwart exposes no `@etag` for
                                            // calendar events (finding #6), so
                                            // the server value wins when present
                                            // and a SHA-256 of the event object
                                            // is used otherwise.
                                            let etag = match event.raw.as_ref() {
                                                Some(raw) => crate::jmap::calendar_event_etag(
                                                    raw,
                                                    event.etag.as_deref(),
                                                ),
                                                None => event.etag.clone().unwrap_or_default(),
                                            };
                                            events.push(EventItem {
                                                href,
                                                etag,
                                                ics: ics.clone(),
                                                item,
                                            });
                                        }
                                        None => {
                                            conversion_failed = true;
                                            tracing::warn!(
                                                target: "sync",
                                                event_id = event.id.as_deref().unwrap_or(""),
                                                "JMAP calendar event could not be converted or parsed; not advancing sync state"
                                            );
                                        }
                                    }
                                }
                                if conversion_failed || result.unparseable > 0 {
                                    // Do not store a state token that would
                                    // skip the unprocessed event on the next
                                    // delta; re-query the full set instead.
                                    jmap_failed = true;
                                } else if result.total > result.events.len() as u64 {
                                    // `query_all_calendar_events` paged by
                                    // `position` until the snapshot was
                                    // exhausted, so `total > len` here means
                                    // the pages stopped making progress (a
                                    // new id never appeared) — an incomplete
                                    // snapshot. Never store its state: the
                                    // next Sync re-primes from the start, and
                                    // the partial mark keeps the tombstone
                                    // sweep from deleting unseen events.
                                    tracing::warn!(
                                        target: "sync",
                                        total = result.total,
                                        fetched = result.events.len(),
                                        "JMAP calendar prime snapshot incomplete; re-priming next Sync"
                                    );
                                    calendar_delta_partial = true;
                                } else {
                                    // Store the `CalendarEvent/get` data-type
                                    // `state`, which is what
                                    // `CalendarEvent/changes` accepts as
                                    // `sinceState` (finding #7). The query's
                                    // `queryState` is a different state space
                                    // and is only a fallback when the server
                                    // omitted the data-type state.
                                    let token = if result.state.is_empty() {
                                        result.query_state.clone()
                                    } else {
                                        result.state.clone()
                                    };
                                    token_to_store = Some(token);
                                }
                            }
                            Err(e) => {
                                tracing::debug!(target: "sync", error = %e, "JMAP Calendar query failed, falling back to CalDAV");
                                jmap_failed = true;
                            }
                        }
                    }
                }
            } else {
                jmap_failed = true;
            }
        } else {
            jmap_failed = true;
        }
    } else {
        // Two cases reach here and BOTH must fall back to CalDAV:
        //  * CalDAV-only mode (`prefer_jmap_calendar` false) — JMAP is not the
        //    calendar backend;
        //  * a custom folder whose calendar scope could not be resolved
        //    (`scope_unresolved`) — serving an empty snapshot instead would be
        //    marked authoritative and the tombstone sweep below would delete
        //    every stored calendar event. Falling back queries the folder's own
        //    CalDAV collection (when known) or the default calendar.
        jmap_failed = true;
    }
    // Fallback to CalDAV only if JMAP Calendar failed (not if it returned zero events)
    // Zero events is a valid JMAP result; falling back would cause unnecessary
    // CalDAV requests and potential stale/duplicate data.
    if jmap_failed {
        events.clear();
        // The CalDAV fallback returns a complete snapshot of ONE collection
        // (the folder's own, or the default/first calendar), so it is
        // authoritative for that collection only: a stored event it omits is
        // genuinely deleted FROM THAT COLLECTION. Because `item_map` is
        // owner-global, the deletion sweep below must be bounded to events THIS
        // scope delivered, or an empty snapshot of one calendar would delete
        // every other calendar's events.
        calendar_delta_partial = false;
        caldav_single_collection = true;
        jmap_destroyed_server_ids.clear();
        // The abandoned JMAP read may already have classified some events as
        // "scoped out" of this calendar. That evidence belongs to the JMAP
        // delta; keeping it would let the CalDAV snapshot's sweep tombstone an
        // event this collection still holds.
        scoped_out_server_ids.clear();
        let caldav = params
            .state
            .caldav()
            .map_err(|e| anyhow!("CalDAV client unavailable: {e}"))?;
        // Prefer the folder's own collection (resolved from its stored href)
        // over the first calendar returned: a custom calendar folder must sync
        // only its own collection. `absolute_url` keeps the configured base
        // path, so the stored href resolves to the collection that
        // `ensure_calendar_collection` created.
        let collection_href = match scoped_calendar_href.as_deref() {
            Some(href) => caldav.absolute_url(href)?,
            None => {
                let calendars = caldav
                    .find_user_calendars(params.username, params.password)
                    .await?;
                calendars
                    .first()
                    .ok_or_else(|| anyhow!("no calendars found"))?
                    .clone()
            }
        };
        let start = params
            .opts
            .filter_start
            .format("%Y%m%dT%H%M%SZ")
            .to_string();
        let end = (Utc::now() + Duration::weeks(104))
            .format("%Y%m%dT%H%M%SZ")
            .to_string();
        let events_xml = caldav
            .query_events(
                &collection_href,
                &start,
                &end,
                params.username,
                params.password,
            )
            .await?;

        use quick_xml::Reader;
        use quick_xml::events::Event;

        let mut reader = Reader::from_str(&events_xml);
        reader.config_mut().trim_text(false);
        let mut current = EventItem {
            href: String::new(),
            etag: String::new(),
            ics: String::new(),
            item: CalendarItem::default(),
        };
        let mut buf = Vec::new();
        let mut in_caldata = false;
        let mut in_href = false;
        let mut in_getetag = false;
        let mut caldata_buf = String::new();
        // A REPORT that names an event resource but supplies no usable
        // `calendar-data` (a property that failed, a truncated body, or an
        // unparseable payload) is NOT a complete snapshot: treating its omission
        // as a deletion would tombstone a live event and drop its shared
        // mapping. The collection's own `<response>` legitimately carries no
        // calendar-data, so it is identified by its href and excluded.
        let collection_path = canonical_resource_path(&collection_href);
        let mut report_incomplete = false;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => match e.name().local_name().as_ref() {
                    "href" => {
                        in_href = true;
                        current.href.clear();
                    }
                    "getetag" => {
                        in_getetag = true;
                        current.etag.clear();
                    }
                    "calendar-data" => {
                        in_caldata = true;
                        caldata_buf.clear();
                    }
                    _ => {}
                },
                Ok(Event::Text(ref e)) if in_href => {
                    current.href.push_str(e.as_ref());
                }
                Ok(Event::GeneralRef(ref r)) if in_href => {
                    current.href.push_str(&resolve_xml_reference(r.as_ref()));
                }
                Ok(Event::Text(ref e)) if in_getetag => {
                    current.etag.push_str(e.as_ref());
                }
                Ok(Event::GeneralRef(ref r)) if in_getetag => {
                    current.etag.push_str(&resolve_xml_reference(r.as_ref()));
                }
                Ok(Event::Text(ref e)) if in_caldata => {
                    caldata_buf.push_str(e);
                }
                Ok(Event::CData(ref e)) if in_caldata => {
                    caldata_buf.push_str(e.as_ref());
                }
                Ok(Event::GeneralRef(ref r)) if in_caldata => {
                    caldata_buf.push_str(&resolve_xml_reference(r.as_ref()));
                }
                Ok(Event::End(ref e)) => match e.name().local_name().as_ref() {
                    "href" => {
                        in_href = false;
                        current.href = current.href.trim().to_string();
                    }
                    "getetag" => {
                        in_getetag = false;
                        current.etag = current.etag.trim().to_string();
                    }
                    "calendar-data" if in_caldata => {
                        in_caldata = false;
                        current.ics = caldata_buf.trim().to_string();
                    }
                    "response" => {
                        // Skip the calendar collection itself (which has no calendar-data)
                        // Only process individual events that have ICS data
                        if current.href.is_empty() {
                            // RFC 4918 §14.24 requires `DAV:href` in every
                            // `response`: without it this resource cannot be
                            // identified, so it may be an event the snapshot is
                            // silently omitting. Treating the snapshot as
                            // complete would let the deletion sweep tombstone a
                            // live event the client still holds.
                            report_incomplete = true;
                            tracing::warn!(
                                "sync: CalDAV REPORT returned a response with no href; snapshot treated as incomplete"
                            );
                        } else if !current.ics.is_empty()
                            && let Some(item) = parse_ics_event(&current.ics)
                        {
                            current.item = item;
                            events.push(current.clone());
                        } else if canonical_resource_path(&current.href) == collection_path {
                            tracing::debug!(
                                "sync: skipping href {} (calendar collection root)",
                                current.href
                            );
                        } else {
                            // An EVENT resource without usable data: the
                            // snapshot cannot prove it is gone.
                            report_incomplete = true;
                            tracing::warn!(
                                href = %current.href,
                                "sync: CalDAV REPORT returned an event resource without usable calendar-data; snapshot treated as incomplete"
                            );
                        }
                        current = EventItem {
                            href: String::new(),
                            etag: String::new(),
                            ics: String::new(),
                            item: CalendarItem::default(),
                        };
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                _ => {}
            }
            buf.clear();
        }
        if report_incomplete {
            // An incomplete REPORT is a PARTIAL change set: its omission of a
            // delivered event proves nothing, so the sweep must not delete it and
            // the snapshot must not be acknowledged with a token (the
            // `incomplete_prime` branch stores none, forcing a re-prime).
            calendar_delta_partial = true;
        }
        // Bound the deletion sweep to the ONE collection this REPORT covered.
        // A stored event whose resource href lives elsewhere (another calendar,
        // or a JMAP pseudo-href) could not have been returned by this query, so
        // its absence is not evidence of deletion — keep it and let a later
        // broader read decide.
        // The REPORT above carries a time-range filter, so an event outside the
        // window (an old event, a series that ended long ago) is omitted from a
        // COMPLETE collection. Reading the collection's whole href inventory with
        // one etag-only REPORT (no `calendar-data`, no time range) is what makes
        // absence authoritative; a failed inventory suppresses every fallback
        // deletion instead of inferring one.
        match caldav
            .query_calendar_etags(&collection_href, "VEVENT", params.username, params.password)
            .await
        {
            Ok(items) => {
                fallback_live_paths = Some(
                    items
                        .into_iter()
                        .map(|i| canonical_resource_path(&i.href))
                        .collect(),
                );
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "CalDAV fallback: the unbounded event inventory failed; suppressing deletions for this sync"
                );
                fallback_inventory_failed = true;
            }
        }
        fallback_collection_path = Some(collection_path);
        item_hrefs = storage
            .list_item_map_identities(params.owner)
            .await?
            .into_iter()
            .map(|(_, resource_href, server_id)| (server_id, resource_href))
            .collect();
    }

    // Deterministic delivery order: the EAS response window is applied to
    // `pending_items` in vector order, so a stable sort makes a clipped prime
    // deliver a contiguous, stable prefix of the set across successive Syncs
    // (server_id is derived from the href, so ordering by href is equivalent).
    // Delta results (already a bounded change set) are unaffected in practice.
    events.sort_by(|a, b| a.href.cmp(&b.href));

    // Per-scope delivery ledger (device+collection SyncKey stream) drives the
    // EAS Add/Change decision and the ETag-change filter for CALENDAR. `item_map`
    // is owner-global and records that SOME collection delivered an item; using
    // it here makes a fresh prime emit `<Change>` for an item this scope never
    // held (e.g. a second device, or an event shared by two calendars), and
    // makes a per-collection edit invisible to the other collection because the
    // shared ETag already matched. This scope is exactly one EAS SyncKey stream
    // (`state_collection_id`), whose SyncKey 0 prime the client treats as "forget
    // everything".
    //
    // `existing_map` (owner-global `item_map`, captured before the backend
    // read above) remains the candidate set for the owner-level DELETION sweep
    // below: a deletion is an account-level fact and the shared row is what the
    // delete fill removes once its `<Delete>` is emitted. It is read UNBOUNDED
    // (`list_ews_item_server_ids`) — a page-bounded read would omit stored
    // events whose row falls outside the page, making `!existing_map.contains(id)`
    // true for a LIVE event and tombstoning it on a partial delta.

    let initial_sync = params.incoming_sync_key == "0";
    let mut delivered_map = storage
        .list_calendar_deliveries(params.owner, params.state_collection_id)
        .await?;
    if initial_sync {
        // A fresh prime restarts the stream: the client was told to forget all
        // prior items, so within THIS response every event is an `<Add>`. The
        // in-memory ledger is emptied for the Add/Change decision here; the
        // durable ledger is cleared in `commit_calendar_sync` (atomic with the
        // new SyncKey). `item_map` is untouched (other scopes share it).
        delivered_map.clear();
    }
    // NOTE: an empty ledger on a non-prime (delta) is deliberately NOT seeded
    // from the owner-global `item_map`. A shared ETag would make this scope skip
    // a changed event another collection already delivered (its ETag "already
    // matches"), i.e. exactly the per-collection bug this ledger exists to fix.
    // With no ledger row, every event in this stream's change set is treated as
    // new to the stream and delivered as `<Add>` — EAS keys items by ServerId, so
    // an `<Add>` for an item the client already holds updates it in place. This is
    // the upgrade path: a scope's first delta after the ledger is introduced
    // re-delivers its bounded change set (and a fresh prime delivers the whole
    // snapshot) as `<Add>` rather than silently dropping events.

    // A legacy scoped folder whose stream was never initialized (no
    // `calendar_stream_init` marker) cannot receive Deletes for
    // silently-omitted events on a partial delta: its ledger has no record of
    // what it previously delivered, so `delivered_map.contains_key` is false
    // for every stored id and the scoped-out rule never matches; `calendar_event_deleted`
    // for a partial delta only catches explicitly destroyed ids. Force a
    // re-prime (Status 3 / SyncKey 0) so the client gets a fresh snapshot and
    // the scope rebuilds its ledger — a one-time cost per scope. An initialized
    // stream with an empty ledger (e.g. an empty calendar or the stream's last
    // event deleted) is accepted: its deliveries happened before the ledger was
    // introduced, and re-priming it endlessly would trap the client.
    if !initial_sync
        && calendar_scope.is_some()
        && !storage
            .calendar_stream_init(params.owner, params.state_collection_id)
            .await?
    {
        return Ok(invalid_sync_key_response(params.collection_id, "Calendar"));
    }

    struct PendingItem {
        server_id: String,
        resource_href: String,
        uid: String,
        etag: String,
        item: CalendarItem,
        is_add: bool,
    }
    let mut pending_items: Vec<PendingItem> = Vec::new();
    let mut pending_deletes: Vec<String> = Vec::new();
    let mut seen_ids = HashSet::new();
    let in_prime_cursor = prime_cursor.is_some();

    for ev in &events {
        if ev.href.is_empty() {
            continue;
        }
        let server_id = identity.for_event(params.state.cfg.hmac_secret(), &ev.item.uid, &ev.href);
        seen_ids.insert(server_id.clone());
        let etag = ev.etag.trim_matches('"').to_string();
        // Use pre-parsed item from EventItem (set by both JMAP and CalDAV paths)
        let item = &ev.item;
        // Add vs Change is decided by THIS scope's ledger, not the owner-global
        // item_map: an item this exact SyncKey stream never delivered is an
        // `<Add>` even when another device/collection already stored it.
        let delivered_etag = delivered_map.get(&server_id);
        let is_add = delivered_etag.is_none();
        let changed = delivered_etag.map(|e| e != &etag).unwrap_or(true);
        // A prime continuation resumes strictly after the stored href
        // cursor: events at/before it were already delivered to THIS device,
        // so they are skipped unless they changed since the delivered prefix.
        // Otherwise an edit to A (at the cursor) made before the continuation
        // would be lost — the next snapshot sees A's new ETag but skips A
        // because its href is at the cursor, and A's edit is now behind the
        // stored provider state.
        let before_cursor = in_prime_cursor
            && prime_cursor
                .as_deref()
                .is_some_and(|cursor| ev.href.as_str() <= cursor);
        if (before_cursor && !changed) || (!initial_sync && !changed) {
            continue;
        }
        pending_items.push(PendingItem {
            server_id,
            resource_href: ev.href.clone(),
            uid: item.uid.clone(),
            etag,
            item: item.clone(),
            is_add,
        });
    }

    // Candidate deletions: every event THIS scope has delivered (its ledger)
    // plus every event any scope has stored (the owner-global `item_map`). The
    // ledger is required because a deletion confirmed by ANOTHER scope removes
    // the shared `item_map` row, so a scope that still holds the item in its own
    // ledger would otherwise never enumerate it here — and the earlier
    // tombstone already sits at or below the captured journal head
    // (`start_db_seq`), so the tombstone feed cannot recover it either (that
    // device would keep the deleted event indefinitely). A ledger id whose
    // `item_map` row is gone is therefore a confirmed deletion for THIS scope.
    let mut deletion_candidates: HashSet<String> = existing_map.iter().cloned().collect();
    deletion_candidates.extend(delivered_map.keys().cloned());
    for server_id in &deletion_candidates {
        if seen_ids.contains(server_id) {
            continue;
        }
        // A JMAP delta (CalendarEvent/changes) is a PARTIAL change set: a
        // stored event absent from it is merely unchanged and must survive.
        // Only an event the delta explicitly reported as destroyed is removed
        // here. A full snapshot (initial sync or the CalDAV fallback) is
        // authoritative, so any stored event it omits is a deletion. An event
        // this scope delivered whose `item_map` row is already gone was removed
        // by another scope's confirmed deletion — that is authoritative here.
        //
        // A SCOPED folder (a custom calendar folder, whether or not JMAP
        // resolution succeeded) is bounded to ONE calendar, but `item_map` is
        // owner-global, so its snapshot/absence is NOT a statement about another
        // calendar's events. Restrict its deletion candidates to events THIS
        // scope delivered (its own ledger), and within that set use the
        // snapshot-vs-delta rule: a full snapshot (CalDAV fallback) omitting a
        // delivered event deletes it, and a partial JMAP delta (`CalendarEvent/
        // changes`, which is account-wide) deletes only an explicitly destroyed
        // id. A foreign event (never in this ledger) is therefore never swept.
        // The scope is keyed on the mapped folder, NOT on whether JMAP
        // resolution produced a calendar id — a resolution failure or a
        // CalDAV-only deployment must not grant account-wide deletion authority.
        //
        // The CalDAV fallback (`caldav_single_collection`) queries EXACTLY ONE
        // collection — the folder's own, or, for the unscoped default calendar,
        // the first calendar returned. Its snapshot is therefore authoritative
        // for that collection ONLY, never the account, so the DEFAULT calendar's
        // fallback must ALSO be bounded to its own ledger: an empty snapshot of
        // one calendar must not queue `<Delete>`s for every other calendar's
        // mappings.
        let folder_scoped = calendar_scope.is_some() || caldav_single_collection;
        // Resolve this candidate's server_id back to its JMAP event id for
        // scoped-out detection. `identity.for_event` is deterministic, so we
        // can re-derive it from the stored href (the resource_href is
        // `jmap://calendar/{account}/{event_id}`).
        let is_scoped_out = folder_scoped && scoped_out_server_ids.contains(server_id);
        // A CalDAV fallback REPORT covers exactly ONE collection. An event whose
        // stored resource href lives elsewhere could not have been returned by
        // that query, so its absence is NOT evidence of deletion: only an event
        // provably inside the queried collection may be tombstoned.
        let fallback_covers = match fallback_collection_path.as_deref() {
            Some(path) => {
                href_within_collection(item_hrefs.get(server_id).map(String::as_str), path)
            }
            None => true,
        };
        let fallback_delete_ok = !caldav_single_collection
            || fallback_absence_confirmed(
                fallback_inventory_failed,
                fallback_live_paths.as_ref(),
                item_hrefs.get(server_id).map(String::as_str),
            );
        let deleted = fallback_delete_ok
            && if folder_scoped {
                // A scoped folder's deletion sweep must NOT tombstone unchanged
                // events that merely didn't appear in this partial delta, nor
                // events this scope never delivered. Deletion requires the item
                // to be in this scope's ledger AND either be confirmed out of
                // scope or explicitly destroyed. Bounding to the ledger is what
                // prevents an empty single-calendar CalDAV snapshot from
                // tombstoning every other calendar's events.
                fallback_covers
                    && delivered_map.contains_key(server_id)
                    && (is_scoped_out
                        || calendar_event_deleted(
                            calendar_delta_partial,
                            &jmap_destroyed_server_ids,
                            server_id,
                        ))
            } else {
                fallback_covers
                    && (!existing_map.contains(server_id)
                        || calendar_event_deleted(
                            calendar_delta_partial,
                            &jmap_destroyed_server_ids,
                            server_id,
                        ))
            };
        if deleted {
            // Queue the tombstone now (it carries the journal seq and
            // must survive a clipped window) but RETAIN the item_map row:
            // removing it before its `<Delete>` is emitted would make the
            // held-token retry miss the journal row (`start_db_seq` has
            // moved past it) and the client would keep the deleted
            // meeting indefinitely. The row is dropped by the delete fill
            // only once its `<Delete>` command has been emitted.
            // Propagate a failed tombstone write before advancing the key: if the
            // tombstone is not durable, the delete would be lost on retry and the
            // client would keep the deleted event forever.
            storage
                .add_delete_tombstone(params.owner, server_id)
                .await?;
        }
    }

    if !initial_sync {
        let tombstones = storage
            .list_deleted_since_seq(params.owner, start_db_seq)
            .await?;
        for (_, sid) in tombstones {
            // A scoped stream must only import a tombstone if its own ledger
            // delivered the item; otherwise another calendar's deletion would
            // cause this stream to emit a Delete for an item it never held.
            if calendar_scope.is_some() && !delivered_map.contains_key(sid.as_str()) {
                continue;
            }
            if !seen_ids.contains(sid.as_str()) {
                pending_deletes.push(sid);
            }
        }
    }

    let mut commands = String::with_capacity(
        (pending_items.len() + pending_deletes.len()).min(window_size) * 4096,
    );
    let mut items_included = 0usize;
    let mut more_available = false;
    // Href of the last item actually delivered, for the prime cursor.
    let mut last_delivered_href: Option<String> = None;
    // Durable side effects of THIS response, materialised only once the whole
    // window has been rendered and committed atomically below.
    let mut delivered_now: Vec<CalendarDeliveryWrite<'_>> = Vec::new();

    for pi in &pending_items {
        if items_included >= window_size {
            more_available = true;
            break;
        }
        last_delivered_href = Some(pi.resource_href.clone());
        // Deferred to the atomic commit: recording delivery (item_map + this
        // scope's ledger) BEFORE the SyncKey advances would make a partial
        // failure lose the event on retry (the ledger would already mark it
        // delivered while the client never received the new SyncKey).
        delivered_now.push(CalendarDeliveryWrite {
            server_id: pi.server_id.as_str(),
            resource_href: pi.resource_href.as_str(),
            uid: pi.uid.as_str(),
            etag: pi.etag.as_str(),
        });
        if pi.is_add {
            let mut app_data =
                render_calendar_app_data_with_options(&pi.item, &params.opts.body_options);
            if let Ok(att_list) = params
                .state
                .attachment_manager
                .get_attachments_for_item(params.owner, &pi.server_id)
                .await
                && !att_list.is_empty()
            {
                let summaries: Vec<_> = att_list.iter().map(|a| a.to_eas_summary()).collect();
                app_data.push_str(&crate::attachment::render_eas_attachments_xml(&summaries));
            }
            let _ = write!(
                commands,
                "<Add><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Add>",
                pi.server_id, app_data
            );
        } else {
            let mut app_data =
                render_calendar_app_data_with_options(&pi.item, &params.opts.body_options);
            if let Ok(att_list) = params
                .state
                .attachment_manager
                .get_attachments_for_item(params.owner, &pi.server_id)
                .await
                && !att_list.is_empty()
            {
                let summaries: Vec<_> = att_list.iter().map(|a| a.to_eas_summary()).collect();
                app_data.push_str(&crate::attachment::render_eas_attachments_xml(&summaries));
            }
            let _ = write!(
                commands,
                "<Change><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Change>",
                pi.server_id, app_data
            );
        }
        items_included += 1;
    }

    let mut deleted_now: Vec<&str> = Vec::new();
    if !more_available {
        for server_id in &pending_deletes {
            if items_included >= window_size {
                more_available = true;
                break;
            }
            let _ = write!(
                commands,
                "<Delete><ServerId>{}</ServerId></Delete>",
                xml_escape(server_id)
            );
            items_included += 1;
            // The push of this delete above is the moment the item_map row may
            // finally be removed. Deleting it any earlier (e.g. in the sweep
            // above) would lose the retry path: a clipped window that has not
            // emitted this `<Delete>` yet must keep the row so the held-token
            // retry re-queues it. The removal (item_map + THIS scope's ledger
            // row) is applied in the atomic commit below, together with the
            // new SyncKey, so a failed commit retains both the row and the
            // client's old SyncKey — the retry re-emits the `<Delete>`.
            deleted_now.push(server_id.as_str());
        }
    }

    let new_sync_key = Uuid::new_v4().to_string();
    // Advance the provider token only when the whole change set was delivered.
    // A clipped EAS window (MoreAvailable) leaves undelivered items behind
    // the current token; storing the new state there would make the next
    // delta start AFTER them and lose those events. Instead:
    // - a clipped DELTA keeps the previous token, so the next Sync re-derives
    //   the same change set (delivered items are filtered by the item_map
    //   etag comparison);
    // - a clipped SNAPSHOT (initial sync, re-prime, or CalDAV fallback
    //   snapshot) stores a `prime-cursor:` token naming the last delivered
    //   href in delivery order, so the continuation re-primes from that
    //   cursor — never as a delta from a stale provider token, and with
    //   forced delivery past the cursor (see `in_prime_cursor`);
    // - a drain that stopped at its cap with `hasMoreChanges` set also
    //   signals `<MoreAvailable/>`, but the accumulated changes were
    //   delivered, so the intermediate state IS persisted and the next delta
    //   resumes from `newState`.
    let provider_token = token_to_store;
    // An incomplete JMAP prime snapshot (query pages stopped making
    // progress: `calendar_delta_partial` set with no provider token) must
    // store NO token at all, so the next Sync re-primes from the full
    // snapshot instead of attempting a delta from a state that skips the
    // unseen events.
    let incomplete_prime = calendar_delta_partial && provider_token.is_none();
    let token_val: Option<String> = if more_available {
        if calendar_delta_partial && provider_token.is_some() {
            // Clipped JMAP delta (or a clipped delta that drained the chain
            // fully): hold the previous token so the next Sync re-derives
            // the same change set.
            previous_state.as_ref().and_then(|(_, t)| t.clone())
        } else {
            // Clipped snapshot (initial sync, re-prime, or CalDAV
            // fallback snapshot): store a prime cursor over the delivered
            // prefix (falling back to the pre-sync start when nothing was
            // delivered, which re-primes from the beginning).
            let cursor = match last_delivered_href.as_deref().or(prime_cursor.as_deref()) {
                Some(href) => prime_cursor_token(href),
                None => sync_seq_to_token(start_db_seq),
            };
            Some(cursor)
        }
    } else if drain_has_more {
        Some(provider_token.unwrap_or_else(|| sync_seq_to_token(start_db_seq)))
    } else if incomplete_prime {
        None
    } else {
        Some(provider_token.unwrap_or_else(|| sync_seq_to_token(start_db_seq)))
    };
    // Journal watermark independent of the provider token (which may be a
    // non-`seq:` JMAP query_state): everything journaled up to the delivered
    // set is consumed. The stored watermark is ALWAYS the pre-sync head
    // (`Some(start_db_seq)`), for a clipped window AND a full drain alike.
    //
    // A full drain must NOT let the commit read the journal head at commit
    // time: a change another device journals after `start_db_seq` but before
    // this commit would then be folded into the stored watermark and Ping /
    // GetItemEstimate would never report it — the device would sleep through
    // another device's change until an unrelated Sync. Holding the pre-sync
    // head keeps every post-snapshot row visible. The one cost is that the
    // rows THIS response delivered also stay above the watermark, so the next
    // Ping may wake once more; that follow-up Sync finds nothing new (the
    // delivered rows are filtered by the provider token / etag) and re-holds
    // the watermark at the then-current head, so it converges after one extra
    // wake. This is a delayed-wake fix, never data loss.
    let watermark_hold = Some(start_db_seq);
    // Commit every durable side effect of this response in ONE transaction:
    // the delivered items' item_map + change_journal rows and per-scope ledger
    // rows, the emitted `<Delete>`s' removals, the new SyncKey + token, and the
    // watermark. They MUST advance together — writing the ledger before the
    // SyncKey would let a later failure lose an event on the client's retry
    // (the ledger would mark it delivered while the client never got the new
    // SyncKey).
    storage
        .commit_calendar_sync(
            params.owner,
            params.state_collection_id,
            &new_sync_key,
            token_val.as_deref(),
            watermark_hold,
            initial_sync,
            &delivered_now,
            &deleted_now,
        )
        .await?;
    // This collection changed `item_map`, so the request-scoped identity
    // snapshot is now stale for the collections that follow.
    if (!delivered_now.is_empty() || !deleted_now.is_empty())
        && let Some(cache) = params.identity_cache
    {
        cache.invalidate();
    }
    let more_available_tag = if more_available || drain_has_more {
        "<MoreAvailable/>"
    } else {
        ""
    };
    let collection_id_escaped = xml_escape(params.collection_id);

    Ok(format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:" xmlns:Calendar="Calendar:" xmlns:AirSyncBase="AirSyncBase:">
<Collections><Collection>
<Class>Calendar</Class>
<SyncKey>{sync_key}</SyncKey>
<CollectionId>{collection_id}</CollectionId>
<Status>1</Status>
{more}{responses}<Commands>{commands}</Commands>
</Collection></Collections>
</Sync>"#,
        sync_key = new_sync_key,
        collection_id = collection_id_escaped,
        responses = params.client_mutation_responses,
        more = more_available_tag,
        commands = commands,
    ))
}

#[cfg(test)]
mod tests;
