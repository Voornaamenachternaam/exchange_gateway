//! EAS folder-management commands backed by Stalwart.
//!
//! Implements `FolderCreate` ([MS-ASCMD] §2.2.1.3), `FolderDelete`
//! (§2.2.1.4) and `FolderUpdate` (§2.2.1.6). Stalwart is the system of
//! record: mail folders are JMAP `Mailbox` objects (RFC 8621 §2), and
//! calendar-family folders are CalDAV collections. The gateway's own system
//! folders (Inbox, Calendar, Tasks, …) are fixed and cannot be mutated, so a
//! mutation of one is answered with the spec's "special system folder" status.
//!
//! A user-created folder is registered in the `folder_map` table so its EAS
//! ServerId survives gateway restarts and surfaces in `FolderSync` and
//! `GetHierarchy` (see [`crate::eas`]). Mail folders use the JMAP mailbox id
//! as their ServerId (already stable and usable in `Email/query`), so the
//! folder-map row only needs to persist the DisplayName/Type/ParentId the EAS
//! wire carries.

use crate::storage::normalize_caldav_path;

use secrecy::{ExposeSecret, SecretString};
use std::sync::Arc;
use subtle::ConstantTimeEq;

use crate::jmap::JmapClient;
use crate::models::AppState;
use crate::storage::FolderRow;
use crate::util::xml_escape;

/// A folder mutation's outcome: the spec Status code, an optional ServerId
/// (`FolderCreate` success) to render, and the ServerIds a `FolderDelete`
/// removed (the target plus its descendants) so the caller can journal a
/// Delete for each.
pub struct FolderMutationResult {
    pub status: u16,
    pub server_id: Option<String>,
    pub removed_server_ids: Vec<String>,
}

impl FolderMutationResult {
    pub fn status(status: u16) -> Self {
        Self {
            status,
            server_id: None,
            removed_server_ids: Vec::new(),
        }
    }

    pub fn created(server_id: String) -> Self {
        Self {
            status: 1,
            server_id: Some(server_id),
            removed_server_ids: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Backend selection
// ---------------------------------------------------------------------------

/// The backend a folder mutation targets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FolderBackend {
    /// A JMAP `Mailbox` (email folder).
    Jmap,
    /// A CalDAV collection (calendar / tasks / notes / journal folder).
    Caldav,
}

/// The EAS default (system) folder Type values ([MS-ASCMD] §2.2.3.186.3):
/// types 2–11 and 19 are reserved for default folders.
fn is_default_folder_type(t: i64) -> bool {
    matches!(t, 2..=11 | 19)
}

/// The CalDAV collection `components` for an EAS user-created folder Type
/// ([MS-ASCMD] §2.2.3.186.2). Only Type 13 (calendar) is a creatable CalDAV
/// collection: Type 14 (contacts) lives on CardDAV (no collection creation),
/// and Types 15/16/17 (tasks/journal/notes) map to the gateway's single
/// gateway-local Tasks/Notes collections — all are rejected by
/// `is_unsupported_folder_type` before this is reached.
fn caldav_components_for_type(t: i64) -> Option<&'static [&'static str]> {
    match t {
        13 => Some(&["VEVENT"]),
        _ => None,
    }
}

/// Whether an EAS user-created folder Type is unsupported because the gateway
/// cannot round-trip it as a distinct collection.
///
/// - Type 14 (Contacts) lives on CardDAV, for which the gateway cannot create
///   collections; backing it with a JMAP mail mailbox would be wrong.
/// - Types 15 (Tasks), 16 (Journal) and 17 (Notes) map to the gateway's
///   *gateway-local* Tasks/Notes stores, which are single fixed collections:
///   EAS Sync routes `Tasks`/`Notes` by content class to that one default
///   collection and ignores the folder's `folder_map` href. A custom folder of
///   these types would therefore sync the wrong collection and write the
///   client's mutations to the default one, so `FolderCreate` rejects them
///   rather than creating a CalDAV collection no Sync path ever reads.
fn is_unsupported_folder_type(t: i64) -> bool {
    matches!(t, 14..=17)
}

/// Whether an EAS user-created folder Type is creatable by this gateway.
///
/// [MS-ASCMD] §2.2.3.186.2 lists only three creatable values: 1 (generic),
/// 12 (mail) and 13 (calendar). Every other value is either a reserved default
/// (2–11, 19), explicitly unsupported (14–17) or out of range; the last group
/// is the dangerous one — an unrecognised numeric Type would otherwise fall
/// through [`backend_for_type`] to JMAP and create a mail mailbox the client
/// never asked for.
fn is_creatable_folder_type(t: i64) -> bool {
    matches!(t, 1 | 12 | 13)
}

/// Map an EAS user-created folder Type to the backend that hosts it. Only
/// Type 13 (calendar) is a CalDAV collection; 1 (generic) and 12 (user mail)
/// are JMAP mail folders. Types 14–17 are rejected by
/// `is_unsupported_folder_type` before this is reached.
fn backend_for_type(t: i64) -> FolderBackend {
    match t {
        13 => FolderBackend::Caldav,
        _ => FolderBackend::Jmap,
    }
}

/// A CalDAV collection descriptor for a user-created calendar-family folder.
struct CalCollection {
    /// Path segment under the user's calendar home (`/{cal}/{user}/`).
    name: String,
    /// Declared iCalendar component set.
    components: &'static [&'static str],
    /// Stored collection href (ServerId).
    href: String,
}

impl CalCollection {
    /// The configured CalDAV base path (e.g. `/dav` for
    /// `http://stalwart:8080/dav`), or `None` when `caldav_base` is not a
    /// parseable absolute URL. Used to build a stored href that resolves back
    /// to the same collection the client created.
    fn base_path_of(cfg: &crate::config::Config) -> Option<String> {
        reqwest::Url::parse(&cfg.caldav_base)
            .ok()
            .map(|u| u.path().trim_end_matches('/').to_string())
    }
}

fn caldav_collection_for(
    base_path: &str,
    username: &str,
    display_name: &str,
    folder_type: i64,
) -> Option<CalCollection> {
    let components = caldav_components_for_type(folder_type)?;
    let name = sanitize_collection_name(display_name);
    if name.is_empty() {
        return None;
    }
    // Keep the configured base path (e.g. `/dav`) so the stored href resolves,
    // through `CaldavClient::absolute_url`, to the SAME collection that
    // `ensure_calendar_collection` (which builds `{base}/cal/{user}/{name}/`)
    // created. A root-relative href would discard the base path on join and
    // make FolderDelete/FolderUpdate target the wrong URL.
    let href = format!(
        "{}/cal/{}/{}/",
        base_path.trim_end_matches('/'),
        username,
        name
    );
    Some(CalCollection {
        name,
        components,
        href,
    })
}

/// Sanitize a CalDAV collection path segment: drop anything that could escape
/// the calendar home (`/`, `\`), control characters, and the URL path
/// delimiters `?`/`#`/`%` that would otherwise truncate or corrupt the href
/// when it is joined back into an absolute URL.
fn sanitize_collection_name(display_name: &str) -> String {
    let cleaned: String = display_name
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' | '?' | '#' | '%' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    cleaned.trim_matches('.').trim().to_string()
}

// ---------------------------------------------------------------------------
// System-folder detection
// ---------------------------------------------------------------------------

/// Whether an EAS ServerId names one of the gateway's fixed system folders.
///
/// System folders are: the six email defaults (2–6, 12), Calendar (1),
/// Contacts (8), Tasks (7) and Notes (10). Their ServerIds are reserved and
/// must never collide with a user-created folder.
pub fn is_system_folder_id(server_id: &str) -> bool {
    matches!(
        server_id,
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "10" | "12"
    )
}

/// The EAS `FolderId` of the system folder a backend mailbox ROLE maps to
/// ([MS-ASCMD] §2.2.3.81), or `None` for a role the EAS hierarchy does not
/// expose as a fixed folder.
///
/// Shared by the EAS parent resolution (a folder re-anchored under a system
/// mailbox) and the EWS folder mirrors so both name the same id.
pub(crate) fn eas_folder_id_for_role(role: &str) -> Option<&'static str> {
    match role {
        "inbox" => Some("2"),
        "drafts" => Some("3"),
        "trash" => Some("4"),
        "sent" => Some("5"),
        "junk" => Some("12"),
        _ => None,
    }
}

/// The DisplayNames of the gateway's fixed system folders, shared by the
/// reserved-name check and the reserved *collection*-name guard.
const SYSTEM_FOLDER_NAMES: [&str; 10] = [
    "Inbox",
    "Drafts",
    "Deleted Items",
    "Sent Items",
    "Outbox",
    "Junk Email",
    "Calendar",
    "Contacts",
    "Tasks",
    "Notes",
];

/// Whether a DisplayName is already taken by a system folder (case-insensitive).
///
/// Shared with the EWS `UpdateFolder` mirror so an EWS rename of an
/// EAS-visible folder is held to the same rule EAS `FolderUpdate` enforces.
pub(crate) fn is_system_folder_name(display_name: &str) -> bool {
    SYSTEM_FOLDER_NAMES
        .iter()
        .any(|n| n.eq_ignore_ascii_case(display_name.trim()))
}

/// Whether a sanitized CalDAV collection path segment collides with a
/// system-managed collection. `sanitize_collection_name` strips surrounding
/// dots, so display names such as `Tasks.`, `.Tasks` or `Notes.` sanitize to
/// the gateway's own Tasks/Notes collection name; creating or adopting such a
/// collection would let a later `FolderDelete` destroy the shared Tasks/Notes
/// store, so those names are rejected.
fn is_reserved_collection_name(name: &str) -> bool {
    SYSTEM_FOLDER_NAMES
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name.trim()))
}

// ---------------------------------------------------------------------------
// FolderCreate ([MS-ASCMD] §2.2.1.3)
// ---------------------------------------------------------------------------

/// Create a folder, backing it with JMAP `Mailbox/set` or a CalDAV
/// `MKCALENDAR`, and persist the mapping.
pub async fn create_folder(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    parent_id: &str,
    display_name: &str,
    folder_type: i64,
) -> FolderMutationResult {
    // A create is a hierarchy-SHAPE mutation: hold the per-owner tree lock so it
    // cannot interleave with a deferred prune's read-then-delete
    // (`reconcile_deferred_folder_prunes`) or a recursive FolderDelete walk.
    let _tree_guard = state.storage.lock_folder_tree(owner).await;
    let display_name = display_name.trim();
    let parent_id = parent_id.trim();
    if display_name.is_empty() || parent_id.is_empty() {
        return FolderMutationResult::status(10);
    }
    // Stalwart v1.2.2+ refuses a mailbox name containing control characters
    // (and, before it, such a name would corrupt the EAS/EWS wire). Reject it
    // here with the protocol's "malformed property" status instead of letting
    // the backend answer an opaque Mailbox/set error.
    if display_name.chars().any(char::is_control) {
        return FolderMutationResult::status(10);
    }
    // [MS-ASCMD] §2.2.1.3: creating a *default* folder (types 2–11, 19) is a
    // semantic error (Status 10). The default folders already exist.
    if is_default_folder_type(folder_type) {
        return FolderMutationResult::status(10);
    }
    // Unsupported Types (14–17): Contacts live on CardDAV (no collection
    // creation), and Tasks/Notes/Journal are single gateway-local collections
    // that Sync reaches by content class, not by this folder's mapping. Reject
    // rather than create a collection no Sync path reads (Status 10).
    if is_unsupported_folder_type(folder_type) {
        return FolderMutationResult::status(10);
    }
    // Any value outside the spec's creatable set (1/12/13) is malformed
    // (Status 10). Without this guard an unrecognised Type would fall through
    // `backend_for_type` to JMAP and silently create a mail mailbox.
    if !is_creatable_folder_type(folder_type) {
        return FolderMutationResult::status(10);
    }
    if is_system_folder_name(display_name) {
        return FolderMutationResult::status(2);
    }
    // The EAS ServerId must be ≤64 chars (§6.13). A mail folder's ServerId is
    // its JMAP mailbox id (short); a calendar-family folder's is the full
    // collection href, so the *href* — not just the display name — must fit.
    // `create_caldav_folder` performs the exact href check; this is the shared
    // display-name bound for the mail path.
    if display_name.chars().count() > 64 {
        return FolderMutationResult::status(10);
    }

    // Reject a duplicate DisplayName under the same parent, and (for
    // calendar-family folders) a display name that sanitizes to a collection
    // href already owned by another folder — distinct names such as `Foo/Bar`
    // and `Foo_Bar` map to the same collection and must not clobber it.
    let caldav_href = if backend_for_type(folder_type) == FolderBackend::Caldav {
        // Calendar-family folders are top-level only: the gateway models a
        // single collection per type, so a nested calendar folder is not
        // representable.
        if parent_id != "0" {
            return FolderMutationResult::status(5);
        }
        let Some(base_path) = CalCollection::base_path_of(&state.cfg) else {
            return FolderMutationResult::status(6);
        };
        let Some(coll) = caldav_collection_for(&base_path, owner, display_name, folder_type) else {
            return FolderMutationResult::status(10);
        };
        // A sanitized name that collides with a system collection (e.g.
        // `Tasks.` → `Tasks`) would create or adopt the gateway's own shared
        // Tasks/Notes collection, which a later FolderDelete would destroy.
        if is_reserved_collection_name(&coll.name) {
            return FolderMutationResult::status(2);
        }
        if coll.href.chars().count() > 64 {
            return FolderMutationResult::status(10);
        }
        Some(coll)
    } else {
        None
    };
    match state.storage.list_folders(owner).await {
        Ok(rows) => {
            // A sanitized display name that maps to a collection owned by a
            // DIFFERENT folder is a hard collision.
            if let Some(coll) = caldav_href.as_ref()
                && rows.iter().any(|r| {
                    r.backend_kind == "caldav"
                        && r.backend_id == coll.href
                        && !r.display_name.eq_ignore_ascii_case(display_name)
                })
            {
                return FolderMutationResult::status(2);
            }
            let duplicate_name = rows.iter().any(|r| {
                r.parent_id == parent_id && r.display_name.eq_ignore_ascii_case(display_name)
            });
            if duplicate_name {
                // LOST-RESPONSE REPLAY: if the colliding folder is THIS
                // command's own collection (the href is derived deterministically
                // from owner + display name) and its create intent is still
                // retained, the client simply never learned the ServerId. Fall
                // through to `create_caldav_folder`, whose 405 reconciliation
                // verifies the backend collection and replays the ServerId
                // instead of reporting a permanent collision.
                let replayable = match caldav_href.as_ref() {
                    Some(coll) => {
                        let same_collection = rows.iter().any(|r| {
                            r.backend_kind == "caldav"
                                && r.backend_id == coll.href
                                && r.display_name.eq_ignore_ascii_case(display_name)
                        });
                        // A storage READ failure is fail-closed: flattening it to
                        // "no intent" would answer a lost-response retry with
                        // Status 2 (a permanent name collision) while the
                        // collection stays live and unmapped.
                        let intent = match state
                            .storage
                            .get_pending_calendar_create(owner, &coll.href)
                            .await
                        {
                            Ok(intent) => intent,
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    "FolderCreate: failed to read the pending calendar create intent"
                                );
                                return FolderMutationResult::status(6);
                            }
                        };
                        let intent_matches = matches!(
                            intent,
                            Some(intent) if intent.display_name.eq_ignore_ascii_case(display_name)
                        );
                        same_collection && intent_matches
                    }
                    None => false,
                };
                if !replayable {
                    return FolderMutationResult::status(2);
                }
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderCreate: failed to list existing folders");
            return FolderMutationResult::status(6);
        }
    }

    match backend_for_type(folder_type) {
        FolderBackend::Jmap => {
            create_mail_folder(state, owner, password, parent_id, display_name, folder_type).await
        }
        FolderBackend::Caldav => match caldav_href {
            Some(coll) => {
                create_caldav_folder(state, owner, password, display_name, folder_type, coll).await
            }
            None => FolderMutationResult::status(6),
        },
    }
}

async fn create_mail_folder(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    parent_id: &str,
    display_name: &str,
    folder_type: i64,
) -> FolderMutationResult {
    let Some(jmap) = state.jmap_client.clone() else {
        return FolderMutationResult::status(6);
    };
    let account_id = match jmap.get_account_id(owner, password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "FolderCreate: JMAP account lookup failed");
            return FolderMutationResult::status(6);
        }
    };
    // Resolve the EAS parent id to a JMAP parentId. "0" (root) creates a
    // top-level mailbox; a system email folder maps to its JMAP mailbox id; a
    // user-created folder maps to its stored backend id.
    let jmap_parent: Option<String> = match parent_id {
        "0" => None,
        id if is_system_folder_id(id) => {
            match system_email_folder_mailbox_id(&jmap, &account_id, id, owner, password).await {
                SystemFolderMailbox::Resolved(m) => Some(m),
                SystemFolderMailbox::Absent => return FolderMutationResult::status(5),
                SystemFolderMailbox::Error => {
                    tracing::warn!(
                        collection_id = id,
                        "FolderCreate: system parent mailbox lookup failed"
                    );
                    return FolderMutationResult::status(6);
                }
            }
        }
        id => match state.storage.get_folder(owner, id).await {
            Ok(Some(row)) if row.backend_kind == "jmap" => Some(row.backend_id),
            Ok(_) => return FolderMutationResult::status(5),
            Err(e) => {
                tracing::warn!(error = %e, "FolderCreate: parent lookup failed");
                return FolderMutationResult::status(6);
            }
        },
    };

    match jmap
        .create_mailbox_named(
            &account_id,
            display_name,
            jmap_parent.as_deref(),
            owner,
            password,
        )
        .await
    {
        Ok(created) => {
            let mailbox_id = created.id;
            // Stalwart v1.2.3 trims the name and reports the stored value; keep
            // the folder map in sync with what the backend actually holds.
            let display_name = created.name.as_deref().unwrap_or(display_name);
            // The JMAP mailbox id is the EAS ServerId (stable and usable
            // directly in Email/query). The mapping and its folder-hierarchy
            // journal row are written in ONE transaction, so success is
            // returned only once an already-primed device can learn about the
            // new folder.
            if let Err(e) = state
                .storage
                .upsert_folder_journaled(
                    crate::storage::FolderUpsertParams {
                        owner,
                        server_id: &mailbox_id,
                        parent_id,
                        display_name,
                        folder_type,
                        backend_kind: "jmap",
                        backend_id: &mailbox_id,
                    },
                    "folder-add",
                )
                .await
            {
                // The mailbox was created but the mapping write failed.
                // Compensate by destroying the just-created mailbox, only if it
                // holds no mail, so a retry is not rejected as a duplicate
                // sibling name while the backend folder is left orphaned.
                // `AlreadyGone` is the desired end state; a failed
                // compensation is logged and the client still receives a
                // retryable failure. Passing `false` for `onDestroyRemoveEmails`
                // means the server refuses the destroy when the mailbox still
                // holds mail — no mail is removed by this rollback.
                tracing::warn!(error = %e, "FolderCreate: failed to persist folder mapping");
                match jmap
                    .destroy_mailbox(&account_id, &mailbox_id, false, owner, password)
                    .await
                {
                    Ok(
                        crate::jmap::MailboxDestroyOutcome::Destroyed
                        | crate::jmap::MailboxDestroyOutcome::AlreadyGone,
                    ) => {}
                    Ok(crate::jmap::MailboxDestroyOutcome::Refused) => tracing::warn!(
                        mailbox_id = %mailbox_id,
                        "FolderCreate: rollback of the created mailbox was refused"
                    ),
                    Err(del) => tracing::warn!(
                        error = %del,
                        mailbox_id = %mailbox_id,
                        "FolderCreate: failed to roll back the created mailbox"
                    ),
                }
                return FolderMutationResult::status(6);
            }
            FolderMutationResult::created(mailbox_id)
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderCreate: JMAP Mailbox/set failed");
            FolderMutationResult::status(6)
        }
    }
}

async fn create_caldav_folder(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    display_name: &str,
    folder_type: i64,
    coll: CalCollection,
) -> FolderMutationResult {
    let Ok(caldav) = state.caldav() else {
        return FolderMutationResult::status(6);
    };

    // Check for a pending intent from a PRIOR attempt BEFORE sending MKCALENDAR.
    // If MKCALENDAR later returns 405 and a prior intent exists, this attempt is
    // a retry whose backend response was lost: the prior attempt committed the
    // collection but never told the client, so we reconcile via the intent
    // instead of refusing with Status 2 for an orphan.
    // A storage READ failure is fail-closed: flattening it to `None` would answer
    // a lost-response retry with Status 2 (a permanent name collision) instead of
    // a retryable server error, and the collection would stay unmapped.
    let prior_intent = match state
        .storage
        .get_pending_calendar_create(owner, &coll.href)
        .await
    {
        // The intent describes ONE request. Two display names can sanitize to
        // the same collection (`Foo/Bar` and `Foo_Bar`), so a request whose
        // name differs from the recorded intent must NOT replay it: it would
        // report success for a collection it never created. It falls through to
        // the normal 405 handling (Status 2 for the name collision).
        Ok(intent) => {
            intent.filter(|intent| intent.display_name.eq_ignore_ascii_case(display_name))
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderCreate: failed to read the pending calendar create intent");
            return FolderMutationResult::status(6);
        }
    };

    match caldav
        .create_calendar_collection(
            owner,
            password.expose_secret(),
            &coll.name,
            coll.components,
            display_name,
        )
        .await
    {
        Ok(true) => {
            // MKCALENDAR committed the collection. Record our intent for any
            // future retry whose response is lost: the retry will see 405 and
            // reconcile via this intent instead of returning Status 2 for an
            // orphan.
            if let Err(e) = state
                .storage
                .record_pending_calendar_create(owner, &coll.href, display_name)
                .await
            {
                tracing::warn!(error = %e, "FolderCreate: failed to record pending calendar create");
                // Non-fatal: proceed to persist the mapping. A failed intent
                // record only means a lost-response retry cannot reconcile
                // via this path.
            }

            // Persist the mapping. The pending intent is intentionally NOT
            // cleared here: if the client never learns of this success (response
            // lost), its retry will see 405 and reconcile via this same intent.
            if let Err(e) = state
                .storage
                .upsert_folder_journaled(
                    crate::storage::FolderUpsertParams {
                        owner,
                        server_id: &coll.href,
                        parent_id: "0",
                        display_name,
                        folder_type,
                        backend_kind: "caldav",
                        backend_id: &coll.href,
                    },
                    "folder-add",
                )
                .await
            {
                // The collection was created but the mapping write failed. Do
                // NOT delete it as compensation: between the MKCALENDAR and
                // this failure another client may already have written events
                // into it, and a delete would destroy them. The pending intent
                // recorded above is retained instead, so the client's retry
                // (which sees 405) reconciles and maps the SAME collection —
                // an idempotent recovery rather than a destructive rollback.
                tracing::warn!(
                    error = %e,
                    collection = %coll.name,
                    "FolderCreate: failed to persist folder mapping; the pending intent is retained for a reconciling retry"
                );
                return FolderMutationResult::status(6);
            }
            FolderMutationResult::created(coll.href)
        }
        Ok(false) => {
            // MKCALENDAR returned 405: the collection already exists. Before
            // refusing with Status 2, reconcile only if a PRIOR attempt's intent
            // is recorded AND the collection is verifiably present on the
            // backend. A prior intent means a previous attempt committed this
            // collection (MKCALENDAR returned 201) but the client never learned
            // of it — this is exactly the lost-response case.
            if let Some(intent) = prior_intent {
                // Fail CLOSED on a verification failure: a transient PROPFIND
                // error must be answered as a retryable Status 6, never as "the
                // collection does not exist" (Status 2), which the client would
                // treat as a permanent name collision.
                //
                // The verification is a collection-specific Depth:0 PROPFIND
                // (resourcetype + displayname), NOT a GET: a GET on a collection
                // returns whatever body the server chooses for a collection
                // (often an empty 200) and so can neither confirm that the
                // resource is a calendar nor refute a name collision.
                let props = match caldav
                    .get_calendar_collection(&coll.href, owner, password.expose_secret())
                    .await
                {
                    Ok(found) => found,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            collection = %coll.name,
                            "FolderCreate: failed to verify the pending calendar collection"
                        );
                        return FolderMutationResult::status(6);
                    }
                };
                // The href is derived deterministically from owner + display
                // name, and the intent was recorded only after THIS gateway's
                // MKCALENDAR succeeded, so a live CALENDAR collection carrying
                // the intent's display name identifies the collection the failed
                // attempt created.
                let exists = props.is_some();
                // A collection whose `DAV:displayname` could not be READ (a
                // per-property failure inside a 207, RFC 4918 §9.1) is
                // INCONCLUSIVE: answering Status 2 would be a permanent name
                // conflict for a collection this gateway may well have created.
                // Answer a retryable server error instead.
                if let Some(p) = props.as_ref()
                    && p.is_calendar
                    && !p.display_name_verified
                {
                    tracing::warn!(
                        collection = %coll.name,
                        "FolderCreate: collection exists but its display name could not be verified"
                    );
                    return FolderMutationResult::status(6);
                }
                let belongs_to_intent = props.as_ref().is_some_and(|p| {
                    p.is_calendar
                        && p.display_name
                            .as_deref()
                            .is_some_and(|name| name.eq_ignore_ascii_case(&intent.display_name))
                });
                if !exists {
                    // The intent describes a collection that no longer exists, so
                    // it can never justify adopting anything. Drop it: keeping it
                    // would let a LATER 405 adopt a collection the user created
                    // outside EAS with the same display name.
                    if let Err(e) = state
                        .storage
                        .clear_pending_calendar_create(owner, &coll.href)
                        .await
                    {
                        tracing::warn!(error = %e, "FolderCreate: failed to clear a stale pending calendar create");
                    }
                }
                if exists && belongs_to_intent {
                    tracing::info!(
                        collection = %coll.name,
                        "FolderCreate: reconciling pending calendar create on 405"
                    );
                    // The mapping may already be durable (the earlier attempt
                    // persisted it and only the RESPONSE was lost): replaying it
                    // must not journal a second `folder-add` for a folder the
                    // client already knows.
                    match state.storage.get_folder(owner, &coll.href).await {
                        Ok(Some(existing))
                            if existing
                                .display_name
                                .eq_ignore_ascii_case(&intent.display_name) =>
                        {
                            // The intent stays replayable (with its retention
                            // window refreshed) rather than being consumed: if
                            // THIS response is lost too, the client's next retry
                            // must reconcile again instead of answering Status 2
                            // (a permanent name collision) for a collection that
                            // exists and is mapped. Expiry — not this success —
                            // ends the replay window, and creating a different
                            // collection invalidates it by replacing the row.
                            if let Err(e) = state
                                .storage
                                .record_pending_calendar_create(
                                    owner,
                                    &coll.href,
                                    &intent.display_name,
                                )
                                .await
                            {
                                tracing::warn!(error = %e, "FolderCreate: failed to retain pending calendar create");
                            }
                            return FolderMutationResult::created(coll.href);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "FolderCreate: failed to read the folder mapping during reconciliation"
                            );
                            return FolderMutationResult::status(6);
                        }
                    }
                    let result = state
                        .storage
                        .upsert_folder_journaled(
                            crate::storage::FolderUpsertParams {
                                owner,
                                server_id: &coll.href,
                                parent_id: "0",
                                display_name: &intent.display_name,
                                folder_type,
                                backend_kind: "caldav",
                                backend_id: &coll.href,
                            },
                            "folder-add",
                        )
                        .await;
                    match result {
                        Ok(()) => {
                            // Retained (window refreshed), not consumed: a lost
                            // reconciliation response must still be replayable by
                            // the next retry. Only the retention expiry ends it.
                            if let Err(e) = state
                                .storage
                                .record_pending_calendar_create(
                                    owner,
                                    &coll.href,
                                    &intent.display_name,
                                )
                                .await
                            {
                                tracing::warn!(error = %e, "FolderCreate: failed to retain pending calendar create");
                            }
                            return FolderMutationResult::created(coll.href);
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                collection = %coll.name,
                                "FolderCreate: failed to persist folder mapping on reconcile; the pending intent is retained for another reconciling retry"
                            );
                            return FolderMutationResult::status(6);
                        }
                    }
                }
            }
            tracing::warn!(
                collection = %coll.name,
                "FolderCreate: calendar collection already exists"
            );
            FolderMutationResult::status(2)
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderCreate: MKCALENDAR failed");
            FolderMutationResult::status(6)
        }
    }
}

/// Resolve a system email folder's EAS CollectionId to its JMAP mailbox id.
///
/// Tri-state so the caller can tell a genuinely absent mailbox (an
/// authoritative empty lookup, or an id with no mappable role → Status 5,
/// invalid parent) from a transient backend failure (`Err` → Status 6,
/// retryable). Flattening the lookup error to `None` would answer a retryable
/// outage as a permanent invalid-parent.
enum SystemFolderMailbox {
    /// The role resolved to a JMAP mailbox id.
    Resolved(String),
    /// No JMAP mailbox maps to this collection id (no role, or an empty lookup).
    Absent,
    /// The mailbox lookup failed transiently.
    Error,
}

async fn system_email_folder_mailbox_id(
    jmap: &JmapClient,
    account_id: &str,
    collection_id: &str,
    username: &str,
    password: &SecretString,
) -> SystemFolderMailbox {
    let Some(role) = crate::email::eas_collection_id_to_mailbox_role(collection_id) else {
        return SystemFolderMailbox::Absent;
    };
    match jmap
        .get_mailbox_ids_for_role(account_id, role, username, password)
        .await
    {
        Ok(ids) => match ids.into_iter().next() {
            Some(m) => SystemFolderMailbox::Resolved(m),
            None => SystemFolderMailbox::Absent,
        },
        Err(e) => {
            tracing::warn!(error = %e, collection_id = %collection_id, "Folder: system email folder mailbox lookup failed");
            SystemFolderMailbox::Error
        }
    }
}

// ---------------------------------------------------------------------------
// FolderDelete ([MS-ASCMD] §2.2.1.4)
// ---------------------------------------------------------------------------

/// Delete a user-created folder, removing it from the backend and the store.
pub async fn delete_folder(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    server_id: &str,
) -> FolderMutationResult {
    let server_id = server_id.trim();
    if server_id.is_empty() {
        return FolderMutationResult::status(10);
    }
    // [MS-ASCMD] §2.2.1.4: deleting a special system folder is Status 3.
    if is_system_folder_id(server_id) {
        return FolderMutationResult::status(3);
    }
    let initial_row = match state.storage.get_folder(owner, server_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return FolderMutationResult::status(4),
        Err(e) => {
            tracing::warn!(error = %e, "FolderDelete: folder lookup failed");
            return FolderMutationResult::status(6);
        }
    };

    // Order the whole walk against every REPARENT: a move changes an
    // ANCESTOR's `parent_id`, which the per-folder lock below does not cover,
    // so without this guard a folder could be reparented out of the subtree
    // between its membership revalidation and its destroy and still be
    // destroyed. Held until the last destroy, and released before the mirror
    // prune (which takes no folder locks).
    let _tree_guard = state.storage.lock_folder_tree(owner).await;

    // The mapping observed BEFORE the lock may have been replaced in the
    // window: a CalDAV folder's EAS ServerId is its DETERMINISTIC collection
    // href, so a concurrent delete-then-recreate under the same display name
    // yields the SAME ServerId for a DIFFERENT collection. Destroying "the
    // folder with this ServerId" would then delete the replacement. Re-read
    // under the lock and require the same resource identity; a changed mapping
    // fails retryably (the retry re-reads the new state) and a vanished one is
    // an honest Status 4.
    match state.storage.get_folder(owner, server_id).await {
        Ok(Some(row)) if same_folder_resource(&row, &initial_row) => {}
        Ok(None) => return FolderMutationResult::status(4),
        Ok(Some(_)) => {
            tracing::warn!(
                server_id = %server_id,
                "FolderDelete: folder mapping changed before the tree lock; retrying"
            );
            return FolderMutationResult::status(6);
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderDelete: folder re-lookup failed");
            return FolderMutationResult::status(6);
        }
    }

    // Collect the folder and every descendant, deepest-first, so a parent is
    // never destroyed while it still has children (JMAP rejects that with
    // `mailboxHasChild`). The walk spans the MIRROR and the BACKEND hierarchy:
    // a sub-folder created by another client (JMAP/IMAP/EWS) exists in the JMAP
    // hierarchy but has no `folder_map` row, and destroying the parent would be
    // refused while it exists.
    let subtree = match collect_delete_subtree(state, owner, password, server_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "FolderDelete: failed to enumerate descendants");
            return FolderMutationResult::status(6);
        }
    };

    // Destroy the backend objects deepest-first, ABORTING on the first failure
    // so the mirror is never pruned ahead of the system of record (that would
    // resurrect the folder on the next reconcile). A child whose destroy
    // SUCCEEDED before the abort is already gone from the backend, so its mirror
    // row MUST be pruned and a `folder-delete` journaled even though the overall
    // command fails: leaving it would make `FolderSync` keep advertising a
    // nonexistent folder until a later retry — and a retry re-collects only the
    // still-present rows, so the destroyed child could never be re-derived.
    let mut destroyed_ids: Vec<String> = Vec::new();
    for folder in &subtree {
        // A backend-only descendant (no row in the MAPPED subtree) is not part
        // of the EAS hierarchy the mirror walk reached: it is destroyed with its
        // parent. When it still HAS an owner mapping (the mirror's parent chain
        // missed it, e.g. after a backend-side move), that mapping must be
        // journaled as `folder-delete` and pruned — otherwise the client keeps
        // advertising a folder the backend no longer has. A descendant with no
        // mapping at all is never journaled (there is nothing to remove and no
        // `folder-delete` to advertise).
        let Some(mapped) = folder.row.as_ref() else {
            let Some(jmap) = state.jmap_client.clone() else {
                prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                return FolderMutationResult::status(6);
            };
            let account_id = match jmap.get_account_id(owner, password).await {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!(error = %e, "FolderDelete: JMAP account lookup failed");
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                }
            };
            // Record the prune intent durably BEFORE the destructive call, for
            // the same reason as the mapped arm below: a crash or an
            // unobservable outcome must still leave a work list for the next
            // folder-sync replay. A failed record aborts without destroying.
            let stale_server_id = folder.stale_mapping.as_ref().map(|r| r.server_id.clone());
            if let Some(server_id) = stale_server_id.as_deref()
                && let Err(e) = state
                    .storage
                    .record_pending_folder_prunes(
                        owner,
                        std::slice::from_ref(&server_id.to_string()),
                    )
                    .await
            {
                tracing::warn!(
                    error = %e,
                    server_id = %server_id,
                    "FolderDelete: failed to record the deferred prune of a backend-only descendant; not destroying"
                );
                prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                return FolderMutationResult::status(6);
            }
            match jmap
                .destroy_mailbox(&account_id, &folder.backend_id, true, owner, password)
                .await
            {
                Ok(outcome) if outcome.is_gone() => {
                    if let Some(server_id) = stale_server_id {
                        destroyed_ids.push(server_id);
                    }
                    continue;
                }
                Ok(_) => {
                    tracing::warn!(
                        backend_id = %folder.backend_id,
                        "FolderDelete: Mailbox/set refused the destroy of a backend-only child"
                    );
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "FolderDelete: JMAP destroy of a backend-only child failed");
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                }
            }
        };
        let folder = mapped;
        // Serialize the membership check with the backend destroy: a gateway
        // move takes this SAME per-folder mutation lock, so it can no longer
        // reparent the folder between the revalidation below and the destroy.
        // Only ONE guard is held at a time (released each iteration), so a
        // concurrent two-folder move can never deadlock against this walk.
        let _folder_lock = state
            .storage
            .lock_folder_mutation(owner, &folder.backend_id)
            .await;
        // Revalidate subtree membership against a FRESH read before destroying:
        // a concurrent move (which updates `folder_map` under the target's
        // mutation lock) may have reparented this folder OUT of the subtree
        // since the snapshot was taken. Destroying it then would delete a LIVE
        // folder the user moved elsewhere — its saved backend id would be
        // deleted even though it no longer belongs to the subtree. Skipping it
        // keeps the moved folder (and its mapping) intact.
        match folder_is_within_subtree(state, owner, server_id, &folder.server_id).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::info!(
                    server_id = %folder.server_id,
                    "FolderDelete: folder no longer within the subtree (moved out); skipping"
                );
                continue;
            }
            Err(e) => {
                tracing::warn!(error = %e, "FolderDelete: failed to revalidate subtree membership");
                prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                return FolderMutationResult::status(6);
            }
        }
        // Resolve the backend client FIRST so an abort here (no client, account
        // lookup failure) happens BEFORE any intent is recorded — there is
        // nothing to record when no destroy was attempted.
        match folder.backend_kind.as_str() {
            "jmap" => {
                let Some(jmap) = state.jmap_client.clone() else {
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                };
                let account_id = match jmap.get_account_id(owner, password).await {
                    Ok(id) => id,
                    Err(e) => {
                        tracing::warn!(error = %e, "FolderDelete: JMAP account lookup failed");
                        prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                        return FolderMutationResult::status(6);
                    }
                };
                // Record this mailbox's prune intent durably BEFORE its
                // destructive backend call. A crash or an unobservable outcome
                // (a transport error after the backend committed the destroy)
                // then still leaves a work list for the next folder-sync read to
                // replay; without it, a mailbox gone from the backend but still
                // in `folder_map` could never be re-derived by a retry (the retry
                // re-collects only still-present rows). FAIL-CLOSED: if the
                // intent cannot be recorded, the mailbox is NOT destroyed — the
                // destroy is idempotent, so aborting is safe.
                if let Err(e) = state
                    .storage
                    .record_pending_folder_prunes(owner, std::slice::from_ref(&folder.server_id))
                    .await
                {
                    tracing::warn!(
                        error = %e,
                        server_id = %folder.server_id,
                        "FolderDelete: failed to record the deferred folder-map prune intent; not destroying"
                    );
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                }
                match jmap
                    .destroy_mailbox(&account_id, &folder.backend_id, true, owner, password)
                    .await
                {
                    Ok(outcome) => {
                        if outcome.is_gone() {
                            destroyed_ids.push(folder.server_id.clone());
                        } else {
                            // The server refused the destroy (e.g. `mailboxHasChild`
                            // because a child was recreated, or `forbidden`). This is a
                            // failure: pruning the mirror here would resurrect the
                            // folder on the next reconcile, so abort and let the client
                            // retry. The intent is intentionally RETAINED: an earlier
                            // concurrent destroy of the same mailbox may still be in
                            // flight with an unknown outcome, and clearing the row here
                            // would drop the only record that lets `reconcile_pending_folder_prunes`
                            // prune it later if that destroy commits. `reconcile_pending_folder_prunes`
                            // resolves each intent against the live JMAP hierarchy — a
                            // still-live mailbox keeps its intent (harmless), a dead one
                            // is pruned and journaled as `folder-delete`. Any child
                            // destroyed earlier in the walk is still pruned.
                            tracing::warn!(
                                server_id = %folder.server_id,
                                "FolderDelete: Mailbox/set refused the destroy; intent retained for reconciliation"
                            );
                            prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                            return FolderMutationResult::status(6);
                        }
                    }
                    Err(e) => {
                        // UNKNOWN outcome: the intent is RETAINED (do NOT
                        // withdraw it). A retry cannot rediscover a child the
                        // backend in fact destroyed, so the durable work list
                        // must stay for the next folder-sync replay to
                        // reconcile against the live hierarchy.
                        tracing::warn!(error = %e, "FolderDelete: JMAP Mailbox/set destroy failed");
                        prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                        return FolderMutationResult::status(6);
                    }
                }
            }
            "caldav" => {
                let Ok(caldav) = state.caldav() else {
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                };
                // Record the prune intent durably BEFORE the destructive call
                // (same rationale as the JMAP arm above). A failed record
                // aborts without deleting.
                if let Err(e) = state
                    .storage
                    .record_pending_folder_prunes(owner, std::slice::from_ref(&folder.server_id))
                    .await
                {
                    tracing::warn!(
                        error = %e,
                        server_id = %folder.server_id,
                        "FolderDelete: failed to record the deferred folder-map prune intent; not deleting"
                    );
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                }
                if let Err(e) = caldav
                    .delete_collection(&folder.backend_id, owner, password.expose_secret())
                    .await
                {
                    // UNKNOWN outcome: retain the intent for the next
                    // folder-sync replay to reconcile.
                    tracing::warn!(error = %e, "FolderDelete: CalDAV collection delete failed");
                    prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                    return FolderMutationResult::status(6);
                }
                destroyed_ids.push(folder.server_id.clone());
            }
            _ => {
                prune_destroyed_folder_ids(state, owner, &destroyed_ids).await;
                return FolderMutationResult::status(4);
            }
        }
    }

    // Backend objects are gone; prune the mirror and journal a Delete for each
    // removed ServerId in ONE transaction. Success is returned only once every
    // journal row is durable, so an already-primed device can always learn
    // about the removal. `removed_ids` is EXACTLY the set of folders whose
    // backend destroy succeeded — a folder skipped because it was moved out of
    // the subtree during the walk is NOT pruned (it is still live).
    let removed_ids: Vec<String> = destroyed_ids.clone();
    // Each id's prune intent was already recorded durably BEFORE its destroy
    // above; this upsert is an idempotent backstop (ON CONFLICT DO NOTHING) so a
    // failed mirror is still replayed by the next folder-sync read
    // (`FolderSync`/`GetHierarchy`). `delete_folders_journaled` clears the rows
    // it prunes, so a recorded-then-pruned id leaves no residue.
    if let Err(e) = state
        .storage
        .record_pending_folder_prunes(owner, &removed_ids)
        .await
    {
        tracing::warn!(error = %e, "FolderDelete: failed to record the deferred folder-map prune");
    }
    if let Err(e) = state
        .storage
        .delete_folders_journaled(owner, &removed_ids)
        .await
    {
        tracing::warn!(error = %e, "FolderDelete: failed to prune folder mappings");
        return FolderMutationResult::status(6);
    }
    FolderMutationResult {
        status: 1,
        server_id: None,
        removed_server_ids: removed_ids,
    }
}

/// Record and prune the `folder_map` rows of folders whose backend destroy
/// already succeeded before a subtree walk aborted. Best-effort: the ids are
/// first recorded durably (so a later folder-sync read can replay the prune),
/// then the direct prune + `folder-delete` journal runs. Used only on the abort
/// paths of [`delete_folder`], where the mailboxes are already gone from the
/// backend and a retry can no longer re-derive them.
async fn prune_destroyed_folder_ids(state: &Arc<AppState>, owner: &str, destroyed_ids: &[String]) {
    if destroyed_ids.is_empty() {
        return;
    }
    if let Err(e) = state
        .storage
        .record_pending_folder_prunes(owner, destroyed_ids)
        .await
    {
        tracing::warn!(error = %e, "FolderDelete: failed to record the deferred folder-map prune for a partial walk");
    }
    if let Err(e) = state
        .storage
        .delete_folders_journaled(owner, destroyed_ids)
        .await
    {
        tracing::warn!(error = %e, "FolderDelete: failed to prune folder mappings for a partial walk");
    }
}

/// Whether two reads of a folder mapping describe the SAME backend resource.
/// The EAS ServerId alone is not enough: a CalDAV folder's ServerId is its
/// deterministic collection href, so a delete-and-recreate with the same
/// display name reuses the ServerId for a different collection.
fn same_folder_resource(a: &FolderRow, b: &FolderRow) -> bool {
    a.backend_kind == b.backend_kind
        && a.backend_id == b.backend_id
        && a.folder_type == b.folder_type
        && a.display_name == b.display_name
        && a.parent_id == b.parent_id
}

/// True when `server_id` is still a descendant of `root_server_id` in the
/// CURRENT folder map. A concurrent move (which updates `folder_map` under the
/// target folder's mutation lock) may have reparented a folder OUT of the
/// subtree since the snapshot was taken; destroying it then would delete a live
/// folder the user moved elsewhere. Walks the parent chain from `server_id` to
/// the root using a FRESH read; a chain that never reaches the root — or hits a
/// missing row — is no longer part of the subtree. A cycle (corrupt data) is
/// treated as "not within" so the delete aborts rather than looping.
async fn folder_is_within_subtree(
    state: &Arc<AppState>,
    owner: &str,
    root_server_id: &str,
    server_id: &str,
) -> crate::error::Result<bool> {
    state
        .storage
        .folder_is_within_subtree(owner, root_server_id, server_id)
        .await
}

/// Reconcile the owner's outstanding `pending_folder_prune` intents against the
/// LIVE JMAP mailbox set and replay only the CONFIRMED deletions (prune +
/// `folder-delete`), preserving the mapping of any folder the backend still
/// holds.
///
/// A pending intent is recorded BEFORE its destroy so a crash mid-destroy still
/// leaves a work list; that means a row can name a folder whose destroy is
/// still in flight or was refused. Draining such a row blindly would strand a
/// LIVE folder (EAS would stop advertising a folder that still exists), so this
/// resolves each id against the complete live hierarchy first (see
/// [`Storage::reconcile_pending_folder_prunes`]).
///
/// FAIL-CLOSED: when the live set cannot be established — no JMAP client, or a
/// `Mailbox/query` failure — nothing is pruned and every intent is left in
/// place for a later read to reconcile. Best-effort at the call site: a failure
/// never blocks the primary folder-sync work.
pub(crate) async fn reconcile_deferred_folder_prunes(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
) {
    let pending = match state.storage.list_pending_folder_prunes(owner).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "folder prune reconcile: failed to list pending intents");
            return;
        }
    };
    if pending.is_empty() {
        return;
    }
    // Serialize the whole read-then-prune with every hierarchy-SHAPE mutation
    // (`Storage::lock_folder_tree`): a folder RE-CREATED between the live-set
    // read below and the prune would otherwise be classified against the older
    // live set and its fresh mapping deleted. `create_folder`, `delete_folder`
    // and every reparent hold this same lock, so a captured candidate can never
    // change identity underneath the prune. Taken only when an intent actually
    // exists, so the ordinary GetHierarchy/FolderSync path never blocks.
    let _tree_guard = state.storage.lock_folder_tree(owner).await;
    // `pending` is the CANDIDATE set: captured BEFORE any live query and passed
    // through unchanged. A concurrent request can record a NEW intent (and
    // create its mailbox/collection) while a query below is in flight;
    // classifying that newer intent against the older live set would treat a
    // just-created folder as absent and prune its mapping. Only the captured
    // candidates are reconciled; newer intents are left for the next reconcile.
    //
    // Split intents by backend kind: JMAP mailboxes are reconciled against the
    // live JMAP hierarchy, CalDAV collections against the live CalDAV state.
    // A CalDAV collection href never appears in JMAP `Mailbox/query`, so
    // reconciling it there would treat a live collection as deleted and strand
    // its events. Load the folder map once to classify each intent.
    let rows = match state.storage.list_folders(owner).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "folder prune reconcile: failed to list folder map");
            return;
        }
    };
    let by_id: std::collections::HashMap<&str, &FolderRow> =
        rows.iter().map(|r| (r.server_id.as_str(), r)).collect();

    let mut jmap_pending: Vec<String> = Vec::new();
    let mut caldav_pending: Vec<String> = Vec::new();
    let mut unmapped: Vec<String> = Vec::new();
    for id in &pending {
        match by_id.get(id.as_str()) {
            Some(row) if row.backend_kind == "caldav" => caldav_pending.push(id.clone()),
            Some(_) => jmap_pending.push(id.clone()),
            // No mapping row means the prune this intent was waiting on already
            // happened (or never had a mapping): there is nothing to reconcile
            // and — with no mapping — no `folder-delete` to journal. DRAIN the
            // record under the tree lock so it is not re-read on every
            // FolderSync forever.
            None => unmapped.push(id.clone()),
        }
    }
    if !unmapped.is_empty() {
        tracing::debug!(
            count = unmapped.len(),
            "folder prune reconcile: draining intents whose mapping is already gone"
        );
        if let Err(e) = state
            .storage
            .clear_pending_folder_prunes(owner, &unmapped)
            .await
        {
            tracing::warn!(
                error = %e,
                "folder prune reconcile: failed to drain unmapped intents"
            );
        }
    }

    // Reconcile JMAP intents against the live JMAP mailbox set. An id the
    // backend still holds keeps its intent; an id the backend no longer holds
    // is pruned and journaled as `folder-delete`. A missing JMAP client leaves
    // only the JMAP intents unresolved — the CalDAV branch below must still
    // run, or a CalDAV-only deployment would never journal its deletions.
    if !jmap_pending.is_empty() {
        match state.jmap_client.clone() {
            Some(jmap) => match jmap.query_all_mailboxes(owner, password).await {
                Ok(result) => {
                    let live: std::collections::HashSet<String> = result
                        .mailboxes
                        .iter()
                        .filter_map(|m| m.id.clone())
                        .collect();
                    if let Err(e) = state
                        .storage
                        .reconcile_pending_folder_prunes(owner, &jmap_pending, &live)
                        .await
                    {
                        tracing::warn!(
                            error = %e,
                            "folder prune reconcile: failed to reconcile JMAP intents"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        owner = %owner,
                        "folder prune reconcile: Mailbox/query failed; leaving JMAP intents unresolved"
                    );
                }
            },
            None => tracing::warn!(
                owner = %owner,
                "folder prune reconcile: no JMAP client; leaving JMAP intents unresolved"
            ),
        }
    }

    // Reconcile CalDAV intents against the live CalDAV collection set. A
    // collection whose `DELETE` failed while the collection remained live must
    // keep its mapping — pruning it would make EAS stop advertising a folder
    // whose events still exist. Only collections confirmed absent from CalDAV
    // are pruned and journaled. An href seen in the PROPFIND multistatus but
    // whose resourcetype could not be confirmed (per-property failure) is
    // *ambiguous*: it must not be treated as proof of absence, and its intent
    // is retained.
    if !caldav_pending.is_empty() {
        let Ok(caldav) = state.caldav() else {
            tracing::warn!(
                owner = %owner,
                "folder prune reconcile: no CalDAV client; leaving CalDAV intents unresolved"
            );
            return;
        };
        let (confirmed, all_seen) = match caldav
            .find_user_calendars_with_ambiguity(owner, password.expose_secret())
            .await
        {
            Ok((c, a)) => (c, a),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    owner = %owner,
                    "folder prune reconcile: CalDAV PROPFIND failed; leaving CalDAV intents unresolved"
                );
                return;
            }
        };
        // `confirmed` hrefs are calendars the server authoritatively reported
        // as calendar collections. Build the live set from confirmed only.
        // Normalize both sides into one canonical form: path-only, then
        // percent-encode to match how `folder_map.backend_id` entries are stored
        // (already-escaped hrefs are NOT re-encoded — `utf8_percent_encode`
        // leaves `%XX` sequences intact).
        let live: std::collections::HashSet<String> = confirmed
            .into_iter()
            .map(|href| {
                let path = reqwest::Url::parse(&href)
                    .ok()
                    .map(|u| u.path().trim_end_matches('/').to_string())
                    .unwrap_or_else(|| href.trim_end_matches('/').to_string());
                crate::storage::normalize_caldav_path(&path)
            })
            .collect();
        // `ambiguous` hrefs were seen in the multistatus but their
        // resourcetype could not be confirmed. Their absence from `confirmed`
        // must NOT be treated as proof they are gone; retain their intents.
        let ambiguous: std::collections::HashSet<String> = all_seen
            .into_iter()
            .filter(|h| {
                !live.contains(&crate::storage::normalize_caldav_path(
                    &reqwest::Url::parse(h)
                        .ok()
                        .map(|u| u.path().trim_end_matches('/').to_string())
                        .unwrap_or_else(|| h.trim_end_matches('/').to_string()),
                ))
            })
            .map(|href| {
                let path = reqwest::Url::parse(&href)
                    .ok()
                    .map(|u| u.path().trim_end_matches('/').to_string())
                    .unwrap_or_else(|| href.trim_end_matches('/').to_string());
                crate::storage::normalize_caldav_path(&path)
            })
            .collect();
        // Only prune intents whose hrefs are absent from the confirmed live set
        // AND not ambiguous (seen in the multistatus but unconfirmed).
        // Ambiguous hrefs retain their intent; a follow-up reconciliation can
        // retry once the backend returns authoritative resourcetype data.
        let prunable: Vec<String> = caldav_pending
            .iter()
            .filter(|id| !ambiguous.contains(&normalize_caldav_path(id)))
            .cloned()
            .collect();
        if let Err(e) = state
            .storage
            .reconcile_pending_folder_prunes(owner, &prunable, &live)
            .await
        {
            tracing::warn!(
                error = %e,
                "folder prune reconcile: failed to reconcile CalDAV intents"
            );
        }
    }
}

/// The target folder and every descendant, ordered deepest-first (children
/// before parents) so a backend destroy never hits a parent that still has a
/// child.
/// One target of a FolderDelete walk.
struct DeleteSubtreeEntry {
    /// The EAS mapping row when the folder is part of the MAPPED subtree: it
    /// drives the mirror revalidation, the `folder-delete` journal row and the
    /// mapping prune.
    row: Option<FolderRow>,
    /// An owner mapping resolved by BACKEND id for a backend-only descendant
    /// (the mirror's parent chain missed it, e.g. after a backend-side move).
    /// It is destroyed with its parent like any other backend-only child, then
    /// journaled and pruned so the client learns about the removal and no stale
    /// mapping outlives the mailbox. `None` for a descendant the gateway never
    /// mapped: nothing to journal, nothing to prune.
    stale_mapping: Option<FolderRow>,
    backend_id: String,
    /// Distance below the delete root (0 = the root itself).
    depth: usize,
}

/// Enumerate every target of a FolderDelete, deepest-first.
///
/// The mirror (`folder_map`) is NOT the system of record: a sub-folder another
/// client created through JMAP/IMAP/EWS exists in the backend hierarchy without
/// a mapping row, and a parent cannot be destroyed while it still has children.
/// The walk therefore unions the mapped subtree with the JMAP mailbox subtree;
/// backend-only entries are destroyed but never journaled, and a SYSTEM mailbox
/// (non-empty `role`) is never destroyed by a side effect.
async fn collect_delete_subtree(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    root_server_id: &str,
) -> crate::error::Result<Vec<DeleteSubtreeEntry>> {
    let mapped = collect_folder_subtree(state, owner, root_server_id).await?;
    // Cloned out so `mapped` can be moved into the entries below.
    let root_row = mapped
        .iter()
        .find(|r| r.server_id == root_server_id)
        .cloned();
    let mapped_len = mapped.len();
    let mut entries: Vec<DeleteSubtreeEntry> = mapped
        .into_iter()
        .enumerate()
        .map(|(idx, row)| DeleteSubtreeEntry {
            backend_id: row.backend_id.clone(),
            depth: mapped_len - idx,
            row: Some(row),
            stale_mapping: None,
        })
        .collect();

    // Only a JMAP mail subtree can hold descendants the mirror does not know:
    // a CalDAV collection is a leaf.
    let Some(root_row) = root_row else {
        return Ok(entries);
    };
    if root_row.backend_kind != "jmap" {
        return Ok(entries);
    }
    let Some(jmap) = state.jmap_client.clone() else {
        // No client: the mirror walk stands. The backend then refuses a parent
        // that still has children, which the client sees as a retryable error.
        return Ok(entries);
    };
    let mailboxes = match jmap.query_all_mailboxes(owner, password).await {
        Ok(list) => list.mailboxes,
        // FAIL CLOSED. The authoritative enumeration is what proves a mapped
        // descendant is still INSIDE the subtree: the mirror cannot see that
        // another client moved a sub-folder out, and destroying it anyway would
        // delete that folder (and, with `onDestroyRemoveEmails`, its mail).
        // A retryable Status 6 makes the client retry once the backend is
        // readable again, which is the safe outcome for a destructive command.
        Err(e) => {
            tracing::warn!(
                error = %e,
                "FolderDelete: failed to read the backend mailbox hierarchy; not destroying"
            );
            return Err(crate::error::GatewayError::Protocol {
                context: format!("mailbox hierarchy unavailable: {e}"),
                source: None,
            });
        }
    };

    // ONE index of the backend hierarchy, reused by the depth walk, the
    // inventory check and the role lookup. Rescanning every mailbox per visited
    // parent made the walk O(depth × mailboxes).
    let mut children: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    let mut roles: std::collections::HashMap<&str, Option<&str>> = std::collections::HashMap::new();
    let mut inventory: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for mb in &mailboxes {
        let Some(id) = mb.id.as_deref() else { continue };
        inventory.insert(id);
        roles.insert(id, mb.role.as_deref());
        if let Some(parent) = mb.parent_id.as_deref() {
            children.entry(parent).or_default().push(id);
        }
    }

    // Depth of every mailbox below the delete root, following `parentId`.
    let mut depth_of: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    depth_of.insert(root_row.backend_id.as_str(), 0);
    let mut frontier: Vec<&str> = vec![root_row.backend_id.as_str()];
    while let Some(parent) = frontier.pop() {
        let parent_depth = depth_of[parent];
        let Some(kids) = children.get(parent) else {
            continue;
        };
        for id in kids {
            if depth_of.contains_key(id) {
                continue;
            }
            depth_of.insert(id, parent_depth + 1);
            frontier.push(id);
        }
    }
    // Every owner mapping, consulted by the moved-out reparent below and by the
    // backend-only descendant resolution at the end.
    let owner_rows = state.storage.list_folders(owner).await?;
    let by_backend: std::collections::HashMap<&str, &FolderRow> = owner_rows
        .iter()
        .map(|r| (r.backend_id.as_str(), r))
        .collect();
    // The inventory above is COMPLETE (the walk paged to `total`), so a mapped
    // folder the inventory knows but the walk cannot reach is no longer inside
    // the subtree: another client moved it elsewhere. Destroying it would delete
    // a live folder the user still owns, so it is dropped from the walk. A
    // mapping the inventory does NOT know is kept: it is either already gone
    // (the destroy reports `notFound`, the desired end state) or invisible to
    // this read — never evidence of being outside.
    let mut moved_out: Vec<FolderRow> = Vec::new();
    entries.retain(|e| {
        let keep = !inventory.contains(e.backend_id.as_str())
            || depth_of.contains_key(e.backend_id.as_str());
        if !keep && let Some(row) = e.row.clone() {
            moved_out.push(row);
        }
        keep
    });
    // A mailbox that carries a JMAP ROLE is a distinguished folder (Inbox, Sent,
    // Drafts, Trash, Junk, Archive, …) and must never be destroyed as a side
    // effect of deleting a user folder — including through a `folder_map` row
    // that a stale mirror still points at it. Check the MAPPED walk (after the
    // moved-out entries are dropped, so a role-bearing folder the user moved
    // elsewhere cannot block the delete) BEFORE anything is destroyed: a subtree
    // that contains a protected mailbox is rejected with NOTHING removed.
    if let Some(protected) = entries
        .iter()
        .find(|e| {
            roles
                .get(e.backend_id.as_str())
                .copied()
                .flatten()
                .is_some_and(|r| !r.is_empty())
        })
        .map(|e| e.backend_id.clone())
    {
        tracing::warn!(
            backend_id = %protected,
            "FolderDelete: the delete subtree contains a system mailbox; not destroying"
        );
        return Err(crate::error::GatewayError::Protocol {
            context: format!("subtree contains the system mailbox {protected}"),
            source: None,
        });
    }
    // A moved-out mapped folder keeps its mapping, but its stored ParentId still
    // names a folder that is about to be destroyed — the client would be left
    // holding a folder under a parent it no longer has. Re-anchor it to its REAL
    // backend parent (a mapped folder's EAS id, a system folder's distinguished
    // id, else the hierarchy root) BEFORE anything is destroyed.
    if !moved_out.is_empty() {
        let mut parent_of: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for mb in &mailboxes {
            if let (Some(id), Some(parent)) = (mb.id.as_deref(), mb.parent_id.as_deref()) {
                parent_of.insert(id, parent);
            }
        }
        for row in &moved_out {
            let eas_parent = match parent_of.get(row.backend_id.as_str()).copied() {
                Some(actual) => by_backend
                    .get(actual)
                    .map(|r| r.server_id.clone())
                    .or_else(|| {
                        roles
                            .get(actual)
                            .copied()
                            .flatten()
                            .and_then(eas_folder_id_for_role)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "0".to_string()),
                // Top-level in the backend: the EAS hierarchy root.
                None => "0".to_string(),
            };
            if eas_parent != row.parent_id
                && let Err(e) = state
                    .storage
                    .update_folder_journaled(owner, &row.server_id, Some(&eas_parent), None)
                    .await
            {
                // The mapping would name a destroyed parent: fail closed
                // BEFORE any destroy so nothing is removed yet.
                return Err(crate::error::GatewayError::Protocol {
                    context: format!(
                        "failed to re-anchor the folder {} moved out of the delete subtree: {e}",
                        row.server_id
                    ),
                    source: None,
                });
            }
        }
    }
    // Mapped entries take the backend depth when the backend still knows them,
    // so a mailbox reparented under a backend-only parent is destroyed first.
    for entry in &mut entries {
        if let Some(depth) = depth_of.get(entry.backend_id.as_str()) {
            entry.depth = *depth;
        }
    }
    let known: std::collections::HashSet<String> =
        entries.iter().map(|e| e.backend_id.clone()).collect();
    // A backend-only descendant may still HAVE an owner mapping the mirror walk
    // missed (its stored parent chain no longer reaches the delete root, e.g.
    // after a backend-side move). Resolve every discovered id against ALL owner
    // mappings so the destroy journals its `folder-delete` and prunes the stale
    // row instead of leaving a mapping that points at a destroyed mailbox.
    let discovered: Vec<(&str, usize)> = depth_of
        .iter()
        .map(|(id, depth)| (*id, *depth))
        .filter(|(id, _)| !known.contains(*id))
        .collect();
    for (id, depth) in discovered {
        if roles
            .get(id)
            .copied()
            .flatten()
            .is_some_and(|r| !r.is_empty())
        {
            // Same rule as the mapped walk: a system mailbox under the delete
            // root blocks the whole command. Skipping it would destroy its
            // parent (and mail the user never asked to lose) and then fail
            // halfway through the subtree.
            tracing::warn!(
                backend_id = id,
                "FolderDelete: the delete subtree contains a system mailbox; not destroying"
            );
            return Err(crate::error::GatewayError::Protocol {
                context: format!("subtree contains the system mailbox {id}"),
                source: None,
            });
        }
        entries.push(DeleteSubtreeEntry {
            row: None,
            stale_mapping: by_backend.get(id).map(|r| (*r).clone()),
            backend_id: id.to_string(),
            depth,
        });
    }
    // Deepest first; the root (depth 0) is always last.
    entries.sort_by_key(|a| std::cmp::Reverse(a.depth));
    Ok(entries)
}

async fn collect_folder_subtree(
    state: &Arc<AppState>,
    owner: &str,
    root_server_id: &str,
) -> crate::error::Result<Vec<FolderRow>> {
    let rows = state.storage.list_folders(owner).await?;
    let by_id: std::collections::HashMap<&str, &FolderRow> =
        rows.iter().map(|r| (r.server_id.as_str(), r)).collect();
    let mut children: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for row in &rows {
        children
            .entry(row.parent_id.as_str())
            .or_default()
            .push(row.server_id.as_str());
    }
    // Depth-first post-order (children before their parent) via an explicit
    // worklist of `(id, expanded)` entries.
    let mut out: Vec<FolderRow> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut worklist: Vec<(&str, bool)> = vec![(root_server_id, false)];
    while let Some((id, expanded)) = worklist.pop() {
        if expanded {
            if let Some(row) = by_id.get(id) {
                out.push((*row).clone());
            }
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        worklist.push((id, true));
        if let Some(kids) = children.get(id) {
            for kid in kids {
                worklist.push((kid, false));
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// FolderUpdate ([MS-ASCMD] §2.2.1.6)
// ---------------------------------------------------------------------------

/// Rename and/or move a user-created folder.
pub async fn update_folder(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    server_id: &str,
    parent_id: &str,
    display_name: &str,
) -> FolderMutationResult {
    let server_id = server_id.trim();
    let display_name = display_name.trim();
    if server_id.is_empty() {
        return FolderMutationResult::status(10);
    }
    // [MS-ASCMD] §2.2.1.6: updating a special system folder is Status 2.
    if is_system_folder_id(server_id) {
        return FolderMutationResult::status(2);
    }
    let row = match state.storage.get_folder(owner, server_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return FolderMutationResult::status(4),
        Err(e) => {
            tracing::warn!(error = %e, "FolderUpdate: folder lookup failed");
            return FolderMutationResult::status(6);
        }
    };

    // Serialize the WHOLE read-validate-mutate-mirror sequence for this folder
    // over EVERY front door (EAS, EWS, MAPI) via `Storage::lock_folder_mutation`.
    // Acquiring the lock BEFORE re-reading the row is what makes the
    // `display_name`/`parent_id` derivation race-free: two concurrent renames of
    // the same folder could otherwise both read the OLD name and one would
    // classify a requested rename back to the original as "unchanged" (no-op),
    // reporting success while the backend kept the other rename. The lock is
    // held across the backend call AND the mirror below.
    //
    // The per-OWNER TREE lock is taken FIRST (see `Storage::lock_folder_tree`):
    // a FolderUpdate can REPARENT the folder, which is a hierarchy-SHAPE change
    // that a concurrent recursive FolderDelete's revalidate-then-destroy walk
    // cannot observe through the per-folder lock. Lock order is always
    // tree → per-folder (the delete holds the tree lock while taking a
    // per-folder lock per node, so the reverse order would deadlock).
    let _tree_guard = state.storage.lock_folder_tree(owner).await;
    let _folder_guard = state
        .storage
        .lock_folder_mutation(owner, &row.backend_id)
        .await;
    // Re-read under the lock: a concurrent mutation may have changed the row
    // (rename, move, or delete) between the lookup above and the lock.
    let row = match state.storage.get_folder(owner, server_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return FolderMutationResult::status(4),
        Err(e) => {
            tracing::warn!(error = %e, "FolderUpdate: folder lookup failed");
            return FolderMutationResult::status(6);
        }
    };

    let parent_id = if parent_id.trim().is_empty() {
        row.parent_id.clone()
    } else {
        parent_id.trim().to_string()
    };

    // A FolderUpdate with no explicit DisplayName keeps the folder's current
    // mapped name (a move-only update preserves the stored name). Validation
    // (reserved names, length, sibling collision) only applies when the client
    // actually sends a new DisplayName — i.e. a rename request.
    let display_name = if display_name.trim().is_empty() {
        row.display_name.clone()
    } else {
        let dn = display_name.trim().to_string();
        if is_system_folder_name(&dn) {
            return FolderMutationResult::status(2);
        }
        if dn.chars().count() > 64 {
            return FolderMutationResult::status(10);
        }
        dn
    };
    match state.storage.list_folders(owner).await {
        Ok(rows) => {
            if rows.iter().any(|r| {
                r.server_id != row.server_id
                    && r.parent_id == parent_id
                    && r.display_name.eq_ignore_ascii_case(&display_name)
            }) {
                return FolderMutationResult::status(2);
            }
            // A move into the folder itself, or into one of its own
            // descendants, would create a cycle: the whole subtree becomes
            // unreachable from the root and every later hierarchy walk depends on
            // a cycle guard. Reject it as an invalid parent (10) BEFORE the
            // backend is touched.
            if parent_id != row.parent_id && parent_id != "0" {
                let mut cur = parent_id.clone();
                for _ in 0..=rows.len() {
                    if cur == row.server_id {
                        return FolderMutationResult::status(10);
                    }
                    match rows.iter().find(|r| r.server_id == cur) {
                        Some(r) => cur = r.parent_id.clone(),
                        None => break,
                    }
                }
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderUpdate: failed to list existing folders");
            return FolderMutationResult::status(6);
        }
    }

    match row.backend_kind.as_str() {
        "jmap" => update_mail_folder(state, owner, password, &row, &parent_id, &display_name).await,
        // A CalDAV collection rename keeps the stored ServerId (href) stable and
        // only refreshes the collection's own displayname plus the persisted
        // DisplayName. CalDAV collections are top-level only, so a requested
        // move to a different parent is rejected rather than silently ignored.
        "caldav" => {
            if parent_id != row.parent_id {
                return FolderMutationResult::status(5);
            }
            rename_caldav_folder(state, owner, password, &row, &display_name).await
        }
        _ => FolderMutationResult::status(4),
    }
}

async fn update_mail_folder(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    row: &FolderRow,
    parent_id: &str,
    display_name: &str,
) -> FolderMutationResult {
    let Some(jmap) = state.jmap_client.clone() else {
        return FolderMutationResult::status(6);
    };
    let account_id = match jmap.get_account_id(owner, password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "FolderUpdate: JMAP account lookup failed");
            return FolderMutationResult::status(6);
        }
    };
    // Resolve the target parent (None = "unchanged").
    let jmap_parent: Option<Option<String>> = if parent_id == row.parent_id {
        None
    } else {
        match parent_id {
            "0" => Some(None),
            id if is_system_folder_id(id) => {
                match system_email_folder_mailbox_id(&jmap, &account_id, id, owner, password).await
                {
                    SystemFolderMailbox::Resolved(m) => Some(Some(m)),
                    SystemFolderMailbox::Absent => return FolderMutationResult::status(5),
                    SystemFolderMailbox::Error => {
                        tracing::warn!(
                            collection_id = id,
                            "FolderUpdate: system parent mailbox lookup failed"
                        );
                        return FolderMutationResult::status(6);
                    }
                }
            }
            id => match state.storage.get_folder(owner, id).await {
                Ok(Some(r)) if r.backend_kind == "jmap" => Some(Some(r.backend_id)),
                Ok(_) => return FolderMutationResult::status(5),
                Err(e) => {
                    tracing::warn!(error = %e, "FolderUpdate: parent lookup failed");
                    return FolderMutationResult::status(6);
                }
            },
        }
    };
    // A rename is sent whenever the name differs at all — including a
    // case-only change (`Foo` → `foo`), which `eq_ignore_ascii_case` would
    // swallow while the local map still recorded the new name, desynchronizing
    // the stored DisplayName from the backend mailbox name.
    let rename = (row.display_name != display_name).then_some(display_name);
    // The per-folder mutation lock is held by `update_folder` for the WHOLE
    // read-validate-mutate-mirror sequence (see there), so the backend call and
    // the mirror below cannot interleave with a concurrent mutation.
    match jmap
        .update_mailbox(
            &account_id,
            &row.backend_id,
            rename,
            jmap_parent.as_ref().map(|p| p.as_deref()),
            owner,
            password,
        )
        .await
    {
        Ok(true) => {
            // Persist ONLY the fields this update actually changed, via the
            // targeted `update_folder_journaled`: a whole-row upsert would
            // restore the parent snapshot read before the JMAP call (so a
            // concurrent EWS move of the same folder would be reverted) and
            // could resurrect a mapping a concurrent delete removed. A field
            // equal to the stored value is left untouched; `Ok(false)` means
            // the row vanished (or nothing changed) and must NOT be recreated.
            let new_parent = (parent_id != row.parent_id).then_some(parent_id);
            let new_name = (row.display_name != display_name).then_some(display_name);
            match state
                .storage
                .update_folder_journaled(owner, &row.server_id, new_parent, new_name)
                .await
            {
                Ok(true) => {}
                Ok(false) => tracing::warn!(
                    server_id = %row.server_id,
                    "FolderUpdate: folder mapping vanished (or was a no-op) before the mirror"
                ),
                Err(e) => {
                    tracing::warn!(error = %e, "FolderUpdate: failed to persist folder mapping");
                    return FolderMutationResult::status(6);
                }
            }
            FolderMutationResult::status(1)
        }
        Ok(false) => {
            // The backend did not report the mailbox as updated; do not persist
            // the requested name/parent as though it had been applied.
            tracing::warn!("FolderUpdate: Mailbox/set reported no update for the mailbox");
            FolderMutationResult::status(6)
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderUpdate: JMAP Mailbox/set update failed");
            FolderMutationResult::status(6)
        }
    }
}

async fn rename_caldav_folder(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    row: &FolderRow,
    display_name: &str,
) -> FolderMutationResult {
    let Ok(caldav) = state.caldav() else {
        return FolderMutationResult::status(6);
    };
    // The per-folder mutation lock is held by `update_folder` for the WHOLE
    // read-validate-mutate-mirror sequence (see there), so the PROPPATCH and the
    // mirror below cannot interleave with a concurrent mutation.
    if let Err(e) = caldav
        .set_collection_displayname(
            &row.backend_id,
            display_name,
            owner,
            password.expose_secret(),
        )
        .await
    {
        tracing::warn!(error = %e, "FolderUpdate: PROPPATCH displayname failed");
        return FolderMutationResult::status(6);
    }
    // A CalDAV collection rename never moves the parent, so persist only the
    // DisplayName via the targeted `update_folder_journaled`. A whole-row
    // upsert would restore the pre-PROPPATCH snapshot and could resurrect a
    // mapping a concurrent delete removed.
    let new_name = (row.display_name != display_name).then_some(display_name);
    match state
        .storage
        .update_folder_journaled(owner, &row.server_id, None, new_name)
        .await
    {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            server_id = %row.server_id,
            "FolderUpdate: folder mapping vanished (or was a no-op) before the mirror"
        ),
        Err(e) => {
            tracing::warn!(error = %e, "FolderUpdate: failed to persist folder mapping");
            return FolderMutationResult::status(6);
        }
    }
    FolderMutationResult::status(1)
}

// ---------------------------------------------------------------------------
// Wire helpers (shared by the EAS handlers)
// ---------------------------------------------------------------------------

/// Render a `FolderCreate` response ([MS-ASCMD] §6.10): `<Status>` followed
/// by an optional `<SyncKey>` and `<ServerId>`.
pub fn render_create_response(result: &FolderMutationResult, sync_key: &str) -> String {
    match &result.server_id {
        Some(server_id) => format!(
            r#"<?xml version="1.0" encoding="utf-8"?><FolderCreate xmlns="FolderHierarchy:"><Status>{}</Status><SyncKey>{}</SyncKey><ServerId>{}</ServerId></FolderCreate>"#,
            result.status,
            xml_escape(sync_key),
            xml_escape(server_id),
        ),
        None => format!(
            r#"<?xml version="1.0" encoding="utf-8"?><FolderCreate xmlns="FolderHierarchy:"><Status>{}</Status></FolderCreate>"#,
            result.status,
        ),
    }
}

/// Render a `FolderDelete`/`FolderUpdate` response ([MS-ASCMD] §6.12/§6.17):
/// `<Status>` followed by a `<SyncKey>` ONLY on success. §2.2.3.181.1: "If the
/// FolderCreate command, FolderDelete command, or FolderUpdate command is not
/// successful, the server MUST NOT return a SyncKey element."
pub fn render_status_response(root: &str, result: &FolderMutationResult, sync_key: &str) -> String {
    if result.status != 1 {
        return format!(
            r#"<?xml version="1.0" encoding="utf-8"?><{root} xmlns="FolderHierarchy:"><Status>{}</Status></{root}>"#,
            result.status,
        );
    }
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><{root} xmlns="FolderHierarchy:"><Status>{}</Status><SyncKey>{}</SyncKey></{root}>"#,
        result.status,
        xml_escape(sync_key),
    )
}

/// The `(ServerId, ParentId, DisplayName, Type)` tuple of a user-created
/// folder, the EAS wire shape shared by FolderSync and GetHierarchy.
pub fn folder_wire_tuple(row: &FolderRow) -> (String, String, String, i64) {
    (
        row.server_id.clone(),
        row.parent_id.clone(),
        row.display_name.clone(),
        row.folder_type,
    )
}

/// The SyncKey the FolderSync command uses for the folder hierarchy. The
/// folder-mutation responses echo this key so a client that just mutated the
/// hierarchy keeps its FolderSync key coherent.
pub async fn current_hierarchy_sync_key(
    state: &Arc<AppState>,
    owner: &str,
    device_id: &str,
) -> String {
    let collection_id = crate::eas::scoped_collection_id("folderhierarchy", device_id);
    match state.storage.get_sync_key(owner, &collection_id).await {
        Ok(Some((key, _))) => key,
        _ => "0".to_string(),
    }
}

/// Whether the `SyncKey` a folder-mutation command supplied matches this
/// device's stored folder-hierarchy key ([MS-ASCMD] §2.2.3.181.1). The server
/// MUST reject a mismatched key with Status 9 rather than apply the mutation
/// (an obsolete key means the client's hierarchy view is out of date).
///
/// `"0"` is accepted ONLY when the device has NO stored hierarchy key: a client
/// that has never synced the hierarchy is allowed to create its first folder
/// (the `FolderSync` prime path). A device that ALREADY holds a key (it primed,
/// or made an earlier mutation) that supplies `"0"` is a STALE client — the
/// value does not match its stored key, so it is rejected with Status 9 rather
/// than applied against an out-of-date hierarchy view.
///
/// A storage READ failure is NOT a mismatch: answering Status 9 would tell the
/// client to re-prime AND drop the mutation it just issued. It is reported as
/// [`FolderSyncKeyVerdict::Unavailable`] so the caller answers a RETRYABLE
/// server error and the client repeats the command.
pub async fn folder_sync_key_matches(
    state: &Arc<AppState>,
    owner: &str,
    device_id: &str,
    supplied: &str,
) -> FolderSyncKeyVerdict {
    let supplied = supplied.trim();
    let collection_id = crate::eas::scoped_collection_id("folderhierarchy", device_id);
    match state.storage.get_sync_key(owner, &collection_id).await {
        // A primed device: the supplied key must match the stored one, INCLUDING
        // `"0"` — a stale client re-sending `"0"` is a mismatch (Status 9).
        Ok(Some((stored, _))) => {
            if stored.as_bytes().ct_eq(supplied.as_bytes()).into() {
                FolderSyncKeyVerdict::Match
            } else {
                FolderSyncKeyVerdict::Mismatch
            }
        }
        // No stored hierarchy key: the device has never synced. The prime key
        // `"0"` is accepted; any other key is unknown and rejected.
        Ok(None) => {
            if supplied == "0" {
                FolderSyncKeyVerdict::Match
            } else {
                FolderSyncKeyVerdict::Mismatch
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "folder mutation: failed to read hierarchy sync key");
            FolderSyncKeyVerdict::Unavailable
        }
    }
}

/// Outcome of the folder-mutation `SyncKey` check (see
/// [`folder_sync_key_matches`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderSyncKeyVerdict {
    /// The supplied key is the device's current hierarchy key (or the device has
    /// never synced and supplied the prime key `"0"`).
    Match,
    /// The supplied key is obsolete: Status 9, the client re-primes.
    Mismatch,
    /// The stored key could not be read: a retryable server error, never a
    /// mismatch.
    Unavailable,
}

/// The `FolderHierarchy` status-code response for a folder-mutation command
/// whose supplied `SyncKey` did not match the stored key: Status 9
/// ([MS-ASCMD] §2.2.3.181.1). §2.2.3.181.1 forbids a `SyncKey` element on a
/// FAILED `FolderCreate`/`FolderDelete`/`FolderUpdate` ("If the … command is not
/// successful, the server MUST NOT return a SyncKey element"), so only the
/// Status is emitted; the client re-primes its hierarchy through `FolderSync`
/// (which itself answers a mismatched key with Status 9 + SyncKey 0 per
/// §2.2.3.181.2), not through this response.
pub fn invalid_folder_sync_key_response(root: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><{root} xmlns="FolderHierarchy:"><Status>9</Status></{root}>"#
    )
}

/// The retryable server-error response for a folder-mutation command whose
/// stored hierarchy key could not be read (Status 6). Like the Status 9 form it
/// carries NO `SyncKey` element: §2.2.3.181.1 forbids one on an unsuccessful
/// command, and the client must simply repeat the request.
pub fn folder_mutation_server_error_response(root: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><{root} xmlns="FolderHierarchy:"><Status>6</Status></{root}>"#
    )
}

/// After a successful folder mutation, rotate the mutating device's
/// folder-hierarchy SyncKey while PRESERVING its acknowledged watermark, so its
/// next FolderSync (which carries the new key) still receives every change it
/// has not yet seen. Returns the new key; on a persistence failure the previous
/// key is returned so the client can still make progress.
///
/// The watermark must NOT advance to the global journal head here. A change
/// another device journaled since this device's last FolderSync sits BELOW that
/// head; advancing past it would skip the change permanently (the device would
/// never receive its Add/Update/Delete until a full re-prime). Carrying the
/// device's own `seq:` token forward means the next FolderSync replays from the
/// last position it acknowledged — including the mutation it just made, which
/// is harmless and idempotent (a repeated Add/Update/Delete for a folder the
/// device already reflects).
///
/// A device with NO acknowledged watermark (no stored hierarchy state at all,
/// e.g. its first command was a FolderCreate) must NOT receive a nonzero key
/// carrying `seq:0`: the next FolderSync would treat that as an incremental
/// delta and render only the journal rows, omitting every default folder.
/// Answer the prime key `"0"` and persist nothing so the follow-up FolderSync
/// takes the full-prime branch and writes a proper key.
pub async fn rotate_hierarchy_sync_key(
    state: &Arc<AppState>,
    owner: &str,
    device_id: &str,
    expected_key: &str,
) -> String {
    let collection_id = crate::eas::scoped_collection_id("folderhierarchy", device_id);
    let (carried_key, carried_token) = match state.storage.get_sync_key(owner, &collection_id).await
    {
        Ok(Some((key, Some(token)))) => (key, token),
        // No stored watermark (or a stored key with no token): force a prime.
        Ok(_) => return "0".to_string(),
        Err(e) => {
            // A read failure must NOT be answered with a key the server could
            // not verify: the client re-primes its hierarchy instead (the stored
            // watermark is left untouched either way).
            tracing::warn!(
                error = %e,
                "FolderSync: failed to read hierarchy watermark for key rotation"
            );
            return "0".to_string();
        }
    };
    // Anchor the rotation to the key the request was VALIDATED against. If the
    // stored key has moved on, a concurrent request (e.g. a FolderSync that
    // computed its delta before this command's journal row existed) may have
    // consumed the watermark past the change just made; handing that key to the
    // client could make its next FolderSync skip the folder it was just told
    // about. Answer the re-prime signal instead and leave the watermark alone.
    if carried_key != expected_key.trim() {
        tracing::warn!(
            user = %owner,
            "FolderSync: hierarchy key changed after this command validated its SyncKey; asking the client to re-prime"
        );
        return "0".to_string();
    }
    let new_key = uuid::Uuid::new_v4().simple().to_string();
    // Compare-and-swap on the pair that was read: a concurrent FolderSync may
    // have advanced the watermark between the read and this write, and an
    // unconditional write would carry the OLD token over the new one — the
    // device would then skip every change in that window.
    match state
        .storage
        .replace_sync_key_if_unchanged(
            owner,
            &collection_id,
            &carried_key,
            Some(&carried_token),
            &new_key,
            Some(&carried_token),
        )
        .await
    {
        Ok(true) => new_key,
        Ok(false) => {
            tracing::warn!(
                user = %owner,
                "FolderSync: hierarchy watermark advanced during key rotation; asking the client to re-prime"
            );
            "0".to_string()
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderSync: failed to persist rotated hierarchy sync key");
            "0".to_string()
        }
    }
}

#[cfg(test)]
mod tests;
