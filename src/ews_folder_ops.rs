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
    // UploadItems is a streaming operation Classic Outlook does not use
    // interactively; it is only exercised by mailbox-migration tooling.
    operation_error_response(
        &EwsAction::UploadItems,
        "ErrorNotSupported",
        "UploadItems streaming is not supported; use CreateItem for new messages",
        StatusCode::OK,
    )
}

pub(crate) async fn handle_export_items(_auth: &AuthContext) -> Response {
    operation_error_response(
        &EwsAction::ExportItems,
        "ErrorNotSupported",
        "ExportItems streaming is not supported; use GetItem for message retrieval",
        StatusCode::OK,
    )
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
mod tests {
    use super::*;

    #[test]
    fn first_attr_extracts_id() {
        let xml = r#"<m:GetFolder xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="abc123" ChangeKey="1"/></m:FolderIds></m:GetFolder>"#;
        assert_eq!(first_attr(xml, "FolderId", "Id"), Some("abc123".into()));
        assert_eq!(first_attr(xml, "FolderId", "ChangeKey"), Some("1".into()));
        assert_eq!(first_attr(xml, "Nope", "Id"), None);
    }

    #[test]
    fn all_attrs_scoped_to_container() {
        let xml = r#"<m:DeleteFolder xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="a"/><t:FolderId Id="b"/></m:FolderIds><t:FolderId Id="outside"/></m:DeleteFolder>"#;
        let ids = all_attrs(xml, Some("FolderIds"), "FolderId", "Id");
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn raw_inner_xml_extracts_fragment() {
        let body = r#"<m:SetUserConfiguration xmlns:m="m" xmlns:t="t"><m:UserConfiguration><t:UserConfigurationName Name="X"/><t:XmlData><a b="1">hi</a></t:XmlData></m:UserConfiguration></m:SetUserConfiguration>"#;
        let doc = roxmltree::Document::parse(body).unwrap();
        let uc = doc
            .descendants()
            .find(|n| n.tag_name().name() == "UserConfiguration")
            .unwrap();
        let inner = raw_inner_xml(uc, body, "XmlData").unwrap();
        assert_eq!(inner, r#"<a b="1">hi</a>"#);
    }

    #[test]
    fn config_folder_key_defaults_to_root() {
        assert_eq!(
            config_folder_key("<m:SetUserConfiguration/>"),
            "msgfolderroot"
        );
        let with_dist = r#"<m:SetUserConfiguration xmlns:m="m" xmlns:t="t"><m:UserConfiguration><t:UserConfigurationName Name="X"><t:DistinguishedFolderId Id="Calendar"/></t:UserConfigurationName></m:UserConfiguration></m:SetUserConfiguration>"#;
        assert_eq!(config_folder_key(with_dist), "calendar");
    }

    #[test]
    fn folder_id_element_is_wellformed() {
        let el = folder_id_el("id<>");
        assert!(el.contains("Id=\"id&lt;&gt;\""));
        assert!(el.contains("ChangeKey=\"1\""));
    }

    // ---- DeleteFolder hard-delete mirror tests ---------------------------

    use axum::routing::{get, post};
    use serde_json::{Value, json};
    use std::sync::Arc as StdArc;
    use tokio::sync::Mutex as TokioMutex;

    /// Minimal JMAP stub for the hard-delete path: a session, a `Mailbox/query`
    /// that returns `mailboxes` (each `{"id","parentId"}`), a `Mailbox/get`
    /// that echoes them, an empty `Email/query` (no messages to destroy), and a
    /// `Mailbox/set` that reports every requested destroy as destroyed (unless
    /// its id is in `refuse`, which is answered as a `notDestroyed` refusal).
    async fn spawn_delete_stub(mailboxes: Vec<Value>) -> (String, StdArc<TokioMutex<Vec<Value>>>) {
        spawn_delete_stub_refusing(mailboxes, Vec::new()).await
    }

    /// As [`spawn_delete_stub`] but every id in `refuse` is answered with a
    /// `Mailbox/set` `notDestroyed` refusal (`mailboxHasChild`), modelling a
    /// mid-walk abort after some descendants were already destroyed.
    async fn spawn_delete_stub_refusing(
        mailboxes: Vec<Value>,
        refuse: Vec<String>,
    ) -> (String, StdArc<TokioMutex<Vec<Value>>>) {
        use axum::response::Response;
        let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let session_base = base.clone();
        let mailboxes_for_api = mailboxes.clone();
        let base_calls = calls.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                            "capabilities": {}
                        }))
                    }
                }),
            )
            .route(
                "/",
                post(move |body: String| {
                    let calls = base_calls.clone();
                    let mailboxes = mailboxes_for_api.clone();
                    let refuse = refuse.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let method_calls = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let mut responses = Vec::new();
                        for call in method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let args = call.get(1).cloned().unwrap_or(Value::Null);
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let (mname, result) = match name {
                                "Mailbox/query" => {
                                    let ids: Vec<Value> = mailboxes
                                        .iter()
                                        .filter_map(|m| m.get("id").cloned())
                                        .collect();
                                    ("Mailbox/query", json!({"accountId": "a", "ids": ids}))
                                }
                                "Mailbox/get" => {
                                    ("Mailbox/get", json!({"accountId": "a", "list": mailboxes}))
                                }
                                "Email/query" => {
                                    ("Email/query", json!({"accountId": "a", "ids": [], "total": 0}))
                                }
                                // RFC 8620 §3.6.2: every invocation gets a
                                // response. The gateway batches
                                // `Email/query`+`Email/get`, and a missing
                                // `Email/get` entry is a malformed reply the
                                // client must fail closed on, so the stub
                                // answers it (an empty page: no messages to
                                // destroy).
                                "Email/get" => (
                                    "Email/get",
                                    json!({"accountId": "a", "list": [], "state": "s"}),
                                ),
                                "Mailbox/set" => {
                                    let destroy: Vec<String> = args
                                        .get("destroy")
                                        .and_then(|v| v.as_array())
                                        .map(|a| {
                                            a.iter()
                                                .filter_map(|v| v.as_str().map(str::to_string))
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let mut destroyed: Vec<String> = Vec::new();
                                    let mut not_destroyed = serde_json::Map::new();
                                    for mb in destroy {
                                        if refuse.contains(&mb) {
                                            not_destroyed.insert(
                                                mb,
                                                json!({"type": "mailboxHasChild"}),
                                            );
                                        } else {
                                            destroyed.push(mb);
                                        }
                                    }
                                    (
                                        "Mailbox/set",
                                        json!({
                                            "accountId": "a",
                                            "destroyed": destroyed,
                                            "notDestroyed": Value::Object(not_destroyed),
                                        }),
                                    )
                                }
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp =
                            json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, calls)
    }

    /// An EWS hard-delete of an EAS-created folder must prune its `folder_map`
    /// row and journal a `folder-delete`, so EAS `FolderSync`/`GetHierarchy`
    /// stop advertising it and primed devices receive its Delete.
    #[tokio::test]
    async fn hard_delete_prunes_eas_folder_map_and_journals() {
        let (base, _calls) = spawn_delete_stub(vec![
            json!({"id": "mb-parent", "parentId": null}),
            json!({"id": "mb-child", "parentId": "mb-parent"}),
        ])
        .await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        for (sid, name) in [("mb-parent", "Parent"), ("mb-child", "Child")] {
            storage
                .upsert_folder_journaled(
                    crate::storage::FolderUpsertParams {
                        owner,
                        server_id: sid,
                        parent_id: "0",
                        display_name: name,
                        folder_type: 12,
                        backend_kind: "jmap",
                        backend_id: sid,
                    },
                    "folder-add",
                )
                .await
                .unwrap();
        }
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-parent"/></m:FolderIds></m:DeleteFolder>"#;
        let resp = handle_delete_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("NoError"), "hard delete must succeed: {text}");
        assert!(
            state
                .storage
                .get_folder(owner, "mb-parent")
                .await
                .unwrap()
                .is_none(),
            "the parent mapping must be pruned"
        );
        assert!(
            state
                .storage
                .get_folder(owner, "mb-child")
                .await
                .unwrap()
                .is_none(),
            "the descendant mapping must be pruned"
        );
        let journal = state
            .storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap();
        let deletes: Vec<&str> = journal
            .iter()
            .filter(|r| r.op == "folder-delete")
            .map(|r| r.server_id.as_str())
            .collect();
        assert!(
            deletes.contains(&"mb-parent") && deletes.contains(&"mb-child"),
            "both destroyed mailboxes must be journaled as folder-delete: {deletes:?}"
        );
        assert!(
            state
                .storage
                .list_pending_folder_prunes(owner)
                .await
                .unwrap()
                .is_empty(),
            "a successful delete must leave no deferred-prune rows behind"
        );
    }

    /// A hard-delete whose JMAP mailbox ids have NO `folder_map` row (e.g. a
    /// system mailbox referenced by a native id) must still succeed — the
    /// mirror is a no-op, never an error.
    #[tokio::test]
    async fn hard_delete_without_mapping_row_journals_nothing() {
        let (base, _calls) =
            spawn_delete_stub(vec![json!({"id": "mb-sys", "parentId": null})]).await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let owner = "u@example.com";
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-sys"/></m:FolderIds></m:DeleteFolder>"#;
        let resp = handle_delete_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("NoError"),
            "an unmapped delete must succeed: {text}"
        );
        let journal = state
            .storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap();
        assert!(
            journal.iter().all(|r| r.op != "folder-delete"),
            "an unmapped mailbox must journal nothing"
        );
    }

    /// A hard-delete whose pre-destroy prune-intent record cannot be written
    /// must NOT be acknowledged as success, and must NOT destroy the mailbox:
    /// without a durable work list a destroyed mailbox would stay advertised by
    /// EAS (a stale `folder_map` row with no `folder-delete`) and a retry —
    /// rebuilding the subtree from the now-childless hierarchy — could never
    /// recover its id. The record is therefore FAIL-CLOSED.
    #[tokio::test]
    async fn hard_delete_record_failure_is_internal_error_and_destroys_nothing() {
        let (base, calls) = spawn_delete_stub(vec![json!({"id": "mb-1", "parentId": null})]).await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Folder",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        // Close the pool so the pre-destroy prune-intent record cannot execute;
        // JMAP calls are HTTP and still succeed. The record is FAIL-CLOSED, so
        // the mailbox is NOT destroyed when its intent cannot be durably
        // recorded.
        state.storage.pool().close().await;
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:DeleteFolder>"#;
        let resp = handle_delete_folder(&state, &auth, body).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "a failed mirror write must surface as a retryable server error"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("ErrorInternalServerError"),
            "the fault must be a retryable EWS code, got: {text}"
        );
        // The fail-closed guard must have aborted BEFORE the destructive call:
        // no `Mailbox/set` destroy may have reached the backend.
        let recorded = calls.lock().await;
        assert!(
            !recorded.iter().any(|c| c["method"] == "Mailbox/set"),
            "a failed prune-intent record must not destroy the mailbox: {recorded:?}"
        );
    }

    /// A walk that aborts part-way (a mid-subtree `Mailbox/set` refusal) must
    /// still mirror the mailboxes destroyed before the abort: they are already
    /// gone from JMAP, and a retry re-queries the now-childless hierarchy so it
    /// could never recover their ids — leaving their `folder_map` rows
    /// advertised by EAS forever.
    #[tokio::test]
    async fn hard_delete_partial_failure_prunes_destroyed_descendants() {
        // Root → child; the child destroys cleanly, the root is refused
        // (`mailboxHasChild`), modelling an abort after the descendant is gone.
        let (base, _calls) = spawn_delete_stub_refusing(
            vec![
                json!({"id": "mb-root", "parentId": null}),
                json!({"id": "mb-child", "parentId": "mb-root"}),
            ],
            vec!["mb-root".to_string()],
        )
        .await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        for (sid, name) in [("mb-root", "Root"), ("mb-child", "Child")] {
            storage
                .upsert_folder_journaled(
                    crate::storage::FolderUpsertParams {
                        owner,
                        server_id: sid,
                        parent_id: "0",
                        display_name: name,
                        folder_type: 12,
                        backend_kind: "jmap",
                        backend_id: sid,
                    },
                    "folder-add",
                )
                .await
                .unwrap();
        }
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-root"/></m:FolderIds></m:DeleteFolder>"#;
        let resp = handle_delete_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("ErrorCannotDeleteObject"),
            "a refused destroy must surface as a delete error: {text}"
        );
        assert!(
            state
                .storage
                .get_folder(owner, "mb-child")
                .await
                .unwrap()
                .is_none(),
            "the destroyed descendant's mapping must be pruned on the failure path"
        );
        assert!(
            state
                .storage
                .get_folder(owner, "mb-root")
                .await
                .unwrap()
                .is_some(),
            "the refused root's mapping must be preserved"
        );
        let journal = state
            .storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap();
        assert!(
            journal
                .iter()
                .any(|r| r.op == "folder-delete" && r.server_id == "mb-child"),
            "the destroyed descendant must be journaled as folder-delete"
        );
        assert!(
            journal
                .iter()
                .all(|r| r.op != "folder-delete" || r.server_id != "mb-root"),
            "the refused root must not be journaled as deleted"
        );
    }

    /// Spawn a JMAP stub where the initial hierarchy walk succeeds but
    /// `Mailbox/set` returns HTTP 500 (an UNKNOWN destroy outcome) and every
    /// SUBSEQUENT `Mailbox/query` (the handler's reconciliation probe) also
    /// returns HTTP 500, so the reconciliation cannot confirm whether the
    /// mailbox still exists.
    async fn spawn_delete_stub_unknown_outcome() -> String {
        use axum::response::Response;
        use std::sync::atomic::{AtomicBool, Ordering};
        let saw_set = StdArc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let session_base = base.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                            "capabilities": {}
                        }))
                    }
                }),
            )
            .route(
                "/",
                post(move |body: String| {
                    let saw_set = saw_set.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let name = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .and_then(|a| a.first())
                            .and_then(|c| c.get(0))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if name == "Mailbox/set" {
                            saw_set.store(true, Ordering::SeqCst);
                            return Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("backend down"))
                                .unwrap();
                        }
                        // Any `Mailbox/query` AFTER the failed destroy is the
                        // reconciliation probe: fail it (unknown outcome).
                        if name == "Mailbox/query" && saw_set.load(Ordering::SeqCst) {
                            return Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("backend down"))
                                .unwrap();
                        }
                        let mut responses = Vec::new();
                        for call in req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default()
                        {
                            let mname = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            let result = match mname {
                                "Mailbox/query" => json!({"accountId": "a", "ids": ["mb-1"], "total": 1}),
                                "Mailbox/get" => json!({"accountId": "a", "list": [{"id": "mb-1", "name": "Folder", "parentId": null}]}),
                                "Email/query" => json!({"accountId": "a", "ids": [], "total": 0}),
                                "Email/get" => json!({"accountId": "a", "list": []}),
                                _ => json!({"accountId": "a"}),
                            };
                            responses.push(json!([mname, result, cid]));
                        }
                        let resp = json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// When `Mailbox/set` returns an UNKNOWN outcome (transport error) and the
    /// reconciliation `Mailbox/query` ALSO fails, the durable prune intent must
    /// be RETAINED (not withdrawn as if the folder were confirmed present): a
    /// retry can no longer rediscover a child that was in fact destroyed, so
    /// dropping the intent would let EAS advertise its stale mapping forever.
    #[tokio::test]
    async fn hard_delete_unknown_outcome_retains_pending_intent() {
        let base = spawn_delete_stub_unknown_outcome().await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Folder",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:DeleteFolder DeleteType="HardDelete" xmlns:m="m" xmlns:t="t"><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:DeleteFolder>"#;
        let resp = handle_delete_folder(&state, &auth, body).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "an unknown destroy outcome must surface as a retryable error"
        );
        assert!(
            state
                .storage
                .list_pending_folder_prunes(owner)
                .await
                .unwrap()
                .contains(&"mb-1".to_string()),
            "an unknown outcome must RETAIN the prune intent as unresolved work"
        );
        assert!(
            state
                .storage
                .get_folder(owner, "mb-1")
                .await
                .unwrap()
                .is_some(),
            "the mapping must NOT be pruned when absence is unconfirmed"
        );
    }

    /// Spawn a JMAP stub that accepts a `Mailbox/set` rename of `rename_id`,
    /// recording the wire calls so a test can assert the update was issued.
    async fn spawn_rename_stub(
        rename_id: &'static str,
    ) -> (String, StdArc<TokioMutex<Vec<Value>>>) {
        use axum::response::Response;
        let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let session_base = base.clone();
        let base_calls = calls.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                            "capabilities": {}
                        }))
                    }
                }),
            )
            .route(
                "/",
                post(move |body: String| {
                    let calls = base_calls.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let method_calls = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let mut responses = Vec::new();
                        for call in method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let args = call.get(1).cloned().unwrap_or(Value::Null);
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let (mname, result) = match name {
                                "Mailbox/set" => {
                                    // Report the rename as applied.
                                    (
                                        "Mailbox/set",
                                        json!({
                                            "accountId": "a",
                                            "updated": { rename_id: Value::Null },
                                        }),
                                    )
                                }
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp =
                            json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, calls)
    }

    /// An EWS `UpdateFolder` rename of an EAS-created mail folder must mirror
    /// the new DisplayName into `folder_map` AND journal a `folder-update`, so
    /// EAS `GetHierarchy` stops advertising the old name and already-primed
    /// devices receive the change.
    #[tokio::test]
    async fn update_folder_rename_mirrors_eas_folder_map_and_journals() {
        let (base, _calls) = spawn_rename_stub("mb-1").await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Old Name",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="mb-1"/><t:Updates><t:SetFolderField><t:Folder><t:DisplayName>New Name</t:DisplayName></t:Folder></t:SetFolderField></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#;
        let resp = handle_update_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("NoError"), "rename must succeed: {text}");
        let row = state
            .storage
            .get_folder(owner, "mb-1")
            .await
            .unwrap()
            .expect("the mapping row must survive the rename");
        assert_eq!(
            row.display_name, "New Name",
            "the mirrored DisplayName must reflect the rename"
        );
        let journal = state
            .storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap();
        assert!(
            journal
                .iter()
                .any(|r| r.op == "folder-update" && r.server_id == "mb-1"),
            "the rename must be journaled as folder-update: {:?}",
            journal
                .iter()
                .map(|r| (&r.op, &r.server_id))
                .collect::<Vec<_>>()
        );
    }

    /// An EWS `UpdateFolder` rename of a mailbox that has NO `folder_map` row
    /// (one EAS never advertised) must succeed but journal NOTHING — the mirror
    /// never fabricates an EAS-visible folder.
    #[tokio::test]
    async fn update_folder_rename_without_mapping_row_journals_nothing() {
        let (base, _calls) = spawn_rename_stub("mb-unmapped").await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="mb-unmapped"/><t:Updates><t:SetFolderField><t:Folder><t:DisplayName>Renamed</t:DisplayName></t:Folder></t:SetFolderField></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#;
        let resp = handle_update_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("NoError"), "rename must succeed: {text}");
        assert!(
            state
                .storage
                .get_folder(owner, "mb-unmapped")
                .await
                .unwrap()
                .is_none(),
            "an unmapped mailbox must not gain a folder_map row"
        );
        let journal = state
            .storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap();
        assert!(
            journal.iter().all(|r| r.op != "folder-update"),
            "an unmapped mailbox must journal no folder-update"
        );
    }

    /// Spawn a JMAP stub whose `Mailbox/set` reports NO update at all (the id is
    /// in neither `updated` nor `notUpdated`), so `update_mailbox` returns
    /// `Ok(false)`.
    async fn spawn_rename_stub_unapplied() -> String {
        use axum::response::Response;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let session_base = base.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                            "capabilities": {}
                        }))
                    }
                }),
            )
            .route(
                "/",
                post(move |body: String| async move {
                    let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let method_calls = req
                        .get("methodCalls")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let mut responses = Vec::new();
                    for call in method_calls {
                        let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                        let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                        let result = match name {
                            // Report NO update: `updated` empty, no `notUpdated`.
                            "Mailbox/set" => json!({"accountId": "a", "updated": {}}),
                            _ => json!({"accountId": "a"}),
                        };
                        responses.push(json!([name, result, id]));
                    }
                    let resp = json!({"methodResponses": responses, "sessionState": "s"});
                    Response::builder()
                        .status(200)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                        .unwrap()
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        base
    }

    /// Build an app state with a single JMAP-backed `folder_map` row
    /// (`mb-1`/`Old Name`, top-level) against the given stub base.
    async fn state_with_mapped_folder(base: String) -> StdArc<crate::models::AppState> {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner: "u@example.com",
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Old Name",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)))
    }

    fn update_folder_body(id: &str, name: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="{id}"/><t:Updates><t:SetFolderField><t:Folder><t:DisplayName>{name}</t:DisplayName></t:Folder></t:SetFolderField></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#
        )
    }

    async fn body_text(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).to_string()
    }

    /// When the backend reports the rename as NOT applied, the handler must fail
    /// (never mirror a name the backend never adopted) and leave `folder_map`
    /// and the journal untouched.
    #[tokio::test]
    async fn update_folder_rename_not_applied_by_backend_does_not_mirror() {
        let base = spawn_rename_stub_unapplied().await;
        let state = state_with_mapped_folder(base).await;
        let auth = AuthContext {
            username: "u@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let resp =
            handle_update_folder(&state, &auth, &update_folder_body("mb-1", "New Name")).await;
        let text = body_text(resp).await;
        assert!(
            !text.contains("NoError"),
            "an unapplied rename must not be acknowledged as success: {text}"
        );
        let row = state
            .storage
            .get_folder("u@example.com", "mb-1")
            .await
            .unwrap()
            .expect("the mapping row must survive");
        assert_eq!(
            row.display_name, "Old Name",
            "the unapplied rename must not be mirrored into folder_map"
        );
        let journal = state
            .storage
            .list_folder_journal_since("u@example.com", 0, i64::MAX)
            .await
            .unwrap();
        assert!(
            journal.iter().all(|r| r.op != "folder-update"),
            "an unapplied rename must journal no folder-update"
        );
    }

    /// A rename of an EAS-visible folder to a reserved system-folder name must be
    /// rejected BEFORE the backend is touched, leaving the mapping and journal
    /// untouched.
    #[tokio::test]
    async fn update_folder_rename_to_reserved_name_rejected_before_backend() {
        let (base, calls) = spawn_rename_stub("mb-1").await;
        let state = state_with_mapped_folder(base).await;
        let auth = AuthContext {
            username: "u@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let resp = handle_update_folder(&state, &auth, &update_folder_body("mb-1", "Inbox")).await;
        let text = body_text(resp).await;
        assert!(
            !text.contains("NoError"),
            "a reserved-name rename must be rejected: {text}"
        );
        assert!(
            calls
                .lock()
                .await
                .iter()
                .all(|c| c["method"] != "Mailbox/set"),
            "a reserved-name rename must not reach the backend"
        );
        let row = state
            .storage
            .get_folder("u@example.com", "mb-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.display_name, "Old Name");
    }

    /// A rename to a name longer than the [MS-ASCMD] §6.13 64-character bound
    /// must be rejected before the backend is touched.
    #[tokio::test]
    async fn update_folder_rename_too_long_rejected_before_backend() {
        let (base, calls) = spawn_rename_stub("mb-1").await;
        let state = state_with_mapped_folder(base).await;
        let auth = AuthContext {
            username: "u@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let long_name = "x".repeat(65);
        let resp =
            handle_update_folder(&state, &auth, &update_folder_body("mb-1", &long_name)).await;
        let text = body_text(resp).await;
        assert!(
            !text.contains("NoError"),
            "an over-length rename must be rejected: {text}"
        );
        assert!(
            calls
                .lock()
                .await
                .iter()
                .all(|c| c["method"] != "Mailbox/set"),
            "an over-length rename must not reach the backend"
        );
    }

    /// A rename colliding (case-insensitively) with a sibling under the same
    /// parent must be rejected before the backend is touched.
    #[tokio::test]
    async fn update_folder_rename_sibling_collision_rejected_before_backend() {
        let (base, calls) = spawn_rename_stub("mb-1").await;
        let state = state_with_mapped_folder(base).await;
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner: "u@example.com",
                    server_id: "mb-2",
                    parent_id: "0",
                    display_name: "Sibling",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-2",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let auth = AuthContext {
            username: "u@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let resp =
            handle_update_folder(&state, &auth, &update_folder_body("mb-1", "sibling")).await;
        let text = body_text(resp).await;
        assert!(
            !text.contains("NoError"),
            "a sibling-name collision must be rejected: {text}"
        );
        assert!(
            calls
                .lock()
                .await
                .iter()
                .all(|c| c["method"] != "Mailbox/set"),
            "a sibling-name collision must not reach the backend"
        );
    }

    /// An unmapped mailbox (one EAS never advertised) is renamed freely: the
    /// validation applies only to EAS-visible folders.
    #[tokio::test]
    async fn update_folder_rename_unmapped_mailbox_allows_reserved_name() {
        let (base, calls) = spawn_rename_stub("mb-unmapped").await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: "u@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let resp =
            handle_update_folder(&state, &auth, &update_folder_body("mb-unmapped", "Inbox")).await;
        let text = body_text(resp).await;
        assert!(
            text.contains("NoError"),
            "an unmapped mailbox rename must not be constrained by EAS name rules: {text}"
        );
        assert!(
            calls
                .lock()
                .await
                .iter()
                .any(|c| c["method"] == "Mailbox/set"),
            "an unmapped mailbox rename must reach the backend"
        );
    }

    /// A JMAP stub for `MoveFolder`: `Mailbox/query` reports the destination
    /// mailbox (and, when asked for the moved mailbox's own id, its role), and
    /// `Mailbox/set` reports the reparent as applied.
    async fn spawn_move_stub() -> (String, StdArc<TokioMutex<Vec<Value>>>) {
        use axum::response::Response;
        let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let session_base = base.clone();
        let base_calls = calls.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                            "capabilities": {}
                        }))
                    }
                }),
            )
            .route(
                "/",
                post(move |body: String| {
                    let calls = base_calls.clone();
                    async move {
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
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let (mname, result) = match name {
                                "Mailbox/query" => (
                                    "Mailbox/query",
                                    json!({"accountId": "a", "ids": ["mb-dest"], "total": 1}),
                                ),
                                // `eas_parent_id_for_mailbox` resolves a system
                                // destination by listing mailboxes and reading the
                                // role; a user destination is resolved by the
                                // folder_map row and never reaches here.
                                "Mailbox/get" => (
                                    "Mailbox/get",
                                    json!({"accountId": "a", "list": [
                                        {"id": "mb-dest", "name": "Destination", "role": "inbox"}
                                    ]}),
                                ),
                                "Mailbox/set" => (
                                    "Mailbox/set",
                                    json!({"accountId": "a", "updated": {"mb-1": Value::Null}}),
                                ),
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp = json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, calls)
    }

    /// A recursive EAS `FolderDelete` walks the subtree under the per-OWNER
    /// tree lock (`Storage::lock_folder_tree`) so a REPARENT cannot slip between
    /// a node's membership revalidation and its destroy. The move side must
    /// therefore take the SAME lock: while it is held, an EWS `MoveFolder` may
    /// not touch the backend or the mirror.
    #[tokio::test]
    async fn move_folder_waits_for_the_folder_tree_lock() {
        let (base, calls) = spawn_move_stub().await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Projects",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let tree = state.storage.lock_folder_tree(owner).await;
        let body = r#"<?xml version="1.0"?><m:MoveFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:FolderId Id="mb-dest"/></m:ToFolderId><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:MoveFolder>"#;
        let moving = {
            let state = state.clone();
            tokio::spawn(async move {
                let auth = AuthContext {
                    username: "u@example.com".to_string(),
                    password: SecretString::from("pw"),
                };
                handle_move_folder(&state, &auth, body).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !moving.is_finished(),
            "a reparent must wait for the tree lock a recursive delete holds"
        );
        // No MUTATING backend call may have escaped while the lock was held
        // (read-only address resolution before the lock is fine).
        assert!(
            !calls
                .lock()
                .await
                .iter()
                .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Mailbox/set")),
            "the reparent must not reach the backend while the tree lock is held"
        );
        drop(tree);
        let resp = moving.await.expect("move task");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&bytes).contains("NoError"),
            "the move completes once the tree lock is released"
        );
        let row = state.storage.get_folder(owner, "mb-1").await.unwrap();
        assert!(row.is_some(), "the mapping must survive the deferred move");
    }

    /// An EWS `MoveFolder` reparents the backend mailbox, but the backend move does
    /// NOT touch `folder_map`: without a mirror the stored ParentId stays stale, so
    /// a later rename's sibling-collision check validates against the wrong parent
    /// and EAS keeps the folder under its old parent. The mirror must write the new
    /// ParentId and journal a `folder-update`.
    #[tokio::test]
    async fn move_folder_mirrors_parent_into_eas_folder_map() {
        let (base, _calls) = spawn_move_stub().await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Projects",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .unwrap();
        // The destination is another EAS-visible (mapped) folder, so its EAS
        // ParentId IS its mailbox id.
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-dest",
                    parent_id: "0",
                    display_name: "Archive",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-dest",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:MoveFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:FolderId Id="mb-dest"/></m:ToFolderId><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:MoveFolder>"#;
        let resp = handle_move_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("NoError"), "move must succeed: {text}");
        let row = state
            .storage
            .get_folder(owner, "mb-1")
            .await
            .unwrap()
            .expect("the mapping row must survive the move");
        assert_eq!(
            row.parent_id, "mb-dest",
            "the mirrored ParentId must reflect the new parent"
        );
        assert_eq!(
            row.display_name, "Projects",
            "the move must not touch the display name"
        );
        let journal = state
            .storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap();
        assert!(
            journal
                .iter()
                .any(|r| r.op == "folder-update" && r.server_id == "mb-1"),
            "the reparent must be journaled as folder-update: {:?}",
            journal
                .iter()
                .map(|r| (&r.op, &r.server_id))
                .collect::<Vec<_>>()
        );
    }

    /// A JMAP stub for `MoveFolder` whose backend move (`Mailbox/set`) succeeds
    /// but whose subsequent mailbox-listing lookup (the `Mailbox/get` behind
    /// `query_mailboxes`) fails with HTTP 500. This models a transient outage
    /// striking between the reparent and the ParentId mirror.
    async fn spawn_move_stub_failing_parent_lookup() -> (String, StdArc<TokioMutex<Vec<Value>>>) {
        use axum::response::Response;
        let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let session_base = base.clone();
        let base_calls = calls.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                            "capabilities": {}
                        }))
                    }
                }),
            )
            .route(
                "/",
                post(move |body: String| {
                    let calls = base_calls.clone();
                    async move {
                        let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let method_calls = req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        for call in &method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let args = call.get(1).cloned().unwrap_or(Value::Null);
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                        }
                        // The mailbox-listing lookup fails; the move itself does not.
                        if method_calls
                            .iter()
                            .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Mailbox/get"))
                        {
                            return Response::builder()
                                .status(500)
                                .body(axum::body::Body::from("backend down"))
                                .unwrap();
                        }
                        let mut responses = Vec::new();
                        for call in method_calls {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            let (mname, result) = match name {
                                "Mailbox/set" => (
                                    "Mailbox/set",
                                    json!({"accountId": "a", "updated": {"mb-1": Value::Null}}),
                                ),
                                _ => (name, json!({"accountId": "a"})),
                            };
                            responses.push(json!([mname, result, id]));
                        }
                        let resp = json!({"methodResponses": responses, "sessionState": "s"});
                        Response::builder()
                            .status(200)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                            .unwrap()
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, calls)
    }

    /// A `MoveFolder` whose destination EAS `ParentId` cannot be resolved (the
    /// mailbox lookup fails transiently) must NOT be applied at all: proceeding
    /// would change the backend parent while the EAS `ParentId` stayed stale, so
    /// EAS would keep advertising the folder under its old parent. The
    /// destination is resolved BEFORE the backend move, so the failure is
    /// answered with a retryable error, the backend is left untouched, and the
    /// mapping row is unchanged.
    #[tokio::test]
    async fn move_folder_parent_lookup_failure_is_not_acknowledged() {
        let (base, calls) = spawn_move_stub_failing_parent_lookup().await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-1",
                    parent_id: "0",
                    display_name: "Projects",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-1",
                },
                "folder-add",
            )
            .await
            .unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: owner.to_string(),
            password: SecretString::from("pw"),
        };
        // The destination is a mailbox EAS never advertised (no `folder_map`
        // row), so resolving its EAS ParentId requires the mailbox listing that
        // fails here.
        let body = r#"<?xml version="1.0"?><m:MoveFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:FolderId Id="mb-foreign"/></m:ToFolderId><m:FolderIds><t:FolderId Id="mb-1"/></m:FolderIds></m:MoveFolder>"#;
        let resp = handle_move_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        // The destination is resolved BEFORE the backend move, so an unresolved
        // ParentId rejects the move up front: the backend reparent must NOT have
        // run, and the move must be retryable rather than acknowledged with a
        // stale ParentId.
        assert!(
            !calls
                .lock()
                .await
                .iter()
                .any(|c| c.get("method").and_then(|v| v.as_str()) == Some("Mailbox/set")),
            "an unresolved destination must reject the move BEFORE the backend Mailbox/set"
        );
        assert!(
            text.contains("ErrorInternalServerError"),
            "the move must fail with a retryable ErrorInternalServerError: {text}"
        );
        assert!(
            !text.contains("NoError"),
            "an unresolved parent mirror must not be acknowledged: {text}"
        );
        let row = state
            .storage
            .get_folder(owner, "mb-1")
            .await
            .unwrap()
            .expect("the mapping row must survive");
        assert_eq!(
            row.parent_id, "0",
            "a failed parent resolution must not write a stale/incorrect ParentId"
        );
    }

    /// C3: `CopyFolder` lists the account's mailboxes ONCE for the whole
    /// operation — the destination resolution, every source resolution and the
    /// recursive copy all read that one listing.
    ///
    /// The request names a distinguished destination plus two sources (one with
    /// a child), which the per-level implementation answered with four
    /// `Mailbox/query` calls (one role lookup + one listing per recursion
    /// level). It must now be exactly one, and the response must still carry
    /// one `FolderId` per requested folder in REQUEST order.
    #[tokio::test]
    async fn copy_folder_lists_mailboxes_once_per_operation() {
        use axum::response::Response;
        use serde_json::{Value, json};

        let mailboxes = vec![
            json!({"id": "mbx-inbox", "name": "Inbox", "parentId": null, "role": "inbox"}),
            json!({"id": "src-1", "name": "Projects", "parentId": null, "role": null}),
            json!({"id": "src-1-child", "name": "Sub", "parentId": "src-1", "role": null}),
            json!({"id": "src-2", "name": "Notes", "parentId": null, "role": null}),
        ];
        let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
        let created_counter = StdArc::new(std::sync::atomic::AtomicUsize::new(0));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let session_base = base.clone();
        let api_calls = calls.clone();
        let api_mailboxes = mailboxes.clone();
        let api_created = created_counter.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                get(move || {
                    let base = session_base.clone();
                    async move {
                        axum::Json(json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                            "capabilities": {}
                        }))
                    }
                }),
            )
            .route(
                "/",
                post(move |body: String| {
                    let calls = api_calls.clone();
                    let mailboxes = api_mailboxes.clone();
                    let created = api_created.clone();
                    async move {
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
                            calls
                                .lock()
                                .await
                                .push(json!({"method": name, "args": args.clone()}));
                            let result = match name {
                                "Mailbox/query" => {
                                    let ids: Vec<Value> =
                                        mailboxes.iter().filter_map(|m| m.get("id").cloned()).collect();
                                    json!({"accountId": "a", "ids": ids, "total": ids.len()})
                                }
                                "Mailbox/get" => json!({"accountId": "a", "list": mailboxes}),
                                "Mailbox/set" => {
                                    let mut created_map = serde_json::Map::new();
                                    if let Some(create) = args.get("create").and_then(|v| v.as_object()) {
                                        for key in create.keys() {
                                            let n = created
                                                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                            created_map.insert(
                                                key.clone(),
                                                json!({"id": format!("new-{n}")}),
                                            );
                                        }
                                    }
                                    json!({"accountId": "a", "created": created_map})
                                }
                                "Email/query" => json!({"accountId": "a", "ids": [], "total": 0}),
                                "Email/get" => json!({"accountId": "a", "list": []}),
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
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: "u@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        // Destination: distinguished Inbox. Sources: src-2 FIRST, then src-1
        // (which has a child) — request order must survive.
        let body = r#"<?xml version="1.0"?><m:CopyFolder xmlns:m="m" xmlns:t="t"><m:ToFolderId><t:DistinguishedFolderId Id="inbox"/></m:ToFolderId><m:FolderIds><t:FolderId Id="src-2"/><t:FolderId Id="src-1"/></m:FolderIds></m:CopyFolder>"#;
        let resp = handle_copy_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);

        let calls = calls.lock().await.clone();
        let mailbox_queries = calls
            .iter()
            .filter(|c| c.get("method").and_then(|m| m.as_str()) == Some("Mailbox/query"))
            .count();
        assert_eq!(
            mailbox_queries, 1,
            "the whole CopyFolder must list the mailboxes ONCE: {calls:?}"
        );
        assert!(text.contains("NoError"), "copy must succeed: {text}");

        // One FolderId per requested folder, in request order: the first copy
        // is `src-2` (Notes), the second is `src-1` (Projects).
        let folders_at = text.find("<m:Folders>").expect("Folders element");
        let folders = &text[folders_at..];
        let first = folders.find("new-0").expect("first copy rendered");
        let second = folders.find("new-1").expect("second copy rendered");
        assert!(
            first < second,
            "FolderIds must follow the request order: {folders}"
        );

        // Four mailboxes created: src-2's copy, then src-1's copy + its child.
        let creates: Vec<&Value> = calls
            .iter()
            .filter(|c| c.get("method").and_then(|m| m.as_str()) == Some("Mailbox/set"))
            .collect();
        assert_eq!(creates.len(), 3, "one create per copied folder: {calls:?}");
    }

    #[tokio::test]
    async fn update_folder_without_display_name_is_invalid_property() {
        // A SetFolderField without a DisplayName is a client error, not a
        // panic path: the handler must answer ErrorInvalidProperty.
        let (base, _calls) = spawn_rename_stub("mb-1").await;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(crate::models::AppState::new(cfg, StdArc::new(storage)));
        let auth = AuthContext {
            username: "u@example.com".to_string(),
            password: SecretString::from("pw"),
        };
        let body = r#"<?xml version="1.0"?><m:UpdateFolder xmlns:m="m" xmlns:t="t"><m:FolderChanges><t:FolderChange><t:FolderId Id="mb-1"/><t:Updates></t:Updates></t:FolderChange></m:FolderChanges></m:UpdateFolder>"#;
        let resp = handle_update_folder(&state, &auth, body).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.contains("ErrorInvalidProperty"),
            "missing DisplayName must be rejected: {text}"
        );
    }
}
