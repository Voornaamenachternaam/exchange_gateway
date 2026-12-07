// src/sync.rs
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
    },
    Change {
        server_id: String,
        status: &'static str,
    },
    Delete {
        server_id: String,
        status: &'static str,
    },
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
                            results.push(ClientMutationResult::Add {
                                client_id: Some(client_id.to_string()),
                                server_id,
                                status: "1",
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
                            });
                            continue;
                        }
                    },
                };
                let (server_id, resource_href, etag) = created;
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
                // The durable completion record is written BEFORE the
                // attachment writes: a retry after any later failure then
                // replays Status 1 instead of resuming the writes again (which
                // would create a SECOND copy of every attachment). Attachments
                // stay best-effort — a failure is logged rather than failing the
                // whole Sync, matching how an attachment failure is tolerated
                // everywhere else.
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
                for att in &attachment_adds {
                    let name = if att.display_name.is_empty() {
                        "attachment.dat"
                    } else {
                        &att.display_name
                    };
                    let content_type = if att.content_type.is_empty() {
                        crate::attachment::mime_type_for_filename(name).to_string()
                    } else {
                        att.content_type.clone()
                    };
                    if let Ok(created) = state
                        .attachment_manager
                        .create_file_attachment(&crate::attachment::CreateAttachmentParams {
                            owner,
                            parent_item_server_id: &server_id,
                            name,
                            content_type: &content_type,
                            content_base64: &att.content_base64,
                            is_inline: att.is_inline,
                            content_id: att.content_id.as_deref(),
                            content_location: att.content_location.as_deref(),
                        })
                        .await
                    {
                        tracing::debug!(
                            attachment_id = %created.id,
                            parent = %server_id,
                            "Created attachment from EAS sync Add"
                        );
                    }
                }
                results.push(ClientMutationResult::Add {
                    client_id,
                    server_id: Some(server_id),
                    status: "1",
                });
            }
            EasSyncMutation::Change {
                server_id,
                patch,
                attachment_adds,
                attachment_deletes,
                ..
            } => {
                let Some(existing) = state
                    .storage
                    .get_ews_item_by_server_id(owner, &server_id)
                    .await?
                else {
                    results.push(ClientMutationResult::Change {
                        server_id,
                        status: "6",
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
                        for att_id in &attachment_deletes {
                            if let Err(e) = state
                                .attachment_manager
                                .delete_attachment(owner, att_id)
                                .await
                            {
                                tracing::warn!(
                                    attachment_id = %att_id,
                                    error = %e,
                                    "Failed to delete attachment during EAS sync Change"
                                );
                            }
                        }
                        for att in &attachment_adds {
                            let name = if att.display_name.is_empty() {
                                "attachment.dat"
                            } else {
                                &att.display_name
                            };
                            let content_type = if att.content_type.is_empty() {
                                crate::attachment::mime_type_for_filename(name).to_string()
                            } else {
                                att.content_type.clone()
                            };
                            if let Ok(created) = state
                                .attachment_manager
                                .create_file_attachment(
                                    &crate::attachment::CreateAttachmentParams {
                                        owner,
                                        parent_item_server_id: &server_id,
                                        name,
                                        content_type: &content_type,
                                        content_base64: &att.content_base64,
                                        is_inline: att.is_inline,
                                        content_id: att.content_id.as_deref(),
                                        content_location: att.content_location.as_deref(),
                                    },
                                )
                                .await
                            {
                                tracing::debug!(
                                    attachment_id = %created.id,
                                    parent = %server_id,
                                    "Created attachment from EAS sync Change"
                                );
                            }
                        }
                        results.push(ClientMutationResult::Change {
                            server_id,
                            status: "1",
                        });
                    }
                    Err(_) => results.push(ClientMutationResult::Change {
                        server_id,
                        status: "6",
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
                        state
                            .storage
                            .add_delete_tombstone(owner, &server_id)
                            .await?;
                        state
                            .storage
                            .delete_item_by_server_id(owner, &server_id)
                            .await?;
                        // The client applied this delete locally; drop this
                        // scope's ledger row so a later re-add is an `<Add>`.
                        state
                            .storage
                            .delete_calendar_delivery(owner, collection_id, &server_id)
                            .await?;
                        if let Err(e) = state
                            .attachment_manager
                            .delete_attachments_for_item(owner, &server_id)
                            .await
                        {
                            tracing::warn!(
                                server_id = %server_id,
                                error = %e,
                                "Failed to clean up attachments during EAS sync Delete"
                            );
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
            } => {
                xml.push_str("<Add>");
                if let Some(client_id) = client_id {
                    let _ = write!(xml, "<ClientId>{}</ClientId>", xml_escape(client_id));
                }
                if let Some(server_id) = server_id {
                    let _ = write!(xml, "<ServerId>{}</ServerId>", xml_escape(server_id));
                }
                let _ = write!(xml, "<Status>{}</Status></Add>", status);
            }
            ClientMutationResult::Change { server_id, status } => {
                let _ = write!(
                    xml,
                    "<Change><ServerId>{}</ServerId><Status>{}</Status></Change>",
                    xml_escape(server_id),
                    status
                );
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
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn tombstone_only_when_snapshot_or_explicitly_destroyed() {
        // Full snapshot (initial sync or CalDAV fallback): an omitted stored
        // event is genuinely deleted.
        assert!(calendar_event_deleted(false, &HashSet::new(), "sid-1"));
        // Partial delta: an event merely absent from the change set survives.
        assert!(!calendar_event_deleted(true, &HashSet::new(), "sid-1"));
        // Partial delta: an explicitly destroyed event is removed.
        let mut destroyed = HashSet::new();
        destroyed.insert("sid-2".to_string());
        assert!(calendar_event_deleted(true, &destroyed, "sid-2"));
        assert!(!calendar_event_deleted(true, &destroyed, "sid-3"));
    }

    /// The CalDAV fallback's snapshot REPORT is time-filtered, so an event
    /// outside the window is omitted without being deleted. Only the
    /// collection's unbounded href inventory may authorize the tombstone.
    #[test]
    fn fallback_deletion_requires_absence_from_the_unbounded_inventory() {
        let mut live: HashSet<String> = HashSet::new();
        live.insert("/dav/cal/u/Default/old.ics".to_string());

        // Live in the inventory (an event older than the filter window): the
        // omission from the snapshot must NOT delete it.
        assert!(!fallback_absence_confirmed(
            false,
            Some(&live),
            Some("/dav/cal/u/Default/old.ics")
        ));
        // The inventory (same host, absolute URL form) still resolves to the
        // same canonical path.
        assert!(!fallback_absence_confirmed(
            false,
            Some(&live),
            Some("http://h/dav/cal/u/Default/old.ics")
        ));
        // Absent from the inventory: a confirmed deletion.
        assert!(fallback_absence_confirmed(
            false,
            Some(&live),
            Some("/dav/cal/u/Default/gone.ics")
        ));
        // A candidate whose `item_map` row is already gone (another scope's
        // confirmed deletion) stays authoritative.
        assert!(fallback_absence_confirmed(false, Some(&live), None));
        // A failed inventory read proves nothing.
        assert!(!fallback_absence_confirmed(
            true,
            Some(&live),
            Some("/dav/cal/u/Default/gone.ics")
        ));
        assert!(!fallback_absence_confirmed(true, None, None));
        // A JMAP-path caller never reaches here, but the default without a
        // stored href/inventory must stay permissive for the no-inventory case
        // the JMAP path never populates.
        assert!(fallback_absence_confirmed(false, None, None));
    }

    fn eastern_item() -> CalendarItem {
        CalendarItem {
            uid: "eas-tz-001".to_string(),
            subject: "Eastern Meeting".to_string(),
            // 09:00 EST = 14:00 UTC on 2025-03-02 (before DST).
            start: chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2025, 3, 2, 15, 0, 0).unwrap(),
            all_day: false,
            dtstamp: Some(chrono::Utc.with_ymd_and_hms(2025, 3, 2, 14, 0, 0).unwrap()),
            timezone: Some("America/New_York".to_string()),
            ..Default::default()
        }
    }

    /// [MS-ASWBXML] code page 4 (Calendar) has no token slots for
    /// <Calendar:StartTimeZone>/<EndTimeZone> — the only time-zone
    /// representation on the wire is the <Calendar:Timezone> byte-array
    /// blob ([MS-ASCAL] §2.2.3.9). The renderer MUST NOT emit
    /// StartTimeZone/EndTimeZone at all: in a WBXML response they could
    /// only appear as literal inline text, which the target clients do not
    /// parse as structured data. The Timezone blob itself stays mandatory
    /// for non-UTC events and must carry the correct Eastern bias.
    #[test]
    fn eas_calendar_never_emits_startendtimezone_only_timezone_blob() {
        let item = eastern_item();
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = render_calendar_app_data_with_options(&item, &options);
        assert!(
            !xml.contains("StartTimeZone"),
            "StartTimeZone must never be emitted (no code-page-4 token):\n{xml}"
        );
        assert!(
            !xml.contains("EndTimeZone"),
            "EndTimeZone must never be emitted (no code-page-4 token):\n{xml}"
        );
        // The authoritative zone carrier is still present as a real base64
        // TZI blob with the correct Eastern standard bias.
        let blob = extract_element_text(&xml, "Calendar:Timezone").unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(blob.trim())
            .expect("Timezone is not valid base64");
        assert_eq!(
            bytes.len(),
            crate::timezone::TZ_BLOB_LEN,
            "EAS timezone blob is not the documented TZ_BLOB_LEN"
        );
        let bias = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(bias, 300, "Eastern standard bias = +300");
    }

    /// §14 wire-level proof: the rendered `<Calendar:Timezone>` base64 blob
    /// is the authoritative zone carrier for EAS, so it must round-trip —
    /// decode back to the SAME IANA id the item stores, and carry the full
    /// DST rules, not just a bias: a January and a July wall clock evaluated
    /// through the blob must reproduce `chrono_tz`'s ground-truth offsets
    /// (which differ by the DST delta for DST zones).
    #[test]
    fn eas_calendar_timezone_blob_round_trips_zone_and_dst() {
        use chrono::NaiveDate;
        use chrono::Offset;
        use chrono_tz::Tz;

        for zone in [
            "America/Los_Angeles",
            "America/New_York",
            "Europe/Berlin",
            "Australia/Sydney",
            "Asia/Kolkata",
        ] {
            let tz: Tz = zone.parse().expect("valid IANA id");
            let item = CalendarItem {
                uid: format!("eas-tz-{zone}"),
                subject: "TZ round trip".to_string(),
                start: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap(),
                end: chrono::Utc.with_ymd_and_hms(2025, 1, 15, 13, 0, 0).unwrap(),
                all_day: false,
                timezone: Some(zone.to_string()),
                ..Default::default()
            };
            let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
            let xml = render_calendar_app_data_with_options(&item, &options);
            let blob_b64 = extract_element_text(&xml, "Calendar:Timezone")
                .unwrap_or_else(|| panic!("{zone}: no Timezone blob rendered:\n{xml}"));
            let iana = crate::timezone::eas_timezone_blob_to_iana(&blob_b64)
                .unwrap_or_else(|| panic!("{zone}: blob decodes to no IANA id"));
            assert_eq!(iana, zone, "{zone}: blob round-trip mismatch");

            let blob = crate::timezone::decode_eas_timezone_blob(&blob_b64)
                .unwrap_or_else(|| panic!("{zone}: blob does not decode"));
            for (month, day) in [(1, 15), (7, 15)] {
                let naive = NaiveDate::from_ymd_opt(2025, month, day)
                    .and_then(|d| d.and_hms_opt(12, 0, 0))
                    .expect("sample date");
                let blob_minutes = crate::timezone::tzi_offset_minutes_at(&blob, naive);
                let chrono_minutes = naive
                    .and_local_timezone(tz)
                    .earliest()
                    .map(|dt| dt.offset().fix().local_minus_utc() / 60)
                    .unwrap_or_else(|| panic!("{zone}: {naive} has no chrono mapping"));
                assert_eq!(
                    blob_minutes, chrono_minutes,
                    "{zone}: {month:02}-{day:02} blob/chrono offset drift"
                );
            }
        }
    }

    /// A UTC event (no stored zone) omits the <Calendar:Timezone> blob
    /// entirely — EAS clients treat a UTC event's times as absolute
    /// instants, and the blob's all-zero transitions read as a failure to
    /// some clients.
    #[test]
    fn eas_calendar_omits_timezone_blob_for_utc_event() {
        let item = CalendarItem {
            uid: "utc-001".to_string(),
            subject: "UTC Meeting".to_string(),
            start: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 9, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 10, 0, 0).unwrap(),
            all_day: false,
            timezone: None,
            ..Default::default()
        };
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = render_calendar_app_data_with_options(&item, &options);
        assert!(
            !xml.contains("<Calendar:Timezone>"),
            "UTC event should not carry a Timezone blob:\n{xml}"
        );
        assert!(
            !xml.contains("StartTimeZone"),
            "UTC event should not carry a StartTimeZone:\n{xml}"
        );
    }

    fn extract_element_text(xml: &str, tag: &str) -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = xml.find(&open)? + open.len();
        let end = xml[start..].find(&close)? + start;
        Some(xml[start..end].to_string())
    }

    /// Collection-scoped Options apply to exception bodies exactly as to the
    /// parent item's body ([MS-ASCMD] §2.2.3.125.6): a negotiated Type 2
    /// (HTML) preference must wrap the exception description in the
    /// minimal-HTML document, and a TruncationSize must cut the exception
    /// Data too.
    #[test]
    fn eas_calendar_exception_body_honors_negotiated_options() {
        use crate::eas_sync_options::{EasBodyPreference, EasSyncCollectionOptions};

        let item = CalendarItem {
            exceptions: vec![crate::calendar::CalendarException {
                exception_start: chrono::Utc.with_ymd_and_hms(2025, 3, 9, 14, 0, 0).unwrap(),
                deleted: false,
                subject: Some("Moved meeting".to_string()),
                description: Some("Exception description body".to_string()),
                ..Default::default()
            }],
            ..eastern_item()
        };
        let options = EasSyncCollectionOptions {
            body_preferences: vec![EasBodyPreference {
                body_type: 2,
                truncation_size: Some(1024),
                ..Default::default()
            }],
            ..Default::default()
        };
        let xml = render_calendar_app_data_with_options(&item, &options);
        let exception =
            extract_element_text(&xml, "Calendar:Exception").expect("no exception rendered");
        assert!(
            exception.contains("<AirSyncBase:Type>2</AirSyncBase:Type>"),
            "exception body must honor the negotiated HTML preference:\n{exception}"
        );
        assert!(
            exception.contains("&lt;html&gt;&lt;body&gt;&lt;div&gt;Exception description body"),
            "exception body must be served as a minimal HTML document (XML-escaped):\n{exception}"
        );
        // And with no preferences the native plain text is served.
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = render_calendar_app_data_with_options(&item, &options);
        let exception =
            extract_element_text(&xml, "Calendar:Exception").expect("no exception rendered");
        assert!(
            exception.contains("<AirSyncBase:Type>1</AirSyncBase:Type>"),
            "default options must serve the native plain text:\n{exception}"
        );
    }

    /// A Type 2 (HTML) preference that fits the plain description can be
    /// AllOrNone-skipped once the minimal-HTML wrapper grows it past the
    /// limit: [MS-ASAIRS] §2.2.2.3.2 forbids serving the truncated body, so
    /// the re-negotiation must withhold the Data — and if a Type 1 fallback
    /// exists in the chain, the served format must switch to it with the
    /// Type 1 limit, never an HTML body truncated at the plain limit.
    #[test]
    fn eas_calendar_all_or_none_uses_converted_body_size() {
        use crate::eas_sync_options::{EasBodyPreference, EasSyncCollectionOptions};

        let mut item = CalendarItem {
            uid: "aon-001".to_string(),
            subject: "Review".to_string(),
            start: chrono::Utc.with_ymd_and_hms(2025, 3, 4, 9, 0, 0).unwrap(),
            end: chrono::Utc.with_ymd_and_hms(2025, 3, 4, 10, 0, 0).unwrap(),
            ..Default::default()
        };
        // The plain description is 100 bytes, so the first negotiation picks
        // the Type 2 preference (100 <= 120); plain_to_minimal_html grows it
        // past 120, so the re-negotiation skips it.
        let description = "d".repeat(100);
        let converted_len = crate::email::plain_to_minimal_html(&description).len();
        assert!(
            converted_len > 120,
            "fixture must convert past the all-or-none limit: {converted_len}"
        );
        item.description.clone_from(&description);

        // No fallback: the client forbade truncated HTML, so no Data.
        let options = EasSyncCollectionOptions {
            body_preferences: vec![EasBodyPreference {
                body_type: 2,
                truncation_size: Some(120),
                all_or_none: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        };
        let xml = render_calendar_body_xml(&item.description, &options);
        assert!(
            xml.contains("<AirSyncBase:Type>1</AirSyncBase:Type>"),
            "the withheld announcement must carry the native type:\n{xml}"
        );
        assert!(
            !xml.contains("<AirSyncBase:Data>"),
            "AllOrNone must withhold the Data of a converted body that grew past the limit:\n{xml}"
        );
        assert!(
            !xml.contains("<AirSyncBase:Truncated>1"),
            "nothing was served, so Truncated must be absent:\n{xml}"
        );

        // With a truncatable Type 1 fallback the chain falls back to plain
        // text at the TYPE 1 limit — the HTML conversion is abandoned.
        let options = EasSyncCollectionOptions {
            body_preferences: vec![
                EasBodyPreference {
                    body_type: 2,
                    truncation_size: Some(120),
                    all_or_none: Some(true),
                    ..Default::default()
                },
                EasBodyPreference {
                    body_type: 1,
                    truncation_size: Some(50),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let xml = render_calendar_body_xml(&item.description, &options);
        assert!(
            xml.contains("<AirSyncBase:Type>1</AirSyncBase:Type>"),
            "fallback must serve the native plain type after the Type 2 skip:\n{xml}"
        );
        assert!(
            xml.matches('d').count() >= 50,
            "the plain fallback serves the description itself:\n{xml}"
        );
        assert!(
            xml.contains("<AirSyncBase:Truncated>1"),
            "the 100-byte description cut at the Type 1 limit of 50 is truncated:\n{xml}"
        );
    }

    #[test]
    fn eas_calendar_omits_bonus_timezone_elements_for_explicit_utc_zone() {
        // An event whose stored timezone is an explicit UTC id (not just an
        // absent `timezone`) must still omit `Timezone`. The canonical UTC
        // ids carry no offset/DST, so emitting a zeroed TZI blob would be
        // redundant (and several EAS clients reject it). Guards the
        // `is_utc_zone` gate added for C6.
        for utc_id in ["UTC", "Etc/UTC", "GMT"] {
            let item = CalendarItem {
                uid: format!("utc-002-{utc_id}"),
                subject: "UTC Meeting".to_string(),
                start: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 9, 0, 0).unwrap(),
                end: chrono::Utc.with_ymd_and_hms(2025, 1, 1, 10, 0, 0).unwrap(),
                all_day: false,
                timezone: Some(utc_id.to_string()),
                ..Default::default()
            };
            let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
            let xml = render_calendar_app_data_with_options(&item, &options);
            assert!(
                !xml.contains("<Calendar:Timezone>"),
                "explicit UTC ({utc_id}) event must omit <Calendar:Timezone>:\n{xml}"
            );
        }
    }

    // ---- Calendar delta-path end-to-end tests (AUDIT3 findings #5/#6/#7) ----

    use serde_json::{Value, json};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Shared state for the scripted calendar JMAP stub.
    #[derive(Clone)]
    struct CalStub {
        base: String,
        /// Scripted `CalendarEvent/changes` response argument objects, served
        /// in order; the last one repeats if a call exceeds the script.
        changes_pages: std::sync::Arc<Mutex<Vec<Value>>>,
        change_idx: std::sync::Arc<AtomicUsize>,
        /// Full event objects returned by `CalendarEvent/get`.
        events: std::sync::Arc<Mutex<Vec<Value>>>,
        query_state: std::sync::Arc<String>,
        get_state: std::sync::Arc<String>,
        /// Every parsed request body, for assertions.
        recorded: std::sync::Arc<Mutex<Vec<Value>>>,
        /// When set, `CalendarEvent/changes` answers with this method error.
        changes_error: std::sync::Arc<Option<String>>,
        /// Reported `CalendarEvent/query` total; 0 means "use the event count".
        query_total: std::sync::Arc<AtomicUsize>,
        /// When true, `CalendarEvent/query` honours `position`/`limit` like the
        /// real backend (paging a sorted id list), instead of returning the
        /// whole list on every call.
        honour_position: std::sync::Arc<AtomicBool>,
        /// When true, each `CalendarEvent/query` page reports a DIFFERENT
        /// `queryState` (the position is appended), modelling a result set that
        /// changes while it is paged.
        query_state_drift: std::sync::Arc<AtomicBool>,
        /// Calendar objects returned by `Calendar/get`, used by the folder
        /// scoping path (`resolve_calendar_id_for_href`).
        calendars: std::sync::Arc<Mutex<Vec<Value>>>,
        /// CalDAV surface calls (method, path) recorded by the fallback route.
        dav_calls: std::sync::Arc<Mutex<Vec<(String, String)>>>,
        /// Scripted `REPORT` answers `(status, body)` served in order; the last
        /// one repeats. Empty means "207 with an empty multistatus" (the default
        /// for tests whose CalDAV collection holds nothing). The SNAPSHOT script
        /// answers a `calendar-query` asking for `calendar-data`; the INVENTORY
        /// script answers the etag-only query, so the two are scripted
        /// independently of call order.
        dav_reports: std::sync::Arc<Mutex<Vec<(u16, String)>>>,
        dav_report_idx: std::sync::Arc<AtomicUsize>,
        dav_inventory: std::sync::Arc<Mutex<Vec<(u16, String)>>>,
        dav_inventory_idx: std::sync::Arc<AtomicUsize>,
    }

    impl CalStub {
        fn with_calendars(self, calendars: Vec<Value>) -> Self {
            // Mutate the shared `Calendar/get` list in place: the router holds a
            // clone of this stub, so replacing the `Arc` would not reach it.
            *self.calendars.lock().unwrap() = calendars;
            self
        }

        /// Script the CalDAV SNAPSHOT `REPORT` answers in call order.
        fn with_report_script(self, reports: Vec<(u16, String)>) -> Self {
            *self.dav_reports.lock().unwrap() = reports;
            self.dav_report_idx
                .store(0, std::sync::atomic::Ordering::SeqCst);
            self
        }

        /// Script the CalDAV etag-only INVENTORY `REPORT` answers in call order.
        fn with_inventory_script(self, reports: Vec<(u16, String)>) -> Self {
            *self.dav_inventory.lock().unwrap() = reports;
            self.dav_inventory_idx
                .store(0, std::sync::atomic::Ordering::SeqCst);
            self
        }

        /// Replace the scripted `CalendarEvent/changes` pages and reset the page
        /// cursor, so a second `Sync` in the same test can script a new delta.
        fn set_changes(&self, pages: Vec<Value>) {
            *self.changes_pages.lock().unwrap() = pages;
            self.change_idx
                .store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    async fn spawn_calendar_stub(
        changes_pages: Vec<Value>,
        events: Vec<Value>,
        query_state: &str,
        get_state: &str,
        changes_error: Option<String>,
    ) -> CalStub {
        use axum::response::Response;
        use axum::routing::{any, get, post};

        async fn session(axum::Extension(s): axum::Extension<CalStub>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": s.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", s.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", s.base),
                "eventSourceUrl": format!("{}/eventsource", s.base),
                "state": "s",
                "username": "u",
                "accounts": {
                    "acct": { "name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {} }
                },
                "primaryAccounts": { crate::jmap::JMAP_CAL_CAPABILITY: "acct" },
                "capabilities": {
                    crate::jmap::JMAP_CORE_CAPABILITY: { "maxObjectsInGet": 500 },
                    crate::jmap::JMAP_CAL_CAPABILITY: {},
                },
            }))
        }

        async fn api(
            axum::Extension(s): axum::Extension<CalStub>,
            axum::Json(body): axum::Json<Value>,
        ) -> axum::Json<Value> {
            s.recorded.lock().unwrap().push(body.clone());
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
                match name {
                    "CalendarEvent/changes" => {
                        if let Some(err) = s.changes_error.as_ref() {
                            responses.push(json!([
                                "error",
                                { "type": err, "description": "scripted" },
                                id
                            ]));
                            continue;
                        }
                        let idx = s.change_idx.fetch_add(1, Ordering::SeqCst);
                        let pages = s.changes_pages.lock().unwrap();
                        let page = pages
                            .get(idx)
                            .or_else(|| pages.last())
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        responses.push(json!(["CalendarEvent/changes", page, id]));
                    }
                    "CalendarEvent/query" => {
                        // Honour `filter.inCalendarIds` (draft-ietf-jmap-
                        // calendars §5.11.1) so a scoped query sees only its
                        // own calendar's events, matching a real backend.
                        let want_cal: Vec<String> = args
                            .get("filter")
                            .and_then(|f| f.get("inCalendarIds"))
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str())
                                    .map(String::from)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let mut ids: Vec<String> = s
                            .events
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|e| {
                                want_cal.is_empty()
                                    || e.get("calendarIds")
                                        .and_then(|v| v.as_object())
                                        .map(|m| want_cal.iter().any(|c| m.contains_key(c)))
                                        .unwrap_or(false)
                            })
                            .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(String::from))
                            .collect();
                        ids.sort();
                        let total = s.query_total.load(Ordering::SeqCst);
                        let total = if total == 0 { ids.len() } else { total };
                        let page_ids = if s.honour_position.load(Ordering::SeqCst) {
                            let position =
                                args.get("position").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            let limit =
                                args.get("limit").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                            let end = position.saturating_add(limit).min(ids.len());
                            let start = position.min(ids.len());
                            ids[start..end].to_vec()
                        } else {
                            ids
                        };
                        let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                        let query_state = if s.query_state_drift.load(Ordering::SeqCst) {
                            format!("{}-{position}", s.query_state)
                        } else {
                            s.query_state.as_str().to_string()
                        };
                        responses.push(json!([
                            "CalendarEvent/query",
                            { "ids": page_ids, "total": total, "queryState": query_state },
                            id
                        ]));
                    }
                    "CalendarEvent/get" => {
                        // Resolve the `#ids` back-reference (RFC 8620 §5.5) to
                        // the earlier `CalendarEvent/query` result, so a scoped
                        // query's `filter.inCalendarIds` is actually honoured.
                        // Without this the stub returns EVERY event and a
                        // scoping regression (query construction vs. response
                        // rendering) stays invisible.
                        let want: Vec<String> =
                            if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
                                // An explicitly empty `ids` array selects nothing:
                                // an empty calendar must not receive another
                                // calendar's events.
                                if arr.is_empty() {
                                    Vec::new()
                                } else {
                                    arr.iter()
                                        .filter_map(|v| v.as_str())
                                        .map(String::from)
                                        .collect()
                                }
                            } else if let Some(result_of) = args
                                .get("#ids")
                                .and_then(|v| v.get("resultOf"))
                                .and_then(|v| v.as_str())
                            {
                                responses
                                    .iter()
                                    .find(|r| r.get(2).and_then(|v| v.as_str()) == Some(result_of))
                                    .and_then(|r| r.get(1))
                                    .and_then(|r| r.get("ids"))
                                    .and_then(|v| v.as_array())
                                    .map(|a| {
                                        a.iter()
                                            .filter_map(|v| v.as_str())
                                            .map(String::from)
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                        let list: Vec<Value> = s
                            .events
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|e| {
                                want.is_empty()
                                    || e.get("id")
                                        .and_then(|v| v.as_str())
                                        .map(|i| want.iter().any(|w| w == i))
                                        .unwrap_or(false)
                            })
                            .cloned()
                            .collect();
                        responses.push(json!([
                            "CalendarEvent/get",
                            { "accountId": "acct", "state": s.get_state.as_str(), "list": list, "notFound": [] },
                            id
                        ]));
                    }
                    "Calendar/get" => {
                        let list = s.calendars.lock().unwrap().clone();
                        responses.push(json!([
                            "Calendar/get",
                            { "accountId": "acct", "state": "cs", "list": list },
                            id
                        ]));
                    }
                    _ => {}
                }
            }
            axum::Json(json!({ "methodResponses": responses }))
        }

        /// CalDAV fallback surface: records PUT/PROPFIND and answers PROPFIND
        /// with the collections `find_user_calendars` expects.
        async fn dav(
            axum::Extension(s): axum::Extension<CalStub>,
            method: axum::http::Method,
            uri: axum::http::Uri,
            body: String,
        ) -> Response {
            s.dav_calls
                .lock()
                .unwrap()
                .push((method.as_str().to_string(), uri.path().to_string()));
            if method.as_str() == "PROPFIND" {
                let names: Vec<String> = s
                    .calendars
                    .lock()
                    .unwrap()
                    .iter()
                    .filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(String::from))
                    .collect();
                let mut responses = String::new();
                for name in names {
                    let _ = write!(
                        responses,
                        "<D:response><D:href>{}/{}/</D:href><D:propstat><D:prop>\
<D:resourcetype><D:collection/><C:calendar/></D:resourcetype>\
<D:displayname>{name}</D:displayname></D:prop><D:status>HTTP/1.1 200 OK</D:status>\
</D:propstat></D:response>",
                        uri.path().trim_end_matches('/'),
                        name
                    );
                }
                let body = format!(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">{responses}</D:multistatus>"
                );
                return Response::builder()
                    .status(207)
                    .header("content-type", "application/xml; charset=utf-8")
                    .body(axum::body::Body::from(body))
                    .unwrap();
            }
            if method.as_str() == "REPORT" {
                // RFC 4791 §7.8: a `calendar-query` REPORT answers 207 with a
                // DAV multistatus. The default snapshot is empty (events are
                // delivered over JMAP by the other tests); a test that needs a
                // specific snapshot or inventory scripts it. The two queries are
                // told apart by the requested props: the inventory asks for
                // `getetag` alone, the snapshot also asks for `calendar-data`.
                let scripted = {
                    let (script, cursor) = if body.contains("calendar-data") {
                        (&s.dav_reports, &s.dav_report_idx)
                    } else {
                        (&s.dav_inventory, &s.dav_inventory_idx)
                    };
                    let reports = script.lock().unwrap();
                    if reports.is_empty() {
                        None
                    } else {
                        let idx = cursor.fetch_add(1, Ordering::SeqCst);
                        Some(
                            reports
                                .get(idx)
                                .or_else(|| reports.last())
                                .cloned()
                                .unwrap(),
                        )
                    }
                };
                let (status, body) = scripted.unwrap_or_else(|| {
                    (
                        207,
                        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<D:multistatus xmlns:D=\"DAV:\" />"
                            .to_string(),
                    )
                });
                return Response::builder()
                    .status(status)
                    .header("content-type", "application/xml; charset=utf-8")
                    .body(axum::body::Body::from(body))
                    .unwrap();
            }
            if method.as_str() == "PUT" {
                return Response::builder()
                    .status(201)
                    .header("etag", "\"dav-etag\"")
                    .body(axum::body::Body::from(body))
                    .unwrap();
            }
            Response::builder()
                .status(200)
                .body(axum::body::Body::empty())
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let stub = CalStub {
            base: base.clone(),
            changes_pages: std::sync::Arc::new(Mutex::new(changes_pages)),
            change_idx: std::sync::Arc::new(AtomicUsize::new(0)),
            events: std::sync::Arc::new(Mutex::new(events)),
            query_state: std::sync::Arc::new(query_state.to_string()),
            get_state: std::sync::Arc::new(get_state.to_string()),
            recorded: std::sync::Arc::new(Mutex::new(Vec::new())),
            changes_error: std::sync::Arc::new(changes_error),
            query_total: std::sync::Arc::new(AtomicUsize::new(0)),
            honour_position: std::sync::Arc::new(AtomicBool::new(false)),
            query_state_drift: std::sync::Arc::new(AtomicBool::new(false)),
            calendars: std::sync::Arc::new(Mutex::new(Vec::new())),
            dav_calls: std::sync::Arc::new(Mutex::new(Vec::new())),
            dav_reports: std::sync::Arc::new(Mutex::new(Vec::new())),
            dav_report_idx: std::sync::Arc::new(AtomicUsize::new(0)),
            dav_inventory: std::sync::Arc::new(Mutex::new(Vec::new())),
            dav_inventory_idx: std::sync::Arc::new(AtomicUsize::new(0)),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .fallback(any(dav))
            .layer(axum::Extension(stub.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        stub
    }

    fn stub_event(id: &str, uid: &str, title: &str) -> Value {
        json!({
            "id": id,
            "uid": uid,
            "title": title,
            "start": "2026-01-05T09:00:00",
            "timeZone": "Europe/Berlin",
            "duration": "PT1H",
            "iCalendar": {
                "convertedProperties": { "duration": { "name": "dtend" } },
                "name": "vevent"
            }
        })
    }

    /// A stub event carrying an explicit `calendarIds` membership, so the
    /// scoped prime/delta paths can filter by calendar.
    fn scoped_event(id: &str, uid: &str, title: &str, calendar_id: &str) -> Value {
        let mut event = stub_event(id, uid, title);
        event["calendarIds"] = json!({ calendar_id: true });
        event
    }

    async fn calendar_sync_state(jmap_base: &str) -> Arc<AppState> {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: jmap_base.to_string(),
            email_enabled: true,
            prefer_jmap_calendar: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }

    /// State whose CalDAV base points at the same stub, for the client-mutation
    /// path (which writes through CalDAV).
    async fn calendar_mutation_state(base: &str) -> Arc<AppState> {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base.to_string(),
            caldav_base: base.to_string(),
            email_enabled: true,
            prefer_jmap_calendar: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }

    /// State whose CalDAV base points at the stub with `prefer_jmap_calendar`
    /// DISABLED, so a calendar `Sync` always takes the CalDAV fallback (which
    /// queries exactly ONE collection).
    async fn caldav_only_calendar_state(base: &str) -> Arc<AppState> {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base.to_string(),
            caldav_base: base.to_string(),
            email_enabled: true,
            prefer_jmap_calendar: false,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }

    async fn run_calendar_sync(state: &Arc<AppState>, incoming_sync_key: &str) -> String {
        run_calendar_sync_for(state, "calendar", "calendar", incoming_sync_key).await
    }

    /// Drive a calendar `Sync` for an explicit `collection_id` /
    /// `state_collection_id` (a custom calendar-family folder uses its CalDAV
    /// href as the CollectionId and a device-scoped state key).
    async fn run_calendar_sync_for(
        state: &Arc<AppState>,
        collection_id: &str,
        state_collection_id: &str,
        incoming_sync_key: &str,
    ) -> String {
        let opts = SyncOptions {
            window_size: 100,
            get_changes: true,
            filter_start: Utc::now() - Duration::weeks(52),
            body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
        };
        perform_sync(&PerformSyncParams {
            state: state.clone(),
            owner: "user@example.com",
            collection_id,
            state_collection_id,
            incoming_sync_key,
            content_class: "Calendar",
            opts,
            username: "user@example.com",
            password: "pw",
            client_mutation_responses: "",
            identity_cache: None,
        })
        .await
        .expect("perform_sync")
    }

    /// Finding #5: a `CalendarEvent/changes` chain that reports
    /// `hasMoreChanges` must be drained to the FINAL `newState`, and every
    /// page's events delivered. Storing an intermediate state would make the
    /// next delta skip the undrained pages.
    #[tokio::test]
    async fn calendar_delta_drains_all_pages_and_stores_final_state() {
        let page1 = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": true,
            "created": ["e1"], "updated": [], "destroyed": []
        });
        let page2 = json!({
            "accountId": "acct", "oldState": "s1", "newState": "s2",
            "hasMoreChanges": false,
            "created": ["e2"], "updated": [], "destroyed": []
        });
        let stub = spawn_calendar_stub(
            vec![page1, page2],
            vec![
                stub_event("e1", "uid-e1", "Event One"),
                stub_event("e2", "uid-e2", "Event Two"),
            ],
            "query-s",
            "get-s",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;
        state
            .storage
            .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
            .await
            .unwrap();

        let xml = run_calendar_sync(&state, "key-1").await;
        assert!(xml.contains("uid-e1"), "page 1 event delivered:\n{xml}");
        assert!(xml.contains("uid-e2"), "page 2 event delivered:\n{xml}");

        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert_eq!(
            token.as_deref(),
            Some("s2"),
            "final state, not an intermediate"
        );

        // The delta must have walked two `CalendarEvent/changes` pages.
        let rec = stub.recorded.lock().unwrap().clone();
        let changes_calls: Vec<_> = rec
            .iter()
            .filter(|b| b.to_string().contains("CalendarEvent/changes"))
            .collect();
        assert_eq!(changes_calls.len(), 2, "both pages requested");
    }

    /// Finding #7: the initial prime stores the `CalendarEvent/get` data-type
    /// `state` — the token `CalendarEvent/changes` accepts — not the query's
    /// `queryState`.
    #[tokio::test]
    async fn calendar_prime_stores_get_state_not_query_state() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![stub_event("e1", "uid-e1", "Event One")],
            "query-7",
            "get-9",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;

        let xml = run_calendar_sync(&state, "0").await;
        assert!(xml.contains("uid-e1"), "prime delivers the event:\n{xml}");

        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert_eq!(
            token.as_deref(),
            Some("get-9"),
            "the CalendarEvent/get state, not queryState"
        );
    }

    /// Finding #7: a `cannotCalculateChanges` reply re-primes from a full
    /// query (instead of falling back to CalDAV) and stores the fresh state.
    #[tokio::test]
    async fn calendar_cannot_calculate_changes_reprimes() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![stub_event("e1", "uid-e1", "Event One")],
            "query-7",
            "get-9",
            Some("cannotCalculateChanges".to_string()),
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;
        state
            .storage
            .set_sync_key("user@example.com", "calendar", "key-1", Some("stale"))
            .await
            .unwrap();

        let xml = run_calendar_sync(&state, "key-1").await;
        assert!(
            xml.contains("uid-e1"),
            "re-prime must deliver the event:\n{xml}"
        );
        assert!(
            xml.contains("<Status>1</Status>"),
            "re-prime must succeed, not fall back to CalDAV:\n{xml}"
        );

        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert_eq!(token.as_deref(), Some("get-9"), "fresh state stored");
    }

    /// Finding #6: the same event object yields the same content-hash etag on
    /// the initial prime and a later delta, so etag-based change detection is
    /// stable across both paths.
    #[tokio::test]
    async fn calendar_etag_is_stable_across_prime_and_delta() {
        let event = stub_event("e1", "uid-e1", "Event One");
        let expected = crate::jmap::calendar_event_etag(&event, None);

        // Prime.
        let prime = spawn_calendar_stub(vec![], vec![event.clone()], "q", "get-s", None).await;
        let prime_state = calendar_sync_state(&prime.base).await;
        run_calendar_sync(&prime_state, "0").await;
        let stored_prime = prime_state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap();
        assert_eq!(stored_prime.len(), 1);
        assert_eq!(stored_prime[0].etag.as_deref(), Some(expected.as_str()));

        // Delta.
        let page = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": [], "updated": ["e1"], "destroyed": []
        });
        let delta = spawn_calendar_stub(vec![page], vec![event], "q", "get-s", None).await;
        let delta_state = calendar_sync_state(&delta.base).await;
        delta_state
            .storage
            .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
            .await
            .unwrap();
        run_calendar_sync(&delta_state, "key-1").await;
        let stored_delta = delta_state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap();
        assert_eq!(stored_delta.len(), 1);
        assert_eq!(
            stored_delta[0].etag.as_deref(),
            Some(expected.as_str()),
            "the delta etag must match the prime etag for unchanged content"
        );
    }

    /// A clipped delta window (MoreAvailable) must NOT advance the stored
    /// token: the undelivered changes are still behind the old token, and the
    /// next Sync re-derives them (the already-delivered ones are filtered by
    /// the `item_map` etag comparison).
    #[tokio::test]
    async fn calendar_clipped_window_preserves_token() {
        let page = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": ["e1", "e2"], "updated": [], "destroyed": []
        });
        let stub = spawn_calendar_stub(
            vec![page],
            vec![
                stub_event("e1", "uid-e1", "Event One"),
                stub_event("e2", "uid-e2", "Event Two"),
            ],
            "q",
            "get-s",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;
        state
            .storage
            .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
            .await
            .unwrap();

        // Window of 1: only one of the two changed events fits.
        let opts = SyncOptions {
            window_size: 1,
            get_changes: true,
            filter_start: Utc::now() - Duration::weeks(52),
            body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
        };
        let xml = perform_sync(&PerformSyncParams {
            state: state.clone(),
            owner: "user@example.com",
            collection_id: "calendar",
            state_collection_id: "calendar",
            incoming_sync_key: "key-1",
            content_class: "Calendar",
            opts,
            username: "user@example.com",
            password: "pw",
            client_mutation_responses: "",
            identity_cache: None,
        })
        .await
        .expect("perform_sync");

        assert!(
            xml.contains("<MoreAvailable/>"),
            "a clipped window must signal MoreAvailable:\n{xml}"
        );
        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert_eq!(
            token.as_deref(),
            Some("s0"),
            "a clipped window must keep the old token so the next delta re-derives the set"
        );
    }

    /// A prime whose query reports more events than it returned (a truncated
    /// snapshot) must NOT tombstone stored events that are absent from it.
    #[tokio::test]
    async fn calendar_truncated_prime_does_not_tombstone() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![stub_event("e2", "uid-e2", "Event Two")],
            "q",
            "get-s",
            None,
        )
        .await;
        // The server says there are more events than the page carries.
        stub.query_total.store(50, Ordering::SeqCst);
        let state = calendar_sync_state(&stub.base).await;
        // A stored event absent from the (truncated) page.
        state
            .storage
            .upsert_item_map(
                "user@example.com",
                "jmap://calendar/acct/e1",
                "jmap://calendar/acct/e1",
                "sid-e1",
                "uid-e1",
                "old-etag",
            )
            .await
            .unwrap();

        run_calendar_sync(&state, "0").await;

        let stored = state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap();
        let ids: Vec<&str> = stored.iter().map(|r| r.server_id.as_str()).collect();
        assert!(
            ids.contains(&"sid-e1"),
            "a truncated prime must not delete the event it did not return: {ids:?}"
        );
    }

    /// `query_all_calendar_events` must page `CalendarEvent/query` by
    /// `position` until every id in `total` has been seen, so a backend that
    /// caps query page size never silently truncates the prime snapshot.
    #[tokio::test]
    async fn calendar_prime_pages_query_by_position() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![
                stub_event("e1", "uid-e1", "Event One"),
                stub_event("e2", "uid-e2", "Event Two"),
                stub_event("e3", "uid-e3", "Event Three"),
                stub_event("e4", "uid-e4", "Event Four"),
            ],
            "query-7",
            "get-9",
            None,
        )
        .await;
        stub.honour_position.store(true, Ordering::SeqCst);
        let state = calendar_sync_state(&stub.base).await;
        let xml = run_calendar_sync(&state, "0").await;

        let adds = xml.matches("<Add><ServerId>").count();
        assert_eq!(
            adds, 4,
            "all 4 events must be delivered across query pages:\n{xml}"
        );
        let recorded = stub.recorded.lock().unwrap().clone();
        let mut positions = Vec::new();
        for body in &recorded {
            let calls = body
                .get("methodCalls")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            for call in calls.iter() {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                if name == "CalendarEvent/query"
                    && let Some(position) = call
                        .get(1)
                        .and_then(|a| a.get("position"))
                        .and_then(|v| v.as_u64())
                {
                    positions.push(position);
                }
            }
        }
        assert!(
            !positions.is_empty(),
            "the client must page the query by position: {recorded:?}"
        );
        assert_eq!(
            positions[0], 0,
            "the first query page starts at position 0: {recorded:?}"
        );
    }

    /// A snapshot walk whose `queryState` changes between pages describes a
    /// result set that moved while it was read. Persisting its `state` would
    /// make the next delta skip whatever arrived mid-walk, so the walk is
    /// restarted and, after a bounded number of attempts, failed so the caller
    /// falls back to CalDAV.
    #[tokio::test]
    async fn calendar_snapshot_rejects_query_state_drift() {
        // More than one page (PRIME_QUERY_PAGE_SIZE = 100) so the walk pages.
        let events: Vec<Value> = (0..150)
            .map(|n| stub_event(&format!("e{n}"), &format!("uid-e{n}"), "Event"))
            .collect();
        let stub = spawn_calendar_stub(vec![], events, "query-7", "get-9", None).await;
        stub.honour_position.store(true, Ordering::SeqCst);
        stub.query_state_drift.store(true, Ordering::SeqCst);
        let client = crate::jmap::JmapClient::new(&stub.base).unwrap();
        let pw = secrecy::SecretString::from("pw");
        let err = query_all_calendar_events(
            &client,
            "acct",
            None,
            "2026-01-01T00:00:00Z",
            "2027-01-01T00:00:00Z",
            "u",
            &pw,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("drifted"), "{err:?}");
    }

    /// A `CalendarEvent/changes` drain that stops at its cap with
    /// `hasMoreChanges` set must signal `<MoreAvailable/>` even when the
    /// accumulated changes fit the EAS window, and the INTERMEDIATE state
    /// must be stored so the next delta resumes from `newState` rather
    /// than re-delivering the same pages forever.
    #[tokio::test]
    async fn calendar_drain_cap_signals_more_available_and_keeps_intermediate_state() {
        let page1 = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": true,
            "created": ["e1"], "updated": [], "destroyed": []
        });
        let page2 = json!({
            "accountId": "acct", "oldState": "s1", "newState": "s2",
            "hasMoreChanges": true,
            "created": ["e2"], "updated": [], "destroyed": []
        });
        let stub = spawn_calendar_stub(
            vec![page1, page2],
            vec![
                stub_event("e1", "uid-e1", "Event One"),
                stub_event("e2", "uid-e2", "Event Two"),
            ],
            "query-7",
            "get-9",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;
        state
            .storage
            .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
            .await
            .unwrap();
        let xml = run_calendar_sync(&state, "key-1").await;

        assert!(
            xml.contains("<MoreAvailable/>"),
            "a capped drain must signal MoreAvailable:\n{xml}"
        );
        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert_eq!(
            token.as_deref(),
            Some("s2"),
            "the intermediate newState from the capped drain must be persisted: {token:?}"
        );
    }

    /// A clipped PRIME window (MoreAvailable) must store a **per-prime**
    /// cursor (`prime-cursor:<delivered-href>`) instead of a provider token,
    /// and the follow-up Sync must make forward progress: it re-primes from
    /// the cursor and force-delivers the remainder even when the shared
    /// `item_map` already holds a matching etag (another device's completed
    /// prime may have populated the map with events this device never saw).
    /// Only the fully-delivered window stores the provider get-state token.
    #[tokio::test]
    async fn calendar_clipped_prime_reprimes_and_progresses() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![
                stub_event("e1", "uid-e1", "Event One"),
                stub_event("e2", "uid-e2", "Event Two"),
            ],
            "query-7",
            "get-9",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;

        let make_opts = || SyncOptions {
            window_size: 1,
            get_changes: true,
            filter_start: Utc::now() - Duration::weeks(52),
            body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
        };

        // First Sync: window clips after one event.
        let first = perform_sync(&PerformSyncParams {
            state: state.clone(),
            owner: "user@example.com",
            collection_id: "calendar",
            state_collection_id: "calendar",
            incoming_sync_key: "0",
            content_class: "Calendar",
            opts: make_opts(),
            username: "user@example.com",
            password: "pw",
            client_mutation_responses: "",
            identity_cache: None,
        })
        .await
        .expect("perform_sync");
        assert!(
            first.contains("<MoreAvailable/>"),
            "a clipped prime must signal MoreAvailable:\n{first}"
        );
        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert!(
            token
                .as_deref()
                .is_some_and(|t| t.starts_with("prime-cursor:")),
            "a clipped prime must store a prime cursor, not a provider token: {token:?}"
        );
        let first_key = first
            .split("<SyncKey>")
            .nth(1)
            .and_then(|s| s.split("</SyncKey>").next())
            .expect("SyncKey in response")
            .to_string();
        assert_eq!(
            state
                .storage
                .list_ews_items("user@example.com", 16, 0)
                .await
                .unwrap()
                .len(),
            1,
            "only the delivered window is stored"
        );

        // Simulate a second device completing its own prime: delete this
        // device's item_map row so a re-prime that relied on etag filtering
        // would refill from empty — but the cursor continuation must
        // force-deliver the remainder regardless of item_map state.
        let stored_before = state
            .storage
            .list_ews_items("user@example.com", 16, 0)
            .await
            .unwrap();
        let stored_server_id = stored_before[0].server_id.clone();
        state
            .storage
            .delete_item_by_server_id("user@example.com", &stored_server_id)
            .await
            .unwrap();
        assert_eq!(
            state
                .storage
                .list_ews_items("user@example.com", 16, 0)
                .await
                .unwrap()
                .len(),
            0,
            "item_map wiped to force the etag-filter would have nothing to match"
        );

        // Follow-up Sync resumes the prime from the cursor and delivers the
        // remaining event.
        let second = perform_sync(&PerformSyncParams {
            state: state.clone(),
            owner: "user@example.com",
            collection_id: "calendar",
            state_collection_id: "calendar",
            incoming_sync_key: &first_key,
            content_class: "Calendar",
            opts: make_opts(),
            username: "user@example.com",
            password: "pw",
            client_mutation_responses: "",
            identity_cache: None,
        })
        .await
        .expect("perform_sync");
        assert!(
            !second.contains("<MoreAvailable/>"),
            "the second window completes the set:\n{second}"
        );
        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert_eq!(
            token.as_deref(),
            Some("get-9"),
            "the completed prime stores the get state"
        );
        assert_eq!(
            state
                .storage
                .list_ews_items("user@example.com", 16, 0)
                .await
                .unwrap()
                .len(),
            1,
            "only the forced remainder event is stored after the cursor continuation"
        );
    }

    /// A SyncKey 0 re-prime must DISCARD any `prime-cursor:` token left by an
    /// earlier clipped prime: the client was told to forget everything, so the
    /// restarted stream must deliver the complete snapshot from the head — not
    /// skip every href at/before the stale cursor. Otherwise the head events
    /// would never be re-delivered on the fresh prime.
    #[tokio::test]
    async fn calendar_synckey_zero_discards_stale_prime_cursor() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![
                stub_event("e1", "uid-e1", "Event One"),
                stub_event("e2", "uid-e2", "Event Two"),
            ],
            "query-7",
            "get-9",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;

        // A prior clipped prime left a `prime-cursor:` token. The stub's event
        // hrefs sort BELOW this sentinel, so if the stale cursor survived the
        // re-prime, EVERY event would be skipped as "already delivered".
        state
            .storage
            .set_sync_key(
                "user@example.com",
                "calendar",
                "prior-key",
                Some("prime-cursor:zzzz"),
            )
            .await
            .unwrap();

        let xml = perform_sync(&PerformSyncParams {
            state: state.clone(),
            owner: "user@example.com",
            collection_id: "calendar",
            state_collection_id: "calendar",
            incoming_sync_key: "0",
            content_class: "Calendar",
            opts: SyncOptions {
                window_size: 100,
                get_changes: true,
                filter_start: Utc::now() - Duration::weeks(52),
                body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
            },
            username: "user@example.com",
            password: "pw",
            client_mutation_responses: "",
            identity_cache: None,
        })
        .await
        .expect("perform_sync");

        assert!(
            xml.contains("uid-e1") && xml.contains("uid-e2"),
            "a SyncKey 0 re-prime must deliver the WHOLE snapshot, not skip past \
             the stale prime cursor:\n{xml}"
        );
    }

    /// An incomplete prime snapshot must store NO token, so the next Sync
    /// re-primes from the full snapshot rather than attempting a delta.
    #[tokio::test]
    async fn calendar_incomplete_prime_stores_no_token() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![stub_event("e2", "uid-e2", "Event Two")],
            "q",
            "get-s",
            None,
        )
        .await;
        stub.query_total.store(50, Ordering::SeqCst);
        let state = calendar_sync_state(&stub.base).await;

        let xml = run_calendar_sync(&state, "0").await;
        assert!(
            !xml.contains("<MoreAvailable/>"),
            "an unclipped incomplete prime must not signal MoreAvailable:\n{xml}"
        );
        let (_, token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert!(
            token.is_none(),
            "an incomplete snapshot must store no delta token: {token:?}"
        );
    }

    /// A destroyed item whose `<Delete>` was clipped away must be RETAINED
    /// in `item_map` so the held-token retry re-queues its delete, and the
    /// row must be removed only once the `<Delete>` is actually emitted.
    #[tokio::test]
    async fn calendar_clipped_destroy_retains_row_until_delete_emitted() {
        let page = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": ["e1"], "updated": [], "destroyed": ["e9"]
        });
        let stub = spawn_calendar_stub(
            vec![page],
            vec![stub_event("e1", "uid-e1", "Event One")],
            "q",
            "get-s",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;
        let href_e9 = "jmap://calendar/acct/e9";
        let sid_e9 = generate_server_id(state.cfg.hmac_secret(), href_e9);
        state
            .storage
            .upsert_item_map(
                "user@example.com",
                href_e9,
                href_e9,
                &sid_e9,
                "uid-e9",
                "old-etag",
            )
            .await
            .unwrap();
        state
            .storage
            .set_sync_key("user@example.com", "calendar", "key-1", Some("s0"))
            .await
            .unwrap();

        let make_opts = || SyncOptions {
            window_size: 1,
            get_changes: true,
            filter_start: Utc::now() - Duration::weeks(52),
            body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
        };
        let run = |key: String| {
            let state = state.clone();
            async move {
                perform_sync(&PerformSyncParams {
                    state,
                    owner: "user@example.com",
                    collection_id: "calendar",
                    state_collection_id: "calendar",
                    incoming_sync_key: &key,
                    content_class: "Calendar",
                    opts: make_opts(),
                    username: "user@example.com",
                    password: "pw",
                    client_mutation_responses: "",
                    identity_cache: None,
                })
                .await
                .expect("perform_sync")
            }
        };

        // Window of 1: the Add fills the window, so the Delete is clipped.
        let first = run("key-1".to_string()).await;
        assert!(
            first.contains("<MoreAvailable/>"),
            "the clipped delete must signal MoreAvailable:\n{first}"
        );
        assert!(
            !first.contains("<Delete>"),
            "the delete must not be emitted in the clipped window:\n{first}"
        );
        assert!(
            state
                .storage
                .list_ews_items("user@example.com", 16, 0)
                .await
                .unwrap()
                .iter()
                .any(|r| r.server_id == sid_e9),
            "the destroyed row must be RETAINED until its Delete is emitted"
        );
        let (_, first_token) = state
            .storage
            .get_sync_key("user@example.com", "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        assert_eq!(
            first_token.as_deref(),
            Some("s0"),
            "a clipped delta must keep the old token"
        );
        let first_key = first
            .split("<SyncKey>")
            .nth(1)
            .and_then(|s| s.split("</SyncKey>").next())
            .expect("SyncKey in response")
            .to_string();

        // Retry with the held token: the retained row is re-queued and the
        // Delete is now emitted (e1 is unchanged, so it is filtered out).
        let second = run(first_key).await;
        assert!(
            second.contains("<Delete>"),
            "the retry must emit the Delete:\n{second}"
        );
        assert!(
            second.contains(&sid_e9),
            "the emitted Delete must name the destroyed event:\n{second}"
        );
        assert!(
            !state
                .storage
                .list_ews_items("user@example.com", 16, 0)
                .await
                .unwrap()
                .iter()
                .any(|r| r.server_id == sid_e9),
            "the row must be removed after its Delete is emitted"
        );
    }

    /// A client Add into a user-created calendar-family folder must land in
    /// THAT folder's CalDAV collection, resolved from the folder's stored
    /// href. The mutation path receives the device-scoped CollectionId
    /// (`{visible}::{device}`), so the href lookup must strip that suffix.
    #[tokio::test]
    async fn calendar_add_scopes_put_to_the_folders_own_collection() {
        let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
            .await
            .with_calendars(vec![json!({
                "id": "cal-side",
                "name": "Side Project",
                "href": "/dav/cal/user@example.com/Side%20Project/"
            })]);
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        let folder_href = "/dav/cal/user@example.com/Side%20Project/";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: folder_href,
                    parent_id: "0",
                    display_name: "Side Project",
                    folder_type: 13,
                    backend_kind: "caldav",
                    backend_id: folder_href,
                },
                "folder-add",
            )
            .await
            .unwrap();

        let xml = "<Sync><Collections><Collection><Class>Calendar</Class>\
<CollectionId>/dav/cal/user@example.com/Side%20Project/</CollectionId>\
<Add><ClientId>c1</ClientId><ApplicationData>\
<Calendar:Subject>Scoped</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
</ApplicationData></Add></Collection></Collections></Sync>";
        let results = apply_client_sync_mutations(
            state.clone(),
            owner,
            &crate::eas::scoped_collection_id(folder_href, "dev1"),
            owner,
            "pw",
            xml,
        )
        .await
        .expect("mutations apply");
        assert!(
            matches!(
                results.as_slice(),
                [ClientMutationResult::Add { status: "1", .. }]
            ),
            "the Add must succeed: {results:?}"
        );
        let puts: Vec<String> = stub
            .dav_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "PUT")
            .map(|(_, p)| p.clone())
            .collect();
        assert!(
            puts.iter().any(|p| p.contains("Side%20Project")),
            "the PUT must target the folder's own collection, got {puts:?}"
        );
    }
    /// Regression test for the fail-closed `?` on the folder lookup in
    /// `apply_client_sync_mutations`: when the `folder_map` read itself fails,
    /// the mutation must NOT fall back to the default calendar — an Add would
    /// otherwise be written to a collection the folder does not own. The
    /// lookup error propagates so the caller answers a retryable Status 6 and
    /// no PUT reaches the CalDAV stub.
    #[tokio::test]
    async fn calendar_add_fails_closed_when_folder_lookup_fails() {
        let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
            .await
            .with_calendars(vec![json!({
                "id": "cal-default",
                "name": "Calendar",
                "href": "/dav/cal/user@example.com/Calendar/"
            })]);
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        let folder_href = "/dav/cal/user@example.com/Side%20Project/";

        // Poison the folder_map read so `collection_folder_href` errors.
        sqlx::query("DROP TABLE folder_map")
            .execute(state.storage.pool())
            .await
            .unwrap();

        let xml = "<Sync><Collections><Collection><Class>Calendar</Class>\
<CollectionId>/dav/cal/user@example.com/Side%20Project/</CollectionId>\
<Add><ClientId>c1</ClientId><ApplicationData>\
<Calendar:Subject>Scoped</Calendar:Subject>\
<Calendar:StartTime>2026-01-05T09:00:00Z</Calendar:StartTime>\
<Calendar:EndTime>2026-01-05T10:00:00Z</Calendar:EndTime>\
</ApplicationData></Add></Collection></Collections></Sync>";
        let result = apply_client_sync_mutations(
            state.clone(),
            owner,
            &crate::eas::scoped_collection_id(folder_href, "dev1"),
            owner,
            "pw",
            xml,
        )
        .await;
        assert!(
            result.is_err(),
            "a folder-lookup failure must fail the mutation closed: {result:?}"
        );
        assert!(
            stub.dav_calls
                .lock()
                .unwrap()
                .iter()
                .all(|(m, _)| m != "PUT"),
            "no Add may reach a calendar when the folder cannot be resolved"
        );
    }

    /// A user-created calendar-family folder must sync ONLY its own calendar:
    /// the prime resolves the folder's CalDAV href to its JMAP calendar id and
    /// scopes the query to it, so events from other calendars never reach the
    /// folder.
    #[tokio::test]
    async fn calendar_scoped_folder_prime_only_delivers_its_own_calendar() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![
                scoped_event("e-mine", "uid-mine", "Mine", "cal-side"),
                scoped_event("e-other", "uid-other", "Other", "cal-default"),
            ],
            "query-s",
            "get-s",
            None,
        )
        .await
        .with_calendars(vec![json!({
            "id": "cal-side",
            "name": "Side Project",
            "href": "/dav/cal/user@example.com/Side%20Project/"
        })]);
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        let folder_href = "/dav/cal/user@example.com/Side%20Project/";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: folder_href,
                    parent_id: "0",
                    display_name: "Side Project",
                    folder_type: 13,
                    backend_kind: "caldav",
                    backend_id: folder_href,
                },
                "folder-add",
            )
            .await
            .unwrap();

        let xml =
            run_calendar_sync_for(&state, folder_href, &format!("{folder_href}::dev1"), "0").await;
        assert!(
            xml.contains("uid-mine"),
            "the folder's own event must be delivered:\n{xml}"
        );
        // The isolation boundary must hold end-to-end: the stub resolves the
        // `#ids` back-reference to the scoped `CalendarEvent/query` result, so a
        // scoping regression between query construction and response rendering
        // would leak the other calendar's event into the response.
        assert!(
            !xml.contains("uid-other"),
            "another calendar's event must NOT be delivered:\n{xml}"
        );

        // The scoped prime must issue its `CalendarEvent/query` with
        // `filter.inCalendarIds` naming ONLY the folder's own calendar, so a
        // real backend never returns another calendar's events.
        let scoped = stub.recorded.lock().unwrap().iter().any(|body| {
            body.get("methodCalls")
                .and_then(|c| c.as_array())
                .map(|calls| {
                    calls.iter().any(|c| {
                        c.get(0).and_then(|v| v.as_str()) == Some("CalendarEvent/query")
                            && c.get(1)
                                .and_then(|a| a.get("filter"))
                                .and_then(|f| f.get("inCalendarIds"))
                                .and_then(|v| v.as_array())
                                .map(|ids| ids.iter().any(|i| i.as_str() == Some("cal-side")))
                                .unwrap_or(false)
                    })
                })
                .unwrap_or(false)
        });
        assert!(
            scoped,
            "the folder's prime must scope the query to its own calendar id"
        );
    }

    /// Finding E: `CalendarEvent/changes` is ACCOUNT-wide, so a destroyed id in
    /// a scoped (custom-calendar) folder may belong to a DIFFERENT calendar.
    /// Because `item_map` is owner-global (no collection column), tombstoning
    /// such an id would emit a `<Delete>` in this folder for an event the
    /// client never held AND remove the shared row before the event's own
    /// collection could deliver its Delete. A scoped folder must not infer
    /// deletions from the account feed.
    #[tokio::test]
    async fn scoped_calendar_delta_does_not_tombstone_foreign_destroyed_event() {
        let folder_href = "/dav/cal/user@example.com/Side%20Project/";
        let stub = spawn_calendar_stub(
            vec![json!({
                "accountId": "acct", "oldState": "s0", "newState": "s1",
                "hasMoreChanges": false,
                "created": [], "updated": [], "destroyed": ["e-other"]
            })],
            // The destroyed event is still fetchable in this stub (the destroy
            // and the get race on a real backend); the folder must not care.
            vec![scoped_event("e-other", "uid-other", "Other", "cal-default")],
            "query-s",
            "get-s",
            None,
        )
        .await
        .with_calendars(vec![json!({
            "id": "cal-side",
            "name": "Side Project",
            "href": folder_href
        })]);
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: folder_href,
                    parent_id: "0",
                    display_name: "Side Project",
                    folder_type: 13,
                    backend_kind: "caldav",
                    backend_id: folder_href,
                },
                "folder-add",
            )
            .await
            .unwrap();

        // A stored event that lives in ANOTHER calendar, mirrored in the shared
        // item_map.
        let foreign_href = "jmap://calendar/acct/e-other";
        let foreign_server_id = generate_server_id(state.cfg.hmac_secret(), foreign_href);
        state
            .storage
            .upsert_item_map(
                owner,
                foreign_href,
                foreign_href,
                &foreign_server_id,
                "uid-other",
                "etag",
            )
            .await
            .unwrap();

        let state_collection_id = format!("{folder_href}::dev1");
        state
            .storage
            .set_sync_key(owner, &state_collection_id, "key-1", Some("s0"))
            .await
            .unwrap();
        // Prime an empty custom-calendar stream so the guard at sync.rs:2278
        // does not short-circuit this test with Status 3 before reaching the
        // deletion sweep.
        state
            .storage
            .set_calendar_stream_init(owner, &state_collection_id)
            .await
            .unwrap();

        let xml = run_calendar_sync_for(&state, folder_href, &state_collection_id, "key-1").await;
        assert!(
            !xml.contains("<Delete>"),
            "a scoped folder must not delete an event from another calendar:\n{xml}"
        );
        assert!(
            state
                .storage
                .get_ews_item_by_server_id(owner, &foreign_server_id)
                .await
                .unwrap()
                .is_some(),
            "the shared item_map row of the foreign calendar's event must survive"
        );
        assert!(
            state
                .storage
                .list_deleted_since(owner, 0)
                .await
                .unwrap()
                .is_empty(),
            "no tombstone may be recorded for a foreign calendar's destroyed id"
        );
    }

    /// A scoped (custom-calendar) folder MUST deliver the deletion of an event
    /// IT previously delivered: the `CalendarEvent/changes` feed is account-wide,
    /// and the event's own calendar reported it destroyed, so the scoped folder
    /// that holds it must emit `<Delete>` (using its own delivery ledger to
    /// identify the event as its own) rather than leave it on the client until a
    /// re-prime.
    #[tokio::test]
    async fn scoped_calendar_delta_delivers_own_destroyed_event() {
        let folder_href = "/dav/cal/user@example.com/Side%20Project/";
        let stub = spawn_calendar_stub(
            vec![json!({
                "accountId": "acct", "oldState": "s0", "newState": "s1",
                "hasMoreChanges": false,
                "created": [], "updated": [], "destroyed": ["e-mine"]
            })],
            vec![],
            "query-s",
            "get-s",
            None,
        )
        .await
        .with_calendars(vec![json!({
            "id": "cal-side",
            "name": "Side Project",
            "href": folder_href
        })]);
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: folder_href,
                    parent_id: "0",
                    display_name: "Side Project",
                    folder_type: 13,
                    backend_kind: "caldav",
                    backend_id: folder_href,
                },
                "folder-add",
            )
            .await
            .unwrap();

        let mine_href = "jmap://calendar/acct/e-mine";
        let mine_server_id = generate_server_id(state.cfg.hmac_secret(), mine_href);
        state
            .storage
            .upsert_item_map(
                owner,
                mine_href,
                mine_href,
                &mine_server_id,
                "uid-mine",
                "etag",
            )
            .await
            .unwrap();
        let state_collection_id = format!("{folder_href}::dev1");
        // This scope DELIVERED the event earlier (its ledger row exists).
        state
            .storage
            .upsert_calendar_delivery(owner, &state_collection_id, &mine_server_id, "etag")
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, &state_collection_id, "key-1", Some("s0"))
            .await
            .unwrap();
        // The scope was initialized before the ledger was introduced.
        state
            .storage
            .set_calendar_stream_init(owner, &state_collection_id)
            .await
            .unwrap();

        let xml = run_calendar_sync_for(&state, folder_href, &state_collection_id, "key-1").await;
        assert!(
            xml.contains(&format!(
                "<Delete><ServerId>{mine_server_id}</ServerId></Delete>"
            )),
            "a scoped folder must delete an event it delivered:\n{xml}"
        );
        assert!(
            state
                .storage
                .get_ews_item_by_server_id(owner, &mine_server_id)
                .await
                .unwrap()
                .is_none(),
            "the delivered deletion's item_map row must be removed"
        );
    }

    /// A scoped folder's PRIME is a snapshot of ONE calendar, not the account.
    /// The full-snapshot tombstone sweep must not treat another calendar's
    /// stored event (owner-global `item_map`) as deleted just because this
    /// calendar's snapshot omits it.
    #[tokio::test]
    async fn scoped_calendar_prime_does_not_tombstone_foreign_event() {
        let folder_href = "/dav/cal/user@example.com/Side%20Project/";
        let stub = spawn_calendar_stub(
            vec![],
            vec![scoped_event("e-mine", "uid-mine", "Mine", "cal-side")],
            "query-s",
            "get-s",
            None,
        )
        .await
        .with_calendars(vec![json!({
            "id": "cal-side",
            "name": "Side Project",
            "href": folder_href
        })]);
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: folder_href,
                    parent_id: "0",
                    display_name: "Side Project",
                    folder_type: 13,
                    backend_kind: "caldav",
                    backend_id: folder_href,
                },
                "folder-add",
            )
            .await
            .unwrap();
        let foreign_href = "jmap://calendar/acct/e-other";
        let foreign_server_id = generate_server_id(state.cfg.hmac_secret(), foreign_href);
        state
            .storage
            .upsert_item_map(
                owner,
                foreign_href,
                foreign_href,
                &foreign_server_id,
                "uid-other",
                "etag",
            )
            .await
            .unwrap();

        let state_collection_id = format!("{folder_href}::dev1");
        let xml = run_calendar_sync_for(&state, folder_href, &state_collection_id, "0").await;
        assert!(xml.contains("uid-mine"), "own event delivered:\n{xml}");
        assert!(
            !xml.contains("<Delete>"),
            "a scoped prime must not delete another calendar's event:\n{xml}"
        );
        assert!(
            state
                .storage
                .get_ews_item_by_server_id(owner, &foreign_server_id)
                .await
                .unwrap()
                .is_some(),
            "the foreign calendar's item_map row must survive the scoped prime"
        );
        assert!(
            state
                .storage
                .list_deleted_since(owner, 0)
                .await
                .unwrap()
                .is_empty(),
            "no tombstone may be recorded for a foreign calendar's event"
        );
    }

    /// A fresh prime (SyncKey 0) on ONE device+collection scope must emit
    /// `<Add>` for every event it delivers, even when the owner-global
    /// `item_map` already holds the row from another device's completed prime
    /// of the SAME calendar. The old decision read the shared `item_map`, so the
    /// second device's prime emitted `<Change>` for an item it never held — the
    /// client then ignored/garbled the calendar. Regression for the per-scope
    /// delivery ledger (`calendar_delivery_map`).
    #[tokio::test]
    async fn scoped_prime_emits_add_when_another_device_already_stored_event() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![stub_event("e1", "uid-e1", "Shared")],
            "query-s",
            "get-s",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;

        // Device A primes the default calendar; its row lands in the shared
        // `item_map`.
        let a = run_calendar_sync_for(&state, "1", "1::devA", "0").await;
        assert!(a.contains("<Add>"), "device A prime must Add:\n{a}");

        // Device B primes the SAME calendar on a fresh stream: it never
        // delivered this event, so it must be an `<Add>` for device B.
        let b = run_calendar_sync_for(&state, "1", "1::devB", "0").await;
        assert!(
            b.contains("<Add>") && !b.contains("<Change>"),
            "a fresh prime must emit Add (not Change) even when another device \
             already stored the event:\n{b}"
        );
    }

    /// The SAME event written through CalDAV and later read through JMAP must
    /// resolve to ONE ServerId. A client Add keys the delivery ledger on the
    /// CalDAV-href ServerId; a later JMAP delta derives
    /// `generate_server_id("jmap://calendar/...")`. Without a canonical identity
    /// the ledger lookup misses and the delta re-emits a duplicate `<Add>`.
    #[tokio::test]
    async fn caldav_created_event_is_not_re_added_by_jmap_delta() {
        let stub = spawn_calendar_stub(
            vec![json!({
                "accountId": "acct", "oldState": "s0", "newState": "s1",
                "hasMoreChanges": false,
                "created": ["e1"], "updated": [], "destroyed": []
            })],
            vec![stub_event("e1", "uid-e1", "Shared")],
            "query-s",
            "get-s",
            None,
        )
        .await;
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        let scope = "1::devA";

        // Simulate a client Add: the delivery ledger and item_map carry the
        // CalDAV-href-derived ServerId, and the scope already holds a SyncKey.
        let caldav_href = "/dav/cal/user@example.com/Default/e1.ics";
        let caldav_server_id = generate_server_id(state.cfg.hmac_secret(), caldav_href);
        state
            .storage
            .upsert_item_map(
                owner,
                caldav_href,
                caldav_href,
                &caldav_server_id,
                "uid-e1",
                "etag",
            )
            .await
            .unwrap();
        state
            .storage
            .upsert_calendar_delivery(owner, scope, &caldav_server_id, "etag")
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, scope, "key-1", Some("s0"))
            .await
            .unwrap();

        // A JMAP delta of the same scope reads the event under its jmap:// href;
        // the canonical identity must resolve it to the SAME ServerId, so it is
        // delivered as `<Change>` (the scope already holds it), never a second
        // `<Add>`.
        let xml = run_calendar_sync_for(&state, "1", scope, "key-1").await;
        assert!(
            xml.contains(&caldav_server_id),
            "the JMAP delta must reuse the stored ServerId:\n{xml}"
        );
        assert!(
            !xml.contains("<Add>"),
            "an event already delivered under its CalDAV identity must not be \
             re-added:\n{xml}"
        );
        assert!(
            xml.contains("<Change>"),
            "the event must be delivered as a Change:\n{xml}"
        );
    }

    /// A deletion confirmed by ONE scope must still be delivered to ANOTHER
    /// scope that holds the same event. The confirming scope removes the shared
    /// `item_map` row when it emits the `<Delete>`, so the second scope's sweep
    /// (which otherwise iterates `item_map`) would never enumerate the id — and
    /// the tombstone sits at or below the second scope's captured journal head,
    /// so the tombstone feed cannot recover it either. The second scope would
    /// keep the deleted event indefinitely. The sweep must therefore also
    /// consider THIS scope's delivery ledger, where the id is a confirmed
    /// deletion once its `item_map` row is gone.
    #[tokio::test]
    async fn deletion_confirmed_by_one_scope_is_delivered_to_another() {
        let stub = spawn_calendar_stub(
            vec![],
            vec![stub_event("e1", "uid-e1", "Shared")],
            "query-s",
            "get-s",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;

        // Both devices prime the SAME calendar, so both hold e1 in their ledgers
        // and e1 lives in the shared `item_map`.
        let a = run_calendar_sync_for(&state, "1", "1::devA", "0").await;
        assert!(
            a.contains("<Add>") && a.contains("uid-e1"),
            "device A prime:\n{a}"
        );
        let b = run_calendar_sync_for(&state, "1", "1::devB", "0").await;
        assert!(
            b.contains("<Add>") && b.contains("uid-e1"),
            "device B prime:\n{b}"
        );

        // The event is deleted on the backend: the calendar feed now reports it
        // destroyed, and it is gone from the snapshot.
        *stub.events.lock().unwrap() = vec![];
        let deleted_page = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": [], "updated": [], "destroyed": ["e1"]
        });
        *stub.changes_pages.lock().unwrap() = vec![deleted_page];

        // Device A's delta confirms the deletion: it emits the Delete and removes
        // the shared `item_map` row.
        let a_key = sync_key_of(&a);
        let a_delta = run_calendar_sync_for(&state, "1", "1::devA", &a_key).await;
        assert!(
            a_delta.contains("<Delete>"),
            "device A must emit the Delete for the confirmed deletion:\n{a_delta}"
        );

        // Device B has NOT synced since. Its own ledger still holds e1, but the
        // shared `item_map` row is gone, so its next delta must STILL emit the
        // Delete (the tombstone is already behind its journal head).
        let b_key = sync_key_of(&b);
        let b_delta = run_calendar_sync_for(&state, "1", "1::devB", &b_key).await;
        assert!(
            b_delta.contains("<Delete>") && !b_delta.contains("<Add>"),
            "device B must receive the deletion another scope confirmed:\n{b_delta}"
        );
    }

    /// The CalDAV fallback (`prefer_jmap_calendar=false`) queries EXACTLY ONE
    /// collection (the first calendar for the unscoped default folder). Its
    /// empty snapshot must NOT be treated as an account-wide deletion: a stored
    /// event that belongs to ANOTHER calendar (a different collection the
    /// fallback never queried) must survive, and no tombstone may be recorded
    /// for it. Regression for the owner-global `item_map` deletion authority.
    #[tokio::test]
    async fn caldav_default_fallback_does_not_delete_other_calendars_events() {
        let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
            .await
            .with_calendars(vec![
                json!({"id": "cal-default", "name": "Default", "href": "/dav/cal/user@example.com/Default/"}),
                json!({"id": "cal-side", "name": "Side", "href": "/dav/cal/user@example.com/Side/"}),
            ]);
        let state = caldav_only_calendar_state(&stub.base).await;
        let owner = "user@example.com";

        // A stored event that lives in the OTHER calendar (never queried by the
        // default-calendar fallback), mirrored in the shared `item_map`.
        let foreign_href = "jmap://calendar/acct/e-other";
        let foreign_server_id = generate_server_id(state.cfg.hmac_secret(), foreign_href);
        state
            .storage
            .upsert_item_map(
                owner,
                foreign_href,
                foreign_href,
                &foreign_server_id,
                "uid-other",
                "etag",
            )
            .await
            .unwrap();

        // A non-prime Sync takes the delta path but still runs the deletion
        // sweep; the fallback snapshot is empty.
        state
            .storage
            .set_sync_key(owner, "calendar", "key-1", Some("s0"))
            .await
            .unwrap();
        let xml = run_calendar_sync(&state, "key-1").await;
        assert!(
            !xml.contains("<Delete>"),
            "a single-calendar fallback snapshot must not delete another calendar's event:\n{xml}"
        );
        assert!(
            state
                .storage
                .get_ews_item_by_server_id(owner, &foreign_server_id)
                .await
                .unwrap()
                .is_some(),
            "the foreign calendar's shared item_map row must survive"
        );
        assert!(
            state
                .storage
                .list_deleted_since(owner, 0)
                .await
                .unwrap()
                .is_empty(),
            "no tombstone may be recorded for a foreign calendar's event"
        );
    }

    /// The fallback snapshot REPORT is time-filtered, so an event older than the
    /// window is merely omitted from it. Only the collection's UNBOUNDED etag
    /// inventory proves a deletion: an old event the inventory still lists must
    /// survive, the same event must be deleted once the inventory omits it, and
    /// a failed inventory must delete nothing.
    #[tokio::test]
    async fn caldav_fallback_deletion_uses_the_unbounded_inventory() {
        const HREF: &str = "/cal/user@example.com/cal-default/old.ics";
        fn multistatus(calendar_data: Option<&str>, hrefs: &[&str]) -> String {
            let mut body = String::from(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">",
            );
            if let Some(data) = calendar_data {
                let _ = write!(
                    body,
                    "<D:response><D:href>{HREF}</D:href><D:propstat><D:prop><D:getetag>\"e1\"</D:getetag><C:calendar-data>{data}</C:calendar-data></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
                );
            }
            for href in hrefs {
                let _ = write!(
                    body,
                    "<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:getetag>\"e1\"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
                );
            }
            body.push_str("</D:multistatus>");
            body
        }
        const ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nBEGIN:VEVENT\r\nUID:uid-old\r\nDTSTART:20200101T090000Z\r\nDTEND:20200101T100000Z\r\nSUMMARY:Old\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

        // REPORT #1 primes with the event; #2 is a LATER time-filtered snapshot
        // that no longer covers it; #3 is the unbounded inventory still listing
        // it; #4 (failure) is unreadable; #5 lists it again; #6/#7 omit it.
        let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None)
            .await
            .with_calendars(vec![
                json!({"id": "cal-default", "name": "Default", "href": "/dav/cal/user@example.com/Default/"}),
            ])
            .with_report_script(vec![
                (207, multistatus(Some(ICS), &[])),
                (207, multistatus(None, &[])),
            ])
            .with_inventory_script(vec![
                // The prime reads the inventory too (it has no candidates, so
                // the answer is unused).
                (207, multistatus(None, &[HREF])),
                (207, multistatus(None, &[HREF])),
                (500, String::from("boom")),
                (207, multistatus(None, &[HREF])),
                (207, multistatus(None, &[])),
            ]);
        let state = caldav_only_calendar_state(&stub.base).await;
        let owner = "user@example.com";
        let server_id = generate_server_id(state.cfg.hmac_secret(), HREF);

        let prime = run_calendar_sync(&state, "0").await;
        assert!(
            prime.contains("<Add>") && prime.contains(&server_id),
            "the prime must deliver the event:\n{prime}"
        );

        // Still in the unbounded inventory: the omission from the filtered
        // snapshot is NOT a deletion.
        let alive = run_calendar_sync(&state, &sync_key_of(&prime)).await;
        assert!(
            !alive.contains("<Delete>"),
            "an event the inventory still lists must survive:\n{alive}"
        );
        assert!(
            state
                .storage
                .get_ews_item_by_server_id(owner, &server_id)
                .await
                .unwrap()
                .is_some(),
            "the row must survive"
        );

        // A failed inventory proves nothing.
        let failed = run_calendar_sync(&state, &sync_key_of(&alive)).await;
        assert!(
            !failed.contains("<Delete>"),
            "a failed inventory must suppress the deletion:\n{failed}"
        );

        // Inventory still lists it after the failure: still alive.
        let alive2 = run_calendar_sync(&state, &sync_key_of(&failed)).await;
        assert!(
            !alive2.contains("<Delete>"),
            "the event is still alive:\n{alive2}"
        );

        // Absent from BOTH the snapshot and the inventory: deleted.
        let gone = run_calendar_sync(&state, &sync_key_of(&alive2)).await;
        assert!(
            gone.contains("<Delete>") && gone.contains(&server_id),
            "an event absent from the unbounded inventory is deleted:\n{gone}"
        );
        assert!(
            state
                .storage
                .list_deleted_since(owner, 0)
                .await
                .unwrap()
                .iter()
                .any(|sid| sid == &server_id),
            "the tombstone must be durable"
        );
    }

    /// An event created through CalDAV is delivered under its CalDAV-href
    /// ServerId; a later JMAP `CalendarEvent/changes` reports it DESTROYED by
    /// its JMAP id. The deletion sweep must resolve that JMAP id to the SAME
    /// canonical ServerId the scope delivered under (via the durable
    /// `jmap_id_alias` persisted when the JMAP delivery was committed), or the
    /// scope advances its token without delivering the `<Delete>` and the client
    /// keeps the deleted event forever.
    #[tokio::test]
    async fn jmap_destroyed_id_resolves_to_caldav_canonical_identity() {
        // First delta: the JMAP feed reports `e1` created (the event created via
        // CalDAV, read back through JMAP). Second delta: destroyed by JMAP id.
        let stub = spawn_calendar_stub(
            vec![
                json!({
                    "accountId": "acct", "oldState": "s0", "newState": "s1",
                    "hasMoreChanges": false,
                    "created": ["e1"], "updated": [], "destroyed": []
                }),
                json!({
                    "accountId": "acct", "oldState": "s1", "newState": "s2",
                    "hasMoreChanges": false,
                    "created": [], "updated": [], "destroyed": ["e1"]
                }),
            ],
            vec![stub_event("e1", "uid-e1", "Shared")],
            "query-s",
            "get-s",
            None,
        )
        .await;
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        let scope = "1::devA";

        // The event was created through CalDAV: its canonical identity is the
        // CalDAV-href-derived ServerId, held in this scope's delivery ledger and
        // the shared `item_map`.
        let caldav_href = "/dav/cal/user@example.com/Default/e1.ics";
        let caldav_server_id = generate_server_id(state.cfg.hmac_secret(), caldav_href);
        state
            .storage
            .upsert_item_map(
                owner,
                caldav_href,
                caldav_href,
                &caldav_server_id,
                "uid-e1",
                "etag",
            )
            .await
            .unwrap();
        state
            .storage
            .upsert_calendar_delivery(owner, scope, &caldav_server_id, "etag")
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, scope, "key-1", Some("s0"))
            .await
            .unwrap();

        // The JMAP delta delivers `e1` (the UID join resolves it to the CalDAV
        // canonical ServerId) and the commit persists the JMAP-id alias.
        let first = run_calendar_sync_for(&state, "1", scope, "key-1").await;
        assert!(
            first.contains(&caldav_server_id),
            "the JMAP read must reuse the CalDAV canonical ServerId:\n{first}"
        );
        let second = run_calendar_sync_for(&state, "1", scope, &sync_key_of(&first)).await;
        assert!(
            second.contains("<Delete>") && second.contains(&caldav_server_id),
            "the destroyed JMAP id must resolve to the CalDAV canonical ServerId and be Deleted:\n{second}"
        );
    }

    /// Two DISTINCT events that share an iCalendar UID (the same UID in two
    /// calendar collections, which CalDAV permits — UID uniqueness is per
    /// C10(a): the owned-href form of `resource_identity` keeps the exact
    /// comparison identity of the borrowed one — a path-only href is kept
    /// verbatim (and MOVED into the key instead of copied), an absolute
    /// `http(s)` URL is reduced to its path, and a JMAP pseudo-href stays
    /// opaque.
    #[test]
    fn resource_identity_owned_matches_the_borrowed_form() {
        for href in [
            "/dav/cal/user@example.com/Default/e1.ics",
            "https://mail.example.com/dav/cal/user@example.com/Default/e1.ics",
            "jmap://calendar/acct/e1",
            "https://host",
            "/",
        ] {
            assert_eq!(
                resource_identity_owned(href.to_string()).as_ref(),
                resource_identity(href).as_ref(),
                "owned form must agree for {href}"
            );
        }
    }

    /// C10(b): the request-scoped identity cache hands out ONE snapshot per
    /// owner until something invalidates it, and an invalidation makes the
    /// next load see rows written in the meantime — the ServerId a client
    /// already holds must never be shadowed by a stale snapshot.
    #[tokio::test]
    async fn identity_cache_reuses_one_snapshot_and_reloads_after_invalidation() {
        let state = calendar_sync_state("http://127.0.0.1:1").await;
        let owner = "user@example.com";
        let cache = SyncIdentityCache::new();

        let first = cache.get_or_load(&state, owner).await.unwrap();
        let second = cache.get_or_load(&state, owner).await.unwrap();
        assert!(
            Arc::ptr_eq(&first, &second),
            "a second collection must reuse the same snapshot"
        );

        // A mapping written after the snapshot was taken is invisible to it…
        let href = "/dav/cal/user@example.com/Default/e1.ics";
        state
            .storage
            .upsert_item_map(owner, href, href, "canonical-srv", "uid-e1", "etag")
            .await
            .unwrap();
        assert_eq!(
            cache
                .get_or_load(&state, owner)
                .await
                .unwrap()
                .for_href("secret", href),
            generate_server_id("secret", href),
            "the cached snapshot must still be the pre-write one"
        );

        // …and visible again once the writer invalidates.
        cache.invalidate();
        assert_eq!(
            cache
                .get_or_load(&state, owner)
                .await
                .unwrap()
                .for_href("secret", href),
            "canonical-srv"
        );
    }

    /// collection) must NOT be joined to one identity: an ambiguous UID is not
    /// used for the UID join, so each event keeps its href-derived ServerId.
    /// Joining them would make the delivery commit overwrite one event's mapping
    /// with the other's, and a later Change/Delete would target the wrong
    /// resource.
    #[tokio::test]
    async fn ambiguous_uid_does_not_join_distinct_calendar_resources() {
        let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None).await;
        let state = calendar_sync_state(&stub.base).await;
        let owner = "user@example.com";
        let secret = state.cfg.hmac_secret();

        // Two `item_map` rows sharing UID `shared-uid` but with DIFFERENT
        // ServerIds (two distinct calendar resources).
        let href_a = "/dav/cal/user@example.com/A/e.ics";
        let href_b = "/dav/cal/user@example.com/B/e.ics";
        let sid_a = generate_server_id(secret, href_a);
        let sid_b = generate_server_id(secret, href_b);
        for (href, sid) in [(href_a, &sid_a), (href_b, &sid_b)] {
            state
                .storage
                .upsert_item_map(owner, href, href, sid, "shared-uid", "etag")
                .await
                .unwrap();
        }

        let identity = CalendarIdentity::load(&state, owner).await.unwrap();
        // The ambiguous UID must not resolve to either stored identity.
        assert_eq!(
            identity.for_event(secret, "shared-uid", href_a),
            sid_a,
            "an ambiguous UID must fall back to the href-derived identity (A)"
        );
        assert_eq!(
            identity.for_event(secret, "shared-uid", href_b),
            sid_b,
            "an ambiguous UID must fall back to the href-derived identity (B)"
        );
    }

    /// Extract the response `SyncKey` (the LAST `<SyncKey>` in the envelope) from
    /// a rendered `Sync` response.
    fn sync_key_of(xml: &str) -> String {
        xml.rsplit("<SyncKey>")
            .next()
            .and_then(|s| s.split("</SyncKey>").next())
            .expect("SyncKey in response")
            .to_string()
    }

    /// A UID stored under a CalDAV href must NOT be joined to a fetched event
    /// that carries the SAME href KIND — a different CalDAV collection's
    /// `/B/e.ics` is a DISTINCT resource even when only `/A/e.ics` is stored
    /// (CalDAV requires UID uniqueness per collection, not per account). The UID
    /// join exists only to bridge the JMAP and CalDAV representations of one
    /// event, so it fires ONLY across backends; a same-kind match keeps its own
    /// href-derived identity (joining would collapse B's mapping onto A's, and a
    /// later Change/Delete would target the wrong resource).
    #[tokio::test]
    async fn single_mapped_uid_does_not_join_same_kind_caldav_resource() {
        let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None).await;
        let state = calendar_sync_state(&stub.base).await;
        let owner = "user@example.com";
        let secret = state.cfg.hmac_secret();

        // Only A (a CalDAV href) is stored for UID `shared-uid`.
        let href_a = "/dav/cal/user@example.com/A/e.ics";
        let href_b = "/dav/cal/user@example.com/B/e.ics";
        let sid_a = generate_server_id(secret, href_a);
        let sid_b = generate_server_id(secret, href_b);
        state
            .storage
            .upsert_item_map(owner, href_a, href_a, &sid_a, "shared-uid", "etag")
            .await
            .unwrap();

        let identity = CalendarIdentity::load(&state, owner).await.unwrap();
        // Fetching B (same kind: a real CalDAV href) must NOT reuse A's id.
        assert_eq!(
            identity.for_event(secret, "shared-uid", href_b),
            sid_b,
            "a same-kind (CalDAV↔CalDAV) UID match must not join to A"
        );
        // A cross-kind join (fetched `jmap://`) still bridges to the stored id.
        assert_eq!(
            identity.for_event(secret, "shared-uid", "jmap://calendar/acct/e1"),
            sid_a,
            "a cross-backend (CalDAV↔JMAP) UID match must still join"
        );
        // A re-fetch of the SAME href also keeps its own id (A).
        assert_eq!(identity.for_event(secret, "shared-uid", href_a), sid_a);
    }

    /// An event that belongs to TWO calendars (JMAP `calendarIds` with two
    /// entries) must be delivered as `<Add>` in each calendar's scoped folder —
    /// the second calendar's prime sees the owner-global `item_map` row from the
    /// first, but its own scope never delivered it. Regression for the per-scope
    /// delivery ledger.
    #[tokio::test]
    async fn shared_event_is_added_in_each_scoped_calendar() {
        let folder_a = "/dav/cal/user@example.com/A/";
        let folder_b = "/dav/cal/user@example.com/B/";
        let mut shared = scoped_event("e-shared", "uid-shared", "Shared", "cal-a");
        shared["calendarIds"]["cal-b"] = json!(true);
        let stub = spawn_calendar_stub(vec![], vec![shared], "query-s", "get-s", None)
            .await
            .with_calendars(vec![
                json!({"id": "cal-a", "name": "A", "href": folder_a}),
                json!({"id": "cal-b", "name": "B", "href": folder_b}),
            ]);
        let state = calendar_mutation_state(&stub.base).await;
        let owner = "user@example.com";
        for (href, name) in [(folder_a, "A"), (folder_b, "B")] {
            state
                .storage
                .upsert_folder_journaled(
                    crate::storage::FolderUpsertParams {
                        owner,
                        server_id: href,
                        parent_id: "0",
                        display_name: name,
                        folder_type: 13,
                        backend_kind: "caldav",
                        backend_id: href,
                    },
                    "folder-add",
                )
                .await
                .unwrap();
        }

        let a = run_calendar_sync_for(&state, folder_a, &format!("{folder_a}::dev1"), "0").await;
        assert!(
            a.contains("<Add>") && a.contains("uid-shared"),
            "calendar A prime must Add the shared event:\n{a}"
        );
        let b = run_calendar_sync_for(&state, folder_b, &format!("{folder_b}::dev1"), "0").await;
        assert!(
            b.contains("<Add>") && b.contains("uid-shared") && !b.contains("<Change>"),
            "calendar B prime must Add the shared event (its own scope never \
             delivered it), not Change:\n{b}"
        );
    }

    /// Upgrade/continuity: a scope that has no delivery-ledger rows yet (the
    /// ledger table is new, or was never written for this scope) treats its
    /// first DELTA's change set as new to the stream and re-delivers it as
    /// `<Add>` — including an event the client already holds (its shared
    /// `item_map` ETag matching does NOT suppress it, which is exactly what keeps
    /// a per-collection change from being silently dropped for a scope that has
    /// not recorded it). EAS keys items by ServerId, so re-`<Add>` updates the
    /// client's existing copy in place. A per-collection change is likewise
    /// re-reported as `<Add>` — never skipped.
    #[tokio::test]
    async fn delta_without_ledger_redelivers_change_set_as_add() {
        // Delta reports one event already held (e1) and one new event (e2).
        let page = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": [], "updated": ["e1", "e2"], "destroyed": []
        });
        let e1 = stub_event("e1", "uid-e1", "Event One");
        let e2 = stub_event("e2", "uid-e2", "Event Two");
        let stub = spawn_calendar_stub(vec![page], vec![e1.clone(), e2], "q", "get-s", None).await;
        let state = calendar_sync_state(&stub.base).await;
        let owner = "user@example.com";

        // The client already holds e1 (shared item_map row, CURRENT etag), but NO
        // delivery-ledger row exists for this scope yet.
        let href_e1 = "jmap://calendar/acct/e1";
        let sid_e1 = generate_server_id(state.cfg.hmac_secret(), href_e1);
        let etag_e1 = crate::jmap::calendar_event_etag(&e1, None);
        state
            .storage
            .upsert_item_map(owner, href_e1, href_e1, &sid_e1, "uid-e1", &etag_e1)
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, "calendar", "key-1", Some("s0"))
            .await
            .unwrap();

        let xml = run_calendar_sync(&state, "key-1").await;
        assert!(
            xml.contains("uid-e1") && xml.contains("uid-e2"),
            "the whole delta change set is delivered without a ledger:\n{xml}"
        );
        assert!(
            !xml.contains("<Change>"),
            "an empty ledger treats every event as new to the stream (no Change):\n{xml}"
        );

        // Once the ledger is recorded, a repeat delta with the same ETags skips
        // both events (no churn).
        let page2 = json!({
            "accountId": "acct", "oldState": "s1", "newState": "s2",
            "hasMoreChanges": false,
            "created": [], "updated": ["e1", "e2"], "destroyed": []
        });
        stub.set_changes(vec![page2]);
        // Use the SyncKey the first sync RETURNED (the completed sync rotates
        // it); an arbitrary key would be answered with Status 3 and the negative
        // assertions below would pass vacuously without exercising suppression.
        let next_key = sync_key_of(&xml);
        let xml2 = run_calendar_sync(&state, &next_key).await;
        assert!(
            xml2.contains("<Status>1</Status>"),
            "the delta must succeed (not be rejected as an invalid key):\n{xml2}"
        );
        assert!(
            !xml2.contains("uid-e1") && !xml2.contains("uid-e2"),
            "unchanged events recorded in the ledger are skipped:\n{xml2}"
        );
    }

    /// The delivery ledger and the SyncKey the client is handed advance in the
    /// SAME commit (the P1 fix): after a successful Sync the scope's ledger
    /// records exactly the delivered events, and the stored SyncKey is the new
    /// key — never a ledger ahead of a stale SyncKey (which would make the
    /// client's retry skip an event it never received).
    #[tokio::test]
    async fn successful_sync_advances_ledger_and_sync_key_together() {
        let page = json!({
            "accountId": "acct", "oldState": "s0", "newState": "s1",
            "hasMoreChanges": false,
            "created": ["e1"], "updated": [], "destroyed": []
        });
        let e1 = stub_event("e1", "uid-e1", "Event One");
        let stub = spawn_calendar_stub(vec![page], vec![e1.clone()], "q", "get-s", None).await;
        let state = calendar_sync_state(&stub.base).await;
        let owner = "user@example.com";
        state
            .storage
            .set_sync_key(owner, "calendar", "key-1", Some("s0"))
            .await
            .unwrap();

        let xml = run_calendar_sync(&state, "key-1").await;
        assert!(xml.contains("uid-e1"), "the delta must deliver e1:\n{xml}");

        // The response's SyncKey is persisted. It must equal the SyncKey the
        // response actually rendered to the client — not just any different key.
        let (stored_key, _) = state
            .storage
            .get_sync_key(owner, "calendar")
            .await
            .unwrap()
            .expect("sync key persisted");
        let response_key = sync_key_of(&xml);
        assert_eq!(
            stored_key, response_key,
            "persisted key {stored_key} must equal the rendered response key {response_key}"
        );

        // And the scope ledger records the delivered event with its ETag.
        let href = "jmap://calendar/acct/e1";
        let sid = generate_server_id(state.cfg.hmac_secret(), href);
        let ledger = state
            .storage
            .list_calendar_deliveries(owner, "calendar")
            .await
            .unwrap();
        assert_eq!(
            ledger.get(&sid).map(String::as_str),
            Some(crate::jmap::calendar_event_etag(&e1, None).as_str()),
            "the ledger row is written by the same commit that stores the SyncKey"
        );

        // The delivery also journals a change (`op='upsert'`) so Ping,
        // GetItemEstimate and EWS SyncFolderItems detect the event — without it
        // an event first delivered here would never wake another client.
        let journal = state
            .storage
            .list_journal_since_seq(owner, 0)
            .await
            .unwrap();
        assert!(
            journal
                .iter()
                .any(|r| r.server_id == sid && r.op == "upsert"),
            "a delivered event must journal a change for other clients"
        );

        // The stored journal watermark is the PRE-sync head, not the head at
        // commit time: the commit's own delivery row sits above it, so a change
        // another device journals between the snapshot and the commit stays
        // visible to Ping/GetItemEstimate (the wake-up is merely delayed by one
        // extra Ping, never lost).
        let head_after = state.storage.get_latest_change_seq().await.unwrap();
        assert!(
            head_after > 0,
            "the delivery must have journaled a row above the watermark"
        );
        assert_eq!(
            state
                .storage
                .journal_watermark(owner, "calendar")
                .await
                .unwrap(),
            Some(0),
            "a full drain must hold the pre-sync head (0 here), never the commit-time head"
        );
    }

    /// The DEFAULT (unscoped) calendar folder owns the whole account feed, so a
    /// destroyed id IS tombstoned — the Finding E guard must not over-suppress.
    #[tokio::test]
    async fn unscoped_calendar_delta_tombstones_destroyed_event() {
        let stub = spawn_calendar_stub(
            vec![json!({
                "accountId": "acct", "oldState": "s0", "newState": "s1",
                "hasMoreChanges": false,
                "created": [], "updated": [], "destroyed": ["e1"]
            })],
            vec![stub_event("e1", "uid-e1", "Event One")],
            "query-s",
            "get-s",
            None,
        )
        .await;
        let state = calendar_sync_state(&stub.base).await;
        let owner = "user@example.com";
        let href = "jmap://calendar/acct/e1";
        let server_id = generate_server_id(state.cfg.hmac_secret(), href);
        state
            .storage
            .upsert_item_map(owner, href, href, &server_id, "uid-e1", "etag")
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, "calendar", "key-1", Some("s0"))
            .await
            .unwrap();

        let xml = run_calendar_sync(&state, "key-1").await;
        assert!(
            xml.contains(&format!(
                "<Delete><ServerId>{server_id}</ServerId></Delete>"
            )),
            "the default calendar must deliver the deletion:\n{xml}"
        );
        assert!(
            state
                .storage
                .get_ews_item_by_server_id(owner, &server_id)
                .await
                .unwrap()
                .is_none(),
            "the deleted event's item_map row must be removed"
        );
    }

    /// A transient `folder_map` read failure while resolving a custom calendar
    /// folder must FAIL the Sync closed, not be conflated with "unmapped" (which
    /// `perform_sync` treats as an unscoped collection and would serve the
    /// default calendar's / account-wide events under the custom folder). The
    /// failure is induced by dropping the `folder_map` table after the device
    /// has primed its sync key, so the request reaches the resolver.
    #[tokio::test]
    async fn custom_calendar_folder_resolution_failure_fails_closed() {
        let stub = spawn_calendar_stub(vec![], vec![], "query-s", "get-s", None).await;
        let state = calendar_sync_state(&stub.base).await;
        let owner = "user@example.com";
        let folder_href = "/dav/cal/user@example.com/Side%20Project/";
        let state_collection_id = format!("{folder_href}::dev1");
        // A primed device: the incoming non-zero key matches the stored key, so
        // the request proceeds past the invalid-key guard to the folder
        // resolver.
        state
            .storage
            .set_sync_key(owner, &state_collection_id, "key-1", Some("s0"))
            .await
            .unwrap();
        // Poison the `folder_map` read.
        sqlx::query("DROP TABLE folder_map")
            .execute(state.storage.pool())
            .await
            .unwrap();

        let opts = SyncOptions {
            window_size: 100,
            get_changes: true,
            filter_start: Utc::now() - Duration::weeks(52),
            body_options: crate::eas_sync_options::EasSyncCollectionOptions::default(),
        };
        let result = perform_sync(&PerformSyncParams {
            state: state.clone(),
            owner,
            collection_id: folder_href,
            state_collection_id: &state_collection_id,
            incoming_sync_key: "key-1",
            content_class: "Calendar",
            opts,
            username: owner,
            password: "pw",
            client_mutation_responses: "",
            identity_cache: None,
        })
        .await;
        assert!(
            result.is_err(),
            "a folder_map read failure must fail the Sync closed, got: {result:?}"
        );
    }

    /// A calendar CollectionId with no `folder_map` row: the SYSTEM ids keep
    /// the default-calendar behavior, while any other id (a user-created folder
    /// whose mapping vanished) fails closed — treating it as "unscoped" would
    /// silently sync the DEFAULT calendar into that folder.
    #[test]
    fn unmapped_calendar_collection_fails_closed_for_user_folders() {
        for system in ["1", "7", "calendar", "Calendar"] {
            assert_eq!(
                super::unmapped_calendar_collection(system).expect("system ids resolve"),
                None,
                "{system} is a system collection"
            );
        }
        for user in ["mb-custom", "/dav/cal/u/Team/", "f-user-1"] {
            let err = super::unmapped_calendar_collection(user)
                .expect_err("an unmapped user collection must fail closed");
            assert!(
                err.to_string()
                    .contains("not mapped to a CalDAV collection"),
                "unexpected error for {user}: {err}"
            );
        }
    }
}
