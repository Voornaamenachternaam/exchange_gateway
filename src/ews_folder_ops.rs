//! EWS folder-management and user-configuration operations.
//!
//! Implements the folder-mutation and folder/config operations Classic Outlook
//! issues over EWS: `CreateFolder`, `UpdateFolder`, `MoveFolder`,
//! `CopyFolder`, `DeleteFolder`, `EmptyFolder`, `MarkAllItemsAsRead`,
//! `FindConversation`, `ExpandDL`, `GetUserRetentionPolicyTags`,
//! `GetSearchableMailboxes`, `GetSharingMetadata`, `GetSharingFolder`,
//! `RefreshSharingFolder`, `GetMessageTrackingReport`,
//! `SetUserConfiguration`, `UpdateUserConfiguration`,
//! `DeleteUserConfiguration`, `UploadItems` and `ExportItems`.
//!
//! Folder mutations are proxied to the Stalwart JMAP backend via
//! `Mailbox/set` (create/update/destroy) and `Email/set` (`copyFrom` for
//! copy, `destroy` for empty, `$seen` keyword for mark-read). This mirrors
//! the MAPI/HTTP folder ROP handlers in `src/mapi/handler.rs`, so both
//! protocols present and mutate the same folder tree.
//!
//! User-configuration objects (MS-OXWSUSRCFG) persist in the gateway's
//! local SQLite `user_config` table; `GetUserConfiguration` in `ews.rs`
//! consults the same store first, keeping the trio coherent.

use axum::{http::StatusCode, response::Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use secrecy::SecretString;
use serde_json::json;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::ews::{AuthContext, EwsAction, operation_error_response, owner_from_username, soap_ok};
use crate::ews_folders::{DistinguishedFolder, resolve_folder_id};
use crate::jmap::JmapClient;
use crate::models::AppState;
use crate::protocol_fixtures::{EWS_MSG_NS, EWS_TYPE_NS};
use crate::util::xml_escape;

// ---------------------------------------------------------------------------
// Small XML helpers (quick-xml event based, namespace-prefix agnostic)
// ---------------------------------------------------------------------------

/// First `attr` attribute value of the first element whose local name is `tag`.
pub(crate) fn first_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    doc.descendants()
        .find(|n| n.is_element() && n.tag_name().name() == tag)
        .and_then(|n| n.attribute(attr))
        .map(|s| s.to_string())
}

/// All `attr` attribute values of elements whose local name matches `tag`,
/// scoped to the first element named `container` when `container` is `Some`.
fn all_attrs(xml: &str, container: Option<&str>, tag: &str, attr: &str) -> Vec<String> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    let iter: Box<dyn Iterator<Item = roxmltree::Node<'_, '_>> + '_> = match container {
        Some(c) => {
            let Some(cont) = doc
                .descendants()
                .find(|n| n.is_element() && n.tag_name().name() == c)
            else {
                return Vec::new();
            };
            Box::new(cont.descendants())
        }
        None => Box::new(doc.descendants()),
    };
    iter.filter(|n| n.is_element() && n.tag_name().name() == tag)
        .filter_map(|n| n.attribute(attr).map(|s| s.to_string()))
        .collect()
}

// ---------------------------------------------------------------------------
// Folder-reference resolution
// ---------------------------------------------------------------------------

/// Result of resolving an EWS folder reference to a JMAP mailbox.
enum MailboxTarget {
    /// JMAP mailbox id, usable directly in JMAP calls.
    Id(String),
    /// The distinguished MsgFolderRoot: the root under which new top-level
    /// mailboxes are created/moved (JMAP `parentId = None`).
    MsgFolderRoot,
    /// A folder that is neither the root nor a mail folder (Calendar,
    /// Contacts, Tasks, Notes, Journal, Outbox): no JMAP mailbox maps to it
    /// and EWS folder operations must be rejected.
    NotAMailFolder,
    /// The reference could not be resolved at all (no such folder).
    NotFound,
}

/// Map a `DistinguishedFolder` to its JMAP mailbox role, if it is a mail
/// folder. `MsgFolderRoot`/`Outbox` and non-mail folders have no mapping.
///
/// EWS's `Outbox` purposefully does **not** alias the JMAP `sent`-role
/// mailbox — JMAP/Time-Zone backends have no Outbox mailbox, and letting
/// EWS operations that target Outbox quietly scribble on Sent Items would
/// be data corruption, not graceful degradation.
fn role_for_folder(f: DistinguishedFolder) -> Option<&'static str> {
    match f {
        DistinguishedFolder::Inbox => Some("inbox"),
        DistinguishedFolder::SentItems => Some("sent"),
        DistinguishedFolder::DeletedItems => Some("trash"),
        DistinguishedFolder::Drafts => Some("drafts"),
        DistinguishedFolder::JunkEmail => Some("junk"),
        // Outbox / MsgFolderRoot / Calendar / Contacts / Tasks / Notes / Journal
        _ => None,
    }
}

/// Resolve one folder reference. `explicit_id` is the `Id` attribute of a
/// `<t:FolderId>` element; `distinguished_id` the `Id` attribute of a
/// `<t:DistinguishedFolderId>` element. Exactly one is normally `Some`.
async fn resolve_mailbox_target(
    jmap: &JmapClient,
    account_id: &str,
    owner: &str,
    explicit_id: Option<&str>,
    distinguished_id: Option<&str>,
    username: &str,
    password: &SecretString,
) -> MailboxTarget {
    // 1. DistinguishedFolderId.
    if let Some(d) = distinguished_id {
        let parsed: Result<DistinguishedFolder, _> = d.parse();
        let Ok(df) = parsed else {
            return MailboxTarget::NotFound;
        };
        return mailbox_target_for_distinguished(jmap, account_id, df, username, password).await;
    }

    // 2. Explicit FolderId.
    let Some(id) = explicit_id else {
        return MailboxTarget::NotFound;
    };
    match resolve_folder_id(id, owner) {
        // Synthetic id emitted by `folder_id_for` for a distinguished folder.
        Some(df) => {
            mailbox_target_for_distinguished(jmap, account_id, df, username, password).await
        }
        // Anything else is treated as a native JMAP mailbox id (this is how
        // user-created folders are referenced, symmetric with MAPI).
        None => MailboxTarget::Id(id.to_string()),
    }
}

/// Map a parsed distinguished folder to its mailbox target, keeping root,
/// non-mail, and not-found outcomes distinguishable for handlers.
async fn mailbox_target_for_distinguished(
    jmap: &JmapClient,
    account_id: &str,
    df: DistinguishedFolder,
    username: &str,
    password: &SecretString,
) -> MailboxTarget {
    if df == DistinguishedFolder::MsgFolderRoot {
        return MailboxTarget::MsgFolderRoot;
    }
    match role_for_folder(df) {
        None => MailboxTarget::NotAMailFolder,
        Some(role) => match jmap
            .get_mailbox_ids_for_role(account_id, role, username, password)
            .await
        {
            Ok(ids) => match ids.into_iter().next() {
                Some(m) => MailboxTarget::Id(m),
                None => MailboxTarget::NotFound,
            },
            Err(e) => {
                tracing::warn!(error = %e, role = %role, "Mailbox/query by role failed");
                MailboxTarget::NotFound
            }
        },
    }
}

/// Resolve a folder reference against an ALREADY-FETCHED mailbox listing.
///
/// Same outcomes as [`resolve_mailbox_target`], but the distinguished-folder
/// role lookup reads the listing's `role` field instead of issuing a
/// `Mailbox/query` per reference — `CopyFolder` can name a destination plus N
/// sources, and the operation already needs the full listing for its recursion.
fn resolve_mailbox_target_in(
    mailboxes: &[crate::jmap::JmapMailbox],
    owner: &str,
    explicit_id: Option<&str>,
    distinguished_id: Option<&str>,
) -> MailboxTarget {
    fn by_distinguished(
        mailboxes: &[crate::jmap::JmapMailbox],
        df: DistinguishedFolder,
    ) -> MailboxTarget {
        if df == DistinguishedFolder::MsgFolderRoot {
            return MailboxTarget::MsgFolderRoot;
        }
        match role_for_folder(df) {
            None => MailboxTarget::NotAMailFolder,
            Some(role) => mailboxes
                .iter()
                .find(|m| m.role.as_deref() == Some(role))
                .and_then(|m| m.id.clone())
                .map(MailboxTarget::Id)
                .unwrap_or(MailboxTarget::NotFound),
        }
    }

    if let Some(d) = distinguished_id {
        return match d.parse::<DistinguishedFolder>() {
            Ok(df) => by_distinguished(mailboxes, df),
            Err(_) => MailboxTarget::NotFound,
        };
    }
    let Some(id) = explicit_id else {
        return MailboxTarget::NotFound;
    };
    match resolve_folder_id(id, owner) {
        Some(df) => by_distinguished(mailboxes, df),
        // Anything else is treated as a native JMAP mailbox id, exactly as
        // `resolve_mailbox_target` does.
        None => MailboxTarget::Id(id.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Shared plumbing
// ---------------------------------------------------------------------------

/// Get the JMAP client + account id, or an error response for `action`.
async fn jmap_account(
    state: &Arc<AppState>,
    auth: &AuthContext,
    action: EwsAction,
) -> Result<(Arc<JmapClient>, String), Box<Response>> {
    let jmap = match state.jmap_client.clone() {
        Some(j) => j,
        None => {
            return Err(Box::new(operation_error_response(
                &action,
                "ErrorInternalServerError",
                "JMAP backend not configured",
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };
    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "JMAP account lookup failed");
            return Err(Box::new(operation_error_response(
                &action,
                "ErrorInternalServerError",
                "Could not resolve the mailbox account",
                StatusCode::INTERNAL_SERVER_ERROR,
            )));
        }
    };
    Ok((jmap, account_id))
}

fn internal_error(action: EwsAction, ctx: &str, e: &dyn std::fmt::Display) -> Response {
    tracing::error!(error = %e, context = %ctx, "EWS operation failed");
    operation_error_response(
        &action,
        "ErrorInternalServerError",
        ctx,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
}

/// `<m:{action}Response><m:ResponseMessages><m:{action}ResponseMessage
/// ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode>{inner}`
fn success_response(action: &str, inner: &str) -> Response {
    soap_ok(format!(
        "<m:{a}Response xmlns:m=\"{m}\" xmlns:t=\"{t}\">\
         <m:ResponseMessages>\
         <m:{a}ResponseMessage ResponseClass=\"Success\">\
         <m:ResponseCode>NoError</m:ResponseCode>\
         {inner}\
         </m:{a}ResponseMessage>\
         </m:ResponseMessages>\
         </m:{a}Response>",
        a = action,
        m = EWS_MSG_NS,
        t = EWS_TYPE_NS,
        inner = inner,
    ))
}

fn folder_id_el(id: &str) -> String {
    format!("<t:FolderId Id=\"{}\" ChangeKey=\"1\"/>", xml_escape(id))
}

// ---------------------------------------------------------------------------
// CreateFolder (MS-OXWSFOLD §3.1.4.8)
// ---------------------------------------------------------------------------

pub(crate) async fn handle_create_folder(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::CreateFolder;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    // Parent: <m:ParentFolderId><t:(DistinguishedFolderId|FolderId) Id=".."/>
    let parent_target = resolve_mailbox_target(
        &jmap,
        &account_id,
        &owner,
        first_attr(body, "FolderId", "Id").as_deref(),
        first_attr(body, "DistinguishedFolderId", "Id").as_deref(),
        &auth.username,
        &auth.password,
    )
    .await;
    let parent_id = match parent_target {
        MailboxTarget::Id(id) => Some(id),
        // MsgFolderRoot is the EWS root: a new mailbox created under it is a
        // top-level JMAP mailbox (no parentId).
        MailboxTarget::MsgFolderRoot => None,
        // Calendar/Contacts/Outbox/etc have no JMAP mailbox — reject rather
        // than silently creating a top-level mailbox.
        MailboxTarget::NotAMailFolder => {
            return operation_error_response(
                &action,
                "ErrorInvalidFolderTypeForOperation",
                "The parent folder is not a mail folder; a new folder cannot be created there",
                StatusCode::OK,
            );
        }
        MailboxTarget::NotFound => {
            return operation_error_response(
                &action,
                "ErrorFolderNotFound",
                "Parent folder was not found",
                StatusCode::OK,
            );
        }
    };

    // Display names of the folders to create (`<t:Folder><t:DisplayName>..`).
    // EWS Folder elements in a CreateFolder request carry DisplayName /
    // FolderClass; calendar/contact folders are rejected with a typed error
    // because they must live on the CalDAV/CardDAV side.
    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            return internal_error(
                action,
                "Malformed CreateFolder XML",
                &anyhow::Error::from(e),
            );
        }
    };
    let in_folders = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "Folders");
    let folder_specs: Vec<(String, String)> = match in_folders {
        None => Vec::new(),
        Some(folders_node) => folders_node
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "Folder")
            .map(|folder_el| {
                let name = folder_el
                    .descendants()
                    .find(|d| d.is_element() && d.tag_name().name() == "DisplayName")
                    .and_then(|d| d.text())
                    .unwrap_or("New Folder")
                    .to_string();
                let class = folder_el
                    .descendants()
                    .find(|d| d.is_element() && d.tag_name().name() == "FolderClass")
                    .and_then(|d| d.text())
                    .unwrap_or("IPF.Note")
                    .to_string();
                (name, class)
            })
            .collect(),
    };
    // Non-mail folder types must not create JMAP mailboxes.
    if doc.descendants().any(|n| {
        n.is_element()
            && matches!(
                n.tag_name().name(),
                "CalendarFolder" | "ContactsFolder" | "SearchFolder" | "TasksFolder"
            )
    }) {
        return operation_error_response(
            &action,
            "ErrorInvalidFolderTypeForOperation",
            "Calendar/Contacts/Search folders cannot be created through EWS folder operations",
            StatusCode::OK,
        );
    }
    if folder_specs.is_empty() {
        return operation_error_response(
            &action,
            "ErrorMissingFolderForOperation",
            "CreateFolder request contains no folders",
            StatusCode::OK,
        );
    }

    // Create every requested folder (MS-OXWSFOLD §3.1.4.8: one
    // CreateFolderResponseMessage per requested folder).
    let mut created_ids: Vec<String> = Vec::with_capacity(folder_specs.len());
    for (name, _class) in &folder_specs {
        if name.trim().is_empty() {
            return operation_error_response(
                &action,
                "ErrorInvalidProperty",
                "DisplayName cannot be empty",
                StatusCode::OK,
            );
        }
        // Stalwart v1.2.2+ refuses mailbox names with control characters; answer
        // the protocol's invalid-property error instead of an opaque backend
        // rejection.
        if name.trim().chars().any(char::is_control) {
            return operation_error_response(
                &action,
                "ErrorInvalidProperty",
                "DisplayName contains control characters",
                StatusCode::OK,
            );
        }
        match jmap
            .create_mailbox(
                &account_id,
                name.trim(),
                parent_id.as_deref(),
                &auth.username,
                &auth.password,
            )
            .await
        {
            Ok(id) => created_ids.push(id),
            Err(e) => return internal_error(action, "Mailbox/set create failed", &e),
        }
    }

    let folders_xml: String = created_ids
        .iter()
        .map(|id| format!("<t:Folder>{}</t:Folder>", folder_id_el(id)))
        .collect();
    success_response(
        "CreateFolder",
        &format!("<m:Folders>{}</m:Folders>", folders_xml),
    )
}

// ---------------------------------------------------------------------------
// UpdateFolder: rename via SetFolderField(folder:DisplayName)
// ---------------------------------------------------------------------------

pub(crate) async fn handle_update_folder(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::UpdateFolder;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    let id = match first_attr(body, "FolderId", "Id") {
        Some(i) => i,
        None => {
            return operation_error_response(
                &action,
                "ErrorMissingFolderForOperation",
                "UpdateFolder request has no FolderId",
                StatusCode::OK,
            );
        }
    };
    // Renaming a distinguished/system folder is not permitted: it maps to a
    // role mailbox whose name Exchange semantics treat as fixed.
    if resolve_folder_id(&id, &owner).is_some() {
        return operation_error_response(
            &action,
            "ErrorCannotRenameFolder",
            "Distinguished folders cannot be renamed",
            StatusCode::OK,
        );
    }
    let mailbox_id = match resolve_mailbox_target(
        &jmap,
        &account_id,
        &owner,
        Some(&id),
        None,
        &auth.username,
        &auth.password,
    )
    .await
    {
        MailboxTarget::Id(m) => m,
        MailboxTarget::NotAMailFolder | MailboxTarget::MsgFolderRoot => {
            return operation_error_response(
                &action,
                "ErrorFolderNotFound",
                "Distinguished folders cannot be renamed",
                StatusCode::OK,
            );
        }
        MailboxTarget::NotFound => {
            return operation_error_response(
                &action,
                "ErrorFolderNotFound",
                "Folder was not found",
                StatusCode::OK,
            );
        }
    };

    // New display name lives under
    // <t:Updates><t:SetFolderField><t:Folder><t:DisplayName>..
    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            return internal_error(
                action,
                "Malformed UpdateFolder XML",
                &anyhow::Error::from(e),
            );
        }
    };
    let new_name = doc
        .descendants()
        .find(|n| {
            n.is_element()
                && n.tag_name().name() == "DisplayName"
                && n.ancestors()
                    .any(|a| a.tag_name().name() == "SetFolderField")
        })
        .and_then(|n| n.text());

    let Some(new_name) = new_name.filter(|name| !name.trim().is_empty()) else {
        return operation_error_response(
            &action,
            "ErrorInvalidProperty",
            "UpdateFolder must contain a SetFolderField for DisplayName",
            StatusCode::OK,
        );
    };
    let new_name = new_name.trim();

    // Serialize this rename's validate-mutate-mirror sequence:
    //  - the per-OWNER TREE lock FIRST, because the EAS-visible name rules span
    //    BOTH hierarchies (a concurrent EAS FolderCreate can add a CalDAV
    //    collection that JMAP cannot see, so validating a JMAP rename against a
    //    snapshot taken outside the tree lock could admit a duplicate EAS
    //    display name);
    //  - then the per-(owner, folder) mutation lock, held across the
    //    `Mailbox/set` call and the mirror below so a mirror derived from a
    //    stale snapshot cannot interleave.
    // Lock order is always tree → per-folder (see `Storage::lock_folder_tree`).
    let _tree_guard = state.storage.lock_folder_tree(&owner).await;
    let _folder_guard = state
        .storage
        .lock_folder_mutation(&owner, &mailbox_id)
        .await;

    // Resolve the folder's EAS mapping under the locks. An EAS-visible folder
    // (a JMAP mailbox carrying a `folder_map` row) is constrained by the SAME
    // name rules EAS `FolderUpdate` enforces ([MS-ASCMD] §2.2.1.6); a mailbox
    // EAS never advertised is renamed freely. Validating BEFORE the backend
    // rename keeps the two hierarchies from diverging: a name EAS itself would
    // reject must never be applied to a folder EAS advertises.
    let mapped = match state.storage.get_folder(&owner, &mailbox_id).await {
        Ok(row) => row.filter(|r| r.backend_kind == "jmap"),
        Err(e) => return internal_error(action, "folder_map lookup failed", &e),
    };
    if let Some(row) = mapped.as_ref()
        && let Some(resp) = validate_eas_visible_rename(state, &owner, row, new_name).await
    {
        return resp;
    }

    match jmap
        .update_mailbox(
            &account_id,
            &mailbox_id,
            Some(new_name),
            None,
            &auth.username,
            &auth.password,
        )
        .await
    {
        Ok(true) => {
            // Mirror the rename into the EAS folder store so an EAS-created
            // folder renamed over EWS stops advertising its old DisplayName and
            // an already-primed EAS device receives the change. Only a folder
            // with a `folder_map` row (an EAS-created folder whose ServerId is
            // the JMAP mailbox id) is mirrored and journaled; a folder EAS never
            // advertised (a row-less mailbox, or a CalDAV-backed row) is left
            // untouched — never fabricate an EAS-visible folder.
            if let Some(row) = mapped.as_ref()
                && let Err(e) = mirror_ews_folder_rename(state, &owner, row, new_name).await
            {
                // The JMAP mailbox is already renamed, so a failed mirror write
                // must NOT be acknowledged as success: a stale `folder_map`
                // DisplayName would keep EAS advertising the old name and leave
                // primed devices without the change. The rename is idempotent,
                // so a retry re-applies it and re-runs the mirror.
                return internal_error(action, "folder_map rename mirror failed", &e);
            }
            success_response(
                "UpdateFolder",
                &format!(
                    "<m:Folders><t:Folder>{}</t:Folder></m:Folders>",
                    folder_id_el(&mailbox_id)
                ),
            )
        }
        Ok(false) => {
            // The backend did not report the mailbox as updated; do not mirror
            // the requested name as though it had been applied. `update_mailbox`
            // only returns `false` when the id is in neither `updated` nor
            // `notUpdated`, which is an unexpected backend outcome — a retryable
            // failure (the rename is idempotent) is safer than a false success.
            tracing::warn!(
                mailbox_id = %mailbox_id,
                "EWS UpdateFolder: Mailbox/set reported no update for the mailbox"
            );
            operation_error_response(
                &action,
                "ErrorInternalServerError",
                "The folder rename was not applied by the backend",
                StatusCode::INTERNAL_SERVER_ERROR,
            )
        }
        Err(e) => internal_error(action, "Mailbox/set update failed", &e),
    }
}

/// Validate an EWS `UpdateFolder` rename of an EAS-visible folder against the
/// same name rules EAS `FolderUpdate` enforces ([MS-ASCMD] §2.2.1.6): a
/// reserved system-folder name, a name longer than the §6.13 64-character
/// bound, or a case-insensitive duplicate of a sibling under the same parent is
/// rejected. Returns `Some(error response)` when the name must be refused so
/// the EAS-visible hierarchy can never advertise a name EAS itself would reject.
async fn validate_eas_visible_rename(
    state: &Arc<AppState>,
    owner: &str,
    row: &crate::storage::FolderRow,
    new_name: &str,
) -> Option<Response> {
    if crate::eas_folders::is_system_folder_name(new_name) {
        return Some(operation_error_response(
            &EwsAction::UpdateFolder,
            "ErrorInvalidProperty",
            "The folder name is reserved for a system folder",
            StatusCode::OK,
        ));
    }
    if new_name.chars().count() > 64 {
        return Some(operation_error_response(
            &EwsAction::UpdateFolder,
            "ErrorInvalidProperty",
            "The folder name exceeds the maximum length",
            StatusCode::OK,
        ));
    }
    if new_name.chars().any(char::is_control) {
        return Some(operation_error_response(
            &EwsAction::UpdateFolder,
            "ErrorInvalidProperty",
            "The folder name contains control characters",
            StatusCode::OK,
        ));
    }
    match state.storage.list_folders(owner).await {
        Ok(rows) => {
            if rows.iter().any(|r| {
                r.server_id != row.server_id
                    && r.parent_id == row.parent_id
                    && r.display_name.eq_ignore_ascii_case(new_name)
            }) {
                return Some(operation_error_response(
                    &EwsAction::UpdateFolder,
                    "ErrorFolderExists",
                    "A folder with that name already exists in the parent folder",
                    StatusCode::OK,
                ));
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "EWS UpdateFolder: failed to list folders for rename validation");
            return Some(internal_error(
                EwsAction::UpdateFolder,
                "folder listing failed",
                &e,
            ));
        }
    }
    None
}

/// Mirror an EWS `UpdateFolder` rename of a JMAP mail mailbox into the EAS
/// folder store: rewrite the `folder_map` row's DisplayName and journal a
/// `folder-update` in ONE transaction, so the change reaches EAS
/// `GetHierarchy`/`FolderSync` and already-primed devices. The caller passes the
/// already-resolved JMAP-backed row (a mailbox EAS never advertised is never
/// passed here). The caller must treat a write failure as fatal (retryable) —
/// the backend rename has already happened, so silently succeeding would leave
/// EAS advertising the old name.
///
/// A TARGETED update writes ONLY `display_name` on the EXISTING row: the
/// `parent_id`, `folder_type`, `backend_kind`, and `backend_id` from the
/// caller's pre-round-trip snapshot are never rewritten, so a concurrent
/// `FolderDelete` is not resurrected and a concurrent parent move is not
/// reverted. A row that vanished during the backend round trip is reported as a
/// failure (the caller answers a retryable error) rather than silently
/// re-inserted.
async fn mirror_ews_folder_rename(
    state: &Arc<AppState>,
    owner: &str,
    row: &crate::storage::FolderRow,
    display_name: &str,
) -> anyhow::Result<()> {
    let updated = state
        .storage
        .update_folder_journaled(owner, &row.server_id, None, Some(display_name))
        .await?;
    if !updated {
        anyhow::bail!(
            "folder mapping {} vanished during the rename mirror",
            row.server_id
        );
    }
    Ok(())
}

/// Resolve the EAS `ParentId` string for a JMAP mailbox id: `"0"` for the root,
/// the distinguished EAS id (`"2"`/`"3"`/`"4"`/`"5"`/`"12"`) for a system
/// mailbox, or the mailbox id itself for a user-created folder (whose EAS
/// ServerId IS the JMAP mailbox id). `Ok(None)` when a mailbox has neither a
/// `folder_map` row nor a recognised system role, so a caller leaves the stored
/// ParentId untouched rather than writing a wrong id.
///
/// A transient `folder_map` read or JMAP mailbox-lookup failure is propagated
/// as `Err` rather than flattened to `None`: acknowledging the move without a
/// mirrored ParentId would leave EAS advertising a stale hierarchy, so the
/// caller must fail the operation (retryable) instead of silently skipping the
/// journaled update.
async fn eas_parent_id_for_mailbox(
    state: &Arc<AppState>,
    owner: &str,
    jmap: &JmapClient,
    username: &str,
    password: &SecretString,
    mailbox_id: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let Some(mailbox_id) = mailbox_id else {
        return Ok(Some("0".to_string()));
    };
    match state.storage.get_folder(owner, mailbox_id).await {
        Ok(Some(_)) => return Ok(Some(mailbox_id.to_string())),
        Ok(None) => {}
        Err(e) => {
            return Err(anyhow::anyhow!(
                "folder_map lookup failed resolving the parent of {mailbox_id}: {e}"
            ));
        }
    }
    // Enumerate the COMPLETE mailbox set (`query_all_mailboxes` pages
    // `Mailbox/query`): `query_mailboxes` issues a single unpaged query, so a
    // server that clamps `limit` (RFC 8620 §5.5) can omit an unmapped system
    // mailbox beyond the first page, making its role resolve to `None` and the
    // caller silently leave the stored ParentId stale.
    let all = jmap
        .query_all_mailboxes(username, password)
        .await
        .map_err(|e| {
            anyhow::anyhow!("mailbox lookup failed resolving the parent of {mailbox_id}: {e}")
        })?;
    let role = all
        .mailboxes
        .iter()
        .find(|m| m.id.as_deref() == Some(mailbox_id))
        .and_then(|m| m.role.as_deref());
    Ok(role
        .and_then(crate::eas_folders::eas_folder_id_for_role)
        .map(str::to_string))
}

// ---------------------------------------------------------------------------
// MoveFolder: re-parent via Mailbox/set update parentId
// ---------------------------------------------------------------------------

/// Mirror a confirmed backend reparent into the EAS folder store.
///
/// The backend `Mailbox/set update` does not touch `folder_map`, so without
/// this the stored `ParentId` stays stale: EAS keeps the folder under its old
/// parent and a later rename's sibling-collision check validates against the
/// wrong parent. Only a folder with a `folder_map` row is mirrored; a row that
/// vanished concurrently is a benign no-op, never resurrected. A `folder_map`
/// read failure or a failed journaled update is a retryable error (the move is
/// idempotent) — silently skipping the mirror would acknowledge the move with a
/// stale ParentId.
///
/// `parent_eas` is the destination's EAS `ParentId`, resolved by the caller
/// BEFORE the backend move (see `handle_move_folder`): a destination the EAS
/// hierarchy cannot represent is rejected up front, so this helper never has to
/// silently drop the mirror.
async fn mirror_eas_parent(
    state: &Arc<AppState>,
    owner: &str,
    mailbox_id: &str,
    parent_eas: &str,
    action: EwsAction,
) -> Result<(), Box<Response>> {
    let row = match state.storage.get_folder(owner, mailbox_id).await {
        Ok(row) => row,
        Err(e) => {
            return Err(Box::new(internal_error(
                action,
                "folder_map parent mirror lookup failed",
                &e,
            )));
        }
    };
    let Some(row) = row else {
        return Ok(());
    };
    // Reparent ONLY: `display_name` is left untouched (a concurrent rename must
    // survive the move mirror).
    match state
        .storage
        .update_folder_journaled(owner, &row.server_id, Some(parent_eas), None)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => {
            tracing::warn!(
                mailbox_id = %mailbox_id,
                "folder mapping vanished before the parent mirror"
            );
            Ok(())
        }
        Err(e) => Err(Box::new(internal_error(
            action,
            "folder_map parent mirror failed",
            &e,
        ))),
    }
}

pub(crate) async fn handle_move_folder(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::MoveFolder;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    // <m:ToFolderId><t:(Distinguished)FolderId/></m:ToFolderId>
    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            return internal_error(action, "Malformed MoveFolder XML", &anyhow::Error::from(e));
        }
    };
    let to_node = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "ToFolderId");
    let Some(to_node) = to_node else {
        return operation_error_response(
            &action,
            "ErrorMissingToFolderId",
            "MoveFolder request has no ToFolderId",
            StatusCode::OK,
        );
    };
    let to_explicit = to_node
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "FolderId")
        .and_then(|n| n.attribute("Id"))
        .map(|s| s.to_string());
    let to_distinguished = to_node
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "DistinguishedFolderId")
        .and_then(|n| n.attribute("Id"))
        .map(|s| s.to_string());

    let to_target = resolve_mailbox_target(
        &jmap,
        &account_id,
        &owner,
        to_explicit.as_deref(),
        to_distinguished.as_deref(),
        &auth.username,
        &auth.password,
    )
    .await;
    let new_parent = match to_target {
        MailboxTarget::Id(id) => Some(id),
        MailboxTarget::MsgFolderRoot => None, // move to top level
        MailboxTarget::NotAMailFolder => {
            return operation_error_response(
                &action,
                "ErrorInvalidFolderTypeForOperation",
                "The destination folder is not a mail folder",
                StatusCode::OK,
            );
        }
        MailboxTarget::NotFound => {
            return operation_error_response(
                &action,
                "ErrorFolderNotFound",
                "Destination folder was not found",
                StatusCode::OK,
            );
        }
    };

    // Resolve the destination's EAS `ParentId` BEFORE the backend move — but
    // only when at least one source is EAS-mapped (has a `folder_map` row). A
    // source with no `folder_map` row is never mirrored, so a pure
    // EWS-to-EWS move of ordinary mailboxes must NOT be rejected just because
    // the destination has no EAS representation. For an EAS-mapped source the
    // destination MUST be representable: proceeding would change the backend
    // parent while the EAS `ParentId` stayed stale, so EAS would keep
    // advertising the folder under its old parent.
    let source_ids: Vec<String> = all_attrs(body, Some("FolderIds"), "FolderId", "Id");
    let mut any_source_mapped = false;
    for id in &source_ids {
        match state.storage.get_folder(&owner, id).await {
            Ok(Some(_)) => {
                any_source_mapped = true;
                break;
            }
            Ok(None) => {}
            Err(e) => return internal_error(action, "folder_map lookup failed", &e),
        }
    }
    let dest_parent_eas: Option<String> = if any_source_mapped {
        match eas_parent_id_for_mailbox(
            state,
            &owner,
            &jmap,
            &auth.username,
            &auth.password,
            new_parent.as_deref(),
        )
        .await
        {
            Ok(Some(p)) => Some(p),
            Ok(None) => {
                return operation_error_response(
                    &action,
                    "ErrorInvalidFolderTypeForOperation",
                    "The destination folder cannot be represented in the EAS hierarchy",
                    StatusCode::OK,
                );
            }
            Err(e) => {
                return internal_error(action, "folder_map parent resolution failed", &e);
            }
        }
    } else {
        None
    };

    for id in &source_ids {
        // Moving a distinguished/system folder (Inbox, Trash, ...) is not
        // permitted; only user-created mailboxes move.
        if resolve_folder_id(id, &owner).is_some() {
            return operation_error_response(
                &action,
                "ErrorInvalidFolderId",
                "Distinguished folders cannot be moved",
                StatusCode::OK,
            );
        }
        let mailbox_id = match resolve_mailbox_target(
            &jmap,
            &account_id,
            &owner,
            Some(id),
            None,
            &auth.username,
            &auth.password,
        )
        .await
        {
            MailboxTarget::Id(m) => m,
            MailboxTarget::NotAMailFolder
            | MailboxTarget::MsgFolderRoot
            | MailboxTarget::NotFound => {
                return operation_error_response(
                    &action,
                    "ErrorFolderNotFound",
                    "One of the folders to move was not found",
                    StatusCode::OK,
                );
            }
        };
        // Serialize this folder's backend reparent with its `folder_map` mirror
        // (see `Storage::lock_folder_mutation`): a concurrent rename/move of the
        // SAME folder must not interleave a mirror derived from a stale
        // snapshot. Held across BOTH the `Mailbox/set` call and the mirror.
        //
        // The TREE lock is taken FIRST (see `Storage::lock_folder_tree`): a
        // recursive EAS FolderDelete holds it across its
        // revalidate-then-destroy walk, and a reparent is exactly the shape
        // change that walk cannot observe through the per-folder lock.
        let _tree_guard = state.storage.lock_folder_tree(&owner).await;
        let _folder_guard = state
            .storage
            .lock_folder_mutation(&owner, &mailbox_id)
            .await;
        match jmap
            .update_mailbox(
                &account_id,
                &mailbox_id,
                None,
                Some(new_parent.as_deref()),
                &auth.username,
                &auth.password,
            )
            .await
        {
            Ok(true) => {
                // Mirror the reparent into the EAS folder store (see
                // `mirror_eas_parent`); the destination parent was resolved and
                // validated above. Only EAS-mapped sources are mirrored (a
                // non-mapped source is a no-op inside the helper).
                if let Some(dest_parent_eas) = dest_parent_eas.as_deref()
                    && let Err(resp) =
                        mirror_eas_parent(state, &owner, &mailbox_id, dest_parent_eas, action).await
                {
                    return *resp;
                }
            }
            Ok(false) => {
                // The backend did not report the mailbox as updated; the parent did
                // not change. `update_mailbox` only returns `false` when the id is in
                // neither `updated` nor `notUpdated`, an unexpected backend outcome —
                // a retryable failure (the move is idempotent) is safer than a false
                // success with a stale mapping.
                tracing::warn!(
                    mailbox_id = %mailbox_id,
                    "MoveFolder: Mailbox/set reported no update for the mailbox"
                );
                return operation_error_response(
                    &action,
                    "ErrorInternalServerError",
                    "The folder move was not applied by the backend",
                    StatusCode::INTERNAL_SERVER_ERROR,
                );
            }
            Err(e) => return internal_error(action, "Mailbox/set reparent failed", &e),
        }
    }

    success_response("MoveFolder", "<m:Folders/>")
}

// ---------------------------------------------------------------------------
// CopyFolder: create a destination mailbox and copy all messages into it
// (JMAP has no mailbox copy primitive; RFC 8621 §6.3 Email `copyFrom` is the
//  only server-side copy). Subfolders are copied recursively.
// ---------------------------------------------------------------------------

/// Shared backend context for the recursive folder-copy walk.
#[derive(Clone, Copy)]
struct FolderCopyCtx<'a> {
    username: &'a str,
    password: &'a SecretString,
    jmap: &'a Arc<JmapClient>,
    account_id: &'a str,
    /// The account's mailboxes, listed ONCE per `CopyFolder` (Performance.md
    /// C3). The copy only CREATES mailboxes under the destination, so a new id
    /// can never satisfy the recursion's `parent_id == Some(src_mailbox_id)`
    /// filter — the list cannot go stale inside one operation.
    mailboxes: &'a [crate::jmap::JmapMailbox],
}

/// Best-effort removal of a copied folder subtree after a failed copy.
///
/// Destroys deepest-first (a parent cannot be removed while it still holds
/// children) with `onDestroyRemoveEmails`, so the copies made before the failure
/// do not survive as a half-populated duplicate of the source. Failures are only
/// logged: the caller is already returning an error, and the operator can remove
/// what is left.
async fn rollback_copied_subtree(ctx: &FolderCopyCtx<'_>, root_id: &str) {
    let Ok(all) = ctx
        .jmap
        .query_all_mailboxes(ctx.username, ctx.password)
        .await
    else {
        tracing::warn!(
            folder_id = %root_id,
            "CopyFolder: copied subtree could not be enumerated for rollback"
        );
        return;
    };
    // Depth-first post-order: every descendant before its parent.
    let mut order: Vec<String> = Vec::new();
    let mut stack: Vec<(String, bool)> = vec![(root_id.to_string(), false)];
    while let Some((id, expanded)) = stack.pop() {
        if expanded {
            order.push(id);
            continue;
        }
        stack.push((id.clone(), true));
        stack.extend(
            all.mailboxes
                .iter()
                .filter(|m| m.parent_id.as_deref() == Some(id.as_str()))
                .filter_map(|m| m.id.clone().map(|child| (child, false))),
        );
    }
    for id in order {
        if let Err(e) = ctx
            .jmap
            .destroy_mailbox(ctx.account_id, &id, true, ctx.username, ctx.password)
            .await
        {
            tracing::warn!(
                folder_id = %id,
                error = %e,
                "CopyFolder: rollback of the copied subtree failed"
            );
        }
    }
}

fn copy_folder_recursive<'a>(
    ctx: FolderCopyCtx<'a>,
    src_mailbox_id: &'a str,
    dest_parent: Option<&'a str>,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, anyhow::Error>> + Send + 'a>>
{
    Box::pin(async move {
        const MAX_DEPTH: usize = 16;
        if depth > MAX_DEPTH {
            anyhow::bail!("folder copy exceeded depth {MAX_DEPTH}");
        }

        let all = ctx.mailboxes;
        let src = all
            .iter()
            .find(|m| m.id.as_deref() == Some(src_mailbox_id))
            .ok_or_else(|| anyhow::anyhow!("source folder not found"))?;
        let src_name = src.name.clone().unwrap_or_else(|| "Folder".to_string());

        // Materialise the destination folder mirroring the source name.
        let new_id = ctx
            .jmap
            .create_mailbox(
                ctx.account_id,
                &src_name,
                dest_parent,
                ctx.username,
                ctx.password,
            )
            .await?;

        // Fill the new folder. A failure at ANY point discards the whole copied
        // subtree again: leaving a partially populated folder behind would make
        // the client's retry create a DUPLICATE of the folders and messages that
        // did copy. The request then fails, so the copy is never reported as
        // complete when it is not.
        let fill: Result<(), anyhow::Error> = async {
            // Copy all messages currently in the source folder.
            let ids: Vec<String> = ctx
                .jmap
                .list_email_ids_in_mailbox(
                    ctx.account_id,
                    src_mailbox_id,
                    ctx.username,
                    ctx.password,
                )
                .await?
                .into_iter()
                .map(|(jid, _)| jid)
                .collect();
            if !ids.is_empty() {
                // Per-item failures are PARTIAL completion: `copy_emails`
                // returns the confirmed count, and a count below the requested
                // one means some messages were not copied. Reporting success
                // would silently drop mail from the copied folder.
                let copied = ctx
                    .jmap
                    .copy_emails(ctx.account_id, &ids, &new_id, ctx.username, ctx.password)
                    .await
                    .map_err(|e| {
                        if let Some(partial) = e.downcast_ref::<crate::jmap::CopyPartialFailure>() {
                            tracing::warn!(
                                error = %e,
                                copied = partial.created,
                                total = ids.len(),
                                "CopyFolder: message copy stopped partway"
                            );
                        }
                        e
                    })?;
                if copied < ids.len() {
                    anyhow::bail!(
                        "only {copied} of {} messages could be copied into the new folder",
                        ids.len()
                    );
                }
            }

            // Recurse: children of the source become children of the copy.
            for child in all
                .iter()
                .filter(|m| m.parent_id.as_deref() == Some(src_mailbox_id))
            {
                copy_folder_recursive(
                    ctx,
                    child.id.as_deref().unwrap_or(""),
                    Some(&new_id),
                    depth + 1,
                )
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = fill {
            rollback_copied_subtree(&ctx, &new_id).await;
            return Err(e);
        }

        Ok(new_id)
    })
}

pub(crate) async fn handle_copy_folder(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::CopyFolder;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            return internal_error(action, "Malformed CopyFolder XML", &anyhow::Error::from(e));
        }
    };
    let to_node = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "ToFolderId");
    let Some(to_node) = to_node else {
        return operation_error_response(
            &action,
            "ErrorMissingToFolderId",
            "CopyFolder request has no ToFolderId",
            StatusCode::OK,
        );
    };
    let to_explicit = to_node
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "FolderId")
        .and_then(|n| n.attribute("Id"))
        .map(|s| s.to_string());
    let to_distinguished = to_node
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "DistinguishedFolderId")
        .and_then(|n| n.attribute("Id"))
        .map(|s| s.to_string());

    let source_ids = all_attrs(body, Some("FolderIds"), "FolderId", "Id");

    // ONE mailbox listing for the whole operation (Performance.md C3). The
    // destination resolution, every source resolution and the recursive copy
    // all read this list, so a request naming N folders costs one listing
    // instead of one per recursion level plus one per distinguished reference.
    // A request that names no folder and no distinguished destination needs no
    // listing at all, so it cannot fail on a backend hiccup it never used.
    let mut listing: Vec<crate::jmap::JmapMailbox> = Vec::new();
    let needs_listing = !source_ids.is_empty()
        || to_distinguished.is_some()
        || to_explicit
            .as_deref()
            .is_some_and(|e| resolve_folder_id(e, &owner).is_some());
    if needs_listing {
        match jmap.query_mailboxes(&auth.username, &auth.password).await {
            Ok(l) => listing = l.mailboxes,
            Err(e) => return internal_error(action, "Failed to list mailboxes", &e),
        }
    }

    let dest_parent = match resolve_mailbox_target_in(
        &listing,
        &owner,
        to_explicit.as_deref(),
        to_distinguished.as_deref(),
    ) {
        MailboxTarget::Id(id) => Some(id),
        MailboxTarget::MsgFolderRoot => None,
        MailboxTarget::NotAMailFolder => {
            return operation_error_response(
                &action,
                "ErrorInvalidFolderTypeForOperation",
                "The destination folder is not a mail folder",
                StatusCode::OK,
            );
        }
        MailboxTarget::NotFound => {
            return operation_error_response(
                &action,
                "ErrorFolderNotFound",
                "Destination folder was not found",
                StatusCode::OK,
            );
        }
    };

    let mut created_ids: Vec<String> = Vec::new();
    for id in source_ids {
        let mailbox_id = match resolve_mailbox_target_in(&listing, &owner, Some(&id), None) {
            MailboxTarget::Id(m) => m,
            MailboxTarget::NotAMailFolder
            | MailboxTarget::MsgFolderRoot
            | MailboxTarget::NotFound => {
                return operation_error_response(
                    &action,
                    "ErrorFolderNotFound",
                    "One of the folders to copy was not found",
                    StatusCode::OK,
                );
            }
        };
        match copy_folder_recursive(
            FolderCopyCtx {
                username: &auth.username,
                password: &auth.password,
                jmap: &jmap,
                account_id: &account_id,
                mailboxes: &listing,
            },
            &mailbox_id,
            dest_parent.as_deref(),
            0,
        )
        .await
        {
            Ok(new_id) => created_ids.push(new_id),
            Err(e) => return internal_error(action, "Folder copy failed", &e),
        }
    }

    success_response(
        "CopyFolder",
        &format!(
            "<m:Folders>{}</m:Folders>",
            created_ids
                .iter()
                .map(|i| format!("<t:Folder>{}</t:Folder>", folder_id_el(i)))
                .collect::<String>()
        ),
    )
}

// ---------------------------------------------------------------------------
// DeleteFolder: destroy the mailbox (HardDelete) or move it under Trash
// (SoftDelete / MoveToDeletedItems), mirroring the MAPI ROP_DELETE_FOLDER.
// ---------------------------------------------------------------------------

pub(crate) async fn handle_delete_folder(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::DeleteFolder;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    // DeleteType attribute on the <m:DeleteFolder> element itself:
    // HardDelete destroys; SoftDelete/MoveToDeletedItems move under Trash.
    let hard = first_attr(body, "DeleteFolder", "DeleteType")
        .map(|v| v == "HardDelete")
        .unwrap_or(false);

    // Target Trash for soft deletes.
    let trash_id: Option<String> = if hard {
        None
    } else {
        jmap.get_mailbox_ids_for_role(&account_id, "trash", &auth.username, &auth.password)
            .await
            .ok()
            .and_then(|ids| ids.into_iter().next())
    };

    let mut ids: Vec<String> = all_attrs(body, Some("FolderIds"), "FolderId", "Id");
    // Distinguished ids may also appear inside FolderIds.
    for d in all_attrs(body, Some("FolderIds"), "DistinguishedFolderId", "Id") {
        ids.push(format!("distinguished:{}", d));
    }
    if ids.is_empty() {
        return operation_error_response(
            &action,
            "ErrorMissingFolderForOperation",
            "DeleteFolder request contains no folders",
            StatusCode::OK,
        );
    }

    for id in ids {
        let (explicit, distinguished) = if let Some(d) = id.strip_prefix("distinguished:") {
            (None, Some(d.to_string()))
        } else {
            (Some(id), None)
        };
        // A reference to any distinguished folder (by DistinguishedFolderId,
        // or by one of the synthetic `folder_id_for` ids which clients get
        // from FindFolder for distinguished folders) targets a system
        // mailbox (Inbox, Sent, Trash, Drafts, Junk) that must not be
        // destroyed — only its contents can be emptied. Only user-created
        // JMAP mailboxes are ever deleted.
        if distinguished.is_some()
            || explicit
                .as_deref()
                .is_some_and(|e| resolve_folder_id(e, &owner).is_some())
        {
            return operation_error_response(
                &action,
                "ErrorCannotDeleteObject",
                "System (distinguished) folders cannot be deleted",
                StatusCode::OK,
            );
        }
        let mailbox_id = match resolve_mailbox_target(
            &jmap,
            &account_id,
            &owner,
            explicit.as_deref(),
            distinguished.as_deref(),
            &auth.username,
            &auth.password,
        )
        .await
        {
            MailboxTarget::Id(m) => m,
            MailboxTarget::NotAMailFolder | MailboxTarget::MsgFolderRoot => {
                return operation_error_response(
                    &action,
                    "ErrorCannotDeleteObject",
                    "System folders cannot be deleted",
                    StatusCode::OK,
                );
            }
            MailboxTarget::NotFound => {
                return operation_error_response(
                    &action,
                    "ErrorFolderNotFound",
                    "Folder was not found",
                    StatusCode::OK,
                );
            }
        };

        if !hard {
            // Soft delete (SoftDelete / MoveToDeletedItems): reparent the
            // mailbox under Trash. A reparent is a hierarchy-SHAPE change, so
            // the per-OWNER tree lock orders it against every other reparent and
            // against a recursive delete's revalidate-then-destroy walk (which
            // the per-folder lock cannot observe). Lock order is always
            // tree → per-folder.
            let _tree_guard = state.storage.lock_folder_tree(&owner).await;
            // A failed move must surface as an error —
            // EWS clients distinguish recoverable deletes from permanent
            // hard deletes, so we never fall back to destroying data the
            // client expected to be recoverable.
            match &trash_id {
                Some(t) if *t != mailbox_id => {
                    // Resolve the Trash mailbox's EAS ParentId before moving, so
                    // an unrepresentable destination fails rather than leaving
                    // the EAS ParentId stale.
                    let trash_parent_eas = match eas_parent_id_for_mailbox(
                        state,
                        &owner,
                        &jmap,
                        &auth.username,
                        &auth.password,
                        Some(t.as_str()),
                    )
                    .await
                    {
                        Ok(Some(p)) => p,
                        Ok(None) => {
                            return operation_error_response(
                                &action,
                                "ErrorInvalidFolderTypeForOperation",
                                "The Deleted Items folder cannot be represented in the EAS hierarchy",
                                StatusCode::OK,
                            );
                        }
                        Err(e) => {
                            return internal_error(
                                action,
                                "folder_map parent resolution failed",
                                &e,
                            );
                        }
                    };
                    match jmap
                        .update_mailbox(
                            &account_id,
                            &mailbox_id,
                            None,
                            Some(Some(t.as_str())),
                            &auth.username,
                            &auth.password,
                        )
                        .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            // The backend did not report the mailbox as updated;
                            // the move did not happen. Do NOT mirror the Trash
                            // parent (that would advertise an EAS hierarchy the
                            // backend does not reflect). Retryable error.
                            tracing::warn!(
                                mailbox_id = %mailbox_id,
                                "DeleteFolder: Mailbox/set reported no update for the move-to-trash"
                            );
                            return operation_error_response(
                                &action,
                                "ErrorInternalServerError",
                                "The folder move to Deleted Items was not applied by the backend",
                                StatusCode::INTERNAL_SERVER_ERROR,
                            );
                        }
                        Err(e) => {
                            return internal_error(action, "Mailbox/set move-to-trash failed", &e);
                        }
                    }
                    // Mirror the new Trash parent into the EAS folder store, so
                    // EAS stops advertising the folder under its old parent and
                    // primed devices receive the folder-update.
                    if let Err(resp) =
                        mirror_eas_parent(state, &owner, &mailbox_id, &trash_parent_eas, action)
                            .await
                    {
                        return *resp;
                    }
                    continue;
                }
                Some(t) => {
                    // Deleting Trash itself in a soft-delete request: no
                    // recoverable destination exists; report a typed error.
                    let _ = t;
                    return operation_error_response(
                        &action,
                        "ErrorCannotDeleteObject",
                        "The Deleted Items folder cannot be soft-deleted",
                        StatusCode::OK,
                    );
                }
                None => {
                    return operation_error_response(
                        &action,
                        "ErrorFolderNotFound",
                        "No Deleted Items (trash) mailbox exists on this server",
                        StatusCode::OK,
                    );
                }
            }
        }

        // Hard delete: destroy the entire subtree bottom-up, because JMAP
        // servers refuse to destroy a mailbox that still has children. List
        // the subtree (children before parents), destroying each mailbox's
        // messages first and the mailbox second. The PAGED enumeration is used
        // so a hierarchy larger than one `Mailbox/query` page (a server may
        // clamp `limit`, RFC 8620 §5.5) does not omit descendants — a missed
        // child would leave the parent undeletable after the child was already
        // destroyed.
        //
        // The per-OWNER tree lock is held for the whole snapshot-then-destroy
        // walk (the same ordering the EAS FolderDelete walk uses): a concurrent
        // reparent changes an ANCESTOR's parentId, which the per-folder lock
        // cannot observe, and could otherwise move a folder out of (or into) the
        // subtree between the snapshot and its destroy.
        let _tree_guard = state.storage.lock_folder_tree(&owner).await;
        let hierarchy = match jmap
            .query_all_mailboxes(&auth.username, &auth.password)
            .await
        {
            Ok(m) => m,
            Err(e) => return internal_error(action, "Mailbox/query failed", &e),
        };
        let mut visit_stack: Vec<String> = vec![mailbox_id.clone()];
        let mut destruction_order: Vec<String> = vec![mailbox_id.clone()];
        let mut seen: std::collections::HashSet<String> =
            destruction_order.iter().cloned().collect();
        // Mailboxes actually destroyed, so the EAS folder store can be pruned
        // and a `folder-delete` journaled for each once the walk completes (or
        // is aborted — see below).
        let mut destroyed_ids: Vec<String> = Vec::new();
        // A walk that stopped early (backend refusal or transport error), to be
        // returned only AFTER the destroyed-so-far mailboxes have been mirrored.
        let mut destroy_failure: Option<Response> = None;
        while let Some(cur) = visit_stack.pop() {
            for child in hierarchy
                .mailboxes
                .iter()
                .filter(|m| m.parent_id.as_deref() == Some(cur.as_str()))
            {
                if let Some(cid) = &child.id
                    && seen.insert(cid.clone())
                {
                    visit_stack.push(cid.clone());
                    destruction_order.push(cid.clone());
                }
            }
        }
        // [MS-OXWSFOLD]: a mailbox that carries a JMAP ROLE is a distinguished
        // folder (Inbox, Sent, Drafts, Trash, Junk, Archive, …) and must never be
        // destroyed — including when a raw `FolderId` names one. Check the WHOLE
        // subtree BEFORE the first destructive call, so a request whose subtree
        // contains a protected role is rejected with nothing emptied.
        if let Some(protected) = destruction_order.iter().find(|id| {
            hierarchy
                .mailboxes
                .iter()
                .any(|m| m.id.as_deref() == Some(id.as_str()) && m.role.is_some())
        }) {
            let role = hierarchy
                .mailboxes
                .iter()
                .find(|m| m.id.as_deref() == Some(protected.as_str()))
                .and_then(|m| m.role.as_deref())
                .unwrap_or_default();
            tracing::warn!(
                mailbox = %protected,
                role = %role,
                "EWS DeleteFolder: refusing to hard-delete a distinguished folder"
            );
            return operation_error_response(
                &action,
                "ErrorDeleteDistinguishedFolder",
                "A default folder cannot be deleted",
                StatusCode::OK,
            );
        }

        for cb_id in destruction_order.iter().rev() {
            let ids_in = match jmap
                .list_email_ids_in_mailbox(&account_id, cb_id, &auth.username, &auth.password)
                .await
            {
                Ok(v) => v.into_iter().map(|(jid, _)| jid).collect::<Vec<_>>(),
                Err(e) => {
                    destroy_failure = Some(internal_error(
                        action,
                        "Email/query for hard delete failed",
                        &e,
                    ));
                    break;
                }
            };
            if !ids_in.is_empty()
                && let Err(e) = jmap
                    .destroy_emails(&account_id, &ids_in, &auth.username, &auth.password)
                    .await
            {
                destroy_failure = Some(internal_error(action, "Email/set destroy failed", &e));
                break;
            }
            // Record the destroy intent durably BEFORE the destructive call, so
            // an unobservable outcome (a transport error after `Mailbox/set`
            // committed) still leaves a work list: the mailbox is then gone from
            // the live hierarchy, so a retry cannot re-derive it, and the next
            // folder-sync read replays the deferred prune + `folder-delete`.
            //
            // This write is FAIL-CLOSED: if the intent cannot be recorded, the
            // mailbox is NOT destroyed. Destroying without a durable work list
            // would leave a mailbox gone from JMAP but still advertised by EAS
            // (a stale `folder_map` row with no `folder-delete`) that a retry —
            // rebuilding the subtree from the now-childless hierarchy — could
            // never recover. Aborting is safe: the destroy is idempotent.
            if let Err(e) = state
                .storage
                .record_pending_folder_prunes(&owner, std::slice::from_ref(cb_id))
                .await
            {
                tracing::warn!(
                    error = %e,
                    mailbox = %cb_id,
                    "EWS DeleteFolder: failed to record the deferred folder-map prune intent; not destroying"
                );
                destroy_failure = Some(internal_error(
                    action,
                    "failed to record the folder-map prune intent",
                    &e,
                ));
                break;
            }
            match jmap
                .destroy_mailbox(&account_id, cb_id, false, &auth.username, &auth.password)
                .await
            {
                Ok(
                    crate::jmap::MailboxDestroyOutcome::Destroyed
                    | crate::jmap::MailboxDestroyOutcome::AlreadyGone,
                ) => {
                    destroyed_ids.push(cb_id.clone());
                }
                Ok(crate::jmap::MailboxDestroyOutcome::Refused) => {
                    // The mailbox still exists. Its deferred prune intent is
                    // KEPT: the reconcile checks the live hierarchy before
                    // pruning, so a live mailbox is never removed, and retaining
                    // the record is the only way to recover a mailbox that a
                    // CONCURRENT destroy removed while its own reply was lost.
                    tracing::warn!(
                        mailbox = %cb_id,
                        "EWS DeleteFolder: Mailbox/set refused the destroy"
                    );
                    destroy_failure = Some(operation_error_response(
                        &action,
                        "ErrorCannotDeleteObject",
                        "The folder could not be deleted",
                        StatusCode::OK,
                    ));
                    break;
                }
                Err(e) => {
                    // UNKNOWN outcome: reconcile against the live hierarchy.
                    // A CONFIRMED absence means the destroy happened — treat the
                    // mailbox as destroyed and prune it. A CONFIRMED presence
                    // means the destroy did not happen — withdraw the intent so a
                    // later folder-sync replay does not prune a live folder.
                    // A FAILED reconciliation query is UNKNOWN, not present: the
                    // durable intent must be RETAINED as unresolved work (a
                    // retry can no longer rediscover a child that was in fact
                    // destroyed), so it is neither withdrawn nor treated as a
                    // confirmed destroy here.
                    tracing::warn!(error = %e, "EWS DeleteFolder: Mailbox/set destroy failed; reconciling");
                    match jmap
                        .query_all_mailboxes(&auth.username, &auth.password)
                        .await
                    {
                        Ok(m) => {
                            let still_present = m
                                .mailboxes
                                .iter()
                                .any(|mb| mb.id.as_deref() == Some(cb_id.as_str()));
                            if !still_present {
                                destroyed_ids.push(cb_id.clone());
                            }
                            // Still present: keep the deferred prune intent. The
                            // reconcile verifies the live set, so it never prunes
                            // a live mailbox, and retaining the record preserves
                            // the recovery path for a concurrent destroy whose
                            // reply was lost.
                        }
                        Err(recon_err) => {
                            // Unknown: leave the durable intent in place.
                            tracing::warn!(
                                error = %recon_err,
                                mailbox = %cb_id,
                                "EWS DeleteFolder: reconciliation query failed; retaining the deferred prune intent as unresolved"
                            );
                        }
                    }
                    destroy_failure =
                        Some(internal_error(action, "Mailbox/set destroy failed", &e));
                    break;
                }
            }
        }
        // Mirror the destroyed mailboxes into the EAS folder store: prune any
        // `folder_map` row whose ServerId is a destroyed mailbox and journal a
        // `folder-delete`, so an EAS-created folder removed here is no longer
        // advertised by FolderSync/GetHierarchy and already-primed EAS devices
        // receive its Delete. `delete_folders_journaled` is a no-op for ids with
        // no mapping row (e.g. a system folder, whose ServerId is never a JMAP
        // mailbox id). A failed mirror write must NOT be acknowledged as
        // success — the mailbox is already gone, so a stale `folder_map` row
        // would keep EAS advertising a deleted folder.
        //
        // This runs on EVERY path, including a walk that stopped early: the
        // subtree is destroyed deepest-first, so an abort part-way leaves the
        // already-destroyed descendants gone from JMAP. Pruning only on the
        // full-success path would strand their `folder_map` rows (EAS keeps
        // advertising them) and a retry — which re-queries the now-childless
        // hierarchy — could never recover the descendant ids. The destroyed ids
        // were already recorded durably before each destroy (above), so a failed
        // prune here is replayed by the next folder-sync read.
        if !destroyed_ids.is_empty()
            && let Err(e) = state
                .storage
                .delete_folders_journaled(&owner, &destroyed_ids)
                .await
        {
            tracing::warn!(
                error = %e,
                "EWS DeleteFolder: failed to prune EAS folder map for destroyed mailboxes"
            );
            return internal_error(action, "folder_map prune failed", &e);
        }
        if let Some(resp) = destroy_failure {
            return resp;
        }
    }

    success_response("DeleteFolder", "")
}

// ---------------------------------------------------------------------------
// EmptyFolder: destroy every email in the resolved mailbox
// ---------------------------------------------------------------------------

pub(crate) async fn handle_empty_folder(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::EmptyFolder;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    let hard = first_attr(body, "EmptyFolder", "DeleteType")
        .map(|v| v == "HardDelete")
        .unwrap_or(false);
    let include_subfolders = first_attr(body, "EmptyFolder", "SubFolders")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);

    let trash_id: Option<String> = if hard {
        None
    } else {
        jmap.get_mailbox_ids_for_role(&account_id, "trash", &auth.username, &auth.password)
            .await
            .ok()
            .and_then(|ids| ids.into_iter().next())
    };

    let mut folder_ids: Vec<String> = all_attrs(body, Some("FolderIds"), "FolderId", "Id");
    for d in all_attrs(body, Some("FolderIds"), "DistinguishedFolderId", "Id") {
        folder_ids.push(format!("distinguished:{}", d));
    }
    if folder_ids.is_empty() {
        return operation_error_response(
            &action,
            "ErrorMissingFolderForOperation",
            "EmptyFolder request contains no folders",
            StatusCode::OK,
        );
    }

    for id in folder_ids {
        let (explicit, distinguished) = if let Some(d) = id.strip_prefix("distinguished:") {
            (None, Some(d.to_string()))
        } else {
            (Some(id), None)
        };
        let mailbox_id = match resolve_mailbox_target(
            &jmap,
            &account_id,
            &owner,
            explicit.as_deref(),
            distinguished.as_deref(),
            &auth.username,
            &auth.password,
        )
        .await
        {
            MailboxTarget::Id(m) => m,
            MailboxTarget::NotAMailFolder
            | MailboxTarget::MsgFolderRoot
            | MailboxTarget::NotFound => {
                return operation_error_response(
                    &action,
                    "ErrorFolderNotFound",
                    "Folder was not found",
                    StatusCode::OK,
                );
            }
        };

        let this_result = jmap
            .list_email_ids_in_mailbox(&account_id, &mailbox_id, &auth.username, &auth.password)
            .await;
        let in_this: Vec<String> = match this_result {
            Ok(v) => v.into_iter().map(|(jid, _)| jid).collect(),
            Err(e) => return internal_error(action, "Email/query failed", &e),
        };

        // Sub-folder contents, if requested (EWS DeleteFolder semantics on
        // EmptyFolder recurse into subfolders when SubFolders="true").
        let mut all_ids = in_this;
        if include_subfolders {
            // Use paged enumeration so the full hierarchy is visited even when
            // `Mailbox/query` clamps its page below the total mailbox count.
            let all = match jmap
                .query_all_mailboxes(&auth.username, &auth.password)
                .await
            {
                Ok(m) => m,
                Err(e) => return internal_error(action, "Mailbox/query failed", &e),
            };
            // BFS over children
            let mut queue: VecDeque<String> = all
                .mailboxes
                .iter()
                .filter(|m| m.parent_id.as_deref() == Some(mailbox_id.as_str()))
                .filter_map(|m| m.id.clone())
                .collect();
            let mut seen: std::collections::HashSet<String> = queue.iter().cloned().collect();
            while let Some(cur) = queue.pop_front() {
                let cur_ids: Vec<String> = match jmap
                    .list_email_ids_in_mailbox(&account_id, &cur, &auth.username, &auth.password)
                    .await
                {
                    Ok(v) => v.into_iter().map(|(jid, _)| jid).collect(),
                    Err(e) => return internal_error(action, "Email/query failed", &e),
                };
                all_ids.extend(cur_ids);
                for child in all
                    .mailboxes
                    .iter()
                    .filter(|m| m.parent_id.as_deref() == Some(cur.as_str()))
                {
                    if let Some(child_id) = &child.id
                        && seen.insert(child_id.clone())
                    {
                        queue.push_back(child_id.clone());
                    }
                }
            }
        }

        if hard {
            if !all_ids.is_empty()
                && let Err(e) = jmap
                    .destroy_emails(&account_id, &all_ids, &auth.username, &auth.password)
                    .await
            {
                return internal_error(action, "Email/set destroy failed", &e);
            }
        } else if let Some(trash) = trash_id.as_ref() {
            // Soft delete: move each message to Trash via Email/set. The
            // `mailboxIds` patch *replaces* the whole map per email (RFC 8621
            // §5.2), so we explicitly construct a `{trash: true}`-only map —
            // removing every source membership — rather than merely adding
            // Trash on top of the existing set.
            let mut update = serde_json::Map::new();
            for jid in &all_ids {
                update.insert(
                    jid.clone(),
                    serde_json::json!({ "mailboxIds": { trash: true } }),
                );
            }
            if !all_ids.is_empty() {
                let outcome = jmap
                    .update_email_checked(
                        &account_id,
                        &serde_json::Value::Object(update),
                        &auth.username,
                        &auth.password,
                    )
                    .await;
                if let Err(e) = outcome {
                    return internal_error(action, "Email/set move to Trash failed", &e);
                }
            }
        } else {
            // A soft-delete EmptyFolder with no Trash mailbox on the server
            // cannot be honoured; reporting success would hide the messages.
            return operation_error_response(
                &action,
                "ErrorFolderNotFound",
                "No Deleted Items (trash) mailbox exists on this server",
                StatusCode::OK,
            );
        }
    }

    success_response("EmptyFolder", "")
}

// ---------------------------------------------------------------------------
// MarkAllItemsAsRead: set $seen on every message in each resolved folder
// ---------------------------------------------------------------------------

pub(crate) async fn handle_mark_all_items_as_read(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::MarkAllItemsAsRead;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    let mut folder_ids: Vec<String> = all_attrs(body, Some("FolderIds"), "FolderId", "Id");
    for d in all_attrs(body, Some("FolderIds"), "DistinguishedFolderId", "Id") {
        folder_ids.push(format!("distinguished:{}", d));
    }
    if folder_ids.is_empty() {
        return operation_error_response(
            &action,
            "ErrorMissingFolderForOperation",
            "MarkAllItemsAsRead request has no FolderIds",
            StatusCode::OK,
        );
    }

    for id in folder_ids {
        let (explicit, distinguished) = if let Some(d) = id.strip_prefix("distinguished:") {
            (None, Some(d.to_string()))
        } else {
            (Some(id), None)
        };
        let mailbox_id = match resolve_mailbox_target(
            &jmap,
            &account_id,
            &owner,
            explicit.as_deref(),
            distinguished.as_deref(),
            &auth.username,
            &auth.password,
        )
        .await
        {
            MailboxTarget::Id(m) => m,
            MailboxTarget::NotAMailFolder
            | MailboxTarget::MsgFolderRoot
            | MailboxTarget::NotFound => {
                return operation_error_response(
                    &action,
                    "ErrorFolderNotFound",
                    "Folder was not found",
                    StatusCode::OK,
                );
            }
        };

        let ids: Vec<String> = match jmap
            .list_email_ids_in_mailbox(&account_id, &mailbox_id, &auth.username, &auth.password)
            .await
        {
            Ok(v) => v.into_iter().map(|(jid, _)| jid).collect(),
            Err(e) => return internal_error(action, "Email/query failed", &e),
        };

        if ids.is_empty() {
            continue;
        }
        let mut update = serde_json::Map::new();
        for jid in &ids {
            update.insert(jid.clone(), json!({ "keywords/$seen": true }));
        }
        match jmap
            .update_email_checked(
                &account_id,
                &serde_json::Value::Object(update),
                &auth.username,
                &auth.password,
            )
            .await
        {
            Ok(_) => {}
            Err(e) => return internal_error(action, "Email/set mark-read failed", &e),
        }
    }

    success_response("MarkAllItemsAsRead", "")
}

// ---------------------------------------------------------------------------
// FindConversation (MS-OXWSCONV §3.1.4.3)
//
// Groups the folder's messages into conversations by JMAP `threadId` and
// renders one `<t:Conversation>` per thread, ordered by last delivery time.
// ---------------------------------------------------------------------------

pub(crate) async fn handle_find_conversation(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::FindConversation;
    let owner = owner_from_username(&auth.username).to_string();
    let (jmap, account_id) = match jmap_account(state, auth, action).await {
        Ok(t) => t,
        Err(r) => return *r,
    };

    // Parent folder of the conversation listing.
    let parent_explicit = {
        match roxmltree::Document::parse(body) {
            Ok(d) => d
                .descendants()
                .find(|n| n.is_element() && n.tag_name().name() == "ParentFolderId")
                .and_then(|p| {
                    p.descendants()
                        .find(|n| n.is_element() && n.tag_name().name() == "FolderId")
                        .and_then(|n| n.attribute("Id").map(|s| s.to_string()))
                }),
            Err(e) => {
                return internal_error(
                    action,
                    "Malformed FindConversation XML",
                    &anyhow::Error::from(e),
                );
            }
        }
    };
    let _ = parent_explicit;
    let explicit = first_attr(body, "FolderId", "Id");
    let distinguished = first_attr(body, "DistinguishedFolderId", "Id");

    let mailbox_id = match resolve_mailbox_target(
        &jmap,
        &account_id,
        &owner,
        explicit.as_deref(),
        distinguished.as_deref(),
        &auth.username,
        &auth.password,
    )
    .await
    {
        MailboxTarget::Id(m) => m,
        MailboxTarget::NotAMailFolder | MailboxTarget::MsgFolderRoot | MailboxTarget::NotFound => {
            return operation_error_response(
                &action,
                "ErrorFolderNotFound",
                "Parent folder was not found",
                StatusCode::OK,
            );
        }
    };

    // Paging controls (IndexedPageItemView / MaxEntriesReturned).
    let max_entries: u64 = first_attr(body, "IndexedPageItemView", "MaxEntriesReturned")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(50);
    let offset: u64 = first_attr(body, "IndexedPageItemView", "Offset")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);

    // Email/query pages back *messages*, but FindConversation pages
    // *conversations*: a multi-message thread consumes several slots of the
    // source window while advancing the conversation page by one. Keep
    // fetching message batches until we have enough distinct conversations
    // to fill the requested page (or the folder is exhausted), so paging and
    // TotalConversationsInView are computed over conversations, not
    // messages. Bounded by a hard cap so huge folders don't run away.
    let batch: u64 = 200;
    let need_convs = offset.saturating_add(max_entries) as usize;
    let mut all_emails: Vec<crate::jmap::JmapEmail> = Vec::new();
    let mut cursor: u64 = 0;
    let mut done = false;
    while !done {
        let list = match jmap
            .query_emails(crate::jmap::QueryEmailsParams {
                account_id: &account_id,
                filter: Some(json!({"inMailbox": mailbox_id})),
                sort: Some(vec![
                    json!({"property": "receivedAt", "isAscending": false}),
                ]),
                position: cursor,
                limit: batch,
                anchor: None,
                anchor_offset: 0,
                username: &auth.username,
                password: &auth.password,
            })
            .await
        {
            Ok(l) => l,
            Err(e) => return internal_error(action, "Email/query failed", &e),
        };
        cursor = cursor.saturating_add(list.emails.len() as u64);
        done = (list.emails.len() as u64) < batch || cursor >= 10_000;

        // Track the distinct conversation count incrementally so we can
        // stop early once the needed window of conversations is reachable.
        let mut seen = std::collections::HashSet::new();
        for e in all_emails.iter().chain(list.emails.iter()) {
            seen.insert(
                e.thread_id
                    .clone()
                    .or_else(|| e.id.clone())
                    .unwrap_or_default(),
            );
        }
        all_emails.extend(list.emails);
        if seen.len() >= need_convs {
            done = true;
        }
    }

    // Group by threadId, preserving first-appearance order (descending date).
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<&crate::jmap::JmapEmail>> =
        std::collections::HashMap::new();
    for e in &all_emails {
        let thread = e
            .thread_id
            .clone()
            .or_else(|| e.id.clone())
            .unwrap_or_default();
        if !order.contains(&thread) {
            order.push(thread.clone());
        }
        groups.entry(thread).or_default().push(e);
    }

    let total = order.len() as u64;
    let page: Vec<String> = order
        .iter()
        .skip(offset as usize)
        .take(max_entries as usize)
        .cloned()
        .collect();
    let includes_last = offset + page.len() as u64 >= total;

    let mut convs = String::new();
    for thread_id in page {
        let msgs = match groups.get(&thread_id) {
            Some(m) => m,
            None => continue,
        };
        let newest = msgs.first();
        let subject = newest.and_then(|m| m.subject.clone()).unwrap_or_default();
        let last_time = newest
            .and_then(|m| m.received_at.clone())
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
        let preview = newest.and_then(|m| m.preview.clone()).unwrap_or_default();

        let unread = msgs
            .iter()
            .filter(|m| {
                m.keywords
                    .as_ref()
                    .map(|k| !k.contains_key("$seen"))
                    .unwrap_or(true)
            })
            .count();
        let has_att = msgs.iter().any(|m| m.has_attachment == Some(true));
        let senders: Vec<String> = {
            let mut v: Vec<String> = msgs
                .iter()
                .filter_map(|m| m.from.as_ref())
                .flat_map(|from| from.iter().filter_map(|a| a.email.clone()))
                .collect();
            v.sort();
            v.dedup();
            v
        };

        // The ConversationId round-trips back to us via GetConversationItems
        // which feeds it verbatim into a JMAP Email/query `threadId` filter,
        // so it must be the raw JMAP threadId, not a prefixed variant.
        let conv_id = thread_id;
        let _ = write!(
            convs,
            "<t:Conversation>\
             <t:ConversationId Id=\"{id}\"/>\
             <t:ConversationTopic>{topic}</t:ConversationTopic>\
             <t:UniqueRecipients>{recips}</t:UniqueRecipients>\
             <t:GlobalUniqueRecipients>{recips}</t:GlobalUniqueRecipients>\
             <t:UniqueSenders/>\
             <t:GlobalUniqueSenders/>\
             <t:LastDeliveryTime>{last}</t:LastDeliveryTime>\
             <t:Categories/>\
             <t:HasAttachments>{has_att}</t:HasAttachments>\
             <t:MessageCount>{count}</t:MessageCount>\
             <t:GlobalMessageCount>{count}</t:GlobalMessageCount>\
             <t:UnreadCount>{unread}</t:UnreadCount>\
             <t:GlobalUnreadCount>{unread}</t:GlobalUnreadCount>\
             <t:Size>0</t:Size>\
             <t:ItemIds/>\
             <t:Preview>{preview}</t:Preview>\
             </t:Conversation>",
            id = xml_escape(&conv_id),
            topic = xml_escape(&subject),
            recips = senders
                .iter()
                .map(|s| format!("<t:String>{}</t:String>", xml_escape(s)))
                .collect::<String>(),
            last = xml_escape(&last_time),
            has_att = has_att,
            count = msgs.len(),
            unread = unread,
            preview = xml_escape(&preview),
        );
    }

    success_response(
        "FindConversation",
        &format!(
            "<m:Conversations TotalConversationsInView=\"{total}\" IndexedPagingOffset=\"{off}\" IncludesLastItemInRange=\"{incl}\">{convs}</m:Conversations>",
            total = total,
            off = offset + 1,
            incl = includes_last,
            convs = convs,
        ),
    )
}

// ---------------------------------------------------------------------------
// ExpandDL (MS-OXWSDLIST §3.1.4.2)
//
// Stalwart has no distribution lists. Return an Expansion that carries the
// requested mailbox on its own: the shape Classic Outlook expects for "this
// address is not actually a DL", without producing a UI error.
// ---------------------------------------------------------------------------

pub(crate) async fn handle_expand_dl(
    _state: &Arc<AppState>,
    _auth: &AuthContext,
    body: &str,
) -> Response {
    let email_match = roxmltree::Document::parse(body).ok().and_then(|d| {
        d.descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "EmailAddress")
            .and_then(|n| n.text().map(|s| s.to_string()))
    });

    let inner = match email_match {
        Some(email) => format!(
            "<m:DLExpansion TotalItemsInView=\"1\" IncludesLastItemInRange=\"true\">\
             <t:Mailbox><t:EmailAddress>{}</t:EmailAddress></t:Mailbox>\
             </m:DLExpansion>",
            xml_escape(&email)
        ),
        None => {
            "<m:DLExpansion TotalItemsInView=\"0\" IncludesLastItemInRange=\"true\"/>".to_string()
        }
    };
    success_response("ExpandDL", &inner)
}

// ---------------------------------------------------------------------------
// GetUserRetentionPolicyTags / GetSearchableMailboxes / sharing / tracking
//
// Stalwart has no retention-policy, approved-cross-mailbox-search, sharing
// invitation, or transport message-tracking subsystem. Respond with typed
// errors or with the honest single-mailbox view instead of fabricating data.
// ---------------------------------------------------------------------------

pub(crate) async fn handle_get_user_retention_policy_tags(_auth: &AuthContext) -> Response {
    success_response("GetUserRetentionPolicyTags", "<m:RetentionPolicyTags/>")
}

pub(crate) async fn handle_get_searchable_mailboxes(
    _state: &Arc<AppState>,
    auth: &AuthContext,
    _body: &str,
) -> Response {
    // Single-mailbox gateway: the searchable set is exactly the caller's own
    // mailbox. Classic Outlook uses this for its search-scope selector.
    let email = xml_escape(&auth.username);
    let inner = format!(
        "<m:SearchableMailboxes>\
         <t:SearchableMailbox>\
         <t:Guid>00000000-0000-0000-0000-000000000000</t:Guid>\
         <t:PrimarySmtpAddress>{email}</t:PrimarySmtpAddress>\
         <t:IsExternalMailbox>false</t:IsExternalMailbox>\
         <t:DisplayName>{email}</t:DisplayName>\
         <t:IsMembershipGroup>false</t:IsMembershipGroup>\
         <t:ReferenceId>ewsgw</t:ReferenceId>\
         </t:SearchableMailbox>\
         </m:SearchableMailboxes>",
        email = email,
    );
    success_response("GetSearchableMailboxes", &inner)
}

pub(crate) async fn handle_get_sharing_metadata(_auth: &AuthContext) -> Response {
    operation_error_response(
        &EwsAction::GetSharingMetadata,
        "ErrorInvalidSharingMessage",
        "No sharing metadata is available: this mailbox has no sharing invitations",
        StatusCode::OK,
    )
}

pub(crate) async fn handle_get_sharing_folder(_auth: &AuthContext) -> Response {
    operation_error_response(
        &EwsAction::GetSharingFolder,
        "ErrorNoSharingFolderFound",
        "No shared folder is currently provisioned on this mailbox",
        StatusCode::OK,
    )
}

pub(crate) async fn handle_refresh_sharing_folder(_auth: &AuthContext) -> Response {
    operation_error_response(
        &EwsAction::RefreshSharingFolder,
        "ErrorNoSharingFolderFound",
        "No shared folder is currently provisioned on this mailbox",
        StatusCode::OK,
    )
}

pub(crate) async fn handle_get_message_tracking_report(_auth: &AuthContext) -> Response {
    operation_error_response(
        &EwsAction::GetMessageTrackingReport,
        "ErrorNotSupported",
        "Message tracking is not exposed by the gateway (JMAP-only backend)",
        StatusCode::OK,
    )
}

pub(crate) async fn handle_upload_items(_auth: &AuthContext) -> Response {
    // UploadItems imports an item's exported XML blob into a target folder.
    // Faithful import (including attachment content and every item property)
    // is not implementable over JMAP without risking data loss, and the
    // supported clients (Classic Outlook, Outlook Android) do not use this
    // migration-only operation. Fail closed with a truthful error rather than
    // acknowledging an import that did not happen.
    operation_error_response(
        &EwsAction::UploadItems,
        "ErrorNotSupported",
        "UploadItems is not supported; use CreateItem to create messages",
        StatusCode::OK,
    )
}

/// ExportItems bounds: a request may name at most `MAX_EXPORT_ITEMS` items,
/// each item's rendered XML may be at most `MAX_EXPORT_ITEM_BYTES`, and the
/// base64 `Data` across the whole response is capped so one request cannot
/// allocate unbounded memory.
pub(crate) const MAX_EXPORT_ITEMS: usize = 100;
pub(crate) const MAX_EXPORT_ITEM_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_EXPORT_TOTAL_ENCODED_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExportBudget {
    Fits,
    ItemTooLarge,
    TotalExceeded,
}

/// Decide whether an item of `rendered_len` bytes fits, given the base64 bytes
/// already accumulated in this response.
pub(crate) fn export_budget(rendered_len: usize, encoded_total: usize) -> ExportBudget {
    if rendered_len > MAX_EXPORT_ITEM_BYTES {
        return ExportBudget::ItemTooLarge;
    }
    let encoded = rendered_len.div_ceil(3).saturating_mul(4);
    if encoded_total.saturating_add(encoded) > MAX_EXPORT_TOTAL_ENCODED_BYTES {
        return ExportBudget::TotalExceeded;
    }
    ExportBudget::Fits
}

/// The per-item MIME download cap given the raw bytes already fetched. `None`
/// when the aggregate export budget is exhausted (report a per-item size error
/// WITHOUT downloading a blob that would only be discarded), else
/// `min(max_mime, remaining)`.
pub(crate) fn export_fetch_cap(fetched_raw_total: usize, max_mime: usize) -> Option<usize> {
    let remaining = MAX_EXPORT_TOTAL_ENCODED_BYTES.saturating_sub(fetched_raw_total);
    (remaining > 0).then(|| remaining.min(max_mime))
}

/// `ExportItems` ([MS-OXWSBTRF] §3.1.4.1): export the requested items as
/// base64-encoded EWS item XML. Only email items are exportable — the gateway
/// has no exported-XML form for calendar/contact items, so those ids yield a
/// per-item `ErrorItemNotFound` instead of a fabricated success. A backend
/// failure aborts the whole response with `ErrorServerBusy` (retryable) rather
/// than silently omitting the item, which would corrupt a migration.
pub(crate) async fn handle_export_items(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let ids = all_attrs(body, Some("ItemIds"), "ItemId", "Id");
    if ids.is_empty() {
        return operation_error_response(
            &EwsAction::ExportItems,
            "ErrorInvalidRequest",
            "ExportItems requires at least one ItemId",
            StatusCode::OK,
        );
    }
    if ids.len() > MAX_EXPORT_ITEMS {
        return operation_error_response(
            &EwsAction::ExportItems,
            "ErrorInvalidRequest",
            "ExportItems supports at most 100 items per request",
            StatusCode::OK,
        );
    }
    let Some(jmap) = state
        .jmap_client
        .clone()
        .filter(|_| state.cfg.email_enabled)
    else {
        return operation_error_response(
            &EwsAction::ExportItems,
            "ErrorNotSupported",
            "Email is not enabled on this server",
            StatusCode::OK,
        );
    };
    let account_id = match jmap.get_account_id(&auth.username, &auth.password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "ExportItems: JMAP account lookup failed");
            return operation_error_response(
                &EwsAction::ExportItems,
                "ErrorServerBusy",
                "Failed to reach the mail backend",
                StatusCode::SERVICE_UNAVAILABLE,
            );
        }
    };

    let mut messages = String::new();
    let mut encoded_total: usize = 0;
    let mut fetched_raw_total: usize = 0;
    for id in &ids {
        let Some(jmap_id) = crate::email::jmap_id_from_email_server_id(id) else {
            let _ = write!(
                messages,
                "<m:ExportItemsResponseMessage ResponseClass=\"Error\"><m:MessageText>Item is not an email message</m:MessageText><m:ResponseCode>ErrorItemNotFound</m:ResponseCode><m:ItemId Id=\"{}\"/></m:ExportItemsResponseMessage>",
                xml_escape(id)
            );
            continue;
        };
        match jmap
            .get_email_strict(&account_id, jmap_id, &auth.username, &auth.password, true)
            .await
        {
            Ok(Some(email)) => {
                let server_id = crate::email::email_server_id_from_jmap_id(jmap_id);
                let change_key = server_id.clone();
                // Fetch the raw RFC 5322 message so the export carries the
                // attachment bytes: the item XML alone is metadata-only
                // ([MS-OXWSMSG] surfaces `<t:Attachments>` names/sizes, not
                // content), so an attachment-less export would lose data. The
                // fetch is bounded by the REMAINING aggregate budget BEFORE the
                // download, so 100 over-budget items cannot each pull a full
                // MIME blob just to be discarded; a too-large message is
                // reported per item, a backend failure aborts the whole response.
                let Some(fetch_cap) =
                    export_fetch_cap(fetched_raw_total, state.cfg.max_mime_data_bytes())
                else {
                    let _ = write!(
                        messages,
                        "<m:ExportItemsResponseMessage ResponseClass=\"Error\"><m:MessageText>Item is too large to export</m:MessageText><m:ResponseCode>ErrorMessageSizeExceeded</m:ResponseCode><m:ItemId Id=\"{}\"/></m:ExportItemsResponseMessage>",
                        xml_escape(id)
                    );
                    continue;
                };
                let mime = match crate::ews::fetch_message_mime_bounded(
                    state,
                    auth,
                    &account_id,
                    &email,
                    fetch_cap,
                )
                .await
                {
                    Ok(m) => m,
                    Err(e) => {
                        let blob_err = e.downcast_ref::<crate::jmap::BlobFetchError>();
                        let too_large = matches!(
                            blob_err,
                            Some(crate::jmap::BlobFetchError::TooLarge { .. })
                                | Some(crate::jmap::BlobFetchError::RangeTooLarge { .. })
                        );
                        if too_large {
                            // A chunked download with no Content-Length reads
                            // THROUGH the cap before failing: charge the bytes
                            // actually consumed so N over-budget items cannot each
                            // re-read the full cap without spending the aggregate
                            // budget. A header-only rejection consumed no body
                            // (`consumed` = 0), so it is charged nothing.
                            if let Some(crate::jmap::BlobFetchError::TooLarge {
                                consumed, ..
                            }) = blob_err
                            {
                                fetched_raw_total = fetched_raw_total.saturating_add(
                                    usize::try_from(*consumed).unwrap_or(usize::MAX),
                                );
                            }
                            let _ = write!(
                                messages,
                                "<m:ExportItemsResponseMessage ResponseClass=\"Error\"><m:MessageText>Item is too large to export</m:MessageText><m:ResponseCode>ErrorMessageSizeExceeded</m:ResponseCode><m:ItemId Id=\"{}\"/></m:ExportItemsResponseMessage>",
                                xml_escape(id)
                            );
                            continue;
                        }
                        tracing::warn!(error = %e, item_id = %id, "ExportItems: MIME fetch failed");
                        return operation_error_response(
                            &EwsAction::ExportItems,
                            "ErrorServerBusy",
                            "Failed to read an item from the mail backend",
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                    }
                };
                // Bound the TOTAL raw bytes fetched across the request so a
                // request naming many large items cannot allocate unbounded
                // memory before the per-response base64 budget is checked.
                if fetched_raw_total.saturating_add(mime.len()) > MAX_EXPORT_TOTAL_ENCODED_BYTES {
                    let _ = write!(
                        messages,
                        "<m:ExportItemsResponseMessage ResponseClass=\"Error\"><m:MessageText>Item is too large to export</m:MessageText><m:ResponseCode>ErrorMessageSizeExceeded</m:ResponseCode><m:ItemId Id=\"{}\"/></m:ExportItemsResponseMessage>",
                        xml_escape(id)
                    );
                    continue;
                }
                fetched_raw_total = fetched_raw_total.saturating_add(mime.len());
                // Reject an oversized render BEFORE building it: XML escaping can
                // expand a value up to 6x, so a check on the finished buffer does
                // not bound that buffer.
                if crate::email::ews_message_xml_upper_bound(
                    &email,
                    &server_id,
                    &change_key,
                    mime.len(),
                ) > MAX_EXPORT_ITEM_BYTES
                {
                    let _ = write!(
                        messages,
                        "<m:ExportItemsResponseMessage ResponseClass=\"Error\"><m:MessageText>Item is too large to export</m:MessageText><m:ResponseCode>ErrorMessageSizeExceeded</m:ResponseCode><m:ItemId Id=\"{}\"/></m:ExportItemsResponseMessage>",
                        xml_escape(id)
                    );
                    continue;
                }
                let item_xml = crate::email::render_jmap_email_as_ews_message_with_mime(
                    &email,
                    &server_id,
                    &change_key,
                    Some(&mime),
                );
                // Defense in depth: the actual render must still fit the budget.
                let budget = export_budget(item_xml.len(), encoded_total);
                if budget != ExportBudget::Fits {
                    let _ = write!(
                        messages,
                        "<m:ExportItemsResponseMessage ResponseClass=\"Error\"><m:MessageText>Item is too large to export</m:MessageText><m:ResponseCode>ErrorMessageSizeExceeded</m:ResponseCode><m:ItemId Id=\"{}\"/></m:ExportItemsResponseMessage>",
                        xml_escape(id)
                    );
                    continue;
                }
                encoded_total =
                    encoded_total.saturating_add(item_xml.len().div_ceil(3).saturating_mul(4));
                let data = STANDARD.encode(item_xml.as_bytes());
                let _ = write!(
                    messages,
                    "<m:ExportItemsResponseMessage ResponseClass=\"Success\"><m:ResponseCode>NoError</m:ResponseCode><m:ItemId Id=\"{}\" ChangeKey=\"{}\"/><m:Data>{}</m:Data></m:ExportItemsResponseMessage>",
                    xml_escape(id),
                    xml_escape(&change_key),
                    data
                );
            }
            Ok(None) => {
                let _ = write!(
                    messages,
                    "<m:ExportItemsResponseMessage ResponseClass=\"Error\"><m:MessageText>Item does not exist</m:MessageText><m:ResponseCode>ErrorItemNotFound</m:ResponseCode><m:ItemId Id=\"{}\"/></m:ExportItemsResponseMessage>",
                    xml_escape(id)
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, item_id = %id, "ExportItems: email fetch failed");
                return operation_error_response(
                    &EwsAction::ExportItems,
                    "ErrorServerBusy",
                    "Failed to read an item from the mail backend",
                    StatusCode::SERVICE_UNAVAILABLE,
                );
            }
        }
    }

    soap_ok(format!(
        r#"<m:ExportItemsResponse xmlns:m="{}" xmlns:t="{}"><m:ResponseMessages>{}</m:ResponseMessages></m:ExportItemsResponse>"#,
        EWS_MSG_NS, EWS_TYPE_NS, messages
    ))
}

// ---------------------------------------------------------------------------
// SetUserConfiguration / DeleteUserConfiguration (MS-OXWSUSRCFG)
// ---------------------------------------------------------------------------

/// Folder key used as the storage primary-key discriminator. When the request
/// carries an `<m:DistinguishedFolderId Id=".."/>` we store it as the
/// (lowercased) distinguished name; otherwise we store the raw FolderId.
fn config_folder_key(body: &str) -> String {
    if let Some(d) = first_attr(body, "DistinguishedFolderId", "Id") {
        d.to_ascii_lowercase()
    } else if let Some(f) = first_attr(body, "FolderId", "Id") {
        f
    } else {
        "msgfolderroot".to_string()
    }
}

/// Capture the raw inner XML of the first child of `uc_node` named `tag`.
/// `body` is the original request text so ranges map back into the source.
fn raw_inner_xml<'a>(uc_node: roxmltree::Node<'_, 'a>, body: &'a str, tag: &str) -> Option<String> {
    let node = uc_node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == tag)?;
    let r = node.range();
    let full = body.get(r.start..r.end)?;
    // Strip the outer element: everything up to and including '>' from the
    // start tag, and the matching '</...>' at the end.
    let after_open = full.find('>')?;
    let before_close = full.rfind("</")?;
    if after_open >= before_close {
        Some(String::new())
    } else {
        Some(full[after_open + 1..before_close].to_string())
    }
}

/// Handles both SetUserConfiguration and UpdateUserConfiguration. The
/// dispatcher passes the already-detected action, since it is determined by
/// the XML local name (namespace-prefix agnostic); sniffing raw text here
/// would misclassify a request using a non-`m` prefix.
pub(crate) async fn handle_set_user_configuration(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
    action: EwsAction,
) -> Response {
    debug_assert!(matches!(
        action,
        EwsAction::SetUserConfiguration | EwsAction::UpdateUserConfiguration
    ));
    let owner = owner_from_username(&auth.username).to_string();
    let folder_key = config_folder_key(body);

    let doc = match roxmltree::Document::parse(body) {
        Ok(d) => d,
        Err(e) => {
            return operation_error_response(
                &action,
                "ErrorInvalidRequest",
                &format!("Malformed SetUserConfiguration XML: {e}"),
                StatusCode::BAD_REQUEST,
            );
        }
    };
    let uc_node = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "UserConfiguration");
    let Some(uc_node) = uc_node else {
        return operation_error_response(
            &action,
            "ErrorInvalidRequest",
            "SetUserConfiguration request has no <m:UserConfiguration> element",
            StatusCode::BAD_REQUEST,
        );
    };
    let name_node = uc_node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "UserConfigurationName");
    let Some(name_node) = name_node else {
        return operation_error_response(
            &action,
            "ErrorInvalidRequest",
            "SetUserConfiguration request has no UserConfigurationName",
            StatusCode::BAD_REQUEST,
        );
    };
    let Some(name) = name_node.attribute("Name").map(|s| s.to_string()) else {
        return operation_error_response(
            &action,
            "ErrorInvalidRequest",
            "UserConfigurationName has no Name attribute",
            StatusCode::BAD_REQUEST,
        );
    };

    let dictionary = raw_inner_xml(uc_node, body, "Dictionary");
    let xml_data = raw_inner_xml(uc_node, body, "XmlData");
    let binary_data = raw_inner_xml(uc_node, body, "BinaryData");

    match state
        .storage
        .put_user_config(
            &owner,
            &folder_key,
            &name,
            dictionary.as_deref(),
            xml_data.as_deref(),
            binary_data.as_deref(),
        )
        .await
    {
        Ok(_) => success_response(
            match action {
                EwsAction::UpdateUserConfiguration => "UpdateUserConfiguration",
                _ => "SetUserConfiguration",
            },
            "",
        ),
        Err(e) => internal_error(action, "user_config persistence failed", &e),
    }
}

pub(crate) async fn handle_delete_user_configuration(
    state: &Arc<AppState>,
    auth: &AuthContext,
    body: &str,
) -> Response {
    let action = EwsAction::DeleteUserConfiguration;
    let owner = owner_from_username(&auth.username).to_string();
    let folder_key = config_folder_key(body);

    let Some(name) = first_attr(body, "UserConfigurationName", "Name") else {
        return operation_error_response(
            &action,
            "ErrorInvalidRequest",
            "DeleteUserConfiguration request has no UserConfigurationName",
            StatusCode::BAD_REQUEST,
        );
    };

    match state
        .storage
        .delete_user_config(&owner, &folder_key, &name)
        .await
    {
        Ok(_) => success_response("DeleteUserConfiguration", ""),
        Err(e) => internal_error(action, "user_config delete failed", &e),
    }
}

#[cfg(test)]
mod tests;
