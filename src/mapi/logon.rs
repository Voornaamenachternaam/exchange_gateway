// src/mapi/logon.rs
//
// `RopLogon` server-side bootstrap (MS-OXCROPS §2.2.3.1). Resolves the
// request's Essdn (legacyExchangeDN) to a mailbox address, authenticates the
// session (Basic via the existing `AuthVerifier`, or bearer/HMA via the
// `oidc::TokenVerifier`), and allocates a `Session` in the `SessionManager`.
//
// legacyExchangeDN is an X.500-style DN Outlook sends verbatim, e.g.:
//   /o=Example/ou=First Administrative Group/cn=Recipients/cn=user
// Stalwart has no such directory; the gateway maps the trailing
// `cn=<name>` of the Recipients RDN to the Stalwart mailbox address and
// authenticates the supplied Basic credentials against Stalwart. This keeps
// the gateway stateless about Stalwart's directory layout while still
// emitting the canonical `RopLogon` success envelope Outlook expects.
//
// The success envelope is the exact [MS-OXCROPS] §2.2.3.1.2 private-mailbox
// shape: LogonFlags, the 13 well-known FolderIds ([MS-OXCSTOR] §2.2.1.1.3),
// ResponseFlags, MailboxGuid, ReplId, ReplGuid, LogonTime, GwartTime and
// StoreState. The MailboxGuid/ReplGuid are stable per-mailbox hashes; the
// well-known FIDs are resolved from the JMAP mailbox roles when the backend
// answers, and fall back to 0 (the hierarchy table stays authoritative).

#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use crate::config::Config;
use crate::mapi::rops::{RopErrorCode, RopLogonRequest, RopLogonSuccess};
use crate::mapi::session::{SessionManager, SessionPrincipal};
use crate::mapi::store;
use std::collections::HashSet;
use uuid::Uuid;

/// The legacyExchangeDN segments the gateway recognises for builder/email
/// routing. The trailing `cn=` under `cn=Recipients` names the local mailbox.
const DN_PREFIX: &str = "/o=";

/// `LogonFlags.Private` ([MS-OXCSTOR] §2.2.1.1.1).
const LOGON_FLAG_PRIVATE: u8 = 0x01;
const RECIPIENTS_CONTAINER: &str = "/cn=Recipients/cn=";

/// The authenticated result of a `RopLogon` attempt: either a session id and
/// the success envelope, or an error code with a label.
///
/// `RopLogonSuccess` is boxed (it carries 13 folder ids, three GUIDs and the
/// logon timestamp ≈ 160 B on the wire); `LogonOutcome` is the only
/// field-that-large, boxing keeps the enum payload small and
/// `clippy::large_enum_variant` happy.
#[derive(Debug, Clone)]
pub enum LogonOutcome {
    Success {
        session_id: Uuid,
        logon_id: u8,
        envelope: Box<RopLogonSuccess>,
    },
    Failure {
        /// The client's requested `OutputHandleIndex` from the RopLogon
        /// request ([MS-OXCROPS] §2.2.3.1.5). The failure response carries
        /// this — NOT the request's LogonId — in the OutputHandleIndex byte.
        output_handle_index: u8,
        error: RopErrorCode,
    },
}

/// Trust-prefix check: the DN must start with the gateway's configured
/// organisation name (`/o=<org>/`). A brute-force probe of an attacker who
/// knows a valid org name is rate-limited by `rate_limit.rs`; the org-prefix
/// gate stops trivial cross-tenant up-prefix attacks.
pub fn dn_organisation(dn: &str) -> Option<&str> {
    let trimmed = dn.strip_prefix(DN_PREFIX)?;
    let end = trimmed.find('/')?;
    Some(&trimmed[..end])
}

/// Resolve the trailing `cn=<local-name>` under the Recipients container to
/// a mailbox local-part. For a DN of the form:
///
///   /o=ExampleOrg/ou=…/cn=Recipients/cn=user
///
/// returns `Some("user")`. For O365-style DNs that include a `cn`-only
/// dotted form it returns the final, rightmost component.
pub fn recipient_local_name(dn: &str) -> Option<String> {
    let idx = dn.find(RECIPIENTS_CONTAINER)?;
    let rest = dn
        .get(idx.saturating_add(RECIPIENTS_CONTAINER.len())..)
        .unwrap_or_default();
    if rest.is_empty() {
        return None;
    }
    // The RDN value is everything up to the next `/`, unescaped in the
    // simple case. Phase 0 supports the unescaped form; an escaped `%xx`
    // sequence is rejected to fail closed.
    let name = rest.split('/').next().unwrap_or(rest);
    if name.is_empty() || name.contains('%') {
        return None;
    }
    Some(name.to_string())
}

/// Compose the canonical email address for a resolved local-part using the
/// configured `mail_domain`. The result must be a leaf user mailbox; the
/// gateway does not support multi-domain mailboxes in Phase 0 (those would
/// need a per-user domain lookup the existing directory.rs already provides
/// for the EWS ResolveNames path — wired in Phase 1).
pub fn compose_email(local: &str, cfg: &Config) -> Option<String> {
    if local.is_empty() || cfg.mail_domain.is_empty() {
        return None;
    }
    // Basic ASCII-email sanity; the existing `util.rs` validation helpers do
    // the strict check at the EWS surface, reused here.
    if !local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-' || b == b'+')
    {
        return None;
    }
    Some(format!("{local}@{}", cfg.mail_domain))
}

/// Attempt a `RopLogon` with Basic auth. `password` is the Basic-auth
/// password the transport extracted from the request's Authorization header.
/// `state` is shared app state used to reach Stalwart for credential
/// verification and to allocate the session.
pub async fn logon_basic(
    req: &RopLogonRequest,
    password: Option<&str>,
    cfg: &Config,
    auth_verifier: &crate::auth::AuthVerifier,
    sessions: &SessionManager,
    jmap: Option<&crate::jmap::JmapClient>,
) -> LogonOutcome {
    let Some(local) = recipient_local_name(&req.essdn) else {
        return LogonOutcome::Failure {
            output_handle_index: req.output_handle_index,
            error: RopErrorCode::InvalidParameter,
        };
    };
    let Some(email) = compose_email(&local, cfg) else {
        return LogonOutcome::Failure {
            output_handle_index: req.output_handle_index,
            error: RopErrorCode::InvalidParameter,
        };
    };
    // Cross-tenant DN protection: require the org prefix to match the
    // configured organisation, when one is configured. Practically this
    // stops an `/o=EvilOrg/...` DN from probing a Stalwart mailbox.
    if let Some(expected_org) = cfg_org_prefix(cfg) {
        match dn_organisation(&req.essdn) {
            Some(actual) if actual == expected_org => {}
            _ => {
                return LogonOutcome::Failure {
                    output_handle_index: req.output_handle_index,
                    error: RopErrorCode::AccessDenied,
                };
            }
        }
    }
    // [MS-OXCSTOR] §2.2.1.1.1: `LogonFlags.Private` distinguishes a private
    // mailbox logon from a public-folder logon. The gateway exposes no public
    // folder store, and the success envelope below is the PRIVATE layout
    // (§2.2.3.1.2). Echoing non-private flags while writing the private tail
    // would make a client parsing the public layout (§2.2.3.1.3) misread the
    // fields, so refuse an unsupported public logon up front.
    if req.logon_flags.as_u8() & LOGON_FLAG_PRIVATE == 0 {
        return LogonOutcome::Failure {
            output_handle_index: req.output_handle_index,
            error: RopErrorCode::AccessDenied,
        };
    }
    let Some(pw) = password else {
        return LogonOutcome::Failure {
            output_handle_index: req.output_handle_index,
            error: RopErrorCode::AccessDenied,
        };
    };
    if !auth_verifier.verify(&email, pw).await {
        return LogonOutcome::Failure {
            output_handle_index: req.output_handle_index,
            error: RopErrorCode::AccessDenied,
        };
    }

    let secret = secrecy::SecretString::from(password.unwrap_or_default().to_string());
    // A backend outage during logon is a retryable failure, not a mailbox
    // with no Inbox: answering Success with zeroed well-known ids made
    // Outlook cache a broken hierarchy.
    let folder_ids = match canonical_folder_ids(jmap, &email, Some(&secret)).await {
        Ok(ids) => ids,
        Err(error) => {
            tracing::warn!(error = %error, "logon: cannot resolve well-known folder ids");
            return LogonOutcome::Failure {
                output_handle_index: req.output_handle_index,
                error: RopErrorCode::DiskError,
            };
        }
    };
    let envelope = build_success_envelope(req, &folder_ids, &email);
    let session_id = sessions.create(SessionPrincipal {
        email,
        basic_auth: true,
    });
    // Bind the LogonId the client chose onto the session so subsequent
    // Execute ROPs can validate it, and seed handle index 0 (the mailbox
    // root Outlook opens first) with a synthetic Root folder handle. The
    // leaf folder handles (Inbox/Calendar/Contacts/...) are populated lazily
    // on the first `RopGetHierarchyTable` from the JMAP mailbox list, so we
    // do not need backend I/O on the Connect round-trip.
    sessions.set_logon_id(&session_id, req.logon_id);
    // §2.2.3.13.1: `RopWritePerUserInformation` carries a trailing ReplGuid
    // only for a PRIVATE logon; remember the flag the client logged on with.
    sessions.with_session_mut(&session_id, |s| {
        s.set_private_logon(req.logon_flags.as_u8() & LOGON_FLAG_PRIVATE != 0);
    });
    sessions.with_session_mut(&session_id, |s| {
        s.set_handle(
            0,
            crate::mapi::session::Handle::Folder {
                backend_id: "ROOT".to_string(),
                kind: crate::mapi::session::FolderKind::Root,
            },
        );
    });
    LogonOutcome::Success {
        session_id,
        logon_id: req.logon_id,
        envelope: Box::new(envelope),
    }
}

/// Build the `RopLogonSuccess` envelope ([MS-OXCROPS] §2.2.3.1.2). The
/// mailbox and replica GUIDs are deterministic per-address hashes, so every
/// Connect for the same mailbox resolves to the same store identity.
pub fn build_success_envelope(
    req: &RopLogonRequest,
    folder_ids: &[u64; 13],
    email: &str,
) -> RopLogonSuccess {
    let (mailbox_guid, repl_id, repl_guid) = mailbox_identity(email);
    RopLogonSuccess {
        output_handle_index: req.output_handle_index,
        return_value: RopErrorCode::Success,
        logon_flags: req.logon_flags,
        folder_ids: *folder_ids,
        // [MS-OXCSTOR] §2.2.1.1.3: Reserved (0x01) MUST be set; the user owns
        // the mailbox (OwnerRight) and may send from it (SendAsRight).
        response_flags: 0x01 | 0x02 | 0x04,
        mailbox_guid,
        repl_id,
        repl_guid,
        logon_time: logon_time_now(),
        // Constant GWART currency: the gateway's address-type configuration
        // never changes at runtime, so the client never needs to refresh it.
        gwart_time: 1,
        store_state: 0,
    }
}

/// Stable per-mailbox identity: `(MailboxGuid, ReplId, ReplGuid)`. Derived
/// from a SHA-256 of the normalised address so two logons of one mailbox
/// agree, and two mailboxes never collide.
fn mailbox_identity(email: &str) -> ([u8; 16], u16, [u8; 16]) {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(email.trim().to_ascii_lowercase().as_bytes());
    let mut mailbox_guid = [0u8; 16];
    let (mailbox_bytes, repl_bytes) = digest.split_at(16);
    mailbox_guid.copy_from_slice(mailbox_bytes);
    // RFC 4122 version 4 / variant bits so the value is a well-formed GUID.
    mailbox_guid[6] = (mailbox_guid[6] & 0x0F) | 0x40;
    mailbox_guid[8] = (mailbox_guid[8] & 0x3F) | 0x80;
    let mut repl_guid = [0u8; 16];
    repl_guid.copy_from_slice(repl_bytes);
    repl_guid[6] = (repl_guid[6] & 0x0F) | 0x40;
    repl_guid[8] = (repl_guid[8] & 0x3F) | 0x80;
    // ReplId is the short form of the REPLGUID and MUST be the SAME value the
    // store stamps into every Folder/Message ObjectId ([MS-OXCDATA] §2.2.1.1:
    // `REPLID(16) · GlobalCounter(48)`). A hash-derived value here would make
    // the client-minted ids from `RopGetLocalReplicaIds` name a replica the
    // store never uses, so reuse the store's single replica id.
    let repl_id = crate::mapi::store::REPLID;
    (mailbox_guid, repl_id, repl_guid)
}

/// The per-mailbox replica GUID advertised at logon and handed out by
/// `RopGetLocalReplicaIds` for every allocated GID range.
pub fn replica_guid(email: &str) -> [u8; 16] {
    mailbox_identity(email).2
}

/// The server's current UTC time in the `LogonTime` structure layout
/// ([MS-OXCROPS] §2.2.3.1.2.1).
fn logon_time_now() -> [u8; 8] {
    use chrono::{Datelike, Timelike, Utc};
    let now = Utc::now();
    let mut time = [0u8; 8];
    time[0] = u8::try_from(now.second()).unwrap_or(0);
    time[1] = u8::try_from(now.minute()).unwrap_or(0);
    time[2] = u8::try_from(now.hour()).unwrap_or(0);
    time[3] = u8::try_from(now.weekday().num_days_from_sunday()).unwrap_or(0);
    time[4] = u8::try_from(now.day()).unwrap_or(0);
    time[5] = u8::try_from(now.month()).unwrap_or(0);
    let year = u16::try_from(now.year()).unwrap_or(0);
    time[6..8].copy_from_slice(&year.to_le_bytes());
    time
}

/// The 13 well-known folder ids in the [MS-OXCSTOR] §2.2.1.1.3 slot order.
///
/// Root (slot 0) and the IPM subtree (slot 3) alias the gateway's synthetic
/// root: the mailbox hierarchy is flat, so the root IS the IPM subtree.
/// Inbox/Outbox/Sent Items/Deleted Items (slots 4–7) resolve to the JMAP
/// mailbox whose `role` matches.
///
/// A backend failure is a TYPED error, never a zeroed slot table: the well-known
/// ids are what Outlook opens first, and a silent `[0; 13]` made the client
/// believe the mailbox has no Inbox. A configuration with no JMAP backend (or
/// no credentials) legitimately has no backend ids to resolve and returns the
/// synthetic root only.
pub async fn canonical_folder_ids(
    jmap: Option<&crate::jmap::JmapClient>,
    username: &str,
    password: Option<&secrecy::SecretString>,
) -> Result<[u64; 13], crate::error::GatewayError> {
    let root = store::folder_id_from_backend("ROOT");
    let mut ids = [0u64; 13];
    ids[0] = root; // Mailbox Root
    ids[3] = root; // Interpersonal messages subtree
    let (Some(client), Some(pw)) = (jmap, password) else {
        return Ok(ids);
    };
    let mailboxes = client
        .query_all_mailboxes(username, pw)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "logon: mailbox listing failed");
            crate::error::GatewayError::Protocol {
                context: format!("logon mailbox listing failed: {e}"),
                source: None,
            }
        })?;
    for (slot, role) in [(4usize, "inbox"), (5, "outbox"), (6, "sent"), (7, "trash")] {
        if let Some(id) = mailboxes
            .mailboxes
            .iter()
            .find(|m| m.role.as_deref() == Some(role))
            .and_then(|m| m.id.as_deref())
            && let Some(entry) = ids.get_mut(slot)
        {
            *entry = store::folder_id_from_backend(id);
        }
    }
    Ok(ids)
}

/// Whether the gateway is configured with an organisation prefix to enforce
/// on incoming DNs. Returns the prefix (`None` if unconfigured; the absence
/// of a configuration disables the gate). The org name is taken verbatim
/// from `Config::mapi_org` (set via `GATEWAY_MAPI_ORG`); it is *not* derived
/// from `mail_domain`, which previously produced a DNS label that never
/// matched Outlook's `legacyExchangeDN` org name and rejected every
/// legitimate logon.
fn cfg_org_prefix(cfg: &Config) -> Option<String> {
    let org = cfg.mapi_org.trim();
    if org.is_empty() {
        None
    } else {
        Some(org.to_string())
    }
}

/// Returns the set of valid directory-name segments the gateway will accept
/// in the `ou=` slot of a legacyExchangeDN. Currently just informational;
/// used by unit tests to assert that `ou=*` is not constrained (Outlook's
/// own organisation-unit naming is arbitrary).
pub fn allowed_ou_segments() -> HashSet<&'static str> {
    HashSet::new()
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
mod tests;
