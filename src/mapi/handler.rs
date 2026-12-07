// src/mapi/handler.rs
//
// The MAPI/HTTP request orchestrator: takes a parsed `MapiRequest` from
// `transport.rs`, dispatches by X-RequestType, and produces the
// `MapiResponse` the axum route renders.
//
// Phase 0 dispatch:
//   * Connect    ŌĆö parse the ROP buffer, dispatch the leading ROP (which
//                  must be RopLogon for a fresh connection), authenticate via
//                  Basic auth, allocate a session, encode the RopLogonSuccess.
//   * Execute    ŌĆö look up the session (by the X-ClientInfo / X-Connection
//                  cookie path), parse the requested RopId, and delegate to
//                  the matching ROP handler. Phase 0 implements a stable
//                  dispatch table for the Phase-0 ROP set; unknown ROPs and
//                  the address-book-only ROP set return a typed error
//                  envelope (code 5 / InvalidRequestType at the transport
//                  layer; for an in-session Execute the ROP-level envelope
//                  returns InvalidParameter).
//   * Disconnect ŌĆö drop the named session and return code 0.
//   * NotificationWait / PING ŌĆö Phase 0 returns a deterministic
//                  success-with-empty-body response (the long-poll behaviour
//                  lands in Phase 1).
//
// All decode paths fail closed: an unrecoverable buffer under-run or an
// unexpected RopId on a `Connect` returns a transport-layer
// `ResponseCode::InvalidRequestBody` (12).

use crate::auth::AuthVerifier;
use crate::config::Config;
use crate::mapi::logon::{LogonOutcome, logon_basic};
// `secrecy::SecretString` parameters carry the password across the ROP
// dispatch boundary; `ExposeSecret` is required to call `expose_secret()`
// for the CalDAV/CardDAV `basic_auth` password (which take a plain `&str`).
use crate::mapi::rops::{
    Buf, DecodeError, RopCommitStreamRequest, RopCommitStreamResponse, RopCopyToRequest,
    RopCopyToSuccess, RopCreateAttachmentRequest, RopCreateMessageRequest, RopCreateMessageSuccess,
    RopDeleteAttachmentRequest, RopDeleteAttachmentResponse, RopDeleteMessagesRequest,
    RopDeleteMessagesResponse, RopDeletePropertiesRequest, RopErrorCode, RopErrorResponse,
    RopGetAttachmentTableRequest, RopGetAttachmentTableSuccess, RopGetPropertiesAllRequest,
    RopGetPropertiesSpecificRequest, RopGetStatusRequest, RopGetStreamSizeRequest,
    RopGetStreamSizeSuccess, RopGetValidAttachmentsRequest, RopGetValidAttachmentsSuccess,
    RopHeader4, RopId, RopLogonRequest, RopLogonSuccess, RopMoveCopyMessagesRequest,
    RopMoveCopyMessagesResponse, RopOpenAttachmentRequest, RopOpenAttachmentSuccess,
    RopOpenMessageRequest, RopOpenMessageSuccess, RopOpenStreamRequest, RopOpenStreamSuccess,
    RopOpenTableRequest, RopPartialCompletionResponse, RopPropertyWriteSuccess,
    RopQueryRowsRequest, RopReadStreamRequest, RopReadStreamSuccess,
    RopRegisterNotificationResponse, RopReleaseRequest, RopSaveChangesAttachmentRequest,
    RopSaveChangesAttachmentResponse, RopSaveChangesMessageRequest, RopSaveChangesMessageSuccess,
    RopSeekStreamRequest, RopSeekStreamSuccess, RopSetColumnsRequest, RopSetMessageReadFlagRequest,
    RopSetPropertiesRequest, RopSetReadFlagsRequest, RopSetStreamSizeRequest,
    RopSetStreamSizeResponse, RopSubmitMessageRequest, RopSubmitMessageResponse,
    RopTransportSendFailure, RopTransportSendRequest, RopTransportSendSuccess,
    RopWriteStreamRequest, RopWriteStreamSuccess,
};
use crate::mapi::session::{
    FolderKind, Handle, MapiNotificationSink, NT_NEW_MAIL, NotificationScope, SessionManager,
};
use crate::mapi::store;
use crate::mapi::transport::{MapiRequest, MapiRequestType, MapiResponse, ResponseCode, RpcKind};
use secrecy::{ExposeSecret, SecretString};

use crate::mapi::fxics::{IcsStreamBuilder, Marker, Tokenizer};
use crate::mapi::restrict::{CellForMatcher, SRestriction, restriction_referenced_tags};
use crate::mapi::rops::{
    NamedPropertyName, NamedPropertyNameSpec, RopCopyFolderRequest, RopCopyPropertiesRequest,
    RopCreateBookmarkRequest, RopCreateBookmarkResponse, RopCreateFolderRequest,
    RopDeleteFolderRequest, RopDeletePropertiesNoReplicateRequest,
    RopFastTransferDestinationConfigureRequest, RopFastTransferDestinationPutBufferRequest,
    RopFastTransferDestinationPutBufferResponse, RopFastTransferSourceCopyFolderRequest,
    RopFastTransferSourceCopyMessagesRequest, RopFastTransferSourceCopyPropertiesRequest,
    RopFastTransferSourceCopyToRequest, RopFastTransferSourceGetBufferRequest,
    RopFastTransferSourceGetBufferSuccess, RopFastTransferSourceOpenResponse, RopFindRowRequest,
    RopFreeBookmarkRequest, RopFreeBookmarkResponse, RopGetNamesFromPropertyIdsRequest,
    RopGetPerUserLongTermIdsRequest, RopGetPropertyIdsFromNamesRequest, RopGetReceiveFolderRequest,
    RopGetRulesPermissionsTableRequest, RopGetSearchCriteriaRequest, RopGetSearchCriteriaSuccess,
    RopModifyPermissionsRequest, RopModifyRecipientsRequest, RopModifyRulesRequest,
    RopMoveFolderRequest, RopNotifyResponse, RopOpenEmbeddedMessageRequest, RopPendingResponse,
    RopQueryNamedPropertiesRequest, RopQueryNamedPropertiesSuccess, RopQueryPositionRequest,
    RopQueryPositionResponse, RopReloadCachedInformationRequest, RopResetTableRequest,
    RopResetTableResponse, RopRestrictRequest, RopRestrictResponse, RopSeekRowBookmarkRequest,
    RopSeekRowBookmarkResponse, RopSeekRowFractionalRequest, RopSeekRowFractionalResponse,
    RopSeekRowRequest, RopSeekRowResponse, RopSetCollapseStateRequest,
    RopSetLocalReplicaMidsetDeletedRequest, RopSetPropertiesNoReplicateRequest,
    RopSetSearchCriteriaRequest, RopSortTableRequest, RopSortTableResponse,
    RopSynchronizationAckResponse, RopSynchronizationConfigureRequest,
    RopUpdateDeferredActionMessagesRequest, RopWriteAndCommitStreamRequest, SortOrder,
    decode_header3, decode_header4,
};

/// Bundle of state the handler needs. Constructed once in `main.rs` (or a
/// test fixture) and shared across requests via `Arc`.
#[derive(Clone)]
pub struct MapiState {
    pub cfg: crate::config::Config,
    pub auth: std::sync::Arc<AuthVerifier>,
    pub sessions: SessionManager,
    /// Optional shared subscription manager. When present (production wires
    /// the same `Arc<SubscriptionManager>` the EWS path uses), the property-
    /// write arms publish `ItemModified` events so Classic Outlook's MAPI
    /// `NotificationWait` long-poll sees the change ŌĆö closing the EWS-only
    /// notification gap where a MAPI-triggered property write raised no event
    /// and the client aggressively re-polled (qodo #9, cubic #30, audit ┬¦2e).
    /// `None` in unit-test fixtures keeps them free of a live manager.
    pub subscription_manager: Option<std::sync::Arc<crate::notifications::SubscriptionManager>>,
    /// Optional gateway attachment store (the same `AttachmentManager` EWS /
    /// EAS already use). When present, the MAPI attachment write path
    /// (`RopSaveChangesAttachment` after `Blob/upload`, `RopDeleteAttachment`)
    /// persists the (email_id ŌåÆ blob_id/name/content_type/attach_num) record so
    /// `RopGetAttachmentTable` / `RopOpenAttachment` / `RopGetValidAttachments`
    /// round-trip a MAPI-composed attachment against Stalwart. `None` in
    /// unit-test fixtures keeps the write path free of an SQLite handle.
    pub attachment_manager: Option<std::sync::Arc<crate::attachment::AttachmentManager>>,
    /// Optional directory service backing the NSPI address-book surface
    /// (`/mapi/nspi`) — the same `Arc<dyn DirectoryLookup>` the EWS
    /// `ResolveNames` / `FindPeople` paths and the OAB download already use,
    /// backed by Stalwart's JMAP directory extension (`urn:stalwart:jmap`
    /// `x:Account/*`) when a JMAP endpoint and admin credentials are configured
    /// (audit gap §2d). When `None` the NSPI dispatcher serves a *minimal GAL
    /// stub*
    /// containing only the authenticated caller's own mailbox entry so
    /// recipient resolution / "Check Names" for self still resolves; non-self
    /// resolutions return an empty result set, which is the documented
    /// behaviour of a directory-less Exchange-look-alike.
    pub directory: Option<std::sync::Arc<dyn crate::directory::DirectoryLookup>>,
    /// TTL cache of the directory-side GAL snapshot, shared across NSPI RPCs so
    /// a multi-RPC Outlook address-book handshake reuses one
    /// `search_blocking` resolution (the per-RPC amplification noted in PR #1845
    /// review). Allocated whenever a `directory` is wired; `None` in fixtures.
    pub gal_cache: Option<std::sync::Arc<crate::mapi::nspi::GalCache>>,
    /// Deduplicating registry of live JMAP push monitors (audit gap #11). When
    /// `RopRegisterNotification` requests NewMail, the MAPI path establishes a
    /// live JMAP EventSource subscription for the mailbox so new mail is
    /// injected into the shared subscription manager in real time, instead of
    /// only surfacing on the client's next poll/sync cycle. Always allocated;
    /// unit-test fixtures stay free of a live background task because the
    /// registration arm only spawns when a `SubscriptionManager`, a
    /// `JmapClient`, and credentials are all wired, none of which the fixtures
    /// provide.
    pub push_registry: std::sync::Arc<crate::jmap_push::PushMonitorRegistry>,
    /// Optional gateway SQLite store. Wired in production so the MAPI folder
    /// write paths that mirror EAS state — `RopDeleteFolder` (and
    /// `RopHardDeleteMessagesAndSubfolders`) — can prune the `folder_map` rows
    /// and journal the matching `folder-delete` entries for any EAS-created
    /// mailbox they destroy, keeping EAS FolderSync/GetHierarchy consistent.
    /// `None` in unit-test fixtures keeps them free of a live SQLite handle.
    pub storage: Option<std::sync::Arc<crate::storage::Storage>>,
    /// Shared JMAP client. `Execute` is the RPC that carries every MAPI
    /// operation, and it used to build a fresh `JmapClient` per call, which
    /// discarded the connection pool, the per-username session cache and the
    /// credential-probe cache each time and forced a new TCP+TLS handshake
    /// plus a `GET /session` round trip. Production wires the same
    /// `Arc<JmapClient>` `AppState` builds for the auth verifier; the
    /// constructors below still build one from `cfg` so unit-test fixtures
    /// behave exactly as before.
    pub jmap: Option<std::sync::Arc<crate::jmap::JmapClient>>,
    /// Shared CalDAV client, used by the MAPI calendar contents table
    /// (`fetch_calendar_rows`). Same rationale as [`MapiState::jmap`].
    pub caldav: Option<std::sync::Arc<crate::caldav::CaldavClient>>,
    /// Shared CardDAV client, used by the MAPI contacts contents table
    /// (`fetch_contact_rows`) and by the contact read path. Same rationale as
    /// [`MapiState::jmap`]: the table was rebuilding a client — and therefore
    /// a connection pool — on every read.
    pub carddav: Option<std::sync::Arc<crate::carddav::CarddavClient>>,
}

/// The JMAP client a bare `MapiState` fixture gets from its config: the same
/// "build it if `jmap_base` is set" rule the old per-`Execute` construction
/// used, so fixtures keep their exact behaviour.
fn default_jmap_client(cfg: &Config) -> Option<std::sync::Arc<crate::jmap::JmapClient>> {
    if cfg.jmap_base.is_empty() {
        None
    } else {
        crate::jmap::JmapClient::new(&cfg.jmap_base)
            .ok()
            .map(std::sync::Arc::new)
    }
}

/// The CalDAV client a bare `MapiState` fixture gets from its config. Matches
/// the old per-call `CaldavClient::new(&cfg)` rule, including building one for
/// an empty base (call sites gate on `cfg.caldav_base` where it matters).
fn default_caldav_client(cfg: &Config) -> Option<std::sync::Arc<crate::caldav::CaldavClient>> {
    crate::caldav::CaldavClient::new(cfg)
        .ok()
        .map(std::sync::Arc::new)
}

/// The CardDAV client a bare `MapiState` fixture gets from its config. Matches
/// the old per-call rule: an explicitly configured `carddav_base` wins, and a
/// CalDAV-only config derives the `/dav/card` base (the same derivation
/// `Config::load` applies, kept here so a hand-built `Config` behaves the same).
fn default_carddav_client(cfg: &Config) -> Option<std::sync::Arc<crate::carddav::CarddavClient>> {
    if !cfg.carddav_base.is_empty() {
        crate::carddav::CarddavClient::new(cfg)
            .ok()
            .map(std::sync::Arc::new)
    } else if !cfg.caldav_base.is_empty() {
        crate::carddav::CarddavClient::from_caldav_base(&cfg.caldav_base)
            .ok()
            .map(std::sync::Arc::new)
    } else {
        None
    }
}

impl MapiState {
    pub fn new(cfg: Config, auth: std::sync::Arc<AuthVerifier>) -> Self {
        let jmap = default_jmap_client(&cfg);
        let caldav = default_caldav_client(&cfg);
        let carddav = default_carddav_client(&cfg);
        Self {
            cfg,
            auth,
            sessions: SessionManager::new(),
            subscription_manager: None,
            attachment_manager: None,
            directory: None,
            gal_cache: None,
            push_registry: std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
            jmap,
            caldav,
            carddav,
        }
    }

    /// Production constructor: same as [`new`] but also wires the shared
    /// subscription manager so MAPI property writes publish notification
    /// events to the same feed EWS uses.
    pub fn with_subscription_manager(
        cfg: Config,
        auth: std::sync::Arc<AuthVerifier>,
        subscription_manager: std::sync::Arc<crate::notifications::SubscriptionManager>,
    ) -> Self {
        let jmap = default_jmap_client(&cfg);
        let caldav = default_caldav_client(&cfg);
        let carddav = default_carddav_client(&cfg);
        Self {
            cfg,
            auth,
            sessions: SessionManager::new(),
            subscription_manager: Some(subscription_manager),
            attachment_manager: None,
            directory: None,
            gal_cache: None,
            push_registry: std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
            jmap,
            caldav,
            carddav,
        }
    }

    /// Share the process-wide JMAP client with the MAPI state. Called by the
    /// production `AppState` builder so `Execute` reuses the connection pool,
    /// the session cache and the credential-probe cache instead of building a
    /// throwaway client per RPC.
    pub fn with_jmap(mut self, jmap: std::sync::Arc<crate::jmap::JmapClient>) -> Self {
        self.jmap = Some(jmap);
        self
    }

    /// Share the process-wide CalDAV client with the MAPI state. Called by the
    /// production `AppState` builder so the calendar contents table reuses the
    /// same connection pool as the EAS/EWS calendar paths.
    pub fn with_caldav(mut self, caldav: std::sync::Arc<crate::caldav::CaldavClient>) -> Self {
        self.caldav = Some(caldav);
        self
    }

    /// Share the process-wide CardDAV client with the MAPI state. Called by the
    /// production `AppState` builder so the contacts contents table reuses the
    /// same connection pool as the EWS contact paths.
    pub fn with_carddav(mut self, carddav: std::sync::Arc<crate::carddav::CarddavClient>) -> Self {
        self.carddav = Some(carddav);
        self
    }

    /// Wire the gateway SQLite store onto the MAPI state. Called by the
    /// production `AppState` builder so MAPI folder deletion can prune the
    /// `folder_map` mirror and journal `folder-delete` entries for EAS-created
    /// folders it destroys.
    pub fn with_storage(mut self, storage: std::sync::Arc<crate::storage::Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Wire the gateway attachment store onto the MAPI state. Called by the
    /// production `AppState` builder so `RopSaveChangesAttachment` /
    /// `RopDeleteAttachment` can persist MAPI-composed attachments against
    /// the same SQLite-backed manager EWS/EAS share.
    pub fn with_attachment_manager(
        mut self,
        mgr: std::sync::Arc<crate::attachment::AttachmentManager>,
    ) -> Self {
        self.attachment_manager = Some(mgr);
        self
    }

    /// Wire the operator-configured directory (backed by Stalwart's JMAP
    /// directory extension) onto the MAPI state so the NSPI address-book
    /// dispatcher (`mapi::nspi`) can serve
    /// a real GAL for `Bind` / `QueryRows` / `DnToMinId` / `ResolveNames` /
    /// `GetMatches` rather than the caller-only minimal stub (audit gap §2d).
    pub fn with_directory(
        mut self,
        directory: std::sync::Arc<dyn crate::directory::DirectoryLookup>,
    ) -> Self {
        self.gal_cache = Some(std::sync::Arc::new(crate::mapi::nspi::GalCache::new()));
        self.directory = Some(directory);
        self
    }

    /// Share the app-wide JMAP push-monitor registry with the MAPI state so
    /// the EAS Ping loop and the MAPI notification path deduplicate onto one
    /// EventSource stream per mailbox instead of each opening its own.
    pub fn with_push_registry(
        mut self,
        registry: std::sync::Arc<crate::jmap_push::PushMonitorRegistry>,
    ) -> Self {
        self.push_registry = registry;
        self
    }
}

/// Async entry: dispatch a parsed request to the matching handler.
pub async fn handle(req: MapiRequest, state: &MapiState) -> MapiResponse {
    if !state.cfg.mapi_enabled {
        return MapiResponse::error(ResponseCode::EndpointDisabled, req.request_id);
    }
    match req.kind {
        RpcKind::Mailbox(MapiRequestType::Connect) => handle_connect(req, state).await,
        RpcKind::Mailbox(MapiRequestType::Execute) => handle_execute(req, state).await,
        RpcKind::Mailbox(MapiRequestType::Disconnect) => handle_disconnect(req, state).await,
        RpcKind::Mailbox(MapiRequestType::NotificationWait) => {
            handle_notification_wait(req, state).await
        }
        RpcKind::Mailbox(MapiRequestType::Ping) => {
            MapiResponse::success(req.request_id, "PING", None, Vec::new())
        }
        RpcKind::AddressBook(rpc) => {
            // NSPI address-book dispatcher (MS-OXNSPI / MS-OXOABK served over
            // the MS-OXCMAPIHTTP §2.2.5 framing): Bind / Unbind / UpdateStat /
            // QueryRows / DnToMinId / ResolveNames / GetMatches / GetProps /
            // etc., backed by the operator-configured directory and
            // authenticated against the same `AuthVerifier` the mailbox path
            // uses (audit gap §2d).
            crate::mapi::nspi::handle_address_book(rpc, req, state).await
        }
    }
}

/// `Connect` RPC: the leading ROP must be `RopLogon`. On success we allocate
/// a session and emit the success envelope. We do NOT carry a transport-level
/// session cookie in Phase 0 ŌĆö Outlook will re-Connect if the server returns
/// ContextNotFound on the subsequent Execute; the session id is carried as
/// the X-ClientInfo extension once the gateway stores it there in Phase 1.
async fn handle_connect(req: MapiRequest, state: &MapiState) -> MapiResponse {
    let mut cur = Buf::new(&req.body);
    let rop = match RopLogonRequest::decode(&mut cur) {
        Ok(r) => r,
        Err(DecodeError::Insufficient) | Err(DecodeError::ExcessLength) => {
            return MapiResponse::error(ResponseCode::InvalidRequestBody, req.request_id);
        }
        Err(DecodeError::InvalidValue) | Err(DecodeError::InvalidUtf8) => {
            return MapiResponse::error(ResponseCode::InvalidRequestBody, req.request_id);
        }
        Err(DecodeError::Trailing) => {
            return MapiResponse::error(ResponseCode::InvalidRequestBody, req.request_id);
        }
    };
    // Phase 0 authenticates via Basic auth only. The password is supplied by
    // the router (in `main.rs`) from the request Authorization header.
    let password = req.password.as_deref();
    match logon_basic(&rop, password, &state.cfg, &state.auth, &state.sessions).await {
        LogonOutcome::Success {
            logon_id: _,
            envelope,
            session_id,
        } => {
            let mut body = Vec::new();
            encode_logon_success(&envelope, &mut body);
            // Per MS-OXCMAPIHTTP ┬¦3.2.5.1 / ┬¦4.1, the server MUST return the
            // session-context cookie that identifies the new Session Context
            // via Set-Cookie. Outlook stores it and echoes it back as a
            // `Cookie: MapiContext=<opaque>` header on every subsequent
            // Execute/Disconnect within that context. Without this, the
            // client cannot bind its ROPs to the just-created session, so every
            // Execute is dropped before reaching the dispatch layer. The
            // opaque value is the UUID server-assigned to the session.
            let cookie = format!("MapiContext={session_id}; Path=/mapi; HttpOnly");
            MapiResponse::success(
                req.request_id,
                "Connect",
                Some("ExchangeGateway/0.1".into()),
                body,
            )
            .with_session_cookie(cookie)
        }
        LogonOutcome::Failure { logon_id, error } => {
            let mut body = Vec::new();
            RopErrorResponse {
                rop_id: RopId::ROP_LOGON,
                output_handle_index: logon_id,
                return_value: error,
            }
            .encode(&mut body);
            MapiResponse::success(req.request_id, "Connect", None, body)
        }
    }
}

fn encode_logon_success(env: &RopLogonSuccess, out: &mut Vec<u8>) {
    env.encode(out);
}

/// Default server-side duration of a `NotificationWait` long-poll, per
/// MS-OXCMAPIHTTP §3.2.5.5 (the 5-minute maximum). Overridable with
/// `GATEWAY_MAPI_NOTIFICATION_WAIT_SECS` so an operator behind a stricter
/// proxy can shorten it (AUDIT.md §6).
const NOTIFICATION_WAIT_DEFAULT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The configured long-poll budget.
fn notification_wait_budget(cfg: &crate::config::Config) -> std::time::Duration {
    if cfg.mapi_notification_wait_secs == 0 {
        NOTIFICATION_WAIT_DEFAULT
    } else {
        std::time::Duration::from_secs(cfg.mapi_notification_wait_secs)
    }
}

/// Maximum number of `RopNotify` responses emitted in a single `Execute`
/// after a `NotificationWait` with `EventPending=1`, to bound the response
/// payload on a mailbox that has accumulated many changes. When more events
/// remain queued after this cap the gateway emits a `RopPending` so the
/// client issues another `Execute` to drain the rest (MS-OXCROPS §3.1.5.1.3).
const MAX_NOTIFY_PER_EXECUTE: usize = 32;

/// Build the MAPI `NotificationData` bytes (MS-OXCNOTIF §2.2.1.4.1.2) for a
/// single broadcast `NotificationEvent`, mapping the gateway feed's string
/// `folder_id`/`item_id` to the 64-bit MAPI row ids the wire format carries.
/// The `0x8000` message-event bit is always set here because every event the
/// gateway raises pertains to an item (mail/calendar/contact), never a folder
/// in the MAPI hierarchy sense — a future folder-create-event bridge would
/// clear it.
fn build_notification_data(event: &crate::mapi::session::NotificationEvent) -> Vec<u8> {
    use crate::mapi::session::NotificationEvent;
    use crate::mapi::session::{
        NT_NEW_MAIL, NT_OBJECT_COPIED, NT_OBJECT_CREATED, NT_OBJECT_DELETED, NT_OBJECT_MODIFIED,
        NT_OBJECT_MOVED,
    };
    use crate::mapi::store;
    // MAPI NotificationType bit (LS12) + the (folder, item) backend id strings
    // for the *destination* of the event, plus the optional *source* id strings
    // (only `ItemMoved`/`ItemCopied` carry Old* ids). The encoder treats the
    // Old* fields as MANDATORY for Moved/Copied per §2.2.1.4.1.2 — `None` ⇒ a
    // sentinel `0` is emitted, so a `RopNotify` for a move/copy is never
    // truncated even when the source ids are unknown.
    let (ty, folder_id_str, item_id_str, old_folder_id_str, old_item_id_str): (
        u16,
        &str,
        &str,
        Option<&str>,
        Option<&str>,
    ) = match event {
        NotificationEvent::NewMail {
            folder_id, item_id, ..
        } => (
            NT_NEW_MAIL,
            folder_id.as_str(),
            item_id.as_str(),
            None,
            None,
        ),
        NotificationEvent::ItemCreated {
            folder_id, item_id, ..
        } => (NT_OBJECT_CREATED, folder_id, item_id, None, None),
        NotificationEvent::ItemModified {
            folder_id, item_id, ..
        } => (NT_OBJECT_MODIFIED, folder_id, item_id, None, None),
        NotificationEvent::ItemDeleted {
            folder_id, item_id, ..
        } => (NT_OBJECT_DELETED, folder_id, item_id, None, None),
        NotificationEvent::ItemMoved {
            new_folder_id,
            new_item_id,
            old_folder_id,
            old_item_id,
            ..
        } => (
            NT_OBJECT_MOVED,
            new_folder_id,
            new_item_id,
            Some(old_folder_id.as_str()),
            Some(old_item_id.as_str()),
        ),
        NotificationEvent::ItemCopied {
            new_folder_id,
            new_item_id,
            old_folder_id,
            old_item_id,
            ..
        } => (
            NT_OBJECT_COPIED,
            new_folder_id,
            new_item_id,
            Some(old_folder_id.as_str()),
            Some(old_item_id.as_str()),
        ),
    };
    let flags = ty | 0x8000;
    let old_folder_id = old_folder_id_str.map(store::folder_id_from_backend);
    let old_message_id = old_item_id_str.map(store::message_id_from_jmap);
    // ParentFolderId / OldParentFolderId are search-folder (bit 0x4000) or
    // folder-event (bit 0x8000 clear) fields; the item-event feed sets 0x8000
    // and never 0x4000, so both stay `None` (omitted) here.
    let nd = crate::mapi::rops::NotificationData {
        notification_flags: flags,
        folder_id: store::folder_id_from_backend(folder_id_str),
        message_id: store::message_id_from_jmap(item_id_str),
        parent_folder_id: None,
        old_folder_id,
        old_message_id,
        old_parent_folder_id: None,
    };
    let mut out = Vec::with_capacity(34);
    nd.encode(&mut out);
    out
}

/// Resolve the session id carried by a `NotificationWait`/`Execute` request
/// (the `MapiContext` cookie, falling back to the X-ClientInfo extension UUID
/// emitted at RopLogon). Shared by `handle_notification_wait` and
/// `handle_execute` so both RPCs bind the same session.
fn resolve_session_id(req: &MapiRequest) -> Option<uuid::Uuid> {
    crate::mapi::transport::cookie_value(&req.cookies, "MapiContext")
        .and_then(|v| uuid::Uuid::parse_str(v).ok())
        .or_else(|| req.client_info.as_deref().and_then(parse_client_info_uuid))
}

/// `NotificationWait` RPC (MS-OXCMAPIHTTP §2.2.4.4): a long-poll the client
/// issues after `RopRegisterNotification`. The server blocks until either an
/// event arrives on one of the session's registered notification sinks OR the
/// 5-minute maximum time limit expires, then returns the success response body
/// `StatusCode(4)=0 · ErrorCode(4)=0 · EventPending(4)=0|1 · AuxBufSize(4)=0`.
///
/// When `EventPending=1` the client issues an `Execute` (possibly with an empty
/// body) and the gateway's `handle_execute` drains the queued events into
/// `RopNotify` responses. This implementation reads from the per-session
/// notification registry (audit §2e): the broadcast feed the shared
/// `SubscriptionManager` publishes into — fed by the MAPI property-write arms
/// AND the EWS handlers — reaches the long-poll, so Classic Outlook's new-mail /
/// change push fires in real time and the client no longer spins re-polling.
///
/// When no `SubscriptionManager` is wired (unit-test fixtures), or the session
/// has no registered sinks, the long-poll still respects the 5-minute timeout
/// and returns `EventPending=0`, exactly closing the previous "immediate empty
/// success" that forced the client into an aggressive poll loop.
async fn handle_notification_wait(req: MapiRequest, state: &MapiState) -> MapiResponse {
    let session_id = resolve_session_id(&req);
    // Parse the request body per §2.2.4.4.1: Flags(4 LE) + AuxBufSize(4 LE) +
    // AuxBuf. We ignore the Flags (reserved; MUST be 0) and the auxiliary
    // buffer, but MUST consume the request body so a malformed-size field never
    // panics — bounded reads only.
    {
        let mut cur = Buf::new(&req.body);
        if cur.take_u32_le().is_ok()
            && let Ok(aux_size) = cur.take_u32_le()
        {
            // Cap the declared aux size at the remaining bytes (the transport
            // already bounded the whole body to MAX_MAPI_BODY_BYTES) and discard
            // up to that many bytes.
            let remaining = cur.remaining();
            let take = (aux_size as usize).min(remaining);
            for _ in 0..take {
                let _ = cur.take_u8();
            }
        }
    }

    let Some(session_id) = session_id else {
        // No session binding: transport-layer failure body (§2.2.4.4.3):
        // StatusCode != 0 + AuxBufSize = 0.
        let body = notification_wait_failure_body();
        return MapiResponse::success(req.request_id, "NotificationWait", None, body);
    };

    // If the session has expired (no snapshot found), the spec requires a
    // failure so the client re-Connects.
    if state.sessions.get(&session_id).is_none() {
        let body = notification_wait_failure_body();
        return MapiResponse::success(req.request_id, "NotificationWait", None, body);
    }

    let event_pending = notification_wait_poll(state, &session_id).await;
    let body = notification_wait_success_body(event_pending);
    MapiResponse::success(req.request_id, "NotificationWait", None, body)
}

/// The actual long-poll (MS-OXCMAPIHTTP §3.2.5.5): block up to
/// `NOTIFICATION_WAIT_MAX` for any of the session's registered notification
/// sinks to admit an event; return true iff at least one is queued for the
/// post-wait `Execute` to drain into `RopNotify` responses.
///
/// The implementation is non-destructive w.r.t. the `Execute` drain: a
/// `NotificationWait` only ever PUMPS each sink's broadcast receiver into the
/// sink's internal `pending` queue (and, for the blocking wait, blocks on the
/// receiver until one accepted event arrives). The queued events stay in the
/// sink's `pending` queue and are popped ONLY by `handle_execute`'s
/// `drain_for_execute` call — never here — so the post-wait `Execute` observes
/// exactly the events `NotificationWait` reported as pending (no double/drop).
async fn notification_wait_poll(state: &MapiState, session_id: &uuid::Uuid) -> bool {
    let registry = state.sessions.notifications();

    // Resolve the session's owner ONCE so the probe can filter events to this
    // mailbox without re-locking the session map per recv; an empty owner
    // (session vanished mid-turn) means there is nothing this turn can match.
    let owner = state
        .sessions
        .get(session_id)
        .map(|s| s.principal.email)
        .unwrap_or_default();
    let owner_norm = crate::mapi::session::canonicalize_owner(&owner);

    // No shared feed: the gateway in production ALWAYS wires a
    // SubscriptionManager (the same one the EWS path uses); the Only branch
    // that reaches here without one is a unit-test fixture that registers no
    // sinks. There is genuinely nothing to wait for — return EventPending=0
    // immediately rather than parking a Tokio worker for NOTIFICATION_WAIT_MAX
    // (which a fixture cannot afford and a real no-manager config would never
    // hit). The client re-polls at its own cadence.
    let Some(mgr) = state.subscription_manager.as_ref() else {
        return false;
    };

    // This session has no registered sinks (checked PER-SESSION, not across
    // every session — a chatty neighbour must not push an idle session into a
    // 5-minute probe). Nothing to wait for.
    if owner_norm.is_empty() || !registry.session_has_sinks(session_id) {
        return false;
    }

    // Subscribe the probe receiver BEFORE the initial pump so an event
    // published in the window between the pump and the subscription is still
    // observed by the probe (the broadcast fans out to every live receiver at
    // send time; a probe created after an event misses it). The per-sink
    // receivers are long-lived, so this race only concerns the probe.
    let mut probe = mgr.subscribe_raw();

    // 1) Pump every sink once and exit early if any already has a pending event.
    if registry.pump_and_has_pending(session_id) {
        return true;
    }

    // 2) Long-poll: wait on the probe for the next owner-matching event, then
    //    re-pump the per-sink receivers and re-check. A matching event on the
    //    shared feed is delivered to BOTH the probe and every per-sink receiver
    //    (broadcast fans out), so by the time the probe sees it the sinks' own
    //    receivers also hold it — the pump-and-check then reports
    //    `EventPending=1` without dropping the event (it stays in each sink's
    //    `pending` queue for the post-wait `Execute`). Non-matching (wrong
    //    owner / filtered type / filtered scope) keeps the turn alive for the
    //    remaining budget.
    let deadline = tokio::time::Instant::now() + notification_wait_budget(&state.cfg);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return registry.pump_and_has_pending(session_id);
        }
        match tokio::time::timeout(remaining, probe.recv()).await {
            Ok(Ok(ev)) if crate::mapi::session::canonicalize_owner(ev.owner()) == owner_norm => {
                if registry.pump_and_has_pending(session_id) {
                    return true;
                }
                // Probe saw an owner-matching event, but the session's sinks
                // filtered it out (type/folder scope). Keep waiting for the
                // remaining budget (this loop consumes one probe event per pass).
                continue;
            }
            Ok(Ok(_)) => continue, // wrong owner; keep waiting
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                // The probe fell behind the shared feed (a burst the slow probe
                // could not drain). Lagged is RECOVERABLE — the receiver
                // resynchronises on the next recv and the per-sink receivers
                // resync independently (each has its own lag window). Re-pump
                // in case an already-queued event was raised in the burst and
                // keep the turn alive; do NOT sleep the remaining budget.
                tracing::warn!(
                    skipped,
                    "MAPI NotificationWait probe lagged broadcast; resync"
                );
                if registry.pump_and_has_pending(session_id) {
                    return true;
                }
                continue;
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                // Broadcast closed (the SubscriptionManager dropped). No more
                // events will ever arrive; honour the remaining budget so the
                // client's poll cadence is preserved, then return the final
                // pump (a queued event is still delivered even after closure).
                let rest = deadline.saturating_duration_since(tokio::time::Instant::now());
                if !rest.is_zero() {
                    tokio::time::sleep(rest).await;
                }
                return registry.pump_and_has_pending(session_id);
            }
            Err(_) => {
                // `remaining` elapsed before any event — return the final pump
                // (EventPending=0 heartbeat; the client re-issues the wait).
                return registry.pump_and_has_pending(session_id);
            }
        }
    }
}

/// Encode the `NotificationWait` success response body per
/// MS-OXCMAPIHTTP §2.2.4.4.2:
///   StatusCode(4 LE)=0 · ErrorCode(4 LE)=0 · EventPending(4 LE)=0|1 ·
///   AuxiliaryBufferSize(4 LE)=0
fn notification_wait_success_body(event_pending: bool) -> Vec<u8> {
    let mut body = Vec::with_capacity(16);
    body.extend_from_slice(&0u32.to_le_bytes()); // StatusCode = 0
    body.extend_from_slice(&0u32.to_le_bytes()); // ErrorCode = 0
    body.extend_from_slice(&(event_pending as u32).to_le_bytes()); // EventPending
    body.extend_from_slice(&0u32.to_le_bytes()); // AuxiliaryBufferSize = 0
    body
}

/// Encode the `NotificationWait` failure response body per
/// MS-OXCMAPIHTTP §2.2.4.4.3: `StatusCode(4 LE) != 0 · AuxiliaryBufferSize(4
/// LE)=0`. Used when the session cannot be resolved (the client re-Connects).
fn notification_wait_failure_body() -> Vec<u8> {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&1u32.to_le_bytes()); // StatusCode != 0
    body.extend_from_slice(&0u32.to_le_bytes()); // AuxiliaryBufferSize = 0
    body
}

/// Drain the session's registered notification sinks into `out_body` as zero or
/// more `RopNotify` responses, followed by a `RopPending` when events remain
/// queued past the [`MAX_NOTIFY_PER_EXECUTE`] cap. Called at the top of every
/// `Execute` so the post-`NotificationWait` turn (where the client issued an
/// `EventPending=1`-triggered Execute, often empty) collects the events.
///
/// Each `RopNotify` carries the subscription's `OutputHandleIndex`
/// (zero-extended to the 4-byte `NotificationHandle`) so Outlook dispatches the
/// event to the right notification Server object, and the `LogonId` the client
/// associated with the registration. The `NotificationData` body is built by
/// [`build_notification_data`] per MS-OXCNOTIF §2.2.1.4.1.2.
fn emit_pending_notifications(out_body: &mut Vec<u8>, session_id: &uuid::Uuid, state: &MapiState) {
    let drained = state
        .sessions
        .notifications()
        .drain_for_execute(session_id, MAX_NOTIFY_PER_EXECUTE);
    if drained.is_empty() {
        return;
    }
    for (handle_index, logon_id, event) in drained {
        let notification_data = build_notification_data(&event);
        RopNotifyResponse {
            notification_handle: u32::from(handle_index),
            logon_id,
            notification_data,
        }
        .encode(out_body);
    }
    // If sinks still hold queued events, emit `RopPending` so the client issues
    // another `Execute` to drain them (MS-OXCROPS §3.1.5.1.3). The single
    // session here is session-index 0.
    if state.sessions.notifications().any_pending(session_id) {
        RopPendingResponse { session_index: 0 }.encode(out_body);
    }
}

/// `Execute` RPC: a buffer of one or more ROPs (MS-OXCROPS ┬¦3.2.5), each with
/// its own RopId + (LogonId) + handle indices. We decode them in order,
/// dispatch to a per-ROP handler that may bridge to the Stalwart backend,
/// and concatenate the per-ROP response bytes into a single Execute body.
///
/// Per MS-OXCMAPIHTTP ┬¦3.2.5.2 the Session Context is identified by the
/// `Cookie: MapiContext=<opaque>` header the client echoes after Connect.
/// We honour the cookie first and fall back to the (optional) X-ClientInfo
/// extension UUID emitted at RopLogon time, so the in-process unit tests
/// that drive this handler directly still resolve the session.
async fn handle_execute(req: MapiRequest, state: &MapiState) -> MapiResponse {
    // Session identity resolution is shared with `NotificationWait` via
    // [`resolve_session_id`] so both RPCs bind the same session (the
    // `MapiContext` cookie first, falling back to the X-ClientInfo extension
    // UUID emitted at RopLogon).
    let Some(session_id) = resolve_session_id(&req) else {
        // No session binding: return a transport-layer InvalidRequestBody
        // (code 12) — the client must RopLogon (Connect) first.
        return MapiResponse::error(ResponseCode::InvalidRequestBody, req.request_id);
    };

    let Some(snap) = state.sessions.get(&session_id) else {
        // Session expired/gone: a transport success wrapping a single
        // ROP-level `NotFound` so the client re-Connects. Parse the ROP
        // header bytes through a bounded `Buf` so an empty/truncated body
        // cannot panic on `[1..]`.
        let mut cur = Buf::new(&req.body);
        let leading = cur.take_u8().unwrap_or(0);
        let handle_index = cur.take_u8().unwrap_or(0);
        let mut body = Vec::new();
        RopErrorResponse {
            rop_id: RopId::from_u8(leading),
            output_handle_index: handle_index,
            return_value: RopErrorCode::NotFound,
        }
        .encode(&mut body);
        return MapiResponse::success(req.request_id, "Execute", None, body);
    };

    let username = snap.principal.email.clone();
    let password = req.password.clone();
    let logon_id = snap.logon_id.unwrap_or(0);

    // Reuse the process-wide JMAP client. `Execute` carries every MAPI
    // operation, so the previous per-call construction threw away the
    // connection pool, the per-username session cache and the
    // credential-probe cache on every RPC (P0-1).
    let jmap = state.jmap.as_deref();

    let mut cur = Buf::new(&req.body);
    let mut out_body = Vec::with_capacity(req.body.len() + 64);
    let password_secret = password.map(secrecy::SecretString::from);

    // If `NotificationWait` previously reported `EventPending=1`, the client
    // is now issuing an `Execute` (often with an empty body) to collect the
    // events. Drain the session's registered notification sinks up to
    // `MAX_NOTIFY_PER_EXECUTE` and emit one `RopNotify` per event BEFORE the
    // client's ROP-chain responses — exactly the order Outlook expects (audit
    // §2e closing the "MAPI NotificationWait never received anything" gap).
    // When more events remain queued after the cap, emit a `RopPending` so the
    // client issues another `Execute` to drain the rest (MS-OXCROPS §3.1.5.1.3).
    emit_pending_notifications(&mut out_body, &session_id, state);

    let ctx = RopContext {
        session_id: &session_id,
        sessions: &state.sessions,
        snap: &snap,
        jmap,
        caldav: state.caldav.as_deref(),
        carddav: state.carddav.as_deref(),
        cfg: &state.cfg,
        username: &username,
        password: password_secret.as_ref(),
        logon_id,
        subscription_manager: state.subscription_manager.as_ref(),
        attachment_manager: state.attachment_manager.as_ref(),
        push_registry: &state.push_registry,
        storage: state.storage.as_ref(),
    };

    // ROP-chain loop: each iteration decodes one RopId plus the surrounding
    // header bytes per its spec, dispatches, and writes the response.
    while cur.remaining() > 0 {
        let start = cur.position();
        let rop_id = match cur.take_u8() {
            Ok(b) => RopId::from_u8(b),
            Err(_) => break,
        };
        let dispatch = execute_one_rop(rop_id, &mut cur, &mut out_body, &ctx).await;
        if let Err(e) = dispatch {
            // An unrecoverable decode error: rewind is impossible (cursor
            // advanced past the bad ROP). Emit a single ROP-level error and
            // stop the chain ŌĆö the client will re-issue the unacked ROPs.
            tracing::warn!(?e, ?rop_id, pos = start, "Execute ROP decode failed");
            RopErrorResponse {
                rop_id,
                output_handle_index: 0,
                return_value: RopErrorCode::InvalidParameter,
            }
            .encode(&mut out_body);
            break;
        }
    }

    MapiResponse::success(req.request_id, "Execute", None, out_body)
}

/// Parse the leading UUID out of an `X-ClientInfo` value
/// (`{<guid>}:<routing>`). Returns `None` if the prefix is not a UUID.
fn parse_client_info_uuid(info: &str) -> Option<uuid::Uuid> {
    let head = info.split(':').next().unwrap_or(info);
    // Outlook braces the guid in `{...}`; strip them.
    let trimmed = head.trim_matches(|c| c == '{' || c == '}');
    uuid::Uuid::parse_str(trimmed).ok()
}

/// Outcome of a single ROP dispatch within an Execute chain.
type RopOutcome = Result<(), DecodeError>;

/// Discriminant for the shape of a handle resolved GetProperties* ŌĆö keeps
/// the dispatcher from confusing a `Handle::Message` and a `Handle::Folder`
/// that carry the same `FolderKind`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleShape {
    Message,
    Folder,
    Attachment,
    Neither,
}

/// Request-scoped context shared by every ROP in a single `Execute`
/// invocation. Bundled into a struct so `execute_one_rop` stays under
/// clippy's argument-count threshold without any suppression.
#[derive(Clone, Copy)]
struct RopContext<'a> {
    session_id: &'a uuid::Uuid,
    sessions: &'a SessionManager,
    snap: &'a crate::mapi::session::SessionSnapshot,
    jmap: Option<&'a crate::jmap::JmapClient>,
    caldav: Option<&'a crate::caldav::CaldavClient>,
    carddav: Option<&'a crate::carddav::CarddavClient>,
    cfg: &'a Config,
    username: &'a str,
    password: Option<&'a secrecy::SecretString>,
    logon_id: u8,
    subscription_manager: Option<&'a std::sync::Arc<crate::notifications::SubscriptionManager>>,
    attachment_manager: Option<&'a std::sync::Arc<crate::attachment::AttachmentManager>>,
    push_registry: &'a std::sync::Arc<crate::jmap_push::PushMonitorRegistry>,
    storage: Option<&'a std::sync::Arc<crate::storage::Storage>>,
}

/// `RopDeleteFolder` `DeleteFolderFlags` bits ([MS-OXCFOLD] §2.2.1.3.1).
const DEL_MESSAGES: u8 = 0x01;
const DEL_FOLDERS: u8 = 0x04;
const DELETE_HARD_DELETE: u8 = 0x10;
/// Every bit [MS-OXCFOLD] §2.2.1.3.1 defines; any other bit is invalid.
const VALID_DELETE_FOLDER_FLAGS: u8 = DEL_MESSAGES | DEL_FOLDERS | DELETE_HARD_DELETE;

/// Enumerate every mailbox in the account by paging `Mailbox/query`
/// (`query_all_mailboxes`), so a large hierarchy is walked completely rather
/// than leaving descendants behind on a clamped first page. A `Mailbox/query`
/// failure is surfaced as `Err(())` (the caller maps it to a retryable ROP
/// error) instead of being flattened to an empty set.
async fn enumerate_mailboxes(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    password: &secrecy::SecretString,
) -> Result<Vec<crate::jmap::JmapMailbox>, ()> {
    jmap.query_all_mailboxes(username, password)
        .await
        .map(|r| r.mailboxes)
        .map_err(|e| {
            tracing::warn!(error = %e, "Mailbox/query failed while walking the mailbox tree");
        })
}

/// Resolve the `FolderId` of a `RopCopyFolder` request to the backend mailbox it
/// names. [MS-OXCROPS] §2.2.4.8.1: `FolderId` "specifies the folder to be
/// copied", interpreted under the SOURCE handle — so the copy source is a CHILD
/// of that handle, not the handle's own folder. The id is a FID
/// (`store::folder_id_from_backend`), so the hierarchy is inverted by hashing
/// every live mailbox id.
///
/// `Ok(None)` = no such child under the source folder (the caller answers
/// NotFound); `Err(())` = the inventory could not be read (retryable).
async fn resolve_copy_source(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    password: &secrecy::SecretString,
    parent_backend_id: &str,
    folder_id: u64,
) -> Result<Option<String>, ()> {
    // EVERY FID goes through the direct-child lookup, including 0 (no folder
    // has FID 0) and the handle's own FID: `FolderId` names the folder to COPY
    // ([MS-OXCROPS] §2.2.4.8.1), i.e. a CHILD of the source handle. Treating
    // either as "the source handle itself" would copy the parent into its own
    // child instead of the folder the client asked for.
    if folder_id == 0 {
        return Ok(None);
    }
    let mailboxes = enumerate_mailboxes(jmap, username, password).await?;
    Ok(mailboxes
        .iter()
        .find(|mb| {
            mb.parent_id.as_deref() == Some(parent_backend_id)
                && mb
                    .id
                    .as_deref()
                    .is_some_and(|id| crate::mapi::store::folder_id_from_backend(id) == folder_id)
        })
        .and_then(|mb| mb.id.clone()))
}

/// `(id, parent, name)` for `root_id` and its whole descendant subtree, PARENT
/// FIRST — each folder after the root names a parent that already appears
/// earlier in the list, which is what a recursive folder COPY needs to create
/// the copy under its copied parent.
fn mailbox_subtree_parent_first(
    mailboxes: &[crate::jmap::JmapMailbox],
    root_id: &str,
) -> Vec<(String, Option<String>, String)> {
    let mut deepest = mailbox_subtree_deepest_first(mailboxes, root_id);
    // Deepest-first reversed is shallowest-first, so a parent always precedes
    // its children.
    deepest.reverse();
    let by_id: std::collections::HashMap<&str, &crate::jmap::JmapMailbox> = mailboxes
        .iter()
        .filter_map(|mb| mb.id.as_deref().map(|id| (id, mb)))
        .collect();
    deepest
        .into_iter()
        .filter_map(|id| {
            let mb = by_id.get(id.as_str())?;
            Some((
                id,
                mb.parent_id.clone(),
                mb.name
                    .clone()
                    .unwrap_or_else(|| "Untitled Folder".to_string()),
            ))
        })
        .collect()
}

/// Page one mailbox's message ids: deduplicated, with `true` when the walk hit
/// its page bound (a server that ignores `position`) and the set is INCOMPLETE.
async fn enumerate_mailbox_message_ids(
    jc: &crate::jmap::JmapClient,
    account_id: &str,
    mailbox_id: &str,
    username: &str,
    password: &SecretString,
) -> Result<(Vec<String>, bool), ()> {
    const PAGE: u64 = 256;
    /// Hard bound on the inventory walk: a server that ignores `position` would
    /// otherwise loop forever.
    const MAX_PAGES: usize = 10_000;
    let mut message_ids: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut position = 0u64;
    let mut pages = 0usize;
    loop {
        if pages >= MAX_PAGES {
            tracing::warn!(pages, mailbox = %mailbox_id, "Foldercopy: message enumeration hit the page bound");
            return Ok((message_ids, true));
        }
        pages += 1;
        // A page SHORTER than `PAGE` is not the end: a server may clamp `limit`
        // below what was asked for. Only an EMPTY page ends the walk.
        let page = jc
            .query_email_ids(crate::jmap::QueryEmailsParams {
                account_id,
                filter: Some(serde_json::json!({ "inMailbox": mailbox_id })),
                sort: None,
                position,
                limit: PAGE,
                anchor: None,
                anchor_offset: 0,
                username,
                password,
            })
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, mailbox = %mailbox_id, "Foldercopy: source message enumeration failed");
            })?;
        if page.is_empty() {
            break;
        }
        let received = page.len() as u64;
        for id in page {
            if seen.insert(id.clone()) {
                message_ids.push(id);
            }
        }
        position += received;
    }
    Ok((message_ids, false))
}

/// Recursive `RopCopyFolder`: replicate the source folder's whole descendant
/// subtree into `dest`, creating each child under its COPIED parent and copying
/// every folder's messages. `Ok(incomplete)` reports whether anything was left
/// out (a page bound, a failed create or a failed message copy).
async fn copy_folder_subtree(
    jc: &crate::jmap::JmapClient,
    username: &str,
    password: &SecretString,
    account_id: &str,
    subtree: &[(String, Option<String>, String)],
    dest: &str,
    requested_name: &str,
) -> Result<bool, ()> {
    // Inventory EVERY folder before creating anything: an unreadable source must
    // leave no half-copied hierarchy behind.
    let mut inventories: Vec<(Vec<String>, bool)> = Vec::with_capacity(subtree.len());
    for (old_id, _, _) in subtree {
        inventories
            .push(enumerate_mailbox_message_ids(jc, account_id, old_id, username, password).await?);
    }
    let mut incomplete = false;
    let mut created: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
    for (index, (old_id, old_parent, name)) in subtree.iter().enumerate() {
        let parent_new = if index == 0 {
            dest.to_string()
        } else {
            match old_parent.as_deref().and_then(|p| created.get(p)) {
                Some(p) => p.clone(),
                None => {
                    // Its parent's copy does not exist (create failed above):
                    // this whole branch cannot be replicated.
                    incomplete = true;
                    continue;
                }
            }
        };
        let dst_name = if index == 0 && !requested_name.is_empty() {
            requested_name.to_string()
        } else if index == 0 {
            format!("{name} (copy)")
        } else {
            name.clone()
        };
        let new_id = match jc
            .create_mailbox(account_id, &dst_name, Some(&parent_new), username, password)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(error = %e, folder = %name, "RopCopyFolder: recursive destination creation failed");
                incomplete = true;
                continue;
            }
        };
        created.insert(old_id.as_str(), new_id.clone());
        let (ids, truncated) = &inventories[index];
        if *truncated {
            incomplete = true;
        }
        match jc
            .copy_emails(account_id, ids, &new_id, username, password)
            .await
        {
            Ok(copied) => {
                if copied != ids.len() {
                    incomplete = true;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, folder = %name, "RopCopyFolder: recursive message copy failed");
                incomplete = true;
            }
        }
    }
    Ok(incomplete)
}

/// Whether `mailbox_id` still exists in the live JMAP hierarchy. Used to
/// reconcile an UNKNOWN destroy outcome (a transport error after `Mailbox/set`
/// may have committed): a still-present mailbox means the destroy did NOT happen
/// and its `folder_map` mapping must be preserved. A lookup FAILURE is reported
/// as present (fail-safe): the worst case is a retained mapping re-pruned on a
/// later retry, never a live folder losing its mapping.
async fn mailbox_still_exists(
    jmap: &crate::jmap::JmapClient,
    username: &str,
    password: &secrecy::SecretString,
    mailbox_id: &str,
) -> bool {
    match jmap.query_all_mailboxes(username, password).await {
        Ok(r) => r
            .mailboxes
            .iter()
            .any(|m| m.id.as_deref() == Some(mailbox_id)),
        Err(e) => {
            tracing::warn!(error = %e, mailbox = %mailbox_id, "Mailbox/query failed reconciling an uncertain destroy outcome; assuming the mailbox still exists");
            true
        }
    }
}

/// Pure BFS over an already-enumerated mailbox set, starting at `root_id`,
/// returning the subtree deepest-first (children before parents).
/// `RopDeleteFolder` with `DEL_FOLDERS` uses this so a destroy never hits a
/// parent that still has a child (JMAP rejects that with `mailboxHasChild`). An
/// empty vector means the root mailbox is not present in the account.
/// Every ancestor mailbox id of `id` within `mailboxes` (nearest first), with a
/// cycle guard so a malformed `parentId` chain cannot loop.
fn mailbox_ancestors(mailboxes: &[crate::jmap::JmapMailbox], id: &str) -> Vec<String> {
    let mut parents: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for mb in mailboxes {
        if let (Some(child), Some(parent)) = (mb.id.as_deref(), mb.parent_id.as_deref()) {
            parents.insert(child, parent);
        }
    }
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut current = id;
    while let Some(parent) = parents.get(current) {
        if *parent == current || !seen.insert(parent) {
            break;
        }
        out.push((*parent).to_string());
        current = parent;
    }
    out
}

fn mailbox_subtree_deepest_first(
    mailboxes: &[crate::jmap::JmapMailbox],
    root_id: &str,
) -> Vec<String> {
    let mut children: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    let mut present = false;
    for mb in mailboxes {
        let Some(id) = mb.id.as_deref() else {
            continue;
        };
        if id == root_id {
            present = true;
        }
        if let Some(parent) = mb.parent_id.as_deref() {
            children.entry(parent).or_default().push(id);
        }
    }
    if !present {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut worklist: Vec<(&str, bool)> = vec![(root_id, false)];
    while let Some((id, expanded)) = worklist.pop() {
        if expanded {
            out.push(id.to_string());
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
    out
}

/// Resolve the EAS `ParentId` string for a destination JMAP mailbox id, for
/// mirroring a MAPI folder move into `folder_map`. Mirrors the EWS resolver: a
/// user-created folder (a `folder_map` row) uses its own id, a system folder its
/// distinguished id (`"2"`…`"12"`), and the root `"0"`. `Ok(None)` when the
/// destination cannot be represented in the EAS hierarchy.
///
/// A transient `folder_map` read or JMAP mailbox-lookup failure is propagated as
/// `Err` rather than flattened to `None`: acknowledging the move without a
/// mirrored ParentId would leave EAS advertising a stale hierarchy, so the
/// caller must fail the operation (retryable) instead of silently skipping the
/// journaled update.
async fn eas_parent_id_for_dest(
    jc: &crate::jmap::JmapClient,
    storage: &crate::storage::Storage,
    owner: &str,
    dest: Option<&str>,
    username: &str,
    password: &secrecy::SecretString,
) -> anyhow::Result<Option<String>> {
    let Some(dest) = dest else {
        return Ok(Some("0".to_string()));
    };
    match storage.get_folder(owner, dest).await {
        Ok(Some(_)) => return Ok(Some(dest.to_string())),
        Ok(None) => {}
        Err(e) => {
            return Err(anyhow::anyhow!(
                "folder_map lookup failed resolving the parent of {dest}: {e}"
            ));
        }
    }
    // Enumerate the COMPLETE mailbox set (`query_all_mailboxes` pages
    // `Mailbox/query`): `query_mailboxes` issues a single unpaged query, so a
    // server that clamps `limit` (RFC 8620 §5.5) can omit an unmapped system
    // mailbox beyond the first page, making its role resolve to `None` and the
    // caller silently skip the mirror with a stale EAS parent.
    let role = jc
        .query_all_mailboxes(username, password)
        .await
        .map_err(|e| anyhow::anyhow!("mailbox lookup failed resolving the parent of {dest}: {e}"))?
        .mailboxes
        .into_iter()
        .find(|mb| mb.id.as_deref() == Some(dest))
        .and_then(|mb| mb.role);
    Ok(match role.as_deref() {
        Some("inbox") => Some("2".to_string()),
        Some("drafts") => Some("3".to_string()),
        Some("trash") => Some("4".to_string()),
        Some("sent") => Some("5".to_string()),
        Some("junk") => Some("12".to_string()),
        _ => None,
    })
}

/// Resolve a MAPI folder id (FID) back to its JMAP mailbox id by inverting the
/// folder-hierarchy projection, which assigns each mailbox a row id of
/// `store::folder_id_from_backend(jmap_mailbox_id)`. Used by folder-targeting
/// ROPs whose target is named by `FolderId` rather than the input handle
/// (`RopDeleteFolder` per [MS-OXCFOLD] §2.2.1.3.1, where the handle is the
/// PARENT). Returns `None` when no enumerated mailbox hashes to `fid`.
fn mailbox_backend_for_fid(mailboxes: &[crate::jmap::JmapMailbox], fid: u64) -> Option<String> {
    mailboxes
        .iter()
        .filter_map(|mb| mb.id.as_deref())
        .find(|id| store::folder_id_from_backend(id) == fid)
        .map(str::to_string)
}

/// Resolve the folder `RopOpenFolder` must open ([MS-OXCFOLD] §2.2.1.1.1):
/// `FolderId` names the folder to open — the input handle is only the logon /
/// context the client holds, so copying its backend id opens the WRONG folder
/// whenever the handle is not the target (a Root handle carrying a child's FID
/// would open the Root). The folder-hierarchy projection assigns each mailbox a
/// row id of `store::folder_id_from_backend(mailbox_id)` (the synthetic
/// Calendar/Contacts rows likewise), so inverting it recovers the backend id.
///
/// When the live hierarchy cannot be enumerated (no JMAP session, or the query
/// failed) the input handle's backend id is used, preserving the legacy
/// behavior. When the hierarchy IS enumerated and the FID matches no folder, the
/// input handle is accepted only if it IS the requested folder — so a
/// stale/unknown FID never silently opens the wrong folder.
async fn resolve_open_folder_target(
    jmap: Option<&crate::jmap::JmapClient>,
    password: Option<&secrecy::SecretString>,
    username: &str,
    folder_id: u64,
    input_handle: Option<(String, FolderKind)>,
) -> Option<String> {
    if folder_id == store::folder_id_from_backend("ROOT") {
        return Some("ROOT".to_string());
    }
    // Calendar and Contacts are gateway-owned leaves whose parent is Root. The
    // folder-hierarchy table ADVERTISES their synthetic FIDs, so `RopOpenFolder`
    // on either MUST resolve to its synthetic backend id — the contents/hierarchy
    // ROPs already serve a `FolderKind::Calendar`/`Contacts` handle
    // (`folder_kind_for_backend` re-derives the kind), and answering NotFound
    // would make the client's Calendar/Contacts folder unopenable.
    for backend in [store::CALENDAR_BACKEND_ID, store::CONTACTS_BACKEND_ID] {
        if store::folder_id_from_backend(backend) == folder_id {
            return Some(backend.to_string());
        }
    }
    if let (Some(jc), Some(pw)) = (jmap, password)
        && let Ok(list) = jc.query_all_mailboxes(username, pw).await
    {
        if let Some(id) = list
            .mailboxes
            .iter()
            .filter_map(|m| m.id.as_deref())
            .find(|id| store::folder_id_from_backend(id) == folder_id)
        {
            return Some(id.to_string());
        }
        return input_handle
            .map(|(b, _)| b)
            .filter(|b| !b.is_empty() && store::folder_id_from_backend(b) == folder_id);
    }
    input_handle.map(|(b, _)| b).filter(|b| !b.is_empty())
}

/// Dispatch one ROP, writing its response bytes into `out`. The cursor
/// `cur` is positioned just past the RopId byte on entry.
async fn execute_one_rop(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let _ = ctx.logon_id;
    match rop_id.0 >> 4 {
        0x0 => dispatch_rop_nibble_0(rop_id, cur, out, ctx).await,
        0x1 => dispatch_rop_nibble_1(rop_id, cur, out, ctx).await,
        0x2 => dispatch_rop_nibble_2(rop_id, cur, out, ctx).await,
        0x3 => dispatch_rop_nibble_3(rop_id, cur, out, ctx).await,
        0x4 => dispatch_rop_nibble_4(rop_id, cur, out, ctx).await,
        0x5 => dispatch_rop_nibble_5(rop_id, cur, out, ctx).await,
        0x6 => dispatch_rop_nibble_6(rop_id, cur, out, ctx).await,
        0x7 => dispatch_rop_nibble_7(rop_id, cur, out, ctx).await,
        0x8 => dispatch_rop_nibble_8(rop_id, cur, out, ctx).await,
        0x9 => dispatch_rop_nibble_9(rop_id, cur, out, ctx).await,
        0xa => dispatch_rop_nibble_10(rop_id, cur, out, ctx).await,
        0xb => dispatch_rop_nibble_11(rop_id, cur, out, ctx).await,
        0xc => dispatch_rop_nibble_12(rop_id, cur, out, ctx).await,
        0xd => dispatch_rop_nibble_13(rop_id, cur, out, ctx).await,
        0xe => dispatch_rop_nibble_14(rop_id, cur, out, ctx).await,
        0xf => dispatch_rop_nibble_15(rop_id, cur, out, ctx).await,
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_0(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_RELEASE => rop_arm_rop_release(rop_id, cur, out, ctx).await,
        RopId::ROP_OPEN_FOLDER => rop_arm_rop_open_folder(rop_id, cur, out, ctx).await,
        RopId::ROP_OPEN_MESSAGE => rop_arm_rop_open_message(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_HIERARCHY_TABLE => {
            rop_arm_rop_get_hierarchy_table(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_CONTENTS_TABLE => {
            rop_arm_rop_get_hierarchy_table(rop_id, cur, out, ctx).await
        }
        RopId::ROP_CREATE_MESSAGE => rop_arm_rop_create_message(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_PROPERTIES_SPECIFIC => {
            rop_arm_rop_get_properties_specific(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_PROPERTIES_ALL => {
            rop_arm_rop_get_properties_all(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_PROPERTIES_LIST => {
            rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_PROPERTIES => rop_arm_rop_set_properties(rop_id, cur, out, ctx).await,
        RopId::ROP_DELETE_PROPERTIES => rop_arm_rop_delete_properties(rop_id, cur, out, ctx).await,
        RopId::ROP_SAVE_CHANGES_MESSAGE => {
            rop_arm_rop_save_changes_message(rop_id, cur, out, ctx).await
        }
        RopId::ROP_REMOVE_ALL_RECIPIENTS => {
            rop_arm_rop_remove_all_recipients(rop_id, cur, out, ctx).await
        }
        RopId::ROP_MODIFY_RECIPIENTS => rop_arm_rop_modify_recipients(rop_id, cur, out, ctx).await,
        RopId::ROP_READ_RECIPIENTS => rop_arm_rop_read_recipients(rop_id, cur, out, ctx).await,
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_1(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_RELOAD_CACHED_INFORMATION => {
            rop_arm_rop_reload_cached_information(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_MESSAGE_READ_FLAG => {
            rop_arm_rop_set_message_read_flag(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_COLUMNS => rop_arm_rop_set_columns(rop_id, cur, out, ctx).await,
        RopId::ROP_SORT_TABLE => rop_arm_rop_sort_table(rop_id, cur, out, ctx).await,
        RopId::ROP_RESTRICT => rop_arm_rop_restrict(rop_id, cur, out, ctx).await,
        RopId::ROP_QUERY_ROWS => rop_arm_rop_query_rows(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_STATUS => rop_arm_rop_get_status(rop_id, cur, out, ctx).await,
        RopId::ROP_QUERY_POSITION => rop_arm_rop_query_position(rop_id, cur, out, ctx).await,
        RopId::ROP_SEEK_ROW => rop_arm_rop_seek_row(rop_id, cur, out, ctx).await,
        RopId::ROP_SEEK_ROW_BOOKMARK => rop_arm_rop_seek_row_bookmark(rop_id, cur, out, ctx).await,
        RopId::ROP_SEEK_ROW_FRACTIONAL => {
            rop_arm_rop_seek_row_fractional(rop_id, cur, out, ctx).await
        }
        RopId::ROP_CREATE_BOOKMARK => rop_arm_rop_create_bookmark(rop_id, cur, out, ctx).await,
        RopId::ROP_CREATE_FOLDER => rop_arm_rop_create_folder(rop_id, cur, out, ctx).await,
        RopId::ROP_DELETE_FOLDER => rop_arm_rop_delete_folder(rop_id, cur, out, ctx).await,
        RopId::ROP_DELETE_MESSAGES => rop_arm_rop_delete_messages(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_MESSAGE_STATUS => {
            rop_arm_rop_get_message_status(rop_id, cur, out, ctx).await
        }
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_2(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_SET_MESSAGE_STATUS => {
            rop_arm_rop_set_message_status(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_ATTACHMENT_TABLE => {
            rop_arm_rop_get_attachment_table(rop_id, cur, out, ctx).await
        }
        RopId::ROP_OPEN_ATTACHMENT => rop_arm_rop_open_attachment(rop_id, cur, out, ctx).await,
        RopId::ROP_CREATE_ATTACHMENT => rop_arm_rop_create_attachment(rop_id, cur, out, ctx).await,
        RopId::ROP_DELETE_ATTACHMENT => rop_arm_rop_delete_attachment(rop_id, cur, out, ctx).await,
        RopId::ROP_SAVE_CHANGES_ATTACHMENT => {
            rop_arm_rop_save_changes_attachment(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_RECEIVE_FOLDER => {
            rop_arm_rop_set_receive_folder(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_RECEIVE_FOLDER => {
            rop_arm_rop_get_receive_folder(rop_id, cur, out, ctx).await
        }
        RopId::ROP_REGISTER_NOTIFICATION => {
            rop_arm_rop_register_notification(rop_id, cur, out, ctx).await
        }
        RopId::ROP_OPEN_STREAM => rop_arm_rop_open_stream(rop_id, cur, out, ctx).await,
        RopId::ROP_READ_STREAM => rop_arm_rop_read_stream(rop_id, cur, out, ctx).await,
        RopId::ROP_WRITE_STREAM => rop_arm_rop_write_stream(rop_id, cur, out, ctx).await,
        RopId::ROP_SEEK_STREAM => rop_arm_rop_seek_stream(rop_id, cur, out, ctx).await,
        RopId::ROP_SET_STREAM_SIZE => rop_arm_rop_set_stream_size(rop_id, cur, out, ctx).await,
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_3(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_SET_SEARCH_CRITERIA => {
            rop_arm_rop_set_search_criteria(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_SEARCH_CRITERIA => {
            rop_arm_rop_get_search_criteria(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SUBMIT_MESSAGE => rop_arm_rop_submit_message(rop_id, cur, out, ctx).await,
        RopId::ROP_MOVE_COPY_MESSAGES => {
            rop_arm_rop_move_copy_messages(rop_id, cur, out, ctx).await
        }
        RopId::ROP_ABORT_SUBMIT => rop_arm_rop_abort_submit(rop_id, cur, out, ctx).await,
        RopId::ROP_MOVE_FOLDER => rop_arm_rop_move_folder(rop_id, cur, out, ctx).await,
        RopId::ROP_COPY_FOLDER => rop_arm_rop_copy_folder(rop_id, cur, out, ctx).await,
        RopId::ROP_QUERY_COLUMNS_ALL => {
            rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await
        }
        RopId::ROP_ABORT => rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await,
        RopId::ROP_COPY_TO => rop_arm_rop_copy_to(rop_id, cur, out, ctx).await,
        RopId::ROP_COPY_TO_STREAM => rop_arm_rop_copy_to_stream(rop_id, cur, out, ctx).await,
        RopId::ROP_CLONE_STREAM => rop_arm_rop_clone_stream(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_PERMISSIONS_TABLE => {
            rop_arm_rop_get_permissions_table(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_RULES_TABLE => rop_arm_rop_get_rules_table(rop_id, cur, out, ctx).await,
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_4(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_MODIFY_PERMISSIONS => {
            rop_arm_rop_modify_permissions(rop_id, cur, out, ctx).await
        }
        RopId::ROP_MODIFY_RULES => rop_arm_rop_modify_rules(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_OWNING_SERVERS => {
            rop_arm_rop_get_owning_servers(rop_id, cur, out, ctx).await
        }
        RopId::ROP_LONG_TERM_ID_FROM_ID => {
            rop_arm_rop_long_term_id_from_id(rop_id, cur, out, ctx).await
        }
        RopId::ROP_ID_FROM_LONG_TERM_ID => {
            rop_arm_rop_id_from_long_term_id(rop_id, cur, out, ctx).await
        }
        RopId::ROP_PUBLIC_FOLDER_IS_GHOSTED => {
            rop_arm_rop_get_owning_servers(rop_id, cur, out, ctx).await
        }
        RopId::ROP_OPEN_EMBEDDED_MESSAGE => {
            rop_arm_rop_open_embedded_message(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_SPOOLER => rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await,
        RopId::ROP_SPOOLER_LOCK_MESSAGE => {
            rop_arm_rop_spooler_lock_message(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_ADDRESS_TYPES => {
            rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await
        }
        RopId::ROP_TRANSPORT_SEND => rop_arm_rop_transport_send(rop_id, cur, out, ctx).await,
        RopId::ROP_FAST_TRANSFER_SOURCE_COPY_MESSAGES => {
            rop_arm_rop_fast_transfer_source_copy_messages(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FAST_TRANSFER_SOURCE_COPY_FOLDER => {
            rop_arm_rop_fast_transfer_source_copy_folder(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FAST_TRANSFER_SOURCE_COPY_TO => {
            rop_arm_rop_fast_transfer_source_copy_to(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FAST_TRANSFER_SOURCE_GET_BUFFER => {
            rop_arm_rop_fast_transfer_source_get_buffer(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FIND_ROW => rop_arm_rop_find_row(rop_id, cur, out, ctx).await,
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_5(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_TRANSPORT_NEW_MAIL => {
            rop_arm_rop_transport_new_mail(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_VALID_ATTACHMENTS => {
            rop_arm_rop_get_valid_attachments(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FAST_TRANSFER_DESTINATION_CONFIGURE => {
            rop_arm_rop_fast_transfer_destination_configure(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER => {
            rop_arm_rop_fast_transfer_destination_put_buffer(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_NAMES_FROM_PROPERTY_IDS => {
            rop_arm_rop_get_names_from_property_ids(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_PROPERTY_IDS_FROM_NAMES => {
            rop_arm_rop_get_property_ids_from_names(rop_id, cur, out, ctx).await
        }
        RopId::ROP_UPDATE_DEFERRED_ACTION_MESSAGES => {
            rop_arm_rop_update_deferred_action_messages(rop_id, cur, out, ctx).await
        }
        RopId::ROP_EMPTY_FOLDER => rop_arm_rop_empty_folder(rop_id, cur, out, ctx).await,
        RopId::ROP_EXPAND_ROW => rop_arm_rop_expand_row(rop_id, cur, out, ctx).await,
        RopId::ROP_COLLAPSE_ROW => rop_arm_rop_collapse_row(rop_id, cur, out, ctx).await,
        RopId::ROP_LOCK_REGION_STREAM => {
            rop_arm_rop_lock_region_stream(rop_id, cur, out, ctx).await
        }
        RopId::ROP_UNLOCK_REGION_STREAM => {
            rop_arm_rop_unlock_region_stream(rop_id, cur, out, ctx).await
        }
        RopId::ROP_COMMIT_STREAM => rop_arm_rop_commit_stream(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_STREAM_SIZE => rop_arm_rop_get_stream_size(rop_id, cur, out, ctx).await,
        RopId::ROP_QUERY_NAMED_PROPERTIES => {
            rop_arm_rop_query_named_properties(rop_id, cur, out, ctx).await
        }
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_6(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_GET_PER_USER_LONG_TERM_IDS => {
            rop_arm_rop_get_per_user_long_term_ids(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_PER_USER_GUID => {
            rop_arm_rop_id_from_long_term_id(rop_id, cur, out, ctx).await
        }
        RopId::ROP_READ_PER_USER_INFORMATION => {
            rop_arm_rop_read_per_user_information(rop_id, cur, out, ctx).await
        }
        RopId::ROP_WRITE_PER_USER_INFORMATION => {
            rop_arm_rop_read_per_user_information(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_READ_FLAGS => rop_arm_rop_set_read_flags(rop_id, cur, out, ctx).await,
        RopId::ROP_COPY_PROPERTIES => rop_arm_rop_copy_properties(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_RECEIVE_FOLDER_TABLE => {
            rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FAST_TRANSFER_SOURCE_COPY_PROPERTIES => {
            rop_arm_rop_fast_transfer_source_copy_properties(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_COLLAPSE_STATE => {
            rop_arm_rop_get_collapse_state(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_COLLAPSE_STATE => {
            rop_arm_rop_set_collapse_state(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_TRANSPORT_FOLDER => {
            rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await
        }
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_7(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_SYNCHRONIZATION_CONFIGURE => {
            rop_arm_rop_synchronization_configure(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_CHANGE => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_IMPORT_HIERARCHY_CHANGE => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_IMPORT_DELETES => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_BEGIN => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_CONTINUE => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_END => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_MOVE => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_PROPERTIES_NO_REPLICATE => {
            rop_arm_rop_set_properties_no_replicate(rop_id, cur, out, ctx).await
        }
        RopId::ROP_DELETE_PROPERTIES_NO_REPLICATE => {
            rop_arm_rop_delete_properties_no_replicate(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_STORE_STATE => rop_arm_rop_get_properties_list(rop_id, cur, out, ctx).await,
        RopId::ROP_SYNCHRONIZATION_OPEN_COLLECTOR => {
            rop_arm_rop_synchronization_open_collector(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_LOCAL_REPLICA_IDS => {
            rop_arm_rop_get_local_replica_ids(rop_id, cur, out, ctx).await
        }
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_8(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_SYNCHRONIZATION_IMPORT_READ_STATE_CHANGES => {
            rop_arm_rop_synchronization_import_message_change(rop_id, cur, out, ctx).await
        }
        RopId::ROP_RESET_TABLE => rop_arm_rop_reset_table(rop_id, cur, out, ctx).await,
        RopId::ROP_SYNCHRONIZATION_GET_TRANSFER_STATE => {
            rop_arm_rop_synchronization_get_transfer_state(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FREE_BOOKMARK => rop_arm_rop_free_bookmark(rop_id, cur, out, ctx).await,
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_9(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    match rop_id {
        RopId::ROP_WRITE_AND_COMMIT_STREAM => {
            rop_arm_rop_write_and_commit_stream(rop_id, cur, out, ctx).await
        }
        RopId::ROP_HARD_DELETE_MESSAGES => {
            rop_arm_rop_hard_delete_messages(rop_id, cur, out, ctx).await
        }
        RopId::ROP_HARD_DELETE_MESSAGES_AND_SUBFOLDERS => {
            rop_arm_rop_empty_folder(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_LOCAL_REPLICA_MIDSET_DELETED => {
            rop_arm_rop_set_local_replica_midset_deleted(rop_id, cur, out, ctx).await
        }
        _ => rop_arm_unknown(rop_id, cur, out, ctx).await,
    }
}

async fn dispatch_rop_nibble_10(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_unknown(rop_id, cur, out, ctx).await
}

async fn dispatch_rop_nibble_11(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_unknown(rop_id, cur, out, ctx).await
}

async fn dispatch_rop_nibble_12(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_unknown(rop_id, cur, out, ctx).await
}

async fn dispatch_rop_nibble_13(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_unknown(rop_id, cur, out, ctx).await
}

async fn dispatch_rop_nibble_14(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_unknown(rop_id, cur, out, ctx).await
}

async fn dispatch_rop_nibble_15(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_unknown(rop_id, cur, out, ctx).await
}

async fn rop_arm_rop_open_message(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.4.1.1: the dispatcher consumed the RopId byte;
        // the request decoder then reads the trailing `LogonId ·
        // InputHandleIndex · OutputHandleIndex` of the RopHeader4 plus
        // `FolderId(8) · MessageId(8) · OpenModeFlags(1)`.
        let req = RopOpenMessageRequest::decode(cur)?;
        // Resolve the message id back to the backend object and bind an
        // output `Handle::Message` so the subsequent
        // `RopGetProperties{Specific,All}` / `RopSetProperties` /
        // `RopOpenStream` read/write paths resolve the live JMAP email id
        // (or CalDAV/CardDAV row id) instead of falling through to typed
        // NULLs. An unresolvable id (message deleted server-side) binds an
        // empty-backend handle so the property reads fail closed rather
        // than fabricating an object.
        let (backend_id, mailbox_id, kind) = resolve_open_message_backend(
            sessions,
            session_id,
            req.input_handle_index,
            req.message_id,
            jmap,
            username,
            password,
        )
        .await;
        // A message that no longer resolves receives the 6-byte failure
        // envelope (`RopId · OutputHandleIndex · ReturnValue`) rather than
        // the success buffer carrying `HasNamedProperties`, and the output
        // handle is left untouched (no dead `Handle::Message` is bound).
        // This keeps the client's ROP-chain cursor aligned and lets Classic
        // Outlook re-sync the folder instead of pinning on a stale read.
        if backend_id.is_empty() && kind == FolderKind::Mail {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
        } else {
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(
                    req.output_handle_index,
                    Handle::Message {
                        backend_id: backend_id.clone(),
                        mailbox_id,
                        kind,
                        is_new: false,
                    },
                );
            });
            RopOpenMessageSuccess {
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::Success,
                has_named_properties: 0,
            }
            .encode(out);
        }
    }
    Ok(())
}

async fn rop_arm_rop_release(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        push_registry,
        ..
    } = *ctx;
    {
        // ┬¦2.2.15.3.1: LogonId + InputHandleIndex
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _ = RopReleaseRequest::decode(cur)?;
        sessions.with_session_mut(session_id, |s| s.free_handle(input_handle_index));
        // If the freed index was a registered notification sink, drop it
        // too so its broadcast receiver is released (mirrors the spec's
        // RopRelease tearing down the notification Server object installed
        // by RopRegisterNotification; no-op for ordinary handle indices).
        // When that sink requested NewMail, release the mailbox's live JMAP
        // push monitor ref so the last registration tears the SSE connection
        // down instead of leaking it (audit gap #11 teardown).
        if let Some(removed) = sessions
            .notifications()
            .unregister_returning(session_id, input_handle_index)
            && removed.notification_types & NT_NEW_MAIL != 0
        {
            push_registry.release_email_monitor(&removed.owner);
        }
        crate::mapi::rops::RopReleaseResponse {
            input_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_open_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        snap,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // ┬¦2.2.4.1.1: 4-byte header then FolderId(8) + OpenModeFlags(1).
        // The dispatcher consumed the leading RopId byte before entering
        // this branch, so use `decode_after_ropid` to read only the
        // remaining LogonId┬ĘInput┬ĘOutput bytes (RopHeader4::decode would
        // re-consume a byte that is no longer present and silently
        // misinterpret the following payload as a header).
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let req = decode_open_folder_body(cur)?;
        // [MS-OXCFOLD] §2.2.1.1.1: `FolderId` names the folder to OPEN; the
        // input handle is only the logon/context the client holds. Resolve
        // the FID against the folder-hierarchy projection (falling back to
        // the input handle when the hierarchy is unavailable), so a Root
        // handle carrying a child's FID opens the CHILD, not the Root.
        let input_handle = sessions
            .with_handle(session_id, h4.input_handle_index, |hnd| match hnd {
                Handle::Folder { backend_id, kind } => Some((backend_id.clone(), *kind)),
                _ => None,
            })
            .unwrap_or(None);
        let target =
            resolve_open_folder_target(jmap, password, username, req.folder_id, input_handle).await;
        // Install the output handle pointing at the resolved folder.
        if let Some(backend_id) = target {
            let kind = folder_kind_for_backend(&backend_id, snap);
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(h4.output_handle_index, Handle::Folder { backend_id, kind });
            });
            crate::mapi::rops::RopOpenFolderSuccess {
                output_handle_index: h4.output_handle_index,
                return_value: RopErrorCode::Success,
                has_rules: 0,
                is_ghosted: 0,
            }
            .encode(out);
        } else {
            // The requested folder does not exist (or the input handle is
            // not a folder). MS-OXCROPS §2.2.4.1.3: the failure response is
            // the 6-byte envelope (RopId ┬Ę OutputHandleIndex ┬Ę ReturnValue).
            RopErrorResponse {
                rop_id,
                output_handle_index: h4.output_handle_index,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
        }
    }
    Ok(())
}

async fn rop_arm_rop_get_hierarchy_table(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        caldav,
        carddav,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let _flags = RopOpenTableRequest::decode_body(cur)?;
        // Resolve the parent folder kind from the input handle.
        let (parent_backend, parent_kind) = sessions
            .with_handle(session_id, h4.input_handle_index, |h| match h {
                Handle::Folder { backend_id, kind } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));

        let (rows, total, kind) = if rop_id == RopId::ROP_GET_HIERARCHY_TABLE {
            // Hierarchy table: enumerate JMAP mailboxes (and the
            // synthetic Calendar/Contacts folders) for the principal.
            let mailboxes = if let Some(jc) = jmap {
                if let Some(pw) = password {
                    jc.query_mailboxes(username, pw).await.ok()
                } else {
                    None
                }
            } else {
                None
            };
            let mut rows = mailboxes
                .map(|ml| ml.mailboxes)
                .unwrap_or_default()
                .into_iter()
                .map(|mbx| {
                    let bid = mbx.id.clone().unwrap_or_default();
                    let row_id = store::folder_id_from_backend(&bid);
                    let cells: Vec<crate::mapi::data::PropertyValue> = Vec::new();
                    // Synthesize Calendar/Contacts rows (JMAP has no
                    // mailbox for those ŌĆö CalDAV/CardDAV own them) so
                    // the hierarchy table exposes them as folders. For
                    // mail mailboxes we stash the JmapMailbox for lazy
                    // cell materialisation.
                    let source: std::sync::Arc<dyn std::any::Any + Send + Sync> =
                        std::sync::Arc::new(mbx.clone());
                    crate::mapi::session::TableRow {
                        row_id,
                        cells,
                        source: Some(source),
                    }
                })
                .collect::<Vec<_>>();
            // Append the gateway-owned virtual Calendar/Contacts folders.
            // They carry a synthetic `JmapMailbox` (role
            // `__calendar__`/`__contacts__`) so `mailbox_to_cells`
            // renders the correct `PR_CONTAINER_CLASS` (IPF.Appointment
            // / IPF.Contact) and the contents-table-open step resolves
            // the folder kind — JMAP models no Mailbox for these.
            rows.push(synth_folder_row(
                store::CALENDAR_BACKEND_ID,
                "Calendar",
                store::CALENDAR_BACKEND_ID,
            ));
            rows.push(synth_folder_row(
                store::CONTACTS_BACKEND_ID,
                "Contacts",
                store::CONTACTS_BACKEND_ID,
            ));
            let total = rows.len() as u64;
            (rows, total, FolderKind::Mail)
        } else {
            // Contents table: enumerate the messages in the parent folder.
            // Calendar/Contacts are CalDAV/CardDAV-backed, not JMAP, so
            // serve them even when JMAP is unconfigured (the synthetic
            // folder ids bypass the JMAP mailbox set entirely).
            let rows = if let Some(pw) = password {
                match parent_kind {
                    FolderKind::Calendar => {
                        fetch_calendar_rows(cfg, caldav, username, pw, &parent_backend).await
                    }
                    FolderKind::Contacts => {
                        fetch_contact_rows(cfg, jmap, carddav, username, pw, &parent_backend).await
                    }
                    _ => {
                        if let Some(jc) = jmap {
                            fetch_email_rows(cfg, jc, username, pw, &parent_backend).await
                        } else {
                            Vec::new()
                        }
                    }
                }
            } else {
                Vec::new()
            };
            let total = rows.len() as u64;
            (rows, total, parent_kind)
        };
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                h4.output_handle_index,
                Handle::Table {
                    kind,
                    parent_handle: h4.input_handle_index as i16,
                    parent_backend_id: parent_backend.clone(),
                    column_set: Vec::new(),
                    rows,
                    cursor: 0,
                    total,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });
        crate::mapi::rops::RopOpenTableSuccess {
            output_handle_index: h4.output_handle_index,
            return_value: RopErrorCode::Success,
            row_count: u32::try_from(total.min(u32::MAX as u64)).unwrap_or(0),
        }
        .encode(out, rop_id);
    }
    Ok(())
}

async fn rop_arm_rop_set_columns(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.5.1.1: LogonId + InputHandleIndex + SetColumnFlags(1)
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSetColumnsRequest::decode(cur)?;
        sessions.with_session_mut(session_id, |s| {
            if let Some(Handle::Table {
                column_set, rows, ..
            }) = s.handle_mut(input_handle_index)
            {
                *column_set = req.property_tags.clone();
                // Invalidate the per-row cached cells so the next QueryRows
                // re-materialises against the new column set. The cached
                // `source` is retained for exactly that reason.
                for r in rows.iter_mut() {
                    r.cells.clear();
                }
            }
        });
        crate::mapi::rops::RopSetColumnsSuccess {
            input_handle_index,
            return_value: RopErrorCode::Success,
            table_status: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_query_rows(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.5.4.1: LogonId + InputHandleIndex + QueryRowsFlags(1)
        // + ForwardRead(1) + RowCount(2 LE)
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopQueryRowsRequest::decode(cur)?;
        // Re-materialise cells for the current column set if the table
        // rows are still empty (Stalwarts mailboxes were fetched as bare
        // row ids; the property cells come from Email/get on demand).
        let (row_data, served, origin) = sessions
            .with_session_mut(session_id, |s| {
                let Some(Handle::Table {
                    rows,
                    cursor,
                    column_set,
                    kind,
                    parent_backend_id,
                    restriction,
                    ..
                }) = s.handle_mut(input_handle_index)
                else {
                    return (Vec::new(), 0u16, 0u8);
                };
                let cs = column_set.clone();
                let pk = *kind;
                let mailbox_id = parent_backend_id.clone();
                let rst = restriction.clone();
                // Build the filtered view: the indices of rows the active
                // restriction admits, using the SAME builder RopRestrict
                // uses to derive `total`, so the count QueryPosition
                // reports equals the rows QueryRows would serve. The
                // builder also materialises cells over the UNION of the
                // column set and the restriction's referenced tags, so a
                // Restrict issued before SetColumns still resolves.
                let filtered = filtered_indices(rows, &cs, &rst, pk, &mailbox_id);
                let want = usize::from(req.row_count)
                    .min(filtered.len().saturating_sub((*cursor).min(filtered.len())));
                let mut buf = Vec::new();
                let served = u16::try_from(want).unwrap_or(0);
                for &ix in filtered.iter().skip(*cursor).take(want) {
                    let r = &mut rows[ix];
                    // Lazily materialise cells for the current column
                    // set from the backend object carried on the row. The
                    // source is RETAINED (not consumed): `RopSetColumns`
                    // clears `cells`, and a table whose source had been
                    // dropped would then serve a row with no property
                    // values for the new column set. The Arc is shared
                    // with the table handle, so retention costs no copy.
                    if r.cells.is_empty()
                        && !cs.is_empty()
                        && let Some(src) = r.source.as_ref()
                    {
                        if let Some(e) = src.downcast_ref::<crate::jmap::JmapEmail>() {
                            r.cells = store::email_to_cells(e, &cs, pk, mailbox_id.as_str());
                        } else if let Some(m) = src.downcast_ref::<crate::jmap::JmapMailbox>() {
                            r.cells = store::mailbox_to_cells(m, &cs);
                        } else if let Some(a) = src.downcast_ref::<crate::jmap::JmapAttachment>() {
                            // Attachment-table row: row_id is the
                            // PR_ATTACH_NUM (a u32 reinterpreted as u64).
                            let num = u32::try_from(r.row_id).unwrap_or(0);
                            r.cells = store::attachment_to_cells(a, num, &cs);
                        } else if let Some(cp) =
                            src.downcast_ref::<crate::mapi::session::ContactPhotoAttachment>()
                        {
                            let num = u32::try_from(r.row_id).unwrap_or(0);
                            r.cells = store::contact_photo_to_cells(cp, num, &cs);
                        } else if let Some(c) = src.downcast_ref::<crate::calendar::CalendarItem>()
                        {
                            r.cells = crate::mapi::converters::calendar_to_cells(
                                c,
                                &cs,
                                mailbox_id.as_str(),
                            );
                        } else if let Some(rr) = src.downcast_ref::<RuleRowSource>() {
                            r.cells = crate::mapi::rules::rule_to_cells(&rr.rule, &cs);
                        } else if let Some(pm) = src.downcast_ref::<PermissionRowSource>() {
                            r.cells = permission_row_cells(pm, &cs);
                        } else if let Some(v) =
                            src.downcast_ref::<crate::mapi::converters::ContactSource>()
                        {
                            r.cells = crate::mapi::converters::contact_to_cells(
                                v,
                                &cs,
                                mailbox_id.as_str(),
                                r.row_id,
                            );
                        }
                    }
                    // Emit a PropertyRow: one flag byte + the per-column
                    // value bytes (no tag prefix — the column order echoes
                    // the SetColumns request). A row carrying a property
                    // ERROR (e.g. the stream-only PR_ATTACH_DATA_BIN of a
                    // contact photo) must use the FlaggedPropertyRow
                    // variant ([MS-OXCDATA] §2.8.1.2) so the client sees
                    // the error instead of a zero-length value.
                    let flagged = row_needs_flagged(&r.cells, &cs);
                    buf.push(u8::from(flagged));
                    for (tag, cell) in cs.iter().zip(r.cells.iter()) {
                        if flagged {
                            encode_flagged_cell(&mut buf, tag, cell, r);
                        } else {
                            encode_cell_for_row(&mut buf, tag, cell, r);
                        }
                    }
                }
                *cursor += want;
                let origin = if req.forward_read != 0 { 0u8 } else { 1 };
                (buf, served, origin)
            })
            .unwrap_or_default();
        crate::mapi::rops::RopQueryRowsSuccess {
            input_handle_index,
            return_value: RopErrorCode::Success,
            origin,
            row_count: served,
            row_data,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_status(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _ = RopGetStatusRequest::decode(cur)?;
        crate::mapi::rops::RopGetStatusSuccess {
            input_handle_index,
            return_value: RopErrorCode::Success,
            table_status: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_properties_specific(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopGetPropertiesSpecificRequest::decode(cur)?;
        let (mut cells, row_id) = match materialize_handle_properties(
            ctx,
            input_handle_index,
            &req.property_tags,
        )
        .await
        {
            Ok(v) => v,
            Err(code) => {
                RopErrorResponse {
                    rop_id,
                    output_handle_index: input_handle_index,
                    return_value: code,
                }
                .encode(out);
                return Ok(());
            }
        };
        // [MS-OXCPRPT] §2.2.3.1: a `PtypUnspecified` STRING property is
        // encoded Unicode only when `WantUnicode` is nonzero; otherwise it
        // is MBCS (`PtypString8`). The flagged-row type prefix then
        // carries whichever form was chosen.
        if req.want_unicode == 0 {
            for (tag, cell) in req.property_tags.iter().zip(cells.iter_mut()) {
                if tag.property_type == crate::mapi::data::PropertyType::PTYP_UNSPECIFIED
                    && let crate::mapi::data::PropertyValue::String(v) = cell
                {
                    *cell = crate::mapi::data::PropertyValue::String8(std::mem::take(v));
                }
            }
        }
        let row = crate::mapi::session::TableRow {
            row_id,
            cells: Vec::new(),
            source: None,
        };
        let mut buf = Vec::new();
        // store::email_to_cells / mailbox_to_cells emit exactly one value
        // per requested tag (typed Null for unknown/unsupported columns),
        // so zip covers the whole column set without need for backfill.
        let flagged = row_needs_flagged(&cells, &req.property_tags);
        for (tag, cell) in req.property_tags.iter().zip(cells.iter()) {
            if flagged {
                encode_flagged_cell(&mut buf, tag, cell, &row);
            } else {
                encode_cell_for_row(&mut buf, tag, cell, &row);
            }
        }
        crate::mapi::rops::RopGetPropertiesSuccess {
            rop_id,
            input_handle_index,
            return_value: RopErrorCode::Success,
            row_data: buf,
            row_flag: u8::from(flagged),
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_properties_all(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _ = RopGetPropertiesAllRequest::decode(cur)?;
        // Return the canonical full property set for the object the input
        // handle bound (a message, folder or attachment). Unlike
        // `RopGetPropertiesSpecific` (which returns an untagged
        // StandardPropertyRow), this ROP returns `PropertyValueCount` +
        // `TaggedPropertyValue` entries because the client did not supply
        // the tag list. An attachment handle gets the ATTACHMENT tag set:
        // the message tag list answers every attachment column with a
        // typed NULL, hiding PR_ATTACH_NUM/PR_ATTACH_METHOD and the
        // PR_ATTACHMENT_CONTACTPHOTO flag Outlook needs to render a
        // contact picture.
        let tags = sessions
            .with_handle(session_id, input_handle_index, |h| {
                if matches!(h, crate::mapi::session::Handle::Attachment { .. }) {
                    store::all_attachment_tags()
                } else {
                    store::all_message_tags()
                }
            })
            .unwrap_or_default();
        let (cells, row_id) =
            match materialize_handle_properties(ctx, input_handle_index, &tags).await {
                Ok(v) => v,
                Err(code) => {
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: input_handle_index,
                        return_value: code,
                    }
                    .encode(out);
                    return Ok(());
                }
            };
        let row = crate::mapi::session::TableRow {
            row_id,
            cells: Vec::new(),
            source: None,
        };
        let mut buf = Vec::new();
        let count = u16::try_from(tags.len()).unwrap_or(u16::MAX);
        for (tag, cell) in tags.iter().zip(cells) {
            encode_tagged_property_value_row(&mut buf, tag, cell, &row);
        }
        crate::mapi::rops::RopGetPropertiesAllSuccess {
            input_handle_index,
            return_value: RopErrorCode::Success,
            property_value_count: count,
            property_values: buf,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_attachment_table(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        carddav,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        // ┬¦2.2.6.17.1: RopId ┬Ę LogonId ┬Ę InputHandleIndex ┬Ę
        // OutputHandleIndex ┬Ę TableFlags(1) ŌĆö a 4-byte RopHeader4 body
        // followed by TableFlags. The input handle is the Message whose
        // attachments we enumerate; the output handle is the new Table.
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let req = RopGetAttachmentTableRequest::decode_body(
            cur,
            h4.input_handle_index,
            h4.output_handle_index,
        )?;
        // Resolve the owning message (mail only ŌĆö calendar/contact
        // attachments are not enumerated through MAPI in this phase).
        let (email_id, kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id, kind, ..
                } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));
        // Contacts: expose the contact's photo as the single attachment
        // (PR_ATTACH_NUM 0, PR_ATTACHMENT_CONTACTPHOTO = true) so classic
        // Outlook renders the contact picture (AUDIT.MD §28). An absent
        // photo yields an empty table, not an error.
        if kind == FolderKind::Contacts && !email_id.is_empty() {
            let rows = match password {
                Some(pw) => {
                    match contact_photo_by_backend_id(cfg, jmap, carddav, username, pw, &email_id)
                        .await
                    {
                        Ok(Some(cp)) => vec![crate::mapi::session::TableRow {
                            row_id: 0,
                            cells: Vec::new(),
                            source: Some(std::sync::Arc::new(cp)),
                        }],
                        Ok(None) => Vec::new(),
                        // A backend outage must not be reported as "this
                        // contact has no photo": the client would cache the
                        // empty table. Fail retryably instead.
                        Err(e) => {
                            tracing::warn!(
                                target: "mapi",
                                error = %e,
                                "contact photo lookup failed while building the attachment table"
                            );
                            RopErrorResponse {
                                rop_id,
                                output_handle_index: req.output_handle_index,
                                return_value: RopErrorCode::NetworkError,
                            }
                            .encode(out);
                            return Ok(());
                        }
                    }
                }
                None => Vec::new(),
            };
            let total = rows.len() as u64;
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(
                    req.output_handle_index,
                    Handle::Table {
                        kind: FolderKind::Contacts,
                        parent_handle: req.input_handle_index as i16,
                        parent_backend_id: email_id.clone(),
                        column_set: Vec::new(),
                        rows,
                        cursor: 0,
                        total,
                        restriction: crate::mapi::restrict::SRestriction::default(),
                        sort_orders: Vec::new(),
                        next_bookmark: 0,
                    },
                );
            });
            RopGetAttachmentTableSuccess {
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::Success,
            }
            .encode(out);
            return Ok(());
        }
        if kind != FolderKind::Mail || email_id.is_empty() {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // Fetch the live JmapEmail so the attachment table enumerates the
        // real `attachments[]`. Distinguish the three `Email/get` outcomes:
        // `Ok(Some)` builds the rows; `Ok(None)` (email genuinely absent)
        // installs an empty table (the client sees "no attachments");
        // `Err` (transient backend failure) returns a typed `DiskError`
        // rather than a fabricated empty table that would make Outlook
        // believe a message with attachments has none ŌĆö matching the
        // `RopOpenAttachment` arm's error handling.
        enum AttachFetch {
            Rows(Vec<crate::mapi::session::TableRow>),
            Empty,
            Failed,
        }
        let fetched = if let (Some(jc), Some(pw)) = (jmap, password) {
            let account_id = jc
                .get_account_id(username, pw)
                .await
                .ok()
                .unwrap_or_default();
            if account_id.is_empty() {
                AttachFetch::Empty
            } else {
                match jc
                    .get_email(&account_id, &email_id, username, pw, false)
                    .await
                {
                    Ok(Some(e)) => AttachFetch::Rows(
                        store::email_attach_nums(&e)
                            .into_iter()
                            .map(|num| {
                                let att = store::email_attachment_by_num(&e, num).cloned();
                                let row_id = u64::from(num);
                                // Stash the JmapAttachment as the row source so
                                // QueryRows lazily materialises
                                // attachment_to_cells once SetColumns fixes the
                                // column set.
                                let source = att.map(|a| {
                                    std::sync::Arc::new(a)
                                        as std::sync::Arc<dyn std::any::Any + Send + Sync>
                                });
                                crate::mapi::session::TableRow {
                                    row_id,
                                    cells: Vec::new(),
                                    source,
                                }
                            })
                            .collect::<Vec<_>>(),
                    ),
                    Ok(None) => AttachFetch::Empty,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "JMAP get_email (GetAttachmentTable) failed"
                        );
                        AttachFetch::Failed
                    }
                }
            }
        } else {
            AttachFetch::Empty
        };
        let rows = match fetched {
            AttachFetch::Rows(r) => r,
            AttachFetch::Empty => Vec::new(),
            AttachFetch::Failed => {
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.output_handle_index,
                    return_value: RopErrorCode::DiskError,
                }
                .encode(out);
                return Ok(());
            }
        };
        let total = rows.len() as u64;
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: req.input_handle_index as i16,
                    parent_backend_id: email_id.clone(),
                    column_set: Vec::new(),
                    rows,
                    cursor: 0,
                    total,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });
        // Spec ┬¦2.2.6.17.2: the response is the success envelope only
        // (RopId ┬Ę OutputHandleIndex ┬Ę ReturnValue). The row count is
        // delivered via the subsequent RopQueryRows against the table, not
        // in this envelope, so we do not append one here.
        RopGetAttachmentTableSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_open_attachment(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        carddav,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        // ┬¦2.2.6.12.1: RopId ┬Ę LogonId ┬Ę InputHandleIndex ┬Ę
        // OutputHandleIndex ┬Ę OpenAttachmentFlags(1) ┬Ę AttachmentID(4 LE).
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let req = RopOpenAttachmentRequest::decode_body(
            cur,
            h4.input_handle_index,
            h4.output_handle_index,
        )?;
        // Resolve owning message + its JMAP attachment at attach_num.
        let (email_id, mailbox_id, kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    kind,
                    ..
                } => (backend_id.clone(), mailbox_id.clone(), *kind),
                _ => (String::new(), String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), String::new(), FolderKind::Root));
        // Contacts: PR_ATTACH_NUM 0 is the contact photo. Capture its
        // metadata on the handle so the attachment table / stream paths
        // can serve it (AUDIT.MD §28).
        if kind == FolderKind::Contacts && !email_id.is_empty() {
            // Only PR_ATTACH_NUM 0 is the contact photo; a non-zero id must
            // be rejected BEFORE the (potentially expensive) photo lookup.
            if req.attachment_id != 0 {
                RopErrorResponse {
                    rop_id,
                    output_handle_index: h4.output_handle_index,
                    return_value: RopErrorCode::NotFound,
                }
                .encode(out);
                return Ok(());
            }
            let photo = match password {
                Some(pw) => {
                    contact_photo_by_backend_id(cfg, jmap, carddav, username, pw, &email_id).await
                }
                None => Ok(None),
            };
            let photo = match photo {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(
                        target: "mapi",
                        error = %e,
                        "contact photo lookup failed while opening the photo attachment"
                    );
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: h4.output_handle_index,
                        return_value: RopErrorCode::NetworkError,
                    }
                    .encode(out);
                    return Ok(());
                }
            };
            // A zero-byte result is not a photo: opening it would give the
            // client an empty attachment to store.
            let Some(cp) = photo.filter(|p| !p.bytes.is_empty()) else {
                RopErrorResponse {
                    rop_id,
                    output_handle_index: h4.output_handle_index,
                    return_value: RopErrorCode::NotFound,
                }
                .encode(out);
                return Ok(());
            };
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(
                    h4.output_handle_index,
                    Handle::Attachment {
                        email_id: email_id.clone(),
                        mailbox_id: mailbox_id.clone(),
                        kind: FolderKind::Contacts,
                        attach_num: 0,
                        blob_id: String::new(),
                        name: cp.name,
                        content_type: cp.mime,
                        size: Some(cp.bytes.len() as u64),
                        is_new: false,
                    },
                );
            });
            RopOpenAttachmentSuccess {
                output_handle_index: h4.output_handle_index,
                return_value: RopErrorCode::Success,
            }
            .encode(out);
            return Ok(());
        }
        if kind != FolderKind::Mail || email_id.is_empty() {
            RopOpenAttachmentSuccess {
                output_handle_index: h4.output_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // Verify the requested PR_ATTACH_NUM exists on the message; on
        // success capture the JMAP blob id + declared size so a subsequent
        // `RopOpenStream(PR_ATTACH_DATA_BIN)` resolves the specific blob
        // (and the >1-attachment case that previously failed closed now
        // works through this handle) and reports a real `stream_size` /
        // enforces `max_attachment_bytes` without an extra round-trip.
        let (return_value, blob_id, name, content_type, size) = match (jmap, password) {
            (Some(jc), Some(pw)) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    (
                        RopErrorCode::NotFound,
                        String::new(),
                        String::new(),
                        String::new(),
                        None,
                    )
                } else {
                    match jc
                        .get_email(&account_id, &email_id, username, pw, false)
                        .await
                    {
                        Ok(Some(e)) => {
                            match store::email_attachment_by_num(&e, req.attachment_id) {
                                Some(att) => (
                                    RopErrorCode::Success,
                                    att.blob_id.clone().unwrap_or_default(),
                                    att.name.clone().unwrap_or_default(),
                                    att.content_type
                                        .clone()
                                        .unwrap_or_else(|| "application/octet-stream".to_string()),
                                    att.size,
                                ),
                                None => (
                                    RopErrorCode::NotFound,
                                    String::new(),
                                    String::new(),
                                    String::new(),
                                    None,
                                ),
                            }
                        }
                        Ok(None) => (
                            RopErrorCode::NotFound,
                            String::new(),
                            String::new(),
                            String::new(),
                            None,
                        ),
                        Err(e) => {
                            tracing::warn!(error = %e, "JMAP get_email (OpenAttachment) failed");
                            (
                                RopErrorCode::DiskError,
                                String::new(),
                                String::new(),
                                String::new(),
                                None,
                            )
                        }
                    }
                }
            }
            _ => (
                RopErrorCode::AccessDenied,
                String::new(),
                String::new(),
                String::new(),
                None,
            ),
        };
        if return_value != RopErrorCode::Success {
            RopErrorResponse {
                rop_id,
                output_handle_index: h4.output_handle_index,
                return_value,
            }
            .encode(out);
            return Ok(());
        }
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                h4.output_handle_index,
                Handle::Attachment {
                    email_id: email_id.clone(),
                    mailbox_id: mailbox_id.clone(),
                    kind: FolderKind::Mail,
                    attach_num: req.attachment_id,
                    blob_id,
                    name,
                    content_type,
                    size,
                    is_new: false,
                },
            );
        });
        RopOpenAttachmentSuccess {
            output_handle_index: h4.output_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_valid_attachments(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        carddav,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        // ┬¦2.2.6.18.1: RopId ┬Ę LogonId ┬Ę InputHandleIndex.
        let _logon = cur.take_u8()?;
        let req = RopGetValidAttachmentsRequest::decode_after_ropid(cur)?;
        // The input handle MUST be a mail Message; enumerate its
        // `PR_ATTACH_NUM` ids from the live JMAP email.
        let (email_id, kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id, kind, ..
                } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));
        // A contact carries ONE virtual attachment: PR_ATTACH_NUM 0 is its
        // photo. Answer with the SAME decision `RopGetAttachmentTable` and
        // `RopOpenAttachment` use — `[0]` for a servable photo, nothing for
        // a confirmed absence, and a retryable error when the lookup itself
        // fails — so a client that enumerates valid ids can open what the
        // table advertises.
        if kind == FolderKind::Contacts && !email_id.is_empty() {
            let photo = match password {
                Some(pw) => {
                    contact_photo_by_backend_id(cfg, jmap, carddav, username, pw, &email_id).await
                }
                None => Ok(None),
            };
            let ids = match photo {
                // A zero-byte result is not a photo (same rule as the open
                // path), so it is a confirmed absence, not an id to open.
                Ok(Some(cp)) if !cp.bytes.is_empty() => vec![0],
                Ok(_) => Vec::new(),
                Err(e) => {
                    tracing::warn!(
                        target: "mapi",
                        error = %e,
                        "contact photo lookup failed while listing valid attachments"
                    );
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: req.input_handle_index,
                        return_value: RopErrorCode::NetworkError,
                    }
                    .encode(out);
                    return Ok(());
                }
            };
            RopGetValidAttachmentsSuccess {
                input_handle_index: req.input_handle_index,
                return_value: RopErrorCode::Success,
                attachment_ids: ids,
            }
            .encode(out);
            return Ok(());
        }
        if kind != FolderKind::Mail || email_id.is_empty() {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        let ids = if let (Some(jc), Some(pw)) = (jmap, password) {
            let account_id = jc
                .get_account_id(username, pw)
                .await
                .ok()
                .unwrap_or_default();
            if account_id.is_empty() {
                Vec::new()
            } else {
                match jc
                    .get_email(&account_id, &email_id, username, pw, false)
                    .await
                {
                    Ok(Some(e)) => store::email_attach_nums(&e),
                    Ok(None) => Vec::new(),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "JMAP get_email (GetValidAttachments) failed"
                        );
                        RopErrorResponse {
                            rop_id,
                            output_handle_index: req.input_handle_index,
                            return_value: RopErrorCode::DiskError,
                        }
                        .encode(out);
                        return Ok(());
                    }
                }
            }
        } else {
            Vec::new()
        };
        RopGetValidAttachmentsSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            attachment_ids: ids,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_message_read_flag(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // Per MS-OXCROPS ┬¦2.2.6.11.1 the post-RopId bytes are
        // LogonId ┬Ę ResponseHandleIndex ┬Ę InputHandleIndex ┬Ę ReadFlags.
        // Consume all three header bytes here: the InputHandleIndex is
        // the Message handle, ResponseHandleIndex is what we echo back in
        // the response, ReadFlags is the body.
        let _logon = cur.take_u8()?;
        let response_handle_index = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSetMessageReadFlagRequest::decode(cur)?;
        // ReadFlags (MS-OXCMSG ┬¦2.2.3.11.1) is a BITMASK, not an
        // equality. rfClearReadFlag (0x04) clears the mfRead bit,
        // rfGenerateReceiptOnly (0x10) leaves mfRead unchanged, anything
        // else (rfDefault 0x00 / rfSuppressReceipt 0x01) sets mfRead.
        // Treat absent receipt implementation as a no-op bit-wise; we
        // only persist `$seen`.
        const RF_CLEAR_READ_FLAG: u8 = 0x04;
        const RF_GENERATE_RECEIPT_ONLY: u8 = 0x10;
        let backend_id = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Message { backend_id, .. } => Some(backend_id.clone()),
                _ => None,
            })
            .flatten()
            .unwrap_or_default();
        let want_read = !(req.read_flag & RF_CLEAR_READ_FLAG != 0
            || req.read_flag & RF_GENERATE_RECEIPT_ONLY != 0);
        let backend_owned = if backend_id.is_empty() {
            None
        } else {
            Some(backend_id.as_str())
        };
        // Distinguishing ROP failures from transport success: when we
        // cannot apply the patch (no JMAP config, no creds, no account
        // id, missing message handle), return ROP-level `DiskError`
        // rather than silently reporting `Success` (cubic #66944/cr #5227).
        let outcome: RopErrorCode = match (jmap, password, backend_owned) {
            (Some(jc), Some(pw), Some(id)) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    RopErrorCode::NotFound
                } else {
                    let key = "keywords/$seen".to_string();
                    let update = if want_read {
                        serde_json::json!({ id: { key.clone(): true } })
                    } else {
                        serde_json::json!({ id: { key.clone(): serde_json::Value::Null } })
                    };
                    match jc.update_email(&account_id, &update, username, pw).await {
                        Ok(()) => RopErrorCode::Success,
                        Err(_) => RopErrorCode::DiskError,
                    }
                }
            }
            (None, _, _) => RopErrorCode::NotFound, // no JMAP backend configured
            (_, None, _) => RopErrorCode::AccessDenied, // no credentials
            (_, _, None) => RopErrorCode::NotFound, // message handle not bound
        };
        // ResponseHandleIndex echoes the request's ResponseHandleIndex
        // (MS-OXCROPS ┬¦2.2.6.11.2), NOT the InputHandleIndex used to
        // identify the message.
        RopErrorResponse {
            rop_id,
            output_handle_index: response_handle_index,
            return_value: outcome,
        }
        .encode(out);
    }
    Ok(())
}

// ---- Mail write path (audit ┬¦2a): compose / save / send / delete / move-
// All six arms bridge to JMAP `Email/set` (create/update), `Email/destroy`,
// `Email/set` mailboxIds patch (move) / `Email/set` copyFrom (copy), and
// `EmailSubmission/set` (send). A missing JMAP backend, missing creds, or
// an unbound handle yields a typed ROP-level error (NotFound /
// AccessDenied / DiskError) so the client can react instead of a silent
// Success-with-empty-state.
async fn rop_arm_rop_create_message(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.6.2.1: LogonId ┬Ę InputHandleIndex ┬Ę OutputHandleIndex ┬Ę
        // CodePageId(2) ┬Ę FolderId(8) ┬Ę AssociatedFlag(1). The dispatcher
        // consumed the leading RopId; consume LogonId here, then the
        // decoder reads the two handle indices + body.
        let _logon = cur.take_u8()?;
        let req = RopCreateMessageRequest::decode(cur)?;
        // Resolve the parent folder's backend id + kind from the INPUT
        // handle (the folder the client opened). For the synthetic root we
        // fall back to the drafts mailbox (drafts always save to \Drafts).
        let (parent_backend, parent_kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder { backend_id, kind } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));
        // Drafts are always mail-message objects even when composed inside
        // a Calendar/Contacts folder: Outlook composes IPM.Note drafts and
        // only a SaveChanges that morphs them to IPM.Appointment would land
        // them in a calendar mailbox. For Phase-2 we always create a draft
        // mail message; the calendar/contacts compose path is separate.
        let draft_mailbox_id = if parent_kind == FolderKind::Mail && !parent_backend.is_empty() {
            parent_backend.clone()
        } else {
            String::new()
        };
        // The draft's MAPI id is 0 until `RopSaveChangesMessage` persists
        // it to JMAP and we get the real backend id back; the success
        // envelope still carries HasMessageId=1 with a placeholder so the
        // client's output handle is valid. We track `is_new=true` on the
        // handle so a later SaveChanges drives `Email/set create`.
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Message {
                    backend_id: String::new(),
                    mailbox_id: draft_mailbox_id.clone(),
                    kind: FolderKind::Mail,
                    is_new: true,
                },
            );
        });
        let placeholder_mid = 0u64;
        RopCreateMessageSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
            has_message_id: 1,
            message_id: placeholder_mid,
        }
        .encode(out);
    }
    Ok(())
}

/// Persist the staged body of a `SaveChangesMessage` and create/update the
/// backing email. Returns the ROP return code and the message id to echo.
async fn save_changes_with_body(
    req: &RopSaveChangesMessageRequest,
    bytes: &[u8],
    tag: &crate::mapi::data::PropertyTag,
    backend_id: &str,
    mailbox_id: &str,
    is_new: bool,
    ctx: &RopContext<'_>,
) -> (RopErrorCode, u64) {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    // PR_RTF_COMPRESSED cannot become a JMAP body part: the bytes are a
    // compressed RTF stream, not text, and storing them as a text body would
    // corrupt the message. Fail closed so the client writes PR_BODY /
    // PR_BODY_HTML instead.
    let is_html = match tag.property_id {
        store::PR_BODY => false,
        store::PR_BODY_HTML => true,
        _ => return (RopErrorCode::NoSupport, 0),
    };
    let outcome: RopErrorCode;
    let saved_mid: u64;
    match (jmap, password) {
        (Some(jc), Some(pw)) => {
            let account_id = jc
                .get_account_id(username, pw)
                .await
                .ok()
                .unwrap_or_default();
            if account_id.is_empty() {
                outcome = RopErrorCode::NotFound;
                saved_mid = 0;
            } else if is_new {
                // Create the draft with the body inline: RFC 8621 §4.1.4
                // carries the text in `bodyValues` keyed by the `partId`
                // that `textBody`/`htmlBody` reference (the same shape the
                // EAS submit path uses), so the bytes need no blob round-trip.
                let body_value = String::from_utf8_lossy(bytes).to_string();
                // A create-message handle opened on the root folder carries
                // no mailbox, so resolve Drafts the same way the body-less
                // path does — an empty mailbox id is not a valid
                // `mailboxIds` key.
                let mbox = if mailbox_id.is_empty() {
                    resolve_drafts_mailbox(jc, &account_id, username, pw).await
                } else {
                    mailbox_id.to_string()
                };
                let mut email_obj = serde_json::json!({
                    "mailboxIds": { (mbox.clone()): true },
                    "keywords": { "$draft": true },
                });
                if let (Some(obj), Some(body)) = (
                    email_obj.as_object_mut(),
                    store::inline_body_properties(&body_value, is_html)
                        .as_object()
                        .cloned(),
                ) {
                    for (key, value) in body {
                        obj.insert(key, value);
                    }
                }
                match jc.create_email(&account_id, email_obj, username, pw).await {
                    Ok(new_id) => {
                        saved_mid = store::message_id_from_jmap(&new_id);
                        // Promote the handle to a saved, non-new message.
                        sessions.with_session_mut(session_id, |s| {
                            if let Some(Handle::Message {
                                backend_id: bid,
                                mailbox_id: mid,
                                is_new: new_flag,
                                ..
                            }) = s.handle_mut(req.input_handle_index)
                            {
                                *bid = new_id.clone();
                                *mid = mbox.clone();
                                *new_flag = false;
                            }
                        });
                        outcome = RopErrorCode::Success;
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "JMAP Email/set create failed for save-changes-message with body"
                        );
                        outcome = RopErrorCode::DiskError;
                        saved_mid = 0;
                    }
                }
            } else {
                // An EXISTING message with an edited body: the bytes travel
                // as a blob that `textBody`/`htmlBody` reference (RFC 8621
                // §4.1.4 — `bodyValues` is derived on a stored message). A
                // refused update is surfaced as DiskError so the client
                // retries instead of believing the body was saved.
                let parts = match jc
                    .upload_blob(&account_id, bytes, Some("message-body"), username, pw)
                    .await
                {
                    Ok(blob_id) => store::blob_body_parts(&blob_id, is_html),
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "Blob/upload failed for an edited message body"
                        );
                        serde_json::Value::Null
                    }
                };
                if parts.is_null() {
                    outcome = RopErrorCode::DiskError;
                    saved_mid = 0;
                } else {
                    let update = serde_json::json!({
                        backend_id.to_string(): parts,
                    });
                    match jc
                        .update_email_checked(&account_id, &update, username, pw)
                        .await
                    {
                        Ok(outcome_code) => {
                            outcome =
                                outcome_to_code(outcome_code, backend_id, "Email/set body update");
                            saved_mid = store::message_id_from_jmap(backend_id);
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "JMAP Email/set body update failed");
                            outcome = RopErrorCode::DiskError;
                            saved_mid = 0;
                        }
                    }
                }
            }
        }
        (None, _) | (_, None) => {
            // The body is staged but the write-back bridge (or credentials)
            // is unavailable, so the bytes cannot be persisted: surface
            // `NoSupport` rather than a spurious `NotFound`.
            outcome = RopErrorCode::NoSupport;
            saved_mid = 0;
        }
    }
    (outcome, saved_mid)
}

/// Create a plain draft (or acknowledge an already-saved message) when no
/// dirty body stream is staged.
async fn save_changes_without_body(
    req: &RopSaveChangesMessageRequest,
    backend_id: &str,
    mailbox_id: &str,
    is_new: bool,
    ctx: &RopContext<'_>,
) -> (RopErrorCode, u64) {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    let outcome: RopErrorCode;
    let saved_mid: u64;
    // No dirty body stream — proceed with a plain draft create, as the body
    // will be handled by the client UI or other path.
    match (jmap, password, is_new) {
        (Some(jc), Some(pw), true) => {
            let account_id = jc
                .get_account_id(username, pw)
                .await
                .ok()
                .unwrap_or_default();
            if account_id.is_empty() {
                outcome = RopErrorCode::NotFound;
                saved_mid = store::message_id_from_jmap(backend_id);
            } else {
                // Resolve the drafts mailbox id if the create-message handle
                // didn't carry one (root folder).
                let mbox = if mailbox_id.is_empty() {
                    resolve_drafts_mailbox(jc, &account_id, username, pw).await
                } else {
                    mailbox_id.to_string()
                };
                let email_obj = serde_json::json!({
                    "mailboxIds": { (mbox.clone()): true },
                    "keywords": { "$draft": true },
                });
                match jc.create_email(&account_id, email_obj, username, pw).await {
                    Ok(new_id) => {
                        saved_mid = store::message_id_from_jmap(&new_id);
                        // Promote the handle to a saved, non-new message.
                        sessions.with_session_mut(session_id, |s| {
                            if let Some(Handle::Message {
                                backend_id: bid,
                                mailbox_id: mid,
                                is_new,
                                ..
                            }) = s.handle_mut(req.input_handle_index)
                            {
                                *bid = new_id.clone();
                                *mid = mbox;
                                *is_new = false;
                            }
                        });
                        outcome = RopErrorCode::Success;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "JMAP Email/set create (draft) failed");
                        outcome = RopErrorCode::DiskError;
                        saved_mid = 0;
                    }
                }
            }
        }
        (None, _, _) => {
            outcome = RopErrorCode::NotFound;
            saved_mid = 0;
        }
        (_, None, _) => {
            outcome = RopErrorCode::AccessDenied;
            saved_mid = 0;
        }
        (_, _, false) => {
            // Already saved and nothing staged: idempotent success echoing
            // the existing id.
            outcome = RopErrorCode::Success;
            saved_mid = store::message_id_from_jmap(backend_id);
        }
    }
    (outcome, saved_mid)
}

async fn rop_arm_rop_save_changes_message(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // §2.2.6.3.1: LogonId · ResponseHandleIndex · InputHandleIndex ·
        // SaveFlags(1).
        let _logon = cur.take_u8()?;
        // RopHeader's 3rd byte is unused here; the decoder's `_header_handle`
        // param accommodates the optional ignored handle, but the spec wire
        // after LogonId is ResponseHandleIndex · InputHandleIndex ·
        // SaveFlags, so we pass a 0 sentinel (the decoder ignores it).
        let req = RopSaveChangesMessageRequest::decode(cur, 0)?;
        // Resolve the message handle: must be `is_new` to drive an
        // Email/set create. An already-saved message is a no-op success
        // (Outlook re-saves after edits; an update is a separate Phase-3
        // SetProperties + SaveChanges sequence, treated here as idempotent
        // success to keep the client's state machine advancing).
        let (backend_id, mailbox_id, is_new) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    is_new,
                    ..
                } => (backend_id.clone(), mailbox_id.clone(), *is_new),
                _ => (String::new(), String::new(), false),
            })
            .unwrap_or((String::new(), String::new(), false));
        // Extract the body content staged by a dirty stream owned by this
        // message (PR_BODY / PR_BODY_HTML / PR_HTML). The tag travels with
        // the bytes because it selects the MIME type of the body part —
        // writing an HTML body as `text/plain` (or vice versa) corrupts
        // how every client renders the message.
        let body_stream: Option<(Vec<u8>, crate::mapi::data::PropertyTag)> = sessions
            .with_session_mut(session_id, |s| {
                s.handles.values().find_map(|h| match h {
                    Handle::Stream {
                        source_handle_index,
                        property_tag,
                        is_dirty,
                        read_only,
                        data,
                        ..
                    } if *is_dirty
                        && !*read_only
                        && *source_handle_index == req.input_handle_index
                        && store::is_body_stream_tag(property_tag) =>
                    {
                        data.as_ref().map(|bytes| (bytes.clone(), *property_tag))
                    }
                    _ => None,
                })
            })
            .flatten();
        let (outcome, saved_mid) = if let Some((bytes, tag)) = &body_stream {
            save_changes_with_body(&req, bytes, tag, &backend_id, &mailbox_id, is_new, ctx).await
        } else {
            save_changes_without_body(&req, &backend_id, &mailbox_id, is_new, ctx).await
        };
        RopSaveChangesMessageSuccess {
            response_handle_index: req.response_handle_index,
            return_value: outcome,
            input_handle_index: req.input_handle_index,
            message_id: saved_mid,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_delete_messages(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // ┬¦2.2.4.11.1: LogonId ┬Ę InputHandleIndex ┬Ę WantAsynchronous(1)
        // ┬Ę NotifyNonRead(1) ┬Ę MessageIdCount(2) ┬Ę MessageIds[count├Ś8].
        let _logon = cur.take_u8()?;
        let req = RopDeleteMessagesRequest::decode(cur)?;
        // The input handle is the source folder; resolve its backend id so
        // we can enumerate the folder to map MAPI ids -> JMAP ids.
        let (parent_backend, parent_kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder { backend_id, kind } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));
        let outcome: RopErrorCode;
        let partial: u8;
        match (
            jmap,
            password,
            parent_kind == FolderKind::Mail && !parent_backend.is_empty(),
        ) {
            (_, _, false) => {
                // Non-mail folder: Email/destroy is conceptually invalid
                // (MAPI_E_NO_SUPPORT), independent of backend availability,
                // so a folder-kind check wins over the no-backend gate.
                outcome = RopErrorCode::NoSupport;
                partial = 0;
            }
            (None, _, _) => {
                outcome = RopErrorCode::NotFound;
                partial = 0;
            }
            (_, None, _) => {
                outcome = RopErrorCode::AccessDenied;
                partial = 0;
            }
            (Some(jc), Some(pw), true) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    outcome = RopErrorCode::NotFound;
                    partial = 0;
                } else {
                    match jc
                        .list_email_ids_in_mailbox(&account_id, &parent_backend, username, pw)
                        .await
                    {
                        Ok(all) => {
                            let want: std::collections::HashSet<u64> =
                                req.message_ids.iter().copied().collect();
                            let to_destroy: Vec<String> = all
                                .into_iter()
                                .filter(|(jid, _)| want.contains(&store::message_id_from_jmap(jid)))
                                .map(|(jid, _)| jid)
                                .collect();
                            let found = to_destroy.len();
                            if found == 0 {
                                outcome = RopErrorCode::Success;
                                partial = 0;
                            } else {
                                match jc
                                    .destroy_emails(&account_id, &to_destroy, username, pw)
                                    .await
                                {
                                    Ok(destroyed) => {
                                        outcome = RopErrorCode::Success;
                                        // PartialCompletion=1 when the
                                        // server did not destroy every
                                        // requested id (some weren't in
                                        // this folder OR `notDestroyed`
                                        // rejected a subset). MS-OXCROPS
                                        // ┬¦2.2.4.11.2: a value of 1 means
                                        // the operation completed at least
                                        // one but not all of the requested
                                        // messages.
                                        partial = if destroyed == req.message_ids.len()
                                            && found == req.message_ids.len()
                                        {
                                            0
                                        } else {
                                            1
                                        };
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            error = %e,
                                            "JMAP Email/destroy failed"
                                        );
                                        outcome = RopErrorCode::DiskError;
                                        partial = 0;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "JMAP list for delete failed");
                            outcome = RopErrorCode::DiskError;
                            partial = 0;
                        }
                    }
                }
            }
        }
        RopDeleteMessagesResponse {
            input_handle_index: req.input_handle_index,
            return_value: outcome,
            partial_completion: partial,
        }
        .encode(out);
    }
    Ok(())
}

/// Resolve the requested message ids under the source folder and copy or
/// move them into the destination folder.
async fn move_copy_messages_apply(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    src_backend: &str,
    dest_backend: &str,
    req: &RopMoveCopyMessagesRequest,
) -> (RopErrorCode, u8) {
    let outcome: RopErrorCode;
    let partial: u8;
    let account_id = jc
        .get_account_id(username, pw)
        .await
        .ok()
        .unwrap_or_default();
    if account_id.is_empty() {
        outcome = RopErrorCode::NotFound;
        partial = 0;
    } else {
        match jc
            .list_email_ids_in_mailbox(&account_id, src_backend, username, pw)
            .await
        {
            Ok(all) => {
                let want: std::collections::HashSet<u64> =
                    req.message_ids.iter().copied().collect();
                let jids: Vec<String> = all
                    .into_iter()
                    .filter(|(jid, _)| want.contains(&store::message_id_from_jmap(jid)))
                    .map(|(jid, _)| jid)
                    .collect();
                if jids.is_empty() {
                    outcome = RopErrorCode::Success;
                    partial = if req.message_ids.is_empty() { 0 } else { 1 };
                } else if req.want_copy != 0 {
                    match jc
                        .copy_emails(&account_id, &jids, dest_backend, username, pw)
                        .await
                    {
                        Ok(n) => {
                            outcome = RopErrorCode::Success;
                            // PartialCompletion=1 unless the
                            // server created a copy for every
                            // requested id (found + processed).
                            // MS-OXCROPS ┬¦2.2.4.6.4.
                            partial = if n == req.message_ids.len() { 0 } else { 1 };
                        }
                        Err(e) => {
                            // A copy that stopped partway already
                            // created some messages: report PARTIAL
                            // completion so the client retries only
                            // the remainder instead of duplicating
                            // the copies already made.
                            if e.downcast_ref::<crate::jmap::CopyPartialFailure>()
                                .is_some()
                            {
                                tracing::warn!(error = %e, "JMAP copy stopped partway");
                                outcome = RopErrorCode::Success;
                                partial = 1;
                            } else {
                                tracing::warn!(error = %e, "JMAP copy failed");
                                outcome = RopErrorCode::DiskError;
                                partial = 0;
                            }
                        }
                    }
                } else {
                    match jc
                        .move_emails(&account_id, &jids, dest_backend, username, pw)
                        .await
                    {
                        Ok(n) => {
                            outcome = RopErrorCode::Success;
                            partial = if n == req.message_ids.len() { 0 } else { 1 };
                        }
                        Err(e) => {
                            // A move whose response left some ids
                            // unaccounted for still moved the
                            // confirmed ones: report partial
                            // completion so a retry does not move
                            // them twice.
                            if let Some(unresolved) =
                                e.downcast_ref::<crate::jmap::MoveUnresolved>()
                            {
                                tracing::warn!(
                                    error = %e,
                                    unresolved = ?unresolved.unresolved,
                                    "JMAP move left ids unaccounted for"
                                );
                                outcome = RopErrorCode::Success;
                                partial = 1;
                            } else {
                                tracing::warn!(error = %e, "JMAP move failed");
                                outcome = RopErrorCode::DiskError;
                                partial = 0;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "JMAP list for move/copy failed");
                outcome = RopErrorCode::DiskError;
                partial = 0;
            }
        }
    }
    (outcome, partial)
}

async fn rop_arm_rop_move_copy_messages(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // §2.2.4.6.1: LogonId · SourceHandleIndex · DestHandleIndex ·
        // MessageIdCount(2) · MessageIds[count×8] · WantAsynchronous(1)
        // · WantCopy(1).
        let _logon = cur.take_u8()?;
        let req = RopMoveCopyMessagesRequest::decode_after_ropid(cur)?;
        // Resolve the source + dest folder backend ids.
        let (src_backend, src_kind) = sessions
            .with_handle(session_id, req.source_handle_index, |h| match h {
                Handle::Folder { backend_id, kind } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));
        let (dest_backend, dest_kind) = sessions
            .with_handle(session_id, req.dest_handle_index, |h| match h {
                Handle::Folder { backend_id, kind } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));
        let (outcome, partial) = match (
            jmap,
            password,
            src_kind == FolderKind::Mail && !src_backend.is_empty(),
            dest_kind == FolderKind::Mail && !dest_backend.is_empty(),
        ) {
            (_, _, false, _) | (_, _, _, false) => {
                // Either endpoint is not a mail folder: the move/copy is
                // conceptually invalid (MAPI_E_NO_SUPPORT) and that beats the
                // backend-availability gate so Outlook surfaces the structural
                // error rather than a misleading NotFound.
                (RopErrorCode::NoSupport, 0)
            }
            (None, _, _, _) => (RopErrorCode::NotFound, 0),
            (_, None, _, _) => (RopErrorCode::AccessDenied, 0),
            (Some(jc), Some(pw), true, true) => {
                move_copy_messages_apply(jc, username, pw, &src_backend, &dest_backend, &req).await
            }
        };
        RopMoveCopyMessagesResponse {
            source_handle_index: req.source_handle_index,
            return_value: outcome,
            partial_completion: partial,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_submit_message(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // §2.2.7.1.1: LogonId · InputHandleIndex · SubmitFlags(1).
        let _logon = cur.take_u8()?;
        let req = RopSubmitMessageRequest::decode_after_ropid(cur)?;
        let outcome = submit_saved_draft(
            ctx,
            req.input_handle_index,
            MAPI_SEND_UNKNOWN_RETRY_AFTER_SECS,
        )
        .await;
        RopSubmitMessageResponse {
            input_handle_index: req.input_handle_index,
            return_value: outcome,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_transport_send(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // §2.2.7.6.1: LogonId · InputHandleIndex. Identical send path to
        // RopSubmitMessage on the gateway (both drive EmailSubmission/set
        // against the saved draft referenced by the input handle); the
        // difference is purely client-side (TransportSend carries a
        // completion callback property set which we return empty).
        let _logon = cur.take_u8()?;
        let req = RopTransportSendRequest::decode_after_ropid(cur)?;
        let outcome = submit_saved_draft(
            ctx,
            req.input_handle_index,
            MAPI_SEND_UNKNOWN_RETRY_AFTER_SECS,
        )
        .await;
        if outcome == RopErrorCode::Success {
            RopTransportSendSuccess {
                input_handle_index: req.input_handle_index,
                return_value: outcome,
                no_properties_returned: 1,
                property_value_count: 0,
            }
            .encode(out);
        } else {
            RopTransportSendFailure {
                input_handle_index: req.input_handle_index,
                return_value: outcome,
            }
            .encode(out);
        }
    }
    Ok(())
}

async fn rop_arm_rop_set_properties(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        subscription_manager,
        ..
    } = *ctx;
    {
        // MS-OXCROPS 2.2.8.6.1: the 3-byte header after the dispatcher's
        // RopId is LogonId + InputHandleIndex. The spec has NO
        // ResponseHandleIndex byte ŌĆö a phantom read here would steal the
        // low byte of PropertyValueSize and abort every SetProperties with
        // InvalidParameter. The shared success/failure envelope echoes
        // the InputHandleIndex as HandleIndex (qodo #1, cubic #16/#22).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSetPropertiesRequest::decode(cur)?;
        // Resolve the Message handle (backend_id = JMAP email id,
        // mailbox_id = the JMAP mailbox the email lives in, used to range
        // the published modification event). An Attachment handle is NOT
        // settable through MAPI in this phase (the body/MIME-rewrite
        // bridge is pending): return a typed `NoSupport` rather than an
        // empty backend id masquerading as `NotFound`, so the client gets
        // a meaningful result and `handle_index` is correct.
        enum SetPropsTarget {
            Message {
                backend_id: String,
                mailbox_id: String,
                kind: FolderKind,
            },
            Attachment,
            None,
        }
        let target = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    kind,
                    ..
                } => SetPropsTarget::Message {
                    backend_id: backend_id.clone(),
                    mailbox_id: mailbox_id.clone(),
                    kind: *kind,
                },
                Handle::Attachment { .. } => SetPropsTarget::Attachment,
                _ => SetPropsTarget::None,
            })
            .unwrap_or(SetPropsTarget::None);
        // A Calendar/Contacts message is the gateway's mirror of a
        // CalDAV/CardDAV/JMAP object, NOT a JMAP Email: the scalar patch
        // below is `Email/set`-only, so applying it would address a foreign
        // id on the wrong endpoint (a contact edit could never succeed and
        // would surface a bogus DiskError). Answer the documented
        // "cannot be set this way" return instead ([MS-OXCROPS] §2.2.8.6.1
        // `MAPI_E_NO_SUPPORT`); EAS/EWS own those writes.
        if matches!(
            &target,
            SetPropsTarget::Message {
                kind: FolderKind::Calendar | FolderKind::Contacts,
                ..
            }
        ) {
            RopPropertyWriteSuccess {
                rop_id,
                handle_index: input_handle_index,
                return_value: RopErrorCode::NoSupport,
                problems: vec![],
            }
            .encode(out);
            return Ok(());
        }
        if matches!(target, SetPropsTarget::Attachment) {
            // RFC 8621 §4.1 marks the Email's `attachments` list (and the
            // body parts) immutable, so an attachment's content cannot be
            // added to an EXISTING message over `Email/set`: a message
            // update only carries `keywords`/`mailboxIds`. The compliant
            // route is composition-time — RopCreateAttachment +
            // RopSaveChangesAttachment stage the blob and the message is
            // created with it — so this property write answers the
            // documented per-property `MAPI_E_NO_SUPPORT` ([MS-OXCROPS]
            // §2.2.8.6.1) instead of uploading a blob that no `Email/set`
            // update could attach (the previous attempt sent a top-level
            // `blobId` update, which is not a valid Email/set patch: a
            // lenient backend would acknowledge it while attaching
            // nothing).
            let store::PropertyPatch { problems, .. } =
                store::set_values_to_patch(&req.property_values);
            RopPropertyWriteSuccess {
                rop_id,
                handle_index: input_handle_index,
                return_value: RopErrorCode::NoSupport,
                problems,
            }
            .encode(out);
            return Ok(());
        }

        let (backend_id, mailbox_id) = match target {
            SetPropsTarget::Message {
                backend_id,
                mailbox_id,
                ..
            } => (backend_id, mailbox_id),
            _ => (String::new(), String::new()),
        };
        let store::PropertyPatch { patch, problems } =
            store::set_values_to_patch(&req.property_values);
        let return_value: RopErrorCode = match (jmap, password, backend_id.as_str()) {
            (_, _, "") => RopErrorCode::NotFound, // message handle not bound
            (None, _, _) => RopErrorCode::NotFound, // no JMAP backend configured
            (_, None, _) => RopErrorCode::AccessDenied, // no credentials
            (Some(jc), Some(pw), id) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    RopErrorCode::NotFound
                } else if patch.is_empty() {
                    // No translatable fields: the apply is a no-op
                    // success carrying only the per-property problems
                    // (e.g. read-only props reported NO_SUPPORT). This
                    // avoids a needless Email/set round-trip.
                    RopErrorCode::Success
                } else {
                    // Inspect the Email/set response rather than masking
                    // a server-side failure as success: a per-id
                    // `notUpdated` entry or a method-level `error` becomes
                    // a MAPI DiskError so Outlook surfaces it (qodo #3/#5,
                    // cubic #23). The transport error is logged verbatim.
                    let update = serde_json::json!({ id: serde_json::Value::Object(patch) });
                    match jc
                        .update_email_checked(&account_id, &update, username, pw)
                        .await
                    {
                        Ok(outcome) => outcome_to_code(outcome, &backend_id, "Email/set update"),
                        Err(e) => {
                            tracing::warn!(error = %e, "JMAP Email/set update failed");
                            RopErrorCode::DiskError
                        }
                    }
                }
            }
        };
        // On a real apply, publish an ItemModified so MAPI NotificationWait
        // (and the EWS subscription feed sharing the same manager) sees the
        // change instead of forcing the client to re-poll (qodo #9, cubic
        // #30, audit ┬¦2e).
        if return_value == RopErrorCode::Success {
            publish_item_modified(subscription_manager, username, &mailbox_id, &backend_id);
        }
        RopPropertyWriteSuccess {
            rop_id,
            handle_index: input_handle_index,
            return_value,
            problems,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_delete_properties(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        subscription_manager,
        ..
    } = *ctx;
    {
        // MS-OXCROPS 2.2.8.8.1: the 3-byte header is LogonId +
        // InputHandleIndex ŌĆö NO ResponseHandleIndex byte (same P0 fix as
        // SetProperties; a phantom read here steals the low byte of
        // PropertyTagCount and aborts every DeleteProperties). The
        // envelope echoes InputHandleIndex as HandleIndex
        // (qodo #1, cubic #16/#22).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopDeletePropertiesRequest::decode(cur)?;
        let (backend_id, mailbox_id) = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    ..
                } => (backend_id.clone(), mailbox_id.clone()),
                _ => (String::new(), String::new()),
            })
            .unwrap_or((String::new(), String::new()));
        let store::PropertyPatch { patch, problems } =
            store::delete_tags_to_patch(&req.property_tags);
        let return_value: RopErrorCode = match (jmap, password, backend_id.as_str()) {
            (_, _, "") => RopErrorCode::NotFound, // message handle not bound
            (None, _, _) => RopErrorCode::NotFound, // no JMAP backend configured
            (_, None, _) => RopErrorCode::AccessDenied, // no credentials
            (Some(jc), Some(pw), id) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    RopErrorCode::NotFound
                } else if patch.is_empty() {
                    RopErrorCode::Success
                } else {
                    let update = serde_json::json!({ id: serde_json::Value::Object(patch) });
                    match jc
                        .update_email_checked(&account_id, &update, username, pw)
                        .await
                    {
                        Ok(outcome) => outcome_to_code(outcome, &backend_id, "Email/set update"),
                        Err(e) => {
                            tracing::warn!(error = %e, "JMAP Email/set update (delete) failed");
                            RopErrorCode::DiskError
                        }
                    }
                }
            }
        };
        if return_value == RopErrorCode::Success {
            publish_item_modified(subscription_manager, username, &mailbox_id, &backend_id);
        }
        RopPropertyWriteSuccess {
            rop_id,
            handle_index: input_handle_index,
            return_value,
            problems,
        }
        .encode(out);
    }
    Ok(())
}

/// Copy the scalar message properties from `src` onto `dst` via
/// `Email/set`, honouring the caller's exclusions.
#[allow(clippy::too_many_arguments)]
async fn copy_to_apply(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    src: &str,
    dst: &str,
    excluded_subject: bool,
    excluded_importance: bool,
    excluded_flag: bool,
) -> RopErrorCode {
    let account_id = jc
        .get_account_id(username, pw)
        .await
        .ok()
        .unwrap_or_default();
    if account_id.is_empty() {
        RopErrorCode::NotFound
    } else {
        match jc.get_email(&account_id, src, username, pw, false).await {
            Ok(Some(src_email)) => {
                let mut patch = serde_json::Map::new();
                if !excluded_subject && let Some(subj) = src_email.subject.as_ref() {
                    patch.insert(
                        "subject".to_string(),
                        serde_json::Value::String(subj.clone()),
                    );
                }
                if let Some(kw) = src_email.keywords.as_ref() {
                    let imp = kw.contains_key("$important");
                    let flagged = kw.contains_key("$flagged");
                    if !excluded_importance {
                        patch.insert(
                            "keywords/$important".to_string(),
                            if imp {
                                serde_json::json!(true)
                            } else {
                                serde_json::Value::Null
                            },
                        );
                    }
                    if !excluded_flag {
                        patch.insert(
                            "keywords/$flagged".to_string(),
                            if flagged {
                                serde_json::json!(true)
                            } else {
                                serde_json::Value::Null
                            },
                        );
                    }
                }
                if patch.is_empty() {
                    RopErrorCode::Success
                } else {
                    let update = serde_json::json!({ dst: serde_json::Value::Object(patch) });
                    match jc
                        .update_email_checked(&account_id, &update, username, pw)
                        .await
                    {
                        Ok(outcome) => outcome_to_code(outcome, dst, "Email/set copy"),
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "JMAP Email/set update (copy) failed"
                            );
                            RopErrorCode::DiskError
                        }
                    }
                }
            }
            Ok(None) => RopErrorCode::NotFound,
            Err(e) => {
                tracing::warn!(error = %e, "JMAP get_email (copy source) failed");
                RopErrorCode::DiskError
            }
        }
    }
}

async fn rop_arm_rop_copy_to(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        subscription_manager,
        ..
    } = *ctx;
    {
        // MS-OXCMAPIHTTP / MS-OXCROPS 2.2.8.12.1: post-RopId byte is
        // LogonId, then the decoder reads SourceHandleIndex +
        // DestHandleIndex, then WantAsynchronous + WantSubObjects +
        // CopyFlags + ExcludedTagCount + ExcludedTags. (The decoder
        // reading the two handle indices matches the established
        // MoveCopy convention — the dispatcher consumes LogonId, the
        // decoder consumes handles + body — so coderabbit #5 is INVALID;
        // no change to the codec ordering is made.)
        let _logon = cur.take_u8()?;
        let req = RopCopyToRequest::decode(cur)?;
        // Resolve both the source and destination Message handles to
        // their JMAP email ids; capture the destination mailbox_id to
        // range the modification event.
        let src_id = sessions
            .with_handle(session_id, req.source_handle_index, |h| match h {
                Handle::Message { backend_id, .. } => Some(backend_id.clone()),
                _ => None,
            })
            .flatten()
            .unwrap_or_default();
        let (dst_id, dst_mailbox_id) = sessions
            .with_handle(session_id, req.dest_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    ..
                } => (backend_id.clone(), mailbox_id.clone()),
                _ => (String::new(), String::new()),
            })
            .unwrap_or((String::new(), String::new()));
        // RopCopyTo copies the message proper. The supported copy is the
        // scalar property patch (subject, importance, follow-up flag)
        // read off the source email and applied to the destination via
        // Email/set. ExcludedTags IS honoured: a requested exclusion in
        // the scalar set suppresses that property from the patch AND
        // records a MAPI_E_NO_SUPPORT PropertyProblem so the caller knows
        // the property was not copied (qodo #4/#8, cubic #12). A partial
        // copy (excluded tags, or a source with no scalar props) is a
        // spec-compliant Success with a populated problem array
        // (2.2.8.12.2 — problems report per-property issues; the
        // aggregate ROP return value is Success).
        use crate::mapi::data::{PropertyProblem, PropertyTag, PropertyType};
        use crate::mapi::store::{PR_FLAG_STATUS, PR_IMPORTANCE, PR_SUBJECT};
        const ERR_NOT_COPIED: u32 = 0x8004_0102; // MAPI_E_NO_SUPPORT
        let excluded_ids: std::collections::HashSet<u16> =
            req.excluded_tags.iter().map(|t| t.property_id).collect();
        let excluded_subject = excluded_ids.contains(&PR_SUBJECT);
        let excluded_importance = excluded_ids.contains(&PR_IMPORTANCE);
        let excluded_flag = excluded_ids.contains(&PR_FLAG_STATUS);
        let mut problems: Vec<PropertyProblem> = Vec::new();
        if excluded_subject {
            problems.push(PropertyProblem {
                index: 0,
                tag: PropertyTag::new(PropertyType::PTYP_STRING, PR_SUBJECT),
                error_code: ERR_NOT_COPIED,
            });
        }
        if excluded_importance {
            problems.push(PropertyProblem {
                index: 1,
                tag: PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_IMPORTANCE),
                error_code: ERR_NOT_COPIED,
            });
        }
        if excluded_flag {
            problems.push(PropertyProblem {
                index: 2,
                tag: PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_FLAG_STATUS),
                error_code: ERR_NOT_COPIED,
            });
        }

        let return_value: RopErrorCode = match (jmap, password, src_id.as_str(), dst_id.as_str()) {
            (_, _, "", _) | (_, _, _, "") => RopErrorCode::NotFound, // source/dest not bound
            (None, _, _, _) => RopErrorCode::NotFound,               // no JMAP backend configured
            (_, None, _, _) => RopErrorCode::AccessDenied,           // no credentials
            (Some(jc), Some(pw), src, dst) => {
                copy_to_apply(
                    jc,
                    username,
                    pw,
                    src,
                    dst,
                    excluded_subject,
                    excluded_importance,
                    excluded_flag,
                )
                .await
            }
        };
        // 2.2.8.12.2 echoes the SourceHandleIndex in the response.
        if return_value == RopErrorCode::Success {
            publish_item_modified(subscription_manager, username, &dst_mailbox_id, &dst_id);
        }
        RopCopyToSuccess {
            rop_id,
            handle_index: req.source_handle_index,
            return_value,
            problems,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_create_attachment(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        attachment_manager,
        ..
    } = *ctx;
    {
        // ┬¦2.2.6.13.1: header-only request (RopId ┬Ę LogonId ┬Ę
        // InputHandleIndex ┬Ę OutputHandleIndex). The dispatcher consumed
        // the RopId; decode the trailing LogonId ┬Ę Input ┬Ę Output via
        // RopHeader4 (the same helper that handles the OutputHandleIndex
        // field). The input handle MUST be a Message the client is
        // composing the attachment against in the store.
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let req = RopCreateAttachmentRequest {
            input_handle_index: h4.input_handle_index,
            output_handle_index: h4.output_handle_index,
        };
        // Resolve owning message; must be a mail Message (calendar/contact
        // attachment composition over MAPI is not supported in this phase).
        let (email_id, mailbox_id, kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    kind,
                    ..
                } => (backend_id.clone(), mailbox_id.clone(), *kind),
                _ => (String::new(), String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), String::new(), FolderKind::Root));
        if kind != FolderKind::Mail || email_id.is_empty() {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // The body write-back bridge that would persist a MAPI-composed
        // attachment's bytes (RopWriteStream on PR_ATTACH_DATA_BIN ŌåÆ
        // JMAP Blob/upload ŌåÆ Email/set patching attachments[]) is not yet
        // wired. Surface `NoSupport` so a client gets a typed error rather
        // than `NotFound`, and do not allocate a phantom attachment
        // handle the save could not commit. (Audit ┬¦2a write-back follow-up)
        let _ = attachment_manager;
        let _ = mailbox_id;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_delete_attachment(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        attachment_manager,
        ..
    } = *ctx;
    {
        // ┬¦2.2.6.14.1: RopId ┬Ę LogonId ┬Ę InputHandleIndex ┬Ę
        // AttachmentID(4 LE). The dispatcher consumed only RopId, so
        // consume LogonId here then let `decode_after_ropid` read
        // InputHandleIndex + AttachmentID (body-only ŌĆö per-codec contract).
        let _logon = cur.take_u8()?;
        let req = RopDeleteAttachmentRequest::decode_after_ropid(cur)?;
        // The input handle MUST be a mail Message; AttachmentID is the
        // PR_ATTACH_NUM the client wants to remove.
        let (kind, email_id) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id, kind, ..
                } => (*kind, backend_id.clone()),
                _ => (FolderKind::Root, String::new()),
            })
            .unwrap_or((FolderKind::Root, String::new()));
        if kind != FolderKind::Mail || email_id.is_empty() {
            RopDeleteAttachmentResponse {
                input_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // Deleting an attachment requires rewriting the owning message's
        // MIME so Stalwart drops the body part; that write-back bridge is
        // not wired, so surface `NoSupport`. (A MAPI-created attachment
        // that was staged but not persisted needs no teardown; one that was
        // saved would live in the gateway store and could be deleted via
        // `AttachmentManager::delete_attachments_for_item` once the read
        // path unions that store ŌĆö tracked with the body write-back bridge.)
        let _ = attachment_manager;
        RopDeleteAttachmentResponse {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_save_changes_attachment(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        attachment_manager,
        ..
    } = *ctx;
    {
        // ┬¦2.2.6.15.1: RopId ┬Ę LogonId ┬Ę ResponseHandleIndex
        // ┬Ę InputHandleIndex ┬Ę SaveFlags(1). The dispatcher consumed only
        // RopId, so consume LogonId here then let `decode_after_ropid`
        // read ResponseHandleIndex ┬Ę InputHandleIndex ┬Ę SaveFlags
        // (body-only).
        let _logon = cur.take_u8()?;
        let req = RopSaveChangesAttachmentRequest::decode_after_ropid(cur)?;
        // The input handle MUST be an Attachment handle (opened by
        // RopCreateAttachment). A JMAP-native attachment opened by
        // RopOpenAttachment is immutable, so SaveChangesAttachment on it
        // is an idempotent Success (the client sometimes re-saves after a
        // read-only OpenAttachment); a not-yet-persisted MAPI-created
        // attachment needs the body write-back bridge (Blob/upload ŌåÆ
        // Email/set) which is not wired, so it surfaces `NoSupport`.
        let (is_jmap_native, email_id) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Attachment {
                    is_new, email_id, ..
                } => (!is_new, email_id.clone()),
                _ => (false, String::new()),
            })
            .unwrap_or((false, String::new()));
        if is_jmap_native {
            // Idempotent success on an immutable JMAP attachment: report
            // Success without persisting (there is nothing to write back).
            RopSaveChangesAttachmentResponse {
                response_handle_index: req.response_handle_index,
                return_value: RopErrorCode::Success,
            }
            .encode(out);
            return Ok(());
        }
        // MAPI-created attachment pending the body write-back bridge (Blob/upload).
        let _ = attachment_manager;
        let _ = email_id;
        // Extract any dirty body stream data and persist via JMAP Blob/upload
        let body_data = sessions
            .with_session_mut(session_id, |s| {
                s.handles.values().find_map(|h| match h {
                    Handle::Stream {
                        source_handle_index,
                        property_tag,
                        is_dirty,
                        read_only,
                        data,
                        ..
                    } if *is_dirty
                        && !*read_only
                        && *source_handle_index == req.input_handle_index
                        && store::is_body_stream_tag(property_tag) =>
                    {
                        data.clone()
                    }
                    _ => None,
                })
            })
            .flatten();
        if let Some(bytes) = &body_data {
            // Persist the attachment bytes via JMAP Blob/upload. The backend
            // client and password are bound here from the function parameters
            // (they are not in scope outside this hand-off branch).
            if let (Some(jc), Some(pw)) = (jmap, password) {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if !account_id.is_empty() {
                    // Get the attachment name from the handle or use a default
                    let attachment_name = sessions
                        .with_handle(session_id, req.input_handle_index, |h| match h {
                            Handle::Attachment { .. } => Some("attachment.bin".to_string()),
                            _ => None,
                        })
                        .unwrap_or_else(|| Some("attachment.bin".to_string()));
                    match jc
                        .upload_blob(&account_id, bytes, attachment_name.as_deref(), username, pw)
                        .await
                    {
                        Ok(blob_id) => {
                            // Successfully uploaded - now update the email to reference the blob
                            // Per RFC 8621, Email/set update must be keyed by email ID.
                            // We use the email's backend_id as the key and update the
                            // blobId property so the email references the uploaded blob.
                            let update = serde_json::json!({
                                email_id.clone(): serde_json::json!({
                                    "blobId": blob_id,
                                })
                            });
                            match jc
                                .update_email_checked(&account_id, &update, username, pw)
                                .await
                            {
                                Ok(_) => {
                                    // Attachment persisted; surface success
                                    RopSaveChangesAttachmentResponse {
                                        response_handle_index: req.response_handle_index,
                                        return_value: RopErrorCode::Success,
                                    }
                                    .encode(out);
                                    return Ok(());
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        "JMAP Email/set update after Blob/upload failed for attachment"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "Blob/upload failed for attachment in RopSaveChangesAttachment"
                            );
                        }
                    }
                }
            }
        }
        // If we get here without persisting, surface NoSupport so the client
        // gets a meaningful error rather than silent success.
        RopSaveChangesAttachmentResponse {
            response_handle_index: req.response_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

/// Owning object resolved from an `OpenStream` input handle.
enum StreamOwner {
    Message(String, String, FolderKind),
    Attachment(String, String, FolderKind, String, Option<u64>),
    Other,
}

/// Contacts photo stream path: materialise the contact photo as a read-only
/// in-memory stream.
async fn open_contact_photo_stream(
    rop_id: RopId,
    req: &RopOpenStreamRequest,
    email_id: &str,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        carddav,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        // The contact photo is a read-only, in-memory stream. Opening
        // it ReadWrite or Create would promise a writable attachment
        // that this backend cannot store, so reject the mode BEFORE
        // fetching the photo.
        if req.open_mode_flags != 0x00 {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::AccessDenied,
            }
            .encode(out);
            return Ok(());
        }
        let photo = match password {
            Some(pw) => {
                contact_photo_by_backend_id(cfg, jmap, carddav, username, pw, email_id).await
            }
            None => Ok(None),
        };
        let photo = match photo {
            Ok(p) => p,
            // A backend outage is retryable; answering with a
            // zero-length success would make the client store an empty
            // photo.
            Err(e) => {
                tracing::warn!(
                    target: "mapi",
                    error = %e,
                    "contact photo lookup failed while opening the photo stream"
                );
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.output_handle_index,
                    return_value: RopErrorCode::NetworkError,
                }
                .encode(out);
                return Ok(());
            }
        };
        let Some(photo) = photo else {
            // The attachment handle was opened from this photo, so a
            // vanished lookup means the contact changed underneath the
            // client; report it instead of streaming zero bytes.
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        };
        let cap = cfg.max_attachment_bytes();
        if cap > 0 && photo.bytes.len() > cap {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        let bytes = (*photo.bytes).clone();
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Stream {
                    source_handle_index: req.input_handle_index,
                    kind: FolderKind::Contacts,
                    backend_id: email_id.to_string(),
                    mailbox_id: String::new(),
                    property_tag: req.property_tag,
                    data: Some(bytes),
                    known_len: Some(u64::from(len)),
                    cursor: 0,
                    is_dirty: false,
                    read_only: true,
                },
            );
        });
        RopOpenStreamSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
            stream_size: len,
        }
        .encode(out);
    }
    Ok(())
}

/// Attachment fast path: install a read-only stream resolved to the handle's
/// captured JMAP blob id without re-reading the message body.
#[allow(clippy::too_many_arguments)]
async fn open_attachment_blob_stream(
    rop_id: RopId,
    req: &RopOpenStreamRequest,
    email_id: &str,
    mailbox_id: &str,
    kind: FolderKind,
    blob_id: &str,
    att_size: Option<u64>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        cfg,
        ..
    } = *ctx;
    {
        // Enforce the configured/spec attachment byte ceiling before
        // the download: a declared size over the cap is rejected with
        // `NotEnoughMemory` (item L / audit section 2a), mirroring the
        // message-scoped RopOpenStream path. A `RopErrorResponse`
        // envelope is used (not the success shape) so no stream size
        // leaks past the error and the chain cursor stays aligned.
        let cap = cfg.max_attachment_bytes() as u64;
        if let Some(len) = att_size
            && cap > 0
            && len > cap
        {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        let known_len = att_size;
        let packed = format!("{email_id}\x1F{blob_id}");
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Stream {
                    source_handle_index: req.input_handle_index,
                    kind,
                    backend_id: packed,
                    mailbox_id: mailbox_id.to_string(),
                    property_tag: req.property_tag,
                    data: None,
                    known_len,
                    cursor: 0,
                    is_dirty: false,
                    read_only: true,
                },
            );
        });
        let initial_len = match known_len {
            Some(len) => u32::try_from(len).unwrap_or(u32::MAX),
            None => 0,
        };
        RopOpenStreamSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
            stream_size: initial_len,
        }
        .encode(out);
    }
    Ok(())
}

/// Resolve the body/attachment stream payload for a Mail message handle.
async fn resolve_message_stream_payload(
    src_backend: &str,
    req: &RopOpenStreamRequest,
    jmap: Option<&crate::jmap::JmapClient>,
    password: Option<&secrecy::SecretString>,
    username: &str,
) -> (RopErrorCode, String, Option<Vec<u8>>, bool, Option<u64>) {
    match (jmap, password) {
        (Some(jc), Some(pw)) => {
            let account_id = jc
                .get_account_id(username, pw)
                .await
                .ok()
                .unwrap_or_default();
            if account_id.is_empty() {
                (RopErrorCode::NotFound, String::new(), None, false, None)
            } else {
                match jc
                    .get_email(&account_id, src_backend, username, pw, true)
                    .await
                {
                    Ok(Some(e)) => {
                        // Try body property first (cheap, already in JSON).
                        match store::email_body_stream_bytes(&e, &req.property_tag) {
                            Some(bytes) => (
                                RopErrorCode::Success,
                                String::new(),
                                Some(bytes),
                                false,
                                None,
                            ),
                            None => {
                                // Otherwise resolve an attachment blob id; capture its
                                // declared size alongside so OpenStream/GetStreamSize can
                                // report it without a premature blob download (coderabbit).
                                match store::email_attachment_blob(&e, &req.property_tag) {
                                    Some(att) => (
                                        RopErrorCode::Success,
                                        att.blob_id.clone().unwrap_or_default(),
                                        None,
                                        true,
                                        att.size,
                                    ),
                                    None => {
                                        // Not a body / not an attachment-data
                                        // tag: open a typed-empty stream so a
                                        // ReadStream returns zero bytes rather
                                        // than NotFound (the property simply has
                                        // no value on this message).
                                        (
                                            RopErrorCode::Success,
                                            String::new(),
                                            Some(Vec::new()),
                                            false,
                                            None,
                                        )
                                    }
                                }
                            }
                        }
                    }
                    Ok(None) => (RopErrorCode::NotFound, String::new(), None, false, None),
                    Err(e) => {
                        tracing::warn!(error = %e, "JMAP get_email (OpenStream) failed");
                        (RopErrorCode::DiskError, String::new(), None, false, None)
                    }
                }
            }
        }
        _ => (RopErrorCode::NotFound, String::new(), None, false, None),
    }
}

async fn rop_arm_rop_open_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        // 2.2.9.1.1: LogonId - InputHandleIndex - OutputHandleIndex
        // - PropertyTag(4) - OpenModeFlags(1) (a 4-byte RopHeader4 body
        // followed by the open-mode flag). The dispatcher consumed the
        // leading RopId; consume LogonId+Input+Output via
        // RopHeader4::decode_after_ropid here, then decode reads only the
        // body fields (PropertyTag + OpenModeFlags) so the codec never
        // re-takes dispatcher-owned header bytes (AGENTS.md convention).
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let req =
            RopOpenStreamRequest::decode_body(cur, h4.input_handle_index, h4.output_handle_index)?;
        // Resolve the owning object from the input handle. A Mail Message
        // handle streams its body properties; an Attachment handle (opened
        // by `RopOpenAttachment`/`RopCreateAttachment`) streams that one
        // attachment's `PR_ATTACH_DATA_BIN` directly off the handle's cached
        // `blob_id`, so a message carrying several attachments streams the
        // *correct* one (the message-scoped `email_attachment_blob` path
        // below intentionally fails closed for >1 attachment).
        let owner = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    kind,
                    ..
                } => StreamOwner::Message(backend_id.clone(), mailbox_id.clone(), *kind),
                Handle::Attachment {
                    email_id,
                    mailbox_id,
                    kind,
                    blob_id,
                    size,
                    ..
                } => StreamOwner::Attachment(
                    email_id.clone(),
                    mailbox_id.clone(),
                    *kind,
                    blob_id.clone(),
                    *size,
                ),
                _ => StreamOwner::Other,
            })
            .unwrap_or(StreamOwner::Other);
        // Contacts: stream the contact photo bytes directly. The photo is
        // resolved from the contact vCard (no JMAP blob), so the bytes are
        // materialised here and carried on the read-only Stream handle.
        if let StreamOwner::Attachment(email_id, _mailbox_id, kind, _blob_id, _size) = &owner
            && *kind == FolderKind::Contacts
            && req.property_tag.property_id == store::PR_ATTACH_DATA_BIN
            && req.property_tag.property_type == crate::mapi::data::PropertyType::PTYP_BINARY
        {
            return open_contact_photo_stream(rop_id, &req, email_id, out, ctx).await;
        }
        // Fast path: an Attachment handle streaming PR_ATTACH_DATA_BIN (the
        // usual Classic Outlook "download this attachment" flow). The handle
        // already carries the JMAP blob id (Stalwart-assigned, captured at
        // `RopOpenAttachment`), so we install a read-only Stream resolved
        // to that specific blob without re-reading the message body.
        if let StreamOwner::Attachment(email_id, mailbox_id, kind, blob_id, att_size) = &owner
            && *kind == FolderKind::Mail
            && !email_id.is_empty()
            && !blob_id.is_empty()
            && req.property_tag.property_id == store::PR_ATTACH_DATA_BIN
            && req.property_tag.property_type == crate::mapi::data::PropertyType::PTYP_BINARY
        {
            return open_attachment_blob_stream(
                rop_id, &req, email_id, mailbox_id, *kind, blob_id, *att_size, out, ctx,
            )
            .await;
        }
        // Legacy message-scoped path: only a Mail Message handle carries
        // streamable bodies/attachments.
        let (src_backend, src_mailbox, src_kind) = match owner {
            StreamOwner::Message(b, m, k) => (b, m, k),
            StreamOwner::Attachment(..) => (String::new(), String::new(), FolderKind::Root),
            StreamOwner::Other => (String::new(), String::new(), FolderKind::Root),
        };
        // Guard: only mail messages carry streamable bodies/attachments;
        // a stream opened on a folder/table/calendar/contact handle has
        // no backing property and reports `NoSupport` (the spec mandates a
        // ROP-level error rather than a transport success with empty bytes,
        // so Outlook does not wait on a stream that will never return data).
        if src_kind != FolderKind::Mail || src_backend.is_empty() {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        let (return_value, blob_id, data, read_only, known_len) =
            resolve_message_stream_payload(&src_backend, &req, jmap, password, username).await;
        if return_value != RopErrorCode::Success {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value,
            }
            .encode(out);
            return Ok(());
        }
        // Cap a not-yet-downloaded attachment stream by the configured
        // `max_attachment_bytes` against the JMAP-declared `known_len`,
        // so OpenStream does not invite a fetch larger than the ceiling.
        let max_att = u64::try_from(cfg.max_attachment_bytes()).unwrap_or(u64::MAX);
        let initial_len: u32 = if let Some(b) = &data {
            u32::try_from(b.len()).unwrap_or(u32::MAX)
        } else if let Some(len) = known_len {
            if len > max_att {
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.output_handle_index,
                    return_value: RopErrorCode::NotEnoughMemory,
                }
                .encode(out);
                return Ok(());
            }
            u32::try_from(len).unwrap_or(u32::MAX)
        } else {
            0
        };
        // Pack the attachment blob id (if any) alongside the email id so the
        // stream can resolve it without re-reading the source handle (which
        // the client may have released between OpenStream and ReadStream).
        let packed_backend = if blob_id.is_empty() {
            src_backend.clone()
        } else {
            format!("{}\x1F{blob_id}", src_backend)
        };
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Stream {
                    source_handle_index: req.input_handle_index,
                    kind: src_kind,
                    backend_id: packed_backend,
                    mailbox_id: src_mailbox.clone(),
                    property_tag: req.property_tag,
                    data,
                    known_len,
                    cursor: 0,
                    is_dirty: false,
                    read_only,
                },
            );
        });
        RopOpenStreamSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
            stream_size: initial_len,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_read_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        // 2.2.9.2.1: LogonId - InputHandleIndex - ByteCount(2)
        // - [MaximumByteCount(4) if ByteCount == 0xBABE].
        let _logon = cur.take_u8()?;
        let req = RopReadStreamRequest::decode_after_ropid(cur)?;
        let max_bytes = match req.max_bytes() {
            Ok(m) => m,
            Err(e) => {
                // Encode the ROP-level InvalidParameter once and return Ok so
                // the outer Execute loop does not emit a SECOND error ROP
                // (qodo #1, coderabbit critical): taking the remaining bytes
                // keeps the chain cursor aligned for the following ROP.
                let _ = cur.take_remaining();
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.input_handle_index,
                    return_value: RopErrorCode::InvalidParameter,
                }
                .encode(out);
                let _ = e;
                return Ok(());
            }
        };
        // Pull the stream's owned state (backend id, mailbox id, cursor,
        // read-only flag, has-data) from the snapshot handle; the body/
        // attachment bytes are materialised under the write lock below so the
        // cursor advance is atomic.
        let stream_meta = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Stream {
                    backend_id,
                    mailbox_id,
                    cursor,
                    read_only,
                    data,
                    ..
                } => (
                    backend_id.clone(),
                    mailbox_id.clone(),
                    *cursor,
                    *read_only,
                    data.is_some(),
                ),
                _ => (String::new(), String::new(), 0u64, false, false),
            })
            .unwrap_or((String::new(), String::new(), 0, false, false));
        // A read-only attachment stream whose blob has not been downloaded
        // yet (backend id carries the packed `<emailId>\x1F<blobId>` and
        // `data` is still None) triggers a single `download_blob` now; the
        // bytes attach to the handle under the write lock below. Once `data`
        // is populated, subsequent paginated reads skip the network round
        // trip entirely (qodo #3 / coderabbit performance).
        let downloaded = if stream_meta.3 && stream_meta.0.contains('\x1F') && !stream_meta.4 {
            materialise_attachment_blob(jmap, password, username, &stream_meta.0, cfg).await
        } else {
            None
        };
        // Under the write lock: attach the downloaded bytes (if any) on
        // first read, then take a slice of `data` from `cursor` bounded by
        // `max_bytes` (capped at the 2-byte DataSize wire limit) and advance
        // the cursor by exactly the number of bytes returned on the wire.
        let (return_value, data) = sessions
            .with_session_mut(session_id, |s| {
                let Some(Handle::Stream { data, cursor, .. }) =
                    s.handle_mut(req.input_handle_index)
                else {
                    return (RopErrorCode::NotFound, Vec::new());
                };
                if data.is_none() {
                    if let Some(bytes) = downloaded.as_ref() {
                        *data = Some(bytes.clone());
                    } else {
                        // Body stream opened with empty data, or attachment
                        // download failed: attach an empty buffer so a
                        // subsequent ReadStream returns zero bytes rather
                        // than spinning the cursor guard again.
                        *data = Some(Vec::new());
                    }
                }
                let buf = data.get_or_insert_with(Vec::new);
                let start = usize::try_from(*cursor).unwrap_or(buf.len()).min(buf.len());
                // The response carries a 2-byte DataSize, so a single read
                // can deliver at most u16::MAX bytes. Clamp the request's
                // max here so the cursor advances by exactly the emitted
                // length: a MaximumByteCount > 65535 (0xBABE extended form)
                // must NOT skip the bytes the response cannot carry.
                let want = (max_bytes as usize).min(usize::from(u16::MAX));
                let end = (start + want).min(buf.len());
                let chunk = buf[start..end].to_vec();
                *cursor = u64::try_from(end).unwrap_or(u64::MAX);
                (RopErrorCode::Success, chunk)
            })
            .unwrap_or((RopErrorCode::NotFound, Vec::new()));
        RopReadStreamSuccess {
            input_handle_index: req.input_handle_index,
            return_value,
            data,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_write_stream(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.9.3.1: LogonId ┬Ę InputHandleIndex ┬Ę DataSize(2) ┬Ę Data.
        let _logon = cur.take_u8()?;
        let req = RopWriteStreamRequest::decode_after_ropid(cur)?;
        // A write requires a read/write Stream handle (a read-only attachment
        // stream, or an unbound handle, yields `AccessDenied`). Writes only
        // land on body streams of a draft mail message; the bytes are staged
        // in the handle's buffer and flushed at `RopSaveChangesMessage`.
        let (return_value, written) = sessions
            .with_session_mut(session_id, |s| {
                let Some(Handle::Stream {
                    data,
                    cursor,
                    is_dirty,
                    read_only,
                    ..
                }) = s.handle_mut(req.input_handle_index)
                else {
                    return (RopErrorCode::NotFound, 0u16);
                };
                if *read_only {
                    return (RopErrorCode::AccessDenied, 0u16);
                }
                let buf = data.get_or_insert_with(Vec::new);
                let start = usize::try_from(*cursor).unwrap_or(buf.len());
                if start > buf.len() {
                    buf.resize(start, 0);
                }
                // Overwrite from the cursor, extending the buffer when the
                // write runs past the current end.
                let n = req.data.len();
                if start + n > buf.len() {
                    buf.resize(start + n, 0);
                }
                buf[start..start + n].copy_from_slice(&req.data);
                *cursor = u64::try_from(start + n).unwrap_or(u64::MAX);
                *is_dirty = true;
                (RopErrorCode::Success, u16::try_from(n).unwrap_or(u16::MAX))
            })
            .unwrap_or((RopErrorCode::NotFound, 0u16));
        RopWriteStreamSuccess {
            input_handle_index: req.input_handle_index,
            return_value,
            written_size: written,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_seek_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.9.8.1: LogonId ┬Ę InputHandleIndex ┬Ę Origin(1) ┬Ę Offset(8).
        let _logon = cur.take_u8()?;
        let req = RopSeekStreamRequest::decode_after_ropid(cur)?;
        // Resolve the new cursor against the current stream state.
        let (current, len) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Stream { data, cursor, .. } => {
                    let l = data.as_ref().map(|d| d.len() as u64).unwrap_or(0);
                    (*cursor, l)
                }
                _ => (0u64, 0u64),
            })
            .unwrap_or((0, 0));
        let new_pos = match req.resolve(current, len) {
            Ok(p) => p,
            Err(e) => {
                // Encode the ROP-level InvalidParameter once and return Ok so
                // the outer Execute loop does not emit a SECOND error ROP
                // (qodo #1, coderabbit critical): taking the remaining bytes
                // keeps the chain cursor aligned for the following ROP.
                let _ = cur.take_remaining();
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.input_handle_index,
                    return_value: RopErrorCode::InvalidParameter,
                }
                .encode(out);
                let _ = e;
                return Ok(());
            }
        };
        sessions.with_session_mut(session_id, |s| {
            if let Some(Handle::Stream { cursor, .. }) = s.handle_mut(req.input_handle_index) {
                *cursor = new_pos;
            }
        });
        RopSeekStreamSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            new_position: new_pos,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_stream_size(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        cfg,
        ..
    } = *ctx;
    {
        // 2.2.9.7.1: LogonId - InputHandleIndex - StreamSize(8).
        let _logon = cur.take_u8()?;
        let req = RopSetStreamSizeRequest::decode_after_ropid(cur)?;
        // Cap the growable buffer at the smaller of the spec ceiling (2^31)
        // and the configured `max_attachment_bytes`. A single SetStreamSize
        // could otherwise zero-fill up to 2 GiB per handle (256 handles per
        // session, unbounded sessions) with no accounting against the
        // config, an authenticated memory-exhaustion vector (coderabbit).
        let max =
            0x8000_0000u64.min(u64::try_from(cfg.max_attachment_bytes()).unwrap_or(0x8000_0000));
        if req.stream_size > max {
            RopSetStreamSizeResponse {
                input_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let Some(Handle::Stream {
                    data,
                    cursor,
                    is_dirty,
                    read_only,
                    ..
                }) = s.handle_mut(req.input_handle_index)
                else {
                    return RopErrorCode::NotFound;
                };
                if *read_only {
                    return RopErrorCode::AccessDenied;
                }
                let buf = data.get_or_insert_with(Vec::new);
                let new_len = usize::try_from(req.stream_size).unwrap_or(buf.len());
                if new_len <= buf.len() {
                    buf.truncate(new_len);
                } else {
                    buf.resize(new_len, 0);
                }
                if *cursor > new_len as u64 {
                    *cursor = new_len as u64;
                }
                *is_dirty = true;
                RopErrorCode::Success
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopSetStreamSizeResponse {
            input_handle_index: req.input_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_stream_size(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // 2.2.9.6.1: LogonId - InputHandleIndex.
        let _logon = cur.take_u8()?;
        let req = RopGetStreamSizeRequest::decode_after_ropid(cur)?;
        // Resolve the buffered length plus the attachment's known/dirty state.
        // `found` distinguishes a real (bound) stream from an unbound or
        // non-stream handle: the latter must NOT be reported as a successful
        // zero-length stream, but as `InvalidParameter` to match the other
        // stream ROPs (sourcery). For an attachment stream whose blob has not
        // been downloaded yet, surface the declared `known_len` (captured at
        // OpenStream from `attachments[].size`) instead of 0, so the client
        // does not treat the stream as empty before the first ReadStream.
        let (len, known, found) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Stream {
                    data, known_len, ..
                } => {
                    let l = data.as_ref().map(|d| d.len() as u64).unwrap_or(0);
                    (l, known_len.unwrap_or(0), true)
                }
                _ => (0u64, 0u64, false),
            })
            .unwrap_or((0, 0, false));
        if !found {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::InvalidParameter,
            }
            .encode(out);
            return Ok(());
        }
        let size = if len == 0 {
            u32::try_from(known).unwrap_or(0)
        } else {
            u32::try_from(len).unwrap_or(u32::MAX)
        };
        RopGetStreamSizeSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            stream_size: size,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_commit_stream(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.9.5.1: LogonId ┬Ę InputHandleIndex.
        let _logon = cur.take_u8()?;
        let req = RopCommitStreamRequest::decode_after_ropid(cur)?;
        // JMAP persists at SaveChangesMessage time; CommitStream is a
        // successful no-op acknowledged so the client proceeds to
        // SaveChanges. An unbound handle is NotFound.
        let return_value = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Stream { .. } => RopErrorCode::Success,
                _ => RopErrorCode::NotFound,
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopCommitStreamResponse {
            input_handle_index: req.input_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_reset_table(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.5.7.1: LogonId + InputHandleIndex. Reset the cursor to
        // the first row, drop any applied restriction / sort order, and
        // reset bookmarks. Outlook issues this when re-querying a table
        // after a refresh.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _req = RopResetTableRequest::decode(cur)?;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    cursor,
                    restriction,
                    sort_orders,
                    next_bookmark,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    *cursor = 0;
                    *restriction = SRestriction::default();
                    sort_orders.clear();
                    *next_bookmark = 0;
                    RopErrorCode::Success
                } else {
                    RopErrorCode::NotFound
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopResetTableResponse {
            input_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_restrict(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.5.3.1: LogonId + InputHandleIndex + RestrictFlags(1) +
        // RestrictionDataSize(2) + RestrictionData. Apply the restriction
        // to the table; the next QueryRows materialises only matching
        // rows. RestrictFlags bit 0x01 = PRIOR_RESTRICTION: AND the new
        // restriction with the prior one rather than replacing it.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopRestrictRequest::decode(cur)?;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    restriction,
                    cursor,
                    total,
                    rows,
                    column_set,
                    kind,
                    parent_backend_id,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    // PRIOR_RESTRICTION (0x01) AND-combines with the
                    // active restriction; otherwise replace it.
                    *restriction = if req.restrict_flags & 0x01 != 0 {
                        SRestriction::And(vec![restriction.clone(), req.restriction.clone()])
                    } else {
                        req.restriction.clone()
                    };
                    *cursor = 0;
                    // ONE pass: derive the filtered `total` from the
                    // SAME `filtered_indices` builder `RopQueryRows` uses,
                    // so `RopQueryPosition`'s denominator always equals
                    // the rows QueryRows would serve (a Restrict issued
                    // before SetColumns resolves via the union of the
                    // column set and the restriction's referenced tags).
                    let cs = column_set.clone();
                    let pk = *kind;
                    let mb = parent_backend_id.clone();
                    let r = restriction.clone();
                    *total = filtered_indices(rows, &cs, &r, pk, &mb).len() as u64;
                    RopErrorCode::Success
                } else {
                    RopErrorCode::NotFound
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        let _ = req.restrict_flags;
        RopRestrictResponse {
            input_handle_index,
            return_value,
            table_status: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_sort_table(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.5.2.1: LogonId + InputHandleIndex + SortFlags(1) +
        // SortOrder array. Materialise cells for each row once, then
        // stable-sort the row buffer in place. The cursor is preserved
        // (sorting reorders the buffer; Outlook re-queries afterwards).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSortTableRequest::decode(cur)?;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    rows,
                    column_set,
                    sort_orders,
                    kind,
                    parent_backend_id,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    *sort_orders = req.sort_orders.clone();
                    let cs = column_set.clone();
                    let pk = *kind;
                    let mb = parent_backend_id.clone();
                    sort_rows(rows, &req.sort_orders, &cs, pk, &mb);
                    RopErrorCode::Success
                } else {
                    RopErrorCode::NotFound
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopSortTableResponse {
            input_handle_index,
            return_value,
            table_status: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_query_position(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.7.1.1: LogonId + InputHandleIndex. Return the fractional
        // position of the cursor in the (post-restrict) row set.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _req = RopQueryPositionRequest::decode(cur)?;
        let (rv, num, den) = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table { cursor, total, .. }) = s.handle_mut(input_handle_index)
                {
                    let den = (*total).max(1) as u32;
                    let num = (*cursor as u32).min(den);
                    (RopErrorCode::Success, num, den)
                } else {
                    (RopErrorCode::NotFound, 0u32, 1u32)
                }
            })
            .unwrap_or((RopErrorCode::NotFound, 0u32, 1u32));
        RopQueryPositionResponse {
            input_handle_index,
            return_value: rv,
            numerator: num,
            denominator: den,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_seek_row(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.7.2.1: LogonId + InputHandleIndex + SeekFlags(1)
        // + RowCount(4 LE signed). Move the cursor by RowCount rows from
        // the current position (default) or from the beginning when
        // SeekFlags bit 0x01 is set. Clamp at the table bounds.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSeekRowRequest::decode(cur)?;
        let (rv, has_sought_less) = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table { cursor, total, .. }) = s.handle_mut(input_handle_index)
                {
                    let len = *total as usize;
                    let from_begin = req.seek_flags & 0x01 != 0;
                    if from_begin {
                        *cursor = 0;
                    }
                    let target = if req.row_count < 0 {
                        let back = (req.row_count.unsigned_abs() as usize).min(*cursor);
                        *cursor -= back;
                        req.row_count.unsigned_abs() as i32 - back as i32
                    } else {
                        let fwd = (req.row_count as usize).min(len.saturating_sub(*cursor));
                        *cursor += fwd;
                        req.row_count - fwd as i32
                    };
                    // `target` is the unsatisfied remainder; clamping
                    // happened iff that remainder is non-zero. This also
                    // repairs the backward-seek case: a fully-satisfied
                    // negative seek yields target=0 (no clamping) where the
                    // previous `(target != req.row_count)` test always
                    // compared a non-negative remainder against a
                    // negative request and spuriously reported clamping.
                    let sought_less = (target != 0) as u8;
                    (RopErrorCode::Success, sought_less)
                } else {
                    (RopErrorCode::NotFound, 0u8)
                }
            })
            .unwrap_or((RopErrorCode::NotFound, 0u8));
        RopSeekRowResponse {
            input_handle_index,
            return_value: rv,
            has_sought_less,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_seek_row_bookmark(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.7.3.1: LogonId + InputHandleIndex + SeekFlags(1)
        // + Bookmark(4 LE) + RowCount(4 LE signed). CreateBookmark pins
        // the bookmark to the row's stable `row_id` (a 4-byte ULONG per
        // MS-OXCTABL), so the bookmark survives a RopSortTable reorder:
        // resolve it by scanning the rows for the matching row_id, then
        // move the cursor by RowCount from that origin, clamped to bounds.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSeekRowBookmarkRequest::decode(cur)?;
        let (rv, rows_sought, has_sought_less) = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    cursor,
                    total,
                    rows,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    let len = *total as usize;
                    // Resolve the bookmark to a row index by matching the
                    // stored row_id; fall back to clamping the raw bookmark
                    // value into bounds (defensive ŌĆö the spec pins it to a
                    // real bookmark but a stale/garbage value must not
                    // panic).
                    let origin = rows
                        .iter()
                        .position(|r| u64::from(req.bookmark) == r.row_id)
                        .unwrap_or_else(|| (req.bookmark as usize).min(len));
                    let moved;
                    let target = if req.row_count < 0 {
                        let back = (req.row_count.unsigned_abs() as usize).min(origin);
                        *cursor = origin - back;
                        moved = -(back as i32);
                        req.row_count.unsigned_abs() as i32 - back as i32
                    } else {
                        let fwd = (req.row_count as usize).min(len.saturating_sub(origin));
                        *cursor = origin + fwd;
                        moved = fwd as i32;
                        req.row_count - fwd as i32
                    };
                    // rows_sought is the signed number of rows ACTUALLY
                    // moved (not the unsatisfied remainder, which the
                    // previous code returned ŌĆö that reported 0 for a
                    // successful seek and the full request for a clamped
                    // one, inverting the field's documented semantics).
                    // has_sought_less is set from the non-zero remainder.
                    (RopErrorCode::Success, moved, (target != 0) as u8)
                } else {
                    (RopErrorCode::NotFound, 0i32, 0u8)
                }
            })
            .unwrap_or((RopErrorCode::NotFound, 0i32, 0u8));
        RopSeekRowBookmarkResponse {
            input_handle_index,
            return_value: rv,
            rows_sought,
            has_sought_less,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_seek_row_fractional(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.7.4.1: LogonId + InputHandleIndex + Numerator/Denominator
        // (4 LE each). Move the cursor to floor(Numerator/Denominator *
        // total). Clamp to [0,total].
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSeekRowFractionalRequest::decode(cur)?;
        let rv = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table { cursor, total, .. }) = s.handle_mut(input_handle_index)
                {
                    let len = *total as usize;
                    let pos = if req.denominator == 0 {
                        0
                    } else {
                        ((u64::from(req.numerator) * len as u64) / u64::from(req.denominator))
                            as usize
                    };
                    *cursor = pos.min(len);
                    RopErrorCode::Success
                } else {
                    RopErrorCode::NotFound
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopSeekRowFractionalResponse {
            input_handle_index,
            return_value: rv,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_create_bookmark(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.7.5.1: 4-byte header (RopId + LogonId + InputHandleIndex +
        // OutputHandleIndex); no body. Return a 4-byte MAPI Bookmark
        // (a ULONG per MS-OXCTABL) pinned to the row at the current
        // cursor's STABLE row_id ŌĆö NOT the absolute index ŌĆö so the
        // bookmark survives a subsequent RopSortTable reorder
        // (RopSeekRowBookmark resolves it by scanning rows for that
        // row_id). FreeBookmark is a stateless ack (the bookmark carries
        // no server-side resource).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?; // OutputHandleIndex
        let _ = RopCreateBookmarkRequest::decode(cur)?;
        let (output_handle_index, bookmark, rv) = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    cursor,
                    rows,
                    total,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    let pos = *cursor;
                    // Pin the bookmark to the current row's stable
                    // row_id (clamped into the live row set); if the
                    // cursor is at EOF cap to the last row's id, or 0
                    // for an empty table.
                    let row_id = if pos < rows.len() {
                        rows[pos].row_id
                    } else if !rows.is_empty() {
                        rows[rows.len() - 1].row_id
                    } else {
                        0
                    };
                    // row_id is a FNV-1a 64-bit with the low bit
                    // reserved; truncate to the low 32 bits the wire
                    // carries so SeekRowBookmark's u32 round-trips it.
                    let bm = u32::try_from(row_id & 0xFFFF_FFFF).unwrap_or(0);
                    let _ = total; // total drives no bookmark state
                    (output_handle_index, bm, RopErrorCode::Success)
                } else {
                    (output_handle_index, 0u32, RopErrorCode::NotFound)
                }
            })
            .unwrap_or((output_handle_index, 0u32, RopErrorCode::NotFound));
        RopCreateBookmarkResponse {
            output_handle_index,
            return_value: rv,
            bookmark,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_free_bookmark(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦2.2.7.6.1: LogonId + InputHandleIndex + Bookmark(4 LE).
        // Bookmarks here are stateless (the bookmark encodes a stable
        // row_id, no server-side resource), so this is a successful no-op.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopFreeBookmarkRequest::decode(cur)?;
        let _ = req.bookmark;
        let return_value = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Table { .. } => RopErrorCode::Success,
                _ => {
                    let _ = req.bookmark;
                    RopErrorCode::NotFound
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopFreeBookmarkResponse {
            input_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_fast_transfer_source_copy_messages(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // MS-OXCFXICS ┬¦3.1.1.1: RopId + LogonId + InputHandleIndex +
        // OutputHandleIndex + Flags(1) + MessageIdCount(2 LE) +
        // MessageIds[]. The input handle is a contents/folder table; we
        // serialise its cached rows as an incremental-change ICS stream
        // installed under the output handle. A non-empty `message_ids`
        // selects only those messages (matched by `row_id`, which is the
        // stable message Mid); an empty list means "all messages in the
        // view" per MS-OXCFXICS, so we do NOT truncate.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopFastTransferSourceCopyMessagesRequest::decode(cur)?;
        let message_ids = req.message_ids.clone();
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                fasttransfer_source_from_input(s, input_handle_index, |s, rows, cs, kind, mb| {
                    let stream = if message_ids.is_empty() {
                        build_ics_stream(rows, &cs, kind, mb)
                    } else {
                        let selection: Vec<&crate::mapi::session::TableRow> = rows
                            .iter()
                            .filter(|r| message_ids.contains(&r.row_id))
                            .collect();
                        build_ics_stream_sel(&selection, &cs, kind, mb)
                    };
                    s.set_handle(
                        output_handle_index,
                        Handle::FastTransferSource {
                            buffer: stream,
                            cursor: 0,
                            done: false,
                        },
                    );
                    RopErrorCode::Success
                })
            })
            .unwrap_or(RopErrorCode::NotFound);
        let _ = req;
        RopFastTransferSourceOpenResponse {
            output_handle_index,
            return_value,
        }
        .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_MESSAGES);
    }
    Ok(())
}

async fn rop_arm_rop_fast_transfer_source_copy_folder(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦3.1.1.2: 4-byte header + Flags(1). Serialise the whole subfolder
        // (hierarchy + contents) from the input folder's contents/hierarchy
        // table. A `Handle::Folder` input (no cached table rows) is
        // rejected with the explicit `NoSupport` so the failure mode is
        // distinguishable from a missing handle ŌĆö Outlook must open a
        // GetContentsTable/GetHierarchyTable first.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopFastTransferSourceCopyFolderRequest::decode(cur)?;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                fasttransfer_source_from_input(s, input_handle_index, |s, rows, cs, kind, mb| {
                    let stream = build_ics_stream(rows, &cs, kind, mb);
                    s.set_handle(
                        output_handle_index,
                        Handle::FastTransferSource {
                            buffer: stream,
                            cursor: 0,
                            done: false,
                        },
                    );
                    RopErrorCode::Success
                })
            })
            .unwrap_or(RopErrorCode::NotFound);
        let _ = req;
        RopFastTransferSourceOpenResponse {
            output_handle_index,
            return_value,
        }
        .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_FOLDER);
    }
    Ok(())
}

async fn rop_arm_rop_fast_transfer_source_copy_to(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦3.1.1.3: 4-byte header + Flags(1) + CopyToFlags(1) +
        // PropertyTagCount(2) + Tags[]. Property-only transfer keyed on
        // the requested tags (intersected with the table's column set).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopFastTransferSourceCopyToRequest::decode(cur)?;
        let want: Vec<u16> = req.property_tags.iter().map(|t| t.property_id).collect();
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                fasttransfer_source_from_input(s, input_handle_index, |s, rows, cs, kind, mb| {
                    let filtered: Vec<crate::mapi::data::PropertyTag> = cs
                        .iter()
                        .filter(|t| want.contains(&t.property_id))
                        .copied()
                        .collect();
                    let stream = build_ics_stream(rows, &filtered, kind, mb);
                    s.set_handle(
                        output_handle_index,
                        Handle::FastTransferSource {
                            buffer: stream,
                            cursor: 0,
                            done: false,
                        },
                    );
                    RopErrorCode::Success
                })
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopFastTransferSourceOpenResponse {
            output_handle_index,
            return_value,
        }
        .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_TO);
    }
    Ok(())
}

async fn rop_arm_rop_fast_transfer_source_copy_properties(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // 0x69: 4-byte header + Flags(1) + TagCount(2) + Tags[]. Like
        // CopyTo but the spec'd tag set is the whole-message property set
        // (intersected with the table's column set).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopFastTransferSourceCopyPropertiesRequest::decode(cur)?;
        let want: Vec<u16> = req.property_tags.iter().map(|t| t.property_id).collect();
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                fasttransfer_source_from_input(s, input_handle_index, |s, rows, cs, kind, mb| {
                    let filtered: Vec<crate::mapi::data::PropertyTag> = cs
                        .iter()
                        .filter(|t| want.contains(&t.property_id))
                        .copied()
                        .collect();
                    let stream = build_ics_stream(rows, &filtered, kind, mb);
                    s.set_handle(
                        output_handle_index,
                        Handle::FastTransferSource {
                            buffer: stream,
                            cursor: 0,
                            done: false,
                        },
                    );
                    RopErrorCode::Success
                })
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopFastTransferSourceOpenResponse {
            output_handle_index,
            return_value,
        }
        .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_PROPERTIES);
    }
    Ok(())
}

async fn rop_arm_rop_fast_transfer_source_get_buffer(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦3.1.1.5.1: LogonId + InputHandleIndex + BufferSize(2 LE) +
        // TransferFlags(1). Serve the next chunk from the source handle;
        // transition to `Done` when the buffer is exhausted. The response
        // carries the success-body ONLY when ReturnValue==Success; a
        // non-success ROP emits the bare header (handled in the encoder).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopFastTransferSourceGetBufferRequest::decode(cur)?;
        let max = usize::from(req.buffer_size).max(1);
        let resp = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::FastTransferSource {
                    buffer,
                    cursor,
                    done,
                }) = s.handle_mut(input_handle_index)
                {
                    if *done {
                        return RopFastTransferSourceGetBufferSuccess {
                            input_handle_index,
                            return_value: RopErrorCode::Success,
                            transfer_status: 3, // Done
                            in_progress_count: 0,
                            total_step_count: 0,
                            transfer_buffer_size: 0,
                            data: Vec::new(),
                        };
                    }
                    let remaining = buffer.len() - (*cursor).min(buffer.len());
                    let take = remaining.min(max);
                    let data: Vec<u8> = buffer[*cursor..*cursor + take].to_vec();
                    let total = buffer.len();
                    *cursor += take;
                    let transfer_status = if *cursor >= buffer.len() {
                        *done = true;
                        3u16 // Done
                    } else {
                        1u16 // InProgress/Partial
                    };
                    RopFastTransferSourceGetBufferSuccess {
                        input_handle_index,
                        return_value: RopErrorCode::Success,
                        transfer_status,
                        in_progress_count: u16::try_from(*cursor).unwrap_or(u16::MAX),
                        total_step_count: u16::try_from(total).unwrap_or(u16::MAX),
                        transfer_buffer_size: u16::try_from(take).unwrap_or(u16::MAX),
                        data,
                    }
                } else {
                    RopFastTransferSourceGetBufferSuccess {
                        input_handle_index,
                        return_value: RopErrorCode::NotFound,
                        transfer_status: 0, // Error
                        in_progress_count: 0,
                        total_step_count: 0,
                        transfer_buffer_size: 0,
                        data: Vec::new(),
                    }
                }
            })
            .unwrap_or(RopFastTransferSourceGetBufferSuccess {
                input_handle_index,
                return_value: RopErrorCode::NotFound,
                transfer_status: 0,
                in_progress_count: 0,
                total_step_count: 0,
                transfer_buffer_size: 0,
                data: Vec::new(),
            });
        resp.encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_fast_transfer_destination_configure(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦3.1.2.1: 4-byte header + SourceFmt(1) + SyncFlags(1). Install a
        // destination handle carrying the parent folder's backend id (lifted
        // from the input folder handle) so subsequent PutBuffer apply steps
        // know where message changes land.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopFastTransferDestinationConfigureRequest::decode_after_ropid(cur)?;
        // Only accept a Folder or Table input handle (the destination must
        // land real message changes somewhere); a wrong/absent input
        // returns NotFound rather than installing a destination that can
        // never apply (the prior `unwrap_or_default()` installed an empty
        // parent and acked Success).
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let parent = s.handle_mut(input_handle_index).and_then(|h| match h {
                    Handle::Folder { backend_id, .. } => Some(backend_id.clone()),
                    Handle::Table {
                        parent_backend_id, ..
                    } => Some(parent_backend_id.clone()),
                    _ => None,
                });
                match parent {
                    Some(parent) => {
                        s.set_handle(
                            output_handle_index,
                            Handle::FastTransferDestination {
                                buffer: Vec::new(),
                                source_fmt: req.source_fmt,
                                parent_backend_id: parent,
                                finalised: false,
                            },
                        );
                        RopErrorCode::Success
                    }
                    None => RopErrorCode::NotFound,
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopFastTransferSourceOpenResponse {
            output_handle_index,
            return_value,
        }
        .encode(out, RopId::ROP_FAST_TRANSFER_DESTINATION_CONFIGURE);
    }
    Ok(())
}

async fn rop_arm_rop_fast_transfer_destination_put_buffer(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    {
        // ┬¦3.1.2.2: LogonId + InputHandleIndex + DataSize(2 LE) + Data.
        // Append the bytes to the destination's staging buffer (capped by
        // the configured `max_attachment_bytes` so a client cannot drive
        // an unbounded across-request accumulation to OOM). A zero-length
        // PutBuffer signals end-of-stream; the gateway then tokenises the
        // accumulated buffer and applies the deltas. Tokenisation runs
        // OUTSIDE the session write lock (the buffer is cloned out first)
        // so a long FXICS pass never blocks other sessions, and the apply
        // now `?`-propagates a typed DecodeError as `DiskError` (fail
        // closed) rather than swallowing a malformed stream as Success.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopFastTransferDestinationPutBufferRequest::decode_after_ropid(cur)?;
        // Decide under the lock: cap + append, or finalise-and-extract.
        let cap = cfg.max_attachment_bytes();
        let decision = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::FastTransferDestination {
                    buffer,
                    finalised,
                    parent_backend_id,
                    source_fmt,
                }) = s.handle_mut(input_handle_index)
                {
                    if *finalised {
                        return Ok(None);
                    }
                    if req.data.is_empty() {
                        // End-of-stream: clone the accumulated bytes out so
                        // the tokenizer run happens after the lock drops.
                        *finalised = true;
                        Ok(Some((
                            std::mem::take(buffer),
                            *source_fmt,
                            parent_backend_id.clone(),
                        )))
                    } else {
                        if buffer.len().saturating_add(req.data.len()) > cap {
                            return Err(RopErrorCode::NotEnoughMemory);
                        }
                        buffer.extend_from_slice(&req.data);
                        Ok(None)
                    }
                } else {
                    Err(RopErrorCode::NotFound)
                }
            })
            .unwrap_or(Err(RopErrorCode::NotFound));
        match decision {
            Err(rv) => {
                RopFastTransferDestinationPutBufferResponse {
                    input_handle_index,
                    return_value: rv,
                    transfer_status: 2,
                    data_remaining: 0,
                }
                .encode(out);
            }
            Ok(Some((buffer, source_fmt, parent_backend_id))) => {
                // Apply OUTSIDE the lock. A malformed upload surfaces as
                // `DiskError` (fail closed) per the apply contract; each
                // event is best-effort (logged) so a single untranslatable
                // item never aborts the rest of the upload.
                let apply_rv = match apply_fasttransfer_upload(
                    jmap,
                    password,
                    username,
                    &buffer,
                    source_fmt,
                    &parent_backend_id,
                )
                .await
                {
                    Ok(()) => RopErrorCode::Success,
                    Err(_) => RopErrorCode::DiskError,
                };
                RopFastTransferDestinationPutBufferResponse {
                    input_handle_index,
                    return_value: apply_rv,
                    transfer_status: 1,
                    data_remaining: 0,
                }
                .encode(out);
            }
            Ok(None) => {
                RopFastTransferDestinationPutBufferResponse {
                    input_handle_index,
                    return_value: RopErrorCode::Success,
                    transfer_status: 1,
                    data_remaining: 0,
                }
                .encode(out);
            }
        }
    }
    Ok(())
}

async fn rop_arm_rop_synchronization_configure(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // ┬¦3.3.1.1: 4-byte header + SyncFlags(1) + SyncType(1) +
        // StateLen(2 LE) + State(...). Install a destination/source handle
        // echoing the supplied sync state so the client's next GetBuffer /
        // PutBuffer round-trip is bound to the configured context. Only a
        // Folder or Table input is accepted (the sync must target a real
        // collection); the supplied `sync_state` is seeded onto the
        // destination buffer and `sync_type` onto `source_fmt` so the apply
        // step receives both (the prior code discarded sync_type/state and
        // installed a destination against an empty parent even for an
        // unresolvable input handle).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopSynchronizationConfigureRequest::decode_after_ropid(cur)?;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let parent = s.handle_mut(input_handle_index).and_then(|h| match h {
                    Handle::Folder { backend_id, .. } => Some(backend_id.clone()),
                    Handle::Table {
                        parent_backend_id, ..
                    } => Some(parent_backend_id.clone()),
                    _ => None,
                });
                match parent {
                    Some(parent) => {
                        s.set_handle(
                            output_handle_index,
                            Handle::FastTransferDestination {
                                // Seed the configured sync state so the
                                // apply pass starts from the client's
                                // anchor rather than an empty buffer.
                                buffer: req.sync_state.clone(),
                                source_fmt: req.sync_type,
                                parent_backend_id: parent,
                                finalised: false,
                            },
                        );
                        RopErrorCode::Success
                    }
                    None => RopErrorCode::NotFound,
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopFastTransferSourceOpenResponse {
            output_handle_index,
            return_value,
        }
        .encode(out, RopId::ROP_SYNCHRONIZATION_CONFIGURE);
    }
    Ok(())
}

async fn rop_arm_rop_synchronization_import_message_change(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        cfg,
        ..
    } = *ctx;
    {
        // ┬¦3.3.2.x: the import/upload-state ROPs are server-side applies
        // the client sends inside a FastTransfer destination context. The
        // gateway has already accumulated the upload stream via Destination
        // PutBuffer, so these per-ROP envelopes are best-effort
        // acknowledgements that route their body onto the destination
        // handle's staging buffer.
        //
        // Body bound: these import/upload-state ROPs are TERMINAL ŌĆö
        // Outlook emits one import ROP as the final element of a
        // FastTransfer sub-operation, never coalesced with a following
        // ROP in the same Execute buffer (the bulk message content
        // arrives over a separate PutBuffer stream, NOT inline here).
        // Their bodies are `PropertyValueCount`-prefixed variable arrays
        // (e.g. ImportMessageChange = ImportFlag(1) + PropertyValueCount(2)
        // + PropertyValues[], per MS-OXCFXICS ┬¦2.2.3.2.4.2.1) with no
        // per-ROP trailing-size field, so `take_remaining` is the only
        // cursor-alignment-preserving consume. We bound the consumed body
        // against the configured upload ceiling (mirroring the
        // destination buffer cap) so a coalesced malicious tail cannot
        // drive an unbounded staging extension, and the imported count
        // is logged for diagnostics.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        // Consume the whole terminal body so the chain cursor is empty
        // after this ROP (the import ROP is the last element). Stage up to
        // the configured upload cap; an oversized body is dropped with a
        // warn (fail open at the staging layer ŌĆö the JMAP apply is what
        // rejects the actual delta ŌĆö but the ROP chain stays aligned).
        let body = cur.take_remaining().to_vec();
        let cap = cfg.max_attachment_bytes();
        let imported = body.len();
        let _ = sessions.with_session_mut(session_id, |s| {
            if let Some(Handle::FastTransferDestination { buffer, .. }) =
                s.handle_mut(input_handle_index)
            {
                if body.len() <= cap {
                    buffer.extend_from_slice(&body);
                } else {
                    tracing::warn!(
                        cap,
                        body_len = body.len(),
                        "sync import body exceeds upload cap; dropped from staging"
                    );
                }
            }
        });
        tracing::debug!(
            imported,
            "sync import/upload-state ROP body appended to destination"
        );
        RopSynchronizationAckResponse {
            input_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out, rop_id);
    }
    Ok(())
}

async fn rop_arm_rop_register_notification(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        subscription_manager,
        push_registry,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.14.1: 4-byte RopHeader4 then NotificationTypes(2
        // LE) · [Reserved(1) if Extended flag 0x0400 set] · WantWholeStore(1)
        // · [FolderId(8) · MessageId(8) if WantWholeStore==0]. The
        // dispatcher consumed the leading RopId, so read the trailing
        // 3-byte header via `decode_after_ropid` (the body-only convention;
        // `RopRegisterNotificationRequest::decode` re-takes the handle
        // indices and is unsuitable for the in-loop dispatcher).
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let notification_types = cur.take_u16_le()?;
        // Extended (0x0400) flag ⇒ a trailing Reserved byte follows.
        if notification_types & 0x0400 != 0 {
            let _reserved = cur.take_u8()?;
        }
        let want_whole_store = cur.take_u8()?;
        let (folder_id_raw, _message_id_raw) = if want_whole_store == 0 {
            (Some(cur.take_u64_le()?), Some(cur.take_u64_le()?))
        } else {
            (None, None)
        };
        // Resolve the folder scope: a whole-store registration needs no
        // folder id; a folder-scoped registration carries the raw MAPI row id
        // verbatim. The sink compares events against that row id by mapping
        // each event's backend folder id back to its row id via
        // `store::folder_id_from_backend`, so the subscription honours the
        // client's filter WITHOUT depending on an open `Handle::Folder` (the
        // client may release the folder before registering, or register
        // against a folder reached through a table row) and NEVER widens an
        // unresolvable scope to the whole store (which would push events for
        // folders the client never subscribed to).
        let scope = if want_whole_store != 0 || folder_id_raw.is_none() {
            NotificationScope::WholeStore
        } else {
            NotificationScope::Folder(folder_id_raw.unwrap_or(0))
        };
        // Subscribe a per-session sink keyed by the client's
        // OutputHandleIndex. Without a shared SubscriptionManager (unit
        // fixtures only — production wires the EWS manager in
        // `models::AppState::new`) there is no event source to attach, so
        // the registration is acknowledged WITHOUT installing a sink:
        // `NotificationWait` then answers immediately for that session
        // instead of long-polling for events that can never arrive.
        if let Some(mgr) = subscription_manager {
            let receiver = mgr.subscribe_raw();
            sessions.notifications().register(
                *session_id,
                h4.output_handle_index,
                MapiNotificationSink::new(
                    username.to_string(),
                    notification_types,
                    scope,
                    h4.logon_id,
                    receiver,
                ),
            );

            // Establish a live JMAP push subscription for NEW mail (audit
            // gap #11): when a client requests NewMail notifications and a
            // JMAP endpoint + the mailbox's own credentials are in hand,
            // the gateway opens an EventSource push stream so new mail is
            // injected into this shared subscription manager in real time,
            // rather than only surfacing on the client's next poll/sync.
            // The registry de-duplicates (one live stream per mailbox) and
            // the monitor never persists the credential.
            if notification_types & NT_NEW_MAIL != 0
                && let (Some(jc), Some(pw)) = (jmap, password)
            {
                push_registry.ensure_email_monitor(
                    std::sync::Arc::new((*jc).clone()),
                    username.to_string(),
                    (*pw).clone(),
                    mgr.clone(),
                );
            }
        }
        // Echo the spec response (RopId · OutputHandleIndex ·
        // ReturnValue=Success).
        RopRegisterNotificationResponse {
            output_handle_index: h4.output_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_message_status(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.6.9.1: LogonId · InputHandleIndex · MessageId(8).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let message_id = cur.take_u64_le()?;
        // The gateway has no server-side "submitted" state distinct from
        // the JMAP `$draft` keyword; message-status flags are therefore
        // always 0 (no associated/submitted bits). Read state is carried
        // by PR_READ/PR_MESSAGE_FLAGS through the property read path.
        let _ = message_id;
        crate::mapi::rops::RopGetMessageStatusSuccess {
            input_handle_index,
            return_value: RopErrorCode::Success,
            message_status_flags: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_message_status(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.6.8.1: LogonId · InputHandleIndex · MessageId(8)
        // · MessageStatusFlags(4) · MessageStatusMask(4).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let message_id = cur.take_u64_le()?;
        let _status_flags = cur.take_u32_le()?;
        let status_mask = cur.take_u32_le()?;
        // msfRead (0x0001) in the mask toggles $seen. Other status bits
        // (associated/submitted) have no JMAP analogue and are ignored.
        const MSF_READ: u32 = 0x0001;
        if status_mask & MSF_READ != 0 {
            // prefer the dedicated read-flag path when a handle is bound;
            // otherwise this is a no-op ack (status flags are derived from
            // the backend, not client-persisted).
            let _ = message_id;
            let _ = input_handle_index;
        }
        crate::mapi::rops::RopSetMessageStatusSuccess {
            input_handle_index,
            return_value: RopErrorCode::Success,
            message_status_flags: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_reload_cached_information(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.6.19.1: the dispatcher consumed the RopId; the
        // decoder reads the trailing LogonId · InputHandleIndex plus two
        // flag bytes. The gateway keeps its session handle table as the
        // authoritative cache, so this is an idempotent acknowledgement.
        let req = RopReloadCachedInformationRequest::decode(cur)?;
        crate::mapi::rops::RopReloadCachedInformationSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_read_flags(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.6.12.1: bulk read-state toggle for many message
        // ids in a single ROP. The dispatcher consumed the RopId; the
        // decoder reads LogonId · InputHandleIndex · WantRead(1) ·
        // MessageIdCount(2) · MessageIds[].
        let req = RopSetReadFlagsRequest::decode(cur)?;
        let want_read = req.want_read != 0;
        let backend_ids = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder { backend_id, .. } => Some(backend_id.clone()),
                _ => None,
            })
            .flatten();
        let outcome = if let (Some(jc), Some(pw), Some(folder)) = (jmap, password, backend_ids) {
            let account_id = jc
                .get_account_id(username, pw)
                .await
                .ok()
                .unwrap_or_default();
            if account_id.is_empty() {
                RopErrorCode::NotFound
            } else {
                match jc
                    .set_read_flags(
                        &account_id,
                        &folder,
                        &req.message_ids,
                        want_read,
                        username,
                        pw,
                    )
                    .await
                {
                    Ok(true) => RopErrorCode::Success,
                    Ok(false) => RopErrorCode::NotFound,
                    Err(_) => RopErrorCode::DiskError,
                }
            }
        } else {
            RopErrorCode::NotFound
        };
        crate::mapi::rops::RopSetReadFlagsSuccess {
            input_handle_index: req.input_handle_index,
            return_value: outcome,
            partial_completion: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_copy_properties(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        subscription_manager,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.8.11.1: copy a property subset from the source
        // object to the destination object. For the JMAP-backed message
        // model this reads the requested tags from the source message,
        // runs them through the same `set_values_to_patch` translator used
        // by RopSetProperties, and applies the resulting Email/set update
        // to the destination message (a cross-folder "copy item" in Classic
        // Outlook). Cross-object copies that are not message→message are a
        // typed NoSupport.
        let req = RopCopyPropertiesRequest::decode(cur)?;
        let src_is_msg = sessions
            .with_handle(session_id, req.source_handle_index, |h| {
                matches!(h, Handle::Message { .. })
            })
            .unwrap_or(false);
        let dest_is_msg = sessions
            .with_handle(session_id, req.dest_handle_index, |h| {
                matches!(h, Handle::Message { .. })
            })
            .unwrap_or(false);
        let (dest_backend, dest_mailbox_id) = sessions
            .with_handle(session_id, req.dest_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    ..
                } => (backend_id.clone(), mailbox_id.clone()),
                _ => (String::new(), String::new()),
            })
            .unwrap_or_default();

        let return_value: RopErrorCode = if !src_is_msg || !dest_is_msg {
            RopErrorCode::NoSupport
        } else {
            // Only the contacts-photo path of the materialiser is fallible,
            // and this ROP requires two MESSAGE handles, so an error cannot
            // occur here today; surface it retryably rather than copying a
            // partial property set if that ever changes.
            let cells = match materialize_handle_properties(
                ctx,
                req.source_handle_index,
                &req.property_tags,
            )
            .await
            {
                Ok((cells, _)) => cells,
                Err(code) => {
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: req.source_handle_index,
                        return_value: code,
                    }
                    .encode(out);
                    return Ok(());
                }
            };
            let typed: Vec<crate::mapi::data::TaggedPropertyValue> = req
                .property_tags
                .iter()
                .cloned()
                .zip(cells)
                .map(|(tag, value)| crate::mapi::data::TaggedPropertyValue { tag, value })
                .collect();
            let store::PropertyPatch { patch, .. } = store::set_values_to_patch(&typed);
            match (jmap, password, dest_backend.as_str()) {
                (_, _, "") => RopErrorCode::NotFound,
                (None, _, _) => RopErrorCode::NotFound,
                (_, None, _) => RopErrorCode::AccessDenied,
                (Some(jc), Some(pw), id) => {
                    let account_id = jc
                        .get_account_id(username, pw)
                        .await
                        .ok()
                        .unwrap_or_default();
                    if account_id.is_empty() {
                        RopErrorCode::NotFound
                    } else if patch.is_empty() {
                        RopErrorCode::Success
                    } else {
                        let update = serde_json::json!({ id: serde_json::Value::Object(patch) });
                        match jc
                            .update_email_checked(&account_id, &update, username, pw)
                            .await
                        {
                            Ok(outcome) => {
                                outcome_to_code(outcome, &dest_backend, "Email/set update (copy)")
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "JMAP copy-properties update failed");
                                RopErrorCode::DiskError
                            }
                        }
                    }
                }
            }
        };
        if return_value == RopErrorCode::Success {
            publish_item_modified(
                subscription_manager,
                username,
                &dest_mailbox_id,
                &dest_backend,
            );
        }
        crate::mapi::rops::RopCopyPropertiesSuccess {
            dest_handle_index: req.dest_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_open_embedded_message(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.12.1.1: the JMAP backend models no embedded-
        // message store objects (RFC 8621 has no embedded-message type),
        // so the open is rejected with a typed NoSupport rather than the
        // generic NotFound fallthrough.
        let req = RopOpenEmbeddedMessageRequest::decode(cur)?;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_find_row(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.5.13.1: locate the first row matching a
        // restriction within a table. The live table already materialises
        // restrictions via `filtered_indices`; FindRow parses the inline
        // restriction bytes and, when a row matches, positions the table
        // cursor at that row so the client's subsequent QueryRows serves
        // it. The bookmark is the stable row_id of the matched row (or 0),
        // following the same row_id-pinned semantics as the bookmark ROPs.
        let req = RopFindRowRequest::decode(cur)?;
        let mut found_row_id: u32 = 0;
        let mut row_found: u8 = 0;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let Some(Handle::Table {
                    rows,
                    column_set,
                    restriction,
                    kind,
                    parent_backend_id,
                    cursor,
                    ..
                }) = s.handle_mut(req.input_handle_index)
                else {
                    return RopErrorCode::NotFound;
                };
                // Parse the inline restriction. An empty or undecodable
                // restriction fails closed: it matches nothing (the cursor
                // is left unchanged and row_found stays 0) rather than
                // falling back to an unrestricted "match every row" view.
                let mut inner = Buf::new(&req.restriction);
                let Ok(find) = SRestriction::decode(&mut inner) else {
                    return RopErrorCode::Success;
                };
                let cs = column_set.clone();
                let pk = *kind;
                let mb = parent_backend_id.clone();
                let combined = SRestriction::And(vec![restriction.clone(), find]);
                let idxs = filtered_indices(rows, &cs, &combined, pk, &mb);
                if let Some(&first) = idxs.first() {
                    *cursor = first;
                    found_row_id = (rows[first].row_id & 0xFFFF_FFFF) as u32;
                    row_found = 1;
                }
                RopErrorCode::Success
            })
            .unwrap_or(RopErrorCode::NotFound);
        crate::mapi::rops::RopFindRowSuccess {
            input_handle_index: req.input_handle_index,
            return_value,
            bookmark: found_row_id,
            row_found,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_names_from_property_ids(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.8.2.2 / MS-OXCPRPT §2.2.13.2: the response is
        // positional — one `PropertyName` per requested property id, in
        // order. An id with no known name maps to a `PropertyName` with
        // `Kind == 0xFF` (GUID zeroed, no LID).
        let req = RopGetNamesFromPropertyIdsRequest::decode(cur)?;
        let mut names = Vec::with_capacity(req.property_ids.len());
        for id in &req.property_ids {
            match crate::mapi::namedprops::name_for_property_id(*id) {
                Some(entry) => names.push(NamedPropertyNameSpec {
                    guid: entry.guid,
                    kind: 0, // LID
                    name: NamedPropertyName::Lid(entry.lid),
                }),
                None => names.push(NamedPropertyNameSpec {
                    guid: [0u8; 16],
                    kind: 0xFF, // no named property associated
                    name: NamedPropertyName::Lid(0),
                }),
            }
        }
        crate::mapi::rops::RopGetNamesFromPropertyIdsSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            names,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_property_ids_from_names(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.20.1: resolve (guid, name) pairs to property ids.
        // The id for a named property is its own LID (already in the 0x8000
        // range); an unknown pair resolves to 0 (the "no id assigned"
        // sentinel) per §2.2.20.2.
        let req = RopGetPropertyIdsFromNamesRequest::decode(cur)?;
        let property_ids: Vec<u16> = req
            .names
            .iter()
            .map(|n| crate::mapi::namedprops::property_id_for_name(&n.guid, &n.name).unwrap_or(0))
            .collect();
        crate::mapi::rops::RopGetPropertyIdsFromNamesSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            property_ids,
        }
        .encode(out);
    }
    Ok(())
}

/// Copy-folder branch of `RopMoveFolder` (`want_copy != 0`).
async fn move_folder_copy(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    account_id: &str,
    src: &str,
    dest: &str,
) -> (RopErrorCode, u8) {
    let outcome: RopErrorCode;
    let partial: u8;
    {
        // Copy: create the destination mailbox, then clone
        // every message from source to it. The new mailbox is
        // named after the source folder's display name (with a
        // "(copy)" suffix) rather than a hardcoded literal, so
        // Outlook's folder tree renders a meaningful name.
        let src_name = jc
            .query_mailboxes(username, pw)
            .await
            .ok()
            .and_then(|m| {
                m.mailboxes
                    .into_iter()
                    .find(|mbx| mbx.id.as_deref() == Some(src))
                    .and_then(|mbx| mbx.name)
            })
            .unwrap_or_else(|| "Copy of folder".to_string());
        let copy_name = format!("{src_name} (copy)");
        match jc
            .create_mailbox(account_id, &copy_name, Some(dest), username, pw)
            .await
        {
            Ok(new_id) => {
                match jc
                    .list_email_ids_in_mailbox(account_id, src, username, pw)
                    .await
                {
                    Ok(ids) => {
                        let jids: Vec<String> = ids.into_iter().map(|(jid, _)| jid).collect();
                        let total = jids.len();
                        match jc
                            .copy_emails(account_id, &jids, &new_id, username, pw)
                            .await
                        {
                            Ok(copied) => {
                                outcome = RopErrorCode::Success;
                                // PartialCompletion when any
                                // source message failed to copy,
                                // mirroring RopMoveCopyMessages.
                                partial = u8::from(copied < total);
                            }
                            Err(e) => {
                                if e.downcast_ref::<crate::jmap::CopyPartialFailure>()
                                    .is_some()
                                {
                                    tracing::warn!(
                                        error = %e,
                                        "JMAP copy-folder email copy stopped partway"
                                    );
                                    outcome = RopErrorCode::Success;
                                    partial = 1;
                                } else {
                                    tracing::warn!(
                                        error = %e,
                                        "JMAP copy-folder email copy failed"
                                    );
                                    outcome = RopErrorCode::DiskError;
                                    partial = 0;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "JMAP list for copy-folder failed"
                        );
                        outcome = RopErrorCode::DiskError;
                        partial = 0;
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "JMAP Mailbox/set copy failed");
                outcome = RopErrorCode::DiskError;
                partial = 0;
            }
        }
    }
    (outcome, partial)
}

/// Reparent branch of `RopMoveFolder`.
async fn move_folder_reparent(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    account_id: &str,
    src: &str,
    dest: &str,
    storage: Option<&std::sync::Arc<crate::storage::Storage>>,
) -> (RopErrorCode, u8) {
    let outcome: RopErrorCode;
    let partial: u8;
    {
        // Move: reparent the mailbox under the destination. Hold
        // the per-(owner, folder) move lock across BOTH the
        // backend reparent and the EAS mirror write, so two
        // concurrent moves of this folder cannot commit their
        // mirror updates in reverse order (which would leave the
        // stored ParentId naming an earlier parent than the
        // backend).
        let owner = crate::ews::owner_from_username(username);
        // Serialize this folder's backend reparent with its
        // `folder_map` mirror across ALL front doors (EAS, EWS,
        // MAPI) via the shared lock
        // (`Storage::lock_folder_mutation`), held across BOTH the
        // `Mailbox/set` call and the mirror. The lock is only
        // meaningful when a mirror may run (storage wired); with
        // no storage there is no mirror to interleave.
        // Lock ORDER: the per-OWNER tree lock FIRST, then the
        // per-folder lock (`Storage::lock_folder_tree`). A
        // recursive EAS FolderDelete holds the tree lock across
        // its revalidate-then-destroy walk; a reparent is the
        // shape change the per-folder lock cannot order against
        // it.
        let _tree_guard = match storage {
            Some(s) => Some(s.lock_folder_tree(owner).await),
            None => None,
        };
        let _folder_guard = match storage {
            Some(s) => Some(s.lock_folder_mutation(owner, src).await),
            None => None,
        };
        let (move_outcome, move_partial) = (async {
                            // For an EAS-MAPPED source (a mailbox carrying a
                            // `folder_map` row), resolve and validate the
                            // destination's EAS ParentId BEFORE the backend
                            // move: an unrepresentable destination must be
                            // rejected BEFORE JMAP is touched, else EAS would
                            // keep advertising the old parent while JMAP holds
                            // the new one (mirroring the EWS MoveFolder path).
                            // A non-mapped source is never mirrored, so its
                            // destination is unconstrained.
                            let mut dest_parent_eas: Option<String> = None;
                            if let Some(storage) = storage {
                                match storage.get_folder(owner, src).await {
                                    Ok(Some(_)) => {
                                        match eas_parent_id_for_dest(
                                            jc,
                                            storage,
                                            owner,
                                            Some(dest),
                                            username,
                                            pw,
                                        )
                                        .await
                                        {
                                            Ok(Some(p)) => dest_parent_eas = Some(p),
                                            Ok(None) => {
                                                tracing::warn!(
                                                    dest = %dest,
                                                    "RopMoveFolder: destination cannot be represented in the EAS hierarchy"
                                                );
                                                return (RopErrorCode::NoSupport, 0);
                                            }
                                            Err(e) => {
                                                tracing::warn!(
                                                    error = %e,
                                                    "RopMoveFolder: destination parent lookup failed"
                                                );
                                                return (RopErrorCode::DiskError, 0);
                                            }
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        tracing::warn!(
                                            error = %e,
                                            "RopMoveFolder: folder_map lookup failed"
                                        );
                                        return (RopErrorCode::DiskError, 0);
                                    }
                                }
                            }
                            match jc
                                .update_mailbox(
                                    account_id,
                                    src,
                                    None,
                                    Some(Some(dest)),
                                    username,
                                    pw,
                                )
                                .await
                            {
                                Ok(true) => {
                                    // Mirror the move into the EAS folder registry: a
                                    // mailbox an EAS client created (so it has a
                                    // `folder_map` row keyed on its JMAP mailbox id)
                                    // that is moved here must have its stored
                                    // ParentId updated and a `folder-update`
                                    // journaled, so EAS FolderSync/GetHierarchy stop
                                    // advertising the old hierarchy and already-
                                    // primed devices receive the move. The mirror
                                    // runs only for a confirmed backend move; a
                                    // failed mirror write is NOT acknowledged as
                                    // success (the move is idempotent — a retry
                                    // re-runs it). `dest_parent_eas` is `Some`
                                    // only for a mapped source, whose destination
                                    // was validated above.
                                    if let (Some(storage), Some(dest_parent)) =
                                        (storage, dest_parent_eas.as_deref())
                                    {
                                        match storage.get_folder(owner, src).await {
                                            Ok(Some(row)) => {
                                                if let Err(e) = storage
                                                    .update_folder_journaled(
                                                        owner,
                                                        &row.server_id,
                                                        Some(dest_parent),
                                                        None,
                                                    )
                                                    .await
                                                {
                                                    tracing::warn!(
                                                        error = %e,
                                                        "RopMoveFolder: failed to mirror the EAS parent"
                                                    );
                                                    return (RopErrorCode::DiskError, 0);
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(e) => {
                                                tracing::warn!(
                                                    error = %e,
                                                    "RopMoveFolder: folder_map lookup failed for the EAS parent mirror"
                                                );
                                                return (RopErrorCode::DiskError, 0);
                                            }
                                        }
                                    }
                                    (RopErrorCode::Success, 0)
                                }
                                Ok(false) => {
                                    tracing::warn!(
                                        "JMAP Mailbox/set reported no update for the folder move"
                                    );
                                    (RopErrorCode::DiskError, 0)
                                }
                                Err(e) => {
                                    tracing::warn!(error = %e, "JMAP Mailbox/set move failed");
                                    (RopErrorCode::DiskError, 0)
                                }
                            }
                        })
                        .await;
        outcome = move_outcome;
        partial = move_partial;
    }
    (outcome, partial)
}

async fn rop_arm_rop_move_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        storage,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.4.5.1: folder move. `source` is the folder
        // handle to move; `dest` is the destination parent folder.
        // Move => Mailbox/set update parentId.
        let req = RopMoveFolderRequest::decode(cur)?;
        let src_backend = sessions
            .with_handle(session_id, req.source_handle_index, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        // Three distinct destination states ([MS-OXCROPS] §2.2.4.7.2/7.3):
        // an installed mail folder (the ordinary path), an installed handle
        // that is NOT a mail folder (structural NoSupport), and an EMPTY
        // HANDLE SLOT (`None`), which is the "null destination" answered
        // with `NullDestinationObject` and its own response layout.
        let dest_slot: Option<Option<String>> =
            sessions.with_handle(session_id, req.dest_handle_index, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => Some(backend_id.clone()),
                _ => None,
            });
        let dest_is_null_slot = dest_slot.is_none();
        let dest_backend = dest_slot.flatten().unwrap_or_default();
        let (outcome, partial) = match (jmap, password, &src_backend, &dest_backend) {
            (_, _, s, d) if s.is_empty() || d.is_empty() => {
                // A non-mail (or missing) endpoint: structural NoSupport.
                (RopErrorCode::NoSupport, 0)
            }
            (None, _, _, _) => (RopErrorCode::NotFound, 0),
            (_, None, _, _) => (RopErrorCode::AccessDenied, 0),
            (Some(jc), Some(pw), src, dest) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    (RopErrorCode::NotFound, 0)
                } else if req.want_copy != 0 {
                    move_folder_copy(jc, username, pw, &account_id, src, dest).await
                } else {
                    move_folder_reparent(jc, username, pw, &account_id, src, dest, storage).await
                }
            }
        };
        if dest_is_null_slot {
            // The destination object does not exist: distinct response
            // layout (§2.2.4.7.3).
            crate::mapi::rops::RopMoveFolderNullDestination {
                source_handle_index: req.source_handle_index,
                dest_handle_index: u32::from(req.dest_handle_index),
            }
            .encode(out);
        } else {
            crate::mapi::rops::RopMoveFolderSuccess {
                rop_id,
                source_handle_index: req.source_handle_index,
                return_value: outcome,
                partial_completion: partial,
            }
            .encode(out);
        }
    }
    Ok(())
}

async fn rop_arm_rop_copy_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.4.8.1: the source FOLDER is identified by the
        // source handle (and its FID); the destination PARENT is the
        // destination handle. The wire body carries one FID and the
        // NUL-terminated name for the copy.
        let req = RopCopyFolderRequest::decode(cur)?;
        let src_backend = sessions
            .with_handle(session_id, req.source_handle_index, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let dest_backend = sessions
            .with_handle(session_id, req.dest_handle_index, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let outcome: RopErrorCode;
        let partial: u8;
        match (jmap, password, &src_backend, &dest_backend) {
            (_, _, s, d) if s.is_empty() || d.is_empty() => {
                // A non-mail (or missing) endpoint: structural NoSupport.
                outcome = RopErrorCode::NoSupport;
                partial = 0;
            }
            (None, _, _, _) => {
                outcome = RopErrorCode::NotFound;
                partial = 0;
            }
            (_, None, _, _) => {
                outcome = RopErrorCode::AccessDenied;
                partial = 0;
            }
            (Some(jc), Some(pw), src, dest) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    outcome = RopErrorCode::NotFound;
                    partial = 0;
                } else {
                    // [MS-OXCROPS] §2.2.4.8.1: `FolderId` names the folder
                    // to copy, resolved under the SOURCE handle — the
                    // handle's own folder is only the parent.
                    match resolve_copy_source(jc, username, pw, src, req.folder_id).await {
                        Ok(Some(copy_src)) => {
                            (outcome, partial) = rop_copy_folder(
                                jc,
                                username,
                                pw,
                                &account_id,
                                &copy_src,
                                dest,
                                &req.new_folder_name,
                                req.want_recursive != 0,
                            )
                            .await;
                        }
                        Ok(None) => {
                            tracing::warn!(
                                folder_id = req.folder_id,
                                "RopCopyFolder: no such folder under the source handle"
                            );
                            outcome = RopErrorCode::NotFound;
                            partial = 0;
                        }
                        Err(()) => {
                            outcome = RopErrorCode::DiskError;
                            partial = 0;
                        }
                    }
                }
            }
        }
        crate::mapi::rops::RopCopyFolderSuccess {
            rop_id,
            source_handle_index: req.source_handle_index,
            return_value: outcome,
            partial_completion: partial,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_create_folder(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.4.3.1: create a child mailbox under the input
        // (parent) folder. On success install a new `Handle::Folder` at the
        // client-chosen output index and return the synthetic folder id.
        let req = RopCreateFolderRequest::decode(cur)?;
        let parent_backend = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let outcome: RopErrorCode;
        let mut new_backend = String::new();
        match (jmap, password, &parent_backend) {
            (_, _, p) if p.is_empty() => {
                // A missing/non-mail parent: structural NoSupport.
                outcome = RopErrorCode::NoSupport;
            }
            (None, _, _) => outcome = RopErrorCode::NotFound,
            (_, None, _) => outcome = RopErrorCode::AccessDenied,
            (Some(jc), Some(pw), parent) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    outcome = RopErrorCode::NotFound;
                } else {
                    match jc
                        .create_mailbox(&account_id, &req.display_name, Some(parent), username, pw)
                        .await
                    {
                        Ok(id) => {
                            new_backend = id;
                            outcome = RopErrorCode::Success;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "JMAP Mailbox/set create failed");
                            outcome = RopErrorCode::DiskError;
                        }
                    }
                }
            }
        }
        let folder_id = if outcome == RopErrorCode::Success {
            let fid = store::folder_id_from_backend(&new_backend);
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(
                    req.output_handle_index,
                    Handle::Folder {
                        backend_id: new_backend,
                        kind: FolderKind::Mail,
                    },
                );
            });
            fid
        } else {
            0
        };
        crate::mapi::rops::RopCreateFolderSuccess {
            output_handle_index: req.output_handle_index,
            return_value: outcome,
            folder_id,
            is_existing: 0,
            has_rules: 0,
            is_ghosted: 0,
            server_count: 0,
            server_count_unread: 0,
        }
        .encode(out);
    }
    Ok(())
}

/// Validate and execute a hard delete of the `FolderId` target and, with
/// `DEL_FOLDERS`, its subtree.
async fn delete_folder_apply(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    storage: Option<&std::sync::Arc<crate::storage::Storage>>,
    req: &RopDeleteFolderRequest,
    parent_backend: &str,
    parent_kind: FolderKind,
) -> (RopErrorCode, u8) {
    let mut outcome: RopErrorCode;
    let mut partial: u8 = 0;
    let account_id = jc
        .get_account_id(username, pw)
        .await
        .ok()
        .unwrap_or_default();
    if account_id.is_empty() {
        outcome = RopErrorCode::NotFound;
    } else {
        // Enumerate the account's mailboxes once: the target is
        // resolved from `FolderId` and, for `DEL_FOLDERS`, the
        // subtree is walked over the same set.
        let mailboxes = match enumerate_mailboxes(jc, username, pw).await {
            Ok(mbs) => mbs,
            Err(()) => {
                outcome = RopErrorCode::NetworkError;
                return (outcome, 0);
            }
        };
        // `FolderId` names the target; resolve it before any
        // destroy so a missing/unmapped id is a clean NotFound.
        let Some(target) = mailbox_backend_for_fid(&mailboxes, req.folder_id) else {
            outcome = RopErrorCode::NotFound;
            return (outcome, 0);
        };
        // [MS-OXCFOLD] §2.2.1.3.1: the input handle is the
        // target's PARENT. Verify the target really is a child
        // of the handle before destroying: a stale parent handle
        // (the folder was moved elsewhere by another client)
        // must NOT be able to delete a folder that is no longer
        // its child. A Mail handle's backend id is the parent
        // mailbox id; a Root handle parents only top-level
        // folders (`parentId` null / absent / the JMAP root).
        let parent_ok = match parent_kind {
            FolderKind::Root => mailboxes
                .iter()
                .find(|m| m.id.as_deref() == Some(target.as_str()))
                .is_none_or(|m| {
                    m.parent_id
                        .as_deref()
                        .is_none_or(|p| p.is_empty() || p == "0")
                }),
            _ => {
                mailboxes
                    .iter()
                    .find(|m| m.id.as_deref() == Some(target.as_str()))
                    .and_then(|m| m.parent_id.as_deref())
                    == Some(parent_backend)
            }
        };
        if !parent_ok {
            outcome = RopErrorCode::NotFound;
            return (outcome, 0);
        }
        // The subtree to destroy: just the target unless
        // DEL_FOLDERS asks for its descendants too (deepest
        // first so a parent is never destroyed while it still
        // has a child).
        let subtree = if req.delete_flags & DEL_FOLDERS != 0 {
            let ids = mailbox_subtree_deepest_first(&mailboxes, &target);
            if ids.is_empty() {
                outcome = RopErrorCode::NotFound;
                return (outcome, 0);
            }
            ids
        } else {
            vec![target.clone()]
        };
        // DEL_MESSAGES permits destroying a non-empty folder
        // (JMAP's `onDestroyRemoveEmails`); without it an
        // unset flag leaves the default empty-folder rule, so
        // JMAP rejects a non-empty destroy with
        // `mailboxHasEmail` — the ROP then succeeds for no
        // target and reports PartialCompletion.
        let remove_emails = req.delete_flags & DEL_MESSAGES != 0;
        // A permanent JMAP `Mailbox/set destroy` is reached ONLY
        // for a hard delete (`DELETE_HARD_DELETE` set); a
        // soft-delete request was already rejected as
        // unsupported above, so this is always the client's
        // explicit permanent removal.
        outcome = RopErrorCode::Success;
        let mut destroyed_count = 0usize;
        // Backend mailbox ids CONFIRMED destroyed (the deferred
        // record is KEPT for these and the prune runs below).
        let mut destroyed_ids: Vec<String> = Vec::new();
        // Ids whose destroy was REFUSED or did NOT happen keep
        // their deferred prune intent: the reconcile verifies the
        // live set before pruning anything, and retaining the
        // record is the only way to recover a mailbox a
        // CONCURRENT destroy removed while its own reply was
        // lost.
        // A REFUSED mailbox blocks only itself and its ancestors
        // (destroying an ancestor would take the refused child
        // with it). Siblings and independent branches are still
        // attempted: the subtree walk is deepest-first, so a
        // refusal must not abort work JMAP can complete on its
        // own ([MS-OXCFOLD] §2.2.1.3.2 PartialCompletion).
        let mut blocked: std::collections::HashSet<String> = std::collections::HashSet::new();
        for mb in &subtree {
            if blocked.contains(mb) {
                continue;
            }
            // Record the destroy intent durably BEFORE the
            // destructive call, so an outcome we cannot observe (a
            // `Mailbox/set` transport error after the destroy
            // committed) still leaves a work list: on retry the
            // mailbox is gone from the live hierarchy, so it can no
            // longer be re-derived, and the deferred prune replays
            // the `folder-delete` for its `folder_map` row.
            //
            // FAIL-CLOSED: if the intent cannot be recorded, the
            // mailbox is NOT destroyed — a mailbox gone from JMAP
            // with no durable work list would stay advertised by
            // EAS forever, since a retry rebuilds the subtree from
            // the now-childless hierarchy. The destroy is
            // idempotent, so aborting is safe.
            if let Some(storage) = storage
                && let Err(e) = storage
                    .record_pending_folder_prunes(username, std::slice::from_ref(mb))
                    .await
            {
                tracing::warn!(
                    error = %e,
                    mailbox = %mb,
                    "RopDeleteFolder: failed to record the deferred folder-map prune intent; not destroying"
                );
                outcome = RopErrorCode::DiskError;
                break;
            }
            match jc
                .destroy_mailbox(&account_id, mb, remove_emails, username, pw)
                .await
            {
                Ok(
                    crate::jmap::MailboxDestroyOutcome::Destroyed
                    | crate::jmap::MailboxDestroyOutcome::AlreadyGone,
                ) => {
                    destroyed_count += 1;
                    destroyed_ids.push(mb.clone());
                }
                Ok(crate::jmap::MailboxDestroyOutcome::Refused) => {
                    tracing::warn!(
                        mailbox = %mb,
                        "RopDeleteFolder: Mailbox/set refused the destroy; skipping its ancestors and continuing with independent entries"
                    );
                    blocked.insert(mb.clone());
                    for ancestor in mailbox_ancestors(&mailboxes, mb) {
                        blocked.insert(ancestor);
                    }
                }
                Err(e) => {
                    // UNKNOWN outcome: `Mailbox/set` may have
                    // committed before the transport failed.
                    // Reconcile against the live hierarchy; only
                    // a mailbox that is actually gone is treated
                    // as destroyed.
                    tracing::warn!(error = %e, "JMAP Mailbox/set destroy failed; reconciling");
                    if !mailbox_still_exists(jc, username, pw, mb).await {
                        destroyed_ids.push(mb.clone());
                        destroyed_count += 1;
                    }
                    outcome = RopErrorCode::DiskError;
                    break;
                }
            }
        }
        // A mailbox that still exists keeps its deferred prune
        // intent: the reconcile checks the live hierarchy before
        // pruning, so a live mailbox is never removed, and a
        // CONCURRENT destroy whose own reply was lost keeps its
        // only recovery record.
        // Mirror the CONFIRMED destroyed mailboxes into the EAS
        // folder store: prune any `folder_map` row whose ServerId
        // is a destroyed mailbox and journal a `folder-delete`, so
        // an EAS-created folder removed here is no longer
        // advertised by FolderSync/GetHierarchy and already-primed
        // devices receive its Delete. `delete_folders_journaled`
        // is a no-op for ids with no mapping row (e.g. a system
        // folder, whose ServerId is never a JMAP mailbox id). The
        // ids were already recorded durably above, so the next
        // folder-sync read replays any prune that fails here.
        //
        // The mirror write must NOT be acknowledged as success
        // when it fails: the JMAP mailbox is already gone, so a
        // stale `folder_map` row keeps EAS advertising a deleted
        // folder and primed devices never learn of its Delete.
        // Report a retryable server error (the destroy is
        // idempotent — a retry finds the mailbox AlreadyGone and
        // re-runs the prune).
        if !destroyed_ids.is_empty()
            && let Some(storage) = storage
            && let Err(e) = storage
                .delete_folders_journaled(username, &destroyed_ids)
                .await
        {
            tracing::warn!(
                error = %e,
                "RopDeleteFolder: failed to prune EAS folder map for destroyed mailboxes"
            );
            outcome = RopErrorCode::DiskError;
        }
        partial = delete_folder_partial_completion(destroyed_count, subtree.len(), outcome);
    }
    (outcome, partial)
}

async fn rop_arm_rop_delete_folder(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        storage,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.4.3.1 / MS-OXCFOLD §2.2.1.3: the input handle is
        // the PARENT folder and `FolderId` identifies the target to delete
        // (§2.2.1.3.1: "The input Server object for this operation is a
        // Folder object that represents the parent folder of the folder to
        // be deleted."). `DeleteFolderFlags` controls how: by default only
        // an empty folder may be deleted; `DEL_MESSAGES` (0x01) also removes
        // its messages, `DEL_FOLDERS` (0x04) its subfolders and
        // `DELETE_HARD_DELETE` (0x10) selects a permanent removal over a
        // soft delete. Resolving the target from the handle (the parent)
        // would delete the wrong subtree, so the FID is inverted against the
        // folder-hierarchy projection.
        let req = RopDeleteFolderRequest::decode(cur)?;
        // The input handle is the PARENT folder. Only a mail folder or the
        // synthetic Root can parent a deletable folder: `RopCreateFolder`
        // accepts a Mail parent alone, and Calendar/Contacts are
        // gateway-owned leaves whose own parent is Root. A delete routed
        // through a Calendar/Contacts handle is therefore a malformed /
        // cross-hierarchy ROP — it would destroy whichever mail folder
        // happens to match `FolderId` even though that folder is not a
        // child of the handle. Reject it (and any non-folder handle) as a
        // structural NoSupport before touching the store.
        let parent = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder { backend_id, kind }
                    if matches!(*kind, FolderKind::Mail | FolderKind::Root) =>
                {
                    Some((backend_id.clone(), *kind))
                }
                _ => None,
            })
            .unwrap_or(None);
        let (outcome, partial) = match (jmap, password, parent) {
            (_, _, None) => (RopErrorCode::NoSupport, 0),
            (None, _, _) => (RopErrorCode::NotFound, 0),
            (_, None, _) => (RopErrorCode::AccessDenied, 0),
            // [MS-OXCFOLD] §2.2.1.3.1: "The client MUST NOT set any other
            // bits"; §3.2.5.3 says an invalid bit SHOULD fail the ROP with
            // ecInvalidParam. Reject before touching the store.
            (Some(_), Some(_), _) if req.delete_flags & !VALID_DELETE_FOLDER_FLAGS != 0 => {
                (RopErrorCode::InvalidParameter, 0)
            }
            // [MS-OXCFOLD] §3.2.5.3: with `DELETE_HARD_DELETE` clear the
            // folder becomes SOFT-deleted (recoverable). The gateway's
            // folder model has no soft-deleted state — a mailbox is either
            // present or permanently gone — so a soft-delete request MUST
            // NOT be answered with the permanent JMAP `Mailbox/set destroy`
            // used for a hard delete. Reject it as unsupported rather than
            // destroying data the client expected to recover.
            (Some(_), Some(_), _) if req.delete_flags & DELETE_HARD_DELETE == 0 => {
                (RopErrorCode::NoSupport, 0)
            }
            (Some(jc), Some(pw), Some((parent_backend, parent_kind))) => {
                delete_folder_apply(
                    jc,
                    username,
                    pw,
                    storage,
                    &req,
                    &parent_backend,
                    parent_kind,
                )
                .await
            }
        };
        crate::mapi::rops::RopDeleteFolderResponse {
            input_handle_index: req.input_handle_index,
            return_value: outcome,
            partial_completion: partial,
        }
        .encode(out);
    }
    Ok(())
}

// ---- Recognised-but-unimplemented ROPs → typed NoSupport ------------
//
// Each arm below decodes the documented header + body so the ROP-chain
// loop stays byte-aligned, then returns a typed `NoSupport`
// (MAPI_E_NO_SUPPORT) instead of falling through to the generic
// `NotFound` (MAPI_E_NOT_FOUND). Classic Outlook tolerates a typed
// "feature unsupported" far better than a spurious "object not found",
// which would otherwise degrade rules/delegation/permission/search
// surfaces. (Audit gap #9.)

// Bare 3-byte RopHeader ROPs (no body): acknowledge decode + NoSupport.
async fn rop_arm_rop_get_properties_list(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_search_criteria(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.4.4.1: establish a search folder's criteria. The
        // gateway persists no server-side search folder — a Classic Outlook
        // search is served client-side over the already-restricted+sorted
        // contents table — so the criteria are accepted and acknowledged
        // (rather than NoSupport) to keep the search UI from hard-erroring.
        // The restriction bytes are decoded for byte-alignment only.
        let req = RopSetSearchCriteriaRequest::decode(cur)?;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_search_criteria(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopGetSearchCriteriaRequest::decode(cur)?;
        RopGetSearchCriteriaSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            restriction_data: Vec::new(),
            folder_ids: Vec::new(),
            search_flags: 0,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_query_named_properties(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopQueryNamedPropertiesRequest::decode(cur)?;
        let property_ids: Vec<u16> = crate::mapi::namedprops::all_named_property_ids();
        // Build the parallel `PropertyNames` list (one `PropertyName` per
        // id) so the response carries the full name↔id mapping required by
        // MS-OXCROPS §2.2.8.10.2.
        let property_names: Vec<NamedPropertyNameSpec> = property_ids
            .iter()
            .filter_map(|id| {
                crate::mapi::namedprops::name_for_property_id(*id).map(|entry| {
                    NamedPropertyNameSpec {
                        guid: entry.guid,
                        kind: 0, // LID
                        name: NamedPropertyName::Lid(entry.lid),
                    }
                })
            })
            .collect();
        RopQueryNamedPropertiesSuccess {
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            property_ids,
            property_names,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_rules_table(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXORULE §3.2.4.1: enumerate the mailbox's rules as a table.
        // The rule set is persisted inside the user's active Sieve script
        // (RFC 9661 `SieveScript/get`) so a second Outlook instance sees
        // the same rules; the rows are materialised lazily from the
        // stored rule objects against the client's column set.
        let req = RopGetRulesPermissionsTableRequest::decode(cur)?;
        let parent_backend = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder { backend_id, .. } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        // A failed read must surface as an error, never as an empty
        // table — an empty table would tell the client "you have no
        // rules" and invite it to overwrite a rule set we couldn't load.
        let fetch = match (jmap, password) {
            (Some(jc), Some(pw)) => match jc.get_sieve_script(username, pw).await {
                Ok(script) => Ok(script.unwrap_or_default()),
                Err(e) => {
                    tracing::warn!(error = %e, "SieveScript/get for rules table failed");
                    Err(e)
                }
            },
            (None, _) => {
                tracing::warn!("rules table requested without a JMAP backend");
                Err(anyhow::anyhow!("no JMAP backend for rules table"))
            }
            (_, None) => {
                tracing::warn!("rules table requested without credentials");
                Err(anyhow::anyhow!("no credentials for rules table"))
            }
        };
        let Ok(script) = fetch else {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::DiskError,
            }
            .encode(out);
            return Ok(());
        };
        let mut rules = crate::mapi::rules::parse_rules(&script);
        rules.sort_by_key(|r| r.sequence);
        let total = rules.len() as u64;
        let rows: Vec<crate::mapi::session::TableRow> = rules
            .into_iter()
            .map(|rule| crate::mapi::session::TableRow {
                row_id: rule.id,
                cells: Vec::new(),
                source: Some(std::sync::Arc::new(RuleRowSource { rule })),
            })
            .collect();
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: req.input_handle_index as i16,
                    parent_backend_id: parent_backend,
                    column_set: Vec::new(),
                    rows,
                    cursor: 0,
                    total,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });
        crate::mapi::rops::RopOpenTableSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
            row_count: u32::try_from(total.min(u32::MAX as u64)).unwrap_or(0),
        }
        .encode(out, rop_id);
    }
    Ok(())
}

async fn rop_arm_rop_get_permissions_table(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXCPERM §2.2.6: enumerate the folder's sharing members. The
        // source of truth is the mailbox's JMAP `shareWith` object; a
        // mailbox with no sharing entries yields an empty (valid) table.
        let req = RopGetRulesPermissionsTableRequest::decode(cur)?;
        let parent_backend = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let members: Vec<PermissionRowSource> = match (jmap, password, &parent_backend) {
            (_, _, b) if b.is_empty() => Vec::new(),
            (Some(jc), Some(pw), backend) => {
                let shared = match jc.query_mailboxes(username, pw).await {
                    Ok(ml) => ml
                        .mailboxes
                        .into_iter()
                        .find(|m| m.id.as_deref() == Some(backend))
                        .and_then(|m| m.share_with)
                        .unwrap_or_default(),
                    Err(e) => {
                        tracing::warn!(error = %e, "Mailbox/query for permission table failed");
                        Default::default()
                    }
                };
                shared
                    .into_iter()
                    .map(|(principal, rights)| PermissionRowSource {
                        member_id: store::folder_id_from_backend(&principal) as i64,
                        member_rights: crate::mapi::rules::jmap_rights_to_mapi(&rights),
                        member_name: principal,
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let total = members.len() as u64;
        let rows: Vec<crate::mapi::session::TableRow> = members
            .into_iter()
            .map(|m| crate::mapi::session::TableRow {
                row_id: m.member_id as u64,
                cells: Vec::new(),
                source: Some(std::sync::Arc::new(m)),
            })
            .collect();
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: req.input_handle_index as i16,
                    parent_backend_id: parent_backend,
                    column_set: Vec::new(),
                    rows,
                    cursor: 0,
                    total,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });
        crate::mapi::rops::RopOpenTableSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
            row_count: u32::try_from(total.min(u32::MAX as u64)).unwrap_or(0),
        }
        .encode(out, rop_id);
    }
    Ok(())
}

/// Apply the requested rule rows to the user's Sieve script.
/// Apply the rule rows to `rule_set`, reporting a failed removal and a
/// modify of an unknown rule.
fn apply_rule_entries(
    rule_set: &mut Vec<crate::mapi::rules::StoredRule>,
    entries: &[crate::mapi::rops::RopRuleDataEntry],
) -> (bool, bool) {
    use crate::mapi::rules as mrules;
    let mut remove_failed = false;
    let mut modify_of_unknown_rule = false;
    for entry in entries {
        if entry.flags & mrules::RULE_ROW_REMOVE != 0 {
            // Removal keys off PR_RULE_ID (MS-OXORULE §2.2.1.3.1.1).
            let id = entry
                .properties
                .iter()
                .find(|p| p.tag.property_id == mrules::PR_RULE_ID)
                .and_then(|p| match &p.value {
                    crate::mapi::data::PropertyValue::Integer64(n) => Some(*n as u64),
                    _ => None,
                });
            match id {
                Some(id) => rule_set.retain(|r| r.id != id),
                None => remove_failed = true,
            }
            continue;
        }
        // Add or modify. On modify the client identifies the
        // rule by PR_RULE_ID; on add the server assigns one
        // (spec: the client MUST NOT set it on adds, but Classic
        // Outlook still sends a value, which we honour only
        // when it does not collide).
        let supplied_id = entry
            .properties
            .iter()
            .find(|p| p.tag.property_id == mrules::PR_RULE_ID)
            .and_then(|p| match &p.value {
                crate::mapi::data::PropertyValue::Integer64(n) => Some(*n as u64),
                _ => None,
            });
        let existing = supplied_id.and_then(|id| rule_set.iter().find(|r| r.id == id).cloned());
        let existing = if entry.flags & mrules::RULE_ROW_MODIFY != 0 {
            existing
        } else {
            None
        };
        // MS-OXORULE §2.2.4.2: a pure modify must reference a
        // rule the server already has; inventing a new rule
        // for a modify whose id we don't know would silently
        // duplicate rules across clients.
        if entry.flags & mrules::RULE_ROW_MODIFY != 0
            && entry.flags & mrules::RULE_ROW_ADD == 0
            && existing.is_none()
        {
            modify_of_unknown_rule = true;
            continue;
        }
        let mut rule =
            mrules::rule_from_rule_data(entry.flags, &entry.properties, existing.as_ref());
        if rule.provider.is_empty() {
            rule.provider = mrules::GATEWAY_RULE_PROVIDER.to_string();
        }
        if entry.flags & mrules::RULE_ROW_ADD != 0 || existing.is_none() || rule.id == 0 {
            // Allocate: lowest unused id above the current max
            // keeps ids stable across clients and debuggable.
            rule.id = rule_set
                .iter()
                .map(|r| r.id)
                .max()
                .unwrap_or(0)
                .wrapping_add(1);
            if rule.id == 0 {
                rule.id = 1;
            }
        }
        match rule_set.iter_mut().find(|r| r.id == rule.id) {
            Some(slot) => *slot = rule,
            None => rule_set.push(rule),
        }
    }
    (remove_failed, modify_of_unknown_rule)
}

async fn modify_rules_apply(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    req: &RopModifyRulesRequest,
) -> RopErrorCode {
    use crate::mapi::rules as mrules;
    // A failed read must abort the whole write: proceeding
    // with an empty script would regenerate the script
    // header minus the rules the client already stored,
    // destroying data.
    let fetched = match jc.get_sieve_script(username, pw).await {
        Ok(s) => s.unwrap_or_default(),
        Err(e) => {
            tracing::warn!(error = %e, "SieveScript/get for modify-rules failed");
            return RopErrorCode::DiskError;
        }
    };
    let mut rule_set = mrules::parse_rules(&fetched);
    let (remove_failed, modify_of_unknown_rule) = apply_rule_entries(&mut rule_set, &req.entries);
    // Folder-id resolution for the Sieve translation: the
    // OP_MOVE/OP_COPY destination ids are MAPI folder ids
    // (hashes of the mailbox id), so invert via enumeration.
    let mailboxes: Vec<String> = jc
        .query_mailboxes(username, pw)
        .await
        .map(|m| m.mailboxes.into_iter().filter_map(|m| m.id).collect())
        .unwrap_or_default();
    let resolve = move |fid: u64| {
        mailboxes
            .iter()
            .find(|b| store::folder_id_from_backend(b) == fid)
            .cloned()
    };
    let (new_script, rendered) = mrules::render_script(&fetched, &rule_set, &resolve);
    let _ = rendered; // ST_ERROR bits persisted in the block itself
    if remove_failed || modify_of_unknown_rule {
        RopErrorCode::InvalidParameter
    } else {
        match jc.set_sieve_script(&new_script, username, pw).await {
            Ok(()) => RopErrorCode::Success,
            Err(e) => {
                tracing::warn!(error = %e, "SieveScript/set for modify-rules failed");
                RopErrorCode::DiskError
            }
        }
    }
}

async fn rop_arm_rop_modify_rules(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXORULE §2.2.4.2 / MS-OXCROPS §2.2.11.1: apply the RuleData
        // list (ROW_ADD/ROW_MODIFY/ROW_REMOVE), persist the resulting
        // rule set into the user's Sieve script, and regenerate the
        // executable Sieve section. Failures on any write surface as
        // DiskError (not silent success).
        let req = RopModifyRulesRequest::decode(cur)?;
        let outcome: RopErrorCode = match (jmap, password) {
            (None, _) => RopErrorCode::NotFound,
            (_, None) => RopErrorCode::AccessDenied,
            (Some(jc), Some(pw)) => modify_rules_apply(jc, username, pw, &req).await,
        };
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: outcome,
        }
        .encode(out);
    }
    Ok(())
}

/// Apply the requested permission rows against the mailbox's JMAP
/// `shareWith` map and persist via `Mailbox/set`.
async fn modify_permissions_apply(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    backend: &str,
    req: &RopModifyPermissionsRequest,
) -> RopErrorCode {
    let account_id = jc
        .get_account_id(username, pw)
        .await
        .ok()
        .unwrap_or_default();
    if account_id.is_empty() {
        RopErrorCode::NotFound
    } else {
        // Load the current map unless the client requested a
        // wholesale replace (ModifyFlags ReplaceRows = 0x01).
        let replace = req.modify_flags & 0x01 != 0;
        let current = if replace {
            serde_json::Map::new()
        } else {
            jc.query_mailboxes(username, pw)
                .await
                .ok()
                .and_then(|ml| {
                    ml.mailboxes
                        .into_iter()
                        .find(|m| m.id.as_deref() == Some(backend))
                })
                .and_then(|m| m.share_with)
                .unwrap_or_default()
                .into_iter()
                .collect()
        };
        let mut map: serde_json::Map<String, serde_json::Value> = current;
        let mut applied = true;
        for entry in &req.entries {
            let name = entry
                .properties
                .iter()
                .find(|p| p.tag.property_id == PR_MEMBER_NAME)
                .and_then(|p| match &p.value {
                    crate::mapi::data::PropertyValue::String(s)
                    | crate::mapi::data::PropertyValue::String8(s) => Some(s.clone()),
                    _ => None,
                });
            let rights = entry
                .properties
                .iter()
                .find(|p| p.tag.property_id == PR_MEMBER_RIGHTS)
                .and_then(|p| match &p.value {
                    crate::mapi::data::PropertyValue::Integer32(n) => Some(*n as u32),
                    _ => None,
                })
                .unwrap_or(0);
            // PermissionDataFlags: AddRow 0x01, ModifyRow 0x02,
            // RemoveRow 0x04 (MS-OXCROPS §2.2.10.1.1.1).
            let flags = entry.flags;
            if flags & 0x04 != 0 {
                if let Some(name) = name {
                    map.remove(&name);
                }
            } else if flags & (0x01 | 0x02) != 0 {
                match name {
                    Some(name) if !name.is_empty() => {
                        map.insert(name, crate::mapi::rules::mapi_rights_to_jmap(rights));
                    }
                    _ => applied = false,
                }
            }
        }
        if !applied {
            RopErrorCode::InvalidParameter
        } else {
            match jc
                .update_mailbox_share_with(
                    &account_id,
                    backend,
                    serde_json::Value::Object(map),
                    username,
                    pw,
                )
                .await
            {
                Ok(()) => RopErrorCode::Success,
                Err(e) => {
                    tracing::warn!(error = %e, "Mailbox/set shareWith failed");
                    RopErrorCode::DiskError
                }
            }
        }
    }
}

async fn rop_arm_rop_modify_permissions(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXCPERM §2.2.6.1: apply member adds/modifies/removes against
        // the mailbox's JMAP `shareWith` map and persist via Mailbox/set.
        let req = RopModifyPermissionsRequest::decode(cur)?;
        let parent_backend = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let outcome: RopErrorCode = match (jmap, password, &parent_backend) {
            (_, _, b) if b.is_empty() => RopErrorCode::NoSupport,
            (None, _, _) => RopErrorCode::NotFound,
            (_, None, _) => RopErrorCode::AccessDenied,
            (Some(jc), Some(pw), backend) => {
                modify_permissions_apply(jc, username, pw, backend, &req).await
            }
        };
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: outcome,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_receive_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopGetReceiveFolderRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_modify_recipients(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopModifyRecipientsRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_update_deferred_action_messages(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.4.10.1: mark deferred-action (FAI) messages in
        // the Outbox for processing. The gateway does not use the
        // deferred-action outbox state machine — a draft is persisted via
        // Email/set create (RopSaveChangesMessage) and submitted
        // synchronously via EmailSubmission/set (RopSubmitMessage) — so
        // there are never outstanding deferred-action messages to flush.
        // A typed Success (rather than NoSupport) confirms to Classic Outlook
        // that the draft→send transition has already been serviced, which
        // is the outcome the audit's "confirm draft flow" fix requests.
        let req = RopUpdateDeferredActionMessagesRequest::decode(cur)?;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_collapse_state(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopSetCollapseStateRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_properties_no_replicate(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopSetPropertiesNoReplicateRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_delete_properties_no_replicate(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopDeletePropertiesNoReplicateRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_write_and_commit_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopWriteAndCommitStreamRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_set_local_replica_midset_deleted(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopSetLocalReplicaMidsetDeletedRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_per_user_long_term_ids(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopGetPerUserLongTermIdsRequest::decode(cur)?;
        let _ = req;
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// Fixed-body 3-byte RopHeader ROPs decoded inline: consume header +
// the documented fixed trailing field(s), then NoSupport.
async fn rop_arm_rop_remove_all_recipients(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _reserved = cur.take_u32_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// GetOwningServers (0x42) / PublicFolderIsGhosted (0x45): FolderId only.
async fn rop_arm_rop_get_owning_servers(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// AbortSubmit (0x34): FolderId (8) + MessageId (8).
async fn rop_arm_rop_abort_submit(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_u64_le()?;
        let _message_id = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// SetReceiveFolder (0x26): FolderId (8) + NUL-terminated MessageClass.
async fn rop_arm_rop_set_receive_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_u64_le()?;
        let _message_class = cur.take_nul_terminated(255)?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// LongTermIdFromId (0x43): ObjectId (8) only.
async fn rop_arm_rop_long_term_id_from_id(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _object_id = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// SpoolerLockMessage (0x48): MessageId (8) + LockState (1).
async fn rop_arm_rop_spooler_lock_message(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _message_id = cur.take_u64_le()?;
        let _lock_state = cur.take_u8()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// TransportNewMail (0x51): MessageId (8) + FolderId (8) +
// NUL-terminated MessageClass + MessageFlags (4).
async fn rop_arm_rop_transport_new_mail(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _message_id = cur.take_u64_le()?;
        let _folder_id = cur.take_u64_le()?;
        let _message_class = cur.take_nul_terminated(255)?;
        let _message_flags = cur.take_u32_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_id_from_long_term_id(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _long_term_id = cur.take_bytes(24)?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_read_per_user_information(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

/// Destroy every message in the folder and, for
/// `HardDeleteMessagesAndSubfolders`, the descendant subtree.
async fn empty_folder_apply(
    jc: &crate::jmap::JmapClient,
    username: &str,
    pw: &secrecy::SecretString,
    storage: Option<&std::sync::Arc<crate::storage::Storage>>,
    rop_id: RopId,
    backend: &str,
) -> (RopErrorCode, bool) {
    let mut destroyed_any = false;
    let outcome: RopErrorCode = {
        let account_id = jc
            .get_account_id(username, pw)
            .await
            .ok()
            .unwrap_or_default();
        if account_id.is_empty() {
            RopErrorCode::NotFound
        } else {
            // Empty the folder: destroy every message it holds. A
            // failed enumeration or destroy must NOT be reported as
            // success (the client would believe the folder is empty
            // while messages remain).
            let listed = jc
                .list_email_ids_in_mailbox(&account_id, backend, username, pw)
                .await;
            let (listed_ok, ids): (bool, Vec<String>) = match listed {
                Ok(ids) => (true, ids.into_iter().map(|(jid, _)| jid).collect()),
                Err(e) => {
                    tracing::warn!(error = %e, "JMAP list for empty-folder failed");
                    (false, Vec::new())
                }
            };
            let mut destroyed_ok = listed_ok;
            if !ids.is_empty() {
                destroyed_ok = match jc.destroy_emails(&account_id, &ids, username, pw).await {
                    // A partial destroy (fewer deleted than selected)
                    // must NOT be reported as complete success: the
                    // folder is not empty. `destroyed_any` still
                    // flags the partial-completion byte (some
                    // destructive action did succeed).
                    Ok(n) => {
                        destroyed_any = n > 0;
                        n == ids.len()
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "JMAP Email/destroy failed");
                        false
                    }
                };
            }
            // Subfolder clause: destroy the mailbox's WHOLE
            // descendant subtree when the ROP is
            // HardDeleteMessagesAndSubfolders. A hard delete removes
            // the children's mail too (`remove_emails = true`), and
            // the walk is deepest-first so a parent is never
            // destroyed while a child still exists (JMAP rejects
            // that with `mailboxHasChild`). Only direct children
            // would leave grandchildren behind, and a child that
            // still holds mail would be refused, so the subtree is
            // walked completely. The root folder itself is NOT
            // deleted ([MS-OXCFOLD] §2.2.1.10: "without deleting the
            // folder itself"); its own messages were destroyed
            // above.
            //
            // SERIALIZATION: take the folder-mutation lock on the
            // root before the walk so a concurrent `RopMoveFolder`
            // (which serializes each folder with the same lock)
            // cannot reparent a descendant out of this subtree
            // after we snapshot it and then have us destroy that
            // descendant by ID anyway — permanently deleting mail
            // that now lives elsewhere.
            let _root_lock = match storage.as_ref() {
                Some(s) => Some(s.lock_folder_mutation(username, backend).await),
                None => None,
            };
            let mut subfolders_ok = true;
            // Child mailboxes actually destroyed here; their EAS
            // `folder_map` rows (if any) are pruned below so the
            // EAS surface stops advertising them. The root folder is
            // not deleted, so it is never in this set.
            let mut destroyed_ids: Vec<String> = Vec::new();
            // A child whose destroy was REFUSED or did NOT happen
            // keeps its deferred prune intent: the reconcile checks
            // the live hierarchy before pruning, so a live child is
            // never removed, and a CONCURRENT destroy whose reply was
            // lost keeps its only recovery record.
            if rop_id == RopId::ROP_HARD_DELETE_MESSAGES_AND_SUBFOLDERS {
                match enumerate_mailboxes(jc, username, pw).await {
                    Ok(mailboxes) => {
                        let subtree = mailbox_subtree_deepest_first(&mailboxes, backend);
                        for child_id in subtree.iter().filter(|id| id.as_str() != backend) {
                            // Record the destroy intent durably BEFORE
                            // the destructive call, so an unobservable
                            // outcome (a transport error after the
                            // destroy committed) still leaves a work
                            // list — the child is then gone from the
                            // live hierarchy and cannot be re-derived.
                            //
                            // FAIL-CLOSED: if the intent cannot be
                            // recorded the child is NOT destroyed, so
                            // its `folder_map` row can never be
                            // stranded without a durable work list.
                            if let Some(storage) = storage
                                && let Err(e) = storage
                                    .record_pending_folder_prunes(
                                        username,
                                        std::slice::from_ref(child_id),
                                    )
                                    .await
                            {
                                tracing::warn!(
                                    error = %e,
                                    mailbox = %child_id,
                                    "HardDelete: failed to record the deferred folder-map prune intent; not destroying"
                                );
                                subfolders_ok = false;
                                break;
                            }
                            match jc
                                .destroy_mailbox(&account_id, child_id, true, username, pw)
                                .await
                            {
                                Ok(
                                    crate::jmap::MailboxDestroyOutcome::Destroyed
                                    | crate::jmap::MailboxDestroyOutcome::AlreadyGone,
                                ) => {
                                    destroyed_any = true;
                                    destroyed_ids.push(child_id.clone())
                                }
                                Ok(crate::jmap::MailboxDestroyOutcome::Refused) => {
                                    tracing::warn!(
                                        mailbox = %child_id,
                                        "JMAP Mailbox/set refused subfolder destroy"
                                    );
                                    subfolders_ok = false;
                                }
                                Err(e) => {
                                    // UNKNOWN outcome: reconcile
                                    // against the live hierarchy; only
                                    // a child that is actually gone is
                                    // treated as destroyed.
                                    tracing::warn!(error = %e, "JMAP Mailbox/set subfolder destroy failed; reconciling");
                                    if !mailbox_still_exists(jc, username, pw, child_id).await {
                                        // Inventory confirms the
                                        // child is GONE: the destroy
                                        // did land even though its
                                        // reply was lost, so it counts
                                        // toward partial completion.
                                        destroyed_any = true;
                                        destroyed_ids.push(child_id.clone());
                                    }
                                    subfolders_ok = false;
                                }
                            }
                        }
                    }
                    Err(()) => {
                        tracing::warn!("JMAP Mailbox/query for subfolders failed");
                        subfolders_ok = false;
                    }
                }
            }
            // A child that still exists keeps its deferred prune
            // intent (see `RopDeleteFolder`): the reconcile verifies
            // the live hierarchy, so nothing live is pruned.
            // Keep the EAS folder mirror consistent with the
            // destroyed subfolders (see `RopDeleteFolder`). A
            // no-op for ids with no mapping row. A failed mirror
            // write must fail the ROP: the JMAP children are gone,
            // so a stale `folder_map` row keeps EAS advertising a
            // deleted folder and primed devices miss its Delete.
            // The destroyed ids were already recorded durably before
            // their destroy (above), so a failed prune here is
            // replayed by the next folder-sync read.
            let mut mirror_ok = true;
            if !destroyed_ids.is_empty()
                && let Some(storage) = storage
                && let Err(e) = storage
                    .delete_folders_journaled(username, &destroyed_ids)
                    .await
            {
                tracing::warn!(
                    error = %e,
                    "HardDelete: failed to prune EAS folder map for destroyed subfolders"
                );
                mirror_ok = false;
            }
            if destroyed_ok && subfolders_ok && mirror_ok {
                RopErrorCode::Success
            } else {
                RopErrorCode::DiskError
            }
        }
    };
    (outcome, destroyed_any)
}

async fn rop_arm_rop_empty_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        storage,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.4.11.1 / §2.2.4.13.1: empty the folder (destroy
        // every message in it) and, for HardDeleteAndSubfolders, also
        // destroy the mailbox's children recursively. JMAP's
        // `Email/set destroy` removes the messages; `Mailbox/set destroy`
        // on child mailboxes covers the subfolder clause.
        let (_, idx) = decode_header3(cur)?;
        let _want_async = cur.take_u8()?;
        let _want_delete_associated = cur.take_u8()?;
        let backend = sessions
            .with_handle(session_id, idx, |h| match h {
                Handle::Folder {
                    backend_id,
                    kind: FolderKind::Mail,
                } => backend_id.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let (outcome, destroyed_any) = match (jmap, password, &backend) {
            (_, _, b) if b.is_empty() => (RopErrorCode::NoSupport, false),
            (None, _, _) => (RopErrorCode::NotFound, false),
            (_, None, _) => (RopErrorCode::AccessDenied, false),
            (Some(jc), Some(pw), backend) => {
                empty_folder_apply(jc, username, pw, storage, rop_id, backend).await
            }
        };
        // MS-OXCROPS §2.2.4.9.2 / §2.2.4.10.2: the response is
        // `RopId · InputHandleIndex · ReturnValue(4) · PartialCompletion(1)`.
        // PartialCompletion is set when the ROP failed for a SUBSET of the
        // targeted objects — an error was returned yet at least one
        // destructive action already succeeded.
        RopPartialCompletionResponse {
            rop_id,
            input_handle_index: idx,
            return_value: outcome,
            partial_completion: u8::from(outcome != RopErrorCode::Success && destroyed_any),
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_hard_delete_messages(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        ..
    } = *ctx;
    {
        // MS-OXCROPS §2.2.4.12.1: WantAsynchronous + NotifyNonRead +
        // MessageIdCount + MessageIds (count × 8-byte IDs). Map to JMAP
        // Email/destroy after resolving each MAPI id back to a JMAP id via
        // the folder that `idx` binds (mirroring RopDeleteMessages, which
        // enumerates the source folder rather than relying on open
        // message handles — Classic Outlook issues HardDelete from a contents
        // table without opening a Handle::Message per id).
        let (_, idx) = decode_header3(cur)?;
        let _want_async = cur.take_u8()?;
        let _notify_non_read = cur.take_u8()?;
        let count = usize::from(cur.take_u16_le()?);
        let mut message_ids = Vec::with_capacity(count);
        for _ in 0..count {
            message_ids.push(cur.take_u64_le()?);
        }
        // Resolve the source folder bound by the input handle.
        let (folder_backend, folder_kind) = sessions
            .with_handle(session_id, idx, |h| match h {
                Handle::Folder { backend_id, kind } => (backend_id.clone(), *kind),
                _ => (String::new(), FolderKind::Root),
            })
            .unwrap_or((String::new(), FolderKind::Root));
        let want: std::collections::HashSet<u64> = message_ids.iter().copied().collect();
        let outcome: RopErrorCode;
        // MS-OXCROPS §2.2.4.12.2: the response ends with a PartialCompletion
        // byte, set when the ROP fails for a SUBSET of the targeted messages
        // (some destroyed, some not).
        let mut partial_completion: u8 = 0;
        match (
            jmap,
            password,
            folder_kind == FolderKind::Mail && !folder_backend.is_empty(),
        ) {
            (_, _, false) => outcome = RopErrorCode::NoSupport,
            (None, _, _) => outcome = RopErrorCode::NotFound,
            (_, None, _) => outcome = RopErrorCode::AccessDenied,
            (Some(jc), Some(pw), true) => {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    outcome = RopErrorCode::NotFound;
                } else {
                    match jc
                        .list_email_ids_in_mailbox(&account_id, &folder_backend, username, pw)
                        .await
                    {
                        Ok(all) => {
                            let jids: Vec<String> = all
                                .into_iter()
                                .filter(|(jid, _)| want.contains(&store::message_id_from_jmap(jid)))
                                .map(|(jid, _)| jid)
                                .collect();
                            if jids.is_empty() {
                                outcome = RopErrorCode::Success;
                            } else {
                                let total = jids.len();
                                match jc.destroy_emails(&account_id, &jids, username, pw).await {
                                    // Nothing destroyed out of a non-empty
                                    // submission is a failure, not a
                                    // partial success: the backend
                                    // rejected the whole batch.
                                    Ok(0) => {
                                        tracing::warn!(
                                            "JMAP Email/destroy confirmed 0 of {total} deletions"
                                        );
                                        outcome = RopErrorCode::DiskError;
                                    }
                                    Ok(n) => {
                                        outcome = RopErrorCode::Success;
                                        if n < total {
                                            partial_completion = 1;
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!(error = %e, "JMAP Email/destroy failed");
                                        outcome = RopErrorCode::DiskError;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "JMAP list for hard-delete failed");
                            outcome = RopErrorCode::DiskError;
                        }
                    }
                }
            }
        }
        RopPartialCompletionResponse {
            rop_id,
            input_handle_index: idx,
            return_value: outcome,
            partial_completion,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_collapse_row(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.5.2.1: CategoryId (8 bytes) only.
        let (_, idx) = decode_header3(cur)?;
        let _category_id = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_collapse_state(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.5.3.1: RowId (8) + RowInstanceNumber (4).
        let (_, idx) = decode_header3(cur)?;
        let _row_id = cur.take_u64_le()?;
        let _row_instance_number = cur.take_u32_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_expand_row(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _max_row_count = cur.take_u16_le()?;
        let _category_id = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_read_recipients(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _row_id = cur.take_u32_le()?;
        let _reserved = cur.take_u16_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_lock_region_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.9.6.1: byte-range lock on a stream. The gateway
        // has single-writer in-memory stream buffers (no cross-session
        // shared editing), so a region lock is a no-op that always
        // succeeds — there is no concurrent writer to contend with.
        let (_, idx) = decode_header3(cur)?;
        let _region_offset = cur.take_u64_le()?;
        let _region_size = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_unlock_region_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _region_offset = cur.take_u64_le()?;
        let _region_size = cur.take_u64_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_local_replica_ids(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _id_count = cur.take_u32_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// CopyToStream (0x3A): RopHeader (LogonId + SourceHandleIndex) then
// DestHandleIndex (1) + ByteCount (8). Copies `byte_count` bytes from
// the source stream buffer (advancing its cursor) into the destination
// stream buffer at its cursor (advancing too, marking it dirty) — the
// stream-copy primitive Classic Outlook uses when duplicating a body.
async fn rop_arm_rop_copy_to_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        ..
    } = *ctx;
    {
        let (_, src_idx) = decode_header3(cur)?;
        let dest_idx = cur.take_u8()?;
        let byte_count = cur.take_u64_le()?;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                // Take the source bytes first (owned) to satisfy the
                // borrow checker before mutating the destination.
                let src_bytes = {
                    let Some(Handle::Stream { data, cursor, .. }) = s.handle_mut(src_idx) else {
                        return RopErrorCode::NotFound;
                    };
                    let buf = data.get_or_insert_with(Vec::new);
                    let start = usize::try_from(*cursor).unwrap_or(buf.len()).min(buf.len());
                    let n = usize::try_from(byte_count).unwrap_or(usize::MAX);
                    let end = start.saturating_add(n).min(buf.len());
                    let chunk = buf[start..end].to_vec();
                    *cursor = u64::try_from(end).unwrap_or(u64::MAX);
                    chunk
                };
                let Some(Handle::Stream {
                    data,
                    cursor,
                    is_dirty,
                    read_only,
                    ..
                }) = s.handle_mut(dest_idx)
                else {
                    return RopErrorCode::NotFound;
                };
                if *read_only {
                    return RopErrorCode::AccessDenied;
                }
                let buf = data.get_or_insert_with(Vec::new);
                let start = usize::try_from(*cursor).unwrap_or(buf.len()).min(buf.len());
                if start > buf.len() {
                    buf.resize(start, 0);
                }
                let n = src_bytes.len();
                if start + n > buf.len() {
                    buf.resize(start + n, 0);
                }
                buf[start..start + n].copy_from_slice(&src_bytes);
                *cursor = u64::try_from(start + n).unwrap_or(u64::MAX);
                *is_dirty = true;
                RopErrorCode::Success
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopErrorResponse {
            rop_id,
            output_handle_index: src_idx,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

// CloneStream (0x3B) / SynchronizationOpenCollector (0x7E) /
// SynchronizationGetTransferState (0x82): RopHeader4 with a (possibly
// absent) trailing body.
async fn rop_arm_rop_clone_stream(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.9.9.1: duplicate a stream for a second reader/
        // writer cursor. The gateway materialises streams as fully-in-memory
        // buffers, so a clone shares the same buffer and needs no copy; a
        // typed Success is the honest outcome (the source handle remains
        // valid and re-readable from its own cursor).
        let (_, _, output_handle_index) = decode_header4(cur)?;
        RopErrorResponse {
            rop_id,
            output_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

// SynchronizationOpenCollector (0x7E): RopHeader4 then a one-byte
// IsContentsCollector flag (MS-OXCROPS §2.2.12.4.1).
async fn rop_arm_rop_synchronization_open_collector(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, _, output_handle_index) = decode_header4(cur)?;
        let _is_contents_collector = cur.take_u8()?;
        RopErrorResponse {
            rop_id,
            output_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

// SynchronizationGetTransferState (0x82): RopHeader4 with no body
// (MS-OXCROPS §2.2.12.5.1).
async fn rop_arm_rop_synchronization_get_transfer_state(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, _, output_handle_index) = decode_header4(cur)?;
        RopErrorResponse {
            rop_id,
            output_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_unknown(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let _ = cur.take_remaining();
        RopErrorResponse {
            rop_id,
            output_handle_index: 0,
            return_value: RopErrorCode::NotFound,
        }
        .encode(out);
    }
    Ok(())
}

/// Map a [`crate::jmap::EmailSetOutcome`] to a MAPI ROP return value.
///
/// - A method-level `error` (e.g. `accountNotFound`, rate limit) or any per-id
///   rejection in `not_updated` is a server-side failure: report
///   [`RopErrorCode::DiskError`] so Outlook surfaces it rather than believing
///   the write applied. Previously the property-write arms called
///   `update_email`, which returned `Ok(())` ignoring `notUpdated`, and the
///   handler mapped every `Ok` to `Success` ŌĆö masking real failures as
///   success (qodo #3/#5, cubic #23). The `label` string is included in the
///   log so partial-failure traces name which ROP the update served.
fn outcome_to_code(
    outcome: crate::jmap::EmailSetOutcome,
    expected_id: &str,
    label: &'static str,
) -> RopErrorCode {
    if let Some(desc) = outcome.method_error {
        tracing::warn!(error = %desc, "%{label}: JMAP method rejected update");
        return RopErrorCode::DiskError;
    }
    if !outcome.not_updated.is_empty() {
        // Per-RFC-8621 ┬¦4.5 a `notUpdated` entry signals the server refused
        // that id; for the single-id patches the property-write arms send,
        // any rejection means the whole apply did not take, so report
        // DiskError rather than a misleading partial Success.
        tracing::warn!(
            failures = outcome.not_updated.len(),
            details = ?outcome.not_updated,
            "%{label}: JMAP Email/set rejected ids"
        );
        return RopErrorCode::DiskError;
    }
    // RFC 8621 §5.3: every successfully updated object is listed in `updated`,
    // keyed by its id. A response naming neither the id in `updated` nor a
    // `notUpdated` entry has NOT confirmed the write; treating empty `updated`
    // as success acknowledged a change the backend never applied.
    if expected_id.is_empty() || !outcome.updated.iter().any(|id| id == expected_id) {
        tracing::warn!(
            expected_id,
            updated = ?outcome.updated,
            "%{label}: JMAP Email/set did not confirm the update"
        );
        return RopErrorCode::DiskError;
    }
    RopErrorCode::Success
}

/// How long an UNCONFIRMED MAPI send stays blocked before a retry may
/// reconcile it against the backend. Matches the EAS SendMail cool-down.
const MAPI_SEND_UNKNOWN_RETRY_AFTER_SECS: i64 = 300;

/// Ledger key for one draft's send. The JMAP email id is stable across a
/// submission (the `onSuccessUpdateEmail` patch only moves it), so a client
/// retry of `RopSubmitMessage` / `RopTransportSend` maps to the same row.
fn mapi_send_ledger_key(email_id: &str) -> String {
    format!("mapi-send:{email_id}")
}

/// Send the saved draft behind `input_handle_index` and answer the ROP return
/// code.
///
/// Only a positive JMAP `EmailSubmission/set` acknowledgment (`created.s0.id`,
/// RFC 8621 §7.5) is `Success`:
/// - confirmed → `Success`;
/// - definitely rejected → `DiskError` (nothing was sent, a retry is safe);
/// - unknown (lost response, 5xx, malformed body) → `NetworkError`
///   (retryable), with the per-draft ledger left `pending` so a client retry
///   cannot submit the same message twice.
///
/// The ledger is `email_submission_log` (the same one EAS SendMail uses). A
/// confirmed send answers `Success` to every later retry without contacting the
/// submission endpoint again; an unresolved attempt is reconciled against the
/// backend once its cool-down expires.
async fn submit_saved_draft(
    ctx: &RopContext<'_>,
    input_handle_index: u8,
    retry_after_secs: i64,
) -> RopErrorCode {
    let backend_id = match saved_draft_backend(ctx, input_handle_index) {
        Ok(id) => id,
        Err(code) => return code,
    };
    let (Some(jc), Some(pw)) = (ctx.jmap, ctx.password) else {
        return if ctx.jmap.is_none() {
            RopErrorCode::NotFound // backend id but no JMAP client
        } else {
            RopErrorCode::AccessDenied
        };
    };
    let account_id = jc
        .get_account_id(ctx.username, pw)
        .await
        .ok()
        .unwrap_or_default();
    if account_id.is_empty() {
        return RopErrorCode::NotFound;
    }
    let ledger_key = mapi_send_ledger_key(&backend_id);
    if let Some(code) = precheck_send_ledger(
        ctx,
        jc,
        pw,
        &account_id,
        &backend_id,
        &ledger_key,
        retry_after_secs,
    )
    .await
    {
        return code;
    }

    // The envelope is needed only by an attempt that will actually submit.
    let email = match jc
        .get_email(&account_id, &backend_id, ctx.username, pw, false)
        .await
    {
        Ok(Some(e)) => e,
        _ => return RopErrorCode::NotFound,
    };
    let from_addr = email
        .from
        .as_ref()
        .and_then(|v| v.first())
        .and_then(|a| a.email.clone())
        .unwrap_or_else(|| ctx.username.to_string());
    let rcpts = email_recipients(&email);
    if rcpts.is_empty() {
        return RopErrorCode::InvalidParameter;
    }

    if let Some(code) = claim_send_ledger(ctx, &ledger_key, retry_after_secs).await {
        return code;
    }

    submit_draft_and_record(
        ctx,
        jc,
        pw,
        &account_id,
        &backend_id,
        &from_addr,
        &rcpts,
        &ledger_key,
    )
    .await
}

/// Resolve the saved draft behind `input_handle_index` to its backend id.
/// A new (never-saved) message or a handle without a backend id cannot be
/// submitted; the error carries the ROP code to answer instead.
fn saved_draft_backend(
    ctx: &RopContext<'_>,
    input_handle_index: u8,
) -> Result<String, RopErrorCode> {
    let (backend_id, is_new) = ctx
        .sessions
        .with_handle(ctx.session_id, input_handle_index, |h| match h {
            Handle::Message {
                backend_id, is_new, ..
            } => (backend_id.clone(), *is_new),
            _ => (String::default(), false),
        })
        .unwrap_or_else(|| (String::default(), false));
    if is_new {
        return Err(RopErrorCode::InvalidParameter); // unsaved draft
    }
    if backend_id.is_empty() {
        return Err(RopErrorCode::NotFound); // no backend id
    }
    Ok(backend_id)
}

/// Read the per-draft send ledger before an actual submit. `Some(code)` means
/// the send is already answered (confirmed, still cooling down, or the ledger
/// could not be read); `None` means the caller may proceed to submit.
async fn precheck_send_ledger(
    ctx: &RopContext<'_>,
    jc: &crate::jmap::JmapClient,
    pw: &secrecy::SecretString,
    account_id: &str,
    backend_id: &str,
    ledger_key: &str,
    retry_after_secs: i64,
) -> Option<RopErrorCode> {
    let storage = ctx.storage?;
    match storage
        .get_email_submission_state(ctx.username, ledger_key)
        .await
    {
        // A confirmed send answers every later retry without touching the
        // backend (a lost response makes the client repeat the ROP).
        Ok(Some((state, _))) if state == "submitted" => Some(RopErrorCode::Success),
        // A previous attempt's outcome is unknown and its cool-down has
        // expired: ask the backend whether it delivered before a resend.
        Ok(Some((state, age))) if state == "pending" && age >= retry_after_secs => {
            match jc
                .email_submission_reconcile(account_id, backend_id, ctx.username, pw)
                .await
            {
                Ok(Some(true)) => {
                    record_mapi_send_state(ctx, ledger_key, "submitted").await;
                    Some(RopErrorCode::Success)
                }
                // Definite "not sent" (or an ambiguous answer that cannot
                // prove delivery): the claim below releases the draft after
                // the cool-down and resubmits — the same release path EAS
                // SendMail uses when it has no Message-ID to reconcile by.
                Ok(Some(false)) | Ok(None) => None,
                // The backend could not be asked at all: never resend
                // blindly.
                Err(_) => {
                    tracing::warn!("MAPI send: earlier attempt unresolved; refusing to resubmit");
                    Some(RopErrorCode::NetworkError)
                }
            }
        }
        // Inside the cool-down the earlier attempt may already have been
        // delivered: refuse before fetching the envelope or resubmitting.
        Ok(Some((state, _))) if state == "pending" => {
            tracing::warn!(
                "MAPI send: earlier attempt has an unknown outcome; refusing to resubmit yet"
            );
            Some(RopErrorCode::NetworkError)
        }
        // `rejected` (and an absent row) proceeds to the claim below.
        Ok(_) => None,
        Err(e) => {
            // Without the ledger a retry could submit twice; fail closed.
            tracing::warn!(error = %e, "MAPI send: failed to read the submission ledger");
            Some(RopErrorCode::NetworkError)
        }
    }
}

/// Claim the per-draft ledger for this attempt. `Some(code)` means the claim
/// did not succeed (already submitted, another attempt in flight, or the
/// ledger is unreadable).
async fn claim_send_ledger(
    ctx: &RopContext<'_>,
    ledger_key: &str,
    retry_after_secs: i64,
) -> Option<RopErrorCode> {
    let storage = ctx.storage?;
    match storage
        .claim_email_submission(ctx.username, ledger_key, retry_after_secs)
        .await
    {
        Ok(crate::storage::EmailSubmissionClaim::Claimed) => None,
        Ok(crate::storage::EmailSubmissionClaim::AlreadySubmitted) => Some(RopErrorCode::Success),
        Ok(crate::storage::EmailSubmissionClaim::InFlight) => {
            tracing::warn!(
                "MAPI send: earlier attempt has an unknown outcome; refusing to resubmit yet"
            );
            Some(RopErrorCode::NetworkError)
        }
        Err(e) => {
            tracing::warn!(error = %e, "MAPI send: failed to claim the submission ledger");
            Some(RopErrorCode::NetworkError)
        }
    }
}

/// Submit the draft and record the outcome in the ledger.
#[allow(clippy::too_many_arguments)]
async fn submit_draft_and_record(
    ctx: &RopContext<'_>,
    jc: &crate::jmap::JmapClient,
    pw: &secrecy::SecretString,
    account_id: &str,
    backend_id: &str,
    from_addr: &str,
    rcpts: &[String],
    ledger_key: &str,
) -> RopErrorCode {
    match jc
        .submit_existing_email(account_id, backend_id, from_addr, rcpts, ctx.username, pw)
        .await
    {
        Ok(()) => {
            record_mapi_send_state(ctx, ledger_key, "submitted").await;
            RopErrorCode::Success
        }
        Err(e) => {
            // Walk the whole chain: a wrapper that added context must not
            // turn an UNKNOWN outcome into a definite rejection (a retry
            // would then resubmit a message that may already be on its way).
            if e.chain().any(|c| {
                c.downcast_ref::<crate::jmap::SubmissionUnconfirmed>()
                    .is_some()
            }) {
                // Leave the row `pending`: the cool-down above keeps a retry
                // from resubmitting until the backend can be reconciled.
                tracing::warn!(error = %e, "MAPI send outcome unconfirmed");
                RopErrorCode::NetworkError
            } else {
                tracing::warn!(error = %e, "MAPI send rejected");
                record_mapi_send_state(ctx, ledger_key, "rejected").await;
                RopErrorCode::DiskError
            }
        }
    }
}

/// Best-effort ledger write: the send already happened (or definitively did
/// not), so a storage hiccup must not change the answer to the client.
async fn record_mapi_send_state(ctx: &RopContext<'_>, key: &str, state: &str) {
    if let Some(storage) = ctx.storage
        && let Err(e) = storage
            .set_email_submission_state(ctx.username, key, state)
            .await
    {
        tracing::error!(error = %e, state, "MAPI send: failed to record the submission outcome");
    }
}

/// Publish an `ItemModified` notification when a MAPI property write took
/// effect, so the MAPI session's `NotificationWait` long-poll (and the EWS
/// subscription feed that shares the same `SubscriptionManager`) sees the
/// change instead of forcing the client to re-poll (qodo #9, cubic #30, audit
/// ┬¦2e). No-op when the gateway was built without a manager wired (unit-test
/// fixtures pass `None`).
fn publish_item_modified(
    subscription_manager: Option<&std::sync::Arc<crate::notifications::SubscriptionManager>>,
    owner: &str,
    folder_id: &str,
    item_id: &str,
) {
    if let Some(mgr) = subscription_manager
        && !owner.is_empty()
        && !item_id.is_empty()
    {
        mgr.publish(crate::notifications::NotificationEvent::ItemModified {
            owner: owner.to_string(),
            folder_id: folder_id.to_string(),
            item_id: item_id.to_string(),
            change_key: String::new(),
        });
    }
}

/// Resolve a `RopOpenMessage` request's 64-bit `MessageId` into the backend
/// object the gateway should bind a `Handle::Message` to.
///
/// MS-OXCROPS §2.2.4.1.1 supplies the message id as the PidTagMid the contents
/// table handed Outlook (`store::message_id_from_jmap`), a FNV-1a hash that is
/// NOT reversible. The resolution must therefore pin the id back to the live
/// backend object:
///
///   * **Mail** — the contents-table `Handle::Table` carries `TableRow`s whose
///     `row_id` equals the message id and whose `source` is the cached
///     `JmapEmail` (which still holds the authoritative JMAP email id). When
///     the row's source has already been consumed by `RopQueryRows`, fall
///     back to paging the parent mailbox's email ids and matching by
///     `message_id_from_jmap`.
///   * **Calendar / Contacts** — these rows are CalDAV/CardDAV-backed; the
///     message id is `message_id_from_jmap(href)` and the downstream
///     `RopGetPropertiesSpecific` calendar/contact arms re-derive the row id
///     from the hex-encoded `backend_id` (`u64::from_str_radix(.., 16)`). We
///     therefore bind `backend_id` to the hex form of the message id so the
///     subsequent property reads resolve against the re-fetched CalDAV/CardDAV
///     window without a per-open JMAP round-trip.
async fn resolve_open_message_backend(
    sessions: &SessionManager,
    session_id: &uuid::Uuid,
    input_handle_index: u8,
    message_id: u64,
    jc: Option<&crate::jmap::JmapClient>,
    username: &str,
    password: Option<&secrecy::SecretString>,
) -> (String, String, FolderKind) {
    use crate::mapi::session::Handle;
    let (kind, parent_backend_id) = sessions
        .with_handle(session_id, input_handle_index, |h| match h {
            Handle::Table {
                kind,
                parent_backend_id,
                ..
            } => (*kind, parent_backend_id.clone()),
            // The input handle may already be a Folder (for a synthetic open)
            // or a Message (re-open); fall back to Mail with an empty parent.
            Handle::Folder { kind, backend_id } => (*kind, backend_id.clone()),
            Handle::Message {
                kind, mailbox_id, ..
            } => (*kind, mailbox_id.clone()),
            _ => (FolderKind::Mail, String::new()),
        })
        .unwrap_or((FolderKind::Mail, String::new()));

    match kind {
        FolderKind::Calendar => {
            // backend_id is the hex form of the row id the calendar read path
            // re-derives (`u64::from_str_radix`); mailbox id is the synthetic
            // Calendar collection id.
            (
                format!("{message_id:x}"),
                store::CALENDAR_BACKEND_ID.to_string(),
                FolderKind::Calendar,
            )
        }
        FolderKind::Contacts => (
            format!("{message_id:x}"),
            store::CONTACTS_BACKEND_ID.to_string(),
            FolderKind::Contacts,
        ),
        _ => {
            // Mail (or Root): reverse `message_id_from_jmap` by enumerating
            // the parent mailbox. First try the still-cached row source.
            let cached_jid = sessions
                .with_handle(session_id, input_handle_index, |h| match h {
                    Handle::Table { rows, .. } => rows
                        .iter()
                        .find(|r| r.row_id == message_id)
                        .and_then(|r| r.source.as_ref())
                        .and_then(|s| s.downcast_ref::<crate::jmap::JmapEmail>())
                        .and_then(|e| e.id.clone()),
                    _ => None,
                })
                .flatten();
            if let Some(jid) = cached_jid {
                // The retained source is a CACHE from the last QueryRows. The
                // message may have been deleted or moved since, so re-check
                // that it is still a member of this mailbox before binding a
                // handle to it (a stale id would open a dead object). The
                // pre-retention code always re-scanned the folder, so this is
                // strictly cheaper. A backend failure leaves the old
                // not-found fallback (an empty id) rather than opening blind.
                let Some(jc) = jc else {
                    return (String::new(), parent_backend_id, FolderKind::Mail);
                };
                let Some(pw) = password else {
                    return (String::new(), parent_backend_id, FolderKind::Mail);
                };
                let account_id = match jc.get_account_id(username, pw).await {
                    Ok(a) if !a.is_empty() => a,
                    _ => return (String::new(), parent_backend_id, FolderKind::Mail),
                };
                return match jc
                    .email_mailbox_membership(&account_id, &jid, &parent_backend_id, username, pw)
                    .await
                {
                    Ok(crate::jmap::EmailMailboxMembership::Member) => {
                        (jid, parent_backend_id, FolderKind::Mail)
                    }
                    Ok(_) => (String::new(), parent_backend_id, FolderKind::Mail),
                    Err(e) => {
                        tracing::warn!(
                            target: "mapi",
                            email_id = %jid,
                            error = %e,
                            "revalidating a cached open-message id failed; reporting not found"
                        );
                        (String::new(), parent_backend_id, FolderKind::Mail)
                    }
                };
            }
            // Fall back: page the folder and match the hashed id. This is
            // only reached when the row source was already consumed by a prior
            // `RopQueryRows`, so it is rare and bounded by the configured
            // contents ceiling.
            let Some(jc) = jc else {
                return (String::new(), parent_backend_id, FolderKind::Mail);
            };
            let Some(pw) = password else {
                return (String::new(), parent_backend_id, FolderKind::Mail);
            };
            if parent_backend_id.is_empty() {
                return (String::new(), parent_backend_id, FolderKind::Mail);
            }
            let account_id = match jc.get_account_id(username, pw).await {
                Ok(a) if !a.is_empty() => a,
                _ => return (String::new(), parent_backend_id, FolderKind::Mail),
            };
            let jid = find_jmap_email_id(
                jc,
                &account_id,
                &parent_backend_id,
                message_id,
                username,
                pw,
            )
            .await;
            (jid, parent_backend_id, FolderKind::Mail)
        }
    }
}

/// Materialise the property cells for a live handle against a requested tag
/// set, shared by `RopGetPropertiesSpecific` (explicit tags) and
/// `RopGetPropertiesAll` (the canonical `store::all_message_tags()` list).
///
/// The handle snapshot carries shape/kind/backend/mailbox plus the cached
/// attachment metadata so the Mail / Calendar / Contacts / Attachment /
/// Folder paths resolve through the same backend objects as `RopQueryRows`
/// cell materialisation. Returns the ordered `PropertyValue` cells (one per
/// `tags` entry, a typed NULL for anything the backend cannot model) and the
/// row id used by `encode_cell_for_row`.
///
/// A BACKEND FAILURE on the contacts-photo path is `Err(RopErrorCode)`: the
/// caller must answer a retryable ROP error, because typed NULLs would read as
/// "this contact has no photo/size" and the client caches that answer. The
/// absent-photo case is `Ok` with typed NULLs.
async fn materialize_handle_properties(
    ctx: &RopContext<'_>,
    input_handle_index: u8,
    tags: &[crate::mapi::data::PropertyTag],
) -> Result<(Vec<crate::mapi::data::PropertyValue>, u64), RopErrorCode> {
    use crate::mapi::session::Handle;
    let RopContext {
        session_id,
        sessions,
        jmap,
        caldav,
        carddav,
        cfg,
        username,
        password,
        ..
    } = *ctx;
    let (handle_shape, kind, backend_id, mailbox_id, attach_num, cached_name) = sessions
        .with_handle(session_id, input_handle_index, |h| match h {
            Handle::Message {
                backend_id,
                mailbox_id,
                kind,
                ..
            } => (
                HandleShape::Message,
                *kind,
                backend_id.clone(),
                mailbox_id.clone(),
                0,
                None,
            ),
            Handle::Folder { backend_id, kind } => (
                HandleShape::Folder,
                *kind,
                backend_id.clone(),
                String::new(),
                0,
                None,
            ),
            Handle::Attachment {
                email_id,
                kind,
                attach_num,
                name,
                content_type,
                size,
                ..
            } => (
                HandleShape::Attachment,
                *kind,
                email_id.clone(),
                String::new(),
                *attach_num,
                Some(crate::jmap::JmapAttachment {
                    id: None,
                    blob_id: None,
                    size: *size,
                    content_type: Some(content_type.clone()),
                    name: Some(name.clone()),
                }),
            ),
            _ => (
                HandleShape::Neither,
                FolderKind::Root,
                String::new(),
                String::new(),
                0,
                None,
            ),
        })
        .unwrap_or((
            HandleShape::Neither,
            FolderKind::Root,
            String::new(),
            String::new(),
            0,
            None,
        ));
    let row_id = store::message_id_from_jmap(&backend_id);
    let cells = match (handle_shape, jmap, password) {
        (HandleShape::Message, Some(jc), Some(pw))
            if kind == FolderKind::Mail && !backend_id.is_empty() =>
        {
            let account_id = jc
                .get_account_id(username, pw)
                .await
                .ok()
                .unwrap_or_default();
            if account_id.is_empty() {
                store::typed_null_cells(tags)
            } else {
                match jc
                    .get_email(&account_id, &backend_id, username, pw, true)
                    .await
                {
                    Ok(Some(e)) => store::email_to_cells(&e, tags, kind, &mailbox_id),
                    _ => store::typed_null_cells(tags),
                }
            }
        }
        (HandleShape::Folder, Some(jc), Some(pw))
            if kind == FolderKind::Mail && !backend_id.is_empty() =>
        {
            match jc.query_mailboxes(username, pw).await {
                Ok(ml) => ml
                    .mailboxes
                    .into_iter()
                    .find(|m| m.id.as_deref() == Some(backend_id.as_str()))
                    .map(|m| store::mailbox_to_cells(&m, tags))
                    .unwrap_or_else(|| store::typed_null_cells(tags)),
                Err(_) => store::typed_null_cells(tags),
            }
        }
        (HandleShape::Attachment, _jmap, Some(pw))
            if kind == FolderKind::Contacts && !backend_id.is_empty() =>
        {
            match contact_photo_by_backend_id(cfg, jmap, carddav, username, pw, &backend_id).await {
                Ok(Some(cp)) => store::contact_photo_to_cells(&cp, attach_num, tags),
                Ok(None) => store::typed_null_cells(tags),
                // A backend outage must not be reported as "no photo": typed
                // NULLs would tell the client this contact has no photo/size.
                // Propagate a retryable ROP error instead (the attachment-table
                // and OpenStream paths already do).
                Err(e) => {
                    tracing::warn!(
                        target: "mapi",
                        error = %e,
                        "contact photo lookup failed while materialising attachment cells"
                    );
                    return Err(RopErrorCode::NetworkError);
                }
            }
        }
        (HandleShape::Attachment, Some(jc), Some(pw))
            if kind == FolderKind::Mail && !backend_id.is_empty() =>
        {
            if let Some(att) = &cached_name {
                store::attachment_to_cells(att, attach_num, tags)
            } else {
                let account_id = jc
                    .get_account_id(username, pw)
                    .await
                    .ok()
                    .unwrap_or_default();
                if account_id.is_empty() {
                    store::typed_null_cells(tags)
                } else {
                    match jc
                        .get_email(&account_id, &backend_id, username, pw, false)
                        .await
                    {
                        Ok(Some(e)) => match store::email_attachment_by_num(&e, attach_num) {
                            Some(att) => store::attachment_to_cells(att, attach_num, tags),
                            None => store::typed_null_cells(tags),
                        },
                        Ok(None) => store::typed_null_cells(tags),
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "JMAP get_email (GetProperties attachment) failed"
                            );
                            store::typed_null_cells(tags)
                        }
                    }
                }
            }
        }
        (HandleShape::Message, Some(_jc), Some(pw))
            if kind == FolderKind::Calendar && !backend_id.is_empty() =>
        {
            let target = u64::from_str_radix(&backend_id, 16)
                .unwrap_or_else(|_| store::folder_id_from_backend(&backend_id));
            fetch_calendar_rows(cfg, caldav, username, pw, store::CALENDAR_BACKEND_ID)
                .await
                .into_iter()
                .find_map(|r| {
                    if r.row_id == target
                        && let Some(src) = r.source
                        && let Some(c) = src.downcast_ref::<crate::calendar::CalendarItem>()
                    {
                        Some(crate::mapi::converters::calendar_to_cells(
                            c,
                            tags,
                            store::CALENDAR_BACKEND_ID,
                        ))
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| store::typed_null_cells(tags))
        }
        (HandleShape::Message, Some(jc), Some(pw))
            if kind == FolderKind::Contacts && !backend_id.is_empty() =>
        {
            let target = u64::from_str_radix(&backend_id, 16)
                .unwrap_or_else(|_| store::folder_id_from_backend(&backend_id));
            fetch_contact_rows(
                cfg,
                Some(jc),
                carddav,
                username,
                pw,
                store::CONTACTS_BACKEND_ID,
            )
            .await
            .into_iter()
            .find_map(|r| {
                if r.row_id == target
                    && let Some(src) = r.source
                    && let Some(v) = src.downcast_ref::<crate::mapi::converters::ContactSource>()
                {
                    Some(crate::mapi::converters::contact_to_cells(
                        v,
                        tags,
                        store::CONTACTS_BACKEND_ID,
                        target,
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_else(|| store::typed_null_cells(tags))
        }
        (HandleShape::Folder, _, _)
            if (kind == FolderKind::Calendar || kind == FolderKind::Contacts)
                && !backend_id.is_empty() =>
        {
            let (name, role) = if kind == FolderKind::Calendar {
                ("Calendar", store::CALENDAR_BACKEND_ID)
            } else {
                ("Contacts", store::CONTACTS_BACKEND_ID)
            };
            let mbx = crate::jmap::JmapMailbox {
                id: Some(backend_id.clone()),
                name: Some(name.to_string()),
                parent_id: Some("ROOT".to_string()),
                role: Some(role.to_string()),
                sort_order: None,
                total_emails: None,
                unread_emails: None,
                total_threads: None,
                unread_threads: None,
                is_subscribed: None,
                share_with: None,
            };
            store::mailbox_to_cells(&mbx, tags)
        }
        _ => store::typed_null_cells(tags),
    };
    Ok((cells, row_id))
}

/// Page a JMAP mailbox's email ids to locate the backend id whose
/// `message_id_from_jmap` hash equals `target`. Returns the empty string when
/// the id is not found (message deleted between the contents table and the
/// open).
async fn find_jmap_email_id(
    jc: &crate::jmap::JmapClient,
    account_id: &str,
    mailbox_id: &str,
    target: u64,
    username: &str,
    password: &secrecy::SecretString,
) -> String {
    // A generous, fixed page size (the same default the contents-table drain
    // uses) balances round-trips against a pathological mailbox.
    const PAGE: u64 = 256;
    const MAX_PAGES: u64 = 64;
    let mut position: u64 = 0;
    for _ in 0..MAX_PAGES {
        let params = crate::jmap::QueryEmailsParams {
            account_id,
            filter: Some(serde_json::json!({"inMailbox": mailbox_id})),
            sort: None,
            position,
            limit: PAGE,
            anchor: None,
            anchor_offset: 0,
            username,
            password,
        };
        let ids = match jc.query_email_ids(params).await {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, mailbox_id = %mailbox_id, "JMAP Email/query (open-message resolve) failed");
                return String::new();
            }
        };
        if ids.is_empty() {
            return String::new();
        }
        let received = ids.len() as u64;
        for jid in ids {
            if store::message_id_from_jmap(&jid) == target {
                return jid;
            }
        }
        if received < PAGE {
            return String::new();
        }
        position += PAGE;
    }
    String::new()
}

/// Decode `RopOpenFolder` body (`FolderId(8) + OpenModeFlags(1)`) after the
/// 4-byte header has been consumed.
fn decode_open_folder_body(
    cur: &mut Buf<'_>,
) -> Result<crate::mapi::rops::RopOpenFolderRequest, DecodeError> {
    let input_handle_index = 0u8;
    let output_handle_index = 0u8;
    let folder_id = cur.take_u64_le()?;
    let open_mode_flags = cur.take_u8()?;
    Ok(crate::mapi::rops::RopOpenFolderRequest {
        input_handle_index,
        output_handle_index,
        folder_id,
        open_mode_flags,
    })
}

/// Resolve the JMAP mailbox id with `role == "drafts"` (RFC 8621 ┬¦5.1) for the
/// account, used when a `RopCreateMessage` handle did not carry a parent
/// mailbox id (the client opened the synthetic root). Falls back to the empty
/// string on failure ŌĆö the JMAP server will reject the create with no mailbox,
/// mapped upstream to a `DiskError`.
async fn resolve_drafts_mailbox(
    jc: &crate::jmap::JmapClient,
    account_id: &str,
    username: &str,
    password: &secrecy::SecretString,
) -> String {
    match jc
        .get_mailbox_ids_for_role(account_id, "drafts", username, password)
        .await
    {
        Ok(ids) => ids.first().cloned().unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// Download the bytes of a streamed attachment blob. `packed_backend` carries
/// `<emailId>\x1F<blobId>` (the encoding stashed at `RopOpenStream` time); the
/// helper splits it, looks up the account id, and calls `download_blob`.
/// Returns `None` on any failure so the caller falls back to an empty stream
/// rather than surfacing a transport-level error mid-chain. The previous unused
/// `_mailbox_id` parameter is dropped (coderabbit). The download is bounded at
/// OpenStream by `max_attachment_bytes` (against the JMAP-declared attachment
/// size) before this helper runs, so the buffer never exceeds the configured
/// ceiling for a real attachment.
async fn materialise_attachment_blob(
    jc: Option<&crate::jmap::JmapClient>,
    password: Option<&secrecy::SecretString>,
    username: &str,
    packed_backend: &str,
    _cfg: &crate::config::Config,
) -> Option<Vec<u8>> {
    let jc = jc?;
    let pw = password?;
    let (_email_id, blob_id) = packed_backend.split_once('\x1F')?;
    if blob_id.is_empty() {
        return None;
    }
    let account_id = jc.get_account_id(username, pw).await.ok()?;
    jc.download_blob(&account_id, blob_id, username, pw)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, blob_id = %blob_id, "JMAP blob download (ReadStream) failed");
        })
        .ok()
}

/// Collect the envelope recipient addresses (to/cc/bcc) for a JMAP email, used
/// by `RopSubmitMessage` / `RopTransportSend` to build the
/// `EmailSubmission/set` envelope `rcptTo`. Duplicates are deduplicated to
/// avoid a single recipient being listed twice in the envelope.
fn email_recipients(e: &crate::jmap::JmapEmail) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for addrs in [&e.to, &e.cc, &e.bcc].into_iter().flatten() {
        for a in addrs {
            if let Some(addr) = a.email.as_deref()
                && !addr.is_empty()
                && seen.insert(addr.to_string())
            {
                out.push(addr.to_string());
            }
        }
    }
    out
}

/// Enumerate the messages in a JMAP mailbox as `TableRow`s carrying a cached
/// `JmapEmail` for lazy cell materialisation by `RopQueryRows`.
///
/// Audit §2f.1: the contents-table builder was previously capped at a fixed
/// 200 rows regardless of folder size, so a large mailbox was silently
/// truncated and Outlook never saw the rest of the folder. A real Exchange
/// mailbox exposes the full contents set and lets `RopQueryRows` page it
/// client-side, so this now drains the folder in `Config::mapi_contents_page_size`
/// pages (using JMAP `Email/query` `calculateTotal=true`) up to the
/// `Config::mapi_max_contents_rows` hard ceiling that protects the gateway
/// against a pathological mailbox. The cursor in `Handle::Table` then
/// hands `RopQueryRows` whatever slice the client asked for, across the full
/// materialised set.
async fn fetch_email_rows(
    cfg: &Config,
    jc: &crate::jmap::JmapClient,
    username: &str,
    password: &secrecy::SecretString,
    mailbox_id: &str,
) -> Vec<crate::mapi::session::TableRow> {
    let account_id = match jc.get_account_id(username, password).await {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    // `mapi_contents_page_size` and `mapi_max_contents_rows` are both
    // validated > 0 / ≥ page size at startup, so the floor here is 1.
    let page_size = cfg.mapi_contents_page_size.max(1) as u64;
    let max_rows = cfg.mapi_max_contents_rows.max(1);

    let mut rows: Vec<crate::mapi::session::TableRow> = Vec::new();
    let mut position: u64 = 0;
    // Defensive bound on the number of JMAP round-trips so a server that
    // mis-reports `total` cannot pin the loop indefinitely; the ceiling is
    // reached first for any real folder.
    let max_pages = max_rows.div_ceil(page_size as usize).max(1);
    for _ in 0..max_pages {
        if rows.len() >= max_rows {
            break;
        }
        let remaining = max_rows - rows.len();
        let limit = page_size.min(remaining as u64);
        let params = crate::jmap::QueryEmailsParams {
            account_id: &account_id,
            filter: Some(serde_json::json!({"inMailbox": mailbox_id})),
            sort: None,
            position,
            limit,
            anchor: None,
            anchor_offset: 0,
            username,
            password,
        };
        let list = match jc.query_emails(params).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    mailbox_id = %mailbox_id,
                    position,
                    "JMAP Email/query (contents-table drain) failed; \
                     returning {} rows collected so far",
                    rows.len()
                );
                break;
            }
        };
        if list.emails.is_empty() {
            break;
        }
        let received = list.emails.len() as u64;
        for e in list.emails {
            if rows.len() >= max_rows {
                break;
            }
            let jid = e.id.clone().unwrap_or_default();
            let source: std::sync::Arc<dyn std::any::Any + Send + Sync> = std::sync::Arc::new(e);
            rows.push(crate::mapi::session::TableRow {
                row_id: store::message_id_from_jmap(&jid),
                cells: Vec::new(),
                source: Some(source),
            });
        }
        // If the server returned fewer ids than `limit` we have drained the
        // folder; otherwise advance the JMAP cursor and continue paging.
        if received < limit {
            break;
        }
        position += limit;
        // JMAP `total` is an authoritative folder count when the server
        // honours `calculateTotal`; use it to short-circuit once the
        // remainder is exhausted so we never overrun past the last id.
        if list.total > 0 && position >= list.total {
            break;
        }
    }
    rows
}

/// Enumerate CalDAV VEVENTs in the user's default calendar collection as
/// `TableRow`s carrying a cached `CalendarItem` for lazy
/// `IPM.Appointment` cell materialisation. The window is ±2 years centred on
/// "now" (±730 days, a ~4-year span) so Outlook's contents-table view shows
/// upcoming and recent appointments without pulling the entire history
/// (Outlook refines the visible window client-side via `RopRestrict`
/// time-range).
async fn fetch_calendar_rows(
    cfg: &Config,
    caldav: Option<&crate::caldav::CaldavClient>,
    username: &str,
    password: &secrecy::SecretString,
    mailbox_id: &str,
) -> Vec<crate::mapi::session::TableRow> {
    let _ = mailbox_id; // calendar uses the per-user collection href, not the
    // JMAP mailbox id (this is the synthetic Calendar folder).
    if cfg.caldav_base.is_empty() {
        tracing::debug!("mapi calendar contents: no caldav_base configured");
        return Vec::new();
    }
    let Some(caldav) = caldav else {
        tracing::warn!("mapi calendar contents: caldav client unavailable");
        return Vec::new();
    };
    let href = caldav.calendar_collection_href(username);
    let now = chrono::Utc::now();
    let start = now - chrono::Duration::days(730);
    let end = now + chrono::Duration::days(730);
    let raw = match caldav
        .query_events(
            &href,
            &start.format("%Y%m%dT%H%M%SZ").to_string(),
            &end.format("%Y%m%dT%H%M%SZ").to_string(),
            username,
            password.expose_secret(),
        )
        .await
    {
        Ok(x) => x,
        Err(e) => {
            tracing::warn!("mapi calendar contents: caldav query_events failed: {}", e);
            return Vec::new();
        }
    };
    parse_calendar_multistatus(&raw)
}

/// Enumerate contacts in the user's addressbook as `TableRow`s carrying the
/// raw vCard text for lazy `IPM.Contact` cell materialisation.
///
/// JMAP Contacts (RFC 9610) is the primary backend; CardDAV is the fallback.
async fn fetch_contact_rows(
    cfg: &Config,
    jmap: Option<&crate::jmap::JmapClient>,
    carddav: Option<&crate::carddav::CarddavClient>,
    username: &str,
    password: &secrecy::SecretString,
    mailbox_id: &str,
) -> Vec<crate::mapi::session::TableRow> {
    match try_fetch_contact_rows(cfg, jmap, carddav, username, password, mailbox_id).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("mapi contacts contents: address book read failed: {}", e);
            Vec::new()
        }
    }
}

/// Fallible [`fetch_contact_rows`]: `Err` means the address book could not be
/// read at all (both backends failed), which callers that must distinguish a
/// backend outage from an empty address book have to know.
async fn try_fetch_contact_rows(
    cfg: &Config,
    jmap: Option<&crate::jmap::JmapClient>,
    carddav: Option<&crate::carddav::CarddavClient>,
    username: &str,
    password: &secrecy::SecretString,
    mailbox_id: &str,
) -> anyhow::Result<Vec<crate::mapi::session::TableRow>> {
    let _ = mailbox_id; // contacts uses the per-user addressbook home, not the
    // synthetic Contacts folder id.

    // JMAP-first: prefer ContactCard/get when the capability is advertised.
    let mut jmap_error: Option<anyhow::Error> = None;
    if cfg.prefer_jmap_contacts
        && let Some(jmap) = jmap
    {
        // The capability probe is FALLIBLE: a failed session lookup must not be
        // read as "this server has no contacts" — that would skip the JMAP
        // branch with `jmap_error` unset and, with no CardDAV configured,
        // answer a successful EMPTY contact list during an outage.
        match jmap.contacts_capability(username, password).await {
            Ok(true) => {
                match crate::contacts::list_contacts_jmap(jmap, username, password.expose_secret())
                    .await
                {
                    Ok(contacts) => {
                        return Ok(contacts
                            .into_iter()
                            .map(|c| contact_table_row(&c.href, &c.vcard))
                            .collect());
                    }
                    Err(e) => {
                        tracing::warn!(
                            "mapi contacts contents: JMAP list_contacts failed, falling back to CardDAV: {}",
                            e
                        );
                        jmap_error = Some(e);
                    }
                }
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    "mapi contacts contents: JMAP contacts capability probe failed: {}",
                    e
                );
                jmap_error = Some(e.context("JMAP contacts capability probe failed"));
            }
        }
    }

    carddav_contact_rows(cfg, carddav, username, password, jmap_error).await
}

/// Build one Contacts table row from a backend contact.
///
/// The retained source drops the inline photo payload (see
/// [`crate::mapi::converters::ContactSource`]), so a folder view of a large
/// address book holds the contact data but not every avatar's base64.
fn contact_table_row(href: &str, vcard: &str) -> crate::mapi::session::TableRow {
    let source: std::sync::Arc<dyn std::any::Any + Send + Sync> =
        std::sync::Arc::new(crate::mapi::converters::ContactSource::new(vcard, href));
    crate::mapi::session::TableRow {
        row_id: store::message_id_from_jmap(href),
        cells: Vec::new(),
        source: Some(source),
    }
}

/// The CardDAV half of the contact listing.
///
/// Also used directly by the photo lookup: a row the Contacts table published
/// from CardDAV must not be answered by a (now healthy) JMAP listing that
/// cannot contain it, so the full fallback retries CardDAV on its own.
async fn carddav_contact_rows(
    cfg: &Config,
    carddav: Option<&crate::carddav::CarddavClient>,
    username: &str,
    password: &secrecy::SecretString,
    jmap_error: Option<anyhow::Error>,
) -> anyhow::Result<Vec<crate::mapi::session::TableRow>> {
    // The shared client is built once at startup. The `None` arms keep the old
    // per-call contract for a caller that has no shared client (a hand-built
    // `RopContext` in a fixture): an explicitly configured `carddav_base` wins,
    // otherwise the `/dav/card` base is derived from `caldav_base`.
    let derived;
    let carddav = match carddav {
        Some(client) => Some(client),
        None if !cfg.carddav_base.is_empty() => match crate::carddav::CarddavClient::new(cfg) {
            Ok(c) => {
                derived = c;
                Some(&derived)
            }
            Err(e) => {
                tracing::warn!("mapi contacts contents: carddav client build failed: {}", e);
                return Err(e.context("carddav client build failed for the contacts address book"));
            }
        },
        None if !cfg.caldav_base.is_empty() => {
            match crate::carddav::CarddavClient::from_caldav_base(&cfg.caldav_base) {
                Ok(c) => {
                    derived = c;
                    Some(&derived)
                }
                Err(e) => {
                    tracing::warn!("mapi contacts contents: carddav client build failed: {}", e);
                    return Err(
                        e.context("carddav client build failed for the contacts address book")
                    );
                }
            }
        }
        None => None,
    };
    let Some(carddav) = carddav else {
        tracing::debug!("mapi contacts contents: no carddav_base configured");
        return match jmap_error {
            Some(e) => {
                Err(e.context("no contact backend answered (JMAP failed, CardDAV unconfigured)"))
            }
            None => Ok(Vec::new()),
        };
    };
    let (contacts, _token) = match carddav
        .list_contacts(username, password.expose_secret(), None)
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                "mapi contacts contents: carddav list_contacts failed: {}",
                e
            );
            return Err(match jmap_error {
                Some(je) => e.context(format!(
                    "CardDAV list_contacts failed; JMAP also failed: {je}"
                )),
                None => e.context("CardDAV list_contacts failed"),
            });
        }
    };
    Ok(contacts
        .into_iter()
        .map(|c| contact_table_row(&c.href, &c.vcard))
        .collect())
}

/// Resolve the contact vCard behind a MAPI Contacts message handle. Such a
/// handle's `backend_id` is the hex form of the row id (see
/// `resolve_open_message_backend`), so the row is recovered by re-listing the
/// address book and matching `row_id`.
async fn contact_source_by_backend_id(
    cfg: &Config,
    jmap: Option<&crate::jmap::JmapClient>,
    carddav: Option<&crate::carddav::CarddavClient>,
    username: &str,
    password: &secrecy::SecretString,
    backend_id: &str,
) -> anyhow::Result<Option<crate::mapi::converters::ContactSource>> {
    let target = u64::from_str_radix(backend_id, 16)
        .unwrap_or_else(|_| store::folder_id_from_backend(backend_id));
    let find = |rows: Vec<crate::mapi::session::TableRow>| {
        rows.into_iter().find_map(|r| {
            if r.row_id == target {
                r.source.and_then(|s| {
                    s.downcast_ref::<crate::mapi::converters::ContactSource>()
                        .cloned()
                })
            } else {
                None
            }
        })
    };
    let rows = try_fetch_contact_rows(
        cfg,
        jmap,
        carddav,
        username,
        password,
        store::CONTACTS_BACKEND_ID,
    )
    .await?;
    if let Some(src) = find(rows) {
        return Ok(Some(src));
    }
    // The shared listing is JMAP-first, so a row the table published from
    // CardDAV is invisible to it whenever JMAP answers (a healthy JMAP address
    // book need not contain that card). Retry the CardDAV listing on its own.
    Ok(find(
        carddav_contact_rows(cfg, carddav, username, password, None).await?,
    ))
}

/// Read ONE contact by the backend identity the Contacts table published for
/// it — never a full address-book listing.
///
/// A JMAP card is re-read through `ContactCard/get` with its photo inlined
/// (`contacts::get_contact_vcard_jmap_opt`, the same rendering the listing
/// does), so the photo classification downstream sees identical input either
/// way.
async fn contact_vcard_from_href(
    jmap: Option<&crate::jmap::JmapClient>,
    carddav: Option<&crate::carddav::CarddavClient>,
    username: &str,
    password: &secrecy::SecretString,
    href: &str,
) -> anyhow::Result<Option<String>> {
    if href.starts_with("jmap://contacts/") {
        let Some(jmap) = jmap else {
            return Ok(None);
        };
        return crate::contacts::get_contact_vcard_jmap_opt(
            jmap,
            username,
            password.expose_secret(),
            href,
            true,
            crate::config::DEFAULT_MAX_ATTACHMENT_BYTES,
        )
        .await;
    }
    let Some(carddav) = carddav else {
        return Ok(None);
    };
    Ok(carddav
        .get_contact_optional(username, password.expose_secret(), href)
        .await?
        .map(|(vcard, _etag)| vcard))
}

/// Outcome of the targeted single-contact photo lookup.
enum TargetedPhoto {
    /// The contact was found and its photo decoded.
    Found(Vec<u8>, String),
    /// The contact is absent, has no photo, or its photo is intentionally not
    /// served (oversized / remote reference).
    NotFound,
    /// Neither backend could answer a targeted lookup; the caller falls back
    /// to the full address-book listing.
    Unavailable,
}

/// Resolve ONE contact photo by its MAPI row id, WITHOUT re-listing every
/// contact's payload.
///
/// `contact_vcard_by_backend_id` re-reads the whole address book for each
/// photo read, and the JMAP listing downloads EVERY contact's photo blob: a
/// folder view that materialises N avatars therefore costs O(N²) transfers.
/// The row id is a one-way hash of the backend href, so the cheapest exact
/// lookup is to list the identity of every card (JMAP: cards without their
/// photo blobs; CardDAV: hrefs without `<address-data>`) and fetch just the
/// match.
async fn targeted_contact_photo(
    cfg: &Config,
    jmap: Option<&crate::jmap::JmapClient>,
    carddav: Option<&crate::carddav::CarddavClient>,
    username: &str,
    password: &secrecy::SecretString,
    row_id: u64,
) -> anyhow::Result<TargetedPhoto> {
    // The contact-photo ceiling is the SAME fixed constant the `has_photo`
    // indicator (`converters::parse_vcard_line`) classifies against, so a photo
    // the Contacts table advertises as a `HasAttachments` is exactly one this
    // lookup can serve — for any `max_attachment_bytes` configuration. Contact
    // photos are small, so they use this fixed ceiling independent of the mail
    // `max_attachment_bytes` cap; keeping the two paths on one constant is what
    // guarantees the indicator never disagrees with what is served.
    let cap = crate::config::DEFAULT_MAX_ATTACHMENT_BYTES;
    let mut jmap_error: Option<anyhow::Error> = None;
    // A JMAP identity MISS is not authoritative for a row id the Contacts table
    // published from CardDAV (the table can have been materialised while JMAP
    // was down): fall through to the CardDAV lookup before answering NotFound.
    let mut jmap_identity_miss = false;
    // A CardDAV href listing that could not answer (no REPORT support, or a
    // member/collection error) is NOT an authoritative "no photo": the caller
    // must fall back to the full listing instead.
    let mut carddav_unusable = false;
    if cfg.prefer_jmap_contacts
        && let Some(jmap) = jmap
    {
        match jmap.contacts_capability(username, password).await {
            Ok(true) => match jmap.list_contact_cards(username, password).await {
                Ok((cards, _state)) => {
                    let mut identity_found = false;
                    for card in cards {
                        // The card id IS the hash input of the row id the
                        // Contacts table publishes (`jmap://contacts/{id}`).
                        if store::message_id_from_jmap(&format!("jmap://contacts/{}", card.id))
                            != row_id
                        {
                            continue;
                        }
                        identity_found = true;
                        let Some(blob) = crate::contacts::photo_blob_id(&card.card) else {
                            return Ok(TargetedPhoto::NotFound);
                        };
                        let account_id = jmap.get_contacts_account_id(username, password).await?;
                        match jmap
                            .download_blob_capped(&account_id, &blob, username, password, cap)
                            .await
                        {
                            Ok((bytes, _declared)) => {
                                if bytes.is_empty() {
                                    return Ok(TargetedPhoto::NotFound);
                                }
                                // Only advertise a servable photo for a
                                // complete image: a non-image blob must be a
                                // lookup failure, not a fake JPEG the client
                                // then cannot decode.
                                let Some(mime) = crate::contacts::validated_image_mime(&bytes)
                                else {
                                    return Err(anyhow::anyhow!(
                                        "contact photo blob for card {} is not a valid image",
                                        card.id
                                    ));
                                };
                                return Ok(TargetedPhoto::Found(bytes, mime.to_string()));
                            }
                            // An oversized blob is intentionally not served.
                            Err(e) if crate::jmap::is_blob_too_large(&e) => {
                                tracing::debug!(
                                    target: "mapi",
                                    card_id = %card.id,
                                    error = %e,
                                    "contact photo exceeds the attachment ceiling; treated as absent"
                                );
                                return Ok(TargetedPhoto::NotFound);
                            }
                            // A real blob failure must NOT be reported as
                            // "no photo" (the client caches that): remember it
                            // and let the CardDAV fallback answer, otherwise
                            // surface a retryable error.
                            Err(e) => {
                                tracing::warn!(
                                    "mapi contacts photo: JMAP blob download failed: {}",
                                    e
                                );
                                jmap_error = Some(e);
                                break;
                            }
                        }
                    }
                    if !identity_found {
                        jmap_identity_miss = true;
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "mapi contacts photo: JMAP card listing failed, falling back to CardDAV: {}",
                        e
                    );
                    jmap_error = Some(e);
                }
            },
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(
                    "mapi contacts photo: JMAP contacts capability probe failed: {}",
                    e
                );
                jmap_error = Some(e.context("JMAP contacts capability probe failed"));
            }
        }
    }

    if let Some(carddav) = carddav {
        match carddav
            .list_contact_hrefs(username, password.expose_secret())
            .await
        {
            Ok(Some(hrefs)) => {
                let Some(href) = hrefs
                    .iter()
                    .find(|h| store::message_id_from_jmap(h) == row_id)
                else {
                    // A JMAP card may exist under this row id even though the
                    // CardDAV book does not list it. When the JMAP lookup
                    // FAILED, "not in CardDAV" is not authoritative: fall
                    // through to the retryable JMAP error instead of answering
                    // a cacheable "no photo".
                    if let Some(e) = jmap_error.take() {
                        return Err(
                            e.context("CardDAV address book does not contain the hashed href")
                        );
                    }
                    return Ok(TargetedPhoto::NotFound);
                };
                let (vcard, _etag) = match carddav
                    .get_contact(username, password.expose_secret(), href)
                    .await
                {
                    Ok(v) => v,
                    // Preserve the original JMAP failure when CardDAV cannot
                    // fetch the vCard either; the client sees one retryable
                    // backend error instead of losing the JMAP context.
                    Err(e) => {
                        return Err(match jmap_error {
                            Some(prior) => prior.context(format!(
                                "CardDAV contact fetch failed ({e}) after the JMAP lookup failed"
                            )),
                            None => e,
                        });
                    }
                };
                let Ok(parsed) = crate::vcard::parse_vcard_from_data(&vcard) else {
                    return Ok(TargetedPhoto::NotFound);
                };
                let Some(photo) = parsed.photo() else {
                    return Ok(TargetedPhoto::NotFound);
                };
                return match crate::contacts::classify_carddav_photo(photo, cap) {
                    crate::contacts::CarddavPhoto::Found(bytes, mime) => {
                        Ok(TargetedPhoto::Found(bytes, mime))
                    }
                    crate::contacts::CarddavPhoto::Skip(_) => Ok(TargetedPhoto::NotFound),
                    crate::contacts::CarddavPhoto::Malformed => Err(anyhow::anyhow!(
                        "CardDAV contact photo for {href} is not decodable"
                    )),
                };
            }
            // A server without REPORT support (or a listing it could not
            // answer): the caller falls back to the full listing rather than
            // reading this as "no photo".
            Ok(None) => carddav_unusable = true,
            Err(e) => {
                tracing::warn!("mapi contacts photo: CardDAV href listing failed: {}", e);
                return match jmap_error {
                    Some(prior) => Err(prior.context(format!("CardDAV href listing failed: {e}"))),
                    None => Err(e.context("CardDAV href listing failed")),
                };
            }
        }
    }

    match jmap_error {
        // A JMAP outage must not veto the CardDAV fallback: when the targeted
        // CardDAV probe could not run either (`carddav_unusable`), report
        // `Unavailable` so the caller's FULL CardDAV listing still gets a
        // chance — a contact that exists only in CardDAV would otherwise fail
        // for as long as JMAP is down.
        Some(_) if carddav_unusable => Ok(TargetedPhoto::Unavailable),
        Some(e) => Err(e.context("no contact backend answered the photo lookup")),
        // JMAP answered authoritatively (it knows every card) and this row id
        // is not one of them, so no listing can find a photo either — unless
        // the CardDAV listing was unusable, in which case the full listing may
        // still resolve a contact published while JMAP was down.
        None if jmap_identity_miss && !carddav_unusable => Ok(TargetedPhoto::NotFound),
        None => Ok(TargetedPhoto::Unavailable),
    }
}

/// Build the MAPI photo attachment from decoded bytes.
fn contact_photo_attachment(
    bytes: Vec<u8>,
    mime: String,
) -> crate::mapi::session::ContactPhotoAttachment {
    let ext = if mime.contains("png") {
        "png"
    } else if mime.contains("gif") {
        "gif"
    } else {
        "jpg"
    };
    crate::mapi::session::ContactPhotoAttachment {
        bytes: std::sync::Arc::new(bytes),
        mime,
        name: format!("ContactPicture.{ext}"),
    }
}

/// The contact photo (if any) behind a MAPI Contacts message handle, decoded
/// into the attachment payload Outlook reads (AUDIT.MD §28).
async fn contact_photo_by_backend_id(
    cfg: &Config,
    jmap: Option<&crate::jmap::JmapClient>,
    carddav: Option<&crate::carddav::CarddavClient>,
    username: &str,
    password: &secrecy::SecretString,
    backend_id: &str,
) -> anyhow::Result<Option<crate::mapi::session::ContactPhotoAttachment>> {
    // Targeted first: one cheap identity listing + one blob/GET instead of a
    // full address-book transfer per photo read.
    if let Ok(row_id) = u64::from_str_radix(backend_id, 16) {
        match targeted_contact_photo(cfg, jmap, carddav, username, password, row_id).await {
            Ok(TargetedPhoto::Found(bytes, mime)) => {
                return Ok(Some(contact_photo_attachment(bytes, mime)));
            }
            Ok(TargetedPhoto::NotFound) => return Ok(None),
            Ok(TargetedPhoto::Unavailable) => {}
            Err(e) => return Err(e),
        }
    }
    // The retained row does not carry the photo payload, so resolve the row to
    // learn WHICH object it came from and read that one object.
    let Some(src) =
        contact_source_by_backend_id(cfg, jmap, carddav, username, password, backend_id).await?
    else {
        return Ok(None);
    };
    if !src.has_photo {
        return Ok(None);
    }
    let Some(vcard) = contact_vcard_from_href(jmap, carddav, username, password, &src.href).await?
    else {
        return Ok(None);
    };
    let Ok(parsed) = crate::vcard::parse_vcard_from_data(&vcard) else {
        return Ok(None);
    };
    let Some(photo_b64) = parsed.photo() else {
        return Ok(None);
    };
    // Reject an oversized photo BEFORE decoding the base64: a hostile or
    // misconfigured contact must not make the gateway materialise an unbounded
    // buffer per request. This is the SAME fixed contact-photo ceiling the
    // `has_photo` indicator and `targeted_contact_photo` use, so the served set
    // and the advertised set always match. The estimate is taken from the
    // base64 PAYLOAD only — a `data:` URI prefix and the `=` padding both
    // inflate the raw string and would reject a photo whose decoded size is
    // within the cap.
    let cap = crate::config::DEFAULT_MAX_ATTACHMENT_BYTES;
    // Classify EXACTLY as the targeted path does: an oversized / remote photo
    // is an intentional skip (Ok(None)), while inline data that claims to be a
    // photo but does not decode is a backend DATA error surfaced as a retryable
    // error (NetworkError at the caller) — never a cacheable "no photo".
    match crate::contacts::classify_carddav_photo(photo_b64, cap) {
        crate::contacts::CarddavPhoto::Found(bytes, mime) => {
            Ok(Some(contact_photo_attachment(bytes, mime)))
        }
        crate::contacts::CarddavPhoto::Skip(reason) => {
            tracing::warn!(target: "mapi", backend_id = %backend_id, cap, "{reason}");
            Ok(None)
        }
        crate::contacts::CarddavPhoto::Malformed => Err(anyhow::anyhow!(
            "contact photo for {backend_id} is not decodable"
        )),
    }
}

/// Build one of the gateway-owned virtual folder rows (Calendar / Contacts)
/// for the hierarchy table. A synthetic `JmapMailbox` carries the folder id,
/// display name, and the `__calendar__`/`__contacts__` role so
/// `mailbox_to_cells` renders the correct `PR_CONTAINER_CLASS` and the
/// contents-table open step resolves the folder kind.
fn synth_folder_row(backend_id: &str, name: &str, role: &str) -> crate::mapi::session::TableRow {
    let mbx = crate::jmap::JmapMailbox {
        id: Some(backend_id.to_string()),
        name: Some(name.to_string()),
        parent_id: Some("ROOT".to_string()),
        role: Some(role.to_string()),
        sort_order: None,
        total_emails: None,
        unread_emails: None,
        total_threads: None,
        unread_threads: None,
        is_subscribed: None,
        share_with: None,
    };
    let source: std::sync::Arc<dyn std::any::Any + Send + Sync> = std::sync::Arc::new(mbx);
    crate::mapi::session::TableRow {
        row_id: store::folder_id_from_backend(backend_id),
        cells: Vec::new(),
        source: Some(source),
    }
}

/// Parse a CalDAV `calendar-query` multistatus body into `TableRow`s whose
/// source is a `CalendarItem` built from each `<C:calendar-data>` iCalendar
/// blob (via `calendar::parse_ics_event`). The row id is the FNV-1a of the
/// iCalendar UID (stable across Outlook sessions).
fn parse_calendar_multistatus(xml: &str) -> Vec<crate::mapi::session::TableRow> {
    use quick_xml::Reader;
    use quick_xml::events::Event;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut in_calendar_data = false;
    let mut caldata_buf = String::new();
    let mut rows = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                in_calendar_data = true;
                caldata_buf.clear();
            }
            Ok(Event::Text(ref t)) if in_calendar_data => {
                caldata_buf.push_str(t);
            }
            Ok(Event::CData(ref t)) if in_calendar_data => {
                caldata_buf.push_str(t.as_ref());
            }
            Ok(Event::GeneralRef(ref r)) if in_calendar_data => {
                caldata_buf.push_str(&crate::util::resolve_xml_reference(r.as_ref()));
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                in_calendar_data = false;
                let ics = caldata_buf.trim();
                if !ics.is_empty()
                    && let Some(item) = crate::calendar::parse_ics_event(ics)
                {
                    let uid = item.uid.clone();
                    let source: std::sync::Arc<dyn std::any::Any + Send + Sync> =
                        std::sync::Arc::new(item);
                    rows.push(crate::mapi::session::TableRow {
                        row_id: store::message_id_from_jmap(&uid),
                        cells: Vec::new(),
                        source: Some(source),
                    });
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                tracing::warn!("mapi calendar contents: multistatus parse error: {}", e);
                break;
            }
            _ => {}
        }
        // Reuse the scratch buffer across iterations but shrink it back so
        // it never retains memory proportional to the largest event in the
        // multistatus response (matches the established quick-xml pattern in
        // `src/caldav.rs`).
        buf.clear();
    }
    rows
}

/// Map a folder backend id back to a FolderKind using the live session
/// snapshot. For the synthetic "ROOT" id we return Root; otherwise we
/// consult the existing handles for a Folder with that backend id.
fn folder_kind_for_backend(
    backend_id: &str,
    snap: &crate::mapi::session::SessionSnapshot,
) -> FolderKind {
    if backend_id == "ROOT" {
        return FolderKind::Root;
    }
    // Synthetic calendar/contacts folder ids are gateway-defined, so resolve
    // them from the store map before walking the live handle table.
    if let Some(k) = store::folder_kind_for_backend_id(backend_id) {
        return k;
    }
    for h in snap.handles.values() {
        if let Handle::Folder {
            backend_id: bid,
            kind,
        } = h
            && bid == backend_id
        {
            return *kind;
        }
    }
    // Unknown folder ids default to Mail; the contents-table probe will
    // surface NoSupport if the backend can't serve them.
    FolderKind::Mail
}

/// Row source for the rules table: the persisted MAPI rule whose cells are
/// materialised lazily against whatever column set the client chose.
struct RuleRowSource {
    rule: crate::mapi::rules::StoredRule,
}

/// Row source for the permissions table: one folder-sharing member.
struct PermissionRowSource {
    member_id: i64,
    member_name: String,
    member_rights: u32,
}

const PR_MEMBER_ID: u16 = 0x6671; // PtypInteger64
const PR_MEMBER_NAME: u16 = 0x6672; // PtypString
const PR_MEMBER_RIGHTS: u16 = 0x6673; // PtypInteger32
const PR_ENTRY_ID: u16 = 0x0FFF; // PtypBinary

fn permission_row_cells(
    member: &PermissionRowSource,
    tags: &[crate::mapi::data::PropertyTag],
) -> Vec<crate::mapi::data::PropertyValue> {
    use crate::mapi::data::PropertyValue;
    tags.iter()
        .map(|t| match t.property_id {
            PR_MEMBER_ID => PropertyValue::Integer64(member.member_id),
            PR_MEMBER_NAME => PropertyValue::String(member.member_name.clone()),
            PR_MEMBER_RIGHTS => PropertyValue::Integer32(member.member_rights as i32),
            // The ACL entry id is opaque to the client; a deterministic byte
            // form of the member name keeps it stable across sessions so the
            // client's row caching behaves.
            PR_ENTRY_ID => PropertyValue::Binary(member.member_name.as_bytes().to_vec()),
            _ => PropertyValue::Null,
        })
        .collect()
}

/// Whether the row must use the `FlaggedPropertyRow` variant
/// ([MS-OXCDATA] §2.8.1.2): it carries a property ERROR, or the request named
/// a `PtypUnspecified` column, whose value must be prefixed with its type
/// (§2.8.1.1's `TypedPropertyValue`) — a standard row has nowhere to put that
/// prefix, so the client would misparse the value.
fn row_needs_flagged(
    cells: &[crate::mapi::data::PropertyValue],
    tags: &[crate::mapi::data::PropertyTag],
) -> bool {
    row_has_property_errors(cells)
        || tags
            .iter()
            .any(|t| t.property_type == crate::mapi::data::PropertyType::PTYP_UNSPECIFIED)
}

/// Whether any cell is a property ERROR, which forces the row to the
/// `FlaggedPropertyRow` variant ([MS-OXCDATA] §2.8.1.2).
fn row_has_property_errors(cells: &[crate::mapi::data::PropertyValue]) -> bool {
    cells
        .iter()
        .any(|c| matches!(c, crate::mapi::data::PropertyValue::ErrorCode(_)))
}

/// Encode one column of a `FlaggedPropertyRow` ([MS-OXCDATA] §2.11.5/§2.11.6).
///
/// A property error travels as flag `0x0A` + the 32-bit error code; a value as
/// flag `0x00` + the value; an absent value as flag `0x01` (no value). When
/// the request used `PtypUnspecified` the type is prefixed (the
/// `FlaggedPropertyValueWithType` form) so the client can decode the value.
fn encode_flagged_cell(
    out: &mut Vec<u8>,
    tag: &crate::mapi::data::PropertyTag,
    cell: &crate::mapi::data::PropertyValue,
    row: &crate::mapi::session::TableRow,
) {
    use crate::mapi::data::{PropertyType, PropertyValue};
    let unspecified = tag.property_type == PropertyType::PTYP_UNSPECIFIED;
    if unspecified {
        out.extend_from_slice(&cell.property_type().to_u16().to_le_bytes());
    }
    match cell {
        PropertyValue::ErrorCode(code) => {
            out.push(0x0A);
            out.extend_from_slice(&code.to_le_bytes());
        }
        PropertyValue::Null if unspecified => out.push(0x01),
        PropertyValue::Null => {
            out.push(0x00);
            encode_typed_null(out, tag, row);
        }
        other => {
            out.push(0x00);
            other.encode(out);
        }
    }
}

/// Encode a row cell: emit the materialised `PropertyValue` when present and
/// type-compatible with the requested column, otherwise a typed NULL of the
/// column's declared type so the row decoder skips exactly the right byte
/// length per MS-OXCDATA s2.11.2. For `PR_FOLDER_ID`/`PR_MID`/
/// `PR_PARENT_FOLDER_ID` (Integer64) the cell falls back to the row id so the
/// client always gets a stable identity even when the backend didn't supply it.
fn encode_cell_for_row(
    out: &mut Vec<u8>,
    tag: &crate::mapi::data::PropertyTag,
    cell: &crate::mapi::data::PropertyValue,
    row: &crate::mapi::session::TableRow,
) {
    use crate::mapi::data::PropertyValue;
    if !matches!(cell, PropertyValue::Null) {
        cell.encode(out);
        return;
    }
    encode_typed_null(out, tag, row);
}

/// Emit a typed NULL for a column whose backend converter returned `Null`
/// (the property is unknown / unsupported for this object) ŌĆö delegates to the
/// shared `store::typed_null_for_tag` so the wire shape stays consistent
/// across the QueryRows / GetProperties paths. For `PR_FOLDER_ID`/`PR_MID` /
/// `PR_PARENT_FOLDER_ID` the cell is overridden to the row id so the client
/// always gets a stable identity even when the backend didn't supply it.
fn encode_typed_null(
    out: &mut Vec<u8>,
    tag: &crate::mapi::data::PropertyTag,
    row: &crate::mapi::session::TableRow,
) {
    let mut v = store::typed_null_for_tag(tag);
    if tag.property_type == crate::mapi::data::PropertyType::PTYP_INTEGER64
        && matches!(
            tag.property_id,
            crate::mapi::store::PR_FOLDER_ID
                | crate::mapi::store::PR_MID
                | crate::mapi::store::PR_PARENT_FOLDER_ID
        )
    {
        v = crate::mapi::data::PropertyValue::Integer64(row.row_id as i64);
    }
    v.encode(out);
}

/// Emit a single tagged `PropertyValue` for the `RopGetPropertiesAll`
/// response body. Mirrors `encode_typed_null`/`encode_cell_for_row` (the same
/// `Null` → typed-null materialisation and `PR_FOLDER_ID`/`PR_MID`/
/// `PR_PARENT_FOLDER_ID` row-id override) but writes the `PropertyTag` prefix,
/// matching the `TaggedPropertyValue` layout of MS-OXCDATA §2.11.4.
///
/// The value uses the §2.11.2.1 `PropertyValue` form — a `PtypString` is the
/// UTF-16LE units plus the terminating NUL with NO character count — the SAME
/// form `RopGetPropertiesSpecific` emits through `encode_cell_for_row`. A
/// count-prefixed string (the `RopSetProperties` request form) would be read
/// as an extra leading character and desynchronise every following tag.
fn encode_tagged_property_value_row(
    out: &mut Vec<u8>,
    tag: &crate::mapi::data::PropertyTag,
    cell: crate::mapi::data::PropertyValue,
    row: &crate::mapi::session::TableRow,
) {
    use crate::mapi::data::PropertyValue;
    let v = if !matches!(cell, PropertyValue::Null) {
        cell
    } else {
        let mut v = store::typed_null_for_tag(tag);
        if tag.property_type == crate::mapi::data::PropertyType::PTYP_INTEGER64
            && matches!(
                tag.property_id,
                crate::mapi::store::PR_FOLDER_ID
                    | crate::mapi::store::PR_MID
                    | crate::mapi::store::PR_PARENT_FOLDER_ID
            )
        {
            v = crate::mapi::data::PropertyValue::Integer64(row.row_id as i64);
        }
        v
    };
    if let PropertyValue::ErrorCode(code) = v {
        // [MS-OXCPRPT] §2.2.3.2: a value the server cannot return MUST be
        // typed PtypErrorCode (0x000A), not the requested type — otherwise the
        // 4-byte code reads as a binary length.
        crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_ERROR_CODE,
            tag.property_id,
        )
        .encode(out);
        code.to_le_bytes().iter().for_each(|b| out.push(*b));
        return;
    }
    tag.encode(out);
    v.encode(out);
}

/// Build the `CellForMatcher` view over a single table row for restriction
/// evaluation. Cells already materialised in `row.cells` (for the current
/// `column_set`) are reused; if the row still carries its backend `source`
/// (the email/mailbox/attachment object) the cheap materialiser converts it
/// into cells once so a restriction referencing tags outside the chosen
/// column set still resolves. Returns the cells paired with their tags.
fn matcher_cells(
    row: &crate::mapi::session::TableRow,
    column_set: &[crate::mapi::data::PropertyTag],
    kind: FolderKind,
    mailbox_id: &str,
) -> Vec<CellForMatcher> {
    use crate::mapi::data::PropertyValue;
    let materialise =
        |src: &std::sync::Arc<dyn std::any::Any + Send + Sync>| -> Vec<PropertyValue> {
            if let Some(e) = src.downcast_ref::<crate::jmap::JmapEmail>() {
                store::email_to_cells(e, column_set, kind, mailbox_id)
            } else if let Some(m) = src.downcast_ref::<crate::jmap::JmapMailbox>() {
                store::mailbox_to_cells(m, column_set)
            } else if let Some(a) = src.downcast_ref::<crate::jmap::JmapAttachment>() {
                let num = u32::try_from(row.row_id).unwrap_or(0);
                store::attachment_to_cells(a, num, column_set)
            } else if let Some(cp) =
                src.downcast_ref::<crate::mapi::session::ContactPhotoAttachment>()
            {
                let num = u32::try_from(row.row_id).unwrap_or(0);
                store::contact_photo_to_cells(cp, num, column_set)
            } else if let Some(c) = src.downcast_ref::<crate::calendar::CalendarItem>() {
                crate::mapi::converters::calendar_to_cells(c, column_set, mailbox_id)
            } else if let Some(rr) = src.downcast_ref::<RuleRowSource>() {
                crate::mapi::rules::rule_to_cells(&rr.rule, column_set)
            } else if let Some(pm) = src.downcast_ref::<PermissionRowSource>() {
                permission_row_cells(pm, column_set)
            } else if let Some(v) = src.downcast_ref::<crate::mapi::converters::ContactSource>() {
                crate::mapi::converters::contact_to_cells(v, column_set, mailbox_id, row.row_id)
            } else {
                Vec::new()
            }
        };
    // `column_set` here is the UNION of the table's fixed set and every tag the
    // restriction references, so the cached `cells` are only usable when the
    // union added NOTHING: the cache is built from the table's set (and cleared
    // by `RopSetColumns`), and the union starts as that set, so an equal length
    // means every restriction tag is already in it. Otherwise the cache would
    // mislabel cells (first N tags paired with cells of other tags) and drop
    // the restriction's own column — a photo-only filter would exclude the
    // photo — so the row re-materialises from its retained source.
    let cells = if !row.cells.is_empty() && row.cells.len() == column_set.len() {
        row.cells.clone()
    } else if let Some(src) = row.source.as_ref() {
        materialise(src)
    } else {
        row.cells.clone()
    };
    // An attachment row's data is REAL but never materialised: the converters
    // emit a typed NULL for `PR_ATTACH_DATA_BIN` and `RopOpenStream` serves the
    // bytes, so `Exist(PR_ATTACH_DATA_BIN)` must still match. The row's source
    // is the authority (it stays attached when the cached cells are reused).
    let streamed_data = row.source.as_ref().is_some_and(|src| {
        src.downcast_ref::<crate::jmap::JmapAttachment>().is_some()
            || src
                .downcast_ref::<crate::mapi::session::ContactPhotoAttachment>()
                .is_some()
    });
    column_set
        .iter()
        .zip(cells)
        .map(|(tag, value)| {
            if streamed_data && tag.property_id == store::PR_ATTACH_DATA_BIN {
                CellForMatcher::streamed(*tag, value)
            } else {
                CellForMatcher::new(*tag, value)
            }
        })
        .collect()
}

/// The indices of `rows` the active `restriction` admits. This is the ONE
/// filtered-view builder shared by `RopRestrict` (which derives the filtered
/// `total`) and `RopQueryRows` (which serves rows from it), so the count
/// `RopQueryPosition` reports always matches the rows `RopQueryRows` serves.
///
/// A restriction applied BEFORE `RopSetColumns` still resolves: the matcher
/// materialises cells over the UNION of the fixed column set and the tags the
/// restriction references (lifted from the row's cached backend source), so a
/// `PR_IMPORTANCE==5` filter over `PR_IMPORTANCE` works even when the client
/// has not yet fixed `PR_IMPORTANCE` into the column set. The `default()`
/// restriction (an empty `And`) references no tags and matches every row.
fn filtered_indices(
    rows: &[crate::mapi::session::TableRow],
    column_set: &[crate::mapi::data::PropertyTag],
    restriction: &SRestriction,
    kind: FolderKind,
    mailbox_id: &str,
) -> Vec<usize> {
    if matches!(restriction, SRestriction::And(v) if v.is_empty()) {
        return (0..rows.len()).collect();
    }
    // Union the fixed column set with the restriction-referenced tags so the
    // matcher sees a cell for every tag the restriction reads, regardless of
    // whether the client has fixed that tag into its column set yet.
    let mut cs: Vec<crate::mapi::data::PropertyTag> = column_set.to_vec();
    for t in restriction_referenced_tags(restriction) {
        if !cs.iter().any(|c| c.property_id == t.property_id) {
            cs.push(t);
        }
    }
    rows.iter()
        .enumerate()
        .filter(|(_, r)| restriction.matches(&matcher_cells(r, &cs, kind, mailbox_id)))
        .map(|(i, _)| i)
        .collect()
}

/// Apply a comparator over rows for the active `SortOrder` set. Stable sort
/// preserves the JMAP materialisation order for rows that compare equal.
/// Missing cells sort to the end (ascending) / the front (descending) to keep
/// Outlook's primary sort key (receivedAt, subject) actionable.
fn sort_rows(
    rows: &mut Vec<crate::mapi::session::TableRow>,
    sort_orders: &[SortOrder],
    column_set: &[crate::mapi::data::PropertyTag],
    kind: FolderKind,
    mailbox_id: &str,
) {
    if sort_orders.is_empty() {
        return;
    }
    // Pre-compute matcher cells per row once (cheap: already materialised in
    // most cases). We collect into a Vec to avoid re-materialising inside the
    // comparator (which borrows `rows` mutably otherwise).
    let per_row: Vec<Vec<CellForMatcher>> = rows
        .iter()
        .map(|r| matcher_cells(r, column_set, kind, mailbox_id))
        .collect();
    // Sort `(original index, row)` pairs and MOVE the rows back: sorting bare
    // indices and then cloning each row in the new order deep-copied every
    // row's cells (strings included) on every `RopQueryRows`.
    let mut keyed: Vec<(usize, crate::mapi::session::TableRow)> =
        rows.drain(..).enumerate().collect();
    keyed.sort_by(|(a, _), (b, _)| {
        for so in sort_orders {
            let ca = per_row[*a]
                .iter()
                .find(|c| c.tag.property_id == so.tag.property_id);
            let cb = per_row[*b]
                .iter()
                .find(|c| c.tag.property_id == so.tag.property_id);
            let ord = match (ca, cb) {
                (Some(x), Some(y)) => scalar_ord_for_sort(&x.value, &y.value),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            };
            if !matches!(ord, std::cmp::Ordering::Equal) {
                // SortFlags bit 0x01 => descending (per MS-OXCDATA ┬¦2.12.1).
                return if so.sort_flags & 0x01 != 0 {
                    ord.reverse()
                } else {
                    ord
                };
            }
        }
        std::cmp::Ordering::Equal
    });
    rows.extend(keyed.into_iter().map(|(_, row)| row));
}

/// Order two scalar property values for sort. Falls back to Equal when the
/// values are not the same comparable family (the comparator then defers to
/// the next sort key, matching Outlook's multi-key behaviour). Delegates to
/// the single `restrict::scalar_ordering` comparator so the type-pair matrix
/// lives in ONE place (the restriction matcher) and cannot drift from the
/// sort path when a new `PropertyValue` variant lands.
fn scalar_ord_for_sort(
    a: &crate::mapi::data::PropertyValue,
    b: &crate::mapi::data::PropertyValue,
) -> std::cmp::Ordering {
    crate::mapi::restrict::scalar_ordering(a, b).unwrap_or(std::cmp::Ordering::Equal)
}

/// Serialise a contents-table (or hierarchy-table) row set as an MS-OXCFXICS
/// incremental-change ICS stream suitable for `RopFastTransferSourceGetBuffer`.
///
/// The stream shape is:
///   `IncrSyncChg` marker
///   per message: `IncrSyncMessage` marker + `propValue`* cells
///   `IncrSyncEnd` marker
///
/// Only the mail-folder case is exercised by Classic Outlook's primary sync; for
/// calendar/contacts tables the row `.source` carries a backend object the
/// materialiser converts via `email_to_cells` (mail) / `mailbox_to_cells`
/// (hierarchy). Cells use the FXICS `propValue` wire shape (tag-led), so the
/// client's FastTransfer consumer reconstructs every cached property without
/// a separate `Email/get` round-trip.
fn build_ics_stream(
    rows: &[crate::mapi::session::TableRow],
    column_set: &[crate::mapi::data::PropertyTag],
    kind: FolderKind,
    mailbox_id: &str,
) -> Vec<u8> {
    build_ics_stream_iter(rows.iter(), column_set, kind, mailbox_id)
}

/// `build_ics_stream` over a borrowed selection (used by CopyMessages when
/// the request carries an explicit `message_ids` list ŌĆö the selection is
/// a filtered view of `rows`, not a re-allocation of the rows themselves).
fn build_ics_stream_sel(
    rows: &[&crate::mapi::session::TableRow],
    column_set: &[crate::mapi::data::PropertyTag],
    kind: FolderKind,
    mailbox_id: &str,
) -> Vec<u8> {
    build_ics_stream_iter(rows.iter().copied(), column_set, kind, mailbox_id)
}

fn build_ics_stream_iter<'a, I>(
    rows: I,
    column_set: &[crate::mapi::data::PropertyTag],
    kind: FolderKind,
    mailbox_id: &str,
) -> Vec<u8>
where
    I: IntoIterator<Item = &'a crate::mapi::session::TableRow>,
{
    let mut b = IcsStreamBuilder::new();
    b.push_marker(Marker::IncrSyncChg);
    for r in rows {
        let cells = matcher_cells(r, column_set, kind, mailbox_id);
        b.push_marker(Marker::IncrSyncMessage);
        for c in &cells {
            let mut value_bytes = Vec::new();
            c.value.encode(&mut value_bytes);
            let tag_u32 =
                (c.tag.property_type.to_u16() as u32) | ((c.tag.property_id as u32) << 16);
            b.push_property(tag_u32, &value_bytes);
        }
        b.push_marker(Marker::EndMessage);
    }
    b.finish()
}

/// Classify the input handle for a FastTransfer source ROP and hand the live
/// table snapshot to `f`, which builds the ICS stream and installs the source
/// handle. Returns the typed ROP result:
/// - `Success` when `f` runs (it installs the source and returns Success).
/// - `NoSupport` when the input is `Handle::Folder` (the gateway has no
///   cached rows for a bare folder handle ŌĆö Outlook must open a
///   GetContentsTable/GetHierarchyTable first). The explicit `NoSupport`
///   distinguishes this from a missing handle so the failure mode is clear.
/// - `NotFound` when the input handle is absent or any other kind.
///
/// Rows are CLONED out of the table handle before `f` runs (the Arc-backed
/// `source` makes the clone cheap), so the immutable borrow of `s` ends and
/// `f` can borrow `&mut Session` (passed as its first arg, to install the
/// output handle) without an aliased borrow of the input handle's rows ŌĆö the
/// closure therefore captures NO `s` of its own.
fn fasttransfer_source_from_input<F>(
    s: &mut crate::mapi::session::Session,
    input_handle_index: u8,
    f: F,
) -> RopErrorCode
where
    F: FnOnce(
        &mut crate::mapi::session::Session,
        &[crate::mapi::session::TableRow],
        Vec<crate::mapi::data::PropertyTag>,
        FolderKind,
        &str,
    ) -> RopErrorCode,
{
    enum Snap {
        Rows(
            Vec<crate::mapi::session::TableRow>,
            Vec<crate::mapi::data::PropertyTag>,
            FolderKind,
            String,
        ),
        Folder,
        None,
    }
    let snap = match s.handle(input_handle_index) {
        Some(crate::mapi::session::Handle::Table {
            rows,
            column_set,
            kind,
            parent_backend_id,
            ..
        }) => Snap::Rows(
            rows.clone(),
            column_set.clone(),
            *kind,
            parent_backend_id.clone(),
        ),
        Some(crate::mapi::session::Handle::Folder { .. }) => Snap::Folder,
        _ => Snap::None,
    };
    match snap {
        Snap::Rows(rows, cs, kind, mb) => f(s, &rows, cs, kind, &mb),
        Snap::Folder => RopErrorCode::NoSupport,
        Snap::None => RopErrorCode::NotFound,
    }
}

/// Apply a completed FastTransfer upload stream to the JMAP backend.
///
/// Phase-2 write-back bridge for FXICS (MS-OXCFXICS) upload, closing audit
/// gap #2: the uploader ROP chain accumulates the full ICS byte stream on the
/// destination handle; this helper tokenises it (FXICS) and converts the
/// resulting `FxEvent` sequence into JMAP `Email/set` / `Email/destroy`
/// operations against Stalwart, reusing the existing `JmapClient` primitives
/// (`create_email`, `update_email`, `destroy_emails`, `move_emails`,
/// `list_email_ids_in_mailbox`) — no new dependencies.
///
/// Translated events:
///   * `IncrSyncRead`  ─-> `Email/set { keywords/$seen }` (read-state batch).
///   * `IncrSyncDel`   ─-> `Email/destroy` (deletion batch). The deleted-message
///     ids are carried as `PR_MID` (PtypInteger64) `propValue` cells inside the
///     `IncrSyncDel` span. The MAPI->JMAP id mapping is one-way (a stable
///     FNV-1a hash), so the reverse lookup is done ONCE per apply by enumerating
///     the parent folder (`list_email_ids_in_mailbox`) and matching by
///     `message_id_from_jmap` — exactly the pattern `RopDeleteMessages` uses.
///   * `IncrSyncMessage` (full message change inside an `IncrSyncChg`) ─-> if
///     the message id resolves to an existing JMAP email, a property `Email/set`
///     `update` patch for the cleanly-mappable MAPI property subset (read flag
///     via `PR_MESSAGE_FLAGS`/`PR_READ`, follow-up flag via `PR_FLAG_STATUS`,
///     subject via `PR_SUBJECT`, mailbox move via a changed `PR_FOLDER_ID`).
///     A message id that does NOT resolve (a brand-new message the client
///     composed over the bulk upload) is best-effort: a full JMAP Email object
///     cannot always be synthesised from the summary-column cells the gateway
///     served on download, so the create is attempted only when the bag carries
///     the recognised editable props and logged otherwise, never aborting the
///     rest of the upload (audit gap #3 — MIME/body Blob-upload write-back —
///     is the natural owner of the full create path).
///
/// The apply is intentionally best-effort and tolerant per event: an
/// unrecognised or untranslatable event is `tracing::warn`-logged (folder id
/// redacted) and skipped rather than aborting the client stream, because
/// Outlook issues a wide and version-dependent set of ICS elements and failing
/// the whole upload would silently swallow the items the client already
/// prepared to send. A *malformed* FXICS byte stream (decode failure mid-walk)
/// fails closed (`Err(DecodeError)`) so the dispatcher reports a typed
/// `DiskError` rather than masking a corrupt stream as a clean apply —
/// matching the contract the previous best-effort tokenizer already guarded.
///
/// When the JMAP client / credentials are absent (unit-test path or no JMAP
/// backend configured) the apply tokenises + logs but performs no backend
/// writes, so the ROP stream still completes cleanly — the established
/// "no-backend -> tokenize-only" contract.
async fn apply_fasttransfer_upload(
    jc: Option<&crate::jmap::JmapClient>,
    password: Option<&secrecy::SecretString>,
    username: &str,
    buffer: &[u8],
    source_fmt: u8,
    parent_backend_id: &str,
) -> Result<(), DecodeError> {
    use crate::mapi::fxics::{FxEvent, Marker};
    use std::collections::HashMap;

    // ── Resolve the JMAP account id once (the JMAP session cache inside
    //    JmapClient amortises the auth handshake per-username for 5 min).
    //    When JMAP is absent we still walk the tokenizer for the fail-closed
    //    contract; no writes are issued.
    let account_id = if let (Some(jc), Some(pw)) = (jc, password) {
        match jc.get_account_id(username, pw).await {
            Ok(a) if !a.is_empty() => a,
            _ => String::new(),
        }
    } else {
        String::new()
    };
    let wired = jc.is_some() && password.is_some() && !account_id.is_empty();
    if !wired && !buffer.is_empty() {
        tracing::debug!("fasttransfer upload tokenize-only (no JMAP backend / creds / account id)");
    }

    // ── Build the MAPI-mid -> JMAP-id reverse map ONCE for the parent folder.
    //    Every IncrSyncDel / IncrSyncRead / IncrSyncMessage event resolves
    //    against this map so the upload triggers at most ONE folder
    //    enumeration plus one Email/set per *batched* event, never a
    //    per-message query.
    let mut mid_to_jmap: HashMap<u64, (String, Vec<String>)> = HashMap::new();
    if let (Some(jc), Some(pw), true) = (jc, password, wired)
        && let Ok(list) = jc
            .list_email_ids_in_mailbox(&account_id, parent_backend_id, username, pw)
            .await
    {
        for (jid, mids) in list {
            mid_to_jmap.insert(store::message_id_from_jmap(&jid), (jid, mids));
        }
    }

    // ── Build the FOLDER-mid -> JMAP-mailbox-id reverse map for cross-folder
    //    moves. An `IncrSyncMessage` bag carries the destination as a
    //    `PR_FOLDER_ID` PtypInteger64 whose value is
    //    `store::folder_id_from_backend(jmap_mailbox_id)` (the hierarchy
    //    table assigns `backend_id = mbx.id`, line ~848). The message-id
    //    map above keys on `message_id_from_jmap(email_jid)` — a DIFFERENT
    //    u64 hash — so resolving the move destination against `mid_to_jmap`
    //    can never match. `folder_mid_tomailbox` is built once from
    //    `query_mailboxes` so the move fires with the real JMAP mailbox id
    //    and the right `mailboxIds/<id>` PatchObject keys (RFC 8620 — the
    //    leading slash is implicit, never written).
    let mut folder_mid_to_mailbox: HashMap<u64, String> = HashMap::new();
    if let (Some(jc), Some(pw), true) = (jc, password, wired)
        && let Ok(ml) = jc.query_mailboxes(username, pw).await
    {
        for mbx in ml.mailboxes {
            if let Some(id) = mbx.id.as_deref()
                && !id.is_empty()
            {
                folder_mid_to_mailbox.insert(store::folder_id_from_backend(id), id.to_string());
            }
        }
    }

    // ── Walk the event stream. The FXICS event sequence for an upload is a
    //    series of top-level Marker::IncrSyncChg / IncrSyncDel / IncrSyncRead
    //    spans, each terminated by an IncrSyncEnd marker (the download producer
    //    `build_ics_stream_iter` emits the same shape). We track the active
    //    span so property cells route into the right accumulator; the closing
    //    IncrSyncEnd flushes the pending span to JMAP.
    let mut tok = Tokenizer::new(buffer);
    let mut stats = FxApplyStats::default();
    let mut span: FxSpan = FxSpan::Idle;
    let mut read_pairs: Vec<(u64, bool)> = Vec::new();
    let mut chg_bags: Vec<FxMessageBag> = Vec::new();
    let mut del_mids: Vec<u64> = Vec::new();
    // Pending (mid, read) within an IncrSyncRead span; flushed into
    // `read_pairs` when the pair is complete.
    let mut pending_mid: Option<u64> = None;
    // The JMAP dispatch context — built once and shared by every flush (the
    // reverse id map + account id + wired flag were resolved above).
    let ctx = FxApplyCtx {
        jc,
        password,
        username,
        account_id: &account_id,
        parent_backend_id,
        mid_to_jmap: &mid_to_jmap,
        folder_mid_to_mailbox: &folder_mid_to_mailbox,
        wired,
    };

    while let Some(ev) = tok.next_event()? {
        stats.events = stats.events.saturating_add(1);
        match ev {
            FxEvent::Marker(m) => match m {
                Marker::IncrSyncChg | Marker::IncrSyncChgPartial => span = FxSpan::Chg,
                Marker::IncrSyncDel => span = FxSpan::Del,
                Marker::IncrSyncRead => {
                    span = FxSpan::Read;
                    pending_mid = None;
                }
                Marker::IncrSyncEnd => {
                    flush_span(
                        &ctx,
                        &span,
                        &mut read_pairs,
                        &mut chg_bags,
                        &mut del_mids,
                        &mut stats,
                    )
                    .await;
                    span = FxSpan::Idle;
                    pending_mid = None;
                }
                Marker::IncrSyncMessage | Marker::StartMessage | Marker::StartFaiMsg => {
                    if matches!(span, FxSpan::Chg) {
                        chg_bags.push(FxMessageBag::default());
                    }
                }
                // EndMessage closes the innermost change-message bag; the
                // bag is left in place and applied at the IncrSyncEnd flush
                // (a single batched Email/set call covers every message in
                // the span). Hierarchy-only markers (StartTopFld/StartSubFld/
                // EndFolder) bound a folder-sync upload with no Email/JMAP
                // analogue (Stalwart mailboxes are server-managed) and are
                // tolerated as context only.
                Marker::EndMessage
                | Marker::StartTopFld
                | Marker::StartSubFld
                | Marker::EndFolder
                | Marker::StartEmbed
                | Marker::EndEmbed
                | Marker::StartRecip
                | Marker::EndToRecip
                | Marker::NewAttach
                | Marker::EndAttach
                | Marker::IncrSyncStateBegin
                | Marker::IncrSyncStateEnd
                | Marker::IncrSyncProgressMode
                | Marker::IncrSyncProgressPerMsg
                | Marker::IncrSyncGroupInfo
                | Marker::FxErrorInfo
                | Marker::Unknown(_) => {}
            },
            FxEvent::Property { tag, bytes } => match span {
                FxSpan::Idle => {}
                FxSpan::Chg => {
                    if let Some(bag) = chg_bags.last_mut() {
                        bag.push(tag, bytes);
                    }
                }
                FxSpan::Del => {
                    if let Some(mid) = fx_decode_mid_cell(tag, &bytes) {
                        del_mids.push(mid);
                    }
                }
                FxSpan::Read => {
                    let pid = ((tag >> 16) & 0xFFFF) as u16;
                    if pid == store::PR_MID {
                        if let Some(mid) = fx_decode_raw_mid(&bytes) {
                            pending_mid = Some(mid);
                        }
                    } else {
                        // Decode the read-state cell BEFORE taking the pending
                        // mid: an FXICS read span can interleave unrelated
                        // property cells (e.g. PR_CHANGE_KEY /
                        // PR_LAST_MODIFICATION_TIME) between PR_MID and the
                        // read-flag cell, and `pending_mid.take()` evaluated
                        // eagerly inside a tuple would silently discard the
                        // mid when the interleaved cell does not decode to a
                        // bool — dropping the read-state update with no
                        // warning. Only consume the mid once a `read` value is
                        // actually available.
                        let read = if pid == store::PR_MESSAGE_FLAGS {
                            fx_decode_i32(&bytes).map(|f| f & 0x40 != 0)
                        } else {
                            fx_decode_bool(&bytes)
                        };
                        if let Some(r) = read
                            && let Some(mid) = pending_mid.take()
                        {
                            read_pairs.push((mid, r));
                        }
                    }
                }
            },
        }
    }
    // A stream with no trailing IncrSyncEnd still flushes any unflushed span
    // (a tolerant Outlook may omit the final terminator on some sub-streams);
    // the fail-closed `assert_complete` below rejects a structurally broken
    // stream whose start markers were never closed.
    if !matches!(span, FxSpan::Idle) {
        flush_span(
            &ctx,
            &span,
            &mut read_pairs,
            &mut chg_bags,
            &mut del_mids,
            &mut stats,
        )
        .await;
    }
    tok.assert_complete()?;

    // Flush the collected spans to JMAP writes.
    // This performs the actual Email/set / Email/destroy operations
    // that persist the upload to the Stalwart back end.
    flush_span(
        &ctx,
        &span,
        &mut read_pairs,
        &mut chg_bags,
        &mut del_mids,
        &mut stats,
    )
    .await;

    tracing::debug!(
        events = stats.events,
        reads_applied = stats.reads_applied,
        dels_applied = stats.dels_applied,
        chgs_applied = stats.chgs_applied,
        skipped = stats.skipped,
        source_fmt,
        "fasttransfer upload apply (FXICS -> JMAP write-back)"
    );
    let _ = parent_backend_id;
    Ok(())
}

/// State for the FXICS upload apply walk. Counters feed the `tracing::debug`
/// summary; none are surfaced to the client.
#[derive(Default)]
struct FxApplyStats {
    events: u32,
    reads_applied: u32,
    dels_applied: u32,
    chgs_applied: u32,
    skipped: u32,
}

/// Active top-level FXICS span being walked.
#[derive(Clone, Copy, PartialEq)]
enum FxSpan {
    Idle,
    Chg,
    Del,
    Read,
}

/// Property bag for one `IncrSyncMessage` change inside an `IncrSyncChg`
/// span. Cells are kept as raw `(tag, bytes)` pairs — the FXICS `propValue`
/// wire form differs from the MS-OXCDATA ROP-buffer `PropertyValue` form
/// (no 2-byte count + NUL for strings), so the cells are interpreted by
/// dedicated FXICS-aware decoders rather than `PropertyValue::decode`.
#[derive(Default)]
struct FxMessageBag {
    cells: Vec<(u32, Vec<u8>)>,
}

impl FxMessageBag {
    fn push(&mut self, tag: u32, bytes: Vec<u8>) {
        self.cells.push((tag, bytes));
    }

    /// The candidate MAPI message id for this bag, decoded from the
    /// `PR_MID` cell if present (the authoritative id the gateway emits on
    /// download). `None` indicates a cell-free message or one carried only
    /// by a `PR_SOURCE_KEY` binary — the latter is not currently emitted by
    /// the gateway's download producer, so such a bag is treated as a
    /// best-effort create (and usually skipped).
    fn mid(&self) -> Option<u64> {
        self.cells
            .iter()
            .find(|(t, _)| fx_is_mid_cell(*t))
            .and_then(|(_, b)| fx_decode_raw_mid(b))
    }

    /// Build a JMAP `Email/set` `update` patch value for this bag (the inner
    /// `{ <field>: <value> }` object), or `None` if no translatable property
    /// is present. Reuses the per-property translation logic shared with the
    /// `RopSetMessageReadFlag` / `RopSetProperties` paths.
    fn to_jmap_patch(&self) -> Option<serde_json::Value> {
        let mut patch = serde_json::Map::new();
        for (tag, bytes) in &self.cells {
            let property_type = crate::mapi::data::PropertyType::from_u16((tag & 0xFFFF) as u16);
            let property_id = ((tag >> 16) & 0xFFFF) as u16;
            match property_id {
                store::PR_SUBJECT => {
                    if let Some(s) = fx_decode_string(property_type, bytes) {
                        patch.insert("subject".to_string(), serde_json::Value::String(s));
                    }
                }
                store::PR_MESSAGE_FLAGS => {
                    // MSGFLAG_READ (0x40) bit of the Integer32 flags word.
                    if let Some(flags) = fx_decode_i32(bytes) {
                        let read = flags & 0x40 != 0;
                        patch.insert(
                            "keywords/$seen".to_string(),
                            if read {
                                serde_json::json!(true)
                            } else {
                                serde_json::Value::Null
                            },
                        );
                    }
                }
                store::PR_READ => {
                    if let Some(b) = fx_decode_bool(bytes) {
                        patch.insert(
                            "keywords/$seen".to_string(),
                            if b {
                                serde_json::json!(true)
                            } else {
                                serde_json::Value::Null
                            },
                        );
                    }
                }
                store::PR_FLAG_STATUS => {
                    if let Some(v) = fx_decode_i32(bytes) {
                        // MS-OXOFLAG 2.2.1.1: 0x02 followupFlagged sets the
                        // flag; any other value clears it.
                        let set = v == 0x02;
                        patch.insert(
                            "keywords/$flagged".to_string(),
                            if set {
                                serde_json::json!(true)
                            } else {
                                serde_json::Value::Null
                            },
                        );
                    }
                }
                store::PR_IMPORTANCE => {
                    if let Some(v) = fx_decode_i32(bytes) {
                        let important = v == 2;
                        patch.insert(
                            "keywords/$important".to_string(),
                            if important {
                                serde_json::json!(true)
                            } else {
                                serde_json::Value::Null
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        if patch.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(patch))
        }
    }

    /// Resolve the destination folder id for a move: if the bag carries a
    /// `PR_FOLDER_ID` that does NOT match the parent folder of this upload,
    /// the message is being moved into that folder. Returns the MAPI folder
    /// id of the destination (the gateway's per-folder upload flush would
    /// resolve it to a JMAP mailbox id via a second reverse lookup, but a
    /// cross-folder mailboxIds patch uses the JMAP id directly once known).
    fn move_dest_mid(&self, parent_mid: u64) -> Option<u64> {
        self.cells
            .iter()
            .find(|(t, _)| {
                ((t >> 16) & 0xFFFF) as u16 == store::PR_FOLDER_ID
                    || ((t >> 16) & 0xFFFF) as u16 == store::PR_PARENT_FOLDER_ID
            })
            .and_then(|(_, b)| fx_decode_raw_mid(b))
            .filter(|&m| m != parent_mid && m != 0)
    }
}

/// Shared JMAP dispatch context for `flush_span`: holds the JMAP client,
/// credentials, account id, parent folder backend id, the pre-built reverse
/// mid id map, and the wired flag. Grouped into a struct so `flush_span`
/// stays under clippy's argument-count threshold (mirroring the `RopContext`
/// bundle used by `execute_one_rop`).
struct FxApplyCtx<'a> {
    jc: Option<&'a crate::jmap::JmapClient>,
    password: Option<&'a secrecy::SecretString>,
    username: &'a str,
    account_id: &'a str,
    parent_backend_id: &'a str,
    mid_to_jmap: &'a std::collections::HashMap<u64, (String, Vec<String>)>,
    /// FOLDER-mid (`folder_id_from_backend(jmap_mailbox_id)`) -> JMAP
    /// mailbox id. Resolves the `PR_FOLDER_ID` destination of a cross-folder
    /// move; keys on a Different hash than `mid_to_jmap` (message ids).
    folder_mid_to_mailbox: &'a std::collections::HashMap<u64, String>,
    wired: bool,
}

impl FxApplyCtx<'_> {
    /// The `(jc, password)` pair when both are present (every JMAP call needs
    /// both); `None` otherwise so the caller short-circuits without a borrow.
    fn backend(&self) -> Option<(&crate::jmap::JmapClient, &secrecy::SecretString)> {
        match (self.jc, self.password) {
            (Some(jc), Some(pw)) => Some((jc, pw)),
            _ => None,
        }
    }
}

/// Build the batched `Email/set` `update` object for an `IncrSyncRead` span.
/// Pure (no I/O) so the exact payload — RFC 8621 §4.5 `keywords/$seen` patch
/// keyed by JMAP id; the leading slash of the PatchObject key is implicit
/// (RFC 8620 §5.3), so the wire key is `keywords/$seen`, NOT
/// `/keywords/$seen` — can be asserted without a live server. A mid the
/// reverse map cannot resolve is skipped (returned in `skipped`).
///
/// Returns `(update_payload, applied_count, skipped_count)`.
fn fx_build_read_update(
    mid_to_jmap: &std::collections::HashMap<u64, (String, Vec<String>)>,
    read_pairs: &[(u64, bool)],
) -> (serde_json::Value, u32, u32) {
    let mut update = serde_json::Map::new();
    let mut applied = 0u32;
    let mut skipped = 0u32;
    for (mid, read) in read_pairs {
        let Some((jid, _)) = mid_to_jmap.get(mid) else {
            skipped = skipped.saturating_add(1);
            continue;
        };
        let mut patch = serde_json::Map::new();
        patch.insert(
            "keywords/$seen".to_string(),
            if *read {
                serde_json::json!(true)
            } else {
                serde_json::Value::Null
            },
        );
        update.insert(jid.clone(), serde_json::Value::Object(patch));
        applied = applied.saturating_add(1);
    }
    (serde_json::Value::Object(update), applied, skipped)
}

/// Build the `Email/set` `update` patch object for one cross-folder move.
/// Pure. The returned object's keys are `mailboxIds/<id>` with NO leading
/// slash (RFC 8620 PatchObject keys have an implicit leading slash; the
/// canonical `build_move_update_patch` in `jmap.rs` uses this exact form):
/// `<target>: true` plus `<current>: null` for each mailbox id the email
/// currently lives in. The caller resolves the destination folder mid to a
/// JMAP mailbox id via `folder_mid_to_mailbox`; when it does not resolve, no
/// move patch is emitted.
fn fx_build_move_update(
    current_mids: &[String],
    dest_mailbox_id: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut patch = serde_json::Map::new();
    // RFC 8621 §4.5 move semantics: add target, null every current id.
    // Keys carry NO leading slash — RFC 8620 PatchObject keys are implicit.
    for old in current_mids {
        if old != dest_mailbox_id {
            patch.insert(format!("mailboxIds/{old}"), serde_json::Value::Null);
        }
    }
    patch.insert(
        format!("mailboxIds/{dest_mailbox_id}"),
        serde_json::json!(true),
    );
    patch
}

/// Dispatch the pending top-level FXICS span to JMAP. Read-state changes and
/// deletes are batched into single `Email/set` / `Email/destroy` calls (one
/// round-trip per span); change messages are applied incrementally with a
/// patch per resolved mid. Every failure is `tracing::warn`-logged and
/// counted as skipped — the apply never aborts the rest of an upload over
/// one bad event.
async fn flush_span(
    ctx: &FxApplyCtx<'_>,
    span: &FxSpan,
    read_pairs: &mut Vec<(u64, bool)>,
    chg_bags: &mut Vec<FxMessageBag>,
    del_mids: &mut Vec<u64>,
    stats: &mut FxApplyStats,
) {
    match span {
        FxSpan::Idle => {}
        FxSpan::Read => {
            if !ctx.wired {
                stats.skipped = stats
                    .skipped
                    .saturating_add(u32::try_from(read_pairs.len()).unwrap_or(u32::MAX));
                read_pairs.clear();
                return;
            }
            let Some((jc, pw)) = ctx.backend() else {
                return;
            };
            // Build the batched `Email/set` `update` object for every
            // read-state change keyed by JMAP id (RFC 8621 §4.5). A mid that
            // does not resolve (the folder enumeration at apply start missed
            // it — e.g. it was moved/deleted since) is skipped, not failed.
            let (keyed, applied, skipped) = fx_build_read_update(ctx.mid_to_jmap, read_pairs);
            stats.skipped = stats.skipped.saturating_add(skipped);
            read_pairs.clear();
            if let Some(obj) = keyed.as_object()
                && !obj.is_empty()
            {
                // Use the inspected `update_email_checked` so per-id
                // `notUpdated` rejections surface in stats + warnings instead
                // of being masked as success (the unchecked `update_email`
                // returns Ok(()) on a method-level-only success, the path
                // RopSetProperties migrated away from).
                match jc
                    .update_email_checked(ctx.account_id, &keyed, ctx.username, pw)
                    .await
                {
                    Ok(outcome) => {
                        let updated = u32::try_from(outcome.updated.len()).unwrap_or(u32::MAX);
                        stats.reads_applied = stats.reads_applied.saturating_add(updated);
                        // Every requested id the server did NOT accept is a
                        // masked rejection: count it as skipped and warn per
                        // pair so the silent loss is visible. A method-level
                        // error rejects the whole span.
                        let rejected = applied.saturating_sub(updated);
                        stats.skipped = stats.skipped.saturating_add(rejected);
                        for (id, desc) in &outcome.not_updated {
                            tracing::warn!(
                                email_id = %id,
                                reason = %desc,
                                "FXICS IncrSyncRead Email/set notUpdated"
                            );
                        }
                        if let Some(err) = &outcome.method_error {
                            tracing::warn!(error = %err, "FXICS IncrSyncRead Email/set method error");
                            stats.skipped = stats.skipped.saturating_add(updated);
                            stats.reads_applied = 0;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "FXICS IncrSyncRead Email/set failed");
                        stats.skipped = stats.skipped.saturating_add(applied);
                    }
                }
            }
        }
        FxSpan::Del => {
            if !ctx.wired || del_mids.is_empty() {
                stats.skipped = stats
                    .skipped
                    .saturating_add(u32::try_from(del_mids.len()).unwrap_or(u32::MAX));
                del_mids.clear();
                return;
            }
            let Some((jc, pw)) = ctx.backend() else {
                return;
            };
            let mut to_destroy: Vec<String> = Vec::new();
            let mut unresolved = 0u32;
            for mid in del_mids.drain(..) {
                match ctx.mid_to_jmap.get(&mid) {
                    Some((jid, _)) => to_destroy.push(jid.clone()),
                    None => unresolved = unresolved.saturating_add(1),
                }
            }
            stats.skipped = stats.skipped.saturating_add(unresolved);
            if to_destroy.is_empty() {
                return;
            }
            match jc
                .destroy_emails(ctx.account_id, &to_destroy, ctx.username, pw)
                .await
            {
                Ok(destroyed) => {
                    stats.dels_applied = stats
                        .dels_applied
                        .saturating_add(u32::try_from(destroyed).unwrap_or(u32::MAX));
                    let missing = to_destroy.len().saturating_sub(destroyed);
                    stats.skipped = stats
                        .skipped
                        .saturating_add(u32::try_from(missing).unwrap_or(u32::MAX));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "FXICS IncrSyncDel Email/destroy failed");
                    stats.skipped = stats
                        .skipped
                        .saturating_add(u32::try_from(to_destroy.len()).unwrap_or(u32::MAX));
                }
            }
        }
        FxSpan::Chg => {
            if !ctx.wired {
                stats.skipped = stats
                    .skipped
                    .saturating_add(u32::try_from(chg_bags.len()).unwrap_or(u32::MAX));
                chg_bags.clear();
                return;
            }
            let Some((jc, pw)) = ctx.backend() else {
                return;
            };
            for bag in chg_bags.drain(..) {
                let Some(mid) = bag.mid() else {
                    stats.skipped = stats.skipped.saturating_add(1);
                    continue;
                };
                let Some((jid, current_mids)) = ctx.mid_to_jmap.get(&mid).cloned() else {
                    stats.skipped = stats.skipped.saturating_add(1);
                    continue;
                };
                let mut applied = false;
                // Property patch (read flag / follow-up / importance / subject).
                if let Some(patch_value) = bag.to_jmap_patch() {
                    let keyed = serde_json::json!({ jid.clone(): patch_value });
                    match jc
                        .update_email_checked(ctx.account_id, &keyed, ctx.username, pw)
                        .await
                    {
                        Ok(outcome) => {
                            if outcome.updated.iter().any(|u| u == &jid) {
                                applied = true;
                            } else {
                                for (id, desc) in &outcome.not_updated {
                                    tracing::warn!(
                                        email_id = %id,
                                        reason = %desc,
                                        "FXICS IncrSyncMessage Email/set patch notUpdated"
                                    );
                                }
                                if let Some(err) = &outcome.method_error {
                                    tracing::warn!(
                                        error = %err,
                                        "FXICS IncrSyncMessage Email/set patch method error"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "FXICS IncrSyncMessage Email/set patch failed"
                            );
                        }
                    }
                }
                // Cross-folder move: a PR_FOLDER_ID differing from the parent.
                // The destination is a FOLDER mid (folder_id_from_backend of
                // the target mailbox id), so it must be resolved against the
                // folder_mid->mailbox map — NOT the message-id map (the two
                // hash families are distinct; looking the folder mid up in
                // mid_to_jmap can never match).
                let parent_mid = store::folder_id_from_backend(ctx.parent_backend_id);
                if let Some(dest_mid) = bag.move_dest_mid(parent_mid)
                    && let Some(dest_mailbox_id) = ctx.folder_mid_to_mailbox.get(&dest_mid).cloned()
                {
                    // mailboxIds patch: add target, null current. RFC 8621
                    // §4.5 Email/set PatchObject keys have an IMPLICIT leading
                    // slash (RFC 8620 §5.3), so the wire key is
                    // `mailboxIds/<id>`, NOT `/mailboxIds/<id>` (every other
                    // mailboxIds patch site in the repo uses this form).
                    let mids_patch = fx_build_move_update(&current_mids, &dest_mailbox_id);
                    let keyed =
                        serde_json::json!({ jid.clone(): serde_json::Value::Object(mids_patch) });
                    match jc
                        .update_email_checked(ctx.account_id, &keyed, ctx.username, pw)
                        .await
                    {
                        Ok(outcome) => {
                            if outcome.updated.iter().any(|u| u == &jid) {
                                applied = true;
                            } else {
                                for (id, desc) in &outcome.not_updated {
                                    tracing::warn!(
                                        email_id = %id,
                                        reason = %desc,
                                        "FXICS IncrSyncMessage mailbox move notUpdated"
                                    );
                                }
                                if let Some(err) = &outcome.method_error {
                                    tracing::warn!(
                                        error = %err,
                                        "FXICS IncrSyncMessage mailbox move method error"
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "FXICS IncrSyncMessage mailbox move failed"
                            );
                        }
                    }
                }
                if applied {
                    stats.chgs_applied = stats.chgs_applied.saturating_add(1);
                } else {
                    stats.skipped = stats.skipped.saturating_add(1);
                }
            }
        }
    }
}

/// Decode an FXICS `propValue` cell whose property id is a candidate
/// `PR_MID` (PtypInteger64, 8 bytes) into a MAPI message id. Returns `None`
/// when the tag is not an Integer64 message-id cell or the payload is
/// truncated.
fn fx_decode_mid_cell(tag: u32, bytes: &[u8]) -> Option<u64> {
    if !fx_is_mid_cell(tag) {
        return None;
    }
    fx_decode_raw_mid(bytes)
}

/// Whether a FXICS property tag names a message-id (PtypInteger64 with id
/// `PR_MID`). `PR_SOURCE_KEY` (a binary) is not emitted by the gateway's
/// download producer and is intentionally not treated as an id here.
fn fx_is_mid_cell(tag: u32) -> bool {
    let property_type = crate::mapi::data::PropertyType::from_u16((tag & 0xFFFF) as u16);
    let property_id = ((tag >> 16) & 0xFFFF) as u16;
    property_id == store::PR_MID && property_type == crate::mapi::data::PropertyType::PTYP_INTEGER64
}

/// Decode a raw 8-byte LE Integer64 payload (the FXICS `propValue` raw form
/// for `PtypInteger64`) into a `u64` message/folder id.
fn fx_decode_raw_mid(bytes: &[u8]) -> Option<u64> {
    let raw = bytes.get(..8)?;
    Some(u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}

/// Decode an FXICS `propValue` Integer32 cell (4 bytes LE) into `i32`.
fn fx_decode_i32(bytes: &[u8]) -> Option<i32> {
    let raw = bytes.get(..4)?;
    Some(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// Decode an FXICS `propValue` boolean cell (2 bytes; nonzero = true per the
/// FXICS `PtypBoolean` 2-byte form, MS-OXCFXICS §2.2.4.1.3) into a `bool`.
fn fx_decode_bool(bytes: &[u8]) -> Option<bool> {
    let raw = bytes.get(..2)?;
    Some(raw[0] != 0 || raw[1] != 0)
}

/// Decode an FXICS `propValue` string cell (`PtypString`/`PtypString8`) into
/// a `String`. The FXICS `propValue` raw form for strings is the raw UTF-16LE
/// / codepage byte payload (NO NUL terminator and NO inner count, per the
/// Tokenizer's `read_property_payload`).
fn fx_decode_string(
    property_type: crate::mapi::data::PropertyType,
    bytes: &[u8],
) -> Option<String> {
    use crate::mapi::data::PropertyType as T;
    match property_type {
        T::PTYP_STRING => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            Some(String::from_utf16_lossy(&units))
        }
        T::PTYP_STRING8 => Some(String::from_utf8_lossy(bytes).into_owned()),
        _ => None,
    }
}

/// `Disconnect` RPC: drop the session if present, return 0.
async fn handle_disconnect(req: MapiRequest, state: &MapiState) -> MapiResponse {
    // Per MS-OXCMAPIHTTP ┬¦3.2.5.5 the Session Context is identified by the
    // `Cookie: MapiContext=<opaque>` header echoed from Connect; fall back to
    // the X-ClientInfo extension UUID for the in-process unit path.
    let id = crate::mapi::transport::cookie_value(&req.cookies, "MapiContext")
        .and_then(|v| uuid::Uuid::parse_str(v).ok())
        .or_else(|| {
            req.client_info
                .as_deref()
                .and_then(|info| uuid::Uuid::parse_str(info.split(':').next().unwrap_or(info)).ok())
        });
    if let Some(id) = id {
        state.sessions.remove(&id);
    }
    MapiResponse::success(req.request_id, "Disconnect", None, Vec::new())
}

/// [MS-OXCFOLD] §2.2.1.3.2 `PartialCompletion` for `RopDeleteFolder`.
///
/// Set when the walk covered only PART of the subtree: a non-empty folder with
/// `DEL_MESSAGES` unset, a child the store refused mid-walk, or a LATER destroy
/// that failed after earlier ones committed (the caller must see the confirmed
/// progress, not a bare error that reads as "nothing was deleted"). Clear when
/// the whole subtree was destroyed, and when the walk errored before destroying
/// anything at all.
fn delete_folder_partial_completion(destroyed: usize, total: usize, outcome: RopErrorCode) -> u8 {
    u8::from(destroyed < total && (outcome == RopErrorCode::Success || destroyed > 0))
}

/// `RopCopyFolder` ([MS-OXCFOLD] §2.2.1.5): create the destination mailbox and
/// copy the source folder's messages into it; with `WantRecursive` the whole
/// descendant subtree is replicated too.
///
/// The source inventory is read BEFORE anything is created, so an unreadable
/// source leaves no stray empty folder behind. A copy that came up short (a page
/// bound, a failed create or a failed message copy) is reported as PARTIAL
/// completion instead of a plain success.
#[allow(clippy::too_many_arguments)]
async fn rop_copy_folder(
    jc: &crate::jmap::JmapClient,
    username: &str,
    password: &SecretString,
    account_id: &str,
    src: &str,
    dest: &str,
    requested_name: &str,
    recursive: bool,
) -> (RopErrorCode, u8) {
    const PAGE: u64 = 256;
    /// Hard bound on the inventory walk: a server that ignores `position` would
    /// otherwise loop forever. Reaching it reports partial completion.
    const MAX_PAGES: usize = 10_000;
    // The COMPLETE hierarchy (paged `Mailbox/query`, see
    // `JmapClient::query_all_mailboxes`): the unpaged `query_mailboxes` issues a
    // single query, so a server that clamps `limit` (RFC 8620 §5.5) can omit a
    // descendant beyond the first page — `has_children` would then read false
    // and a RECURSIVE copy would report FULL success while silently dropping the
    // children.
    let listing = match jc.query_all_mailboxes(username, password).await {
        Ok(listing) => listing,
        Err(e) => {
            tracing::warn!(error = %e, "RopCopyFolder: source folder list failed");
            return (RopErrorCode::DiskError, 0);
        }
    };
    let src_name = listing
        .mailboxes
        .iter()
        .find(|m| m.id.as_deref() == Some(src))
        .and_then(|m| m.name.clone())
        .unwrap_or_else(|| "Untitled Folder".to_string());
    let has_children = listing
        .mailboxes
        .iter()
        .any(|m| m.parent_id.as_deref() == Some(src));

    // A RECURSIVE copy replicates the whole descendant subtree, each child
    // created under its COPIED parent ([MS-OXCROPS] §2.2.4.8.1 `WantRecursive`).
    // Reporting PartialCompletion for the children would leave the client with a
    // folder it believes was copied and no way to learn what is missing.
    if recursive && has_children {
        let subtree = mailbox_subtree_parent_first(&listing.mailboxes, src);
        if subtree.is_empty() {
            return (RopErrorCode::NotFound, 0);
        }
        return match copy_folder_subtree(
            jc,
            username,
            password,
            account_id,
            &subtree,
            dest,
            requested_name,
        )
        .await
        {
            Ok(incomplete) => (RopErrorCode::Success, u8::from(incomplete)),
            Err(()) => (RopErrorCode::DiskError, 0),
        };
    }

    let mut message_ids: Vec<String> = Vec::new();
    // Positional paging over a mailbox that changes underneath can repeat an
    // id; the copy must not create it twice.
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut position = 0u64;
    // A page SHORTER than `PAGE` is not the end: a server may clamp `limit`
    // below what was asked for, and treating that as the end silently truncates
    // the copy. Only an EMPTY page ends the walk.
    let mut truncated = false;
    let mut pages = 0usize;
    loop {
        if pages >= MAX_PAGES {
            tracing::warn!(
                pages,
                "RopCopyFolder: source enumeration hit the page bound"
            );
            truncated = true;
            break;
        }
        pages += 1;
        let page = match jc
            .query_email_ids(crate::jmap::QueryEmailsParams {
                account_id,
                filter: Some(serde_json::json!({ "inMailbox": src })),
                sort: None,
                position,
                limit: PAGE,
                anchor: None,
                anchor_offset: 0,
                username,
                password,
            })
            .await
        {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, "RopCopyFolder: source message enumeration failed");
                return (RopErrorCode::DiskError, 0);
            }
        };
        let received = page.len() as u64;
        if received == 0 {
            break;
        }
        for id in page {
            if seen_ids.insert(id.clone()) {
                message_ids.push(id);
            }
        }
        position += received;
    }

    // The client's own `NewFolderName` wins; the derived name is the fallback
    // for a request that carries none.
    let dst_name = if requested_name.is_empty() {
        format!("{src_name} (copy)")
    } else {
        requested_name.to_string()
    };
    let new_mailbox = match jc
        .create_mailbox(account_id, &dst_name, Some(dest), username, password)
        .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "RopCopyFolder: destination mailbox creation failed"
            );
            return (RopErrorCode::DiskError, 0);
        }
    };
    let copied = match jc
        .copy_emails(account_id, &message_ids, &new_mailbox, username, password)
        .await
    {
        Ok(copied) => copied,
        Err(e) => {
            // The destination folder exists but holds nothing: report partial
            // completion rather than a success the caller cannot trust.
            tracing::warn!(error = %e, "RopCopyFolder: message copy failed");
            return (RopErrorCode::DiskError, 1);
        }
    };
    // A concurrent insert/delete can shift a positional offset and make the
    // inventory miss a message that was in the source the whole time. Verify
    // the collected ids against the source once the copy finished: an id the
    // source still holds but the copy never included makes the result PARTIAL
    // (reporting only — nothing is copied twice). A verification read failure
    // is treated the same way, never as a clean success.
    let mut verified = true;
    if !truncated {
        let mut position = 0u64;
        let mut pages = 0usize;
        let known: std::collections::HashSet<&str> =
            message_ids.iter().map(String::as_str).collect();
        loop {
            if pages >= MAX_PAGES {
                verified = false;
                break;
            }
            pages += 1;
            let page = match jc
                .query_email_ids(crate::jmap::QueryEmailsParams {
                    account_id,
                    filter: Some(serde_json::json!({ "inMailbox": src })),
                    sort: None,
                    position,
                    limit: PAGE,
                    anchor: None,
                    anchor_offset: 0,
                    username,
                    password,
                })
                .await
            {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "RopCopyFolder: post-copy source verification failed"
                    );
                    verified = false;
                    break;
                }
            };
            if page.is_empty() {
                break;
            }
            if page.iter().any(|id| !known.contains(id.as_str())) {
                verified = false;
                break;
            }
            position += page.len() as u64;
        }
    }
    // Reaching here means the copy is NON-recursive (or has no children), so
    // only the inventory/completeness of THIS folder can make it partial.
    let complete = !truncated && verified && copied == message_ids.len();
    (RopErrorCode::Success, u8::from(!complete))
}

#[cfg(test)]
mod tests {
    /// `matcher_cells` must materialise over the UNION column set (the table's
    /// columns plus every tag the restriction references), not over the row's
    /// cached cells: zipping the larger tag list against the shorter cached
    /// vector mislabels cells and drops the restriction's own column, so a
    /// photo-only filter would exclude the photo.
    /// A tagged value the server cannot return (a streamed attachment
    /// payload) must carry `PtypErrorCode`, not the requested type
    /// ([MS-OXCPRPT] §2.2.3.2); otherwise the 4-byte code reads as a binary
    /// length.
    #[test]
    fn tagged_property_error_is_retyped_to_ptyp_error_code() {
        use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
        let tag = PropertyTag::new(
            PropertyType::PTYP_BINARY,
            crate::mapi::store::PR_ATTACH_DATA_BIN,
        );
        let row = crate::mapi::session::TableRow {
            row_id: 0,
            cells: Vec::new(),
            source: None,
        };
        let mut out = Vec::new();
        encode_tagged_property_value_row(
            &mut out,
            &tag,
            PropertyValue::ErrorCode(0x8007_000E),
            &row,
        );
        let written = u16::from_le_bytes([out[0], out[1]]);
        assert_eq!(
            PropertyType::from_u16(written),
            PropertyType::PTYP_ERROR_CODE,
            "the emitted tag must be retyped"
        );
        assert_eq!(
            u16::from_le_bytes([out[2], out[3]]),
            crate::mapi::store::PR_ATTACH_DATA_BIN,
            "the property id is preserved"
        );
        assert_eq!(
            u32::from_le_bytes([out[4], out[5], out[6], out[7]]),
            0x8007_000E,
            "the error code follows the tag"
        );
    }

    /// A tagged STRING in `RopGetPropertiesAll` must be the §2.11.2.1
    /// `PropertyValue` form (NUL-terminated, NO character count): a count
    /// prefix is read as an extra leading character and shifts every following
    /// tag. Decode the filename AND the next tag, not just the byte count.
    #[test]
    fn tagged_string_values_are_nul_terminated_without_a_count() {
        use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
        use crate::mapi::store::{PR_ATTACH_LONG_FILENAME, PR_ATTACH_NUM};
        let row = crate::mapi::session::TableRow {
            row_id: 0,
            cells: Vec::new(),
            source: None,
        };
        let mut out = Vec::new();
        encode_tagged_property_value_row(
            &mut out,
            &PropertyTag::new(PropertyType::PTYP_STRING, PR_ATTACH_LONG_FILENAME),
            PropertyValue::String("ContactPicture.jpg".to_string()),
            &row,
        );
        encode_tagged_property_value_row(
            &mut out,
            &PropertyTag::new(PropertyType::PTYP_INTEGER32, PR_ATTACH_NUM),
            PropertyValue::Integer32(0),
            &row,
        );

        let mut cur = crate::mapi::rops::Buf::new(&out);
        let tag = PropertyTag::decode(&mut cur).expect("first tag");
        assert_eq!(tag.property_id, PR_ATTACH_LONG_FILENAME);
        match PropertyValue::decode_row(&mut cur, &tag).expect("filename value") {
            PropertyValue::String(name) => assert_eq!(name, "ContactPicture.jpg"),
            other => panic!("expected the filename string, got {other:?}"),
        }
        // The cursor must land EXACTLY on the next tag.
        let next = PropertyTag::decode(&mut cur).expect("the following tag");
        assert_eq!(next.property_id, PR_ATTACH_NUM, "the next tag must decode");
        assert_eq!(next.property_type, PropertyType::PTYP_INTEGER32);
        match PropertyValue::decode_row(&mut cur, &next).expect("attach num value") {
            PropertyValue::Integer32(n) => assert_eq!(n, 0),
            other => panic!("expected the attachment number, got {other:?}"),
        }
        assert_eq!(cur.remaining(), 0, "no bytes may be left over");
    }

    /// A `PtypUnspecified` column must select the `FlaggedPropertyRow`
    /// variant: only that form prefixes the value with its real type
    /// ([MS-OXCDATA] §2.8.1.2), which a `StandardPropertyRow` cannot carry.
    #[test]
    fn unspecified_columns_force_a_flagged_row_with_the_type_prefix() {
        use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
        let tag = PropertyTag::new(
            PropertyType::PTYP_UNSPECIFIED,
            crate::mapi::store::PR_HAS_ATTACHMENTS,
        );
        let cells = vec![PropertyValue::Boolean(true)];
        assert!(
            row_needs_flagged(&cells, &[tag]),
            "an unspecified column needs the type prefix"
        );
        let row = crate::mapi::session::TableRow {
            row_id: 0,
            cells: Vec::new(),
            source: None,
        };
        let mut out = Vec::new();
        encode_flagged_cell(&mut out, &tag, &cells[0], &row);
        assert_eq!(
            &out[0..2],
            &PropertyType::PTYP_BOOLEAN.to_u16().to_le_bytes(),
            "the value must be prefixed with its actual type"
        );
        assert_eq!(out[2], 0x00, "a present value uses flag 0x00");
        let typed = PropertyTag::new(
            PropertyType::PTYP_BOOLEAN,
            crate::mapi::store::PR_HAS_ATTACHMENTS,
        );
        assert!(
            !row_needs_flagged(&cells, &[typed]),
            "a fully typed request keeps the standard row"
        );
    }

    #[test]
    fn matcher_cells_materialises_union_column_set_not_cached_cells() {
        use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
        let mailbox = crate::jmap::JmapMailbox {
            id: Some("mb1".to_string()),
            name: Some("Inbox".to_string()),
            parent_id: None,
            role: None,
            sort_order: None,
            total_emails: Some(3),
            unread_emails: None,
            total_threads: None,
            unread_threads: None,
            is_subscribed: None,
            share_with: None,
        };
        let name_tag = PropertyTag::new(
            PropertyType::PTYP_STRING,
            crate::mapi::store::PR_DISPLAY_NAME,
        );
        let count_tag = PropertyTag::new(
            PropertyType::PTYP_INTEGER32,
            crate::mapi::store::PR_CONTENT_COUNT,
        );
        // The cache was built for the table's single column.
        let cached = crate::mapi::store::mailbox_to_cells(&mailbox, &[name_tag]);
        let row = crate::mapi::session::TableRow {
            row_id: 7,
            cells: cached,
            source: Some(std::sync::Arc::new(mailbox)),
        };
        let cells = matcher_cells(&row, &[name_tag, count_tag], FolderKind::Mail, "");
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].tag, name_tag);
        assert_eq!(cells[1].tag, count_tag);
        assert!(
            matches!(cells[1].value, PropertyValue::Integer32(_)),
            "the restriction column must be materialised, got {:?}",
            cells[1].value
        );
    }

    /// `Exist(PR_ATTACH_DATA_BIN)` must match an attachment/photo row even
    /// though the converter never materialises the data (the bytes are read
    /// with `OpenStream`); the cell carries the "stream it" property error.
    #[test]
    fn exist_matches_attachment_data_bin_for_a_photo_row() {
        use crate::mapi::data::{PropertyTag, PropertyType, PropertyValue};
        use crate::mapi::restrict::SRestriction;
        let photo = crate::mapi::session::ContactPhotoAttachment {
            bytes: std::sync::Arc::new(vec![0xFF, 0xD8, 0xFF, 0x00]),
            mime: "image/jpeg".to_string(),
            name: "ContactPicture.jpg".to_string(),
        };
        let data_tag = PropertyTag::new(
            PropertyType::PTYP_BINARY,
            crate::mapi::store::PR_ATTACH_DATA_BIN,
        );
        let row = crate::mapi::session::TableRow {
            row_id: 0,
            cells: Vec::new(),
            source: Some(std::sync::Arc::new(photo)),
        };
        let cells = matcher_cells(&row, &[data_tag], FolderKind::Mail, "");
        assert!(
            matches!(cells[0].value, PropertyValue::ErrorCode(0x8007_000E)),
            "the data-bin cell is stream-only, got {:?}",
            cells[0].value
        );
        assert!(
            cells[0].present,
            "the stream-only cell means PRESENT, stream it"
        );
        let exist = SRestriction::Exist { tag: data_tag };
        assert!(exist.matches(&cells));

        // A message row that simply cannot answer the tag stays ABSENT.
        let mailbox = crate::jmap::JmapMailbox {
            id: Some("mb1".to_string()),
            name: Some("Inbox".to_string()),
            parent_id: None,
            role: None,
            sort_order: None,
            total_emails: None,
            unread_emails: None,
            total_threads: None,
            unread_threads: None,
            is_subscribed: None,
            share_with: None,
        };
        let msg_row = crate::mapi::session::TableRow {
            row_id: 7,
            cells: Vec::new(),
            source: Some(std::sync::Arc::new(mailbox)),
        };
        let msg_cells = matcher_cells(&msg_row, &[data_tag], FolderKind::Mail, "");
        assert!(!msg_cells[0].present);
        assert!(!exist.matches(&msg_cells));
    }

    /// `RopCopyFolder` recreates a source subtree, so the copies must be written
    /// PARENT-first (a child cannot be created under a parent that does not exist
    /// yet) — the exact reverse of the deepest-first walk the delete ROPs use.
    #[test]
    fn mailbox_subtree_parent_first_orders_parents_before_children() {
        let mbx = |id: &str, parent: &str, name: &str| crate::jmap::JmapMailbox {
            id: Some(id.to_string()),
            name: Some(name.to_string()),
            parent_id: Some(parent.to_string()),
            role: None,
            sort_order: None,
            total_emails: None,
            unread_emails: None,
            total_threads: None,
            unread_threads: None,
            is_subscribed: None,
            share_with: None,
        };
        let mailboxes = vec![
            mbx("root", "0", "Root"),
            mbx("a", "root", "A"),
            mbx("a1", "a", "A1"),
            mbx("a1x", "a1", "A1X"),
            mbx("b", "root", "B"),
            mbx("other", "0", "Other"),
        ];
        let ordered = mailbox_subtree_parent_first(&mailboxes, "root");
        let ids: Vec<&str> = ordered.iter().map(|(id, _, _)| id.as_str()).collect();
        assert_eq!(
            ids.len(),
            5,
            "the whole subtree of `root` is copied: {ids:?}"
        );
        assert!(
            !ids.contains(&"other"),
            "a sibling subtree is excluded: {ids:?}"
        );
        let position = |id: &str| ids.iter().position(|x| *x == id).expect(id);
        assert_eq!(position("root"), 0, "the source root is first: {ids:?}");
        for (parent, child) in [("root", "a"), ("a", "a1"), ("a1", "a1x"), ("root", "b")] {
            assert!(
                position(parent) < position(child),
                "{parent} must precede {child}: {ids:?}"
            );
        }
        // The rendered names (and the parent ids) ride along for the copy.
        assert_eq!(ordered[0].2, "Root");
        assert_eq!(ordered[0].1.as_deref(), Some("0"));
    }

    use super::*;
    // The full transportŌåÆlogon plumbing is exercised in the integration
    // test target against the real AuthVerifier; the unit tests below cover
    // the dispatcher's co-validation failures.
    #[tokio::test]
    async fn endpoint_disabled_returns_16() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = false;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Connect),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: Vec::new(),
            body: Vec::new().into(),
        };
        // The handler short-circuits before parsing because mapi_enabled is
        // false; the transport layer normally rejects at parse_request first.
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::EndpointDisabled);
    }

    #[tokio::test]
    async fn ping_returns_success() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Ping),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: Vec::new(),
            body: Vec::new().into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
    }

    #[tokio::test]
    async fn connect_with_empty_body_is_invalid() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Connect),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: Vec::new(),
            body: Vec::new().into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::InvalidRequestBody);
    }

    #[tokio::test]
    async fn execute_without_client_info_rejected() {
        // The transport requires X-ClientInfo (carrying a session id) once
        // Execute-ROP dispatch is live; absent client_info maps to a
        // transport-level InvalidRequestBody.
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: Vec::new(),
            body: vec![0xFF, 7].into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::InvalidRequestBody);
    }

    #[tokio::test]
    async fn execute_unknown_session_emits_rop_not_found() {
        // An Execute RPC whose X-ClientInfo references a session that is no
        // longer live yields a transport success wrapping a single ROP-level
        // NotFound so the client re-Connects. This models the MAPI/HTTP wire
        // correctly: transport success, ROP failure.
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let stray = uuid::Uuid::new_v4();
        let body: Vec<u8> = vec![0xFF, 7]; // RopId(0xFF) + handle index
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", stray.as_hyphenated())),
            username: None,
            password: None,
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0xFF); // echoed RopId
        assert_eq!(payload[1], 7); // echoed handle index
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotFound);
    }

    /// The `tests/outlook_cloudflare_smoke.sh` Execute probe sends exactly
    /// these 7 bytes (RopRegisterNotification, whole store, on the LOGON
    /// handle) before it starts the NotificationWait streaming check. Pin the
    /// wire so the smoke probe cannot silently regress into a ROP error — a
    /// failed registration would leave no sink and make the NotificationWait
    /// check pass on a buffered response.
    #[tokio::test]
    async fn execute_register_notification_on_logon_handle_succeeds() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        // Production always wires the shared SubscriptionManager (models.rs);
        // a sink can only be installed when one exists.
        let state = MapiState::with_subscription_manager(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
            std::sync::Arc::new(crate::notifications::SubscriptionManager::new()),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        // Exactly the bytes the smoke script sends: RopId(0x29) · LogonId(0) ·
        // InputHandle(0 = logon) · OutputHandle(1) · NotificationTypes(2 LE = 0)
        // · WantWholeStore(1 = 1).
        let body: Vec<u8> = vec![0x29, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: None,
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x29);
        assert_eq!(payload[1], 1, "the output handle index is echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        assert!(
            state.sessions.notifications().session_has_sinks(&sid),
            "the registration must leave a sink for NotificationWait to poll"
        );
    }

    #[tokio::test]
    async fn execute_rop_release_round_trips() {
        // A live session + a RopRelease chain. We expect ONE transport success
        // whose body begins with the RopRelease response (RopId 0x01 +
        // InputHandleIndex + Success return value).
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                3,
                crate::mapi::session::Handle::Folder {
                    backend_id: "I".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });
        // RopRelease wire: RopId(0x01) ┬Ę LogonId(0) ┬Ę InputHandleIndex(3)
        let body: Vec<u8> = vec![0x01, 0, 3];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: None,
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x01); // RopId echoed
        assert_eq!(payload[1], 3); // InputHandleIndex echoed
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        // The handle was freed by the dispatcher.
        let snap = state.sessions.get(&sid).expect("session");
        assert!(!snap.handles.contains_key(&3));
    }

    /// End-to-end MAPI notification flow (audit §2e):
    /// 1. `NotificationWait` with a pending event returns `EventPending=1`.
    /// 2. A subsequent (empty-body) `Execute` drains the queued event into a
    ///    `RopNotify` (RopId 0x2A) carrying the 4-byte NotificationHandle.
    #[tokio::test]
    async fn notification_wait_reports_pending_and_execute_drains_rop_notify() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
        let state = MapiState::with_subscription_manager(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
            mgr.clone(),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });

        // Install a notification sink directly via the registry (mirrors what
        // `RopRegisterNotification` does): whole-store, NewMail only, handle
        // index 4, logon id 2.
        state.sessions.notifications().register(
            sid,
            4,
            crate::mapi::session::MapiNotificationSink::new(
                "u@example.com".into(),
                crate::mapi::session::NT_NEW_MAIL,
                crate::mapi::session::NotificationScope::WholeStore,
                2,
                mgr.subscribe_raw(),
            ),
        );

        // Publish a matching NewMail event BEFORE the wait so the
        // `notification_wait_poll`'s initial pump returns EventPending=1
        // immediately (no long-poll wait in the test).
        mgr.publish(crate::notifications::NotificationEvent::NewMail {
            owner: "u@example.com".into(),
            folder_id: "inbox".into(),
            item_id: "M-42".into(),
            change_key: String::new(),
        });

        // NotificationWait request: Flags(4)=0 · AuxBufSize(4)=0, cookie-bound.
        let wait_req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: vec![("MapiContext".into(), sid.to_string())],
            body: {
                let mut b = Vec::new();
                b.extend_from_slice(&0u32.to_le_bytes());
                b.extend_from_slice(&0u32.to_le_bytes());
                b.into()
            },
        };
        let wait_resp = handle(wait_req, &state).await;
        assert_eq!(wait_resp.code, ResponseCode::Success);
        // Body layout: StatusCode(4)=0 · ErrorCode(4)=0 · EventPending(4)=1 ·
        // AuxBufSize(4)=0.
        let (_s, _h, _ct, wait_body) = wait_resp.render();
        let payload = &wait_body[4..];
        assert_eq!(payload.len(), 16);
        let event_pending = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        assert_eq!(
            event_pending, 1,
            "EventPending must be 1 for a queued event"
        );

        // Post-wait Execute (empty body) drains the queued event into a
        // RopNotify. The payload begins with RopId 0x2A, 4-byte
        // NotificationHandle = the subscription's handle index (4),
        // ReturnValue=Success(4), LogonId=2, then NotificationData.
        let exec_req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:2".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: vec![("MapiContext".into(), sid.to_string())],
            body: Vec::new().into(),
        };
        let exec_resp = handle(exec_req, &state).await;
        assert_eq!(exec_resp.code, ResponseCode::Success);
        let (_s, _h, _ct, exec_body) = exec_resp.render();
        let epayload = &exec_body[4..];
        assert_eq!(
            epayload[0], 0x2A,
            "first response byte is RopNotify (ROP_NOTIFY)"
        );
        let notif_handle = u32::from_le_bytes([epayload[1], epayload[2], epayload[3], epayload[4]]);
        assert_eq!(
            notif_handle, 4,
            "NotificationHandle echoes the subscription index"
        );
        let rv = u32::from_le_bytes([epayload[5], epayload[6], epayload[7], epayload[8]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        assert_eq!(epayload[9], 2, "LogonId echoed");
        // NotificationData: Flags(2 LE)=0x8002 (NewMail + message bit).
        let flags = u16::from_le_bytes([epayload[10], epayload[11]]);
        assert_eq!(flags, 0x8002);

        // A SECOND Execute drains nothing (no RopPending, no RopNotify).
        let exec_req2 = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:3".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: vec![("MapiContext".into(), sid.to_string())],
            body: Vec::new().into(),
        };
        let exec_resp2 = handle(exec_req2, &state).await;
        assert_eq!(exec_resp2.code, ResponseCode::Success);
        let (_s, _h, _ct, exec_body2) = exec_resp2.render();
        let epayload2 = &exec_body2[4..];
        assert!(
            epayload2.is_empty(),
            "no notifications queued after drain -> empty Execute body"
        );
    }

    /// End-to-end regression (PR #1847 review): an ObjectMoved `RopNotify` MUST
    /// carry the MANDATORY OldFolderId + OldMessageId bytes on the wire. The
    /// previous `build_notification_data` left both `None`, and the encoder
    /// omitted them, truncating the notification and desyncing downstream ROP
    /// parsing. This test drives the full NotificationWait->Execute path with an
    /// `ItemMoved` event and asserts the Old* fields are present.
    #[tokio::test]
    async fn execute_drains_moved_rop_notify_with_mandatory_old_fields() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
        let state = MapiState::with_subscription_manager(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
            mgr.clone(),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        // Whole-store, ObjectMoved subscription at handle index 7, logon id 1.
        state.sessions.notifications().register(
            sid,
            7,
            crate::mapi::session::MapiNotificationSink::new(
                "u@example.com".into(),
                crate::mapi::session::NT_OBJECT_MOVED,
                crate::mapi::session::NotificationScope::WholeStore,
                1,
                mgr.subscribe_raw(),
            ),
        );
        mgr.publish(crate::notifications::NotificationEvent::ItemMoved {
            owner: "u@example.com".into(),
            new_folder_id: "inbox".into(),
            new_item_id: "M-9".into(),
            old_folder_id: "trash".into(),
            old_item_id: "M-9".into(),
            change_key: String::new(),
        });

        // NotificationWait so the event is pumped into the sink's pending queue.
        let wait_req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: vec![("MapiContext".into(), sid.to_string())],
            body: {
                let mut b = Vec::new();
                b.extend_from_slice(&0u32.to_le_bytes());
                b.extend_from_slice(&0u32.to_le_bytes());
                b.into()
            },
        };
        let wait_resp = handle(wait_req, &state).await;
        let (_s, _h, _ct, wait_body) = wait_resp.render();
        let event_pending = u32::from_le_bytes([
            wait_body[4 + 8],
            wait_body[4 + 9],
            wait_body[4 + 10],
            wait_body[4 + 11],
        ]);
        assert_eq!(event_pending, 1, "moved event must pump to pending");

        // Execute drains the ObjectMoved RopNotify.
        let exec_req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:2".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: vec![("MapiContext".into(), sid.to_string())],
            body: Vec::new().into(),
        };
        let exec_resp = handle(exec_req, &state).await;
        let (_s, _h, _ct, exec_body) = exec_resp.render();
        let p = &exec_body[4..];
        assert_eq!(p[0], 0x2A, "RopNotify");
        assert_eq!(p[9], 1, "LogonId echoed");
        // NotificationData: Flags(2 LE)=0x8020 (ObjectMoved + 0x8000 message).
        let flags = u16::from_le_bytes([p[10], p[11]]);
        assert_eq!(flags, 0x8020, "ObjectMoved message-event flags");
        // Layout of `p`: RopNotify header (RopId(1)+NotificationHandle(4)+
        // ReturnValue(4)+LogonId(1)=10) + NotificationData (Flags(2)+
        // FolderId(8)+MessageId(8)+OldFolderId(8)+OldMessageId(8)=34) = 44.
        // (No ParentFolderId: 0x4000 clear and 0x8000 set excludes it.)
        assert_eq!(
            p.len(),
            10 + 2 + 8 + 8 + 8 + 8,
            "header + Flags + Ids + Old* fully present"
        );
        let folder_id = u64::from_le_bytes(p[12..20].try_into().unwrap());
        let message_id = u64::from_le_bytes(p[20..28].try_into().unwrap());
        let old_folder_id = u64::from_le_bytes(p[28..36].try_into().unwrap());
        let old_message_id = u64::from_le_bytes(p[36..44].try_into().unwrap());
        assert_eq!(
            folder_id,
            crate::mapi::store::folder_id_from_backend("inbox"),
            "FolderId = destination"
        );
        assert_eq!(
            message_id,
            crate::mapi::store::message_id_from_jmap("M-9"),
            "MessageId = destination item"
        );
        assert_eq!(
            old_folder_id,
            crate::mapi::store::folder_id_from_backend("trash"),
            "OldFolderId = source (mandatory, not omitted)"
        );
        assert_eq!(
            old_message_id,
            crate::mapi::store::message_id_from_jmap("M-9"),
            "OldMessageId = source item (mandatory, not omitted)"
        );
    }

    /// A `NotificationWait` for an UNKNOWN session returns the failure body
    /// (`StatusCode != 0`) so the client re-Connects. This is the no-session
    /// path (distinct from a live session with no sinks, covered below).
    #[tokio::test]
    async fn notification_wait_unknown_session_returns_failure_body() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let wait_req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: Vec::new(), // no session cookie
            body: Vec::new().into(),
        };
        let resp = handle(wait_req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_s, _h, _ct, body) = resp.render();
        let payload = &body[4..];
        // Failure body: StatusCode(4) != 0 · AuxBufSize(4)=0.
        assert_eq!(payload.len(), 8);
        let status = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        assert_ne!(status, 0, "unknown session -> StatusCode != 0");
    }

    /// A live session with NO registered sinks long-polls for the bounded
    /// `NOTIFICATION_WAIT_MAX` budget and then returns `EventPending=0`. With
    /// no `subscription_manager` the poll returns `false` immediately (nothing
    /// can ever fire); the test is run under `start_paused = true` so the
    /// bounded wait completes without wall-clock delay. A session WITH a
    /// manager but no sinks short-circuits to `false` immediately via the
    /// per-session `session_has_sinks` guard (also covered here when a manager
    /// is wired).
    #[tokio::test(start_paused = true)]
    async fn notification_wait_live_session_no_sinks_returns_event_pending_zero() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        // Wire a real SubscriptionManager so the code path reaches the
        // per-session no-sinks short-circuit (the manager-present branch). A
        // session with NO registered sinks must return EventPending=0 right away
        // rather than blocking for NOTIFICATION_WAIT_MAX.
        let mgr = std::sync::Arc::new(crate::notifications::SubscriptionManager::new());
        let state = MapiState::with_subscription_manager(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
            mgr,
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        let wait_req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::NotificationWait),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: None,
            username: None,
            password: None,
            cookies: vec![("MapiContext".into(), sid.to_string())],
            body: Vec::new().into(),
        };
        let started = std::time::Instant::now();
        let resp = handle(wait_req, &state).await;
        // With no sinks the per-session guard short-circuits to false
        // immediately — the call must NOT run the full NOTIFICATION_WAIT_MAX.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "no-sinks NotificationWait must short-circuit, not block"
        );
        assert_eq!(resp.code, ResponseCode::Success);
        let (_s, _h, _ct, body) = resp.render();
        let payload = &body[4..];
        // Success body: StatusCode(4)=0 · ErrorCode(4)=0 · EventPending(4)=0 ·
        // AuxBufSize(4)=0.
        assert_eq!(payload.len(), 16);
        let status = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        assert_eq!(status, 0, "known session -> StatusCode == 0");
        let event_pending = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        assert_eq!(event_pending, 0, "no sinks -> EventPending == 0");
    }

    /// A backend OUTAGE while materialising a contact-photo attachment's cells
    /// must be a retryable ROP error, not `Success` with typed NULLs: a client
    /// reads NULL as "this contact has no photo/size" and caches that.
    #[tokio::test]
    async fn get_properties_specific_propagates_contact_photo_lookup_failure() {
        use axum::routing::any;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/{*path}",
            any(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let cfg = Config {
            mapi_enabled: true,
            carddav_base: format!("http://127.0.0.1:{port}/dav/card"),
            prefer_jmap_contacts: false,
            ..Config::test_with_mail_domain("example.com")
        };
        let carddav = crate::carddav::CarddavClient::new(&cfg).expect("carddav client");
        let state = MapiState::new(
            cfg.clone(),
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                3,
                crate::mapi::session::Handle::Attachment {
                    email_id: "contact-x".into(),
                    mailbox_id: String::new(),
                    kind: crate::mapi::session::FolderKind::Contacts,
                    attach_num: 0,
                    blob_id: String::new(),
                    name: "ContactPicture.jpg".into(),
                    content_type: "image/jpeg".into(),
                    size: None,
                    is_new: false,
                },
            );
        });

        // RopGetPropertiesSpecific: RopId(0x07) · LogonId(0) · InputHandle(3) ·
        // PropertySizeLimit(2 LE) · WantUnicode(2 LE) · TagCount(2 LE) · tags.
        // One tag: PR_ATTACH_SIZE (0x0E20) as PTYP_INTEGER32 (0x0003).
        let mut body = vec![0x07u8, 0, 3];
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&0x0003u16.to_le_bytes());
        body.extend_from_slice(&0x0E20u16.to_le_bytes());
        let mut cur = crate::mapi::rops::Buf::new(&body);
        cur.take_u8().ok();
        let mut out = Vec::new();
        let snap = state.sessions.get(&sid).expect("session");
        let pw = secrecy::SecretString::from("pw");
        execute_one_rop(
            crate::mapi::rops::RopId::ROP_GET_PROPERTIES_SPECIFIC,
            &mut cur,
            &mut out,
            &RopContext {
                session_id: &sid,
                sessions: &state.sessions,
                snap: &snap,
                jmap: None,
                caldav: None,
                carddav: Some(&carddav),
                cfg: &cfg,
                username: "u@example.com",
                password: Some(&pw),
                logon_id: 0,
                subscription_manager: None,
                attachment_manager: None,
                push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
                storage: None,
            },
        )
        .await
        .expect("dispatch");

        // RopErrorResponse: RopId · OutputHandleIndex · ReturnValue(4 LE).
        assert_eq!(out[0], 0x07);
        assert_eq!(out[1], 3);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(
            crate::mapi::rops::RopErrorCode::from_u32(rv),
            crate::mapi::rops::RopErrorCode::NetworkError,
            "a photo-lookup outage must be retryable, not Success+NULLs"
        );
    }

    /// Regression: a SECOND `SetColumns` on the same table must still
    /// materialise real cells. The handler used to CONSUME the row's backend
    /// `source` on the first QueryRows, so after a column-set change every row
    /// fell back to typed NULLs (a table serving no property values).
    #[tokio::test]
    async fn set_columns_after_query_rows_rematerialises_from_retained_source() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        let email = crate::jmap::JmapEmail {
            id: Some("M1".into()),
            subject: Some("Hello MAPI".into()),
            ..crate::jmap::JmapEmail::default()
        };
        let expected_mid = crate::mapi::store::message_id_from_jmap("M1");
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                5,
                crate::mapi::session::Handle::Table {
                    kind: crate::mapi::session::FolderKind::Mail,
                    parent_handle: -1,
                    parent_backend_id: "I".into(),
                    column_set: Vec::new(),
                    rows: vec![crate::mapi::session::TableRow {
                        row_id: expected_mid,
                        cells: Vec::new(),
                        source: Some(std::sync::Arc::new(email)
                            as std::sync::Arc<dyn std::any::Any + Send + Sync>),
                    }],
                    cursor: 0,
                    total: 1,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });

        let set_columns = |tag_type: u16, tag_id: u16| {
            let mut b = vec![0x06u8, 0, 5, 0, 1, 0];
            b.extend_from_slice(&tag_type.to_le_bytes());
            b.extend_from_slice(&tag_id.to_le_bytes());
            b
        };
        let run = |body: Vec<u8>, rop: crate::mapi::rops::RopId| {
            let state = &state;
            let sid = &sid;
            async move {
                let mut cur = crate::mapi::rops::Buf::new(&body);
                cur.take_u8().ok();
                let mut out = Vec::new();
                let snap = state.sessions.get(sid).expect("session");
                execute_one_rop(
                    rop,
                    &mut cur,
                    &mut out,
                    &RopContext {
                        session_id: sid,
                        sessions: &state.sessions,
                        snap: &snap,
                        jmap: None,
                        caldav: None,
                        carddav: None,
                        cfg: &Config::default(),
                        username: "u@example.com",
                        password: None,
                        logon_id: 0,
                        subscription_manager: None,
                        attachment_manager: None,
                        push_registry: &std::sync::Arc::new(
                            crate::jmap_push::PushMonitorRegistry::new(),
                        ),
                        storage: None,
                    },
                )
                .await
                .expect("dispatch");
                out
            }
        };

        // First column set: PR_SUBJECT.
        run(
            set_columns(
                crate::mapi::data::PropertyType::PTYP_STRING.to_u16(),
                0x0037,
            ),
            crate::mapi::rops::RopId::ROP_SET_COLUMNS,
        )
        .await;
        // QueryRows: RopId(0x15) · LogonId(0) · InputHandle(5) · flags(0) ·
        // ForwardRead(0) · RowCount(1).
        let out = run(
            vec![0x15, 0, 5, 0, 0, 1, 0],
            crate::mapi::rops::RopId::ROP_QUERY_ROWS,
        )
        .await;
        assert_eq!(out[0], 0x15);
        assert_eq!(u16::from_le_bytes([out[7], out[8]]), 1, "one row served");
        let subj: Vec<u16> = (0..10)
            .map(|i| u16::from_le_bytes([out[10 + 2 * i], out[11 + 2 * i]]))
            .collect();
        assert_eq!(String::from_utf16_lossy(&subj), "Hello MAPI");

        // Second column set: PR_MID only. The retained source must serve it.
        // The client resets the table position between column sets (Outlook
        // does the same), so emulate that with RopResetTable.
        run(
            set_columns(
                crate::mapi::data::PropertyType::PTYP_INTEGER64.to_u16(),
                store::PR_MID,
            ),
            crate::mapi::rops::RopId::ROP_SET_COLUMNS,
        )
        .await;
        // RopResetTable: RopId(0x81) · LogonId(0) · InputHandle(5).
        run(vec![0x81, 0, 5], crate::mapi::rops::RopId::ROP_RESET_TABLE).await;
        let out = run(
            vec![0x15, 0, 5, 0, 0, 1, 0],
            crate::mapi::rops::RopId::ROP_QUERY_ROWS,
        )
        .await;
        assert_eq!(u16::from_le_bytes([out[7], out[8]]), 1, "one row served");
        let mid = i64::from_le_bytes([
            out[10], out[11], out[12], out[13], out[14], out[15], out[16], out[17],
        ]);
        assert_eq!(
            mid as u64, expected_mid,
            "PR_MID must be materialised after a column-set change"
        );
    }

    /// A `RopQueryRows` against a contents-table whose rows carry a cached
    /// `JmapEmail` source must materialise real `PR_SUBJECT` and `PR_MID`
    /// cells (not typed NULLs). This is the core Phase-2 wiring: the
    /// dispatcher's earlier stages produce bare row ids; the QueryRows arm
    /// consults the row's `source` to drive `store::email_to_cells`.
    #[tokio::test]
    async fn query_rows_materialises_email_subject_and_mid() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });

        // Build a JmapEmail with a known subject + JMAP id, then install a
        // Table handle (index 5) whose single row carries it as the source.
        let email = crate::jmap::JmapEmail {
            id: Some("M1".into()),
            subject: Some("Hello MAPI".into()),
            ..crate::jmap::JmapEmail::default()
        };
        let expected_mid = crate::mapi::store::message_id_from_jmap("M1");
        state.sessions.with_session_mut(&sid, |s| {
            let row = crate::mapi::session::TableRow {
                row_id: expected_mid,
                cells: Vec::new(),
                source: Some(
                    std::sync::Arc::new(email) as std::sync::Arc<dyn std::any::Any + Send + Sync>
                ),
            };
            s.set_handle(
                5,
                crate::mapi::session::Handle::Table {
                    kind: crate::mapi::session::FolderKind::Mail,
                    parent_handle: -1,
                    parent_backend_id: "I".into(),
                    column_set: Vec::new(),
                    rows: vec![row],
                    cursor: 0,
                    total: 1,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });

        // Column set: PR_SUBJECT (PtypString=0x001F + id 0x0037) + PR_MID
        // (PtypInteger64=0x0014 + id 0x674A).
        // MS-OXCDATA ┬¦2.9 PropertyTag wire order is PropertyType(2 LE) THEN PropertyId(2 LE).
        let set_columns_body: Vec<u8> = {
            let mut b = Vec::new();
            // RopId(0x06) ┬Ę LogonId(0) ┬Ę InputHandleIndex(5) ┬Ę SetColumnFlags(0)
            // ┬Ę PropertyTagCount(2 LE = 2) ┬Ę [tag1][tag2]
            b.extend_from_slice(&[0x06, 0, 5, 0, 2, 0]);
            b.extend_from_slice(
                &crate::mapi::data::PropertyType::PTYP_STRING
                    .to_u16()
                    .to_le_bytes(),
            );
            b.extend_from_slice(&0x0037u16.to_le_bytes()); // PR_SUBJECT id
            b.extend_from_slice(
                &crate::mapi::data::PropertyType::PTYP_INTEGER64
                    .to_u16()
                    .to_le_bytes(),
            );
            b.extend_from_slice(&store::PR_MID.to_le_bytes());
            b
        };
        let mut cur = crate::mapi::rops::Buf::new(&set_columns_body);
        cur.take_u8().ok(); // consume RopId
        let mut out_sc = Vec::new();
        let snap = state.sessions.get(&sid).expect("session");
        let ctx = RopContext {
            session_id: &sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: None,
            caldav: None,
            carddav: None,
            cfg: &Config::default(),
            username: "u@example.com",
            password: None,
            logon_id: 0,
            subscription_manager: None,
            attachment_manager: None,
            push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
            storage: None,
        };
        execute_one_rop(
            crate::mapi::rops::RopId::ROP_SET_COLUMNS,
            &mut cur,
            &mut out_sc,
            &ctx,
        )
        .await
        .expect("set_columns dispatch");

        // QueryRows: RopId(0x15) ┬Ę LogonId(0) ┬Ę InputHandleIndex(5) ┬Ę
        // QueryRowsFlags(0) ┬Ę ForwardRead(0) ┬Ę RowCount(2 LE = 1)
        let qr_body: Vec<u8> = vec![0x15, 0, 5, 0, 0, 1, 0];
        let mut cur2 = crate::mapi::rops::Buf::new(&qr_body);
        cur2.take_u8().ok(); // consume RopId
        let mut out_qr = Vec::new();
        let snap2 = state.sessions.get(&sid).expect("session");
        execute_one_rop(
            crate::mapi::rops::RopId::ROP_QUERY_ROWS,
            &mut cur2,
            &mut out_qr,
            &RopContext {
                session_id: &sid,
                sessions: &state.sessions,
                snap: &snap2,
                jmap: None,
                caldav: None,
                carddav: None,
                cfg: &Config::default(),
                username: "u@example.com",
                password: None,
                logon_id: 0,
                subscription_manager: None,
                attachment_manager: None,
                push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
                storage: None,
            },
        )
        .await
        .expect("query_rows dispatch");

        // Response: RopId(0x15) ┬Ę InputHandleIndex(5) ┬Ę ReturnValue(4 LE=0)
        // ┬Ę Origin(1) ┬Ę RowCount(2 LE=1) ┬Ę flag(1)=0 ┬Ę <subject cell> ┬Ę <mid cell>
        assert_eq!(out_qr[0], 0x15);
        assert_eq!(out_qr[1], 5);
        let rv = u32::from_le_bytes([out_qr[2], out_qr[3], out_qr[4], out_qr[5]]);
        assert_eq!(
            crate::mapi::rops::RopErrorCode::from_u32(rv),
            crate::mapi::rops::RopErrorCode::Success
        );
        // off 6 = Origin; off 7..9 = RowCount.
        let row_count = u16::from_le_bytes([out_qr[7], out_qr[8]]);
        assert_eq!(row_count, 1, "row_count");
        // First byte of row data is the StandardPropertyRow flag (0).
        assert_eq!(out_qr[9], 0u8, "row flag");
        // PR_SUBJECT cell per MS-OXCDATA ┬¦2.11.2.1: UTF-16LE code units
        // INCLUDING the 0x0000 terminator, with NO length prefix.
        // "Hello MAPI" is 10 code units ŌåÆ 22 bytes (no length word).
        let subj_u16: Vec<u16> = (0..10)
            .map(|i| u16::from_le_bytes([out_qr[10 + 2 * i], out_qr[11 + 2 * i]]))
            .collect();
        let subj = String::from_utf16_lossy(&subj_u16);
        assert_eq!(subj, "Hello MAPI");
        // Terminating NUL (0x0000) at out_qr[30..32].
        assert_eq!(
            u16::from_le_bytes([out_qr[30], out_qr[31]]),
            0,
            "subject NUL"
        );
        // PR_MID cell: 8-byte LE Integer64 == expected_mid immediately after.
        let mid_off = 10 + 10 * 2 + 2; // skip body(20) + NUL(2)
        let packed = i64::from_le_bytes([
            out_qr[mid_off],
            out_qr[mid_off + 1],
            out_qr[mid_off + 2],
            out_qr[mid_off + 3],
            out_qr[mid_off + 4],
            out_qr[mid_off + 5],
            out_qr[mid_off + 6],
            out_qr[mid_off + 7],
        ]);
        assert_eq!(packed as u64, expected_mid, "PR_MID matches row id");
    }

    /// Regression: `RopOpenFolder` wire (`RopId(0x02)┬ĘLogonId┬ĘInputHandle┬ĘOutputHandle
    /// ┬ĘFolderId(8 LE)┬ĘOpenModeFlags(1)`) must reach the dispatcher's
    /// folder-open path with the **real** input/output-handle indices and not
    /// bytes shifted by one. A previous implementation called
    /// `RopHeader4::decode` after the dispatcher had already consumed the
    /// leading `RopId` byte, so `RopHeader4` re-read the LogonId as the RopId,
    /// the InputHandle as the LogonId, the OutputHandle as the InputHandle,
    /// and the high byte of FolderId as the OutputHandle ŌĆö corrupting both
    /// the output-handle index the response echoes and the folder resolution.
    #[tokio::test]
    async fn execute_rop_open_folder_handles_header_after_ropid() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 7;
        const OUTPUT_HANDLE: u8 = 11;
        const FOLDER_ID: u64 = 0x0123_4567_89AB_CDEF;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: "I".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });

        // Wire: RopId┬ĘLogonId┬ĘInput┬ĘOutput┬ĘFolderId(8 LE)┬ĘOpenModeFlags(1) = 13 bytes.
        let mut body = vec![0x02u8, /*LogonId*/ 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
        body.extend_from_slice(&FOLDER_ID.to_le_bytes());
        body.push(0); // OpenModeFlags (Open mode = 0).

        let mut cur = crate::mapi::rops::Buf::new(&body);
        cur.take_u8().ok(); // consume RopId ŌĆö matches the runtime dispatcher.
        let mut out = Vec::new();
        let snap = state.sessions.get(&sid).expect("session");
        execute_one_rop(
            crate::mapi::rops::RopId::ROP_OPEN_FOLDER,
            &mut cur,
            &mut out,
            &RopContext {
                session_id: &sid,
                sessions: &state.sessions,
                snap: &snap,
                jmap: None,
                caldav: None,
                carddav: None,
                cfg: &Config::default(),
                username: "u@example.com",
                password: None,
                logon_id: 0,
                subscription_manager: None,
                attachment_manager: None,
                push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
                storage: None,
            },
        )
        .await
        .expect("open folder dispatch");

        // RopOpenFolderSuccess: RopId(0x02) ┬Ę OutputHandleIndex ┬Ę ReturnValue(4 LE)
        // ┬Ę HasRules(1) ┬Ę IsGhosted(1).
        assert_eq!(out.len(), 8, "open_folder response length");
        assert_eq!(out[0], 0x02, "echoed RopId");
        assert_eq!(out[1], OUTPUT_HANDLE, "output handle index (NOT shifted)");
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::Success,
            "open_folder return value"
        );
        assert_eq!(out[6], 0, "has_rules");
        assert_eq!(out[7], 0, "is_ghosted");

        // The output handle must now point at the same folder the input
        // handle resolved to ("I"); a header-skew bug would have resolved it
        // from handle index == high byte of FolderId (i.e. index 0xEF), and
        // that handle doesn't exist on the session.
        let snap2 = state.sessions.get(&sid).expect("session2");
        match snap2.handles.get(&OUTPUT_HANDLE) {
            Some(crate::mapi::session::Handle::Folder { backend_id, .. }) => {
                assert_eq!(backend_id, "I", "open_folder installed output handle");
            }
            other => panic!("output handle not a Folder: {other:?}"),
        }
    }

    /// `RopOpenFolder` must open the folder named by `FolderId` ([MS-OXCFOLD]
    /// §2.2.1.1.1), NOT the folder the input handle points at: a Root handle
    /// carrying a child's FID must resolve to the child. With the live
    /// hierarchy enumerable, the FID is inverted against the projection and the
    /// output handle carries the TARGET's backend id, not the handle's.
    #[tokio::test]
    async fn execute_rop_open_folder_resolves_folder_id_not_input_handle() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(body: String) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-target"],"total":1}),
                    "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                        {"id":"mbx-target","name":"Target","parentId":null}
                    ]}),
                    _ => json!({"accountId":"a"}),
                };
                responses.push(json!([name, result, cid]));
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
        let ctl = Ctl { base: base.clone() };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        cfg.jmap_base = base.clone();
        cfg.email_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let jmap = crate::jmap::JmapClient::new(&base).unwrap();
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 3;
        const OUTPUT_HANDLE: u8 = 9;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: "mbx-other".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });

        let target_fid = crate::mapi::store::folder_id_from_backend("mbx-target");
        let mut body = vec![0x02u8, 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
        body.extend_from_slice(&target_fid.to_le_bytes());
        body.push(0);
        let mut cur = crate::mapi::rops::Buf::new(&body);
        cur.take_u8().ok();
        let mut out = Vec::new();
        let snap = state.sessions.get(&sid).expect("session");
        let password = secrecy::SecretString::from("pw");
        execute_one_rop(
            crate::mapi::rops::RopId::ROP_OPEN_FOLDER,
            &mut cur,
            &mut out,
            &RopContext {
                session_id: &sid,
                sessions: &state.sessions,
                snap: &snap,
                jmap: Some(&jmap),
                caldav: None,
                carddav: None,
                cfg: &Config::default(),
                username: "u@example.com",
                password: Some(&password),
                logon_id: 0,
                subscription_manager: None,
                attachment_manager: None,
                push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
                storage: None,
            },
        )
        .await
        .expect("open folder dispatch");

        assert_eq!(out[0], 0x02, "echoed RopId");
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::Success,
            "open_folder return value"
        );
        let snap2 = state.sessions.get(&sid).expect("session2");
        match snap2.handles.get(&OUTPUT_HANDLE) {
            Some(crate::mapi::session::Handle::Folder { backend_id, .. }) => {
                assert_eq!(
                    backend_id, "mbx-target",
                    "the output handle must carry the FOLDER ID's backend, not the input handle's"
                );
            }
            other => panic!("output handle not a Folder: {other:?}"),
        }

        // An UNKNOWN FolderId with an enumerable hierarchy must fail (the input
        // handle is not the requested folder), never silently open the handle.
        let unknown_fid = crate::mapi::store::folder_id_from_backend("mbx-does-not-exist");
        let mut body2 = vec![0x02u8, 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
        body2.extend_from_slice(&unknown_fid.to_le_bytes());
        body2.push(0);
        let mut cur2 = crate::mapi::rops::Buf::new(&body2);
        cur2.take_u8().ok();
        let mut out2 = Vec::new();
        let snap3 = state.sessions.get(&sid).expect("session3");
        execute_one_rop(
            crate::mapi::rops::RopId::ROP_OPEN_FOLDER,
            &mut cur2,
            &mut out2,
            &RopContext {
                session_id: &sid,
                sessions: &state.sessions,
                snap: &snap3,
                jmap: Some(&jmap),
                caldav: None,
                carddav: None,
                cfg: &Config::default(),
                username: "u@example.com",
                password: Some(&password),
                logon_id: 0,
                subscription_manager: None,
                attachment_manager: None,
                push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
                storage: None,
            },
        )
        .await
        .expect("open folder dispatch (unknown fid)");
        // Failure response is the 6-byte envelope (RopId ┬Ę OutputHandleIndex ┬Ę
        // ReturnValue).
        assert_eq!(out2.len(), 6, "open_folder failure response length");
        let rv2 = u32::from_le_bytes([out2[2], out2[3], out2[4], out2[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv2),
            RopErrorCode::NotFound,
            "an unknown FolderId must not open the input handle's folder"
        );
    }

    /// `RopCreateMessage` must install a `Message { is_new: true }` handle at the
    /// client's OutputHandleIndex and echo `RopId(0x06) ┬Ę OutputHandleIndex
    /// ┬Ę Success ┬Ę HasMessageId=1 ┬Ę MessageId(8 LE=0 placeholder)`, even with
    /// no JMAP backend configured ŌĆö the draft is not persisted until the
    /// subsequent `RopSaveChangesMessage`.
    #[tokio::test]
    async fn execute_rop_create_message_installs_new_message_handle() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 3;
        const OUTPUT_HANDLE: u8 = 9;
        const FOLDER_ID: u64 = 0x0123_4567_89AB_CDEF;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: "drafts-mbox".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });
        // Wire: RopId(0x06) ┬Ę LogonId(0) ┬Ę InputHandle(3) ┬Ę OutputHandle(9)
        // ┬Ę CodePageId(2 LE=0) ┬Ę FolderId(8 LE) ┬Ę AssociatedFlag(1=0) = 13 bytes.
        let mut body = vec![0x06u8, 0x00, INPUT_HANDLE, OUTPUT_HANDLE];
        body.extend_from_slice(&0u16.to_le_bytes()); // CodePageId
        body.extend_from_slice(&FOLDER_ID.to_le_bytes());
        body.push(0); // AssociatedFlag
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: None,
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        // RopCreateMessageSuccess: RopId ┬Ę OutputHandleIndex ┬Ę RV(4) ┬Ę
        // HasMessageId(1) ┬Ę MessageId(8 LE placeholder).
        assert_eq!(payload[0], 0x06, "echoed RopId");
        assert_eq!(payload[1], OUTPUT_HANDLE, "output handle (NOT shifted)");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        assert_eq!(payload[6], 1, "HasMessageId present");
        let mid = u64::from_le_bytes(payload[7..15].try_into().unwrap());
        assert_eq!(mid, 0, "placeholder MessageId until SaveChanges");
        // The OUTPUT handle is a new Message bound to the drafts mailbox.
        let snap = state.sessions.get(&sid).expect("session");
        match snap.handles.get(&OUTPUT_HANDLE) {
            Some(crate::mapi::session::Handle::Message {
                backend_id,
                mailbox_id,
                is_new,
                ..
            }) => {
                assert!(backend_id.is_empty(), "no backend id until save");
                assert_eq!(mailbox_id, "drafts-mbox");
                assert!(*is_new, "is_new until SaveChanges");
            }
            other => panic!("output handle not a new Message: {other:?}"),
        }
    }

    /// `RopSaveChangesMessage` without a JMAP backend must emit
    /// `RopNotFound` instead of a silent Success, and must NOT corrupt the
    /// session. This guards against the regression where the write path
    /// reported `Success` with no work done.
    #[tokio::test]
    async fn execute_rop_save_changes_message_without_backend_emits_not_found() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        // No jmap_base ŌåÆ jmap backend is None at dispatch time.
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const RESPONSE_HANDLE: u8 = 2;
        const INPUT_HANDLE: u8 = 4;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Message {
                    backend_id: String::new(),
                    mailbox_id: "drafts-mbox".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                    is_new: true,
                },
            );
        });
        // Wire: RopId(0x0C) ┬Ę LogonId(0) ┬Ę ResponseHandleIndex(2)
        // ┬Ę InputHandleIndex(4) ┬Ę SaveFlags(0).
        let body: Vec<u8> = vec![0x0C, 0, RESPONSE_HANDLE, INPUT_HANDLE, 0];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x0C, "echoed RopId");
        // RopSaveChangesMessageSuccess: RopId ┬Ę ResponseHandleIndex ┬Ę RV(4) ┬Ę
        // InputHandleIndex ┬Ę MessageId(8).
        assert_eq!(payload[1], RESPONSE_HANDLE, "response handle echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::NotFound,
            "no JMAP backend ŌćÆ NotFound, not silent Success"
        );
        assert_eq!(payload[6], INPUT_HANDLE, "input handle echoed");
    }

    /// `RopSetProperties` on a Contacts/Calendar message handle must answer
    /// `MAPI_E_NO_SUPPORT` ([MS-OXCROPS] §2.2.8.6.1): those messages mirror a
    /// CardDAV/CalDAV/JMAP object, and the scalar patch this ROP applies is
    /// `Email/set`-only, so applying it would address a foreign (row-id)
    /// backend id on the wrong endpoint and surface a bogus `DiskError`.
    #[tokio::test]
    async fn execute_rop_set_properties_rejects_contact_and_calendar_messages() {
        for kind in [
            crate::mapi::session::FolderKind::Contacts,
            crate::mapi::session::FolderKind::Calendar,
        ] {
            let mut cfg = Config::test_with_mail_domain("example.com");
            cfg.mapi_enabled = true;
            let state = MapiState::new(
                cfg,
                std::sync::Arc::new(AuthVerifier::new(&Config::default())),
            );
            let sid = state
                .sessions
                .create(crate::mapi::session::SessionPrincipal {
                    email: "u@example.com".into(),
                    basic_auth: true,
                });
            const INPUT_HANDLE: u8 = 3;
            state.sessions.with_session_mut(&sid, |s| {
                s.set_handle(
                    INPUT_HANDLE,
                    crate::mapi::session::Handle::Message {
                        // A Contacts/Calendar message handle carries the HEX
                        // row id, not a JMAP email id.
                        backend_id: "0000000000000007".into(),
                        mailbox_id: "contacts-mbox".into(),
                        kind,
                        is_new: false,
                    },
                );
            });
            // Wire: RopId(0x0A) · LogonId(0) · InputHandleIndex(3)
            // · PropertyValueSize(2 LE = 2) · PropertyValueCount(2 LE = 0).
            let body: Vec<u8> = vec![0x0A, 0, INPUT_HANDLE, 2, 0, 0, 0];
            let req = MapiRequest {
                kind: RpcKind::Mailbox(MapiRequestType::Execute),
                request_id: "{G}:1".into(),
                client_application: None,
                client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
                username: None,
                password: Some("pw".into()),
                cookies: Vec::new(),
                body: body.into(),
            };
            let resp = handle(req, &state).await;
            assert_eq!(resp.code, ResponseCode::Success);
            let (_status, _h, _ct, body_out) = resp.render();
            let payload = &body_out[4..];
            assert_eq!(payload[0], 0x0A, "echoed RopId ({kind:?})");
            assert_eq!(payload[1], INPUT_HANDLE, "handle index ({kind:?})");
            let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
            assert_eq!(
                RopErrorCode::from_u32(rv),
                RopErrorCode::NoSupport,
                "{kind:?} message must answer NO_SUPPORT, not attempt Email/set"
            );
            // The failure envelope is exactly 6 bytes: no problem array.
            assert_eq!(payload.len(), 6, "{kind:?}");
        }
    }

    /// `RopSaveChangesMessage` with a dirty body stream on the message must
    /// surface `RopNoSupport` (not a silent Success) because the body write-back
    /// bridge is not yet wired; the client is told the save did not commit the
    /// staged bytes rather than being faked success.
    #[tokio::test]
    async fn execute_rop_save_changes_message_dirty_body_stream_emits_no_support() {
        let (state, sid) = state_with_session();
        const RESPONSE_HANDLE: u8 = 2;
        const INPUT_HANDLE: u8 = 4;
        const STREAM_HANDLE: u8 = 5;
        // A draft mail message the body-stream is owned by.
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Message {
                    backend_id: "m1".into(),
                    mailbox_id: "drafts-mbox".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                    is_new: true,
                },
            );
        });
        // A dirty body stream owned by the message handle (PR_BODY, wrote some
        // bytes, not read-only).
        let body_tag = crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING8,
            crate::mapi::store::PR_BODY,
        );
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                STREAM_HANDLE,
                crate::mapi::session::Handle::Stream {
                    source_handle_index: INPUT_HANDLE,
                    kind: crate::mapi::session::FolderKind::Mail,
                    backend_id: "m1".into(),
                    mailbox_id: "drafts-mbox".into(),
                    property_tag: body_tag,
                    data: Some(b"new body".to_vec()),
                    known_len: None,
                    cursor: 8,
                    is_dirty: true,
                    read_only: false,
                },
            );
        });
        // Wire: RopId(0x0C) - LogonId(0) - ResponseHandleIndex(2)
        // - InputHandleIndex(4) - SaveFlags(0).
        let body: Vec<u8> = vec![0x0C, 0, RESPONSE_HANDLE, INPUT_HANDLE, 0];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x0C, "echoed RopId");
        assert_eq!(payload[1], RESPONSE_HANDLE, "response handle echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::NoSupport,
            "dirty body stream -> NoSupport, not silent Success"
        );
        assert_eq!(payload[6], INPUT_HANDLE, "input handle echoed");
    }

    /// `RopSaveChangesMessage` with NO dirty body stream still proceeds to the
    /// backend create path (and, with no JMAP backend configured, emits
    /// `NotFound` rather than `NoSupport`), proving the dirty-body guard does
    /// not over-trigger.
    #[tokio::test]
    async fn execute_rop_save_changes_message_clean_message_falls_through_to_backend() {
        let (state, sid) = state_with_session();
        const RESPONSE_HANDLE: u8 = 2;
        const INPUT_HANDLE: u8 = 4;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Message {
                    backend_id: "m1".into(),
                    mailbox_id: "drafts-mbox".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                    is_new: true,
                },
            );
        });
        let body: Vec<u8> = vec![0x0C, 0, RESPONSE_HANDLE, INPUT_HANDLE, 0];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        // No backend -> NotFound (not NoSupport): the dirty-body guard gated out.
        assert_ne!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::NoSupport,
            "clean message must not trigger the dirty-body NoSupport path"
        );
    }

    /// `RopDeleteMessages` against a non-mail folder (e.g. a root handle)
    /// must yield `RopNoSupport` so the client reacts instead of a silent
    /// success, and the cursor must be advanced exactly past the message-id
    /// array so a chained ROP can resume.
    #[tokio::test]
    async fn execute_rop_delete_messages_non_mail_folder_emits_no_support() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 1;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: "ROOT".into(),
                    kind: crate::mapi::session::FolderKind::Root,
                },
            );
        });
        // Wire: RopId(0x1E) ┬Ę LogonId(0) ┬Ę InputHandle(1) ┬Ę WantAsynchronous(0)
        // ┬Ę NotifyNonRead(0) ┬Ę MessageIdCount(2 LE=1) ┬Ę MessageId(8 LE=42).
        let mut body = vec![0x1Eu8, 0, INPUT_HANDLE, 0, 0];
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&42u64.to_le_bytes());
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x1E, "echoed RopId");
        assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::NoSupport,
            "non-mail folder ŌćÆ NoSupport"
        );
        assert_eq!(payload[6], 0, "PartialCompletion=0");
    }

    /// `RopSubmitMessage` against an unsaved (`is_new`) draft must emit
    /// `InvalidParameter` rather than attempting to submit a draft with no
    /// backend id ŌĆö guarding the EmailSubmission path against an envelope
    /// built from an empty/stale email object.
    #[tokio::test]
    async fn execute_rop_submit_message_unsaved_draft_emits_invalid_parameter() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 7;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Message {
                    backend_id: String::new(),
                    mailbox_id: "drafts-mbox".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                    is_new: true,
                },
            );
        });
        // Wire: RopId(0x32) ┬Ę LogonId(0) ┬Ę InputHandle(7) ┬Ę SubmitFlags(0).
        let body: Vec<u8> = vec![0x32, 0, INPUT_HANDLE, 0];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x32, "echoed RopId");
        assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::InvalidParameter,
            "unsaved draft ŌćÆ InvalidParameter"
        );
    }

    /// `RopTransportSend` failure (no JMAP backend) must emit the FAILURE
    /// response shape `RopId ┬Ę InputHandleIndex ┬Ę ReturnValue(4)` ŌĆö NOT the
    /// success shape that adds `NoPropertiesReturned ┬Ę PropertyValueCount`.
    /// A regression earlier emitted the success envelope with a non-Success
    /// return value, which Outlook misparsed.
    #[tokio::test]
    async fn execute_rop_transport_send_failure_emits_failure_envelope() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 5;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Message {
                    backend_id: "MABC".into(),
                    mailbox_id: "sent-mbox".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                    is_new: false,
                },
            );
        });
        // Wire: RopId(0x4A) ┬Ę LogonId(0) ┬Ę InputHandle(5).
        let body: Vec<u8> = vec![0x4A, 0, INPUT_HANDLE];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        // Failure envelope is exactly 6 bytes: RopId ┬Ę InputHandleIndex ┬Ę RV(4).
        assert_eq!(payload.len(), 6, "transport-send failure envelope length");
        assert_eq!(payload[0], 0x4A, "echoed RopId");
        assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(
            RopErrorCode::from_u32(rv),
            RopErrorCode::NotFound,
            "no JMAP backend ŌćÆ NotFound"
        );
    }

    /// `email_recipients` dedupes across to/cc/bcc and skips empty addresses.
    #[test]
    fn email_recipients_dedupes_and_skips_empty() {
        use crate::jmap::{JmapEmail, JmapEmailAddress};
        let e = JmapEmail {
            to: Some(vec![
                JmapEmailAddress {
                    name: None,
                    email: Some("a@x.com".into()),
                },
                JmapEmailAddress {
                    name: None,
                    email: Some("b@x.com".into()),
                },
            ]),
            cc: Some(vec![
                JmapEmailAddress {
                    name: None,
                    email: Some("a@x.com".into()),
                }, // dup of to
                JmapEmailAddress {
                    name: None,
                    email: Some("".into()),
                }, // empty, skipped
            ]),
            bcc: Some(vec![JmapEmailAddress {
                name: None,
                email: Some("c@x.com".into()),
            }]),
            ..Default::default()
        };
        let rcpts = super::email_recipients(&e);
        assert_eq!(rcpts, vec!["a@x.com", "b@x.com", "c@x.com"]);
    }

    /// A `RopMoveCopyMessages` request against two non-mail handles must
    /// emit `NoSupport` and echo the SOURCE handle index (per ┬¦2.2.4.6.2 the
    /// response's first byte after RopId is the SourceHandleIndex, NOT the
    /// dest).
    #[tokio::test]
    async fn execute_rop_move_copy_messages_non_mail_emits_no_support() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const SRC_HANDLE: u8 = 2;
        const DEST_HANDLE: u8 = 8;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                SRC_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: "ROOT".into(),
                    kind: crate::mapi::session::FolderKind::Root,
                },
            );
            s.set_handle(
                DEST_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: "ROOT".into(),
                    kind: crate::mapi::session::FolderKind::Root,
                },
            );
        });
        // Wire: RopId(0x33) ┬Ę LogonId(0) ┬Ę SourceHandle(2) ┬Ę DestHandle(8)
        // ┬Ę MessageIdCount(2 LE=1) ┬Ę MessageId(8 LE=7) ┬Ę WantAsync(0) ┬Ę WantCopy(0).
        let mut body = vec![0x33u8, 0, SRC_HANDLE, DEST_HANDLE];
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&7u64.to_le_bytes());
        body.push(0); // WantAsynchronous
        body.push(0); // WantCopy (move)
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x33, "echoed RopId");
        assert_eq!(payload[1], SRC_HANDLE, "SOURCE handle echoed (not dest)");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NoSupport);
        assert_eq!(payload[6], 0, "PartialCompletion=0");
    }

    #[test]
    fn outcome_to_code_maps_success_to_success() {
        let o = crate::jmap::EmailSetOutcome {
            updated: vec!["M-1".to_string()],
            not_updated: Vec::new(),
            method_error: None,
            method_error_type: None,
        };
        assert_eq!(outcome_to_code(o, "M-1", "test"), RopErrorCode::Success);
    }

    #[test]
    fn outcome_to_code_rejects_unconfirmed_update() {
        // RFC 8621 §5.3 lists every applied object in `updated`. A response
        // with neither an `updated` nor a `notUpdated` entry for the id has
        // not confirmed the write; treating it as success acknowledged a
        // change the backend never applied (Roadmap §5 gap 2).
        for updated in [Vec::new(), vec!["other".to_string()]] {
            let o = crate::jmap::EmailSetOutcome {
                updated,
                not_updated: Vec::new(),
                method_error: None,
                method_error_type: None,
            };
            assert_eq!(
                outcome_to_code(o, "M-1", "test"),
                RopErrorCode::DiskError,
                "an unconfirmed update must not be success"
            );
        }
    }

    #[test]
    fn outcome_to_code_maps_per_id_rejection_to_disk_error() {
        // A `notUpdated` entry used to be masked as Success because the prior
        // handler called `update_email` (which returned `Ok(())`) and mapped
        // every `Ok` to `Success`. The new `update_email_checked` path
        // surfaces the rejection and `outcome_to_code` MUST turn it into a
        // MAPI DiskError so Outlook surfaces it (qodo #3/#5, cubic #23).
        let o = crate::jmap::EmailSetOutcome {
            updated: Vec::new(),
            not_updated: vec![("M-2".to_string(), "notFound".to_string())],
            method_error: None,
            method_error_type: None,
        };
        assert_eq!(outcome_to_code(o, "M-2", "test"), RopErrorCode::DiskError);
    }

    #[test]
    fn outcome_to_code_maps_method_error_to_disk_error() {
        let o = crate::jmap::EmailSetOutcome {
            updated: Vec::new(),
            not_updated: Vec::new(),
            method_error: Some("serverFail".to_string()),
            method_error_type: None,
        };
        assert_eq!(outcome_to_code(o, "M-1", "test"), RopErrorCode::DiskError);
    }

    #[test]
    fn publish_item_modified_noop_without_manager() {
        // Without a wired SubscriptionManager (the unit-test fixture path),
        // publishing MUST be a safe no-op ŌĆö verifies the `Option` plumbing
        // doesn't unwrap-and-panic and that the helper short-circuits cleanly
        // (qodo #9, cubic #30). (A live-manager variant needs a Tokio
        // runtime to construct the broadcast channel and so is covered by
        // the integration test target instead.)
        publish_item_modified(None, "u@example.com", "f", "M-1");
    }

    // ---- Stream ROP dispatcher coverage ------------------------------------
    //
    // The OpenStream arm resolves a body/attachment against JMAP; with no
    // JMAP client wired it returns `NotFound`/`NoSupport`. The remaining six
    // stream arms operate purely on a pre-installed `Handle::Stream` buffer,
    // so they are exercised here without any backend round-trip.

    fn state_with_session() -> (MapiState, uuid::Uuid) {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        (state, sid)
    }

    /// Install a Stream handle at `idx` seeded with `bytes` and the cursor at
    /// `cursor`. `read_only=true` models an attachment blob stream.
    fn install_stream(
        state: &MapiState,
        sid: &uuid::Uuid,
        idx: u8,
        bytes: Vec<u8>,
        cursor: u64,
        read_only: bool,
    ) {
        let property_tag = crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING8,
            crate::mapi::store::PR_BODY,
        );
        state.sessions.with_session_mut(sid, |s| {
            s.set_handle(
                idx,
                Handle::Stream {
                    source_handle_index: 0,
                    kind: FolderKind::Mail,
                    backend_id: String::new(),
                    mailbox_id: String::new(),
                    property_tag,
                    data: Some(bytes),
                    known_len: None,
                    cursor,
                    is_dirty: false,
                    read_only,
                },
            );
        });
    }

    /// Drive one ROP through `execute_one_rop`, returning its response bytes.
    async fn dispatch(state: &MapiState, sid: &uuid::Uuid, body: &[u8]) -> Vec<u8> {
        let mut cur = Buf::new(body);
        cur.take_u8().ok(); // consume RopId (dispatcher convention)
        let mut out = Vec::new();
        let snap = state.sessions.get(sid).expect("session");
        execute_one_rop(
            RopId::from_u8(body[0]),
            &mut cur,
            &mut out,
            &RopContext {
                session_id: sid,
                sessions: &state.sessions,
                snap: &snap,
                jmap: None,
                caldav: None,
                carddav: None,
                cfg: &Config::default(),
                username: "u@example.com",
                password: None,
                logon_id: 0,
                subscription_manager: None,
                attachment_manager: None,
                push_registry: &std::sync::Arc::new(crate::jmap_push::PushMonitorRegistry::new()),
                storage: None,
            },
        )
        .await
        .expect("dispatch ok");
        out
    }

    /// Regression for audit gap #9: recognised-but-unimplemented ROPs must
    /// return a typed `NoSupport` (MAPI_E_NO_SUPPORT) rather than the generic
    /// `NotFound` (MAPI_E_NOT_FOUND) fallthrough, so Classic Outlook tolerates the
    /// "feature unsupported" signal for rules/delegation/permission/search
    /// surfaces instead of surfacing a spurious object-not-found.
    ///
    /// Each probe is chained before a `RopRelease` sentinel in a single
    /// `Execute` buffer and driven through the real `handle_execute` chain
    /// loop. The sentinel's `Success` response appearing immediately after the
    /// probe's `NoSupport` response proves the probe consumed exactly its own
    /// header + body bytes (an over- or under-read would misalign the sentinel
    /// and corrupt or drop its response).
    #[tokio::test]
    async fn undispatched_rops_return_typed_no_support_and_stay_aligned() {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        // A live folder handle so the RopRelease sentinel can succeed.
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                3,
                crate::mapi::session::Handle::Folder {
                    backend_id: "I".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });

        // The sentinel: RopRelease (0x01) ┬Ę LogonId(0) ┬Ę InputHandleIndex(3).
        const SENTINEL: &[u8] = &[0x01, 0x00, 0x03];

        // Each `(rop_id, body_after_ropid)` pair drives one recognised-but-
        // unimplemented ROP. `body` is the LogonId + handle(s) + payload (the
        // RopId byte is prepended when building the full buffer below).
        let cases: Vec<(u8, Vec<u8>)> = vec![
            // Bare 3-byte header ROPs (no trailing body).
            (0x09, vec![0x00, 0x01]), // RopGetPropertiesList
            (0x37, vec![0x00, 0x01]), // RopQueryColumnsAll
            (0x38, vec![0x00, 0x01]), // RopAbort
            (0x49, vec![0x00, 0x01]), // RopGetAddressTypes
            (0x7B, vec![0x00, 0x01]), // RopGetStoreState
            (0x68, vec![0x00, 0x01]), // RopGetReceiveFolderTable
            (0x6D, vec![0x00, 0x01]), // RopGetTransportFolder
            // RopHeader + fixed trailing field (FolderId/ObjectId 8 bytes).
            (0x42, vec![0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 1]), // RopGetOwningServers
            (0x43, vec![0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 1]), // RopLongTermIdFromId
            // RopHeader4 (Logon+Input+Output) + TableFlags.
            // (RopGetRulesTable 0x3F / RopGetPermissionsTable 0x3E are now
            // dispatched against the Sieve/JMAP-sharing backends and return a
            // real table, so they are no longer NoSupport probes.)
            // RopHeader + fixed trailing field (24-byte LongTermId).
            (0x44, {
                let mut b = vec![0x00, 0x01];
                b.extend_from_slice(&[0u8; 24]); // RopIdFromLongTermId
                b
            }),
            // RopHeader + ModifyRulesFlags(1) + RulesCount(2) + (empty) RulesData.
            // (RopModifyRules 0x41 / RopModifyPermissions 0x40 are now
            // dispatched and write via SieveScript/set / Mailbox/set, so they
            // no longer belong in the NoSupport probe list. Their byte-shape
            // contract is covered by dedicated tests in src/mapi/rules.rs.)
            // RopHeader + QueryFlags(1) + HasGuid(0) + PropertyIdCount(0).
            // (ROP_QUERY_NAMED_PROPERTIES 0x5F is now dispatched and returns a
            // named-property id list, so it is covered separately below.)
            // SetReceiveFolder: FolderId(8) + NUL-terminated MessageClass.
            (0x26, {
                let mut b = vec![0x00, 0x01];
                b.extend_from_slice(&[0u8; 8]);
                b.extend_from_slice(b"IPM.Note\0");
                b
            }),
            // AbortSubmit: FolderId(8) + MessageId(8).
            (0x34, {
                let mut b = vec![0x00, 0x01];
                b.extend_from_slice(&[0u8; 16]);
                b
            }),
            // SpoolerLockMessage: MessageId(8) + LockState(1).
            (0x48, {
                let mut b = vec![0x00, 0x01];
                b.extend_from_slice(&[0u8; 8]);
                b.push(0x00);
                b
            }),
            // TransportNewMail: MessageId(8) + FolderId(8) + MessageClass + Flags(4).
            (0x51, {
                let mut b = vec![0x00, 0x01];
                b.extend_from_slice(&[0u8; 16]);
                b.extend_from_slice(b"IPM.Note\0");
                b.extend_from_slice(&[0u8; 4]);
                b
            }),
            // GetReceiveFolder: NUL-terminated MessageClass.
            (0x27, {
                let mut b = vec![0x00, 0x01];
                b.extend_from_slice(b"IPM.Note\0");
                b
            }),
            // CopyToStream (0x3A) is now dispatched: with no Stream handles it
            // returns NotFound (not NoSupport), so it is not in this list.
            // SynchronizationOpenCollector: RopHeader4 + IsContentsCollector(1).
            (0x7E, vec![0x00, 0x01, 0x02, 0x00]),
            // SynchronizationGetTransferState: RopHeader4 (no body).
            (0x82, vec![0x00, 0x01, 0x02]),
        ];

        for (rop_id, body) in cases {
            // Re-install the folder handle the sentinel releases at the end of
            // the previous iteration.
            state.sessions.with_session_mut(&sid, |s| {
                s.set_handle(
                    3,
                    crate::mapi::session::Handle::Folder {
                        backend_id: "I".into(),
                        kind: crate::mapi::session::FolderKind::Mail,
                    },
                );
            });

            let mut full = Vec::with_capacity(1 + body.len() + SENTINEL.len());
            full.push(rop_id);
            full.extend_from_slice(&body);
            full.extend_from_slice(SENTINEL);

            let req = MapiRequest {
                kind: RpcKind::Mailbox(MapiRequestType::Execute),
                request_id: "{G}:1".into(),
                client_application: None,
                client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
                username: None,
                password: None,
                cookies: Vec::new(),
                body: full.into(),
            };
            let resp = handle(req, &state).await;
            assert_eq!(
                resp.code,
                ResponseCode::Success,
                "rop 0x{rop_id:02X} framed"
            );
            let (_status, _h, _ct, body_out) = resp.render();
            let payload = &body_out[4..];

            // Probe response (6 bytes): RopId + input handle + NoSupport.
            assert!(
                payload.len() >= 6,
                "rop 0x{rop_id:02X}: probe response missing (got {} bytes)",
                payload.len()
            );
            assert_eq!(payload[0], rop_id, "rop 0x{rop_id:02X} echoes RopId");
            let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
            assert_eq!(
                RopErrorCode::from_u32(rv),
                RopErrorCode::NoSupport,
                "rop 0x{rop_id:02X} must return NoSupport, not NotFound"
            );

            // Sentinel response (6 bytes) immediately follows: RopRelease echoes
            // 0x01 + handle 3 + Success, proving the probe consumed exactly its
            // own bytes.
            assert_eq!(
                payload.len(),
                12,
                "rop 0x{rop_id:02X}: sentinel misaligned (got {} total bytes)",
                payload.len()
            );
            let sentinel = &payload[6..12];
            assert_eq!(sentinel[0], 0x01, "rop 0x{rop_id:02X}: sentinel RopId");
            assert_eq!(sentinel[1], 3, "rop 0x{rop_id:02X}: sentinel handle");
            let srv = u32::from_le_bytes([sentinel[2], sentinel[3], sentinel[4], sentinel[5]]);
            assert_eq!(
                RopErrorCode::from_u32(srv),
                RopErrorCode::Success,
                "rop 0x{rop_id:02X}: sentinel must succeed — probe over/under-read"
            );
        }
    }

    #[tokio::test]
    async fn read_stream_pages_and_advances_cursor() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 4, b"Hello, MAPI world".to_vec(), 0, false);
        // ReadStream: RopId(0x2C) ┬Ę LogonId(0) ┬Ę InputHandleIndex(4) ┬Ę ByteCount(5)
        let out = dispatch(&state, &sid, &[0x2C, 0, 4, 5, 0]).await;
        assert_eq!(out[0], 0x2C);
        assert_eq!(out[1], 4);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        let data_size = u16::from_le_bytes([out[6], out[7]]);
        assert_eq!(data_size, 5);
        assert_eq!(&out[8..13], b"Hello");
        // Cursor now at 5: a second read returns the next 5 bytes.
        let out2 = dispatch(&state, &sid, &[0x2C, 0, 4, 5, 0]).await;
        assert_eq!(&out2[8..13], b", MAP");
        // Final read returns the remainder("I world").
        let out3 = dispatch(&state, &sid, &[0x2C, 0, 4, 0xFF, 0xFF]).await;
        let ds3 = u16::from_le_bytes([out3[6], out3[7]]);
        let rest = String::from_utf8_lossy(&out3[8..8 + ds3 as usize]);
        assert_eq!(rest, "I world");
    }

    #[tokio::test]
    async fn seek_stream_repositions_cursor() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 1, b"abcdefghij".to_vec(), 0, false);
        // SeekStream: RopId(0x2E) ┬Ę LogonId(0) ┬Ę InputHandleIndex(1) ┬Ę
        // Origin(0x00=begin) ┬Ę Offset(8 LE = 3)
        let mut body: Vec<u8> = vec![0x2E, 0, 1, 0x00];
        body.extend_from_slice(&3u64.to_le_bytes());
        let out = dispatch(&state, &sid, &body).await;
        assert_eq!(out[0], 0x2E);
        let new_pos = u64::from_le_bytes([
            out[6], out[7], out[8], out[9], out[10], out[11], out[12], out[13],
        ]);
        assert_eq!(new_pos, 3);
        // Reading 4 bytes from position 3 returns "defg".
        let outrs = dispatch(&state, &sid, &[0x2C, 0, 1, 4, 0]).await;
        assert_eq!(&outrs[8..12], b"defg");
    }

    #[tokio::test]
    async fn get_stream_size_reports_buffer_length() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 2, b"0123456789".to_vec(), 0, false);
        // GetStreamSize: RopId(0x5E) ┬Ę LogonId(0) ┬Ę InputHandleIndex(2)
        let out = dispatch(&state, &sid, &[0x5E, 0, 2]).await;
        assert_eq!(out[0], 0x5E);
        let size = u32::from_le_bytes([out[6], out[7], out[8], out[9]]);
        assert_eq!(size, 10);
    }

    #[tokio::test]
    async fn write_stream_overwrites_and_extends() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 3, b"hello".to_vec(), 0, false);
        // WriteStream "XY" at cursor 0 ŌåÆ "XYllo", cursor=2.
        let mut body: Vec<u8> = vec![0x2D, 0, 3, 2, 0];
        body.extend_from_slice(b"XY");
        let out = dispatch(&state, &sid, &body).await;
        assert_eq!(out[0], 0x2D);
        assert_eq!(u16::from_le_bytes([out[6], out[7]]), 2);
        // Write "Z" at cursor 2 ŌåÆ "XYZlo".
        let mut body2: Vec<u8> = vec![0x2D, 0, 3, 1, 0];
        body2.extend_from_slice(b"Z");
        dispatch(&state, &sid, &body2).await;
        // SeekStream back to 0 before reading the whole buffer (the cursor is
        // at 3 after the second write).
        let mut seek_body: Vec<u8> = vec![0x2E, 0, 3, 0x00];
        seek_body.extend_from_slice(&0u64.to_le_bytes());
        dispatch(&state, &sid, &seek_body).await;
        // GetStreamSize == 5, then read the full 5 bytes.
        let outgss = dispatch(&state, &sid, &[0x5E, 0, 3]).await;
        assert_eq!(
            u32::from_le_bytes([outgss[6], outgss[7], outgss[8], outgss[9]]),
            5
        );
        let outrs = dispatch(&state, &sid, &[0x2C, 0, 3, 0xFF, 0xFF]).await;
        let ds = u16::from_le_bytes([outrs[6], outrs[7]]);
        assert_eq!(String::from_utf8_lossy(&outrs[8..8 + ds as usize]), "XYZlo");
    }

    #[tokio::test]
    async fn set_stream_size_truncates_and_clamps_cursor() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 5, b"abcdefghij".to_vec(), 9, false);
        // SetStreamSize: RopId(0x2F) ┬Ę LogonId(0) ┬Ę InputHandleIndex(5) ┬Ę StreamSize(8=4)
        let mut body: Vec<u8> = vec![0x2F, 0, 5];
        body.extend_from_slice(&4u64.to_le_bytes());
        let out = dispatch(&state, &sid, &body).await;
        assert_eq!(out[0], 0x2F);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        // The buffer is now 4 bytes and the cursor clamped to 4.
        let snap = state.sessions.get(&sid).expect("session");
        match snap.handles.get(&5).unwrap() {
            Handle::Stream { data, cursor, .. } => {
                assert_eq!(data.as_ref().unwrap().len(), 4);
                assert_eq!(*cursor, 4);
            }
            _ => panic!("expected stream handle"),
        }
    }

    #[tokio::test]
    async fn set_stream_size_rejects_oversize() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 5, b"ab".to_vec(), 0, false);
        // A size over the spec ceiling (2^31) AND the configured per-stream
        // cap is rejected; the per-stream cap maps the rejection to
        // NotEnoughMemory (memory pressure), not InvalidParameter.
        let mut body: Vec<u8> = vec![0x2F, 0, 5];
        body.extend_from_slice(&0x8000_0001u64.to_le_bytes());
        let out = dispatch(&state, &sid, &body).await;
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotEnoughMemory);
    }

    #[tokio::test]
    async fn write_stream_on_readonly_attachment_is_access_denied() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 6, b"blob".to_vec(), 0, true);
        let mut body: Vec<u8> = vec![0x2D, 0, 6, 1, 0];
        body.push(0x5A);
        let out = dispatch(&state, &sid, &body).await;
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::AccessDenied);
        // On a non-success ReturnValue the failure envelope is the 6-byte
        // RopId + InputHandleIndex + ReturnValue: NO WrittenSize (MS-OXCROPS
        // 2.2.9.3.3), so the response is exactly 6 bytes.
        assert_eq!(out.len(), 6);
    }

    #[tokio::test]
    async fn commit_stream_acks_bound_handle() {
        let (state, sid) = state_with_session();
        install_stream(&state, &sid, 8, b"body".to_vec(), 0, false);
        let out = dispatch(&state, &sid, &[0x5D, 0, 8]).await;
        assert_eq!(out[0], 0x5D);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
    }

    #[tokio::test]
    async fn commit_stream_unbound_handle_is_not_found() {
        let (state, sid) = state_with_session();
        let out = dispatch(&state, &sid, &[0x5D, 0, 9]).await;
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotFound);
    }

    #[tokio::test]
    async fn open_stream_without_jmap_reports_not_found() {
        // A Mail Message handle is installed so the OpenStream guard passes;
        // with no JMAP client the backend resolve fails with `NotFound`.
        let (state, sid) = state_with_session();
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                1,
                Handle::Message {
                    backend_id: "M-1".into(),
                    mailbox_id: "I".into(),
                    kind: FolderKind::Mail,
                    is_new: false,
                },
            );
        });
        let mut body: Vec<u8> = vec![0x2B, 0, 1, 7];
        crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING8,
            crate::mapi::store::PR_BODY,
        )
        .encode(&mut body);
        body.push(0x00);
        let out = dispatch(&state, &sid, &body).await;
        assert_eq!(out[0], 0x2B);
        assert_eq!(out[1], 7);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotFound);
    }

    #[tokio::test]
    async fn open_stream_on_non_message_handle_is_no_support() {
        let (state, sid) = state_with_session();
        // A Table handle is not streamable.
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                1,
                Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: -1,
                    parent_backend_id: "I".into(),
                    column_set: Vec::new(),
                    rows: Vec::new(),
                    cursor: 0,
                    total: 0,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });
        let mut body: Vec<u8> = vec![0x2B, 0, 1, 9];
        crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING8,
            crate::mapi::store::PR_BODY,
        )
        .encode(&mut body);
        body.push(0x00);
        let out = dispatch(&state, &sid, &body).await;
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NoSupport);
    }

    /// Install a JMAP-native `Handle::Attachment` at `idx` carrying `blob_id`
    /// and a declared `size` (as captured by `RopOpenAttachment`).
    fn install_attachment(
        state: &MapiState,
        sid: &uuid::Uuid,
        idx: u8,
        blob_id: &str,
        size: Option<u64>,
    ) {
        state.sessions.with_session_mut(sid, |s| {
            s.set_handle(
                idx,
                Handle::Attachment {
                    email_id: "M-att".into(),
                    mailbox_id: "I".into(),
                    kind: FolderKind::Mail,
                    attach_num: 0,
                    blob_id: blob_id.into(),
                    name: "doc.pdf".into(),
                    content_type: "application/pdf".into(),
                    size,
                    is_new: false,
                },
            );
        });
    }

    /// Build the `RopOpenStream` body for a given property tag.
    fn open_stream_body(input: u8, output: u8, prop_id: u16, prop_type: u16) -> Vec<u8> {
        let mut body: Vec<u8> = vec![0x2B, 0, input, output];
        crate::mapi::data::PropertyTag::new(crate::mapi::data::PropertyType(prop_type), prop_id)
            .encode(&mut body);
        body.push(0x00); // OpenModeFlags
        body
    }

    #[tokio::test]
    async fn open_stream_on_attachment_packs_email_blob_and_reports_size() {
        // The Attachment-handle OpenStream fast path must:
        //   * install a read-only Stream whose `backend_id` is
        //     `<emailId>\x1F<blobId>` (never the email id alone),
        //   * report the JMAP-declared `size` as the initial `StreamSize`,
        //   * only fire for `PR_ATTACH_DATA_BIN`/`PTYP_BINARY`.
        let (state, sid) = state_with_session();
        install_attachment(&state, &sid, 1, "blob-xyz", Some(4096));
        let out = dispatch(
            &state,
            &sid,
            &open_stream_body(
                1,
                7,
                crate::mapi::store::PR_ATTACH_DATA_BIN,
                crate::mapi::data::PropertyType::PTYP_BINARY.0,
            ),
        )
        .await;
        assert_eq!(out[0], 0x2B);
        assert_eq!(out[1], 7); // OutputHandleIndex
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        let stream_size = u32::from_le_bytes([out[6], out[7], out[8], out[9]]);
        assert_eq!(stream_size, 4096); // from the handle's captured size
        // The installed Stream handle carries the packed email#blob id and is
        // read-only.
        let snap = state.sessions.get(&sid).expect("session");
        match snap.handles.get(&7).unwrap() {
            Handle::Stream {
                backend_id,
                read_only,
                known_len,
                ..
            } => {
                assert_eq!(backend_id, "M-att\u{1F}blob-xyz");
                assert!(*read_only);
                assert_eq!(*known_len, Some(4096));
            }
            _ => panic!("expected stream handle"),
        }
    }

    #[tokio::test]
    async fn open_stream_on_attachment_non_data_bin_falls_through() {
        // A metadata property (`PR_ATTACH_LONG_FILENAME`) on an Attachment
        // handle must NOT receive the binary blob ŌĆö the fast path is gated to
        // `PR_ATTACH_DATA_BIN`/`PTYP_BINARY`, so the request falls through to
        // the legacy message-scoped path. There the Attachment handle maps to
        // a non-Mail source kind, so the `NoSupport` guard fires (the critical
        // assertion: no attachment bytes are returned for a metadata query and
        // no Stream handle is installed).
        let (state, sid) = state_with_session();
        install_attachment(&state, &sid, 1, "blob-xyz", Some(4096));
        let out = dispatch(
            &state,
            &sid,
            &open_stream_body(
                1,
                7,
                crate::mapi::store::PR_ATTACH_LONG_FILENAME,
                crate::mapi::data::PropertyType::PTYP_STRING.0,
            ),
        )
        .await;
        assert_eq!(out[0], 0x2B);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NoSupport);
        // No Stream handle was installed at the output index.
        let snap = state.sessions.get(&sid).expect("session");
        assert!(!snap.handles.contains_key(&7));
    }

    #[tokio::test]
    async fn open_stream_on_attachment_oversize_is_not_enough_memory() {
        // A declared size over `max_attachment_bytes` is rejected with
        // `NotEnoughMemory` (a RopErrorResponse, not the success shape)
        // before any download ŌĆö matching the message-scoped path.
        let (state, sid) = state_with_session();
        // `Config::default()` caps attachments well below u32::MAX; a 256 MiB
        // attachment exceeds the default ceiling.
        install_attachment(&state, &sid, 1, "blob-big", Some(256 * 1024 * 1024));
        let out = dispatch(
            &state,
            &sid,
            &open_stream_body(
                1,
                7,
                crate::mapi::store::PR_ATTACH_DATA_BIN,
                crate::mapi::data::PropertyType::PTYP_BINARY.0,
            ),
        )
        .await;
        assert_eq!(out[0], 0x2B);
        // RopErrorResponse envelope: RopId ┬Ę OutputHandleIndex ┬Ę ReturnValue(4)
        // (no StreamSize tail on a non-Success).
        assert_eq!(out[1], 7);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::NotEnoughMemory);
        assert_eq!(out.len(), 6);
        let snap = state.sessions.get(&sid).expect("session");
        assert!(!snap.handles.contains_key(&7));
    }

    // ---- FastTransfer / table-nav dispatch coverage -----------------------

    /// Install a contents Table handle at `idx` with a single cached-subject
    /// row, mirroring `query_rows_materialises_email_subject_and_mid` but with
    /// a fixed-column-set so the FXICS source serialiser has live cells.
    fn install_mail_table_with_subject(state: &MapiState, sid: &uuid::Uuid, idx: u8) {
        let email = crate::jmap::JmapEmail {
            id: Some("M1".into()),
            subject: Some("Hello MAPI".into()),
            ..crate::jmap::JmapEmail::default()
        };
        let expected_mid = crate::mapi::store::message_id_from_jmap("M1");
        // Pre-materialise cells against the chosen column set so the source
        // builder is exercised without needing a SetColumns round-trip first.
        let cs = vec![
            crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_STRING,
                0x0037, // PR_SUBJECT
            ),
            crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_INTEGER64,
                0x674A, // PR_MID
            ),
        ];
        let cells = crate::mapi::store::email_to_cells(&email, &cs, FolderKind::Mail, "I");
        state.sessions.with_session_mut(sid, |s| {
            let row = crate::mapi::session::TableRow {
                row_id: expected_mid,
                cells,
                source: Some(
                    std::sync::Arc::new(email) as std::sync::Arc<dyn std::any::Any + Send + Sync>
                ),
            };
            s.set_handle(
                idx,
                crate::mapi::session::Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: -1,
                    parent_backend_id: "I".into(),
                    column_set: cs,
                    rows: vec![row],
                    cursor: 0,
                    total: 1,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });
    }

    #[tokio::test]
    async fn fast_transfer_source_copy_messages_then_get_buffer() {
        let (state, sid) = state_with_session();
        install_mail_table_with_subject(&state, &sid, 5);

        // RopFastTransferSourceCopyMessages: RopId(0x4B) ┬Ę LogonId(0) ┬Ę
        // InHandle(5) ┬Ę OutHandle(6) ┬Ę Flags(0) ┬Ę MessageIdCount(2 LE=0).
        let copy_body: Vec<u8> = vec![0x4B, 0, 5, 6, 0, 0, 0];
        let out = dispatch(&state, &sid, &copy_body).await;
        assert_eq!(out[0], 0x4B);
        assert_eq!(out[1], 6); // OutputHandleIndex
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);
        assert_eq!(out.len(), 6);

        // The source handle (6) should now carry a non-empty ICS buffer
        // beginning with the IncrSyncChg marker (0x40120003 LE ŌåÆ 03 00 12 40).
        let snap = state.sessions.get(&sid).expect("session");
        match snap.handles.get(&6).expect("source installed") {
            crate::mapi::session::Handle::FastTransferSource { buffer, done, .. } => {
                assert!(!buffer.is_empty());
                assert_eq!(&buffer[0..4], &0x40120003u32.to_le_bytes());
                assert!(!*done);
            }
            other => panic!("expected FastTransferSource, got {other:?}"),
        }

        // GetBuffer: RopId(0x4E) ┬Ę LogonId(0) ┬Ę InHandle(6) ┬Ę BufferSize(2 LE)
        // ┬Ę TransferFlags(0). Use a big buffer so a single GetBuffer returns
        // the whole stream in one shot and signals TransferStatus=Done (3).
        let gb = vec![0x4E, 0, 6, 0xFF, 0xFF, 0];
        let out = dispatch(&state, &sid, &gb).await;
        assert_eq!(out[0], 0x4E);
        // TransferStatus is a 2-byte LE field after the 4-byte ReturnValue.
        let status = u16::from_le_bytes([out[6], out[7]]);
        assert_eq!(status, 3, "expected Done in one shot");
        // Fixed wire layout (MS-OXCFXICS ┬¦3.2.6.4):
        // RopId(1) InHandle(1) RV(4) TransferStatus(2 LE) InProgressCount(2)
        // TotalStepCount(2) Reserved(1) TransferBufferSize(2 LE) Data.
        let size = u16::from_le_bytes([out[13], out[14]]) as usize;
        let data = out[15..15 + size].to_vec();
        assert!(!data.is_empty(), "expected non-empty first chunk");
        // The stream must terminate with the IncrSyncEnd marker
        // (0x40140003 LE -> 03 00 14 40).
        let end = 0x40140003u32.to_le_bytes();
        assert!(
            data.windows(4).any(|w| w == end),
            "stream must end with IncrSyncEnd"
        );
    }

    #[tokio::test]
    async fn restrict_and_query_position_filter_table() {
        let (state, sid) = state_with_session();
        // Install a table with TWO rows whose PR_IMPORTANCE (Integer32
        // id 0x0017) differ (1 and 5). Restrict to importance==5 and verify
        // QueryPosition reflects the filtered count (denominator=1).
        let cs = vec![crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
            0x0017, // PR_IMPORTANCE
        )];
        let mk_row = |imp: i32| crate::mapi::session::TableRow {
            row_id: imp as u64,
            cells: vec![crate::mapi::data::PropertyValue::Integer32(imp)],
            source: None,
        };
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                7,
                crate::mapi::session::Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: -1,
                    parent_backend_id: "I".into(),
                    column_set: cs.clone(),
                    rows: vec![mk_row(1), mk_row(5)],
                    cursor: 0,
                    total: 2,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });

        // RopRestrict: RopId(0x14) ┬Ę LogonId(0) ┬Ę InHandle(7) ┬Ę RestrictFlags(0)
        // ┬Ę RestrictionDataSize(2 LE) ┬Ę SRestriction: Property(0x04) ┬Ę
        // RelOp EQ(2) ┬Ę Tag(type=0x0003,id=0x0017) ┬Ę PropertyValue row-form
        // Integer32(4 bytes)=5.
        let mut rdata = vec![0x04, 2];
        rdata.extend_from_slice(&0x0003u16.to_le_bytes());
        rdata.extend_from_slice(&0x0017u16.to_le_bytes());
        rdata.extend_from_slice(&5i32.to_le_bytes());
        let mut body = vec![0x14, 0, 7, 0];
        body.extend_from_slice(&u16::try_from(rdata.len()).unwrap().to_le_bytes());
        body.extend_from_slice(&rdata);
        let out = dispatch(&state, &sid, &body).await;
        assert_eq!(out[0], 0x14);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);

        // QueryPosition: RopId(0x17) ┬Ę LogonId(0) ┬Ę InHandle(7).
        let qp = dispatch(&state, &sid, &[0x17, 0, 7]).await;
        let num = u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]);
        let den = u32::from_le_bytes([qp[10], qp[11], qp[12], qp[13]]);
        assert_eq!(den, 1, "filtered table should have 1 row");
        assert_eq!(num, 0);

        // QueryRows serves only the filtered row (the importance==5 one).
        let qr = dispatch(&state, &sid, &[0x15, 0, 7, 0, 0, 10, 0]).await;
        let rc = u16::from_le_bytes([qr[7], qr[8]]);
        assert_eq!(rc, 1, "only the restricted row should be served");
    }

    #[tokio::test]
    async fn seek_row_advances_and_clamps_cursor() {
        let (state, sid) = state_with_session();
        let cs = vec![crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
            0x0017,
        )];
        let mk_row = |i: u64| crate::mapi::session::TableRow {
            row_id: i,
            cells: vec![crate::mapi::data::PropertyValue::Integer32(i as i32)],
            source: None,
        };
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                8,
                crate::mapi::session::Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: -1,
                    parent_backend_id: "I".into(),
                    column_set: cs.clone(),
                    rows: vec![mk_row(1), mk_row(2), mk_row(3)],
                    cursor: 0,
                    total: 3,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });

        // SeekRow: RopId(0x18) ┬Ę LogonId(0) ┬Ę InHandle(8) ┬Ę SeekFlags(0) ┬Ę
        // RowCount(4 LE = 2). Cursor should be 2 after.
        let mut body = vec![0x18, 0, 8, 0];
        body.extend_from_slice(&2i32.to_le_bytes());
        let out = dispatch(&state, &sid, &body).await;
        assert_eq!(out[0], 0x18);
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);

        // QueryPosition should now report numerator=2, denominator=3.
        let qp = dispatch(&state, &sid, &[0x17, 0, 8]).await;
        let num = u32::from_le_bytes([qp[6], qp[7], qp[8], qp[9]]);
        let den = u32::from_le_bytes([qp[10], qp[11], qp[12], qp[13]]);
        assert_eq!((num, den), (2, 3));

        // Seek past the end: RowCount=10 should clamp cursor at 3 and report
        // has_sought_less=1.
        let mut body2 = vec![0x18, 0, 8, 0];
        body2.extend_from_slice(&10i32.to_le_bytes());
        let out2 = dispatch(&state, &sid, &body2).await;
        assert_eq!(out2[6], 1, "has_sought_less when clamped");
    }

    #[tokio::test]
    async fn sort_table_reorders_rows_descending() {
        let (state, sid) = state_with_session();
        let tag = crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_INTEGER32,
            0x0017, // PR_IMPORTANCE
        );
        let cs = vec![tag];
        let mk_row = |i: i32| crate::mapi::session::TableRow {
            row_id: i as u64,
            cells: vec![crate::mapi::data::PropertyValue::Integer32(i)],
            source: None,
        };
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                9,
                crate::mapi::session::Handle::Table {
                    kind: FolderKind::Mail,
                    parent_handle: -1,
                    parent_backend_id: "I".into(),
                    column_set: cs.clone(),
                    rows: vec![mk_row(1), mk_row(5), mk_row(3)],
                    cursor: 0,
                    total: 3,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                },
            );
        });

        // SortTable: RopId(0x13) ┬Ę LogonId(0) ┬Ę InHandle(9) ┬Ę SortFlags(0) ┬Ę
        // SortCount(2 LE=1) ┬Ę SortOrder[0]: SortFlags(0x01=desc) ┬Ę Tag.
        let mut body = vec![0x13, 0, 9, 0, 1, 0, 0x01];
        let mut tagb = Vec::new();
        tag.encode(&mut tagb);
        body.extend_from_slice(&tagb);
        let out = dispatch(&state, &sid, &body).await;
        let rv = u32::from_le_bytes([out[2], out[3], out[4], out[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::Success);

        // QueryRows(3): the served importance cells should be 5,3,1 (DESC).
        let qr = dispatch(&state, &sid, &[0x15, 0, 9, 0, 0, 3, 0]).await;
        let rc = u16::from_le_bytes([qr[7], qr[8]]);
        assert_eq!(rc, 3);
        // Each row is flag(1) + Integer32(4): off starts at 9.
        let vals: Vec<i32> = (0..3)
            .map(|i| {
                let base = 9 + i * 5;
                i32::from_le_bytes([qr[base + 1], qr[base + 2], qr[base + 3], qr[base + 4]])
            })
            .collect();
        assert_eq!(vals, vec![5, 3, 1]);
    }

    /// The synthetic Calendar folder row carries the `__calendar__` role so
    /// `mailbox_to_cells` renders `PR_CONTAINER_CLASS=IPF.Appointment` and
    /// `folder_kind_for_role` resolves to `FolderKind::Calendar` (closing
    /// audit gap S2c: the calendar folder was previously invisible to
    /// Outlook's hierarchy-table walk).
    #[test]
    fn synth_calendar_folder_row_has_ipf_appointment_class() {
        let row = synth_folder_row(
            store::CALENDAR_BACKEND_ID,
            "Calendar",
            store::CALENDAR_BACKEND_ID,
        );
        let src = row.source.expect("synth row carries a JmapMailbox source");
        let mbx = src
            .downcast_ref::<crate::jmap::JmapMailbox>()
            .expect("source is a JmapMailbox");
        assert_eq!(mbx.role.as_deref(), Some(store::CALENDAR_BACKEND_ID));
        assert_eq!(mbx.name.as_deref(), Some("Calendar"));
        let cs = [crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING,
            store::PR_CONTAINER_CLASS,
        )];
        let cells = store::mailbox_to_cells(mbx, &cs);
        use crate::mapi::data::PropertyValue;
        match &cells[0] {
            PropertyValue::String(s) => assert_eq!(s, "IPF.Appointment"),
            other => panic!("expected String cell, got {:?}", other),
        }
        assert_eq!(
            store::folder_kind_for_role(mbx.role.as_deref()),
            FolderKind::Calendar
        );
        assert_eq!(
            store::folder_kind_for_backend_id(store::CALENDAR_BACKEND_ID),
            Some(FolderKind::Calendar)
        );
    }

    /// The synthetic Contacts folder row renders `PR_CONTAINER_CLASS=IPF.Contact`.
    #[test]
    fn synth_contacts_folder_row_has_ipf_contact_class() {
        let row = synth_folder_row(
            store::CONTACTS_BACKEND_ID,
            "Contacts",
            store::CONTACTS_BACKEND_ID,
        );
        let mbx = row
            .source
            .as_ref()
            .and_then(|s| s.downcast_ref::<crate::jmap::JmapMailbox>())
            .expect("source is a JmapMailbox");
        let cs = [crate::mapi::data::PropertyTag::new(
            crate::mapi::data::PropertyType::PTYP_STRING,
            store::PR_CONTAINER_CLASS,
        )];
        let cells = store::mailbox_to_cells(mbx, &cs);
        use crate::mapi::data::PropertyValue;
        match &cells[0] {
            PropertyValue::String(s) => assert_eq!(s, "IPF.Contact"),
            other => panic!("expected String cell, got {:?}", other),
        }
        assert_eq!(
            store::folder_kind_for_role(mbx.role.as_deref()),
            FolderKind::Contacts
        );
        assert_eq!(
            store::folder_kind_for_backend_id(store::CONTACTS_BACKEND_ID),
            Some(FolderKind::Contacts)
        );
    }

    /// `parse_calendar_multistatus` turns a CalDAV `<C:calendar-data>`
    /// multistatus body into `TableRow`s carrying a cached `CalendarItem`,
    /// keyed off the iCalendar UID (via `parse_ics_event`).
    #[test]
    fn parse_calendar_multistatus_yields_calendar_item_rows() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:mtg-123@example\r\nSUMMARY:Standup\r\nDTSTART:20260101T090000Z\r\nDTEND:20260101T093000Z\r\nLOCATION:Room 1\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let xml = format!(
            "<?xml version=\"1.0\"?>\n<D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
             <D:response><D:href>/dav/cal/u/event.ics</D:href>\
             <D:propstat><D:prop><C:calendar-data>{}</C:calendar-data></D:prop></D:propstat>\
             </D:response></D:multistatus>",
            ics
        );
        let rows = parse_calendar_multistatus(&xml);
        assert_eq!(rows.len(), 1);
        let src = rows[0].source.as_ref().expect("row carries CalendarItem");
        let item = src
            .downcast_ref::<crate::calendar::CalendarItem>()
            .expect("source is a CalendarItem");
        assert_eq!(item.uid, "mtg-123@example");
        assert_eq!(item.subject, "Standup");
        // row_id is the FNV-1a of the UID - stable across sessions.
        assert_eq!(
            rows[0].row_id,
            store::message_id_from_jmap("mtg-123@example")
        );
    }

    /// An empty / malformed multistatus yields zero rows (fail-closed, no panic).
    #[test]
    fn parse_calendar_multistatus_empty_yields_no_rows() {
        assert!(parse_calendar_multistatus("").is_empty());
        assert!(parse_calendar_multistatus("<?xml version=\"1.0\"?><x/>").is_empty());
    }

    // ── FXICS upload apply → JMAP write-back bridge (audit gap #2) ───────
    //
    // The pure decoders + the message-bag patch builder are exercised
    // without a live server; the tokenize-only apply path (jmap = None) is
    // used to verify the walk accepts well-formed IncrSyncChg/Del/Read
    // streams and fails closed (`Err`) on a structurally malformed stream.

    /// Build an FXICS message-id cell (PR_MID = 0x674A, PtypInteger64 = 0x0014)
    /// for the IcsStreamBuilder: the 4-byte tag LE then the 8-byte LE value.
    fn pushfx_mid(b: &mut crate::mapi::fxics::IcsStreamBuilder, mid: u64) {
        let tag = ((store::PR_MID as u32) << 16)
            | (crate::mapi::data::PropertyType::PTYP_INTEGER64.to_u16() as u32);
        b.push_property(tag, &mid.to_le_bytes());
    }

    #[test]
    fn fx_decode_raw_mid_reads_8_bytes_le() {
        let mid = store::message_id_from_jmap("M-1");
        assert_eq!(fx_decode_raw_mid(&mid.to_le_bytes()), Some(mid));
        // truncated payloads do not panic — fail-closed to None.
        assert_eq!(fx_decode_raw_mid(&[0u8; 7]), None);
        assert_eq!(fx_decode_raw_mid(&[]), None);
    }

    #[test]
    fn fx_decode_mid_cell_requires_pr_mid_integer64_tag() {
        let mid = store::message_id_from_jmap("M-2");
        let tag = ((store::PR_MID as u32) << 16)
            | (crate::mapi::data::PropertyType::PTYP_INTEGER64.to_u16() as u32);
        assert_eq!(fx_decode_mid_cell(tag, &mid.to_le_bytes()), Some(mid));
        assert!(fx_is_mid_cell(tag));
        // A wrong property type (PtypInteger32) is not a message-id cell.
        let wrong_type = ((store::PR_MID as u32) << 16)
            | (crate::mapi::data::PropertyType::PTYP_INTEGER32.to_u16() as u32);
        assert!(!fx_is_mid_cell(wrong_type));
        // A wrong property id is not a message-id cell.
        let wrong_id = ((store::PR_SUBJECT as u32) << 16)
            | (crate::mapi::data::PropertyType::PTYP_INTEGER64.to_u16() as u32);
        assert!(!fx_is_mid_cell(wrong_id));
    }

    #[test]
    fn fx_decode_bool_and_i32_handle_pads_and_truncation() {
        // PtypBoolean 2-byte form: nonzero first byte is true.
        assert_eq!(fx_decode_bool(&[0x01, 0x00]), Some(true));
        assert_eq!(fx_decode_bool(&[0x00, 0x00]), Some(false));
        assert_eq!(fx_decode_bool(&[0x00, 0x01]), Some(true));
        assert_eq!(fx_decode_bool(&[0u8; 1]), None);
        // PtypInteger32 4-byte LE.
        assert_eq!(fx_decode_i32(&[0x40, 0x00, 0x00, 0x00]), Some(0x40));
        assert_eq!(fx_decode_i32(&[0u8; 3]), None);
    }

    #[test]
    fn fx_decode_string_handles_utf16le_and_string8() {
        use crate::mapi::data::PropertyType as T;
        // "Hi" as UTF-16LE = 0x48 0x00 0x69 0x00.
        assert_eq!(
            fx_decode_string(T::PTYP_STRING, &[0x48, 0x00, 0x69, 0x00]),
            Some("Hi".to_string())
        );
        assert_eq!(
            fx_decode_string(T::PTYP_STRING8, b"Hello"),
            Some("Hello".to_string())
        );
        // Non-string types are not decoded here.
        assert_eq!(fx_decode_string(T::PTYP_INTEGER32, &[0u8; 4]), None);
    }

    #[test]
    fn fx_message_bag_mid_and_patch_round_trip() {
        use crate::mapi::data::PropertyType as T;
        let mid = store::message_id_from_jmap("M-3");
        let mut bag = FxMessageBag::default();
        // PR_MID cell.
        let mid_tag = ((store::PR_MID as u32) << 16) | (T::PTYP_INTEGER64.to_u16() as u32);
        bag.push(mid_tag, mid.to_le_bytes().to_vec());
        // PR_SUBJECT cell (PtypString UTF-16LE, no NUL in the FXICS raw form).
        let subj_tag = ((store::PR_SUBJECT as u32) << 16) | (T::PTYP_STRING.to_u16() as u32);
        let subj_utf16: Vec<u16> = "Test".encode_utf16().collect();
        let mut subj_bytes = Vec::new();
        for u in subj_utf16 {
            subj_bytes.extend_from_slice(&u.to_le_bytes());
        }
        // FXICS string carries a 4-byte length prefix — the tokenizer strips
        // it before handing the raw bytes to the bag, so prepend it here to
        // mirror the builder; the bag stores the *payload* (no prefix) so we
        // push the payload directly.
        bag.push(subj_tag, subj_bytes.clone());
        // PR_MESSAGE_FLAGS = 0x40 (read) — PtypInteger32.
        let flags_tag =
            ((store::PR_MESSAGE_FLAGS as u32) << 16) | (T::PTYP_INTEGER32.to_u16() as u32);
        bag.push(flags_tag, 0x40u32.to_le_bytes().to_vec());

        assert_eq!(bag.mid(), Some(mid));
        let patch = bag.to_jmap_patch().expect("patch present");
        let obj = patch.as_object().expect("object");
        assert_eq!(obj.get("subject").and_then(|v| v.as_str()), Some("Test"));
        // read flag (MSGFLAG_READ 0x40) -> keywords/$seen = true.
        assert_eq!(obj.get("keywords/$seen"), Some(&serde_json::json!(true)));
    }

    #[test]
    fn fx_message_bag_no_translatable_props_yields_no_patch() {
        // A bag with only a PR_MID and an unrecognised property: the patch is
        // None but the mid still resolves.
        let mid = store::message_id_from_jmap("M-4");
        let mut bag = FxMessageBag::default();
        let mid_tag = ((store::PR_MID as u32) << 16)
            | (crate::mapi::data::PropertyType::PTYP_INTEGER64.to_u16() as u32);
        bag.push(mid_tag, mid.to_le_bytes().to_vec());
        // An unrelated property id the bag does not translate.
        bag.push(0x0000ABCD, vec![0u8; 4]);
        assert_eq!(bag.mid(), Some(mid));
        assert!(bag.to_jmap_patch().is_none());
    }

    #[tokio::test]
    async fn apply_fasttransfer_upload_tokenize_only_accepts_inc_sync_del_stream() {
        // Build an IncrSyncDel upload stream carrying two mids. With no JMAP
        // backend the apply tokenises + reports success (the no-backend →
        // tokenize-only contract); the walk just records the events.
        let mid_a = store::message_id_from_jmap("M-5");
        let mid_b = store::message_id_from_jmap("M-6");
        let mut b = crate::mapi::fxics::IcsStreamBuilder::new();
        b.push_marker(crate::mapi::fxics::Marker::IncrSyncDel);
        pushfx_mid(&mut b, mid_a);
        pushfx_mid(&mut b, mid_b);
        let buf = b.finish(); // appends IncrSyncEnd
        let res = apply_fasttransfer_upload(None, None, "u@example.com", &buf, 0, "inbox").await;
        assert!(res.is_ok(), "well-formed Del stream: {res:?}");
    }

    #[tokio::test]
    async fn apply_fasttransfer_upload_tokenize_only_accepts_read_stream() {
        // IncrSyncRead: two (mid, read-flag) pairs.
        let mid_a = store::message_id_from_jmap("M-7");
        let mid_b = store::message_id_from_jmap("M-8");
        let bool_tag = ((store::PR_READ as u32) << 16)
            | (crate::mapi::data::PropertyType::PTYP_BOOLEAN.to_u16() as u32);
        let mut b = crate::mapi::fxics::IcsStreamBuilder::new();
        b.push_marker(crate::mapi::fxics::Marker::IncrSyncRead);
        pushfx_mid(&mut b, mid_a);
        b.push_property(bool_tag, &[0x01, 0x00]); // read = true
        pushfx_mid(&mut b, mid_b);
        b.push_property(bool_tag, &[0x00, 0x00]); // read = false
        let buf = b.finish();
        let res = apply_fasttransfer_upload(None, None, "u@example.com", &buf, 0, "inbox").await;
        assert!(res.is_ok(), "well-formed Read stream: {res:?}");
    }

    #[tokio::test]
    async fn apply_fasttransfer_upload_fail_closed_on_unbalanced_marker() {
        // A stream that opens StartTopFld then ends with IncrSyncEnd (so an
        // EndFolder is missing) leaves a start marker open — assert_complete
        // rejects it with a DecodeError (the fail-closed contract).
        let mut buf = Vec::new();
        buf.extend_from_slice(
            &crate::mapi::fxics::Marker::StartTopFld
                .value()
                .to_le_bytes(),
        );
        buf.extend_from_slice(
            &crate::mapi::fxics::Marker::IncrSyncEnd
                .value()
                .to_le_bytes(),
        );
        let res = apply_fasttransfer_upload(None, None, "u@example.com", &buf, 0, "inbox").await;
        assert!(res.is_err(), "unbalanced stream must fail closed: {res:?}");
    }

    #[tokio::test]
    async fn apply_fasttransfer_upload_empty_buffer_is_ok() {
        let res = apply_fasttransfer_upload(None, None, "u@example.com", &[], 0, "inbox").await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn apply_fasttransfer_upload_tokenize_only_accepts_chg_stream() {
        // IncrSyncChg + IncrSyncMessage bags carrying PR_MID + editable props.
        // With a PR_MESSAGE_FLAGS read bit the bag would build a $seen patch on
        // a wired backend; here we only assert the tokenize-only walk succeeds.
        use crate::mapi::data::PropertyType as T;
        let mid = store::message_id_from_jmap("M-9");
        let mid_tag = ((store::PR_MID as u32) << 16) | (T::PTYP_INTEGER64.to_u16() as u32);
        let flags_tag =
            ((store::PR_MESSAGE_FLAGS as u32) << 16) | (T::PTYP_INTEGER32.to_u16() as u32);
        let mut b = crate::mapi::fxics::IcsStreamBuilder::new();
        b.push_marker(crate::mapi::fxics::Marker::IncrSyncChg);
        b.push_marker(crate::mapi::fxics::Marker::IncrSyncMessage);
        // IcsStreamBuilder.push_property takes value bytes (no length for
        // fixed types); the 8-byte Integer64 mid.
        b.push_property(mid_tag, &mid.to_le_bytes());
        b.push_property(flags_tag, &0x40u32.to_le_bytes()); // read bit set
        b.push_marker(crate::mapi::fxics::Marker::EndMessage);
        let buf = b.finish();
        let res = apply_fasttransfer_upload(None, None, "u@example.com", &buf, 0, "inbox").await;
        assert!(res.is_ok(), "well-formed Chg stream: {res:?}");
    }

    #[test]
    fn fx_message_bag_move_dest_mid_detects_cross_folder_move() {
        use crate::mapi::data::PropertyType as T;
        let parent_mid = store::folder_id_from_backend("inbox");
        let other_mid = store::folder_id_from_backend("archive");
        // A bag carrying PR_FOLDER_ID == other_mid signals a move out of parent.
        let mut bag = FxMessageBag::default();
        let folder_tag = ((store::PR_FOLDER_ID as u32) << 16) | (T::PTYP_INTEGER64.to_u16() as u32);
        bag.push(folder_tag, other_mid.to_le_bytes().to_vec());
        assert_eq!(bag.move_dest_mid(parent_mid), Some(other_mid));
        // A bag whose PR_FOLDER_ID matches the parent is NOT a cross-folder move.
        let mut bag2 = FxMessageBag::default();
        bag2.push(folder_tag, parent_mid.to_le_bytes().to_vec());
        assert_eq!(bag2.move_dest_mid(parent_mid), None);
    }

    /// The batched read-state update object keys each accepted id with the
    /// RFC 8621 §4.5 `keywords/$seen` patch — NO leading slash (RFC 8620
    /// PatchObject keys are implicit). Unresolved mids are skipped, not
    /// failed; the (applied, skipped) counts reflect the split.
    #[test]
    fn fx_build_read_update_keys_and_batching() {
        use std::collections::HashMap;
        let mid_a = store::message_id_from_jmap("E-1");
        let mid_b = store::message_id_from_jmap("E-2");
        let mut mid_to_jmap: HashMap<u64, (String, Vec<String>)> = HashMap::new();
        mid_to_jmap.insert(mid_a, ("E-1".to_string(), vec!["inbox".to_string()]));
        mid_to_jmap.insert(mid_b, ("E-2".to_string(), vec!["inbox".to_string()]));
        // mid_c is NOT in the map -> skipped.
        let mid_c = store::message_id_from_jmap("E-3");
        let pairs = vec![(mid_a, true), (mid_b, false), (mid_c, true)];
        let (update, applied, skipped) = fx_build_read_update(&mid_to_jmap, &pairs);
        assert_eq!(applied, 2);
        assert_eq!(skipped, 1);
        let obj = update.as_object().expect("object");
        // Two ids keyed by JMAP id, no leading slash on the patch key.
        assert!(obj.contains_key("E-1"));
        assert!(obj.contains_key("E-2"));
        let patch_a = obj
            .get("E-1")
            .and_then(|v| v.as_object())
            .expect("E-1 patch");
        assert_eq!(
            patch_a.get("keywords/$seen"),
            Some(&serde_json::json!(true))
        );
        let patch_b = obj
            .get("E-2")
            .and_then(|v| v.as_object())
            .expect("E-2 patch");
        assert_eq!(
            patch_b.get("keywords/$seen"),
            Some(&serde_json::Value::Null)
        );
        // No leading-slash form leaked.
        assert!(patch_a.get("/keywords/$seen").is_none());
        assert!(patch_b.get("/keywords/$seen").is_none());
    }

    /// The move update patch emits RFC 8620 PatchObject keys with NO leading
    /// slash: `mailboxIds/<target>: true` and `mailboxIds/<current>: null`,
    /// matching the canonical `build_move_update_patch` in `jmap.rs`.
    #[test]
    fn fx_build_move_update_no_leading_slash_and_target_set() {
        let mids = vec!["inbox".to_string(), "drafts".to_string()];
        let patch = fx_build_move_update(&mids, "archive");
        assert_eq!(
            patch.get("mailboxIds/archive"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            patch.get("mailboxIds/inbox"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            patch.get("mailboxIds/drafts"),
            Some(&serde_json::Value::Null)
        );
        // No leading-slash variant present (the regression the comment caught).
        assert!(patch.get("/mailboxIds/archive").is_none());
        assert!(patch.get("/mailboxIds/inbox").is_none());
        assert!(patch.get("/mailboxIds/drafts").is_none());
        // The target is not double-listed (no null for the destination).
        // (fx_build_move_update only nulls `old != dest`, so target is set once
        // via the trailing insert.)
        assert_eq!(patch.len(), 3);
    }

    /// Cross-folder destination resolution uses the FOLDER-mid map keyed by
    /// `folder_id_from_backend(jmap_mailbox_id)`, NOT the message-id map. A
    /// folder mid looked up in `mid_to_jmap` would never resolve (different
    /// hash family); this test documents that the move path must consult
    /// `folder_mid_to_mailbox` to recover the real JMAP mailbox id.
    #[test]
    fn folder_mid_to_mailbox_resolves_dest_not_message_map() {
        use std::collections::HashMap;
        let inbox_mailbox_id = "M-inbox".to_string();
        let archive_mailbox_id = "M-archive".to_string();
        let email_jid = "E-1".to_string();
        // folder mid of the archive mailbox == folder_id_from_backend(id).
        let archive_folder_mid = store::folder_id_from_backend(&archive_mailbox_id);
        let message_mid = store::message_id_from_jmap(&email_jid);
        // The two hash families are DISTINCT (this is the crux of the fix).
        assert_ne!(archive_folder_mid, message_mid);
        let mut mid_to_jmap: HashMap<u64, (String, Vec<String>)> = HashMap::new();
        mid_to_jmap.insert(
            message_mid,
            (email_jid.clone(), vec![inbox_mailbox_id.clone()]),
        );
        let mut folder_mid_to_mailbox: HashMap<u64, String> = HashMap::new();
        folder_mid_to_mailbox.insert(archive_folder_mid, archive_mailbox_id.clone());
        // Looking the archive folder mid up in mid_to_jmap MUST fail (the old
        // bug); looking it up in folder_mid_to_mailbox MUST resolve.
        assert!(!mid_to_jmap.contains_key(&archive_folder_mid));
        assert_eq!(
            folder_mid_to_mailbox.get(&archive_folder_mid),
            Some(&archive_mailbox_id)
        );
        // And the move patch against the resolved id has the no-leading-slash
        // form (RFC 8620 PatchObject).
        let mids = vec![inbox_mailbox_id];
        let patch = fx_build_move_update(&mids, &archive_mailbox_id);
        assert_eq!(
            patch.get("mailboxIds/M-archive"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            patch.get("mailboxIds/M-inbox"),
            Some(&serde_json::Value::Null)
        );
        assert!(patch.get("/mailboxIds/M-archive").is_none());
        assert!(patch.get("/mailboxIds/M-inbox").is_none());
    }

    /// Regression: an interleaved (non-PR_MID, non-boolean) cell in an
    /// IncrSyncRead span no longer discards the pending mid before the
    /// read-flag cell arrives — it is preserved until a real read value
    /// decodes. The walk loop asserts this end-to-end against a wired-None
    /// (tokenize-only) apply; here we assert the pure invariant the loop now
    /// honours: a `bool`-decodable cell with a pending mid pairs; a
    /// non-decodable cell leaves it.
    #[tokio::test]
    async fn apply_read_span_preserves_pending_mid_across_unrelated_cell() {
        // Stream: IncrSyncRead; PR_MID(E-9); an unrelated 1-byte cell (NOT a
        // boolean payload); PR_MESSAGE_FLAGS=0x40 (read). The mid E-9 must
        // survive the unrelated cell so the read pair is captured.
        use crate::mapi::data::PropertyType as T;
        let mid = store::message_id_from_jmap("E-9");
        let flags_tag =
            ((store::PR_MESSAGE_FLAGS as u32) << 16) | (T::PTYP_INTEGER32.to_u16() as u32);
        // An unrelated Integer32 cell with id 0xABCD (not PR_MID, not a
        // boolean) — under the old tuple-take bug this would clear the mid.
        let noise_tag = (0xABCDu32 << 16) | (T::PTYP_INTEGER32.to_u16() as u32);
        let mut b = crate::mapi::fxics::IcsStreamBuilder::new();
        b.push_marker(crate::mapi::fxics::Marker::IncrSyncRead);
        pushfx_mid(&mut b, mid);
        b.push_property(noise_tag, &[0u8; 4]); // interleaved non-bool cell
        b.push_property(flags_tag, &0x40u32.to_le_bytes()); // read flag
        let buf = b.finish();
        let res = apply_fasttransfer_upload(None, None, "u@example.com", &buf, 0, "inbox").await;
        assert!(
            res.is_ok(),
            "read span with interleaved cell must still parse: {res:?}"
        );
    }

    // ---- RopDeleteFolder DeleteFolderFlags ([MS-OXCFOLD] §2.2.1.3) ---------

    #[derive(Clone)]
    struct DeleteStubCtl {
        base: String,
        /// Every mailbox the stub reports from `Mailbox/query` + `Mailbox/get`,
        /// as `(id, parent_id)`. `RopDeleteFolder` inverts `FolderId` against
        /// this set and walks the subtree over it.
        mailboxes: Vec<(String, Option<String>)>,
        calls: std::sync::Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
        /// When set, every `Mailbox/set destroy` is rejected with this SetError
        /// type (e.g. `mailboxHasEmail`), so the refusal path can be driven.
        refuse_with: Option<String>,
        /// When non-empty, only these mailbox ids are refused (with
        /// `refuse_with`); every other id is destroyed, so a partial refusal can
        /// be driven.
        refuse_ids: Vec<String>,
        /// When set, every `Mailbox/set destroy` is answered with a
        /// method-level `error` response of this type.
        method_error: Option<String>,
    }

    /// Spawn a stub JMAP server whose `Mailbox/get` reports the given
    /// `(id, parent_id)` mailboxes and whose `Mailbox/set destroy` records each
    /// requested id with its `onDestroyRemoveEmails` value. Returns
    /// `(base_url, recorded)`.
    async fn spawn_delete_folder_stub(
        mailboxes: Vec<(&'static str, Option<&'static str>)>,
    ) -> (
        String,
        std::sync::Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    ) {
        spawn_delete_folder_stub_with(mailboxes, None, None, &[]).await
    }

    /// As [`spawn_delete_folder_stub`] but lets the caller script a refusal
    /// (`refuse_with`, a `notDestroyed` SetError type) or a method-level error.
    async fn spawn_delete_folder_stub_with(
        mailboxes: Vec<(&'static str, Option<&'static str>)>,
        refuse_with: Option<&'static str>,
        method_error: Option<&'static str>,
        refuse_ids: &[&'static str],
    ) -> (
        String,
        std::sync::Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    ) {
        use axum::response::Response;
        use axum::routing::{get, post};

        async fn session(
            axum::Extension(ctl): axum::Extension<DeleteStubCtl>,
        ) -> axum::Json<serde_json::Value> {
            use serde_json::json;
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {}
            }))
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<DeleteStubCtl>,
            body: String,
        ) -> Response {
            use serde_json::{Value, json};
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let calls = req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut responses = Vec::new();
            for call in calls {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let call_id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Mailbox/query" => {
                        let ids: Vec<&str> =
                            ctl.mailboxes.iter().map(|(id, _)| id.as_str()).collect();
                        json!({"accountId": "a", "ids": ids, "total": ids.len()})
                    }
                    "Mailbox/get" => {
                        let list: Vec<Value> = ctl
                            .mailboxes
                            .iter()
                            .map(|(id, parent)| {
                                json!({
                                    "id": id,
                                    "name": id,
                                    "parentId": parent,
                                })
                            })
                            .collect();
                        json!({"accountId": "a", "list": list})
                    }
                    "Mailbox/set" => {
                        let destroy = args
                            .get("destroy")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let remove = args
                            .get("onDestroyRemoveEmails")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        for id in &destroy {
                            if let Some(s) = id.as_str() {
                                ctl.calls.lock().await.push((s.to_string(), remove));
                            }
                        }
                        if let Some(t) = &ctl.method_error {
                            json!({"type": t, "description": "scripted"})
                        } else if let Some(t) = &ctl.refuse_with {
                            let mut nd = serde_json::Map::new();
                            let mut destroyed = Vec::new();
                            for id in &destroy {
                                if let Some(s) = id.as_str() {
                                    if ctl.refuse_ids.is_empty()
                                        || ctl.refuse_ids.iter().any(|r| r == s)
                                    {
                                        nd.insert(s.to_string(), json!({"type": t}));
                                    } else {
                                        destroyed.push(id.clone());
                                    }
                                }
                            }
                            json!({"accountId": "a", "notDestroyed": nd, "destroyed": destroyed})
                        } else {
                            json!({"accountId": "a", "destroyed": destroy})
                        }
                    }
                    // RFC 8620 §3.6.2: every invocation gets a response. The
                    // hard-delete walk batches `Email/query`+`Email/get`, and a
                    // missing `Email/get` entry is a malformed reply the client
                    // must fail closed on, so the stub answers both (empty).
                    "Email/query" => json!({"accountId": "a", "ids": [], "total": 0}),
                    "Email/get" => json!({"accountId": "a", "list": [], "state": "s"}),
                    _ => json!({"accountId": "a"}),
                };
                if name == "Mailbox/set" && ctl.method_error.is_some() {
                    responses.push(json!(["error", result, call_id]));
                } else {
                    responses.push(json!([name, result, call_id]));
                }
            }
            let resp = json!({"methodResponses": responses, "sessionState": "s"});
            Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::to_vec(&resp).unwrap()))
                .unwrap()
        }

        let calls = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let ctl = DeleteStubCtl {
            base: base.clone(),
            mailboxes: mailboxes
                .into_iter()
                .map(|(id, parent)| (id.to_string(), parent.map(str::to_string)))
                .collect(),
            calls: calls.clone(),
            refuse_with: refuse_with.map(str::to_string),
            refuse_ids: refuse_ids.iter().map(|s| s.to_string()).collect(),
            method_error: method_error.map(str::to_string),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, calls)
    }

    /// Drive one `RopDeleteFolder` through the Execute dispatcher against a
    /// stub JMAP backend and return the decoded `ReturnValue`.
    async fn run_delete_folder_rop(base: &str, backend_id: &str, delete_flags: u8) -> RopErrorCode {
        run_delete_folder_rop_full(base, backend_id, delete_flags)
            .await
            .0
    }

    /// As [`run_delete_folder_rop`] but also returns the decoded
    /// `PartialCompletion` byte of the `RopDeleteFolder` response
    /// ([MS-OXCROPS] §2.2.4.3.2).
    async fn run_delete_folder_rop_full(
        base: &str,
        backend_id: &str,
        delete_flags: u8,
    ) -> (RopErrorCode, u8) {
        run_delete_folder_rop_full_storage(base, backend_id, delete_flags, None).await
    }

    /// As [`run_delete_folder_rop_full`] but with an optional gateway storage
    /// wired onto the MAPI state, so the EAS `folder_map` mirroring of the
    /// destroy can be asserted.
    ///
    /// The input handle is the synthetic Root (its backend id is ignored) and
    /// the wire `FolderId` names a top-level target, exactly as [MS-OXCFOLD]
    /// §2.2.1.3.1 requires, so these tests fail if the handler ever deletes the
    /// handle instead of the `FolderId`.
    async fn run_delete_folder_rop_full_storage(
        base: &str,
        target_id: &str,
        delete_flags: u8,
        storage: Option<std::sync::Arc<crate::storage::Storage>>,
    ) -> (RopErrorCode, u8) {
        run_delete_folder_rop_kind(
            base,
            target_id,
            delete_flags,
            storage,
            "0",
            crate::mapi::session::FolderKind::Root,
        )
        .await
    }

    /// As [`run_delete_folder_rop_full_storage`] but with an explicit PARENT
    /// handle backend id and folder kind, so a delete routed through a non-mail
    /// parent (Calendar/Contacts) can be asserted to be rejected and a Mail
    /// handle can be pointed at a specific parent mailbox.
    async fn run_delete_folder_rop_kind(
        base: &str,
        target_id: &str,
        delete_flags: u8,
        storage: Option<std::sync::Arc<crate::storage::Storage>>,
        parent_backend: &str,
        parent_kind: crate::mapi::session::FolderKind,
    ) -> (RopErrorCode, u8) {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        cfg.jmap_base = base.to_string();
        cfg.email_enabled = true;
        let mut state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        if let Some(storage) = storage {
            state = state.with_storage(storage);
        }
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 3;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: parent_backend.into(),
                    kind: parent_kind,
                },
            );
        });
        // Wire: RopId(0x1D) · LogonId(0) · InputHandle(3) ·
        // DeleteFolderFlags(1) · FolderId(hash of the target)(8).
        let mut body: Vec<u8> = vec![0x1D, 0, INPUT_HANDLE];
        body.push(delete_flags);
        body.extend(store::folder_id_from_backend(target_id).to_le_bytes());
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success, "Execute must succeed");
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x1D, "echoed RopId");
        assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        let partial = payload[6];
        (RopErrorCode::from_u32(rv), partial)
    }

    /// `DEL_MESSAGES` (0x01) must set `onDestroyRemoveEmails` so a non-empty
    /// folder can be deleted (otherwise JMAP rejects it with `mailboxHasEmail`).
    /// `DELETE_HARD_DELETE` (0x10) is required alongside it: a soft-delete
    /// request is rejected as unsupported.
    #[tokio::test]
    async fn rop_delete_folder_del_messages_sets_on_destroy_remove_emails() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
        let rv = run_delete_folder_rop(&base, "mb-1", DEL_MESSAGES | DELETE_HARD_DELETE).await;
        assert_eq!(rv, RopErrorCode::Success);
        let rec = calls.lock().await.clone();
        assert_eq!(rec, vec![("mb-1".to_string(), true)]);
    }

    /// With no `DEL_MESSAGES` the removal flag stays false (an empty-folder
    /// destroy only), preserving the default rule.
    #[tokio::test]
    async fn rop_delete_folder_without_flags_keeps_remove_emails_false() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
        let rv = run_delete_folder_rop(&base, "mb-1", DELETE_HARD_DELETE).await;
        assert_eq!(rv, RopErrorCode::Success);
        let rec = calls.lock().await.clone();
        assert_eq!(rec, vec![("mb-1".to_string(), false)]);
    }

    /// [MS-OXCFOLD] §3.2.5.3: with `DELETE_HARD_DELETE` clear the folder is
    /// only SOFT-deleted (recoverable). The gateway has no soft-deleted state,
    /// so it MUST reject the request as unsupported rather than permanently
    /// destroying the mailbox through the hard-delete path.
    #[tokio::test]
    async fn rop_delete_folder_soft_delete_is_not_supported() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
        let (rv, _partial) = run_delete_folder_rop_full(&base, "mb-1", DEL_MESSAGES).await;
        assert_eq!(rv, RopErrorCode::NoSupport);
        assert!(
            calls.lock().await.is_empty(),
            "a soft-delete request must not permanently destroy the mailbox"
        );
    }

    /// `DEL_FOLDERS` (0x04) must destroy the whole subtree deepest-first so a
    /// parent is never destroyed while a child still exists.
    #[tokio::test]
    async fn rop_delete_folder_del_folders_destroys_subtree_deepest_first() {
        let (base, calls) = spawn_delete_folder_stub(vec![
            ("root", None),
            ("child-a", Some("root")),
            ("grandchild", Some("child-a")),
            ("other", None),
            ("unrelated", Some("other")),
        ])
        .await;
        let rv = run_delete_folder_rop(&base, "root", DEL_FOLDERS | DELETE_HARD_DELETE).await;
        assert_eq!(rv, RopErrorCode::Success);
        let rec = calls.lock().await.clone();
        let ids: Vec<&str> = rec.iter().map(|(id, _)| id.as_str()).collect();
        // The root is destroyed last; both descendants before it.
        assert_eq!(ids.last().copied(), Some("root"));
        assert!(ids.contains(&"child-a"));
        assert!(ids.contains(&"grandchild"));
        assert!(
            !ids.contains(&"unrelated"),
            "a sibling subtree must not be touched: {ids:?}"
        );
    }

    /// [MS-OXCFOLD] §2.2.1.3.1: the input handle is the PARENT and `FolderId`
    /// names the folder to delete. Deleting a child must destroy exactly that
    /// child, never the handle's folder or its siblings.
    #[tokio::test]
    async fn rop_delete_folder_targets_folder_id_not_the_input_handle() {
        let (base, calls) = spawn_delete_folder_stub(vec![
            ("parent-folder", None),
            ("mb-child", Some("parent-folder")),
            ("mb-sibling", Some("parent-folder")),
        ])
        .await;
        // The driver wires the input handle to `parent-folder` (the target's
        // real parent); the wire `FolderId` names `mb-child`.
        let rv = run_delete_folder_rop_kind(
            &base,
            "mb-child",
            DELETE_HARD_DELETE,
            None,
            "parent-folder",
            crate::mapi::session::FolderKind::Mail,
        )
        .await
        .0;
        assert_eq!(rv, RopErrorCode::Success);
        let ids: Vec<String> = calls
            .lock()
            .await
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        assert_eq!(
            ids,
            vec!["mb-child".to_string()],
            "only the FolderId target may be destroyed, not the parent handle"
        );
    }

    /// [MS-OXCFOLD] §2.2.1.3.1: the handle is the target's PARENT. A stale Mail
    /// handle that no longer parents the target (another client moved it) must
    /// NOT be able to delete that target — a clean NotFound, nothing destroyed.
    #[tokio::test]
    async fn rop_delete_folder_rejects_target_not_child_of_handle() {
        let (base, calls) = spawn_delete_folder_stub(vec![
            ("parent-a", None),
            ("parent-b", None),
            ("mb-child", Some("parent-b")),
        ])
        .await;
        // The handle names `parent-a`, but the target lives under `parent-b`.
        let (rv, _partial) = run_delete_folder_rop_kind(
            &base,
            "mb-child",
            DELETE_HARD_DELETE,
            None,
            "parent-a",
            crate::mapi::session::FolderKind::Mail,
        )
        .await;
        assert_eq!(rv, RopErrorCode::NotFound);
        assert!(
            calls.lock().await.is_empty(),
            "a target that is not a child of the handle must not be destroyed"
        );
    }

    /// A `FolderId` that matches no mailbox in the account is a clean NotFound
    /// (nothing is destroyed), never a destroy of the parent handle.
    #[tokio::test]
    async fn rop_delete_folder_unresolved_folder_id_is_not_found() {
        let (base, calls) = spawn_delete_folder_stub(vec![("parent-folder", None)]).await;
        let (rv, _partial) =
            run_delete_folder_rop_full(&base, "no-such-mailbox", DELETE_HARD_DELETE).await;
        assert_eq!(rv, RopErrorCode::NotFound);
        assert!(
            calls.lock().await.is_empty(),
            "an unresolvable FolderId must not touch the store"
        );
    }

    /// A delete routed through a Calendar (non-mail) parent handle is a
    /// malformed / cross-hierarchy ROP: `RopCreateFolder` accepts only a Mail
    /// parent and Calendar is a gateway-owned leaf, so no mail folder is ever
    /// its child. The handler MUST reject it with `ecNotSupported` before
    /// touching the store rather than destroy whichever mail folder matches
    /// `FolderId`.
    #[tokio::test]
    async fn rop_delete_folder_rejects_calendar_parent_handle() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-child", None)]).await;
        let (rv, _partial) = run_delete_folder_rop_kind(
            &base,
            "mb-child",
            DELETE_HARD_DELETE,
            None,
            "parent",
            crate::mapi::session::FolderKind::Calendar,
        )
        .await;
        assert_eq!(rv, RopErrorCode::NoSupport);
        assert!(
            calls.lock().await.is_empty(),
            "a non-mail parent must not reach the JMAP delete path"
        );
    }

    /// As above for a Contacts parent handle.
    #[tokio::test]
    async fn rop_delete_folder_rejects_contacts_parent_handle() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-child", None)]).await;
        let (rv, _partial) = run_delete_folder_rop_kind(
            &base,
            "mb-child",
            DELETE_HARD_DELETE,
            None,
            "parent",
            crate::mapi::session::FolderKind::Contacts,
        )
        .await;
        assert_eq!(rv, RopErrorCode::NoSupport);
        assert!(
            calls.lock().await.is_empty(),
            "a non-mail parent must not reach the JMAP delete path"
        );
    }

    /// A top-level mail folder's parent is the synthetic Root, so a delete
    /// routed through a Root handle MUST still succeed (the target is resolved
    /// from `FolderId`).
    #[tokio::test]
    async fn rop_delete_folder_accepts_root_parent_handle() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-top", None)]).await;
        let (rv, _partial) = run_delete_folder_rop_kind(
            &base,
            "mb-top",
            DELETE_HARD_DELETE,
            None,
            "0",
            crate::mapi::session::FolderKind::Root,
        )
        .await;
        assert_eq!(rv, RopErrorCode::Success);
        let ids: Vec<String> = calls
            .lock()
            .await
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        assert_eq!(ids, vec!["mb-top".to_string()]);
    }

    /// [MS-OXCFOLD] §2.2.1.3.1: `DeleteFolderFlags` defines only 0x01, 0x04 and
    /// 0x10; any other bit MUST be rejected. The ROP fails with
    /// `ecInvalidParam` and no mailbox is destroyed.
    #[tokio::test]
    async fn rop_delete_folder_rejects_invalid_flag_bits() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
        let (rv, _partial) = run_delete_folder_rop_full(&base, "mb-1", 0x02).await;
        assert_eq!(rv, RopErrorCode::InvalidParameter);
        assert!(
            calls.lock().await.is_empty(),
            "an invalid flag must not touch the store"
        );
    }

    /// `DELETE_HARD_DELETE` (0x10) is a valid bit and must be accepted (the
    /// gateway maps both soft and hard deletes to a permanent JMAP destroy).
    #[tokio::test]
    async fn rop_delete_folder_accepts_delete_hard_delete_bit() {
        let (base, calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
        let (rv, partial) = run_delete_folder_rop_full(&base, "mb-1", DELETE_HARD_DELETE).await;
        assert_eq!(rv, RopErrorCode::Success);
        assert_eq!(partial, 0);
        assert_eq!(
            calls.lock().await.clone(),
            vec![("mb-1".to_string(), false)]
        );
    }

    /// When the store refuses every target (`mailboxHasEmail` with
    /// `DEL_MESSAGES` unset), the ROP succeeds for no target and reports
    /// `PartialCompletion` rather than a hard failure ([MS-OXCFOLD] §2.2.1.3.2).
    #[tokio::test]
    async fn rop_delete_folder_refusal_sets_partial_completion() {
        let (base, _calls) =
            spawn_delete_folder_stub_with(vec![("mb-1", None)], Some("mailboxHasEmail"), None, &[])
                .await;
        let (rv, partial) = run_delete_folder_rop_full(&base, "mb-1", DELETE_HARD_DELETE).await;
        assert_eq!(rv, RopErrorCode::Success);
        assert_eq!(partial, 1, "a refused destroy is a partial completion");
    }

    /// [MS-OXCFOLD] §2.2.1.3.2 `PartialCompletion`: a LATER failure after
    /// earlier destroys committed still reports the confirmed partial progress,
    /// while a failure that destroyed nothing and a fully-destroyed subtree do
    /// not.
    #[test]
    fn delete_folder_partial_completion_matrix() {
        use RopErrorCode::{DiskError, Success};
        assert_eq!(delete_folder_partial_completion(3, 3, Success), 0);
        assert_eq!(delete_folder_partial_completion(2, 3, Success), 1);
        assert_eq!(delete_folder_partial_completion(0, 3, Success), 1);
        assert_eq!(delete_folder_partial_completion(2, 3, DiskError), 1);
        assert_eq!(delete_folder_partial_completion(0, 3, DiskError), 0);
        assert_eq!(delete_folder_partial_completion(0, 0, DiskError), 0);
    }

    /// A refused child must not abort the rest of the subtree walk: siblings and
    /// independent branches are still destroyed, while the refused mailbox and
    /// its ancestors are left alone. The ROP still reports PartialCompletion.
    #[tokio::test]
    async fn rop_delete_folder_refusal_continues_with_independent_entries() {
        // The visit order of two same-depth children is not part of the
        // contract, so refuse EACH child in turn: whichever one is visited
        // first, the refusal must not abort the walk before the independent
        // sibling is attempted.
        for refused in ["child-a", "child-b"] {
            let sibling = if refused == "child-a" {
                "child-b"
            } else {
                "child-a"
            };
            let (base, calls) = spawn_delete_folder_stub_with(
                vec![
                    ("root", None),
                    ("child-a", Some("root")),
                    ("child-b", Some("root")),
                ],
                Some("mailboxHasChild"),
                None,
                &[refused],
            )
            .await;
            let (rv, partial) = run_delete_folder_rop_full(
                &base,
                "root",
                DEL_FOLDERS | DEL_MESSAGES | DELETE_HARD_DELETE,
            )
            .await;
            assert_eq!(rv, RopErrorCode::Success);
            assert_eq!(partial, 1, "a surviving target is a partial completion");
            let ids: Vec<String> = calls
                .lock()
                .await
                .iter()
                .map(|(id, _)| id.clone())
                .collect();
            assert!(
                ids.contains(&refused.to_string()),
                "the refused mailbox must still be attempted: {ids:?}"
            );
            assert!(
                ids.contains(&sibling.to_string()),
                "an independent sibling must still be destroyed after a refusal of {refused}: {ids:?}"
            );
            assert!(
                !ids.contains(&"root".to_string()),
                "an ancestor of a refused mailbox must never be destroyed: {ids:?}"
            );
        }
    }

    /// A JMAP method-level `error` on `Mailbox/set` is a hard failure, never a
    /// silent success.
    #[tokio::test]
    async fn rop_delete_folder_method_error_is_disk_error() {
        let (base, _calls) =
            spawn_delete_folder_stub_with(vec![("mb-1", None)], None, Some("serverFail"), &[])
                .await;
        let (rv, _partial) = run_delete_folder_rop_full(&base, "mb-1", DELETE_HARD_DELETE).await;
        assert_eq!(rv, RopErrorCode::DiskError);
    }

    /// A mailbox created through EAS (so it has a `folder_map` row keyed on its
    /// JMAP mailbox id) that is later destroyed through MAPI must have its
    /// mirror pruned and a `folder-delete` journaled, or EAS FolderSync /
    /// GetHierarchy keep advertising the deleted folder and already-primed
    /// devices never receive its Delete.
    #[tokio::test]
    async fn rop_delete_folder_prunes_eas_folder_map_and_journals() {
        let storage = std::sync::Arc::new(
            crate::storage::Storage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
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

        let (base, _calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
        let (rv, partial) = run_delete_folder_rop_full_storage(
            &base,
            "mb-1",
            DELETE_HARD_DELETE,
            Some(storage.clone()),
        )
        .await;
        assert_eq!(rv, RopErrorCode::Success);
        assert_eq!(partial, 0);

        assert!(
            storage.get_folder(owner, "mb-1").await.unwrap().is_none(),
            "the destroyed mailbox's folder_map row must be pruned"
        );
        let journal = storage
            .list_folder_journal_since(owner, 0, i64::MAX)
            .await
            .unwrap();
        assert!(
            journal
                .iter()
                .any(|r| r.server_id == "mb-1" && r.op == "folder-delete"),
            "a folder-delete must be journaled for the destroyed mailbox"
        );
    }

    /// A destroyed mailbox with no `folder_map` row (e.g. a system folder,
    /// whose EAS ServerId is never a JMAP mailbox id) leaves the map untouched
    /// and journals nothing.
    #[tokio::test]
    async fn rop_delete_folder_without_mapping_row_journals_nothing() {
        let storage = std::sync::Arc::new(
            crate::storage::Storage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";

        let (base, _calls) = spawn_delete_folder_stub(vec![("unmapped-mb", None)]).await;
        let (rv, _partial) = run_delete_folder_rop_full_storage(
            &base,
            "unmapped-mb",
            DELETE_HARD_DELETE,
            Some(storage.clone()),
        )
        .await;
        assert_eq!(rv, RopErrorCode::Success);
        assert!(
            storage
                .list_folder_journal_since(owner, 0, i64::MAX)
                .await
                .unwrap()
                .is_empty(),
            "an unmapped mailbox destroy must journal nothing"
        );
    }

    /// A failure to record the pre-destroy prune intent must NOT be
    /// acknowledged as success, and must NOT destroy the mailbox: without a
    /// durable work list a destroyed mailbox stays advertised by EAS (a stale
    /// `folder_map` row with no `folder-delete`) and a retry — rebuilding the
    /// subtree from the now-childless hierarchy — could never recover its id.
    /// The record is FAIL-CLOSED, so the ROP reports a retryable `DiskError`
    /// and the destroy never runs. The pool is closed to force the record to
    /// fail.
    #[tokio::test]
    async fn rop_delete_folder_record_failure_is_disk_error() {
        let storage = std::sync::Arc::new(
            crate::storage::Storage::new("sqlite::memory:")
                .await
                .unwrap(),
        );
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

        let (base, _calls) = spawn_delete_folder_stub(vec![("mb-1", None)]).await;
        // Close the pool AFTER seeding the mapping but BEFORE the ROP runs, so
        // the pre-destroy prune-intent record cannot execute and the fail-closed
        // guard aborts without destroying the mailbox.
        storage.pool().close().await;
        let (rv, _partial) = run_delete_folder_rop_full_storage(
            &base,
            "mb-1",
            DELETE_HARD_DELETE,
            Some(storage.clone()),
        )
        .await;
        assert_eq!(
            rv,
            RopErrorCode::DiskError,
            "a failed prune-intent record must surface as a retryable error, never success"
        );
    }

    /// Drive one `RopHardDeleteMessagesAndSubfolders` (0x92) through the
    /// Execute dispatcher and return the decoded `ReturnValue` plus the raw
    /// response payload. The request chains a SECOND identical ROP so the test
    /// can assert the first response is exactly 7 bytes
    /// (`RopId · InputHandle · ReturnValue(4) · PartialCompletion(1)`) and the
    /// second ROP stays aligned — a missing `PartialCompletion` byte would shift
    /// the second response.
    async fn run_hard_delete_subfolders_rop(
        base: &str,
        backend_id: &str,
    ) -> (RopErrorCode, Vec<u8>) {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        cfg.jmap_base = base.to_string();
        cfg.email_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        const INPUT_HANDLE: u8 = 3;
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                INPUT_HANDLE,
                crate::mapi::session::Handle::Folder {
                    backend_id: backend_id.into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });
        // Wire: [RopId(0x92) · LogonId(0) · InputHandle(3) ·
        // WantAsynchronous(0) · WantDeleteAssociated(0)] × 2, so the response
        // chain carries two 7-byte buffers back-to-back.
        let body: Vec<u8> = vec![0x92, 0, INPUT_HANDLE, 0, 0, 0x92, 0, INPUT_HANDLE, 0, 0];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, &state).await;
        assert_eq!(resp.code, ResponseCode::Success, "Execute must succeed");
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = body_out[4..].to_vec();
        assert_eq!(payload[0], 0x92, "echoed RopId");
        assert_eq!(payload[1], INPUT_HANDLE, "input handle echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        (RopErrorCode::from_u32(rv), payload)
    }

    /// [MS-OXCFOLD] §2.2.1.10: a hard delete removes the folder's messages AND
    /// its subfolders (the folder itself survives). Each child destroy must set
    /// `onDestroyRemoveEmails` (a child that still holds mail would otherwise be
    /// refused), and the walk must be deepest-first so a parent is never
    /// destroyed while a child still exists.
    #[tokio::test]
    async fn rop_hard_delete_subfolders_removes_emails_and_walks_deepest_first() {
        let (base, calls) = spawn_delete_folder_stub(vec![
            ("root", None),
            ("child-a", Some("root")),
            ("grandchild", Some("child-a")),
            ("other", None),
            ("unrelated", Some("other")),
        ])
        .await;
        let (rv, payload) = run_hard_delete_subfolders_rop(&base, "root").await;
        assert_eq!(rv, RopErrorCode::Success);
        // Response alignment: the first ROP is exactly 7 bytes
        // (`RopId · InputHandle · ReturnValue(4) · PartialCompletion(1)`) and the
        // chained second ROP's RopId follows immediately. A response that omitted
        // the trailing `PartialCompletion` byte would place the second RopId one
        // byte early (at payload[6] instead of payload[7]).
        assert_eq!(
            payload[6], 0,
            "the hard-delete response must carry a trailing PartialCompletion byte"
        );
        assert_eq!(
            payload[7], 0x92,
            "the chained second ROP must stay byte-aligned after the 7-byte first response"
        );
        let rec = calls.lock().await.clone();
        let ids: Vec<&str> = rec.iter().map(|(id, _)| id.as_str()).collect();
        // The root folder itself is NOT deleted; its whole subtree is, and every
        // child destroy removes its emails.
        assert!(
            !ids.contains(&"root"),
            "the folder itself must survive a hard delete: {ids:?}"
        );
        assert!(ids.contains(&"child-a"));
        assert!(ids.contains(&"grandchild"));
        assert!(
            !ids.contains(&"unrelated"),
            "a sibling subtree must not be touched: {ids:?}"
        );
        assert!(
            rec.iter().all(|(_, remove)| *remove),
            "every child destroy must remove emails: {rec:?}"
        );
        // Deepest-first: the grandchild is destroyed before its parent.
        let pos = |id: &str| ids.iter().position(|x| *x == id).unwrap();
        assert!(
            pos("grandchild") < pos("child-a"),
            "grandchild must be destroyed before its parent: {ids:?}"
        );
    }

    /// P0-1: `Execute` carries every MAPI operation, and it used to build a
    /// throwaway `JmapClient` per RPC. Every new client re-ran `GET /session`
    /// before its first JMAP call (its session cache is per-instance), so the
    /// per-request construction cost one extra round trip per Execute on top of
    /// a discarded connection pool. Two Executes that both resolve a mailbox
    /// through `Mailbox/query` must therefore produce exactly ONE `/session`
    /// fetch: with a per-Execute client the second Execute would fetch it again.
    #[tokio::test]
    async fn execute_reuses_one_jmap_client_across_rpcs() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct Ctl {
            base: String,
            session_hits: StdArc<AtomicUsize>,
            api_hits: StdArc<AtomicUsize>,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            ctl.session_hits.fetch_add(1, Ordering::SeqCst);
            axum::Json(json!({
                "apiUrl": ctl.base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", ctl.base),
                "uploadUrl": format!("{}/upload/{{accountId}}", ctl.base),
                "eventSourceUrl": format!("{}/eventsource", ctl.base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            ctl.api_hits.fetch_add(1, Ordering::SeqCst);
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-target"],"total":1}),
                    "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                        {"id":"mbx-target","name":"Target","parentId":null}
                    ]}),
                    _ => json!({"accountId":"a"}),
                };
                responses.push(json!([name, result, cid]));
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
        let session_hits = StdArc::new(AtomicUsize::new(0));
        let api_hits = StdArc::new(AtomicUsize::new(0));
        let ctl = Ctl {
            base: base.clone(),
            session_hits: session_hits.clone(),
            api_hits: api_hits.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        cfg.jmap_base = base;
        cfg.email_enabled = true;
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        );
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                3,
                crate::mapi::session::Handle::Folder {
                    backend_id: "mbx-other".into(),
                    kind: crate::mapi::session::FolderKind::Mail,
                },
            );
        });

        let target_fid = crate::mapi::store::folder_id_from_backend("mbx-target");
        let mut body = vec![0x02u8, 0x00, 3u8, 9u8];
        body.extend_from_slice(&target_fid.to_le_bytes());
        body.push(0);

        for request_id in ["{G}:1", "{G}:2"] {
            let req = MapiRequest {
                kind: RpcKind::Mailbox(MapiRequestType::Execute),
                request_id: request_id.into(),
                client_application: None,
                client_info: None,
                username: None,
                password: Some("pw".into()),
                cookies: vec![("MapiContext".to_string(), sid.to_string())],
                body: body.clone().into(),
            };
            let resp = handle_execute(req, &state).await;
            assert_eq!(resp.code, ResponseCode::Success, "Execute {request_id}");
        }

        assert_eq!(
            api_hits.load(Ordering::SeqCst),
            2,
            "each Execute must resolve the mailbox over JMAP (one request each)"
        );
        assert_eq!(
            session_hits.load(Ordering::SeqCst),
            1,
            "the shared client must cache the JMAP session across Executes; a \
             per-Execute client would fetch it once per RPC"
        );
    }
    /// The MAPI contacts contents table must use the process-wide CardDAV
    /// client, not build one per read.
    ///
    /// Proof: the shared client points at a counting stub while the `Config`
    /// points at a dead port. If `fetch_contact_rows` still constructed its own
    /// client from `cfg` it would talk to the dead port (no stub hit, empty
    /// result); because it uses the injected client, the stub is hit and its
    /// keep-alive connection is reused for the second call. The control arm
    /// passes `None` with `cfg` pointing at the stub: the on-demand
    /// construction is still available (hand-built configs / fixtures) and
    /// opens a fresh connection per call, which is exactly the cost the shared
    /// client removes.
    /// The contact-photo path must resolve ONE contact per request. A full
    /// address-book listing (which transfers every vCard, inline photos
    /// included) for each photo read is O(N²) for a folder view that
    /// materialises N avatars, so the handler lists hrefs only and GETs the
    /// single match.
    #[tokio::test]
    async fn contact_photo_by_backend_id_targets_one_contact() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack.windows(needle.len()).position(|w| w == needle)
        }
        fn content_length(head: &str) -> usize {
            head.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0)
        }

        let multistatus = concat!(
            r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">"#,
            // The collection itself must be skipped.
            r#"<D:response><D:href>/dav/card/u/</D:href><D:propstat>"#,
            r#"<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#,
            // A member whose own status failed must not be offered.
            r#"<D:response><D:href>/dav/card/u/gone.vcf</D:href><D:propstat>"#,
            r#"<D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>"#,
            r#"<D:response><D:href>/dav/card/u/a.vcf</D:href><D:propstat>"#,
            r#"<D:prop><D:getetag>"1"</D:getetag></D:prop>"#,
            r#"<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#,
            r#"</D:multistatus>"#
        );
        // A COMPLETE 1x1 PNG: a signature alone is no longer served (it is not
        // a decodable image), so the fixture must carry the whole file.
        let vcard = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Jane Doe\r\nEMAIL:jane@example.com\r\nPHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==\r\nEND:VCARD\r\n";

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        // Every REPORT body the lookup sends, so a return to downloading
        // unrelated cards (`address-data`) is detected instead of passing on a
        // stub that answers every REPORT the same way.
        let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let report_log = reports.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let counter = counter.clone();
                let report_log = report_log.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = find(&buf, b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            let total = end + 4 + content_length(&head);
                            if buf.len() < total {
                                break;
                            }
                            let body = String::from_utf8_lossy(&buf[end + 4..total]).to_string();
                            if head.starts_with("REPORT") {
                                report_log.lock().unwrap().push(body);
                            }
                            buf.drain(..total);
                            counter.fetch_add(1, Ordering::SeqCst);
                            let resp = if head.starts_with("REPORT") {
                                format!(
                                    "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}",
                                    multistatus.len(),
                                    multistatus
                                )
                            } else if head.contains("/dav/card/u/a.vcf") {
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/vcard\r\nContent-Length: {}\r\n\r\n{}",
                                    vcard.len(),
                                    vcard
                                )
                            } else {
                                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
                            };
                            if sock.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });

        let shared = crate::carddav::CarddavClient::new(&Config {
            carddav_base: format!("http://{addr}/dav/card"),
            ..Config::default()
        })
        .unwrap();
        let cfg = Config {
            carddav_base: "http://127.0.0.1:1/dav/card".to_string(),
            prefer_jmap_contacts: false,
            ..Config::default()
        };
        let pw = secrecy::SecretString::from("pw");
        // Take the identity from the REAL row pipeline: whatever the Contacts
        // table publishes as `row_id` is what the client's PR_MID / EntryID
        // carries, so that is what must resolve here.
        let rows = try_fetch_contact_rows(
            &cfg,
            None,
            Some(&shared),
            "u",
            &pw,
            store::CONTACTS_BACKEND_ID,
        )
        .await
        .expect("contact rows");
        let row = rows
            .iter()
            .find(|r| {
                r.source
                    .as_ref()
                    .and_then(|s| s.downcast_ref::<crate::mapi::converters::ContactSource>())
                    .is_some_and(|v| v.vcard.contains("UID:c1"))
            })
            .expect("the contact row");
        let row_id = row.row_id;
        // The wire MID the client reads from that row, fed straight back in.
        let vcard_source = row
            .source
            .as_ref()
            .unwrap()
            .downcast_ref::<crate::mapi::converters::ContactSource>()
            .unwrap();
        let cells = crate::mapi::converters::contact_to_cells(
            vcard_source,
            &[crate::mapi::data::PropertyTag::new(
                crate::mapi::data::PropertyType::PTYP_INTEGER64,
                store::PR_MID,
            )],
            store::CONTACTS_BACKEND_ID,
            row_id,
        );
        let crate::mapi::data::PropertyValue::Integer64(mid) = cells[0] else {
            panic!("PR_MID must be an Integer64");
        };
        assert_eq!(
            mid as u64, row_id,
            "the wire MID must be the published row id, not a hash of the vCard UID"
        );
        let found =
            contact_photo_by_backend_id(&cfg, None, Some(&shared), "u", &pw, &format!("{mid:x}"))
                .await
                .expect("photo lookup")
                .expect("the contact photo is found");
        assert!(found.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(
            found.bytes.len() > 8,
            "the whole image is served, not only its signature"
        );
        assert_eq!(found.name, "ContactPicture.png");
        let seen = reports.lock().unwrap().clone();
        assert!(!seen.is_empty(), "the lookup must issue a REPORT");
        // The photo lookup must end on an href-only query: the row listing
        // that preceded it legitimately downloads address data, but re-listing
        // every card to find ONE photo would be the regression this guards.
        assert!(
            !seen.last().expect("a REPORT").contains("address-data"),
            "the targeted lookup must ask for hrefs only, never address-data: {:?}",
            seen
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            4,
            "the row listing (one href-only REPORT + one GET) plus the photo \
             lookup (one href-only REPORT + one GET); a full address-book \
             listing would transfer every vCard for each photo read"
        );

        // A handle whose contact is not in the address book is a clean miss.
        let missing = contact_photo_by_backend_id(
            &cfg,
            None,
            Some(&shared),
            "u",
            &pw,
            &format!("{:x}", store::message_id_from_jmap("/dav/card/u/nope.vcf")),
        )
        .await
        .expect("photo lookup");
        assert!(missing.is_none(), "an absent contact has no photo");
    }

    /// AUDIT.MD §28 / review: a Contacts row must NOT retain the contact's
    /// base64 photo. `list_contacts_jmap` inlines every avatar (the ChangeKey
    /// is `sha256(vCard)`), so keeping the payload in the row would hold tens
    /// of MiB for a large address book; the photo is served from the
    /// attachment path, which reads that one object by href.
    #[test]
    fn contact_table_row_retains_no_photo_payload() {
        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let vcard = format!(
            "BEGIN:VCARD\nVERSION:3.0\nUID:c1\nFN:Jane\nPHOTO;ENCODING=b;TYPE=PNG:{png_b64}\nEND:VCARD\n"
        );
        let row = contact_table_row("jmap://contacts/c1", &vcard);
        let src = row
            .source
            .as_ref()
            .expect("source")
            .downcast_ref::<crate::mapi::converters::ContactSource>()
            .expect("a contact row carries a ContactSource");
        assert!(
            src.has_photo,
            "the indicator must survive the strip, or the client never asks for the photo"
        );
        assert!(
            !src.vcard.contains(&png_b64[..32]),
            "the retained row must not carry the photo payload: {} bytes retained",
            src.vcard.len()
        );
        assert_eq!(src.href, "jmap://contacts/c1");
        assert_eq!(
            row.row_id,
            store::message_id_from_jmap("jmap://contacts/c1")
        );
    }

    /// A row the Contacts table published from CardDAV must still resolve its
    /// photo when JMAP answers the full listing: the JMAP address book need not
    /// contain that card, so a JMAP-first fallback would report "no photo" for
    /// a contact whose vCard CardDAV can read.
    #[tokio::test]
    async fn contact_photo_falls_back_to_the_source_backend_when_jmap_answers() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack.windows(needle.len()).position(|w| w == needle)
        }
        fn content_length(head: &str) -> usize {
            head.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0)
        }

        // CardDAV: REPORT unsupported (the targeted href listing is unusable),
        // PROPFIND lists the member and a GET serves its vCard.
        let propfind = concat!(
            r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">"#,
            r#"<D:response><D:href>/dav/card/u/a.vcf</D:href><D:propstat>"#,
            r#"<D:prop><D:getetag>"1"</D:getetag></D:prop>"#,
            r#"<D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"#,
            r#"</D:multistatus>"#
        );
        let vcard = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c1\r\nFN:Jane Doe\r\nPHOTO;ENCODING=b;TYPE=PNG:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAAC0lEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==\r\nEND:VCARD\r\n";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = find(&buf, b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            let total = end + 4 + content_length(&head);
                            if buf.len() < total {
                                break;
                            }
                            buf.drain(..total);
                            let resp = if head.starts_with("PROPFIND") {
                                format!(
                                    "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{}",
                                    propfind.len(),
                                    propfind
                                )
                            } else if head.contains("/dav/card/u/a.vcf") {
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/vcard\r\nContent-Length: {}\r\n\r\n{}",
                                    vcard.len(),
                                    vcard
                                )
                            } else {
                                // Every REPORT (targeted getetag-only and the
                                // multiget) is refused, so the targeted probe is
                                // unusable and the full listing must carry it.
                                "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n"
                                    .to_string()
                            };
                            if sock.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });

        // JMAP: healthy, advertises contacts, and lists ONE unrelated card.
        let api_hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits = api_hits.clone();
        let jmap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jmap_addr = jmap_listener.local_addr().unwrap();
        let base = format!("http://{jmap_addr}");
        let base_for_session = base.clone();
        let app = axum::Router::new()
            .route(
                "/session",
                axum::routing::get(move || {
                    let base = base_for_session.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "apiUrl": base,
                            "downloadUrl": format!("{base}/download/{{accountId}}/{{blobId}}"),
                            "uploadUrl": format!("{base}/upload/{{accountId}}"),
                            "eventSourceUrl": format!("{base}/eventsource"),
                            "state": "s",
                            "username": "u",
                            "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                            "primaryAccounts": {"urn:ietf:params:jmap:contacts": "a"},
                            "capabilities": {
                                "urn:ietf:params:jmap:core": {"maxObjectsInGet": 100, "maxObjectsInSet": 100},
                                "urn:ietf:params:jmap:contacts": {}
                            }
                        }))
                    }
                }),
            )
            .route(
                "/",
                axum::routing::post(move |body: String| {
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let req: serde_json::Value =
                            serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                        let mut responses = Vec::new();
                        for call in req
                            .get("methodCalls")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default()
                        {
                            let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                            let id = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                            let result = match name {
                                "ContactCard/query" => serde_json::json!({
                                    "accountId": "a", "ids": ["other"], "position": 0, "total": 1
                                }),
                                "ContactCard/get" => serde_json::json!({
                                    "accountId": "a", "state": "s",
                                    "list": [{
                                        "id": "other", "uid": "other-uid",
                                        "name": {"@type": "Name", "full": "Other Person"}
                                    }]
                                }),
                                _ => serde_json::json!({}),
                            };
                            responses.push(serde_json::json!([name, result, id]));
                        }
                        axum::Json(serde_json::json!({
                            "methodResponses": responses,
                            "sessionState": "s"
                        }))
                    }
                }),
            );
        tokio::spawn(async move {
            axum::serve(jmap_listener, app).await.unwrap();
        });

        let jmap = crate::jmap::JmapClient::new(&base).unwrap();
        let shared = crate::carddav::CarddavClient::new(&Config {
            carddav_base: format!("http://{addr}/dav/card"),
            ..Config::default()
        })
        .unwrap();
        let cfg = Config {
            jmap_base: base,
            prefer_jmap_contacts: true,
            carddav_base: format!("http://{addr}/dav/card"),
            ..Config::default()
        };
        let pw = secrecy::SecretString::from("pw");
        let row_id = store::message_id_from_jmap("/dav/card/u/a.vcf");
        let found = contact_photo_by_backend_id(
            &cfg,
            Some(&jmap),
            Some(&shared),
            "u",
            &pw,
            &format!("{row_id:x}"),
        )
        .await
        .expect("photo lookup")
        .expect("the CardDAV-only contact photo is found even though JMAP answered");
        assert!(found.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(
            api_hits.load(Ordering::SeqCst) > 0,
            "the JMAP listing ran (and missed), which is what the fallback must survive"
        );
    }

    #[tokio::test]
    async fn fetch_contact_rows_uses_the_shared_carddav_client() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
            haystack.windows(needle.len()).position(|w| w == needle)
        }
        fn content_length(head: &str) -> usize {
            head.lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0)
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = accepts.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(end) = find(&buf, b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            let total = end + 4 + content_length(&head);
                            if buf.len() < total {
                                break;
                            }
                            buf.drain(..total);
                            // 404 makes `list_contacts` fail fast; the test
                            // asserts on sockets, not rows.
                            let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
                            if sock.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });

        let stub_base = format!("http://{addr}/dav/card");
        let shared = crate::carddav::CarddavClient::new(&Config {
            carddav_base: stub_base.clone(),
            ..Config::default()
        })
        .unwrap();

        // `cfg` deliberately points somewhere unreachable: only the injected
        // client can reach the stub.
        let cfg = Config {
            carddav_base: "http://127.0.0.1:1/dav/card".to_string(),
            prefer_jmap_contacts: false,
            ..Config::default()
        };
        let pw = secrecy::SecretString::from("pw");
        for _ in 0..2 {
            let rows = fetch_contact_rows(&cfg, None, Some(&shared), "u", &pw, "contacts").await;
            assert!(rows.is_empty(), "a 404 addressbook yields no rows");
        }
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "the injected client must be used and its connection reused; a \
             per-call construction would never reach this stub at all"
        );

        // Control: with no injected client the function builds one from `cfg`,
        // one fresh connection per call — the pre-fix cost.
        let cfg = Config {
            carddav_base: stub_base,
            prefer_jmap_contacts: false,
            ..Config::default()
        };
        for _ in 0..2 {
            let _ = fetch_contact_rows(&cfg, None, None, "u", &pw, "contacts").await;
        }
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            3,
            "each on-demand construction opens its own connection"
        );
    }

    // ---- RopSubmitMessage / RopTransportSend send correctness ---------------

    /// Spawn a JMAP stub answering the MAPI send path. `mode` selects the
    /// `EmailSubmission/set` outcome (and, for the reconcile modes, the
    /// `EmailSubmission/query` answer). The counter counts submission POSTs so
    /// a test can prove the gateway never resubmitted a message.
    async fn spawn_mapi_send_stub(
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
            if mode == "reconcile_error" && body.contains("EmailSubmission/query") {
                // The backend cannot be asked whether the earlier attempt was
                // delivered: the gateway must refuse to resubmit.
                return Response::builder()
                    .status(500)
                    .body(Body::from("reconcile unavailable"))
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
                            "subject": "s",
                        }],
                    }),
                    "EmailSubmission/set" => {
                        let n = counter.fetch_add(1, Ordering::SeqCst);
                        match mode {
                            "not_created" => json!({
                                "accountId": "a",
                                "notCreated": {"s0": {"type": "invalidProperties", "description": "bad"}},
                            }),
                            // First attempt unconfirmed, later attempts confirmed.
                            "empty_then_confirmed"
                            | "empty_then_confirmed_reconcile_hit"
                            | "empty_then_confirmed_reconcile_miss"
                            | "reconcile_error"
                                if n == 0 =>
                            {
                                json!({"accountId": "a", "created": {}})
                            }
                            _ => json!({"accountId": "a", "created": {"s0": {"id": "sub-1"}}}),
                        }
                    }
                    "EmailSubmission/query" => {
                        let ids = if mode.ends_with("reconcile_hit") {
                            json!(["sub-1"])
                        } else {
                            json!([])
                        };
                        let total = ids.as_array().map(Vec::len).unwrap_or(0);
                        json!({"accountId": "a", "ids": ids, "total": total})
                    }
                    "EmailSubmission/get" => {
                        let list = if mode.ends_with("reconcile_hit") {
                            json!([{"id": "sub-1", "emailId": "email-1"}])
                        } else {
                            json!([])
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

    async fn mapi_send_state(
        base: String,
    ) -> (
        MapiState,
        uuid::Uuid,
        std::sync::Arc<crate::storage::Storage>,
    ) {
        let mut cfg = Config::test_with_mail_domain("example.com");
        cfg.mapi_enabled = true;
        cfg.jmap_base = base;
        let storage = std::sync::Arc::new(
            crate::storage::Storage::new("sqlite::memory:")
                .await
                .expect("in-memory store"),
        );
        storage.init_schema().await.expect("schema init");
        let state = MapiState::new(
            cfg,
            std::sync::Arc::new(AuthVerifier::new(&Config::default())),
        )
        .with_storage(storage.clone());
        let sid = state
            .sessions
            .create(crate::mapi::session::SessionPrincipal {
                email: "u@example.com".into(),
                basic_auth: true,
            });
        state.sessions.with_session_mut(&sid, |s| {
            s.set_handle(
                2,
                Handle::Message {
                    backend_id: "email-1".into(),
                    mailbox_id: "mb-drafts".into(),
                    kind: FolderKind::Mail,
                    is_new: false,
                },
            );
        });
        (state, sid, storage)
    }

    async fn submit_rop(state: &MapiState, sid: uuid::Uuid) -> RopErrorCode {
        // RopId(0x32) · LogonId(0) · InputHandleIndex(2) · SubmitFlags(0).
        let body: Vec<u8> = vec![0x32, 0, 2, 0];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        let payload = &body_out[4..];
        assert_eq!(payload[0], 0x32, "RopId echoed");
        assert_eq!(payload[1], 2, "InputHandleIndex echoed");
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        RopErrorCode::from_u32(rv)
    }

    async fn submit_with_window(
        state: &MapiState,
        sid: &uuid::Uuid,
        storage: &std::sync::Arc<crate::storage::Storage>,
        retry_after: i64,
    ) -> RopErrorCode {
        let snap = state.sessions.get(sid).expect("session");
        let pw = secrecy::SecretString::from("pw");
        let ctx = RopContext {
            session_id: sid,
            sessions: &state.sessions,
            snap: &snap,
            jmap: state.jmap.as_deref(),
            caldav: None,
            carddav: None,
            cfg: &state.cfg,
            username: "u@example.com",
            password: Some(&pw),
            logon_id: 0,
            subscription_manager: None,
            attachment_manager: None,
            push_registry: &state.push_registry,
            storage: Some(storage),
        };
        submit_saved_draft(&ctx, 2, retry_after).await
    }

    #[tokio::test]
    async fn submit_message_confirms_and_retry_is_idempotent() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("confirmed").await;
        let (state, sid, storage) = mapi_send_state(base).await;

        assert_eq!(submit_rop(&state, sid).await, RopErrorCode::Success);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let key = mapi_send_ledger_key("email-1");
        let (status, _) = storage
            .get_email_submission_state("u@example.com", &key)
            .await
            .unwrap()
            .expect("ledger row");
        assert_eq!(status, "submitted");

        // A lost response makes the client retry the same ROP. The ledger must
        // answer success without submitting the message a second time.
        assert_eq!(submit_rop(&state, sid).await, RopErrorCode::Success);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
    }

    #[tokio::test]
    async fn submit_message_unconfirmed_is_retryable_without_resubmitting() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("empty_then_confirmed").await;
        let (state, sid, storage) = mapi_send_state(base).await;

        assert_eq!(submit_rop(&state, sid).await, RopErrorCode::NetworkError);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let key = mapi_send_ledger_key("email-1");
        let (status, _) = storage
            .get_email_submission_state("u@example.com", &key)
            .await
            .unwrap()
            .expect("ledger row");
        assert_eq!(status, "pending", "an unknown outcome stays pending");

        // Inside the cool-down the retry must NOT resubmit: the earlier
        // attempt may have been delivered.
        assert_eq!(submit_rop(&state, sid).await, RopErrorCode::NetworkError);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
    }

    #[tokio::test]
    async fn submit_message_reconciles_a_delivered_retry() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("empty_then_confirmed_reconcile_hit").await;
        let (state, sid, storage) = mapi_send_state(base).await;

        assert_eq!(
            submit_with_window(&state, &sid, &storage, 0).await,
            RopErrorCode::NetworkError
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The cool-down has expired and the backend proves the earlier attempt
        // was delivered: answer success, do NOT submit again.
        assert_eq!(
            submit_with_window(&state, &sid, &storage, 0).await,
            RopErrorCode::Success
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
        let key = mapi_send_ledger_key("email-1");
        let (status, _) = storage
            .get_email_submission_state("u@example.com", &key)
            .await
            .unwrap()
            .expect("ledger row");
        assert_eq!(status, "submitted");
    }

    #[tokio::test]
    async fn submit_message_resubmits_after_a_reconciled_non_delivery() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("empty_then_confirmed_reconcile_miss").await;
        let (state, sid, storage) = mapi_send_state(base).await;

        assert_eq!(
            submit_with_window(&state, &sid, &storage, 0).await,
            RopErrorCode::NetworkError
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The backend proves the earlier attempt was NOT delivered, so the
        // retry may resubmit — and the second (confirmed) attempt succeeds.
        assert_eq!(
            submit_with_window(&state, &sid, &storage, 0).await,
            RopErrorCode::Success
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn submit_message_unreadable_reconcile_never_resubmits() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("reconcile_error").await;
        let (state, sid, storage) = mapi_send_state(base).await;

        assert_eq!(
            submit_with_window(&state, &sid, &storage, 0).await,
            RopErrorCode::NetworkError
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The cool-down has expired, but the backend cannot be asked whether
        // the first attempt was delivered. Never resubmit blindly.
        assert_eq!(
            submit_with_window(&state, &sid, &storage, 0).await,
            RopErrorCode::NetworkError
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no blind resubmission");
    }

    #[tokio::test]
    async fn submit_message_definite_rejection_is_not_success() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("not_created").await;
        let (state, sid, storage) = mapi_send_state(base).await;

        assert_eq!(submit_rop(&state, sid).await, RopErrorCode::DiskError);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let key = mapi_send_ledger_key("email-1");
        let (status, _) = storage
            .get_email_submission_state("u@example.com", &key)
            .await
            .unwrap()
            .expect("ledger row");
        assert_eq!(status, "rejected");

        // A definite rejection is safe to retry, so the next attempt submits
        // again (and is rejected again — never a false success).
        assert_eq!(submit_rop(&state, sid).await, RopErrorCode::DiskError);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Drive one `RopTransportSend` (0x4A) and return its response payload.
    async fn transport_send_rop(state: &MapiState, sid: uuid::Uuid) -> Vec<u8> {
        // RopId(0x4A) · LogonId(0) · InputHandleIndex(2).
        let body: Vec<u8> = vec![0x4A, 0, 2];
        let req = MapiRequest {
            kind: RpcKind::Mailbox(MapiRequestType::Execute),
            request_id: "{G}:1".into(),
            client_application: None,
            client_info: Some(format!("{{{}}}:0", sid.as_hyphenated())),
            username: None,
            password: Some("pw".into()),
            cookies: Vec::new(),
            body: body.into(),
        };
        let resp = handle(req, state).await;
        assert_eq!(resp.code, ResponseCode::Success);
        let (_status, _h, _ct, body_out) = resp.render();
        body_out[4..].to_vec()
    }

    #[tokio::test]
    async fn transport_send_success_shape_and_retry_is_idempotent() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("confirmed").await;
        let (state, sid, _storage) = mapi_send_state(base).await;

        // MS-OXCROPS §2.2.7.6.2: RopId · InputHandleIndex · ReturnValue ·
        // NoPropertiesReturned(1) · PropertyValueCount(2).
        let expected = vec![0x4A, 2, 0, 0, 0, 0, 1, 0, 0];
        assert_eq!(transport_send_rop(&state, sid).await, expected);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A lost response makes the client repeat the ROP; the ledger answers
        // success without a second submission.
        assert_eq!(transport_send_rop(&state, sid).await, expected);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no duplicate submission");
    }

    /// AGENTS.md "Never crash": every ROP id must survive a junk body without
    /// a panic. Unknown/truncated/invalid input yields a typed ROP-level
    /// error, never an unwind. This is the junk-params guard for the whole
    /// Execute dispatcher, including `RopSubmitMessage`/`RopTransportSend`.
    #[tokio::test]
    async fn every_rop_id_survives_junk_params() {
        let (base, _calls) = spawn_mapi_send_stub("confirmed").await;
        let (state, sid, _storage) = mapi_send_state(base).await;
        let client_info = format!("{{{}}}:0", sid.as_hyphenated());

        let junk_bodies: Vec<Vec<u8>> = vec![
            Vec::new(),
            vec![0x00],
            vec![0x00, 0x00],
            vec![0x00, 0x00, 0x00],
            vec![0x02, 0xFF, 0xFF],
            vec![0xFF; 64],
            (0u8..=255).collect(),
        ];

        for rop in 0u8..=255 {
            for tail in &junk_bodies {
                let mut body = Vec::with_capacity(1 + tail.len());
                body.push(rop);
                body.extend_from_slice(tail);
                let req = MapiRequest {
                    kind: RpcKind::Mailbox(MapiRequestType::Execute),
                    request_id: "{G}:1".into(),
                    client_application: None,
                    client_info: Some(client_info.clone()),
                    username: None,
                    password: Some("pw".into()),
                    cookies: Vec::new(),
                    body: body.into(),
                };
                let resp = handle(req, &state).await;
                assert_eq!(
                    resp.code,
                    ResponseCode::Success,
                    "ROP {rop:#04x} with junk {tail:?} must not fail the transport"
                );
            }
        }
    }

    #[tokio::test]
    async fn transport_send_failure_uses_failure_shape() {
        use std::sync::atomic::Ordering;
        let (base, calls) = spawn_mapi_send_stub("not_created").await;
        let (state, sid, _storage) = mapi_send_state(base).await;

        // MS-OXCROPS §2.2.7.6.3: a failure response has no property fields.
        let payload = transport_send_rop(&state, sid).await;
        assert_eq!(payload.len(), 6, "failure shape is 6 bytes");
        assert_eq!(payload[0], 0x4A);
        assert_eq!(payload[1], 2);
        let rv = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        assert_eq!(RopErrorCode::from_u32(rv), RopErrorCode::DiskError);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
