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
    RopCopyToSuccess, RopCreateAttachmentRequest, RopCreateAttachmentSuccess,
    RopCreateMessageRequest, RopCreateMessageSuccess, RopDeleteAttachmentRequest,
    RopDeleteAttachmentResponse, RopDeleteMessagesRequest, RopDeleteMessagesResponse,
    RopDeletePropertiesRequest, RopErrorCode, RopErrorResponse, RopGetAttachmentTableRequest,
    RopGetAttachmentTableSuccess, RopGetPropertiesAllRequest, RopGetPropertiesSpecificRequest,
    RopGetStatusRequest, RopGetStreamSizeRequest, RopGetStreamSizeSuccess,
    RopGetValidAttachmentsRequest, RopGetValidAttachmentsSuccess, RopHeader4, RopId,
    RopLogonRequest, RopLogonSuccess, RopMoveCopyMessagesRequest, RopMoveCopyMessagesResponse,
    RopOpenAttachmentRequest, RopOpenAttachmentSuccess, RopOpenMessageRequest,
    RopOpenMessageSuccess, RopOpenStreamRequest, RopOpenStreamSuccess, RopOpenTableRequest,
    RopPartialCompletionResponse, RopPropertyWriteSuccess, RopQueryRowsRequest,
    RopReadRecipientsSuccess, RopReadStreamRequest, RopReadStreamSuccess,
    RopRegisterNotificationResponse, RopReleaseRequest, RopSaveChangesAttachmentRequest,
    RopSaveChangesAttachmentResponse, RopSaveChangesMessageRequest, RopSaveChangesMessageSuccess,
    RopSeekStreamRequest, RopSeekStreamSuccess, RopSetColumnsRequest, RopSetMessageReadFlagRequest,
    RopSetPropertiesRequest, RopSetReadFlagsRequest, RopSetStreamSizeRequest,
    RopSetStreamSizeResponse, RopSubmitMessageRequest, RopSubmitMessageResponse,
    RopTransportSendFailure, RopTransportSendRequest, RopTransportSendSuccess,
    RopWriteStreamRequest, RopWriteStreamSuccess,
};
use crate::mapi::session::{
    FolderKind, Handle, MapiNotificationSink, NT_NEW_MAIL, NotificationScope, PutBufferOutcome,
    PutBufferReject, SessionManager,
};
use crate::mapi::store;
use crate::mapi::transport::{MapiRequest, MapiRequestType, MapiResponse, ResponseCode, RpcKind};
use secrecy::{ExposeSecret, SecretString};

use crate::mapi::fxics::{IcsStreamBuilder, Marker};
use crate::mapi::fxics_apply::{FxUploadCtx, apply_fasttransfer_upload};
use crate::mapi::restrict::{CellForMatcher, SRestriction, restriction_referenced_tags};
use crate::mapi::rops::{
    NamedPropertyName, NamedPropertyNameSpec, RopCopyFolderRequest, RopCopyPropertiesRequest,
    RopCreateBookmarkRequest, RopCreateBookmarkResponse, RopCreateFolderRequest,
    RopDeleteFolderRequest, RopFastTransferDestinationConfigureRequest,
    RopFastTransferDestinationPutBufferRequest, RopFastTransferDestinationPutBufferResponse,
    RopFastTransferSourceCopyFolderRequest, RopFastTransferSourceCopyMessagesRequest,
    RopFastTransferSourceCopyPropertiesRequest, RopFastTransferSourceCopyToRequest,
    RopFastTransferSourceGetBufferRequest, RopFastTransferSourceGetBufferSuccess,
    RopFastTransferSourceOpenResponse, RopFindRowRequest, RopFreeBookmarkRequest,
    RopFreeBookmarkResponse, RopGetNamesFromPropertyIdsRequest, RopGetPerUserLongTermIdsRequest,
    RopGetPerUserLongTermIdsSuccess, RopGetPropertyIdsFromNamesRequest, RopGetReceiveFolderRequest,
    RopGetRulesPermissionsTableRequest, RopGetSearchCriteriaRequest, RopGetSearchCriteriaSuccess,
    RopIdFromLongTermIdSuccess, RopLongTermIdFromIdSuccess, RopModifyPermissionsRequest,
    RopModifyRecipientsRequest, RopModifyRulesRequest, RopMoveFolderRequest, RopNotifyResponse,
    RopOpenEmbeddedMessageRequest, RopPendingResponse, RopQueryNamedPropertiesRequest,
    RopQueryNamedPropertiesSuccess, RopQueryPositionRequest, RopQueryPositionResponse,
    RopReloadCachedInformationRequest, RopResetTableRequest, RopResetTableResponse,
    RopRestrictRequest, RopRestrictResponse, RopSeekRowBookmarkRequest, RopSeekRowBookmarkResponse,
    RopSeekRowFractionalRequest, RopSeekRowFractionalResponse, RopSeekRowRequest,
    RopSeekRowResponse, RopSetCollapseStateRequest, RopSetLocalReplicaMidsetDeletedRequest,
    RopSetSearchCriteriaRequest, RopSortTableRequest, RopSortTableResponse,
    RopSynchronizationAckResponse, RopSynchronizationConfigureRequest,
    RopSynchronizationImportDeletesRequest, RopSynchronizationImportHierarchyChangeRequest,
    RopSynchronizationImportMessageChangeRequest, RopSynchronizationImportMessageMoveRequest,
    RopSynchronizationImportReadStateChangesRequest, RopUpdateDeferredActionMessagesRequest,
    RopWriteAndCommitStreamRequest, SortOrder, decode_header3, decode_header4,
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
    /// EAS use). Kept on the state so a future MAPI surface can persist
    /// gateway-managed blobs; the composition path imports the whole MIME to
    /// Stalwart instead and needs no side store.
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
        crate::carddav::CarddavClient::from_caldav_base(
            &cfg.caldav_base,
            crate::contacts::contact_vcard_body_cap(cfg),
        )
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
    match logon_basic(
        &rop,
        password,
        &state.cfg,
        &state.auth,
        &state.sessions,
        state.jmap.as_deref(),
    )
    .await
    {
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
        LogonOutcome::Failure {
            output_handle_index,
            error,
        } => {
            let mut body = Vec::new();
            RopErrorResponse {
                rop_id: RopId::ROP_LOGON,
                output_handle_index,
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

    let mut ctx = RopContext {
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
        push_registry: &state.push_registry,
        storage: state.storage.as_ref(),
        budget: MAX_EXECUTE_RESPONSE_BYTES,
    };

    // ROP-chain loop: each iteration decodes one RopId plus the surrounding
    // header bytes per its spec, dispatches, and writes the response.
    //
    // Reserve room for the `RopBufferTooSmall` tail (3-byte header + the
    // UNEXECUTED input suffix) so the client receives EVERY byte it must
    // resend. A truncated suffix would drop complete ROPs (and could end
    // inside a write request), so reserve the WHOLE initial suffix up front:
    // the remainder only ever shrinks as ROPs execute, and each ROP clamps its
    // own response to the remaining budget, so the suffix always fits at the
    // break point. If the request body is too large for that to hold (a chain
    // bigger than one response budget), it cannot be continued intact — reject
    // it BEFORE any ROP runs and let the client resend smaller Execute batches.
    let initial_remaining = cur.remaining();
    let tail_reserve = 3usize.saturating_add(initial_remaining);
    if tail_reserve > MAX_EXECUTE_RESPONSE_BYTES.saturating_sub(MIN_ROP_RESPONSE_ALLOWANCE) {
        tracing::warn!(
            body = initial_remaining,
            "Execute body too large to continue intact; rejecting before any ROP runs"
        );
        return MapiResponse::error(ResponseCode::TooLarge, req.request_id);
    }
    let response_limit = MAX_EXECUTE_RESPONSE_BYTES.saturating_sub(tail_reserve);
    let mut processed_any = false;
    let mut budget_exhausted = false;
    while cur.remaining() > 0 {
        // Aggregate bound, checked BEFORE the ROP's own RopId is consumed (so
        // `RequestBuffers` starts at a request boundary). When the budget is
        // spent the chain STOPS here and the unprocessed ROPs are returned to
        // the client in a `RopBufferTooSmall` response ([MS-OXCROPS]
        // §3.2.4.3) — answering an error for a ROP that never ran would be a
        // false failure. The FIRST ROP always runs even if the pre-ROP
        // notifications already filled the budget, so a chain can never make
        // zero progress.
        if processed_any
            && out_body.len().saturating_add(MIN_ROP_RESPONSE_ALLOWANCE) >= response_limit
        {
            budget_exhausted = true;
            break;
        }
        let start = cur.position();
        let rop_id = match cur.take_u8() {
            Ok(b) => RopId::from_u8(b),
            Err(_) => break,
        };
        // Tell the ROP how much it may add, so a single response cannot exceed
        // the aggregate budget on its own.
        ctx.budget = response_limit.saturating_sub(out_body.len());
        let dispatch = execute_one_rop(rop_id, &mut cur, &mut out_body, &ctx).await;
        processed_any = true;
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

    if budget_exhausted {
        // [MS-OXCROPS] §2.2.15.1.1: `RopId(0xFF) · SizeNeeded(2) ·
        // RequestBuffers`. `SizeNeeded` is "the size required for the ROP
        // OUTPUT buffer", so it must not be derived from the unexecuted INPUT
        // byte count (a small request can produce a large response). The exact
        // deferred output size is unknowable without executing the deferred
        // ROPs (which would apply their side effects), and the gateway's own
        // aggregate budget (8 MiB) exceeds what a u16 can express, so report
        // the maximum representable size: a conservative upper bound that can
        // never under-state the buffer the client needs. `RequestBuffers` is
        // the INTACT unexecuted input suffix: the chain reserved room for it
        // up front (and rejected a body too large to continue intact), so it
        // always fits here; the client resends exactly those bytes
        // ([MS-OXCROPS] §3.1.5.1.2).
        let remaining = cur.remaining();
        let available = MAX_EXECUTE_RESPONSE_BYTES
            .saturating_sub(out_body.len())
            .saturating_sub(3);
        let take = available.min(remaining);
        let suffix = cur.span(cur.pos(), cur.pos() + take);
        let size_needed = u16::MAX;
        out_body.push(0xFF);
        out_body.extend_from_slice(&size_needed.to_le_bytes());
        out_body.extend_from_slice(suffix);
    }

    MapiResponse::success(req.request_id, "Execute", None, out_body)
}

/// Aggregate response budget for one `Execute` chain. A single Execute may
/// carry up to 1,024 ROPs, and each ROP's response is bounded only
/// individually; without an aggregate bound a chain of large reads would be
/// retained in memory in full before the response is sent.
pub(crate) const MAX_EXECUTE_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Stop the chain once the remaining budget cannot fit even a small response;
/// otherwise a near-full buffer produces a long run of zero-row successes
/// (5 bytes each) that only delays the `RopBufferTooSmall` continuation.
const MIN_ROP_RESPONSE_ALLOWANCE: usize = 64;

/// Bytes reserved inside the Execute budget for a `RopQueryRows` response's
/// fixed header (`RopId` · handle · return value · Origin · RowCount) so the
/// encoded rows fit under [`MAX_EXECUTE_RESPONSE_BYTES`].
const QUERY_ROWS_HEADER_ALLOWANCE: usize = 32;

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
    push_registry: &'a std::sync::Arc<crate::jmap_push::PushMonitorRegistry>,
    storage: Option<&'a std::sync::Arc<crate::storage::Storage>>,
    /// Bytes this ROP may add to the Execute response before the aggregate
    /// budget is spent ([`MAX_EXECUTE_RESPONSE_BYTES`] minus what earlier ROPs
    /// already emitted). A ROP that can choose how much to return (QueryRows)
    /// clamps its output to this so ONE ROP can never blow the budget.
    budget: usize,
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
        RopId::ROP_QUERY_COLUMNS_ALL => rop_arm_rop_query_columns_all(rop_id, cur, out, ctx).await,
        RopId::ROP_ABORT => rop_arm_rop_abort(rop_id, cur, out, ctx).await,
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
            rop_arm_rop_public_folder_is_ghosted(rop_id, cur, out, ctx).await
        }
        RopId::ROP_OPEN_EMBEDDED_MESSAGE => {
            rop_arm_rop_open_embedded_message(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_SPOOLER => rop_arm_rop_set_spooler(rop_id, cur, out, ctx).await,
        RopId::ROP_SPOOLER_LOCK_MESSAGE => {
            rop_arm_rop_spooler_lock_message(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_ADDRESS_TYPES => rop_arm_rop_get_address_types(rop_id, cur, out, ctx).await,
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
        RopId::ROP_PROGRESS => rop_arm_rop_progress(rop_id, cur, out, ctx).await,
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
        RopId::ROP_GET_PER_USER_GUID => rop_arm_rop_get_per_user_guid(rop_id, cur, out, ctx).await,
        RopId::ROP_READ_PER_USER_INFORMATION => {
            rop_arm_rop_read_per_user_information(rop_id, cur, out, ctx).await
        }
        RopId::ROP_WRITE_PER_USER_INFORMATION => {
            rop_arm_rop_write_per_user_information(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_READ_FLAGS => rop_arm_rop_set_read_flags(rop_id, cur, out, ctx).await,
        RopId::ROP_COPY_PROPERTIES => rop_arm_rop_copy_properties(rop_id, cur, out, ctx).await,
        RopId::ROP_GET_RECEIVE_FOLDER_TABLE => {
            rop_arm_rop_get_receive_folder_table(rop_id, cur, out, ctx).await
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
            rop_arm_rop_get_transport_folder(rop_id, cur, out, ctx).await
        }
        RopId::ROP_OPTIONS_DATA => rop_arm_rop_options_data(rop_id, cur, out, ctx).await,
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
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_IMPORT_HIERARCHY_CHANGE => {
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_IMPORT_DELETES => {
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_BEGIN => {
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_CONTINUE => {
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_END => {
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_MOVE => {
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_SET_PROPERTIES_NO_REPLICATE => {
            rop_arm_rop_set_properties_no_replicate(rop_id, cur, out, ctx).await
        }
        RopId::ROP_DELETE_PROPERTIES_NO_REPLICATE => {
            rop_arm_rop_delete_properties_no_replicate(rop_id, cur, out, ctx).await
        }
        RopId::ROP_GET_STORE_STATE => rop_arm_rop_get_store_state(rop_id, cur, out, ctx).await,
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
            rop_arm_rop_synchronization_upload(rop_id, cur, out, ctx).await
        }
        RopId::ROP_RESET_TABLE => rop_arm_rop_reset_table(rop_id, cur, out, ctx).await,
        RopId::ROP_SYNCHRONIZATION_GET_TRANSFER_STATE => {
            rop_arm_rop_synchronization_get_transfer_state(rop_id, cur, out, ctx).await
        }
        RopId::ROP_FREE_BOOKMARK => rop_arm_rop_free_bookmark(rop_id, cur, out, ctx).await,
        RopId::ROP_TELL_VERSION => rop_arm_rop_tell_version(rop_id, cur, out, ctx).await,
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
        RopId::ROP_FAST_TRANSFER_DESTINATION_PUT_BUFFER_EXTENDED => {
            rop_arm_rop_fast_transfer_destination_put_buffer(rop_id, cur, out, ctx).await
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
        let (backend_id, mailbox_id, kind) = match resolve_open_message_backend(
            sessions,
            session_id,
            req.input_handle_index,
            req.message_id,
            jmap,
            username,
            password,
        )
        .await
        {
            Ok(resolved) => resolved,
            Err(code) => {
                // A backend failure while resolving the id is retryable: a
                // false `NotFound` would make the client drop a live message.
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.output_handle_index,
                    return_value: code,
                }
                .encode(out);
                return Ok(());
            }
        };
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
        ..
    } = *ctx;
    {
        // ┬¦2.2.15.3.1: LogonId + InputHandleIndex
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _ = RopReleaseRequest::decode(cur)?;
        sessions.with_session_mut(session_id, |s| s.free_handle(input_handle_index));
        // If the freed index was a registered notification sink, drop it too so
        // its broadcast receiver is released (mirrors the spec's RopRelease
        // tearing down the notification Server object installed by
        // RopRegisterNotification; no-op for ordinary handle indices). When
        // that sink carried a NewMail push-monitor lease, dropping it releases
        // the mailbox reference, so the last registration tears the SSE
        // connection down instead of leaking it (audit gap #11 teardown). The
        // lease is RAII, so this path and every other sink drop are identical.
        sessions
            .notifications()
            .unregister(session_id, input_handle_index);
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
        // A client-created search folder has a synthetic FID that is not a
        // JMAP mailbox id, so the backend resolver would answer NotFound for
        // the very FID `RopCreateFolder` returned. Resolve it from the
        // session's search-folder registry FIRST and clone the handle (its
        // criteria and snapshot travel with it).
        let search_handle = sessions
            .with_session_mut(session_id, |s| {
                s.handles.values().find_map(|h| match h {
                    Handle::SearchFolder { folder_id, .. } if *folder_id == req.folder_id => {
                        Some(h.clone())
                    }
                    _ => None,
                })
            })
            .unwrap_or(None);
        let target = if search_handle.is_some() {
            None
        } else {
            resolve_open_folder_target(jmap, password, username, req.folder_id, input_handle).await
        };
        // Install the output handle pointing at the resolved folder.
        if let Some(handle) = search_handle {
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(h4.output_handle_index, handle);
            });
            crate::mapi::rops::RopOpenFolderSuccess {
                output_handle_index: h4.output_handle_index,
                return_value: RopErrorCode::Success,
                has_rules: 0,
                is_ghosted: 0,
            }
            .encode(out);
        } else if let Some(backend_id) = target {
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
        // A search folder's contents table is built by running its persisted
        // criteria across the folders in scope ([MS-OXCFOLD] §2.2.1.4).
        let search_spec = sessions
            .with_handle(session_id, h4.input_handle_index, |h| match h {
                Handle::SearchFolder {
                    restriction,
                    folder_ids,
                    search_flags,
                    criteria_set,
                    snapshot,
                    criteria_generation,
                    folder_id,
                    population_started,
                    populated,
                    stopped,
                    ..
                } => Some((
                    restriction.clone(),
                    folder_ids.clone(),
                    *search_flags,
                    *criteria_set,
                    snapshot.clone(),
                    *criteria_generation,
                    *folder_id,
                    *population_started,
                    *populated,
                    *stopped,
                )),
                _ => None,
            })
            .flatten();
        let search_restriction = search_spec.as_ref().map(|(r, ..)| r.clone());

        // Hierarchy and contents tables are FAIL-CLOSED: a backend failure
        // must never be acknowledged as an empty or partial snapshot (ROADMAP
        // P0 item 6). The caller sees a typed `DiskError` and retries instead
        // of Outlook caching a truncated folder.
        let (rows, total, kind, page_source) = if rop_id == RopId::ROP_GET_HIERARCHY_TABLE {
            // Hierarchy table: enumerate JMAP mailboxes (and the synthetic
            // Calendar/Contacts folders) for the principal.
            let (Some(jc), Some(pw)) = (jmap, password) else {
                tracing::warn!("MAPI hierarchy table requested without a JMAP backend/credentials");
                RopErrorResponse {
                    rop_id,
                    output_handle_index: h4.output_handle_index,
                    return_value: RopErrorCode::DiskError,
                }
                .encode(out);
                return Ok(());
            };
            // `query_all_mailboxes` walks `Mailbox/query` in pages bounded by
            // the server's `maxObjectsInGet`, so a hierarchy larger than one
            // page is still served completely; a partial walk is an error.
            let mailboxes = match jc.query_all_mailboxes(username, pw).await {
                Ok(ml) => ml.mailboxes,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "JMAP Mailbox/query for the MAPI hierarchy table failed"
                    );
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: h4.output_handle_index,
                        return_value: RopErrorCode::DiskError,
                    }
                    .encode(out);
                    return Ok(());
                }
            };
            let mut rows = mailboxes
                .into_iter()
                .map(|mbx| {
                    let bid = mbx.id.clone().unwrap_or_default();
                    let row_id = store::folder_id_from_backend(&bid);
                    let cells: Vec<crate::mapi::data::PropertyValue> = Vec::new();
                    // Synthesize Calendar/Contacts rows (JMAP has no
                    // mailbox for those — CalDAV/CardDAV own them) so
                    // the hierarchy table exposes them as folders. For
                    // mail mailboxes we stash the JmapMailbox for lazy
                    // cell materialisation.
                    let source: std::sync::Arc<dyn std::any::Any + Send + Sync> =
                        std::sync::Arc::new(mbx);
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
            // A folder-id hash collision would silently merge two mailboxes'
            // contents under one row id. Detect it and fail closed rather than
            // serve a hierarchy that drops a folder.
            let mut seen_ids = std::collections::HashSet::with_capacity(rows.len());
            if rows.iter().any(|r| !seen_ids.insert(r.row_id)) {
                tracing::error!("MAPI hierarchy table folder-id collision");
                RopErrorResponse {
                    rop_id,
                    output_handle_index: h4.output_handle_index,
                    return_value: RopErrorCode::DiskError,
                }
                .encode(out);
                return Ok(());
            }
            let total = rows.len() as u64;
            (rows, total, FolderKind::Mail, None)
        } else if let Some((
            restriction,
            folder_ids,
            search_flags,
            criteria_set,
            snapshot,
            criteria_generation,
            folder_id,
            _,
            _,
            stopped,
        )) = search_spec
        {
            // Search folder: execute the persisted criteria across the folders
            // in scope. A search folder with no criteria yet is simply empty
            // (not an error); a backend failure is a typed DiskError.
            //
            // The MATCH SET is materialised here, not left to the table's
            // resettable `restriction`: `RopResetTable` clears that restriction
            // and restores `total = rows.len()`, so storing every candidate in
            // scope would expose non-matching messages after a reset.
            if !criteria_set {
                (Vec::new(), 0, FolderKind::Mail, None)
            } else if search_flags & SEARCH_FLAG_STATIC != 0 && snapshot.is_some() {
                // §3.2.5.4: a static search keeps the rows it first populated,
                // even after a STOP (the STOP only cancels an initial
                // population that has not completed).
                let rows = snapshot.unwrap_or_default();
                let total = rows.len() as u64;
                (rows, total, FolderKind::Mail, None)
            } else if stopped {
                // A STOP received before the search populated the table
                // cancels it; do not run it now.
                (Vec::new(), 0, FolderKind::Mail, None)
            } else {
                // Record that the initial population has STARTED, so a STOP
                // arriving while the backend search runs is distinguishable
                // from one that preceded it.
                sessions.with_session_mut(session_id, |s| {
                    if let Some(Handle::SearchFolder {
                        population_started, ..
                    }) = s.handle_mut(h4.input_handle_index)
                    {
                        *population_started = true;
                    }
                });
                let (Some(jc), Some(pw)) = (jmap, password) else {
                    tracing::warn!(
                        "MAPI search folder contents table requested without a JMAP backend/credentials"
                    );
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: h4.output_handle_index,
                        return_value: RopErrorCode::DiskError,
                    }
                    .encode(out);
                    return Ok(());
                };
                match run_search_folder(cfg, jc, username, pw, &folder_ids, search_flags).await {
                    Ok(None) => {
                        // The search was STOPped before it ran against the
                        // backend. Clear the in-progress flag but do NOT mark
                        // the population complete, so GetSearchCriteria does
                        // not report SEARCH_STATE_COMPLETE for a search that
                        // never executed. Serve an empty table.
                        finish_search_population(
                            sessions,
                            session_id,
                            h4.input_handle_index,
                            criteria_generation,
                            folder_id,
                            false,
                        );
                        let rows: Vec<crate::mapi::session::TableRow> = Vec::new();
                        let total = 0;
                        (rows, total, FolderKind::Mail, None)
                    }
                    Ok(Some(rows)) => {
                        // The search ran without holding a lock. A restart
                        // (`SetSearchCriteria` bumps the generation) or a STOP
                        // that landed meanwhile means these rows are no longer
                        // the current result: never publish them.
                        let current = sessions
                            .with_handle(session_id, h4.input_handle_index, |h| match h {
                                Handle::SearchFolder {
                                    criteria_generation: now_generation,
                                    folder_id: now_folder,
                                    criteria_set: now_set,
                                    stopped: now_stopped,
                                    ..
                                } => {
                                    *now_generation == criteria_generation
                                        && *now_folder == folder_id
                                        && *now_set
                                        && !*now_stopped
                                }
                                _ => false,
                            })
                            .unwrap_or(false);
                        if !current {
                            finish_search_population(
                                sessions,
                                session_id,
                                h4.input_handle_index,
                                criteria_generation,
                                folder_id,
                                false,
                            );
                            RopErrorResponse {
                                rop_id,
                                output_handle_index: h4.output_handle_index,
                                return_value: RopErrorCode::Busy,
                            }
                            .encode(out);
                            return Ok(());
                        }
                        let keep = filtered_indices(&rows, &[], &restriction, FolderKind::Mail, "");
                        let mut rows: Vec<crate::mapi::session::TableRow> = keep
                            .into_iter()
                            .filter_map(|i| rows.get(i).cloned())
                            .collect();
                        if search_flags & SEARCH_FLAG_STATIC != 0 {
                            // Serve the RETAINED snapshot (first-wins); a
                            // refused adoption means a restart won the race, so
                            // the open must not publish an empty table.
                            let Some(adopted) = adopt_static_search_snapshot(
                                sessions,
                                session_id,
                                h4.input_handle_index,
                                criteria_generation,
                                folder_id,
                                rows,
                            ) else {
                                finish_search_population(
                                    sessions,
                                    session_id,
                                    h4.input_handle_index,
                                    criteria_generation,
                                    folder_id,
                                    false,
                                );
                                RopErrorResponse {
                                    rop_id,
                                    output_handle_index: h4.output_handle_index,
                                    return_value: RopErrorCode::Busy,
                                }
                                .encode(out);
                                return Ok(());
                            };
                            rows = adopted;
                            finish_search_population(
                                sessions,
                                session_id,
                                h4.input_handle_index,
                                criteria_generation,
                                folder_id,
                                true,
                            );
                        }
                        if search_flags & SEARCH_FLAG_STATIC == 0 {
                            finish_search_population(
                                sessions,
                                session_id,
                                h4.input_handle_index,
                                criteria_generation,
                                folder_id,
                                true,
                            );
                        }
                        let total = rows.len() as u64;
                        (rows, total, FolderKind::Mail, None)
                    }
                    Err(code) => {
                        finish_search_population(
                            sessions,
                            session_id,
                            h4.input_handle_index,
                            criteria_generation,
                            folder_id,
                            false,
                        );
                        RopErrorResponse {
                            rop_id,
                            output_handle_index: h4.output_handle_index,
                            return_value: code,
                        }
                        .encode(out);
                        return Ok(());
                    }
                }
            }
        } else {
            // Contents table: enumerate the messages in the parent folder.
            // Calendar/Contacts are CalDAV/CardDAV-backed, not JMAP, so
            // serve them even when JMAP is unconfigured (the synthetic
            // folder ids bypass the JMAP mailbox set entirely).
            match parent_kind {
                FolderKind::Calendar => {
                    let Some(pw) = password else {
                        RopErrorResponse {
                            rop_id,
                            output_handle_index: h4.output_handle_index,
                            return_value: RopErrorCode::DiskError,
                        }
                        .encode(out);
                        return Ok(());
                    };
                    // A CalDAV outage must not look like an empty calendar
                    // (ROADMAP P0 item 6): fail closed so Outlook retries.
                    match try_fetch_calendar_rows(cfg, caldav, username, pw, &parent_backend).await
                    {
                        Ok(rows) => {
                            let total = rows.len() as u64;
                            (rows, total, FolderKind::Calendar, None)
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "CalDAV query for the MAPI calendar contents table failed"
                            );
                            // A table above the configured ceiling is a
                            // permanent condition, not a retryable outage.
                            let return_value =
                                if e.downcast_ref::<CalendarTableTooLarge>().is_some() {
                                    RopErrorCode::NotEnoughMemory
                                } else {
                                    RopErrorCode::DiskError
                                };
                            RopErrorResponse {
                                rop_id,
                                output_handle_index: h4.output_handle_index,
                                return_value,
                            }
                            .encode(out);
                            return Ok(());
                        }
                    }
                }
                FolderKind::Contacts => {
                    let Some(pw) = password else {
                        RopErrorResponse {
                            rop_id,
                            output_handle_index: h4.output_handle_index,
                            return_value: RopErrorCode::DiskError,
                        }
                        .encode(out);
                        return Ok(());
                    };
                    match try_fetch_contact_rows(cfg, jmap, carddav, username, pw, &parent_backend)
                        .await
                    {
                        Ok(rows) => {
                            let total = rows.len() as u64;
                            (rows, total, FolderKind::Contacts, None)
                        }
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                "address book read for the MAPI contacts contents table failed"
                            );
                            RopErrorResponse {
                                rop_id,
                                output_handle_index: h4.output_handle_index,
                                return_value: RopErrorCode::DiskError,
                            }
                            .encode(out);
                            return Ok(());
                        }
                    }
                }
                FolderKind::Mail => {
                    let (Some(jc), Some(pw)) = (jmap, password) else {
                        tracing::warn!(
                            mailbox_id = %parent_backend,
                            "MAPI mail contents table requested without a JMAP backend/credentials"
                        );
                        RopErrorResponse {
                            rop_id,
                            output_handle_index: h4.output_handle_index,
                            return_value: RopErrorCode::DiskError,
                        }
                        .encode(out);
                        return Ok(());
                    };
                    if parent_backend.is_empty() {
                        RopErrorResponse {
                            rop_id,
                            output_handle_index: h4.output_handle_index,
                            return_value: RopErrorCode::NotFound,
                        }
                        .encode(out);
                        return Ok(());
                    }
                    match open_email_contents_page(cfg, jc, username, pw, &parent_backend).await {
                        Ok((rows, source)) => {
                            let total = source.source_total;
                            (rows, total, FolderKind::Mail, Some(source))
                        }
                        Err(code) => {
                            RopErrorResponse {
                                rop_id,
                                output_handle_index: h4.output_handle_index,
                                return_value: code,
                            }
                            .encode(out);
                            return Ok(());
                        }
                    }
                }
                // The mailbox root has no messages; an empty contents table
                // is the truthful answer (it is not a backend failure), so
                // keep the historical success-with-zero-rows behaviour.
                FolderKind::Root => (Vec::new(), 0, FolderKind::Root, None),
            }
        };
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                h4.output_handle_index,
                Handle::Table {
                    kind,
                    parent_handle: h4.input_handle_index as i16,
                    parent_backend_id: parent_backend.clone(),
                    is_hierarchy: rop_id == RopId::ROP_GET_HIERARCHY_TABLE,
                    is_contents: rop_id == RopId::ROP_GET_CONTENTS_TABLE,
                    column_set: Vec::new(),
                    rows,
                    window_start: 0,
                    page_source,
                    cursor: 0,
                    total,
                    restriction: search_restriction.clone().unwrap_or_default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                    collapse_state: Vec::new(),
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
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    column_set, rows, ..
                }) = s.handle_mut(input_handle_index)
                {
                    *column_set = req.property_tags;
                    // Invalidate the per-row cached cells so the next QueryRows
                    // re-materialises against the new column set. The cached
                    // `source` is retained for exactly that reason.
                    for r in rows.iter_mut() {
                        r.cells.clear();
                    }
                    RopErrorCode::Success
                } else {
                    // [MS-OXCTABL] §3.2.5.1: RopSetColumns is valid only on a
                    // Table object.
                    RopErrorCode::NoSupport
                }
            })
            .unwrap_or(RopErrorCode::NotFound);
        if return_value == RopErrorCode::Success {
            crate::mapi::rops::RopSetColumnsSuccess {
                input_handle_index,
                return_value,
                table_status: 0,
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id: RopId::ROP_SET_COLUMNS,
                output_handle_index: input_handle_index,
                return_value,
            }
            .encode(out);
        }
    }
    Ok(())
}

/// Materialise a table row's cells for `column_set` from its retained backend
/// source. The source is RETAINED (not consumed): `RopSetColumns` clears
/// `cells`, and a table whose source had been dropped would then serve a row
/// with no property values for the new column set. The `Arc` is shared with
/// the table handle, so retention costs no copy.
fn materialise_table_row(
    r: &mut crate::mapi::session::TableRow,
    cs: &[crate::mapi::data::PropertyTag],
    pk: FolderKind,
    mailbox_id: &str,
) {
    if !r.cells.is_empty() || cs.is_empty() {
        return;
    }
    let Some(src) = r.source.as_ref() else {
        return;
    };
    if let Some(e) = src.downcast_ref::<crate::jmap::JmapEmail>() {
        r.cells = store::email_to_cells(e, cs, pk, mailbox_id);
    } else if let Some(m) = src.downcast_ref::<crate::jmap::JmapMailbox>() {
        r.cells = store::mailbox_to_cells(m, cs);
    } else if let Some(a) = src.downcast_ref::<crate::jmap::JmapAttachment>() {
        // Attachment-table row: row_id is the PR_ATTACH_NUM (a u32
        // reinterpreted as u64).
        let num = u32::try_from(r.row_id).unwrap_or(0);
        r.cells = store::attachment_to_cells(a, num, cs);
    } else if let Some(cp) = src.downcast_ref::<crate::mapi::session::ContactPhotoAttachment>() {
        let num = u32::try_from(r.row_id).unwrap_or(0);
        r.cells = store::contact_photo_to_cells(cp, num, cs);
    } else if let Some(c) = src.downcast_ref::<crate::calendar::CalendarItem>() {
        r.cells = crate::mapi::converters::calendar_to_cells(c, cs, mailbox_id, r.row_id);
    } else if let Some(rr) = src.downcast_ref::<RuleRowSource>() {
        r.cells = crate::mapi::rules::rule_to_cells(&rr.rule, cs);
    } else if let Some(pm) = src.downcast_ref::<PermissionRowSource>() {
        r.cells = permission_row_cells(pm, cs);
    } else if let Some(v) = src.downcast_ref::<crate::mapi::converters::ContactSource>() {
        r.cells = crate::mapi::converters::contact_to_cells(v, cs, mailbox_id, r.row_id);
    } else if let Some(sr) = src.downcast_ref::<SearchRowSource>() {
        // A search row spans several folders, so its cells render against the
        // message's OWN mailbox (PR_PARENT_FOLDER_ID/PR_ENTRYID), not the
        // search folder. Without this arm a search row materialised no cells
        // and `QueryRows` emitted only the row flag.
        r.cells = store::email_to_cells(
            &sr.email,
            cs,
            FolderKind::Mail,
            sr.mailbox_ids.first().map(String::as_str).unwrap_or(""),
        );
    }
}

/// Serialise one `PropertyRow`: a flag byte followed by the per-column value
/// bytes (no tag prefix — the column order echoes the SetColumns request).
/// A row carrying a property ERROR (e.g. the stream-only
/// `PR_ATTACH_DATA_BIN` of a contact photo) uses the `FlaggedPropertyRow`
/// variant ([MS-OXCDATA] §2.8.1.2) so the client sees the error instead of a
/// zero-length value.
fn encode_table_row(
    buf: &mut Vec<u8>,
    r: &crate::mapi::session::TableRow,
    cs: &[crate::mapi::data::PropertyTag],
) {
    let flagged = row_needs_flagged(&r.cells, cs);
    buf.push(u8::from(flagged));
    for (tag, cell) in cs.iter().zip(r.cells.iter()) {
        if flagged {
            encode_flagged_cell(buf, tag, cell, r);
        } else {
            encode_cell_for_row(buf, tag, cell, r);
        }
    }
}

/// True when the table has no restriction (the empty AND matches every row).
fn table_unrestricted(restriction: &SRestriction) -> bool {
    matches!(restriction, SRestriction::And(v) if v.is_empty())
}

/// Map a table cursor onto the index of the raw row it names in the ACTIVE
/// view: an unrestricted table indexes `rows` directly (offset by the loaded
/// window), a restricted one indexes the filtered subset — the same indexing
/// `RopQueryRows` advances. Bookmark and collapse-state resolution MUST use
/// this, or a restricted table pins the wrong message.
fn table_cursor_row_index(
    rows: &[crate::mapi::session::TableRow],
    cursor: usize,
    window_start: u64,
    column_set: &[crate::mapi::data::PropertyTag],
    restriction: &SRestriction,
    kind: FolderKind,
    mailbox_id: &str,
) -> Option<usize> {
    if table_unrestricted(restriction) {
        let rel = usize::try_from((cursor as u64).saturating_sub(window_start)).ok()?;
        (rel < rows.len()).then_some(rel)
    } else {
        filtered_indices(rows, column_set, restriction, kind, mailbox_id)
            .get(cursor)
            .copied()
    }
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
        budget,
        ..
    } = *ctx;
    {
        // §2.2.5.4.1: LogonId + InputHandleIndex + QueryRowsFlags(1)
        // + ForwardRead(1) + RowCount(2 LE)
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopQueryRowsRequest::decode(cur)?;

        // Decide whether the requested window has to be fetched from JMAP
        // before taking the write lock. `RowCount` is a MAXIMUM, so the
        // response may legally serve fewer rows than requested.
        let shape = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Table {
                    cursor,
                    restriction,
                    sort_orders,
                    page_source,
                    ..
                } => Some((
                    *cursor as u64,
                    table_unrestricted(restriction),
                    sort_orders.is_empty(),
                    page_source.is_some(),
                )),
                _ => None,
            })
            .flatten();
        let Some((cursor, unrestricted, unsorted, paged)) = shape else {
            // [MS-OXCTABL] §3.2.5.5: RopQueryRows is valid only on a table.
            // A non-table handle is `ecNotSupported`, and the failure response
            // is the 6-byte envelope — a zero-row success would tell the client
            // an unrelated object has an empty table.
            RopErrorResponse {
                rop_id: RopId::ROP_QUERY_ROWS,
                output_handle_index: input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        };

        let fetch_result = if !unrestricted || !unsorted {
            // A restriction or sort order is evaluated over the WHOLE row
            // set; materialise it first (bounded by the configured drain
            // ceiling, and a typed error if that is exceeded).
            if paged {
                drain_table_source(ctx, input_handle_index).await
            } else {
                Ok(())
            }
        } else if paged {
            let want = u64::from(req.row_count).min(MAPI_QUERY_ROWS_MAX as u64);
            if want == 0 {
                Ok(())
            } else {
                ensure_table_window(ctx, input_handle_index, cursor, cursor.saturating_add(want))
                    .await
            }
        } else {
            Ok(())
        };
        if let Err(code) = fetch_result {
            // [MS-OXCROPS] §2.2.5.4.3: a failed QueryRows is the 6-byte
            // `RopId · InputHandleIndex · ReturnValue` envelope, NOT a success
            // body carrying a non-zero ReturnValue (that would leave the
            // Origin/RowCount bytes to be parsed as the next ROP).
            RopErrorResponse {
                rop_id: RopId::ROP_QUERY_ROWS,
                output_handle_index: input_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }

        let advance = req.query_rows_flags & 0x01 == 0;
        let outcome = sessions
            .with_session_mut(session_id, |s| {
                let Some(Handle::Table {
                    rows,
                    window_start,
                    cursor,
                    column_set,
                    kind,
                    parent_backend_id,
                    restriction,
                    total,
                    ..
                }) = s.handle_mut(input_handle_index)
                else {
                    return QueryRowsOutcome::NotATable;
                };
                // Borrow the column set / mailbox id in place: this runs on
                // every QueryRows and cloning them per request is pure
                // allocation on the hot path.
                let cs: &[crate::mapi::data::PropertyTag] = column_set;
                let pk = *kind;
                let mailbox_id: &str = parent_backend_id;
                let mut buf = Vec::new();
                let want_limit = usize::from(req.row_count).min(MAPI_QUERY_ROWS_MAX);
                let (served, at_end) = if table_unrestricted(restriction) {
                    // The cursor is an absolute index into the table's view;
                    // map it onto the in-memory window. `ensure_table_window`
                    // guarantees coverage, but a concurrent request could have
                    // replaced the window between the fetch and this lock —
                    // serving rows from the wrong offset would duplicate or
                    // skip messages, so answer a retryable error instead.
                    if (*cursor as u64) < *window_start {
                        return QueryRowsOutcome::Retry;
                    }
                    let rel =
                        usize::try_from((*cursor as u64) - *window_start).unwrap_or(usize::MAX);
                    // `total` is authoritative: never serve rows a concurrent
                    // delete invalidated even if the window still holds them.
                    let remaining = (*total).saturating_sub(*cursor as u64);
                    let want = want_limit
                        .min(usize::try_from(remaining).unwrap_or(usize::MAX))
                        .min(rows.len().saturating_sub(rel));
                    // `RowCount` is a MAXIMUM, so stop early when this ROP has
                    // spent the Execute budget. Each row is encoded into a
                    // SCRATCH buffer first and only appended when it fits, so a
                    // row that would spill past the budget is deferred to the
                    // next Execute instead of overshooting. The FIRST row is
                    // always appended, so a row larger than the whole budget
                    // still makes progress instead of looping forever.
                    let row_budget = budget.saturating_sub(QUERY_ROWS_HEADER_ALLOWANCE);
                    let mut served = 0usize;
                    for r in rows.iter_mut().skip(rel).take(want) {
                        materialise_table_row(r, cs, pk, mailbox_id);
                        let mut scratch = Vec::new();
                        encode_table_row(&mut scratch, r, cs);
                        if buf.len().saturating_add(scratch.len()) > row_budget {
                            // Never append a row past the remaining budget:
                            // that would leave no room for the ROP-continuation
                            // suffix and silently drop the rest of the chain.
                            // An oversized FIRST row cannot be served within
                            // budget at all, so answer a typed error with the
                            // cursor unchanged (retry in a fresh Execute).
                            if served == 0 {
                                return QueryRowsOutcome::TooLarge;
                            }
                            break;
                        }
                        buf.extend_from_slice(&scratch);
                        served += 1;
                    }
                    let next = cursor.saturating_add(served);
                    if advance {
                        *cursor = next;
                    }
                    let at_end = next as u64 >= *total;
                    (u16::try_from(served).unwrap_or(0), at_end)
                } else {
                    // A restriction was applied after a full drain, so the
                    // window starts at 0 and the filtered indices are
                    // absolute.
                    let filtered = filtered_indices(rows, cs, restriction, pk, mailbox_id);
                    let want = want_limit
                        .min(filtered.len().saturating_sub((*cursor).min(filtered.len())));
                    let row_budget = budget.saturating_sub(QUERY_ROWS_HEADER_ALLOWANCE);
                    let mut served = 0usize;
                    for &ix in filtered.iter().skip(*cursor).take(want) {
                        let r = &mut rows[ix];
                        materialise_table_row(r, cs, pk, mailbox_id);
                        let mut scratch = Vec::new();
                        encode_table_row(&mut scratch, r, cs);
                        if buf.len().saturating_add(scratch.len()) > row_budget {
                            // Never append a row past the remaining budget:
                            // that would leave no room for the ROP-continuation
                            // suffix and silently drop the rest of the chain.
                            // An oversized FIRST row cannot be served within
                            // budget at all, so answer a typed error with the
                            // cursor unchanged (retry in a fresh Execute).
                            if served == 0 {
                                return QueryRowsOutcome::TooLarge;
                            }
                            break;
                        }
                        buf.extend_from_slice(&scratch);
                        served += 1;
                    }
                    let next = cursor.saturating_add(served);
                    if advance {
                        *cursor = next;
                    }
                    (u16::try_from(served).unwrap_or(0), next >= filtered.len())
                };
                QueryRowsOutcome::Rows(buf, served, query_rows_origin(req.forward_read, at_end))
            })
            .unwrap_or(QueryRowsOutcome::NotATable);
        match outcome {
            QueryRowsOutcome::Rows(row_data, row_count, origin) => {
                crate::mapi::rops::RopQueryRowsSuccess {
                    input_handle_index,
                    return_value: RopErrorCode::Success,
                    origin,
                    row_count,
                    row_data,
                }
                .encode(out);
            }
            QueryRowsOutcome::Retry => {
                RopErrorResponse {
                    rop_id: RopId::ROP_QUERY_ROWS,
                    output_handle_index: input_handle_index,
                    return_value: RopErrorCode::NetworkError,
                }
                .encode(out);
            }
            QueryRowsOutcome::NotATable => {
                RopErrorResponse {
                    rop_id: RopId::ROP_QUERY_ROWS,
                    output_handle_index: input_handle_index,
                    return_value: RopErrorCode::NoSupport,
                }
                .encode(out);
            }
            QueryRowsOutcome::TooLarge => {
                RopErrorResponse {
                    rop_id: RopId::ROP_QUERY_ROWS,
                    output_handle_index: input_handle_index,
                    return_value: RopErrorCode::NotEnoughMemory,
                }
                .encode(out);
            }
        }
    }
    Ok(())
}

/// `RopCopyToStream` result ([MS-OXCROPS] §2.2.9.9.2/§2.2.9.9.3).
enum CopyToStreamOutcome {
    Success {
        read: u64,
        written: u64,
    },
    /// The destination handle does not exist: the dedicated 0x00000503 buffer.
    NullDestination,
    Error(RopErrorCode),
}

/// The three outcomes of serving a `RopQueryRows` from the table lock.
enum QueryRowsOutcome {
    /// Encoded rows plus the response `RowCount` and `Origin`.
    Rows(Vec<u8>, u16, u8),
    /// The window changed under the request; the client must retry.
    Retry,
    /// The handle is not a table (`ecNotSupported`).
    NotATable,
    /// The first row alone exceeds the remaining Execute budget and cannot be
    /// served without overshooting the `RopBufferTooSmall` continuation room.
    TooLarge,
}

/// [MS-OXCTABL] §2.2.2.5.2: `Origin` is `BOOKMARK_END` once no rows remain in
/// a forward read, `BOOKMARK_BEGINNING` for a backward read at that point, and
/// `BOOKMARK_CURRENT` otherwise.
fn query_rows_origin(forward_read: u8, at_end: bool) -> u8 {
    if !at_end {
        0x01
    } else if forward_read != 0 {
        0x02
    } else {
        0x00
    }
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

/// Enforce `RopGetPropertiesSpecific`/`All`'s `PropertySizeLimit`
/// ([MS-OXCPRPT] §2.2.2.2/§2.2.3.2). A zero limit means "bounded only by the
/// response buffer"; a nonzero limit replaces every value whose ENCODED size
/// exceeds it with `PtypErrorCode`/`NotEnoughMemory` so the client sees a
/// typed error instead of a value it did not ask to receive in full.
fn apply_property_size_limit(
    cells: &mut [crate::mapi::data::PropertyValue],
    tags: &[crate::mapi::data::PropertyTag],
    limit: u16,
) {
    if limit == 0 {
        return;
    }
    let limit = usize::from(limit);
    for (i, cell) in cells.iter_mut().enumerate() {
        // A `Null` cell is NOT zero bytes on the wire: the encoder writes the
        // tag's typed default (a PtypGuid becomes a 16-byte zero GUID), so the
        // per-property limit must be charged that size, not `encoded_size`'s
        // zero. A GUID value therefore stays valid at a limit of 16.
        let size = if matches!(cell, crate::mapi::data::PropertyValue::Null) {
            tags.get(i).map(typed_null_encoded_size).unwrap_or(0)
        } else {
            cell.encoded_size()
        };
        if size > limit {
            *cell =
                crate::mapi::data::PropertyValue::ErrorCode(RopErrorCode::NotEnoughMemory.to_u32());
        }
    }
}

/// Encoded size of the typed default `encode_typed_null` writes for `tag`.
fn typed_null_encoded_size(tag: &crate::mapi::data::PropertyTag) -> usize {
    if tag.property_type == crate::mapi::data::PropertyType::PTYP_INTEGER64
        && matches!(
            tag.property_id,
            crate::mapi::store::PR_FOLDER_ID
                | crate::mapi::store::PR_MID
                | crate::mapi::store::PR_PARENT_FOLDER_ID
        )
    {
        return 8;
    }
    crate::mapi::store::typed_null_for_tag(tag).encoded_size()
}

/// Materialise `tags` as DISTINCT values (one per unique tag) plus a
/// request-order map into them. The caller encodes each requested occurrence
/// BY REFERENCE, so a request that repeats a large body a thousand times does
/// not clone it a thousand times: the value is materialised once and the wire
/// bytes are bounded by [`BoundedProperties::wire_bytes`] before any encoding.
struct BoundedProperties {
    distinct: Vec<crate::mapi::data::PropertyValue>,
    distinct_tags: Vec<crate::mapi::data::PropertyTag>,
    /// For each requested tag, the index into `distinct`.
    positions: Vec<usize>,
    row_id: u64,
}

impl BoundedProperties {
    /// The materialised value for requested tag `i`, if any.
    fn cell(&self, i: usize) -> Option<&crate::mapi::data::PropertyValue> {
        self.positions.get(i).and_then(|p| self.distinct.get(*p))
    }

    fn requested_len(&self) -> usize {
        self.positions.len()
    }

    /// Total wire size of the response, charging every requested occurrence
    /// (a repeated tag costs its size once per occurrence, even though it is
    /// materialised once).
    fn wire_bytes(&self, per_value_overhead: usize) -> usize {
        // Measure each DISTINCT value ONCE. A request may repeat a large
        // string up to u16::MAX times; re-scanning it per occurrence was
        // O(occurrences × len) and could burn gigabytes of UTF-16 iteration
        // for a single bounded request.
        let mut distinct_sizes: Vec<usize> = Vec::with_capacity(self.distinct.len());
        for (i, cell) in self.distinct.iter().enumerate() {
            let size = match cell {
                crate::mapi::data::PropertyValue::Null => self
                    .distinct_tags
                    .get(i)
                    .map(typed_null_encoded_size)
                    .unwrap_or(0),
                cell => cell.encoded_size(),
            };
            distinct_sizes.push(size);
        }
        // Charge every requested occurrence (a repeated tag costs its size once
        // per occurrence, even though it is materialised once).
        (0..self.positions.len()).fold(0usize, |acc, i| {
            let size = self
                .positions
                .get(i)
                .and_then(|p| distinct_sizes.get(*p))
                .copied()
                .unwrap_or(0);
            acc.saturating_add(per_value_overhead).saturating_add(size)
        })
    }
}

async fn materialize_properties_bounded(
    ctx: &RopContext<'_>,
    input_handle_index: u8,
    tags: &[crate::mapi::data::PropertyTag],
) -> Result<BoundedProperties, RopErrorCode> {
    let mut distinct_tags: Vec<crate::mapi::data::PropertyTag> = Vec::new();
    let mut positions: Vec<usize> = Vec::with_capacity(tags.len());
    for tag in tags {
        match distinct_tags.iter().position(|t| t == tag) {
            Some(pos) => positions.push(pos),
            None => {
                positions.push(distinct_tags.len());
                distinct_tags.push(*tag);
            }
        }
    }
    let (distinct, row_id) =
        materialize_handle_properties(ctx, input_handle_index, &distinct_tags).await?;
    Ok(BoundedProperties {
        distinct,
        distinct_tags,
        positions,
        row_id,
    })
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
        let mut bp =
            match materialize_properties_bounded(ctx, input_handle_index, &req.property_tags).await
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
        // carries whichever form was chosen. Applied to the DISTINCT values
        // (duplicates share one materialised value).
        if req.want_unicode == 0 {
            for (tag, cell) in bp.distinct_tags.iter().zip(bp.distinct.iter_mut()) {
                if tag.property_type == crate::mapi::data::PropertyType::PTYP_UNSPECIFIED
                    && let crate::mapi::data::PropertyValue::String(v) = cell
                {
                    *cell = crate::mapi::data::PropertyValue::String8(std::mem::take(v));
                }
            }
        }
        // [MS-OXCPRPT] §2.2.2.2/§2.2.3.2: a value larger than the request's
        // `PropertySizeLimit` (when nonzero) MUST be returned as a
        // `PtypErrorCode` of `NotEnoughMemory`, never as the oversized bytes.
        // Applied BEFORE the budget preflight so a request that repeats a
        // large value with a small limit is charged the substituted (tiny)
        // size, not the original.
        apply_property_size_limit(&mut bp.distinct, &bp.distinct_tags, req.property_size_limit);
        let row = crate::mapi::session::TableRow {
            row_id: bp.row_id,
            cells: Vec::new(),
            source: None,
        };
        let mut buf = Vec::new();
        let flagged = row_needs_flagged(&bp.distinct, &req.property_tags);
        // A single property ROP can otherwise build a response larger than the
        // whole Execute budget (e.g. 4,096 tags each naming a large body).
        // Refuse it as a typed error BEFORE allocating, rather than letting
        // the chain overshoot the bound. The values are encoded by reference
        // (below), so a repeated tag is never cloned.
        let overhead = if flagged { 6 } else { 2 };
        if bp.wire_bytes(overhead) > ctx.budget {
            RopErrorResponse {
                rop_id,
                output_handle_index: input_handle_index,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        for (i, tag) in req.property_tags.iter().enumerate() {
            let Some(cell) = bp.cell(i) else { continue };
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

/// The tag set `RopGetPropertiesAll` returns for a handle: an attachment gets
/// the attachment columns (so `PR_ATTACH_*` render), a FOLDER gets the folder
/// columns (`PR_DISPLAY_NAME`/`PR_CONTAINER_CLASS`, which the message set
/// omits), and every other handle gets the message columns.
fn properties_all_tags(h: &crate::mapi::session::Handle) -> Vec<crate::mapi::data::PropertyTag> {
    match h {
        crate::mapi::session::Handle::Attachment { .. } => store::all_attachment_tags(),
        crate::mapi::session::Handle::Folder { .. } => store::all_folder_tags(),
        _ => store::all_message_tags(),
    }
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
        let req = RopGetPropertiesAllRequest::decode(cur)?;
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
            .with_handle(session_id, input_handle_index, properties_all_tags)
            .unwrap_or_default();
        let mut bp = match materialize_properties_bounded(ctx, input_handle_index, &tags).await {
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
        apply_property_size_limit(&mut bp.distinct, &bp.distinct_tags, req.property_size_limit);
        // Each tagged value carries its own 4-byte tag; bound the whole
        // response against the Execute budget before allocating.
        if bp.wire_bytes(4) > ctx.budget {
            RopErrorResponse {
                rop_id,
                output_handle_index: input_handle_index,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        let row = crate::mapi::session::TableRow {
            row_id: bp.row_id,
            cells: Vec::new(),
            source: None,
        };
        let mut buf = Vec::new();
        // The count MUST match the number of tagged values actually encoded
        // or the client reads the next ROP as the missing values.
        let count = u16::try_from(bp.requested_len().min(tags.len())).unwrap_or(u16::MAX);
        for (i, tag) in tags.iter().enumerate() {
            if let Some(cell) = bp.cell(i) {
                encode_tagged_property_value_row(&mut buf, tag, cell.clone(), &row);
            }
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
                        is_hierarchy: false,
                        is_contents: false,
                        column_set: Vec::new(),
                        rows,
                        window_start: 0,
                        page_source: None,
                        cursor: 0,
                        total,
                        restriction: crate::mapi::restrict::SRestriction::default(),
                        sort_orders: Vec::new(),
                        next_bookmark: 0,
                        collapse_state: Vec::new(),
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
        if kind != FolderKind::Mail {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // A message being composed (saved or not) enumerates its STAGED
        // attachments, so an attachment added by `RopCreateAttachment`
        // appears in the table before the message is first saved.
        if let Some(state) = compose_snapshot(ctx, req.input_handle_index) {
            let rows = state
                .attachments
                .iter()
                .enumerate()
                .map(|(num, att)| {
                    let num = u32::try_from(num).unwrap_or(u32::MAX);
                    crate::mapi::session::TableRow {
                        row_id: u64::from(num),
                        cells: Vec::new(),
                        source: Some(std::sync::Arc::new(att.as_jmap())
                            as std::sync::Arc<dyn std::any::Any + Send + Sync>),
                    }
                })
                .collect::<Vec<_>>();
            let total = rows.len() as u64;
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(
                    req.output_handle_index,
                    Handle::Table {
                        kind: FolderKind::Mail,
                        parent_handle: req.input_handle_index as i16,
                        parent_backend_id: email_id.clone(),
                        is_hierarchy: false,
                        is_contents: false,
                        column_set: Vec::new(),
                        rows,
                        window_start: 0,
                        page_source: None,
                        cursor: 0,
                        total,
                        restriction: crate::mapi::restrict::SRestriction::default(),
                        sort_orders: Vec::new(),
                        next_bookmark: 0,
                        collapse_state: Vec::new(),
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
        if email_id.is_empty() {
            // A message that has never been saved and has no staged state has
            // no attachments. That is an EMPTY table ([MS-OXCROPS] §2.2.4.11),
            // not `NoSupport`: a typed error here made Outlook treat a fresh
            // compose as a broken attachment store.
            sessions.with_session_mut(session_id, |s| {
                s.set_handle(
                    req.output_handle_index,
                    Handle::Table {
                        kind: FolderKind::Mail,
                        parent_handle: req.input_handle_index as i16,
                        parent_backend_id: String::new(),
                        is_hierarchy: false,
                        is_contents: false,
                        column_set: Vec::new(),
                        rows: Vec::new(),
                        window_start: 0,
                        page_source: None,
                        cursor: 0,
                        total: 0,
                        restriction: crate::mapi::restrict::SRestriction::default(),
                        sort_orders: Vec::new(),
                        next_bookmark: 0,
                        collapse_state: Vec::new(),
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
            // A failed account lookup is a backend failure, NOT "this message
            // has no attachments" (ROADMAP P0 item 6).
            match jc.get_account_id(username, pw).await {
                Ok(account_id) if !account_id.is_empty() => {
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
                                    // Stash the JmapAttachment as the row
                                    // source so QueryRows lazily materialises
                                    // attachment_to_cells once SetColumns fixes
                                    // the column set.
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
                Ok(_) => AttachFetch::Failed,
                Err(e) => {
                    tracing::warn!(error = %e, "JMAP account lookup (GetAttachmentTable) failed");
                    AttachFetch::Failed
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
                    is_hierarchy: false,
                    is_contents: false,
                    column_set: Vec::new(),
                    rows,
                    window_start: 0,
                    page_source: None,
                    cursor: 0,
                    total,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                    collapse_state: Vec::new(),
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
                        owner_handle: h4.input_handle_index,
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
                    owner_handle: h4.input_handle_index,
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
        if kind != FolderKind::Mail {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // A message being composed lists its STAGED attachment ids so the
        // client can open an attachment it just created.
        if let Some(state) = compose_snapshot(ctx, req.input_handle_index) {
            let ids = (0..state.attachments.len())
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                .collect::<Vec<_>>();
            RopGetValidAttachmentsSuccess {
                input_handle_index: req.input_handle_index,
                return_value: RopErrorCode::Success,
                attachment_ids: ids,
            }
            .encode(out);
            return Ok(());
        }
        if email_id.is_empty() {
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
        // [MS-OXCROPS] §2.2.6.11.1: the request carries ClientData(24) when the
        // logon was created WITHOUT `LogonFlags.Private`. Leaving it in the
        // cursor desynchronises every FOLLOWING ROP in the same Execute chain
        // (the next RopId would be read from inside the ClientData).
        let private_logon = sessions
            .with_session_mut(session_id, |s| s.is_private_logon())
            .unwrap_or(false);
        if !private_logon {
            let _client_data = cur.take_bytes(24)?;
        }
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
                        Err(e) => match e.downcast_ref::<crate::jmap::JmapSetError>() {
                            Some(err) if err.is_permission() => RopErrorCode::AccessDenied,
                            Some(err) if err.is_not_found() => RopErrorCode::NotFound,
                            _ => RopErrorCode::DiskError,
                        },
                    }
                }
            }
            (None, _, _) => RopErrorCode::NotFound, // no JMAP backend configured
            (_, None, _) => RopErrorCode::AccessDenied, // no credentials
            (_, _, None) => RopErrorCode::NotFound, // message handle not bound
        };
        // ResponseHandleIndex echoes the request's ResponseHandleIndex
        // (MS-OXCROPS ┬¦2.2.6.11.2), NOT the InputHandleIndex used to
        // identify the message. A SUCCESS response carries the mandatory
        // `ReadStatusChanged` byte (2.2.6.11.2); the failure buffer does not.
        if outcome == RopErrorCode::Success {
            crate::mapi::rops::RopSetMessageReadFlagSuccess {
                response_handle_index,
                return_value: outcome,
                read_status_changed: 0,
                logon_id: 0,
                client_data: [0u8; 24],
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id,
                output_handle_index: response_handle_index,
                return_value: outcome,
            }
            .encode(out);
        }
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

/// Commit a composed message.
///
/// JMAP cannot patch a stored Email's content (RFC 8621 §4.6), so the staged
/// state is serialised to RFC 5322 and `Email/import`ed as a NEW message; the
/// previous draft (when the handle was already saved) is destroyed only after
/// the import has been confirmed AND the backend read-back proves every
/// attachment part survived. The handle is then re-pointed at the new email,
/// and the new MAPI message id is returned so the client follows it.
///
/// A lost `Email/import` response is reconciled by `Message-ID` before a
/// retry, so a retry cannot import a second copy.
async fn save_composed_message(
    input_handle_index: u8,
    backend_id: &str,
    mailbox_id: &str,
    is_new: bool,
    dirty_body: Option<(Vec<u8>, crate::mapi::data::PropertyTag)>,
    ctx: &RopContext<'_>,
) -> (RopErrorCode, u64) {
    let RopContext {
        session_id,
        sessions,
        jmap,
        username,
        password,
        cfg,
        ..
    } = *ctx;
    if let Err(code) = ensure_compose(ctx, input_handle_index).await {
        return (code, 0);
    }
    // Apply the staged body stream, then take a snapshot to work on without
    // holding the session lock across backend I/O. This happens BEFORE any
    // backend check so a failed save (no backend, expired credentials) keeps
    // the bytes the client already wrote instead of dropping them.
    let (mut state, rtf_failed) = {
        let dirty = dirty_body.map(|(bytes, tag)| (bytes, tag.property_id, tag.property_type));
        sessions
            .with_session_mut(session_id, |s| {
                let compose = s.compose_mut(input_handle_index);
                let mut failed = false;
                if let Some((bytes, id, ptype)) = dirty {
                    if id == store::PR_RTF_COMPRESSED {
                        failed = compose.set_rtf_body(&bytes).is_err();
                    } else {
                        compose.set_body(id == store::PR_BODY_HTML, bytes, ptype);
                    }
                }
                compose.dirty = true;
                (compose.clone(), failed)
            })
            .unwrap_or_else(|| (crate::mapi::compose::ComposeMessage::new(), false))
    };
    if rtf_failed {
        // A malformed MS-OXRTFCP stream is a client error, not a backend one;
        // report it without importing anything (the stage stays retryable).
        tracing::warn!("cannot decode a client-written PR_RTF_COMPRESSED body stream");
        return (RopErrorCode::InvalidParameter, 0);
    }
    let (Some(jc), Some(pw)) = (jmap, password) else {
        return if jmap.is_none() {
            (RopErrorCode::NotFound, 0)
        } else {
            (RopErrorCode::AccessDenied, 0)
        };
    };
    let account_id = jc
        .get_account_id(username, pw)
        .await
        .ok()
        .unwrap_or_default();
    if account_id.is_empty() {
        return (RopErrorCode::NotFound, 0);
    }

    let target_mailbox = if !mailbox_id.is_empty() {
        mailbox_id.to_string()
    } else {
        resolve_drafts_mailbox(jc, &account_id, username, pw).await
    };
    if target_mailbox.is_empty() {
        // Without a mailbox the import would address nothing; fail retryably
        // rather than create a message that belongs to no folder.
        return (RopErrorCode::NotFound, 0);
    }

    // Load the bytes of any attachment that is still only a backend blob.
    let max_att = cfg.max_attachment_bytes();
    for att in &mut state.attachments {
        if att.data.is_some() {
            continue;
        }
        let Some(blob_id) = att.blob_id.clone() else {
            // A staged attachment whose bytes were never written: import it
            // as an empty part rather than dropping the user's entry.
            att.data = Some(std::sync::Arc::new(Vec::new()));
            continue;
        };
        match jc
            .download_blob_range(&account_id, &blob_id, username, pw, None, max_att)
            .await
        {
            Ok(fetch) if fetch.complete => {
                att.size = Some(fetch.data.len() as u64);
                att.data = Some(std::sync::Arc::new(fetch.data));
            }
            Ok(_) => {
                tracing::warn!(blob_id = %blob_id, "draft attachment exceeded the download budget");
                return (RopErrorCode::NotEnoughMemory, 0);
            }
            Err(e) => {
                tracing::warn!(error = %e, blob_id = %blob_id, "draft attachment download failed");
                return (RopErrorCode::DiskError, 0);
            }
        }
    }
    state.recount();
    let max_compose = cfg.mapi_max_compose_bytes();
    if state.total_attachment_bytes > max_compose {
        tracing::warn!(
            total = state.total_attachment_bytes,
            limit = max_compose,
            "composed message exceeds the attachment budget"
        );
        return (RopErrorCode::NotEnoughMemory, 0);
    }

    let message_id = compose_message_id(&state.generation, username);
    let mime = match state.build_mime(username, &message_id) {
        Ok(mime) => mime,
        Err(e) => {
            tracing::warn!(error = %e, "cannot serialise the composed message");
            return (RopErrorCode::InvalidParameter, 0);
        }
    };
    let blob_id = match jc
        .upload_blob_bytes(&account_id, bytes::Bytes::from(mime), username, pw)
        .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(error = %e, "Blob/upload failed for the composed message");
            return (RopErrorCode::DiskError, 0);
        }
    };

    // A retry after a lost import response adopts the message it already
    // created instead of importing a duplicate.
    let existing = if state.import_attempted {
        match jc
            .find_email_id_by_message_id(&account_id, &target_mailbox, &message_id, username, pw)
            .await
        {
            Ok(found) => found,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "cannot reconcile an unconfirmed draft import; importing a fresh copy"
                );
                None
            }
        }
    } else {
        None
    };
    let mut keywords: Vec<&str> = vec!["$draft"];
    if state.important {
        keywords.push("$important");
    }
    let new_id = match existing {
        Some(id) => id,
        None => {
            sessions.with_session_mut(session_id, |s| {
                if let Some(c) = s.compose.get_mut(&input_handle_index) {
                    c.import_attempted = true;
                }
            });
            let mailboxes = [target_mailbox.clone()];
            match jc
                .import_email_checked(
                    &account_id,
                    &blob_id,
                    &mailboxes,
                    &keywords,
                    None,
                    username,
                    pw,
                )
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    if e.downcast_ref::<crate::jmap::SubmissionUnconfirmed>()
                        .is_some()
                    {
                        // The import may have been applied: keep the
                        // generation so the retry can find it by Message-ID,
                        // and answer a retryable transport error.
                        tracing::warn!(error = %e, "draft import outcome unconfirmed");
                        return (RopErrorCode::NetworkError, 0);
                    }
                    tracing::warn!(error = %e, "Email/import of the composed message failed");
                    sessions.with_session_mut(session_id, |s| {
                        if let Some(c) = s.compose.get_mut(&input_handle_index) {
                            c.import_attempted = false;
                        }
                    });
                    return (RopErrorCode::DiskError, 0);
                }
            }
        }
    };

    // Never acknowledge the save until the backend read-back proves every
    // attachment part survived the import (RFC 8621 §4.7 `Email/import`
    // takes the blob as-is, but a silently dropped part must not be reported
    // as saved).
    let stored_email: Option<crate::jmap::JmapEmail> = match jc
        .get_email(&account_id, &new_id, username, pw, false)
        .await
    {
        Ok(Some(stored)) => {
            if let Err(reason) = verify_imported_message(&state, &stored) {
                tracing::warn!(
                    email_id = %new_id,
                    reason = %reason,
                    "imported draft does not match the composed message; rolling back"
                );
                let _ = jc
                    .destroy_emails(&account_id, std::slice::from_ref(&new_id), username, pw)
                    .await;
                return (RopErrorCode::DiskError, 0);
            }
            Some(stored)
        }
        Ok(None) => {
            tracing::warn!(email_id = %new_id, "imported draft vanished before read-back");
            return (RopErrorCode::DiskError, 0);
        }
        Err(e) => {
            tracing::warn!(error = %e, email_id = %new_id, "read-back of the imported draft failed");
            return (RopErrorCode::DiskError, 0);
        }
    };

    // The new message supersedes the previous draft. A failed cleanup leaves
    // a stale copy but must not fail the save (the content IS persisted).
    if !is_new && !backend_id.is_empty() && backend_id != new_id {
        match jc
            .destroy_emails(&account_id, &[backend_id.to_string()], username, pw)
            .await
        {
            Ok(n) if n > 0 => {}
            Ok(_) => tracing::warn!(
                old_id = %backend_id,
                "superseded draft was not destroyed; a stale copy may remain"
            ),
            Err(e) => tracing::warn!(
                error = %e,
                old_id = %backend_id,
                "destroying the superseded draft failed"
            ),
        }
    }

    // Bcc recipients are kept OUTSIDE the message: the stored MIME is what a
    // submission transmits, so a `Bcc:` header there would disclose every Bcc
    // address to every recipient (RFC 5322 §3.6.3). Recording them against the
    // saved draft's id keeps them visible when the draft is reopened and lets
    // `RopSubmitMessage` put them in the envelope. Best-effort: the message IS
    // saved, and failing the ROP here would make the client retry a save that
    // already happened (a duplicate draft).
    persist_draft_bcc(
        ctx,
        &new_id,
        (!is_new && !backend_id.is_empty() && backend_id != new_id).then_some(backend_id),
        &state,
    )
    .await;

    // Re-point the handle and reset the staged state to the saved message.
    let saved_mid = store::message_id_from_jmap(&new_id);
    sessions.with_session_mut(session_id, |s| {
        if let Some(Handle::Message {
            backend_id: bid,
            mailbox_id: mid,
            is_new: new_flag,
            ..
        }) = s.handle_mut(input_handle_index)
        {
            *bid = new_id.clone();
            *mid = target_mailbox.clone();
            *new_flag = false;
        }
        if let Some(c) = s.compose.get_mut(&input_handle_index) {
            c.initialized = true;
            c.dirty = false;
            c.import_attempted = false;
            c.generation = uuid::Uuid::new_v4().simple().to_string();
            // The attachments now live in the backend. Adopt the READ-BACK
            // parts (not the staged ones) so a later rebuild downloads each
            // part from its stored blob; a staged attachment carries no blob
            // id, and rebuilding from it would import an empty part and
            // silently lose the user's attachment.
            if let Some(stored) = &stored_email
                && let Some(atts) = stored.attachments.as_deref()
            {
                c.attachments = atts
                    .iter()
                    .take(crate::mapi::compose::MAX_COMPOSE_ATTACHMENTS)
                    .enumerate()
                    .map(|(idx, att)| {
                        crate::mapi::compose::ComposeAttachment::from_jmap(
                            u32::try_from(idx).unwrap_or(u32::MAX),
                            att,
                        )
                    })
                    .collect();
            } else {
                c.attachments = state
                    .attachments
                    .iter()
                    .map(|a| crate::mapi::compose::ComposeAttachment {
                        data: None,
                        ..a.clone()
                    })
                    .collect();
            }
            c.next_attach_num = u32::try_from(c.attachments.len()).unwrap_or(u32::MAX);
            c.recount();
        }
    });
    publish_item_modified(ctx.subscription_manager, username, &target_mailbox, &new_id);
    (RopErrorCode::Success, saved_mid)
}

/// The Bcc recipients of a staged composition, in row order, deduplicated by
/// address (a client may stage the same address twice).
fn compose_bcc_recipients(state: &crate::mapi::compose::ComposeMessage) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    state
        .recipients
        .iter()
        .filter(|r| r.recipient_type == crate::mapi::compose::RECIPIENT_BCC)
        .map(|r| r.email.trim())
        .filter(|e| !e.is_empty() && seen.insert(e.to_ascii_lowercase()))
        .map(str::to_string)
        .collect()
}

/// Persist (or clear) the Bcc recipients of a saved MAPI draft, and forget the
/// superseded draft's row. Failures are logged, never fatal: the save already
/// succeeded, and answering an error would make the client re-save.
async fn persist_draft_bcc(
    ctx: &RopContext<'_>,
    draft_id: &str,
    superseded: Option<&str>,
    state: &crate::mapi::compose::ComposeMessage,
) {
    let Some(storage) = ctx.storage else {
        return;
    };
    let bcc = compose_bcc_recipients(state);
    if let Err(e) = storage
        .set_mapi_draft_bcc(ctx.username, draft_id, &bcc)
        .await
    {
        tracing::warn!(error = %e, draft_id, "failed to record the draft's Bcc recipients");
    }
    if let Some(old) = superseded
        && let Err(e) = storage.delete_mapi_draft_bcc(ctx.username, old).await
    {
        tracing::warn!(error = %e, draft_id = %old, "failed to clear the superseded draft's Bcc");
    }
}

/// Prove the backend stored the composed message as it was staged.
///
/// `Email/import` takes the blob as-is, but a server that drops a part, mangles
/// a non-ASCII subject or rewrites an address would otherwise be reported to
/// the client as a successful save — the user would lose data with no error.
/// The comparison is deliberately conservative so a normalising backend never
/// fails a legitimate save:
///  * subject: exact after trimming trailing whitespace (header folding),
///  * To/Cc: the address SETS, case-insensitively (display-name and order
///    normalisation are allowed),
///  * attachments: the (name, content type, size) multiset, plus the `cid` of
///    an inline part when the backend reports one,
///  * Bcc is NOT compared: it is never written to the message (RFC 5322
///    §3.6.3) and is carried by `mapi_draft_bcc` instead.
fn verify_imported_message(
    state: &crate::mapi::compose::ComposeMessage,
    stored: &crate::jmap::JmapEmail,
) -> Result<(), String> {
    let want_subject = state.subject.trim_end();
    let got_subject = stored.subject.as_deref().unwrap_or("").trim_end();
    if want_subject != got_subject {
        return Err(format!(
            "subject {:?} was stored as {:?}",
            want_subject, got_subject
        ));
    }
    verify_imported_recipients("To", &state.to_addrs(), stored.to.as_deref())?;
    verify_imported_recipients("Cc", &state.cc_addrs(), stored.cc.as_deref())?;
    verify_imported_attachments(state, stored)
}

/// Compare a staged recipient list (`Name <addr>` or a bare address) with the
/// backend's address list as a case-insensitive address set.
fn verify_imported_recipients(
    label: &str,
    staged: &[String],
    stored: Option<&[crate::jmap::JmapEmailAddress]>,
) -> Result<(), String> {
    let normalize = |value: &str| -> String {
        let value = value.trim();
        let addr = match (value.rfind('<'), value.rfind('>')) {
            (Some(open), Some(close)) if close > open => &value[open + 1..close],
            _ => value,
        };
        addr.trim().to_ascii_lowercase()
    };
    let want: std::collections::BTreeSet<String> = staged
        .iter()
        .map(|s| normalize(s))
        .filter(|s| !s.is_empty())
        .collect();
    let got: std::collections::BTreeSet<String> = stored
        .unwrap_or_default()
        .iter()
        .filter_map(|a| a.email.as_deref())
        .map(normalize)
        .filter(|s| !s.is_empty())
        .collect();
    if want != got {
        return Err(format!(
            "{label} recipients {:?} were stored as {:?}",
            want, got
        ));
    }
    Ok(())
}

/// Compare the (name, content type, size) multiset of the staged attachments
/// with the stored parts, and the `cid` of every inline part whose stored
/// counterpart reports one (a server that does not expose `cid` must not fail
/// the save).
fn verify_imported_attachments(
    state: &crate::mapi::compose::ComposeMessage,
    stored: &crate::jmap::JmapEmail,
) -> Result<(), String> {
    let got = stored.attachments.as_deref().unwrap_or_default();
    if got.len() != state.attachments.len() {
        return Err(format!(
            "expected {} attachments, backend stored {}",
            state.attachments.len(),
            got.len()
        ));
    }
    let mut remaining: Vec<&crate::jmap::JmapAttachment> = got.iter().collect();
    for want in &state.attachments {
        let want_type = base_content_type(&want.effective_content_type());
        let want_size = want.len();
        let idx = remaining.iter().position(|g| {
            let type_ok = g
                .content_type
                .as_deref()
                .map(base_content_type)
                .map(|t| t == want_type)
                .unwrap_or(want_type.is_empty());
            let name_ok = want.name.is_empty() || g.name.as_deref() == Some(want.name.as_str());
            let size_ok = g.size.map(|s| s == want_size).unwrap_or(true);
            type_ok && name_ok && size_ok
        });
        match idx {
            Some(i) => {
                let part = remaining.swap_remove(i);
                if let (Some(want_cid), Some(got_cid)) =
                    (want.content_id.as_deref(), part.cid.as_deref())
                {
                    let trim = |v: &str| {
                        v.trim()
                            .trim_start_matches('<')
                            .trim_end_matches('>')
                            .to_string()
                    };
                    if trim(want_cid) != trim(got_cid) {
                        return Err(format!(
                            "attachment {:?} content-id {:?} was stored as {:?}",
                            want.name, want_cid, got_cid
                        ));
                    }
                }
            }
            None => {
                return Err(format!(
                    "attachment {:?} ({} bytes, {}) is missing or altered",
                    want.name, want_size, want_type
                ));
            }
        }
    }
    Ok(())
}

/// The type/subtype of a content type, lower-cased, without parameters.
fn base_content_type(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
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
        // Resolve the message handle. A mail message is saved by committing
        // its staged composition (subject, body streams, attachments) as one
        // RFC 5322 document; an already-saved message with nothing staged is
        // an idempotent success echoing its current id, so Outlook's re-save
        // after edits keeps advancing.
        let (backend_id, mailbox_id, is_new, kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message {
                    backend_id,
                    mailbox_id,
                    is_new,
                    kind,
                    ..
                } => (backend_id.clone(), mailbox_id.clone(), *is_new, *kind),
                _ => (String::new(), String::new(), false, FolderKind::Root),
            })
            .unwrap_or((String::new(), String::new(), false, FolderKind::Root));
        if kind != FolderKind::Mail {
            // Calendar/Contacts messages are gateway mirrors of CalDAV/
            // CardDAV objects and are written through EAS/EWS, not here.
            RopSaveChangesMessageSuccess {
                response_handle_index: req.response_handle_index,
                return_value: RopErrorCode::NoSupport,
                input_handle_index: req.input_handle_index,
                message_id: 0,
            }
            .encode(out);
            return Ok(());
        }
        // Take the body content staged by a dirty stream owned by this
        // message (PR_BODY / PR_BODY_HTML). The tag travels with the bytes
        // because it selects the MIME type of the body part — writing an HTML
        // body as `text/plain` (or vice versa) corrupts how every client
        // renders the message.
        let body_stream = take_dirty_stream_bytes(ctx, req.input_handle_index, |tag| {
            store::is_body_stream_tag(tag)
        });
        let compose_dirty = sessions
            .with_session_mut(session_id, |s| {
                s.compose(req.input_handle_index)
                    .is_some_and(|c| c.dirty || !c.initialized)
            })
            .unwrap_or(false);
        let (outcome, saved_mid) =
            if !is_new && body_stream.is_none() && !compose_dirty && !backend_id.is_empty() {
                // Nothing staged: echo the existing message id.
                (
                    RopErrorCode::Success,
                    store::message_id_from_jmap(&backend_id),
                )
            } else {
                save_composed_message(
                    req.input_handle_index,
                    &backend_id,
                    &mailbox_id,
                    is_new,
                    body_stream,
                    ctx,
                )
                .await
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
        cfg,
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
            // A MAPI-created attachment has no backend object yet, so its
            // metadata (name, MIME type, content id, disposition) and even
            // its bytes are STAGED and written into the message MIME by the
            // next `RopSaveChangesMessage`. An attachment that already
            // belongs to a stored Email is immutable (RFC 8621 §4.6), so a
            // property write against it answers the documented
            // `MAPI_E_NO_SUPPORT` instead of promising a change the backend
            // cannot make.
            let (is_new, owner, attach_num, att_kind) = sessions
                .with_handle(session_id, input_handle_index, |h| match h {
                    Handle::Attachment {
                        is_new,
                        owner_handle,
                        attach_num,
                        kind,
                        ..
                    } => (*is_new, *owner_handle, *attach_num, *kind),
                    _ => (false, 0, 0, FolderKind::Root),
                })
                .unwrap_or((false, 0, 0, FolderKind::Root));
            if !is_new || att_kind != FolderKind::Mail {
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
            let staged = store::attachment_set_values_to_patch(&req.property_values);
            if let Err(code) = ensure_compose(ctx, owner).await {
                RopPropertyWriteSuccess {
                    rop_id,
                    handle_index: input_handle_index,
                    return_value: code,
                    problems: staged.problems,
                }
                .encode(out);
                return Ok(());
            }
            let max_att = cfg.max_attachment_bytes();
            let max_compose = cfg.mapi_max_compose_bytes();
            if staged.data.as_ref().is_some_and(|d| d.len() > max_att) {
                RopPropertyWriteSuccess {
                    rop_id,
                    handle_index: input_handle_index,
                    return_value: RopErrorCode::NotEnoughMemory,
                    problems: staged.problems,
                }
                .encode(out);
                return Ok(());
            }
            let over_budget = staged.data.as_ref().is_some_and(|d| {
                sessions
                    .with_session_mut(session_id, |s| {
                        let compose = s.compose_mut(owner);
                        let current = compose
                            .attachment(attach_num)
                            .map_or(0, |a| a.len() as usize);
                        let others = compose.total_attachment_bytes.saturating_sub(current);
                        others.saturating_add(d.len()) > max_compose
                    })
                    .unwrap_or(false)
            });
            if over_budget {
                RopPropertyWriteSuccess {
                    rop_id,
                    handle_index: input_handle_index,
                    return_value: RopErrorCode::NotEnoughMemory,
                    problems: staged.problems,
                }
                .encode(out);
                return Ok(());
            }
            let applied = sessions
                .with_session_mut(session_id, |s| {
                    let compose = s.compose_mut(owner);
                    let Some(entry) = compose.attachment_mut(attach_num) else {
                        return false;
                    };
                    if let Some(name) = staged.name.clone() {
                        entry.name = name;
                    }
                    if let Some(ct) = staged.content_type.clone() {
                        entry.content_type = ct;
                    }
                    if let Some(cid) = staged.content_id.clone() {
                        entry.content_id = Some(cid);
                    }
                    if let Some(d) = staged.disposition.clone() {
                        entry.disposition = Some(d);
                    }
                    if let Some(data) = staged.data {
                        entry.size = Some(data.len() as u64);
                        entry.data = Some(std::sync::Arc::new(data));
                    }
                    let (name, ctype, len) = (
                        entry.name.clone(),
                        entry.effective_content_type(),
                        entry.len(),
                    );
                    compose.recount();
                    compose.dirty = true;
                    if let Some(Handle::Attachment {
                        name: hname,
                        content_type,
                        size,
                        ..
                    }) = s.handles.get_mut(&input_handle_index)
                    {
                        *hname = name;
                        *content_type = ctype;
                        *size = Some(len);
                    }
                    true
                })
                .unwrap_or(false);
            RopPropertyWriteSuccess {
                rop_id,
                handle_index: input_handle_index,
                return_value: if applied {
                    RopErrorCode::Success
                } else {
                    RopErrorCode::NotFound
                },
                problems: staged.problems,
            }
            .encode(out);
            return Ok(());
        }

        let (backend_id, mailbox_id, is_mail) = match target {
            SetPropsTarget::Message {
                backend_id,
                mailbox_id,
                kind,
            } => (backend_id, mailbox_id, kind == FolderKind::Mail),
            _ => (String::new(), String::new(), false),
        };
        let store::PropertyPatch { patch, problems } =
            store::set_values_to_patch(&req.property_values);
        // A Mail message's content properties are STAGED, not patched: JMAP
        // cannot change a stored Email's subject (RFC 8621 §4.6 — Stalwart
        // answers `invalidProperties`), and an unsaved message has no Email
        // at all. The staged values are persisted by the next
        // `RopSaveChangesMessage` with the rest of the composition. Keyword
        // patches (`$seen`, `$flagged`) stay a direct `Email/set` update.
        let mut patch = patch;
        // Stage the subject/importance in LOCALS, not on the compose, until
        // the request is known to succeed. A `SetProperties` that also carries
        // a keyword patch (`$seen`) can be refused by JMAP; writing the subject
        // first left an unreported edit that the next SaveChanges would persist
        // even though this ROP reported failure.
        let mut pending_subject: Option<String> = None;
        let mut pending_important: Option<bool> = None;
        if is_mail {
            let subject = patch.remove("subject");
            let important = patch.remove("keywords/$important");
            if subject.is_some() || important.is_some() {
                if let Err(code) = ensure_compose(ctx, input_handle_index).await {
                    RopPropertyWriteSuccess {
                        rop_id,
                        handle_index: input_handle_index,
                        return_value: code,
                        problems,
                    }
                    .encode(out);
                    return Ok(());
                }
                if let Some(serde_json::Value::String(text)) = subject {
                    pending_subject = Some(text);
                }
                if let Some(value) = important {
                    pending_important = Some(value.as_bool().unwrap_or(false));
                }
            }
        }
        let has_staged = pending_subject.is_some() || pending_important.is_some();
        let return_value: RopErrorCode = match (jmap, password, backend_id.as_str()) {
            (_, _, "") => {
                // An unsaved message has no backend object: its properties
                // are staged below, so the write succeeded.
                if is_mail && has_staged {
                    RopErrorCode::Success
                } else {
                    RopErrorCode::NotFound
                }
            }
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
        // Publish the staged subject/importance ONLY once the request has
        // succeeded: a definite backend refusal leaves the compose untouched,
        // so a later Save cannot persist an edit this ROP did not acknowledge.
        if return_value == RopErrorCode::Success && has_staged {
            sessions.with_session_mut(session_id, |s| {
                let compose = s.compose_mut(input_handle_index);
                if let Some(text) = pending_subject {
                    compose.subject = text;
                    compose.dirty = true;
                }
                if let Some(value) = pending_important {
                    compose.important = value;
                    compose.dirty = true;
                }
            });
        }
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

// ---- Draft composition: staged message + attachment write path -----------
//
// Classic Outlook composes a message by staging state on an open message
// handle (subject via RopSetProperties, body via a writable PR_BODY /
// PR_BODY_HTML stream, attachments via RopCreateAttachment +
// RopOpenStream(PR_ATTACH_DATA_BIN) + RopSaveChangesAttachment) and commits
// it with one RopSaveChangesMessage. JMAP cannot patch a stored Email's
// content (RFC 8621 §4.6), so the commit serialises the staged state to
// RFC 5322 and Email/imports it. The staged state lives in
// `Session::compose`, keyed by the message handle index.

/// Resolve the message handle's staged composition, loading the current
/// content of a stored draft on first use.
///
/// A backend read failure is a retryable `DiskError` (never an empty state):
/// rebuilding a stored draft from an empty state would drop its recipients,
/// body and attachments.
async fn ensure_compose(ctx: &RopContext<'_>, msg_handle: u8) -> Result<(), RopErrorCode> {
    let (backend_id, kind, is_new) = ctx
        .sessions
        .with_handle(ctx.session_id, msg_handle, |h| match h {
            Handle::Message {
                backend_id,
                kind,
                is_new,
                ..
            } => (backend_id.clone(), *kind, *is_new),
            _ => (String::new(), FolderKind::Root, false),
        })
        .unwrap_or((String::new(), FolderKind::Root, false));
    if kind != FolderKind::Mail {
        return Err(RopErrorCode::NoSupport);
    }
    let ready = ctx
        .sessions
        .with_session_mut(ctx.session_id, |s| {
            s.compose(msg_handle).is_some_and(|c| c.initialized)
        })
        .unwrap_or(false);
    if ready {
        return Ok(());
    }
    let mut state = if is_new || backend_id.is_empty() {
        crate::mapi::compose::ComposeMessage::new()
    } else {
        let (Some(jc), Some(pw)) = (ctx.jmap, ctx.password) else {
            return Err(if ctx.jmap.is_none() {
                RopErrorCode::NotFound
            } else {
                RopErrorCode::AccessDenied
            });
        };
        let account_id = jc
            .get_account_id(ctx.username, pw)
            .await
            .ok()
            .unwrap_or_default();
        if account_id.is_empty() {
            return Err(RopErrorCode::NotFound);
        }
        match jc
            .get_email(&account_id, &backend_id, ctx.username, pw, true)
            .await
        {
            Ok(Some(email)) => {
                crate::mapi::compose::ComposeMessage::from_email(&email).map_err(|e| {
                    tracing::warn!(
                        error = %e,
                        email_id = %backend_id,
                        "cannot stage the draft for composition"
                    );
                    RopErrorCode::DiskError
                })?
            }
            Ok(None) => return Err(RopErrorCode::NotFound),
            Err(e) => {
                tracing::warn!(error = %e, email_id = %backend_id, "JMAP get_email (compose) failed");
                return Err(RopErrorCode::DiskError);
            }
        }
    };
    if !is_new && !backend_id.is_empty() {
        seed_draft_bcc(ctx, &backend_id, &mut state).await;
    }
    ctx.sessions.with_session_mut(ctx.session_id, |s| {
        s.compose.entry(msg_handle).or_insert(state);
    });
    Ok(())
}

/// Restore the Bcc recipients recorded for a saved draft into its staged
/// composition, so reopening a draft shows the Bcc rows the user typed
/// (the message itself never carries them — see `persist_draft_bcc`).
async fn seed_draft_bcc(
    ctx: &RopContext<'_>,
    draft_id: &str,
    state: &mut crate::mapi::compose::ComposeMessage,
) {
    let Some(storage) = ctx.storage else {
        return;
    };
    let bcc = match storage.get_mapi_draft_bcc(ctx.username, draft_id).await {
        Ok(bcc) => bcc,
        Err(e) => {
            tracing::warn!(error = %e, draft_id, "cannot read the draft's Bcc recipients");
            return;
        }
    };
    let mut next_row = state
        .recipients
        .iter()
        .map(|r| r.row_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    for addr in bcc {
        let addr = addr.trim();
        if addr.is_empty()
            || state
                .recipients
                .iter()
                .any(|r| r.email.eq_ignore_ascii_case(addr))
        {
            continue;
        }
        state.upsert_recipient(
            next_row,
            crate::mapi::compose::RECIPIENT_BCC,
            String::new(),
            addr.to_string(),
        );
        next_row = next_row.saturating_add(1);
    }
}

/// The staged composition of a message handle, if any.
fn compose_snapshot(
    ctx: &RopContext<'_>,
    msg_handle: u8,
) -> Option<crate::mapi::compose::ComposeMessage> {
    ctx.sessions
        .with_session_mut(ctx.session_id, |s| s.compose(msg_handle).cloned())
        .flatten()
}

/// Wrap freshly materialised bytes in a stream cell.
fn stream_bytes(bytes: Vec<u8>) -> crate::mapi::session::StreamBytes {
    std::sync::Arc::new(parking_lot::RwLock::new(bytes))
}

/// Buffered length of a stream cell (`0` when the bytes are not fetched yet).
fn stream_len(data: &Option<crate::mapi::session::StreamBytes>) -> usize {
    data.as_ref().map(|d| d.read().len()).unwrap_or(0)
}

/// Take the bytes a `RopWriteStream`/`RopSetStreamSize` staged on a dirty
/// stream whose source handle is `source`, when `want` accepts its tag.
fn take_dirty_stream_bytes(
    ctx: &RopContext<'_>,
    source: u8,
    want: impl Fn(&crate::mapi::data::PropertyTag) -> bool,
) -> Option<(Vec<u8>, crate::mapi::data::PropertyTag)> {
    ctx.sessions
        .with_session_mut(ctx.session_id, |s| {
            // Find the first dirty stream matching the request and snapshot its
            // SHARED buffer without taking it: a `RopCloneStream` clone points
            // at the same `Arc`, and [MS-OXCPRPT] §3.2.5.24 requires the bytes
            // stay visible in every Stream object. Emptying the buffer here
            // would leave a clone holding stale/empty data that a later write
            // would commit as if the destination client authored it.
            let mut found: Option<(usize, Vec<u8>, crate::mapi::data::PropertyTag)> = None;
            for h in s.handles.values() {
                if let Handle::Stream {
                    source_handle_index,
                    property_tag,
                    is_dirty,
                    read_only,
                    data,
                    ..
                } = h
                    && is_dirty.load(std::sync::atomic::Ordering::SeqCst)
                    && !*read_only
                    && *source_handle_index == source
                    && want(property_tag)
                    && let Some(cell) = data.as_ref()
                {
                    found = Some((
                        std::sync::Arc::as_ptr(cell) as usize,
                        cell.read().clone(),
                        *property_tag,
                    ));
                    break;
                }
            }
            let (key, bytes, tag) = found?;
            // Clear `is_dirty` on EVERY handle that shares this buffer, so the
            // clone is not committed a second time, and leave the bytes in place
            // so both handles keep seeing the committed content.
            for h in s.handles.values_mut() {
                if let Handle::Stream { is_dirty, data, .. } = h
                    && data.as_ref().map(|d| std::sync::Arc::as_ptr(d) as usize) == Some(key)
                {
                    is_dirty.store(false, std::sync::atomic::Ordering::SeqCst);
                }
            }
            Some((bytes, tag))
        })
        .flatten()
}

/// Message-ID derived from a save generation. The local part is fixed so a
/// retry can recognise its own message; the domain is the sender's.
fn compose_message_id(generation: &str, username: &str) -> String {
    let domain = username
        .rsplit_once('@')
        .map(|(_, d)| d)
        .filter(|d| !d.is_empty() && d.len() <= 255)
        .unwrap_or("exchange-gateway.invalid");
    format!("<sgw.{generation}@{domain}>")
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
        ..
    } = *ctx;
    {
        // §2.2.6.13.1: header-only request (RopId · LogonId ·
        // InputHandleIndex · OutputHandleIndex).
        let h4 = RopHeader4::decode_after_ropid(cur, rop_id)?;
        let req = RopCreateAttachmentRequest {
            input_handle_index: h4.input_handle_index,
            output_handle_index: h4.output_handle_index,
        };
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
        if kind != FolderKind::Mail {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        if let Err(code) = ensure_compose(ctx, req.input_handle_index).await {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }
        let attach_num = sessions
            .with_session_mut(session_id, |s| {
                s.compose_mut(req.input_handle_index).add_attachment()
            })
            .flatten();
        let Some(attach_num) = attach_num else {
            // The per-message attachment ceiling is reached: answer a typed
            // memory error rather than growing the table without bound.
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        };
        sessions.with_session_mut(session_id, |s| {
            s.set_handle(
                req.output_handle_index,
                Handle::Attachment {
                    email_id,
                    mailbox_id,
                    kind: FolderKind::Mail,
                    attach_num,
                    blob_id: String::new(),
                    name: String::new(),
                    content_type: String::new(),
                    size: None,
                    is_new: true,
                    owner_handle: req.input_handle_index,
                },
            );
        });
        RopCreateAttachmentSuccess {
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::Success,
            attachment_id: attach_num,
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
        ..
    } = *ctx;
    {
        // §2.2.6.14.1: RopId · LogonId · InputHandleIndex · AttachmentID(4 LE).
        let _logon = cur.take_u8()?;
        let req = RopDeleteAttachmentRequest::decode_after_ropid(cur)?;
        let kind = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Message { kind, .. } => *kind,
                _ => FolderKind::Root,
            })
            .unwrap_or(FolderKind::Root);
        if kind != FolderKind::Mail {
            RopDeleteAttachmentResponse {
                input_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        if let Err(code) = ensure_compose(ctx, req.input_handle_index).await {
            RopDeleteAttachmentResponse {
                input_handle_index: req.input_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }
        let removed = sessions
            .with_session_mut(session_id, |s| {
                s.compose_mut(req.input_handle_index)
                    .remove_attachment(req.attachment_id)
            })
            .unwrap_or(false);
        RopDeleteAttachmentResponse {
            input_handle_index: req.input_handle_index,
            return_value: if removed {
                RopErrorCode::Success
            } else {
                RopErrorCode::NotFound
            },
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
        cfg,
        ..
    } = *ctx;
    {
        // §2.2.6.15.1: RopId · LogonId · ResponseHandleIndex ·
        // InputHandleIndex · SaveFlags(1).
        let _logon = cur.take_u8()?;
        let req = RopSaveChangesAttachmentRequest::decode_after_ropid(cur)?;
        let (is_new, owner, attach_num, kind) = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Attachment {
                    is_new,
                    owner_handle,
                    attach_num,
                    kind,
                    ..
                } => (*is_new, *owner_handle, *attach_num, *kind),
                _ => (false, 0, 0, FolderKind::Root),
            })
            .unwrap_or((false, 0, 0, FolderKind::Root));
        if kind != FolderKind::Mail {
            RopSaveChangesAttachmentResponse {
                response_handle_index: req.response_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // A JMAP-native attachment is immutable content: re-saving it is an
        // idempotent success (the client sometimes re-saves after a
        // read-only OpenAttachment).
        if !is_new {
            RopSaveChangesAttachmentResponse {
                response_handle_index: req.response_handle_index,
                return_value: RopErrorCode::Success,
            }
            .encode(out);
            return Ok(());
        }
        if let Err(code) = ensure_compose(ctx, owner).await {
            RopSaveChangesAttachmentResponse {
                response_handle_index: req.response_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }
        // Commit whatever the client streamed into PR_ATTACH_DATA_BIN.
        let bytes = take_dirty_stream_bytes(ctx, req.input_handle_index, |tag| {
            tag.property_id == store::PR_ATTACH_DATA_BIN
        });
        let max_att = cfg.max_attachment_bytes();
        let max_compose = cfg.mapi_max_compose_bytes();
        let outcome = sessions
            .with_session_mut(session_id, |s| {
                let compose = s.compose_mut(owner);
                let total_before = compose.total_attachment_bytes;
                let (len, name, ctype) = {
                    let Some(entry) = compose.attachment_mut(attach_num) else {
                        return RopErrorCode::NotFound;
                    };
                    if let Some((data, _tag)) = bytes {
                        if data.len() > max_att {
                            return RopErrorCode::NotEnoughMemory;
                        }
                        let others = total_before.saturating_sub(entry.len() as usize);
                        if others.saturating_add(data.len()) > max_compose {
                            return RopErrorCode::NotEnoughMemory;
                        }
                        entry.size = Some(data.len() as u64);
                        entry.data = Some(std::sync::Arc::new(data));
                    }
                    (
                        entry.len(),
                        entry.name.clone(),
                        entry.effective_content_type(),
                    )
                };
                compose.recount();
                compose.dirty = true;
                if let Some(Handle::Attachment {
                    size,
                    name: hname,
                    content_type,
                    ..
                }) = s.handles.get_mut(&req.input_handle_index)
                {
                    *size = Some(len);
                    if hname.is_empty() {
                        *hname = name;
                    }
                    if content_type.is_empty() {
                        *content_type = ctype;
                    }
                }
                RopErrorCode::Success
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopSaveChangesAttachmentResponse {
            response_handle_index: req.response_handle_index,
            return_value: outcome,
        }
        .encode(out);
    }
    Ok(())
}

/// Owning object resolved from an `OpenStream` input handle.
enum StreamOwner {
    Message(String, String, FolderKind),
    Attachment {
        email_id: String,
        mailbox_id: String,
        kind: FolderKind,
        blob_id: String,
        size: Option<u64>,
        owner_handle: u8,
        attach_num: u32,
    },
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
                    data: Some(stream_bytes(bytes)),
                    known_len: Some(u64::from(len)),
                    cursor: 0,
                    is_dirty: crate::mapi::session::new_dirty_flag(),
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
                    is_dirty: crate::mapi::session::new_dirty_flag(),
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
/// Staged-attachment stream path: a MAPI-created attachment
/// (`RopCreateAttachment`) carries no blob id yet, so its bytes live in the
/// staged composition. The stream is writable so the client can stream the
/// payload in with `RopWriteStream`; `RopSaveChangesAttachment` commits it.
async fn open_staged_attachment_stream(
    rop_id: RopId,
    req: &RopOpenStreamRequest,
    owner_handle: u8,
    attach_num: u32,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        cfg,
        ..
    } = *ctx;
    if let Err(code) = ensure_compose(ctx, owner_handle).await {
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: code,
        }
        .encode(out);
        return Ok(());
    }
    let max_att = cfg.max_attachment_bytes();
    let entry = sessions
        .with_session_mut(session_id, |s| {
            s.compose(owner_handle)
                .and_then(|c| c.attachment(attach_num).cloned())
        })
        .flatten();
    let Some(entry) = entry else {
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::NotFound,
        }
        .encode(out);
        return Ok(());
    };
    let bytes = entry
        .data
        .as_ref()
        .map(|d| d.as_ref().clone())
        .unwrap_or_default();
    if bytes.len() > max_att {
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::NotEnoughMemory,
        }
        .encode(out);
        return Ok(());
    }
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    sessions.with_session_mut(session_id, |s| {
        s.set_handle(
            req.output_handle_index,
            Handle::Stream {
                source_handle_index: req.input_handle_index,
                kind: FolderKind::Mail,
                backend_id: String::new(),
                mailbox_id: String::new(),
                property_tag: req.property_tag,
                data: Some(stream_bytes(bytes)),
                known_len: Some(u64::from(len)),
                cursor: 0,
                is_dirty: crate::mapi::session::new_dirty_flag(),
                read_only: false,
            },
        );
    });
    RopOpenStreamSuccess {
        output_handle_index: req.output_handle_index,
        return_value: RopErrorCode::Success,
        stream_size: len,
    }
    .encode(out);
    Ok(())
}

/// Staged-body stream path for a message that has never been saved: its body
/// lives in the staged composition, and the stream is writable so the client
/// can write it in with `RopWriteStream`.
async fn open_staged_body_stream(
    rop_id: RopId,
    req: &RopOpenStreamRequest,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        cfg,
        ..
    } = *ctx;
    let prop_id = req.property_tag.property_id;
    if !matches!(
        prop_id,
        store::PR_BODY | store::PR_BODY_HTML | store::PR_RTF_COMPRESSED
    ) {
        // Attachment data on an unsaved message has no staged bytes here; the
        // attachment path handles it. Answer the documented "cannot open" error.
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
        return Ok(());
    }
    if let Err(code) = ensure_compose(ctx, req.input_handle_index).await {
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: code,
        }
        .encode(out);
        return Ok(());
    }
    let max_body = cfg.mapi_max_body_bytes;
    let bytes = sessions
        .with_session_mut(session_id, |s| {
            s.compose(req.input_handle_index).map(|c| match prop_id {
                store::PR_BODY => c
                    .body_text
                    .as_ref()
                    .map(|b| b.as_bytes().to_vec())
                    .unwrap_or_default(),
                store::PR_BODY_HTML => c
                    .body_html
                    .as_ref()
                    .map(|b| b.as_bytes().to_vec())
                    .unwrap_or_default(),
                // PR_RTF_COMPRESSED: a writable MS-OXRTFCP stream seeded with
                // the current body so a read-modify-write sees existing content.
                _ => {
                    let raw = crate::mapi::rtf::body_to_rtf(
                        c.body_html.as_deref(),
                        c.body_text.as_deref(),
                    );
                    crate::mapi::rtf::compress(&raw).unwrap_or_default()
                }
            })
        })
        .flatten()
        .unwrap_or_default();
    if bytes.len() > max_body {
        RopErrorResponse {
            rop_id,
            output_handle_index: req.output_handle_index,
            return_value: RopErrorCode::NotEnoughMemory,
        }
        .encode(out);
        return Ok(());
    }
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    sessions.with_session_mut(session_id, |s| {
        s.set_handle(
            req.output_handle_index,
            Handle::Stream {
                source_handle_index: req.input_handle_index,
                kind: FolderKind::Mail,
                backend_id: String::new(),
                mailbox_id: String::new(),
                property_tag: req.property_tag,
                data: Some(stream_bytes(bytes)),
                known_len: Some(u64::from(len)),
                cursor: 0,
                is_dirty: crate::mapi::session::new_dirty_flag(),
                read_only: false,
            },
        );
    });
    RopOpenStreamSuccess {
        output_handle_index: req.output_handle_index,
        return_value: RopErrorCode::Success,
        stream_size: len,
    }
    .encode(out);
    Ok(())
}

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
                    owner_handle,
                    attach_num,
                    ..
                } => StreamOwner::Attachment {
                    email_id: email_id.clone(),
                    mailbox_id: mailbox_id.clone(),
                    kind: *kind,
                    blob_id: blob_id.clone(),
                    size: *size,
                    owner_handle: *owner_handle,
                    attach_num: *attach_num,
                },
                _ => StreamOwner::Other,
            })
            .unwrap_or(StreamOwner::Other);
        // Contacts: stream the contact photo bytes directly. The photo is
        // resolved from the contact vCard (no JMAP blob), so the bytes are
        // materialised here and carried on the read-only Stream handle.
        if let StreamOwner::Attachment {
            email_id,
            kind: FolderKind::Contacts,
            ..
        } = &owner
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
        if let StreamOwner::Attachment {
            email_id,
            mailbox_id,
            kind: FolderKind::Mail,
            blob_id,
            size: att_size,
            ..
        } = &owner
            && !email_id.is_empty()
            && !blob_id.is_empty()
            && req.property_tag.property_id == store::PR_ATTACH_DATA_BIN
            && req.property_tag.property_type == crate::mapi::data::PropertyType::PTYP_BINARY
        {
            return open_attachment_blob_stream(
                rop_id,
                &req,
                email_id,
                mailbox_id,
                FolderKind::Mail,
                blob_id,
                *att_size,
                out,
                ctx,
            )
            .await;
        }
        // A MAPI-created attachment (`RopCreateAttachment`) has no blob id
        // yet: its bytes live in the staged composition and the stream is
        // writable so the client can stream the payload in.
        if let StreamOwner::Attachment {
            kind: FolderKind::Mail,
            blob_id,
            owner_handle,
            attach_num,
            ..
        } = &owner
            && blob_id.is_empty()
            && req.property_tag.property_id == store::PR_ATTACH_DATA_BIN
            && req.property_tag.property_type == crate::mapi::data::PropertyType::PTYP_BINARY
        {
            return open_staged_attachment_stream(
                rop_id,
                &req,
                *owner_handle,
                *attach_num,
                out,
                ctx,
            )
            .await;
        }
        // Legacy message-scoped path: only a Mail Message handle carries
        // streamable bodies/attachments.
        let (src_backend, src_mailbox, src_kind) = match owner {
            StreamOwner::Message(b, m, k) => (b, m, k),
            StreamOwner::Attachment { .. } | StreamOwner::Other => {
                (String::new(), String::new(), FolderKind::Root)
            }
        };
        // Guard: only mail messages carry streamable bodies/attachments;
        // a stream opened on a folder/table/calendar/contact handle has
        // no backing property and reports `NoSupport` (the spec mandates a
        // ROP-level error rather than a transport success with empty bytes,
        // so Outlook does not wait on a stream that will never return data).
        if src_kind != FolderKind::Mail {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // A message that has never been saved (`RopCreateMessage`) has no
        // backend id yet: its body is staged in the composition and the
        // stream is writable so the client can write the body in.
        if src_backend.is_empty() {
            return open_staged_body_stream(rop_id, &req, out, ctx).await;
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
                    data: data.map(stream_bytes),
                    known_len,
                    cursor: 0,
                    is_dirty: crate::mapi::session::new_dirty_flag(),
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
        // `data` is still None) triggers a single capped `download_blob_capped`
        // now; the bytes attach to the handle under the write lock below. Once
        // `data` is populated, subsequent paginated reads skip the network
        // round trip entirely (qodo #3 / coderabbit performance).
        let need_download = stream_meta.3 && stream_meta.0.contains('\x1F') && !stream_meta.4;
        let downloaded = if need_download {
            materialise_attachment_blob(jmap, password, username, &stream_meta.0, cfg).await
        } else {
            None
        };
        // Fail closed: a REQUIRED blob download that failed must not be served
        // as a successful zero-byte read (the client would treat the attachment
        // as empty and could save or forward a truncated copy). Answer a
        // retryable NetworkError and leave the handle untouched so a retry
        // re-attempts the download.
        if need_download && downloaded.is_none() {
            RopReadStreamSuccess {
                input_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NetworkError,
                data: Vec::new(),
            }
            .encode(out);
            return Ok(());
        }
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
                        *data = Some(stream_bytes(bytes.clone()));
                    } else {
                        // A body stream opened with empty data: attach an
                        // empty buffer so a subsequent ReadStream returns zero
                        // bytes rather than re-entering the cursor guard. (An
                        // attachment download failure never reaches here - it
                        // returns NetworkError above.)
                        *data = Some(stream_bytes(Vec::new()));
                    }
                }
                let cell = data.get_or_insert_with(|| stream_bytes(Vec::new()));
                let buf = cell.read();
                let cursor_pos = usize::try_from(*cursor).unwrap_or_else(|_| buf.len());
                let start = cursor_pos.min(buf.len());
                // The response carries a 2-byte DataSize, so a single read
                // can deliver at most u16::MAX bytes. Clamp the request's
                // max here so the cursor advances by exactly the emitted
                // length: a MaximumByteCount > 65535 (0xBABE extended form)
                // must NOT skip the bytes the response cannot carry.
                // Reserve the 8-byte ReadStream response header
                // (RopId · handle · RV(4) · DataSize(2)) so this ROP cannot
                // push the chain past the aggregate budget.
                let budget = ctx.budget.saturating_sub(8);
                let want = (max_bytes as usize).min(usize::from(u16::MAX)).min(budget);
                let end = (start + want).min(buf.len());
                let chunk = buf[start..end].to_vec();
                *cursor = u64::try_from(end).unwrap_or(u64::MAX);
                (RopErrorCode::Success, chunk)
            })
            .unwrap_or_else(|| (RopErrorCode::NotFound, Vec::new()));
        RopReadStreamSuccess {
            input_handle_index: req.input_handle_index,
            return_value,
            data,
        }
        .encode(out);
    }
    Ok(())
}

/// Stage `data` into the writable `Handle::Stream` at `handle_index`, enforcing
/// the per-stream ceiling and the session compose budget BEFORE growing the
/// buffer. Shared by `RopWriteStream` and `RopWriteAndCommitStream` (whose
/// wire response is identical). Returns `(code, bytes_written)`.
fn stage_stream_write(
    sessions: &SessionManager,
    session_id: &uuid::Uuid,
    cfg: &Config,
    handle_index: u8,
    data: &[u8],
) -> (RopErrorCode, u16) {
    sessions
        .with_session_mut(session_id, |s| {
            let per_stream_cap = cfg.max_attachment_bytes();
            let compose_budget = cfg.mapi_max_compose_bytes();
            let Some(existing) = s.handle(handle_index).and_then(|h| match h {
                Handle::Stream { data, .. } => Some(stream_len(data)),
                _ => None,
            }) else {
                return (RopErrorCode::NotFound, 0u16);
            };
            let staged_other = s.staged_compose_bytes().saturating_sub(existing);
            let Some(Handle::Stream {
                data: buf_opt,
                cursor,
                is_dirty,
                read_only,
                ..
            }) = s.handle_mut(handle_index)
            else {
                return (RopErrorCode::NotFound, 0u16);
            };
            if *read_only {
                return (RopErrorCode::AccessDenied, 0u16);
            }
            let start = usize::try_from(*cursor).unwrap_or(usize::MAX);
            let n = data.len();
            // `end` also bounds the zero-fill a seek past the current end would
            // otherwise request (a cursor near u64::MAX used to translate into
            // a `Vec::resize` of that size).
            let end = start.saturating_add(n);
            if end > per_stream_cap || staged_other.saturating_add(end) > compose_budget {
                return (RopErrorCode::NotEnoughMemory, 0u16);
            }
            let cell = buf_opt.get_or_insert_with(|| stream_bytes(Vec::new()));
            let mut buf = cell.write();
            if start > buf.len() {
                buf.resize(start, 0);
            }
            if end > buf.len() {
                buf.resize(end, 0);
            }
            buf[start..end].copy_from_slice(data);
            *cursor = u64::try_from(end).unwrap_or(u64::MAX);
            is_dirty.store(true, std::sync::atomic::Ordering::SeqCst);
            (RopErrorCode::Success, u16::try_from(n).unwrap_or(u16::MAX))
        })
        .unwrap_or((RopErrorCode::NotFound, 0u16))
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
        cfg,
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
        //
        // The buffer is capped HERE, not only at save time: an unbounded
        // `RopWriteStream` (each request may carry 64 KiB) lets one client pin
        // arbitrary memory across 256 handles, and the budget check that runs
        // at `RopSaveChangesAttachment` would only see the allocation once it
        // already exists. A stream may not exceed `max_attachment_bytes`, and
        // the session's staged composition (writable streams + committed
        // attachment bytes) may not exceed `mapi_max_compose_bytes`.
        let (return_value, written) =
            stage_stream_write(sessions, session_id, cfg, req.input_handle_index, &req.data);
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
                Handle::Stream { data, cursor, .. } => (*cursor, stream_len(data) as u64),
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
        let compose_budget = cfg.mapi_max_compose_bytes();
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let Some(existing) = s.handle(req.input_handle_index).and_then(|h| match h {
                    Handle::Stream { data, .. } => Some(stream_len(data)),
                    _ => None,
                }) else {
                    return RopErrorCode::NotFound;
                };
                let staged_other = s.staged_compose_bytes().saturating_sub(existing);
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
                let cell = data.get_or_insert_with(|| stream_bytes(Vec::new()));
                let mut buf = cell.write();
                let new_len = usize::try_from(req.stream_size).unwrap_or(buf.len());
                // Growing the stream must fit the session's compose budget as
                // well as the per-stream ceiling checked above.
                if new_len > buf.len() && staged_other.saturating_add(new_len) > compose_budget {
                    return RopErrorCode::NotEnoughMemory;
                }
                if new_len <= buf.len() {
                    buf.truncate(new_len);
                } else {
                    buf.resize(new_len, 0);
                }
                if *cursor > new_len as u64 {
                    *cursor = new_len as u64;
                }
                is_dirty.store(true, std::sync::atomic::Ordering::SeqCst);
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
                } => (stream_len(data) as u64, known_len.unwrap_or(0), true),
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
        // Invalidate any in-flight page fetch: the view it was computed
        // against is about to change.
        bump_table_generation(ctx, input_handle_index);
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    cursor,
                    restriction,
                    sort_orders,
                    next_bookmark,
                    rows,
                    total,
                    page_source,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    *cursor = 0;
                    *restriction = SRestriction::default();
                    sort_orders.clear();
                    *next_bookmark = 0;
                    // Dropping the restriction restores the FULL row set as
                    // the table's view; a fully materialised table's `total`
                    // was the filtered count.
                    if page_source.is_none() {
                        *total = rows.len() as u64;
                    }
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
        // A restriction is evaluated over the WHOLE row set, so a lazily
        // paged table must be fully materialised first; a backend failure or
        // an over-ceiling folder is a typed error, never a partial table.
        bump_table_generation(ctx, input_handle_index);
        if let Err(code) = drain_table_source(ctx, input_handle_index).await {
            // [MS-OXCROPS] §2.2.5.3.3: the failure buffer is the 6-byte
            // envelope; the success buffer's TableStatus byte belongs only to
            // a successful response.
            RopErrorResponse {
                rop_id: RopId::ROP_RESTRICT,
                output_handle_index: input_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }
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
        if return_value == RopErrorCode::Success {
            RopRestrictResponse {
                input_handle_index,
                return_value,
                table_status: 0,
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id: RopId::ROP_RESTRICT,
                output_handle_index: input_handle_index,
                return_value,
            }
            .encode(out);
        }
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
        // The gateway builds no category rows, so a categorized sort would
        // acknowledge a grouping the client can never expand/collapse. Reject
        // it BEFORE touching the table ([MS-OXCFOLD] §2.2.5.2): an ordinary
        // sort with both counts zero is still accepted.
        if req.category_count != 0 || req.expanded_count != 0 {
            RopErrorResponse {
                rop_id: RopId::ROP_SORT_TABLE,
                output_handle_index: input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // [MS-OXCDATA] §2.13.1: a flat sort's `Order` is only 0x00 (ascending)
        // or 0x01 (descending); 0x04 is maximum-category (a categorized sort the
        // gateway does not build) and any other value is undefined. Reject it
        // BEFORE touching the table rather than treating it as ascending.
        if req.sort_orders.iter().any(|so| so.order > 0x01) {
            RopErrorResponse {
                rop_id: RopId::ROP_SORT_TABLE,
                output_handle_index: input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // Sorting orders the WHOLE row set; materialise a lazily paged table
        // first. A failure is a typed error, never a partially sorted view.
        bump_table_generation(ctx, input_handle_index);
        if let Err(code) = drain_table_source(ctx, input_handle_index).await {
            // [MS-OXCROPS] §2.2.5.2.3: the failure buffer has no TableStatus.
            RopErrorResponse {
                rop_id: RopId::ROP_SORT_TABLE,
                output_handle_index: input_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }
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
        if return_value == RopErrorCode::Success {
            RopSortTableResponse {
                input_handle_index,
                return_value,
                table_status: 0,
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id: RopId::ROP_SORT_TABLE,
                output_handle_index: input_handle_index,
                return_value,
            }
            .encode(out);
        }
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
        // ┬¦2.2.5.8.1: LogonId + InputHandleIndex + Origin(1)
        // + RowCount(4 LE signed) + WantRowMovedCount(1). Move the cursor by
        // RowCount rows from the requested origin: BEGINNING (0), CURRENT (1)
        // or END (2). Clamp at the table bounds.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSeekRowRequest::decode(cur)?;
        let (rv, has_sought_less, rows_sought) = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table { cursor, total, .. }) = s.handle_mut(input_handle_index)
                {
                    let len = *total;
                    let origin = match req.seek_flags {
                        0x00 => 0,
                        0x02 => len,
                        _ => *cursor as u64,
                    };
                    let (new_cursor, moved, target) = if req.row_count < 0 {
                        let back = u64::from(req.row_count.unsigned_abs()).min(origin);
                        (
                            origin - back,
                            -(back as i64),
                            i64::from(req.row_count.unsigned_abs()) - back as i64,
                        )
                    } else {
                        let fwd = u64::try_from(req.row_count)
                            .unwrap_or(0)
                            .min(len.saturating_sub(origin));
                        (
                            origin + fwd,
                            fwd as i64,
                            i64::from(req.row_count) - fwd as i64,
                        )
                    };
                    *cursor = usize::try_from(new_cursor).unwrap_or(usize::MAX);
                    let rows_sought =
                        i32::try_from(moved).unwrap_or(if moved < 0 { i32::MIN } else { i32::MAX });
                    (RopErrorCode::Success, (target != 0) as u8, rows_sought)
                } else {
                    (RopErrorCode::NotFound, 0u8, 0i32)
                }
            })
            .unwrap_or((RopErrorCode::NotFound, 0u8, 0i32));
        if rv == RopErrorCode::Success {
            RopSeekRowResponse {
                input_handle_index,
                return_value: rv,
                has_sought_less,
                rows_sought,
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id: RopId::ROP_SEEK_ROW,
                output_handle_index: input_handle_index,
                return_value: rv,
            }
            .encode(out);
        }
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
        // ┬¦2.2.5.9.1: LogonId + InputHandleIndex + BookmarkSize(2)
        // + Bookmark(BookmarkSize) + RowCount(4 LE signed)
        // + WantRowMovedCount(1). CreateBookmark pins the bookmark to the
        // row's stable `row_id` (a 4-byte ULONG per MS-OXCTABL), so the
        // bookmark survives a RopSortTable reorder: resolve it by scanning the
        // rows for the matching row_id, then move the cursor by RowCount from
        // that origin, clamped to bounds.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopSeekRowBookmarkRequest::decode(cur)?;
        let (rv, row_no_longer_visible, rows_sought, has_sought_less) = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    cursor,
                    total,
                    rows,
                    window_start,
                    column_set,
                    restriction,
                    kind,
                    parent_backend_id,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    // Resolve the bookmark to an index in the ACTIVE view by
                    // matching the low 32 bits `CreateBookmark` carries: an
                    // unrestricted table offsets the raw position by the loaded
                    // window, a restricted one counts VISIBLE rows (the unit
                    // `RowCount` moves in). A bookmark whose row is not in the
                    // loaded view is reported as no longer visible — clamping a
                    // hash value into bounds would silently seek to an
                    // unrelated message.
                    let (origin, len) = if table_unrestricted(restriction) {
                        match rows
                            .iter()
                            .position(|r| u64::from(req.bookmark) == (r.row_id & 0xFFFF_FFFF))
                        {
                            Some(i) => (window_start.saturating_add(i as u64), *total),
                            None => return (RopErrorCode::Success, 1u8, 0i32, 0u8),
                        }
                    } else {
                        let filtered = filtered_indices(
                            rows,
                            column_set,
                            restriction,
                            *kind,
                            parent_backend_id,
                        );
                        match filtered.iter().position(|&ix| {
                            u64::from(req.bookmark) == (rows[ix].row_id & 0xFFFF_FFFF)
                        }) {
                            Some(p) => (p as u64, filtered.len() as u64),
                            None => return (RopErrorCode::Success, 1u8, 0i32, 0u8),
                        }
                    };
                    let (new_cursor, moved, target) = if req.row_count < 0 {
                        let back = u64::from(req.row_count.unsigned_abs()).min(origin);
                        (
                            origin - back,
                            -(back as i64),
                            i64::from(req.row_count.unsigned_abs()) - back as i64,
                        )
                    } else {
                        let fwd = u64::try_from(req.row_count)
                            .unwrap_or(0)
                            .min(len.saturating_sub(origin));
                        (
                            origin + fwd,
                            fwd as i64,
                            i64::from(req.row_count) - fwd as i64,
                        )
                    };
                    *cursor = usize::try_from(new_cursor).unwrap_or(usize::MAX);
                    let rows_sought =
                        i32::try_from(moved).unwrap_or(if moved < 0 { i32::MIN } else { i32::MAX });
                    (RopErrorCode::Success, 0u8, rows_sought, (target != 0) as u8)
                } else {
                    (RopErrorCode::NotFound, 0u8, 0i32, 0u8)
                }
            })
            .unwrap_or((RopErrorCode::NotFound, 0u8, 0i32, 0u8));
        if rv == RopErrorCode::Success {
            RopSeekRowBookmarkResponse {
                input_handle_index,
                return_value: rv,
                row_no_longer_visible,
                rows_sought,
                has_sought_less,
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id: RopId::ROP_SEEK_ROW_BOOKMARK,
                output_handle_index: input_handle_index,
                return_value: rv,
            }
            .encode(out);
        }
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
        // [MS-OXCROPS] §2.2.5.11.1: the request is the 3-byte header
        // (RopId + LogonId + InputHandleIndex) with NO body. Return a 4-byte
        // MAPI Bookmark (a ULONG per MS-OXCTABL) pinned to the row at the
        // current cursor's STABLE row_id ŌĆö NOT the absolute index ŌĆö so the
        // bookmark survives a subsequent RopSortTable reorder
        // (RopSeekRowBookmark resolves it by scanning rows for that
        // row_id). FreeBookmark is a stateless ack (the bookmark carries
        // no server-side resource).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _ = RopCreateBookmarkRequest::decode(cur)?;
        // The bookmark pins the row at the cursor; make sure a lazily paged
        // table has that row loaded.
        let (cursor, total, paged) = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Table {
                    cursor,
                    total,
                    page_source,
                    ..
                } => (*cursor as u64, *total, page_source.is_some()),
                _ => (0, 0, false),
            })
            .unwrap_or((0, 0, false));
        if paged
            && cursor < total
            && let Err(code) =
                ensure_table_window(ctx, input_handle_index, cursor, cursor.saturating_add(1)).await
        {
            // [MS-OXCROPS] §2.2.5.11.3: failure is the 6-byte envelope whose
            // InputHandleIndex echoes the REQUEST's input handle (not the
            // output handle a success response carries).
            RopErrorResponse {
                rop_id: RopId::ROP_CREATE_BOOKMARK,
                output_handle_index: input_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }
        let (bookmark, rv) = sessions
            .with_session_mut(session_id, |s| {
                if let Some(Handle::Table {
                    cursor,
                    rows,
                    window_start,
                    total,
                    column_set,
                    restriction,
                    kind,
                    parent_backend_id,
                    ..
                }) = s.handle_mut(input_handle_index)
                {
                    // Map the cursor onto the in-memory window. A window
                    // replaced under this request no longer contains the
                    // cursor; pinning the last row would hand the client a
                    // bookmark to the wrong message, so fail retryably.
                    if (*cursor as u64) < *window_start {
                        return (0u32, RopErrorCode::NetworkError);
                    }
                    // Pin the bookmark to the row the cursor names in the
                    // ACTIVE view (filtered when a restriction is set); at EOF
                    // cap to the last row's id, or 0 for an empty table.
                    let row_id = match table_cursor_row_index(
                        rows,
                        *cursor,
                        *window_start,
                        column_set,
                        restriction,
                        *kind,
                        parent_backend_id,
                    ) {
                        Some(ix) => rows[ix].row_id,
                        None if (*cursor as u64) < *total => {
                            return (0u32, RopErrorCode::NetworkError);
                        }
                        None => rows.last().map(|r| r.row_id).unwrap_or(0),
                    };
                    // row_id is a FNV-1a 64-bit with the low bit
                    // reserved; truncate to the low 32 bits the wire
                    // carries so SeekRowBookmark's u32 round-trips it.
                    let bm = u32::try_from(row_id & 0xFFFF_FFFF).unwrap_or(0);
                    (bm, RopErrorCode::Success)
                } else {
                    (0u32, RopErrorCode::NotFound)
                }
            })
            .unwrap_or((0u32, RopErrorCode::NotFound));
        if rv == RopErrorCode::Success {
            RopCreateBookmarkResponse {
                input_handle_index,
                return_value: rv,
                bookmark,
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id: RopId::ROP_CREATE_BOOKMARK,
                output_handle_index: input_handle_index,
                return_value: rv,
            }
            .encode(out);
        }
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
        // [MS-OXCROPS] §2.2.12.6.1: RopId + LogonId + InputHandleIndex +
        // OutputHandleIndex + MessageIdCount(2 LE) + MessageIds[] +
        // CopyFlags(1) + SendOptions(1). The input handle is a contents/folder
        // table; we serialise the SELECTED rows (matched by `row_id`, the
        // stable message Mid) as an incremental-change ICS stream installed
        // under the output handle.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopFastTransferSourceCopyMessagesRequest::decode(cur)?;
        // [MS-OXCFXICS] §2.2.3.1.1.3.1: `MessageIdCount` MUST be > 0. The old
        // code read an empty list as "all messages in the view", which the
        // spec does not allow; reject it before building a stream.
        if req.message_ids.is_empty() {
            RopFastTransferSourceOpenResponse {
                output_handle_index,
                return_value: RopErrorCode::InvalidParameter,
            }
            .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_MESSAGES);
            return Ok(());
        }
        tracing::debug!(
            copy_flags = req.copy_flags,
            send_options = req.send_options,
            count = req.message_ids.len(),
            "RopFastTransferSourceCopyMessages"
        );
        let message_ids = req.message_ids.clone();
        // A FastTransfer source serialises the WHOLE table; materialise a
        // lazily paged one first. A failure is a typed error, never a
        // truncated sync stream.
        if let Err(code) = drain_table_source(ctx, input_handle_index).await {
            RopFastTransferSourceOpenResponse {
                output_handle_index,
                return_value: code,
            }
            .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_MESSAGES);
            return Ok(());
        }
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                fasttransfer_source_from_input(s, input_handle_index, |s, rows, cs, kind, mb| {
                    let selection: Vec<&crate::mapi::session::TableRow> = rows
                        .iter()
                        .filter(|r| message_ids.contains(&r.row_id))
                        .collect();
                    let stream = build_ics_stream_sel(&selection, &cs, kind, mb);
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
        if let Err(code) = drain_table_source(ctx, input_handle_index).await {
            RopFastTransferSourceOpenResponse {
                output_handle_index,
                return_value: code,
            }
            .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_FOLDER);
            return Ok(());
        }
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
        if let Err(code) = drain_table_source(ctx, input_handle_index).await {
            RopFastTransferSourceOpenResponse {
                output_handle_index,
                return_value: code,
            }
            .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_TO);
            return Ok(());
        }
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
        if let Err(code) = drain_table_source(ctx, input_handle_index).await {
            RopFastTransferSourceOpenResponse {
                output_handle_index,
                return_value: code,
            }
            .encode(out, RopId::ROP_FAST_TRANSFER_SOURCE_COPY_PROPERTIES);
            return Ok(());
        }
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
        // §2.2.12.4.1: LogonId + InputHandleIndex + BufferSize(2 LE), plus
        // MaximumBufferSize only when BufferSize is the 0xBABE sentinel. Serve
        // the next chunk from the source handle; transition to `Done` when the
        // buffer is exhausted. The response ALWAYS carries the fixed transfer
        // fields (§2.2.12.4.2); only the `TransferBuffer` is omitted on an
        // error (handled in the encoder).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopFastTransferSourceGetBufferRequest::decode(cur)?;
        // §2.2.12.4.1: the field IS the maximum size limit, so a client asking
        // for 0 gets 0 bytes and the cursor does not move (clamping to 1 would
        // hand back a byte the client said it could not take and advance past
        // it).
        // Reserve the 15-byte GetBuffer fixed header (RopId · InputHandle ·
        // ReturnValue(4) · TransferStatus(2) · InProgressCount(2) ·
        // TotalStepCount(2) · Reserved(1) · TransferBufferSize(2)) so one
        // chunk cannot push the chain past the aggregate budget.
        let max = usize::from(req.effective_buffer_size()).min(ctx.budget.saturating_sub(15));
        let resp = sessions
            .with_session_mut(session_id, |s| {
                // A `RopSynchronizationGetTransferState` handle is served by
                // exactly the same chunking logic as a FastTransfer source.
                let buffer = match s.handle_mut(input_handle_index) {
                    Some(Handle::FastTransferSource {
                        buffer,
                        cursor,
                        done,
                    }) => Some((buffer.as_slice(), cursor, done, None)),
                    Some(Handle::TransferState {
                        buffer,
                        cursor,
                        done,
                        forbidden,
                    }) => Some((buffer.as_slice(), cursor, done, Some(forbidden.as_slice()))),
                    _ => None,
                };
                if let Some((buffer, cursor, done, forbidden)) = buffer {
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
                    // A state stream must be cut only at a legal atom boundary
                    // ([MS-OXCFXICS] §2.2.4.1); a message-content source is an
                    // opaque byte stream the client reassembles.
                    let take = match forbidden {
                        Some(forbidden) => {
                            legal_transfer_take(buffer.len(), *cursor, max, forbidden)
                        }
                        None => remaining.min(max),
                    };
                    if take == 0 && remaining > 0 {
                        // A zero maximum is an InProgress response with no
                        // data; the source stays where it is.
                        return RopFastTransferSourceGetBufferSuccess {
                            input_handle_index,
                            return_value: RopErrorCode::Success,
                            transfer_status: 1, // InProgress
                            in_progress_count: 0,
                            total_step_count: u16::try_from(buffer.len()).unwrap_or(u16::MAX),
                            transfer_buffer_size: 0,
                            data: Vec::new(),
                        };
                    }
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
        // §3.1.2.1 / §2.2.12.1.1: 4-byte header + SourceOperation(1) +
        // CopyFlags(1). Install a destination handle carrying the parent
        // folder's backend id (lifted from the input folder handle) so
        // subsequent PutBuffer apply steps know where message changes land.
        //
        // `CopyFlags` needs no server-side action: §2.2.3.1.2.1.1 defines
        // `Move` (0x01) as "a logical part of a larger object move operation",
        // where the CLIENT deletes the moved items from the source itself.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopFastTransferDestinationConfigureRequest::decode_after_ropid(cur)?;
        // [MS-OXCFXICS] §3.2.5.8.2.1: "The server MUST stop execution of the
        // ROP if the value of the SourceOperation field is unknown." A
        // CopyFolder (0x04) upload would have to create a folder, which this
        // gateway does not do through MAPI, so it is refused here rather than
        // after the client has streamed the whole subtree.
        if matches!(
            crate::mapi::fxics_apply::UploadRoot::from_source_operation(req.source_operation),
            None | Some(crate::mapi::fxics_apply::UploadRoot::TopFolder)
        ) {
            RopFastTransferSourceOpenResponse {
                output_handle_index,
                return_value: RopErrorCode::InvalidParameter,
            }
            .encode(out, RopId::ROP_FAST_TRANSFER_DESTINATION_CONFIGURE);
            return Ok(());
        }
        // Only accept a Folder or Table input handle (the destination must
        // land real message changes somewhere); a wrong/absent input
        // returns NotFound rather than installing a destination that can
        // never apply (the prior `unwrap_or_default()` installed an empty
        // parent and acked Success).
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let parent = s.handle_mut(input_handle_index).and_then(|h| match h {
                    Handle::Folder { backend_id, kind } => Some((backend_id.clone(), *kind)),
                    Handle::Table {
                        parent_backend_id,
                        kind,
                        ..
                    } => Some((parent_backend_id.clone(), *kind)),
                    _ => None,
                });
                match parent {
                    Some((parent, kind)) => {
                        s.set_handle(
                            output_handle_index,
                            Handle::FastTransferDestination {
                                buffer: Vec::new(),
                                source_operation: req.source_operation,
                                parent_backend_id: parent,
                                kind,
                                state: crate::mapi::session::FxDestinationState::Staging,
                                is_synchronization: false,
                                sync: crate::mapi::session::SyncState::default(),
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
        // ┬¦3.1.2.2: LogonId + InputHandleIndex + DataSize(2 LE) + Data.
        //
        // The destination accumulates the upload stream across PutBuffer
        // calls (capped by `max_attachment_bytes` so a client cannot drive an
        // unbounded across-request accumulation to OOM). A zero-length
        // PutBuffer finalises it; the apply then runs OUTSIDE the session
        // write lock so a long FXICS pass never blocks other sessions.
        //
        // FAIL-CLOSED: the apply returns an error unless every mutation it
        // carried was confirmed by the backend. A failure leaves the stream
        // STAGED (`RetryPending`) so the client's retry replays it verbatim,
        // and the ROP answers `DiskError` instead of a false `Success`.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let req = RopFastTransferDestinationPutBufferRequest::decode_after_ropid(cur)?;
        let cap = cfg.max_attachment_bytes();
        let decision = sessions
            .with_session_mut(session_id, |s| {
                let Some(handle) = s.handle_mut(input_handle_index) else {
                    return Err(RopErrorCode::NotFound);
                };
                handle
                    .fast_transfer_put_buffer(&req.data, cap)
                    .map_err(|reject| match reject {
                        PutBufferReject::NotADestination => RopErrorCode::NotFound,
                        PutBufferReject::Busy => RopErrorCode::NetworkError,
                        PutBufferReject::TooLarge => RopErrorCode::NotEnoughMemory,
                    })
            })
            .unwrap_or(Err(RopErrorCode::NotFound));
        match decision {
            Err(rv) => {
                RopFastTransferDestinationPutBufferResponse {
                    input_handle_index,
                    return_value: rv,
                    // §2.2.3.1.2.2.2: 0 = Error. Clients MUST ignore the
                    // value, but it is part of the response either way.
                    transfer_status: 0,
                    in_progress_count: 0,
                    total_step_count: 0,
                    buffer_used_size: 0,
                }
                .encode(out, rop_id);
            }
            Ok(PutBufferOutcome::Staged) => {
                RopFastTransferDestinationPutBufferResponse {
                    input_handle_index,
                    return_value: RopErrorCode::Success,
                    // §2.2.3.1.2.2.2: 1 = Partial, 3 = Done. The stream is not
                    // complete yet, so Partial.
                    transfer_status: 1,
                    in_progress_count: 0,
                    total_step_count: 0,
                    buffer_used_size: req.data.len() as u16,
                }
                .encode(out, rop_id);
            }
            Ok(PutBufferOutcome::Apply(stream)) => {
                // Apply OUTSIDE the lock. The report is diagnostic only; the
                // client sees Success or a typed failure.
                let result = apply_fasttransfer_upload(
                    FxUploadCtx {
                        jc: jmap,
                        password,
                        username,
                        parent_backend_id: &stream.parent_backend_id,
                        kind: stream.kind,
                        source_operation: stream.source_operation,
                    },
                    &stream.buffer,
                )
                .await;
                let applied = match &result {
                    Ok(report) => {
                        tracing::debug!(
                            reads = report.reads_applied,
                            deletes = report.deletes_applied,
                            changes = report.changes_applied,
                            moves = report.moves_applied,
                            absent = report.absent,
                            fai_skipped = report.fai_skipped,
                            "FastTransfer upload applied"
                        );
                        true
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "FastTransfer upload not applied; keeping it staged for retry");
                        false
                    }
                };
                // Commit or roll back the handle state. `finish_fast_transfer_apply`
                // only touches the handle while it is still the `Applying` one
                // this call installed, so a concurrent re-configure wins.
                sessions.with_session_mut(session_id, |s| {
                    if let Some(handle) = s.handle_mut(input_handle_index) {
                        handle.finish_fast_transfer_apply(applied, stream.buffer);
                    }
                });
                RopFastTransferDestinationPutBufferResponse {
                    input_handle_index,
                    return_value: if applied {
                        RopErrorCode::Success
                    } else {
                        RopErrorCode::DiskError
                    },
                    // 3 = Done on success; 0 = Error when the stream was kept
                    // staged for a verbatim retry.
                    transfer_status: if applied { 3 } else { 0 },
                    in_progress_count: 0,
                    total_step_count: 0,
                    buffer_used_size: 0,
                }
                .encode(out, rop_id);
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
        // §2.2.13.1.1: 4-byte header + SynchronizationType(1) +
        // SendOptions(1) + SynchronizationFlags(2) + RestrictionDataSize(2) +
        // RestrictionData + SynchronizationExtraFlags(4) +
        // PropertyTagCount(2) + PropertyTags. The body is parsed in full even
        // though only the handle indexes are used, so the rest of the ROP
        // chain keeps its alignment.
        //
        // A destination handle is installed against the input collection so a
        // client that follows the configure with `PutBuffer` chunks (rather
        // than `RopFastTransferDestinationConfigure`) still reaches the
        // fail-closed apply. The buffer starts EMPTY: §3.3 carries no client
        // sync state inline, and seeding anything here would prepend bytes the
        // FXICS parser must reject. `source_operation` stays 0 (sniffed) —
        // `SynchronizationType` is Contents/Hierarchy, not a
        // `SourceOperation`, so it must not select an upload root.
        //
        // §3.3's `RopSynchronizationImport*` follow-ups answer `NoSupport`
        // (see `rop_arm_rop_synchronization_upload`), and the supported
        // download path is `RopFastTransferSourceCopy*` + `GetBuffer`.
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let output_handle_index = cur.take_u8()?;
        let req = RopSynchronizationConfigureRequest::decode_after_ropid(cur)?;
        let _ = (
            req.synchronization_type,
            req.send_options,
            req.synchronization_flags,
            &req.restriction_data,
            req.synchronization_extra_flags,
            &req.property_tags,
        );
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let parent = s.handle_mut(input_handle_index).and_then(|h| match h {
                    Handle::Folder { backend_id, kind } => Some((backend_id.clone(), *kind)),
                    Handle::Table {
                        parent_backend_id,
                        kind,
                        ..
                    } => Some((parent_backend_id.clone(), *kind)),
                    _ => None,
                });
                match parent {
                    Some((parent, kind)) => {
                        s.set_handle(
                            output_handle_index,
                            Handle::FastTransferDestination {
                                buffer: Vec::new(),
                                source_operation: 0,
                                parent_backend_id: parent,
                                kind,
                                state: crate::mapi::session::FxDestinationState::Staging,
                                is_synchronization: true,
                                sync: crate::mapi::session::SyncState::default(),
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

/// Run `f` against the `SyncState` of a synchronization context. Both the
/// upload collector and a synchronization DOWNLOAD context accept the
/// §2.2.13.9 upload-state ROPs ([MS-OXCFXICS] §3.3.4.3.2: the client uploads
/// its initial state right after Configure); an ordinary FastTransfer
/// destination does not.
fn with_sync_state_mut<R>(
    handle: Option<&mut Handle>,
    f: impl FnOnce(&mut crate::mapi::session::SyncState) -> R,
) -> Option<R> {
    match handle? {
        Handle::SyncUploadContext { sync, .. } => Some(f(sync)),
        Handle::FastTransferDestination {
            is_synchronization: true,
            sync,
            ..
        } => Some(f(sync)),
        _ => None,
    }
}

/// MS-OXCROPS §2.2.13.9–§2.2.13.11 upload-state-stream ROPs and the
/// §2.2.13.2–§2.2.13.6 `RopSynchronizationImport*` family.
///
/// The supported bulk-upload path is `RopFastTransferDestinationConfigure` +
/// `RopFastTransferDestinationPutBuffer` (§3.1.2), whose apply is complete and
/// fail-closed (`mapi::fxics_apply`). The §3.3 synchronization-upload imports
/// identify their objects with ICS `SourceKey`/`ChangeKey` blobs, an identity
/// model this gateway does not implement (its download exposes `PR_MID`), so
/// there is no honest way to apply them. They answer a typed `NoSupport`
/// instead of the previous `Success`-with-dropped-body, which acknowledged a
/// change that never reached Stalwart.
///
/// The upload-STATE-stream ROPs carry the client's ICS watermark, not mailbox
/// content. They are now STORED on the `RopSynchronizationOpenCollector`
/// context (bounded by `MAX_SYNC_STATE_BYTES`) instead of being discarded, so
/// `RopSynchronizationGetTransferState` can hand the checkpoint state back.
/// The gateway still computes its deltas from its own durable journal — the
/// watermark indexes a REPLID/GLOBSET id space the gateway never publishes —
/// but the bytes are no longer acknowledged into the void.
async fn rop_arm_rop_synchronization_upload(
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
        let (response_index, return_value) = match rop_id {
            RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_BEGIN => {
                // StateProperty(4) + TransferBufferSize(4); the bytes follow
                // over Continue ROPs, not inline. The property tag names WHICH
                // ICS state value is being uploaded, so it is retained: the
                // propList served back must carry it as a `propValue`.
                let state_property = cur.take_u32_le()?;
                let transfer_buffer_size = cur.take_u32_le()?;
                // The tag must be one of the four ICS state properties, and the
                // declared size is rejected BEFORE any buffer is grown. The
                // replacement is assembled in `pending`, so the completed
                // checkpoint stays visible until `End` publishes it.
                let rv = sessions
                    .with_session_mut(session_id, |s| {
                        match with_sync_state_mut(s.handle_mut(input_handle_index), |sync| {
                            sync.begin(state_property, transfer_buffer_size, MAX_SYNC_STATE_BYTES)
                        }) {
                            Some(crate::mapi::session::SyncBegin::Ok) => RopErrorCode::Success,
                            Some(crate::mapi::session::SyncBegin::InvalidTag) => {
                                RopErrorCode::InvalidParameter
                            }
                            Some(crate::mapi::session::SyncBegin::TooLarge) => {
                                RopErrorCode::NotEnoughMemory
                            }
                            None => RopErrorCode::InvalidParameter,
                        }
                    })
                    .unwrap_or(RopErrorCode::NotFound);
                (input_handle_index, rv)
            }
            RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_CONTINUE => {
                let size = usize::try_from(cur.take_u32_le()?)
                    .map_err(|_| crate::mapi::rops::DecodeError::ExcessLength)?;
                let chunk = cur.take_bytes(size)?;
                let rv = sessions
                    .with_session_mut(session_id, |s| {
                        match with_sync_state_mut(s.handle_mut(input_handle_index), |sync| {
                            sync.append(chunk, MAX_SYNC_STATE_BYTES)
                        }) {
                            Some(crate::mapi::session::SyncAppend::Ok) => RopErrorCode::Success,
                            // A chunk past the declared length is malformed;
                            // one past the aggregate cap is a memory refusal.
                            Some(crate::mapi::session::SyncAppend::NoActive)
                            | Some(crate::mapi::session::SyncAppend::ExceedsDeclared) => {
                                RopErrorCode::InvalidParameter
                            }
                            Some(crate::mapi::session::SyncAppend::ExceedsCap) => {
                                RopErrorCode::NotEnoughMemory
                            }
                            None => RopErrorCode::InvalidParameter,
                        }
                    })
                    .unwrap_or(RopErrorCode::NotFound);
                (input_handle_index, rv)
            }
            RopId::ROP_SYNCHRONIZATION_UPLOAD_STATE_STREAM_END => {
                // §2.2.13.9.3: End publishes the upload. Success requires the
                // accumulated length to match the declaration exactly; the
                // active upload is cleared either way, so a Continue after End
                // cannot append to a finished run.
                let rv = sessions
                    .with_session_mut(session_id, |s| {
                        match with_sync_state_mut(s.handle_mut(input_handle_index), |sync| {
                            sync.end()
                        }) {
                            Some(true) => RopErrorCode::Success,
                            Some(false) | None => RopErrorCode::InvalidParameter,
                        }
                    })
                    .unwrap_or(RopErrorCode::NotFound);
                (input_handle_index, rv)
            }
            _ => {
                // §3.3 imports. Every body is parsed in full — with the exact
                // §2.2.13 grammar — so the ROPs that FOLLOW in the same
                // `Execute` chain still decode from the right offset. The
                // previous `take_remaining()` swallowed them, which silently
                // dropped whatever mutations they carried.
                let response_index = match rop_id {
                    // §2.2.13.2.1: the only member with an OutputHandleIndex,
                    // echoed by its failure response (§2.2.13.2.3).
                    RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_CHANGE => {
                        RopSynchronizationImportMessageChangeRequest::decode_after_ropid(cur)?
                            .output_handle_index
                    }
                    RopId::ROP_SYNCHRONIZATION_IMPORT_READ_STATE_CHANGES => {
                        RopSynchronizationImportReadStateChangesRequest::decode_after_ropid(cur)?;
                        input_handle_index
                    }
                    RopId::ROP_SYNCHRONIZATION_IMPORT_HIERARCHY_CHANGE => {
                        RopSynchronizationImportHierarchyChangeRequest::decode_after_ropid(cur)?;
                        input_handle_index
                    }
                    RopId::ROP_SYNCHRONIZATION_IMPORT_DELETES => {
                        RopSynchronizationImportDeletesRequest::decode_after_ropid(cur)?;
                        input_handle_index
                    }
                    RopId::ROP_SYNCHRONIZATION_IMPORT_MESSAGE_MOVE => {
                        RopSynchronizationImportMessageMoveRequest::decode_after_ropid(cur)?;
                        input_handle_index
                    }
                    // Unreachable: the dispatcher only routes the five imports
                    // here.
                    _ => input_handle_index,
                };
                (response_index, RopErrorCode::NoSupport)
            }
        };
        RopSynchronizationAckResponse {
            input_handle_index: response_index,
            return_value,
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
            // Establish a live JMAP push subscription for NEW mail (audit
            // gap #11): when a client requests NewMail notifications and a
            // JMAP endpoint + the mailbox's own credentials are in hand, the
            // gateway opens an EventSource push stream so new mail is
            // injected into this shared subscription manager in real time,
            // rather than only surfacing on the client's next poll/sync. The
            // registry de-duplicates (one live stream per mailbox) and the
            // monitor never persists the credential.
            //
            // The reference is held as an RAII lease ON THE SINK, so dropping
            // the sink (RopRelease, Disconnect, idle sweep, replacement) is
            // what releases the monitor — no teardown path can forget it.
            let lease = if notification_types & NT_NEW_MAIL != 0
                && let (Some(jc), Some(pw)) = (jmap, password)
            {
                Some(push_registry.acquire(
                    std::sync::Arc::new((*jc).clone()),
                    username.to_string(),
                    (*pw).clone(),
                    mgr.clone(),
                ))
            } else {
                None
            };
            sessions.notifications().register(
                *session_id,
                h4.output_handle_index,
                MapiNotificationSink::new(
                    username.to_string(),
                    notification_types,
                    scope,
                    h4.logon_id,
                    receiver,
                )
                .with_monitor_lease(lease),
            );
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
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.6.9.1: LogonId · InputHandleIndex · MessageId(8).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _message_id = cur.take_u64_le()?;
        // §3.2.5.9: the input handle MUST be a Folder (ecNullObject otherwise),
        // and the Message object need not be open.
        let is_folder = ctx
            .sessions
            .with_handle(ctx.session_id, input_handle_index, |h| {
                matches!(h, Handle::Folder { .. })
            })
            .unwrap_or(false);
        if !is_folder {
            RopErrorResponse {
                rop_id: RopId::ROP_GET_MESSAGE_STATUS,
                output_handle_index: input_handle_index,
                return_value: RopErrorCode::NullObject,
            }
            .encode(out);
            return Ok(());
        }
        // `PidTagMessageStatus` ([MS-OXCMSG] §2.2.1.8) is a bitwise OR of
        // `msRemoteDownload`/`msInConflict`/`msRemoteDelete` — flags the
        // SERVER sets to describe remote-store bookkeeping. The gateway is
        // the store itself, so it holds none of them; read/unread state
        // travels through PR_MESSAGE_FLAGS (MSGFLAG_READ) instead.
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
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // MS-OXCROPS §2.2.6.8.1: LogonId · InputHandleIndex · MessageId(8)
        // · MessageStatusFlags(4) · MessageStatusMask(4).
        let _logon = cur.take_u8()?;
        let input_handle_index = cur.take_u8()?;
        let _message_id = cur.take_u64_le()?;
        let _status_flags = cur.take_u32_le()?;
        let _status_mask = cur.take_u32_le()?;
        // §3.2.5.8: the input handle MUST be a Folder (ecNullObject otherwise).
        let is_folder = ctx
            .sessions
            .with_handle(ctx.session_id, input_handle_index, |h| {
                matches!(h, Handle::Folder { .. })
            })
            .unwrap_or(false);
        if !is_folder {
            RopErrorResponse {
                rop_id: RopId::ROP_SET_MESSAGE_STATUS,
                output_handle_index: input_handle_index,
                return_value: RopErrorCode::NullObject,
            }
            .encode(out);
            return Ok(());
        }
        // The valid bits of `PidTagMessageStatus` ([MS-OXCMSG] §2.2.1.8) are
        // `msRemoteDownload`/`msInConflict`/`msRemoteDelete`: signals the
        // server sets about a REMOTE store. The gateway is the store, so it
        // holds none of them and the mask has nothing to change. §2.2.3.8.2
        // requires the response to carry the flags held BEFORE the request,
        // i.e. the same zero. Read/unread is `RopSetReadFlags` /
        // `RopSetMessageReadFlag` (PR_MESSAGE_FLAGS), never this ROP.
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
            has_named_properties: 0,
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
        // FindRow scans the WHOLE table; materialise a lazily paged one
        // first. A backend failure is a typed error, never "no match".
        if let Err(code) = drain_table_source(ctx, req.input_handle_index).await {
            // [MS-OXCROPS] §2.2.5.13.3: failure is the 6-byte envelope; the
            // Bookmark/RowFound tail belongs only to a success response.
            RopErrorResponse {
                rop_id: RopId::ROP_FIND_ROW,
                output_handle_index: req.input_handle_index,
                return_value: code,
            }
            .encode(out);
            return Ok(());
        }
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
        if return_value == RopErrorCode::Success {
            crate::mapi::rops::RopFindRowSuccess {
                input_handle_index: req.input_handle_index,
                return_value,
                bookmark: found_row_id,
                row_found,
            }
            .encode(out);
        } else {
            RopErrorResponse {
                rop_id: RopId::ROP_FIND_ROW,
                output_handle_index: req.input_handle_index,
                return_value,
            }
            .encode(out);
        }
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
        // MS-OXCROPS §2.2.4.3.1: create a child mailbox under the input
        // (parent) folder. On success install a new `Handle::Folder` at the
        // client-chosen output index and return the synthetic folder id.
        let req = RopCreateFolderRequest::decode(cur)?;
        // `OpenExisting` ([MS-OXCROPS] §2.2.4.3.1) is decoded so the four
        // fixed header bytes stay aligned; the gateway always creates (a
        // duplicate display name is permitted by JMAP, so opening an existing
        // sibling is not needed to avoid a hard failure).
        tracing::debug!(
            folder_type = req.folder_type,
            open_existing = req.open_existing,
            "RopCreateFolder"
        );
        // FolderType 2 = search folder ([MS-OXCFOLD] §2.2.1.2.1): a
        // session-local container whose criteria are established by
        // RopSetSearchCriteria. It has no JMAP mailbox and must not create
        // one; the FID is a session-stable synthetic id.
        if req.folder_type == FOLDER_SEARCH {
            let folder_id = sessions.with_session_mut(session_id, |s| {
                let folder_id = s.alloc_search_folder_id();
                s.set_handle(
                    req.output_handle_index,
                    Handle::SearchFolder {
                        display_name: req.display_name.clone(),
                        folder_id,
                        restriction_data: Vec::new(),
                        restriction: SRestriction::default(),
                        folder_ids: Vec::new(),
                        search_flags: 0,
                        criteria_set: false,
                        population_started: false,
                        populated: false,
                        stopped: false,
                        snapshot: None,
                        criteria_generation: 0,
                    },
                );
                folder_id
            });
            // A vanished session is a real failure, not an empty folder: never
            // acknowledge a search folder whose handle was not installed.
            let Some(folder_id) = folder_id else {
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.output_handle_index,
                    return_value: RopErrorCode::NotFound,
                }
                .encode(out);
                return Ok(());
            };
            crate::mapi::rops::RopCreateFolderSuccess {
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::Success,
                folder_id,
                is_existing: 0,
                has_rules: 0,
                is_ghosted: 0,
                server_count: 0,
                server_count_unread: 0,
                servers: Vec::new(),
            }
            .encode(out);
            return Ok(());
        }
        // §2.2.1.2.1: FolderType MUST be 1 (generic) or 2 (search). Any other
        // value is a malformed request, not a generic create.
        if req.folder_type != FOLDER_GENERIC {
            crate::mapi::rops::RopCreateFolderSuccess {
                output_handle_index: req.output_handle_index,
                return_value: RopErrorCode::InvalidParameter,
                folder_id: 0,
                is_existing: 0,
                has_rules: 0,
                is_ghosted: 0,
                server_count: 0,
                server_count_unread: 0,
                servers: Vec::new(),
            }
            .encode(out);
            return Ok(());
        }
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
            servers: Vec::new(),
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
        {
            if let Err(e) = storage
                .delete_folders_journaled(username, &destroyed_ids)
                .await
            {
                tracing::warn!(
                    error = %e,
                    "RopDeleteFolder: failed to prune EAS folder map for destroyed mailboxes"
                );
                outcome = RopErrorCode::DiskError;
            }
            // A receive-folder registration pointing into the deleted subtree
            // would otherwise be returned by RopGetReceiveFolder as a
            // destination RopOpenFolder can never resolve. Drop it with the
            // folder; a failed delete is retryable (the destroy is idempotent).
            let folder_ids: Vec<u64> = destroyed_ids
                .iter()
                .map(|id| store::folder_id_from_backend(id))
                .collect();
            if let Err(e) = storage
                .delete_mapi_receive_folders_in(username, &folder_ids)
                .await
            {
                tracing::warn!(
                    error = %e,
                    "RopDeleteFolder: failed to prune receive-folder registrations"
                );
                outcome = RopErrorCode::DiskError;
            }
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
/// `RopGetPropertiesList` (0x09, [MS-OXCROPS] §2.2.8.5.1): `LogonId ·
/// InputHandleIndex`, no other fields. The response is
/// `PropertyTagCount(2) · PropertyTags` ([MS-OXCDATA] §2.9).
///
/// The list is the object's property set as the gateway actually serves it:
/// the canonical tag set for the handle's object kind is materialised and the
/// tags whose value is present (not a typed NULL) are reported. Previously
/// this ROP answered `NoSupport`.
async fn rop_arm_rop_get_properties_list(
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
        let (_, idx) = decode_header3(cur)?;
        let tags = sessions
            .with_handle(session_id, idx, |h| match h {
                Handle::Attachment { .. } => Some(store::all_attachment_tags()),
                Handle::Message { .. } => Some(store::all_message_tags()),
                Handle::Folder { .. } => Some(store::all_folder_tags()),
                _ => None,
            })
            .flatten();
        let Some(tags) = tags else {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        };
        match materialize_handle_properties(ctx, idx, &tags).await {
            Ok((cells, _)) => {
                let present: Vec<crate::mapi::data::PropertyTag> = tags
                    .iter()
                    .zip(cells.iter())
                    .filter(|(_, cell)| !matches!(cell, crate::mapi::data::PropertyValue::Null))
                    .map(|(tag, _)| *tag)
                    .collect();
                crate::mapi::rops::RopPropertyTagListSuccess {
                    rop_id,
                    input_handle_index: idx,
                    return_value: RopErrorCode::Success,
                    tags: present,
                }
                .encode(out);
            }
            Err(code) => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: code,
            }
            .encode(out),
        }
    }
    Ok(())
}

/// `RopQueryColumnsAll` (0x37, [MS-OXCROPS] §2.2.5.12.1): `LogonId ·
/// InputHandleIndex`. Returns the table's current column set as
/// `PropertyTagCount(2) · PropertyTags`. A non-table handle is `NotFound`.
async fn rop_arm_rop_query_columns_all(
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
        let (_, idx) = decode_header3(cur)?;
        let tags = sessions
            .with_handle(session_id, idx, |h| match h {
                Handle::Table { column_set, .. } => Some(column_set.clone()),
                _ => None,
            })
            .flatten();
        match tags {
            Some(tags) => crate::mapi::rops::RopPropertyTagListSuccess {
                rop_id,
                input_handle_index: idx,
                return_value: RopErrorCode::Success,
                tags,
            }
            .encode(out),
            None => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out),
        }
    }
    Ok(())
}

/// `RopAbort` (0x38, [MS-OXCROPS] §2.2.5.5.1): `LogonId · InputHandleIndex`.
/// Aborts an asynchronous table operation. The gateway's tables are built
/// synchronously, so there is never an operation in progress: a table handle
/// answers `Success` with `TableStatus = TBLSTAT_COMPLETE` (0x00, [MS-OXCTABL]
/// §2.2.2.1.3), anything else `NotFound`.
async fn rop_arm_rop_abort(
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
        let (_, idx) = decode_header3(cur)?;
        let is_table = sessions
            .with_handle(session_id, idx, |h| matches!(h, Handle::Table { .. }))
            .unwrap_or(false);
        if is_table {
            // [MS-OXCTABL] §3.2.5.6: the gateway builds its tables
            // synchronously, so there is never an asynchronous operation to
            // abort — `Success` here would falsely claim one was aborted.
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::UnableToAbort,
            }
            .encode(out);
        } else {
            // §3.2.5.6: a non-contents/non-hierarchy object is ecNotSupported.
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
        }
    }
    Ok(())
}

/// `RopGetStoreState` (0x7B, [MS-OXCROPS] §2.2.3.5.2): the mailbox state as a
/// 4-byte `StoreState` bitmask. The gateway holds no queued store operation
/// that any defined bit describes, so the truthful value is 0.
async fn rop_arm_rop_get_store_state(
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
        let (_, idx) = decode_header3(cur)?;
        if sessions.with_handle(session_id, idx, |_| ()).is_none() {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        }
        crate::mapi::rops::RopGetStoreStateSuccess {
            input_handle_index: idx,
            return_value: RopErrorCode::Success,
            store_state: 0,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopGetAddressTypes` (0x49, [MS-OXCROPS] §2.2.7.3.2): the address types the
/// store handles. Stalwart delivers mail by SMTP address, so the truthful list
/// is `["SMTP"]` (a count and byte size prefix each string list).
async fn rop_arm_rop_get_address_types(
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
        let (_, idx) = decode_header3(cur)?;
        if sessions.with_handle(session_id, idx, |_| ()).is_none() {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        }
        crate::mapi::rops::RopGetAddressTypesSuccess {
            input_handle_index: idx,
            return_value: RopErrorCode::Success,
            address_types: vec!["SMTP".to_string()],
        }
        .encode(out);
    }
    Ok(())
}

/// `RopGetOwningServers` (0x42, [MS-OXCROPS] §2.2.3.6.2): the servers hosting
/// replicas of a PUBLIC folder. The gateway has no public-folder store, so no
/// public FID resolves and the truthful answer is `NotFound`
/// ([MS-OXCSTOR] §3.2.5.6). Answering success with the gateway hostname would
/// fabricate an owner (§2.2.1.6.2 requires database ESSDNs, not hostnames).
async fn rop_arm_rop_get_owning_servers(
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
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_u64_le()?;
        // The handle must exist for a well-formed request, but the folder is a
        // public FID the gateway does not host.
        if sessions.with_handle(session_id, idx, |_| ()).is_none() {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        }
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NotFound,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopPublicFolderIsGhosted` (0x45, [MS-OXCROPS] §2.2.3.7.1): `FolderId(8)`.
/// The gateway has no public-folder store. On a PRIVATE logon (where
/// [MS-OXCSTOR] §2.2.1.7.1 says the ROP SHOULD NOT be issued) `IsGhosted = 0`
/// is a benign answer. On a public-folder logon the requested FID is never in
/// the (nonexistent) public folder container, so answer `NotFound` instead of
/// telling the client a folder it cannot open exists and is not ghosted.
async fn rop_arm_rop_public_folder_is_ghosted(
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
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_u64_le()?;
        let is_private = sessions
            .with_session_mut(session_id, |s| s.is_private_logon())
            .unwrap_or(false);
        if !is_private {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        }
        crate::mapi::rops::RopPublicFolderIsGhostedSuccess {
            input_handle_index: idx,
            return_value: RopErrorCode::Success,
            is_ghosted: 0,
            servers: Vec::new(),
            cheap_servers_count: 0,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopSetSpooler` (0x47, [MS-OXCROPS] §2.2.7.4.1): `LogonId ·
/// InputHandleIndex`. Records that the client intends to act as a mail
/// spooler; the gateway submits directly, so the only effect is the recorded
/// intent.
async fn rop_arm_rop_set_spooler(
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
        let (_, idx) = decode_header3(cur)?;
        let known = sessions
            .with_session_mut(session_id, |s| {
                s.set_spooler();
            })
            .is_some();
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: if known {
                RopErrorCode::Success
            } else {
                RopErrorCode::NotFound
            },
        }
        .encode(out);
    }
    Ok(())
}

/// `RopSpoolerLockMessage` (0x48, [MS-OXCROPS] §2.2.7.5.1): `MessageId(8) ·
/// LockState(1)`. Applies the store-wide spooler lock ([MS-OXOMSG]
/// §3.3.5.6: 0 = lock, 1 = unlock, 2 = finished). `lstLock` fails with
/// `ecNotInQueue` when another client holds the lock; any other state is
/// `InvalidParameter`.
///
/// `lstFinished` is NOT a plain unlock: §3.3.5.6 also requires the store to
/// apply the message's disposition (`PidTagSentMailSvrEID`,
/// `PidTagDeleteAfterSubmit`), which this gateway cannot do for a message it
/// never spooled — submissions are synchronous and already filed. It answers
/// `NoSupport` instead of a success that claims a disposition was applied.
async fn rop_arm_rop_spooler_lock_message(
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
        let (_, idx) = decode_header3(cur)?;
        let message_id = cur.take_u64_le()?;
        let lock_state = cur.take_u8()?;
        let return_value = if lock_state > 2 {
            RopErrorCode::InvalidParameter
        } else {
            // A vanished session answers like an unregistered one rather than
            // writing no response at all (which would desynchronise the chain).
            let spooler = sessions
                .with_session_mut(session_id, |s| s.is_spooler())
                .unwrap_or(false);
            if !spooler {
                // [MS-OXOMSG] §3.3.5.6: only a session registered through
                // `RopSetSpooler` may take a spooler lock. Letting an
                // unregistered session take it would then refuse the real
                // spooler with `ecNotInQueue`.
                RopErrorCode::NoSupport
            } else if lock_state == 2 {
                // §3.3.5.6: finishing implies the store applies the submit
                // disposition; we did not spool the message, so claim nothing.
                RopErrorCode::NoSupport
            } else {
                // §3.3.5.6: `lstLock` fails when ANOTHER client holds the lock,
                // so the lock lives in the store-wide manager, not this session.
                let applied = if lock_state == 0 {
                    sessions.lock_message(*session_id, message_id)
                } else {
                    sessions.unlock_message(*session_id, message_id)
                };
                if applied {
                    RopErrorCode::Success
                } else {
                    RopErrorCode::NotInQueue
                }
            }
        };
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopTransportNewMail` (0x51, [MS-OXCROPS] §2.2.7.7.1): `MessageId(8) ·
/// FolderId(8) · MessageClass (NUL-terminated) · MessageFlags(4)`.
/// [MS-OXOMSG] §3.3.5.8 requires the store to raise a NewMail notification for
/// it. The ROP names the message and folder by MAPI ROW id, and the
/// notification feed addresses objects by backend id STRING (`build_notification_data`
/// re-derives the row with `folder_id_from_backend`), so a row id cannot be
/// published without inventing a backend id the client would then see. The
/// gateway therefore answers `NoSupport` rather than a success that queued
/// nothing; delivery notification is the JMAP push monitor, which already
/// feeds every `NewMail` subscriber.
async fn rop_arm_rop_transport_new_mail(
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
        let (_, idx) = decode_header3(cur)?;
        let _message_id = cur.take_u64_le()?;
        let _folder_id = cur.take_u64_le()?;
        let _message_class = cur.take_nul_terminated(255)?;
        let _message_flags = cur.take_u32_le()?;
        let known = sessions.with_handle(session_id, idx, |_| ()).is_some();
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: if known {
                RopErrorCode::NoSupport
            } else {
                RopErrorCode::NotFound
            },
        }
        .encode(out);
    }
    Ok(())
}

/// Install a STATIC search's captured result set on its handle — but only if
/// the criteria did not change while the search ran AND the snapshot is still
/// empty. `RopSetSearchCriteria` clears the snapshot and bumps
/// `criteria_generation`, so adopting rows from the OLD criteria would make
/// every later open of the static search serve them ([MS-OXCFOLD] §3.2.5.4: a
/// static search changes only on a restart). The emptiness check makes two
/// concurrent opens FIRST-WINS: the search that finishes first captures the
/// set, and the later finisher (which may have read a changed backend) does
/// not overwrite it.
/// Adopt this opener's rows as the STATIC search snapshot, then return the
/// authoritative snapshot to serve. The handle identity (`folder_id`) AND the
/// criteria generation must both still match what this opener captured: a
/// search folder REPLACED at the same handle index can otherwise reach the same
/// generation value and receive another search's rows (§3.2.5.4). Adoption is
/// FIRST-WINS — every competing opener of the same generation serves the one
/// retained snapshot instead of its own query's rows — and `None` means the
/// search was restarted or replaced, so this opener's stale rows must NOT be
/// served.
fn adopt_static_search_snapshot(
    sessions: &crate::mapi::session::SessionManager,
    session_id: &uuid::Uuid,
    handle_index: u8,
    generation: u64,
    folder_id: u64,
    rows: Vec<crate::mapi::session::TableRow>,
) -> Option<Vec<crate::mapi::session::TableRow>> {
    sessions
        .with_session_mut(session_id, |s| {
            if let Some(crate::mapi::session::Handle::SearchFolder {
                snapshot,
                criteria_generation: current,
                folder_id: current_folder_id,
                ..
            }) = s.handle_mut(handle_index)
                && *current == generation
                && *current_folder_id == folder_id
            {
                if snapshot.is_none() {
                    *snapshot = Some(rows);
                }
                return snapshot.clone();
            }
            None
        })
        .flatten()
}

/// Clear the in-flight marker of a search population. When the run was
/// ADOPTED, record that the search has been populated (so a later STOP no
/// longer suppresses an open) and lift any earlier STOP.
///
/// The flags are touched only while the handle still carries the `generation`
/// and `folder_id` this opener captured: a `SetSearchCriteria` restart (or a
/// folder replaced at the same handle index) that landed after adoption bumped
/// the generation and reset the flags, and a stale completion must NOT mark the
/// restarted search populated (which would make a later STOP a silent no-op).
///
/// LIMITATION: a completed population does NOT emit an [MS-OXCNOTIF]
/// `SearchCompleted` table notification; a client that registered a
/// notification sink learns of completion by polling `RopGetSearchCriteria`
/// (its state reaches `SEARCH_STATE_COMPLETE`) or by re-reading the contents
/// table. The notification's wire shape is not implemented (see ROADMAP).
fn finish_search_population(
    sessions: &crate::mapi::session::SessionManager,
    session_id: &uuid::Uuid,
    handle_index: u8,
    generation: u64,
    folder_id: u64,
    adopted: bool,
) {
    sessions.with_session_mut(session_id, |s| {
        if let Some(crate::mapi::session::Handle::SearchFolder {
            population_started,
            populated,
            stopped,
            criteria_generation: current,
            folder_id: current_folder,
            ..
        }) = s.handle_mut(handle_index)
            && *current == generation
            && *current_folder == folder_id
        {
            *population_started = false;
            if adopted {
                *populated = true;
                *stopped = false;
            }
        }
    });
}

async fn rop_arm_rop_set_search_criteria(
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
        // MS-OXCROPS §2.2.4.4.1 / [MS-OXCFOLD] §2.2.1.4.1: persist the search
        // folder's criteria. A zero-length RestrictionData (or FolderIds) means
        // "reuse the most recent criteria" and MUST NOT be zero on the first
        // search; a first search that omits either is InvalidParameter.
        let req = RopSetSearchCriteriaRequest::decode(cur)?;
        let return_value = sessions
            .with_session_mut(session_id, |s| match s.handle_mut(req.input_handle_index) {
                Some(Handle::SearchFolder {
                    restriction_data,
                    restriction,
                    folder_ids,
                    search_flags,
                    criteria_set,
                    snapshot,
                    criteria_generation,
                    population_started,
                    populated,
                    stopped,
                    ..
                }) => {
                    // §3.2.5.4: STOP cancels an INITIAL population; after it
                    // completed it has no effect. Searches here run to
                    // completion when the table is opened, so a STOP that
                    // reuses the criteria must not clear the snapshot or the
                    // flags (that made the next open return an empty table).
                    let stop_only = req.restriction_data.is_empty()
                        && req.folder_ids.is_empty()
                        && req.search_flags & SEARCH_FLAG_STOP != 0;
                    if stop_only {
                        return if *criteria_set {
                            // §3.2.5.4: STOP cancels an initial population and
                            // preserves a completed one. `stopped` makes an
                            // in-flight run discard its result and a not-yet-run
                            // search serve an empty table; after a completed
                            // population it has no effect.
                            if !*populated || *population_started {
                                *stopped = true;
                            }
                            RopErrorCode::Success
                        } else {
                            RopErrorCode::InvalidParameter
                        };
                    }
                    let data = if req.restriction_data.is_empty() {
                        if !*criteria_set {
                            return RopErrorCode::InvalidParameter;
                        }
                        restriction_data.clone()
                    } else {
                        req.restriction_data.clone()
                    };
                    let ids = if req.folder_ids.is_empty() {
                        if !*criteria_set {
                            return RopErrorCode::InvalidParameter;
                        }
                        folder_ids.clone()
                    } else {
                        req.folder_ids.clone()
                    };
                    // Decode a freshly supplied restriction packet; a partial or
                    // trailing-byte packet is malformed, not silently accepted.
                    if !req.restriction_data.is_empty() {
                        let mut b = Buf::new(&data);
                        match SRestriction::decode(&mut b) {
                            Ok(r) if b.remaining() == 0 => *restriction = r,
                            _ => return RopErrorCode::InvalidParameter,
                        }
                    }
                    *restriction_data = data;
                    *folder_ids = ids;
                    *search_flags = req.search_flags;
                    *criteria_set = true;
                    // §3.2.5.4: a (re)started search re-runs against current
                    // contents; a STATIC search re-captures its snapshot on the
                    // next contents-table open. The generation bump makes an
                    // IN-FLIGHT open from the old criteria refuse to install
                    // its (now stale) snapshot.
                    *snapshot = None;
                    *population_started = false;
                    *populated = false;
                    *stopped = false;
                    *criteria_generation = criteria_generation.wrapping_add(1);
                    RopErrorCode::Success
                }
                // Only a search folder has search criteria.
                _ => RopErrorCode::NoSupport,
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_search_criteria(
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
        let req = RopGetSearchCriteriaRequest::decode(cur)?;
        let result = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::SearchFolder {
                    restriction,
                    folder_ids,
                    search_flags,
                    population_started,
                    populated,
                    ..
                } => {
                    // [MS-OXCROPS] §2.2.4.5.1: `UseUnicode` selects whether the
                    // returned restriction uses PtypString or PtypString8
                    // strings. Re-encode the PARSED tree in that encoding
                    // rather than echoing the bytes the client happened to
                    // send in SetSearchCriteria. `Some(None)` means a Unicode
                    // predicate cannot be represented as ASCII.
                    let data = if req.include_restriction != 0 {
                        let mut encoded = Vec::new();
                        match restriction.encode_in_encoding(&mut encoded, req.use_unicode != 0) {
                            Ok(()) => Some(encoded),
                            Err(_) => None,
                        }
                    } else {
                        Some(Vec::new())
                    };
                    let ids = if req.include_folders != 0 {
                        folder_ids.clone()
                    } else {
                        Vec::new()
                    };
                    // The response SearchFlags describe the STATE of the
                    // completed search (§2.2.1.5.2), not the request bits.
                    // SEARCH_COMPLETE is only truthful once the population
                    // actually ran: a search that was STOPped (or never
                    // opened) before its first population is NOT complete, and
                    // must not be reported as an empty completed result.
                    let state = search_state_flags(*populated, *population_started, *search_flags);
                    Some(data.map(|data| (data, ids, state)))
                }
                _ => None,
            })
            .flatten();
        match result {
            // A `UseUnicode = 0` request for a non-ASCII predicate cannot be
            // answered in the ASCII encoding without changing it.
            Some(None) => RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::InvalidParameter,
            }
            .encode(out),
            // The response length fields are 16-bit. A restriction that
            // re-encodes past that (e.g. 17,000 ASCII chars promoted to UTF-16)
            // would advertise 65,535 bytes while writing the whole packet, so
            // the client would read the remainder as the next fields.
            Some(Some((restriction_data, folder_ids, _search_flags)))
                if restriction_data.len() > usize::from(u16::MAX)
                    || folder_ids.len() > usize::from(u16::MAX) =>
            {
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.input_handle_index,
                    return_value: RopErrorCode::NotEnoughMemory,
                }
                .encode(out);
            }
            Some(Some((restriction_data, folder_ids, search_flags))) => {
                RopGetSearchCriteriaSuccess {
                    input_handle_index: req.input_handle_index,
                    return_value: RopErrorCode::Success,
                    restriction_data,
                    logon_id: req.logon_id,
                    folder_ids,
                    search_flags,
                }
                .encode(out)
            }
            None => RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out),
        }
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
        let script = match fetch {
            Ok(script) => script,
            Err(e) => {
                let code = if e
                    .downcast_ref::<crate::jmap::RulesManagedByServer>()
                    .is_some()
                {
                    RopErrorCode::NoSupport
                } else {
                    RopErrorCode::DiskError
                };
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.output_handle_index,
                    return_value: code,
                }
                .encode(out);
                return Ok(());
            }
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
                    is_hierarchy: false,
                    is_contents: false,
                    column_set: Vec::new(),
                    rows,
                    window_start: 0,
                    page_source: None,
                    cursor: 0,
                    total,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                    collapse_state: Vec::new(),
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
                // A failed hierarchy read must surface as an error, never as an
                // empty permission table: an empty table tells the client the
                // folder has no sharing members, which is indistinguishable
                // from an outage and invites it to overwrite the real list.
                // The walk is PAGINATED (`query_all_mailboxes`): the unpaged
                // `query_mailboxes` may return only a server-clamped prefix, so
                // a valid folder handle naming a mailbox outside that prefix
                // would be reported as a vanished mailbox.
                let listing = match jc.query_all_mailboxes(username, pw).await {
                    Ok(listing) => listing,
                    Err(e) => {
                        tracing::warn!(error = %e, "Mailbox/query for permission table failed");
                        RopErrorResponse {
                            rop_id,
                            output_handle_index: req.output_handle_index,
                            return_value: RopErrorCode::DiskError,
                        }
                        .encode(out);
                        return Ok(());
                    }
                };
                let Some(mailbox) = listing
                    .mailboxes
                    .into_iter()
                    .find(|m| m.id.as_deref() == Some(backend))
                else {
                    // The handle names a mailbox the hierarchy no longer
                    // contains: fail closed rather than report "no members".
                    tracing::warn!(
                        mailbox_id = %backend,
                        "permission table: mailbox missing from the hierarchy listing"
                    );
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: req.output_handle_index,
                        return_value: RopErrorCode::DiskError,
                    }
                    .encode(out);
                    return Ok(());
                };
                mailbox
                    .share_with
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(principal, rights)| PermissionRowSource {
                        member_id: store::folder_id_from_backend(&principal) as i64,
                        member_rights: crate::mapi::rules::jmap_rights_to_mapi(&rights),
                        member_name: principal,
                    })
                    .collect()
            }
            _ => {
                // No backend/credentials: the gateway cannot know the sharing
                // list, so it must not fabricate an empty one.
                RopErrorResponse {
                    rop_id,
                    output_handle_index: req.output_handle_index,
                    return_value: RopErrorCode::DiskError,
                }
                .encode(out);
                return Ok(());
            }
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
                    is_hierarchy: false,
                    is_contents: false,
                    column_set: Vec::new(),
                    rows,
                    window_start: 0,
                    page_source: None,
                    cursor: 0,
                    total,
                    restriction: crate::mapi::restrict::SRestriction::default(),
                    sort_orders: Vec::new(),
                    next_bookmark: 0,
                    collapse_state: Vec::new(),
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
        Err(e)
            if e.downcast_ref::<crate::jmap::RulesManagedByServer>()
                .is_some() =>
        {
            tracing::warn!(error = %e, "modify-rules: backend owns the rule script");
            return RopErrorCode::NoSupport;
        }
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
    // Stalwart v1.2.2+ refuses an oversized SieveScript blob outright, which
    // would leave every rule unapplied; keep the script writable by trimming it
    // to its `require` block and report the truncation.
    let new_script = if new_script.len() > mrules::MAX_SIEVE_SCRIPT_BYTES {
        tracing::warn!(
            bytes = new_script.len(),
            limit = mrules::MAX_SIEVE_SCRIPT_BYTES,
            "modify-rules: rendered Sieve script exceeds the backend limit; keeping only the require block"
        );
        mrules::truncate_script_to_headers(&new_script, mrules::MAX_SIEVE_SCRIPT_BYTES)
    } else {
        new_script
    };
    let _ = rendered; // ST_ERROR bits persisted in the block itself
    if remove_failed || modify_of_unknown_rule {
        RopErrorCode::InvalidParameter
    } else {
        match jc.set_sieve_script(&new_script, username, pw).await {
            Ok(()) => RopErrorCode::Success,
            Err(e)
                if e.downcast_ref::<crate::jmap::RulesManagedByServer>()
                    .is_some() =>
            {
                tracing::warn!(error = %e, "modify-rules: backend owns the rule script");
                RopErrorCode::NoSupport
            }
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

/// Classify the recipient ROP target: `Ok(false)` for a mail message whose
/// recipients can be staged, `Ok(true)` for a non-mail message (a
/// Calendar/Contacts mirror has no recipient table), `Err` for a missing
/// handle or an attachment handle.
fn recipient_target(ctx: &RopContext<'_>, handle: u8) -> Result<bool, RopErrorCode> {
    let target = ctx
        .sessions
        .with_handle(ctx.session_id, handle, |h| match h {
            Handle::Message { kind, .. } => Some(*kind != FolderKind::Mail),
            Handle::Attachment { .. } => None,
            _ => Some(true),
        })
        .flatten();
    match target {
        Some(non_mail) => Ok(non_mail),
        None => Err(RopErrorCode::NoSupport),
    }
}

async fn rop_arm_rop_modify_recipients(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopModifyRecipientsRequest::decode(cur)?;
        let code = match recipient_target(ctx, req.input_handle_index) {
            Ok(false) => {
                if let Err(code) = ensure_compose(ctx, req.input_handle_index).await {
                    code
                } else {
                    stage_recipient_rows(ctx, req.input_handle_index, &req.rows)
                }
            }
            Ok(true) => RopErrorCode::NoSupport,
            Err(code) => code,
        };
        RopErrorResponse {
            rop_id,
            output_handle_index: req.input_handle_index,
            return_value: code,
        }
        .encode(out);
    }
    Ok(())
}

/// Apply `ModifyRecipientRow` entries to the staged composition. A row with
/// no body removes the recipient with that `RowId`; a row with an SMTP
/// address upserts it. A non-SMTP row (an X500 DN the gateway cannot resolve)
/// is skipped rather than failing the whole ROP.
fn stage_recipient_rows(
    ctx: &RopContext<'_>,
    handle: u8,
    rows: &[crate::mapi::rops::ModifyRecipientRow],
) -> RopErrorCode {
    use crate::mapi::compose::{RECIPIENT_BCC, RECIPIENT_CC, RECIPIENT_TO};
    ctx.sessions
        .with_session_mut(ctx.session_id, |s| {
            let compose = s.compose_mut(handle);
            for row in rows {
                let Some(parsed) = row.row.as_ref() else {
                    compose.remove_recipient(row.row_id);
                    continue;
                };
                if !parsed.address_type.is_empty()
                    && !parsed.address_type.eq_ignore_ascii_case("SMTP")
                {
                    tracing::warn!(
                        address_type = %parsed.address_type,
                        "skipping a recipient with a non-SMTP address type"
                    );
                    continue;
                }
                let email = parsed.best_email().trim();
                if email.is_empty() {
                    continue;
                }
                let recipient_type = match row.recipient_type {
                    RECIPIENT_CC => RECIPIENT_CC,
                    RECIPIENT_BCC => RECIPIENT_BCC,
                    _ => RECIPIENT_TO,
                };
                if !compose.upsert_recipient(
                    row.row_id,
                    recipient_type,
                    parsed.display_name.trim().to_string(),
                    email.to_string(),
                ) {
                    return RopErrorCode::NotEnoughMemory;
                }
            }
            RopErrorCode::Success
        })
        .unwrap_or(RopErrorCode::NotFound)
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

/// Cap on the opaque `CollapseState` a client may persist on a table handle
/// ([MS-OXCROPS] §2.2.5.19). The state is client-defined; the bound stops one
/// ROP from pinning arbitrary memory across the session's 256 handles.
const MAX_COLLAPSE_STATE_BYTES: usize = 32 * 1024;

/// Fixed prefix of the gateway's `CollapseState` blob:
/// `Version(1)=1 · RowId(8 LE) · RowInstanceNumber(4 LE) · ClientLen(2 LE)`.
/// §2.2.2.19.2 defines the blob as opaque server data whose only contract is
/// that `RopSetCollapseState` can rebuild the table state, including the
/// cursor row named in the request — so the row has to travel inside it.
const COLLAPSE_STATE_HEADER_BYTES: usize = 15;
const COLLAPSE_STATE_VERSION: u8 = 1;

/// Wrap the client's opaque collapse payload with the row it preserves.
/// `client` must already be within [`MAX_COLLAPSE_STATE_BYTES`] — the callers
/// reject an oversized payload rather than silently truncating it (a truncated
/// state would restore a DIFFERENT table view than the client saved).
fn encode_collapse_state(row_id: u64, instance: u32, client: &[u8]) -> Vec<u8> {
    let client = &client[..client.len().min(MAX_COLLAPSE_STATE_BYTES)];
    let mut out = Vec::with_capacity(COLLAPSE_STATE_HEADER_BYTES + client.len());
    out.push(COLLAPSE_STATE_VERSION);
    out.extend_from_slice(&row_id.to_le_bytes());
    out.extend_from_slice(&instance.to_le_bytes());
    out.extend_from_slice(&u16::try_from(client.len()).unwrap_or(0).to_le_bytes());
    out.extend_from_slice(client);
    out
}

/// Split a `CollapseState` this gateway produced into
/// `(RowId, RowInstanceNumber, client payload)`. `None` for a foreign or
/// truncated blob.
fn decode_collapse_state(state: &[u8]) -> Option<(u64, u32, &[u8])> {
    if state.len() < COLLAPSE_STATE_HEADER_BYTES || state[0] != COLLAPSE_STATE_VERSION {
        return None;
    }
    let mut id = [0u8; 8];
    id.copy_from_slice(state.get(1..9)?);
    let mut instance = [0u8; 4];
    instance.copy_from_slice(state.get(9..13)?);
    let mut len = [0u8; 2];
    len.copy_from_slice(state.get(13..15)?);
    let payload = state.get(COLLAPSE_STATE_HEADER_BYTES..)?;
    let declared = usize::from(u16::from_le_bytes(len));
    // The declared payload length must account for EVERY remaining byte: a
    // short declaration would let a caller smuggle trailing bytes past the
    // size cap and have them silently dropped by a later Get.
    if declared != payload.len() {
        return None;
    }
    Some((
        u64::from_le_bytes(id),
        u32::from_le_bytes(instance),
        payload,
    ))
}

/// The `RowId` embedded in a `CollapseState` this gateway produced, or `None`
/// for a foreign/short blob (the caller then falls back to the table cursor).
fn decode_collapse_state_row(state: &[u8]) -> Option<u64> {
    decode_collapse_state(state).map(|(row_id, _, _)| row_id)
}

async fn rop_arm_rop_set_collapse_state(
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
        // [MS-OXCROPS] §2.2.5.19.1: persist the collapse state on the table
        // handle so `RopGetCollapseState` can echo it back, and return a
        // bookmark for the row the state preserves (§2.2.2.20).
        let req = RopSetCollapseStateRequest::decode(cur)?;
        // [MS-OXCTABL] §3.2.5.20: a collapse state is only valid on a CONTENTS
        // table; every other table (hierarchy, attachment, rules, permissions)
        // is ecNotSupported. The request body is already consumed, so the
        // following ROPs stay aligned.
        let contents = sessions
            .with_handle(session_id, req.input_handle_index, |h| match h {
                Handle::Table { is_contents, .. } => Some(*is_contents),
                _ => None,
            })
            .unwrap_or(None);
        if contents == Some(false) {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        // A blob that claims this gateway's version but fails to decode is
        // malformed, not a foreign state: refuse it instead of storing bytes a
        // later Get would reinterpret.
        if req
            .collapse_state
            .first()
            .is_some_and(|b| *b == COLLAPSE_STATE_VERSION)
            && decode_collapse_state(&req.collapse_state).is_none()
        {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::InvalidParameter,
            }
            .encode(out);
            return Ok(());
        }
        // Bound the CLIENT payload: a state this gateway produced carries a
        // 15-byte envelope, a foreign one is all payload. Either way, one past
        // the cap is refused — never truncated.
        let client_len = decode_collapse_state(&req.collapse_state)
            .map(|(_, _, payload)| payload.len())
            .unwrap_or(req.collapse_state.len());
        if client_len > MAX_COLLAPSE_STATE_BYTES {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        // §3.2.5.20: restoring a collapse state also moves the table cursor to
        // the preserved row. Store the state and move the cursor in ONE
        // session write so the two cannot diverge, and return the bookmark of
        // that row (§2.2.5.19.2). The 4-byte form is what
        // `RopSeekRowBookmark` decodes.
        let (return_value, bookmark) = sessions
            .with_session_mut(session_id, |s| match s.handle_mut(req.input_handle_index) {
                Some(Handle::Table {
                    collapse_state,
                    rows,
                    cursor,
                    window_start,
                    column_set,
                    restriction,
                    kind,
                    parent_backend_id,
                    ..
                }) => {
                    *collapse_state = req.collapse_state.clone();
                    let wanted_row = decode_collapse_state_row(&req.collapse_state);
                    let view: Vec<usize> = if table_unrestricted(restriction) {
                        (0..rows.len()).collect()
                    } else {
                        filtered_indices(rows, column_set, restriction, *kind, parent_backend_id)
                    };
                    let target = match wanted_row {
                        Some(id) => view
                            .iter()
                            .position(|ix| rows.get(*ix).is_some_and(|r| r.row_id == id)),
                        None => Some(*cursor).filter(|pos| *pos < view.len()),
                    };
                    match target.and_then(|pos| view.get(pos).map(|ix| (pos, *ix))) {
                        Some((pos, ix)) => {
                            *cursor = if table_unrestricted(restriction) {
                                usize::try_from(window_start.saturating_add(pos as u64))
                                    .unwrap_or(usize::MAX)
                            } else {
                                pos
                            };
                            let row_id = rows.get(ix).map(|r| r.row_id).unwrap_or(0);
                            (
                                RopErrorCode::Success,
                                u32::try_from(row_id & 0xFFFF_FFFF)
                                    .unwrap_or(0)
                                    .to_le_bytes()
                                    .to_vec(),
                            )
                        }
                        None => (RopErrorCode::Success, Vec::new()),
                    }
                }
                _ => (RopErrorCode::NotFound, Vec::new()),
            })
            .unwrap_or_else(|| (RopErrorCode::NotFound, Vec::new()));
        if return_value == RopErrorCode::Success {
            out.push(rop_id.to_u8());
            out.push(req.input_handle_index);
            out.extend_from_slice(&RopErrorCode::Success.to_u32().to_le_bytes());
            let size = u16::try_from(bookmark.len()).unwrap_or(0);
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&bookmark);
        } else {
            RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value,
            }
            .encode(out);
        }
    }
    Ok(())
}

// `RopSetPropertiesNoReplicate` (0x79) / `RopDeletePropertiesNoReplicate`
// (0x7A) have byte-identical request grammars to their replicating twins
// (§2.2.8.7.1 vs §2.2.8.6.1, §2.2.8.9.1 vs §2.2.8.8.1) and only differ in
// whether the server propagates the change to other replicas. The gateway is
// the single replica, so applying the write locally IS the whole operation.
async fn rop_arm_rop_set_properties_no_replicate(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_rop_set_properties(rop_id, cur, out, ctx).await
}

async fn rop_arm_rop_delete_properties_no_replicate(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    rop_arm_rop_delete_properties(rop_id, cur, out, ctx).await
}

async fn rop_arm_rop_write_and_commit_stream(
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
        // §2.2.9.12: write the bytes then commit. The staged buffer is flushed
        // to JMAP at `RopSaveChangesMessage`, so staging here (with the same
        // ceilings) IS the commit; the response is identical to RopWriteStream
        // with RopId 0x90.
        let req = RopWriteAndCommitStreamRequest::decode(cur)?;
        let (return_value, written) =
            stage_stream_write(sessions, session_id, cfg, req.input_handle_index, &req.data);
        RopWriteStreamSuccess {
            input_handle_index: req.input_handle_index,
            return_value,
            written_size: written,
        }
        .encode_with_id(out, rop_id);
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
        // [MS-OXCFXICS] §3.2.5.9.4.8: a server that accepts this ROP MUST add
        // the supplied ID ranges to its deleted-item list. The gateway does
        // not maintain that list (MAPI ids are minted from JMAP ids, never
        // from client GIDs), so acknowledging the request would be a false
        // success. The ROP is informational, so the typed unsupported result
        // is the honest answer until the list exists.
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
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // §2.2.3.10 / [MS-OXCSTOR] §2.2.1.10: long-term ids of PUBLIC folders
        // holding this user's cached read/unread data. The gateway hosts no
        // public folders, so the truthful answer is an empty array (the field
        // may be zero), not NoSupport.
        let req = RopGetPerUserLongTermIdsRequest::decode(cur)?;
        RopGetPerUserLongTermIdsSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
            long_term_ids: Vec::new(),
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
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _reserved = cur.take_u32_le()?;
        let code = match recipient_target(ctx, idx) {
            Ok(false) => {
                if let Err(code) = ensure_compose(ctx, idx).await {
                    code
                } else {
                    ctx.sessions.with_session_mut(ctx.session_id, |s| {
                        s.compose_mut(idx).clear_recipients();
                    });
                    RopErrorCode::Success
                }
            }
            Ok(true) => RopErrorCode::NoSupport,
            Err(code) => code,
        };
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: code,
        }
        .encode(out);
    }
    Ok(())
}

// AbortSubmit (0x34, §2.2.7.2.1): FolderId (8) + MessageId (8). A submission
// is performed synchronously by `RopSubmitMessage`/`RopTransportSend` within
// the request that starts it, so no submission is ever pending to abort. The
// truthful answer is `NotFound` (the message is not in a submission queue).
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
            return_value: RopErrorCode::NotFound,
        }
        .encode(out);
    }
    Ok(())
}

// SetReceiveFolder (0x26) is implemented above (session receive-folder map).

/// Encode a short-term `ObjectId` as a 24-byte `LongTermID`
/// ([MS-OXCDATA] §2.2.1.3.1): `DatabaseGuid(16) · GlobalCounter(6) · Pad(2)`.
///
/// `DatabaseGuid` is the mailbox's advertised replica GUID
/// ([MS-OXCSTOR] §2.2.1.1.2), `Pad` is zero, and the `GlobalCounter` is the
/// ObjectId's OWN low 48 bits — §3.2.5.8 requires the conversion to retain the
/// input id's counter and replace only the replica id, so no private mapping
/// table is involved and the reverse conversion needs none either.
fn encode_long_term_id(replica_guid: [u8; 16], counter: u64) -> [u8; 24] {
    let mut ltid = [0u8; 24];
    ltid[..16].copy_from_slice(&replica_guid);
    // The GlobalCounter is the same 6-byte high-order-first value the Folder/
    // Message ID carries ([MS-OXCFXICS] §2.2.2.5), so it is written big-endian.
    ltid[16..22].copy_from_slice(&counter.to_be_bytes()[2..]);
    ltid
}

/// Split a `LongTermID` into `(DatabaseGuid, GlobalCounter)`. `None` for a
/// truncated id or a GUID that is not this mailbox's replica.
fn decode_long_term_id(ltid: &[u8], replica_guid: [u8; 16]) -> Option<u64> {
    if ltid.len() != 24 || ltid[..16] != replica_guid {
        return None;
    }
    let mut counter = [0u8; 8];
    counter[2..].copy_from_slice(ltid.get(16..22)?);
    Some(u64::from_be_bytes(counter))
}

// LongTermIdFromId (0x43): ObjectId (8) only. The ObjectId is
// `REPLID(16) · GlobalCounter(48)` ([MS-OXCDATA] §2.2.1.3.1), so the wire id
// keeps the counter verbatim and swaps in this store's replica GUID
// ([MS-OXCSTOR] §3.2.5.8) — pure, no storage, no per-object allocation.
async fn rop_arm_rop_long_term_id_from_id(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let object_id = cur.take_u64_le()?;
        // [MS-OXCSTOR] §3.2.5.8: the ObjectId's REPLID MUST name an entry in
        // the REPLID/REPLGUID mapping table, and a zero REPLID is invalid.
        // This store has exactly one replica (`store::REPLID`), so any other
        // value is ecNotFound — never silently mapped to this mailbox's GUID.
        let replid = crate::mapi::store::replid_from_object_id(object_id);
        if replid == 0 || replid != crate::mapi::store::REPLID {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        }
        RopLongTermIdFromIdSuccess {
            input_handle_index: idx,
            return_value: RopErrorCode::Success,
            long_term_id: encode_long_term_id(
                crate::mapi::logon::replica_guid(ctx.username),
                crate::mapi::store::gid_from_object_id(object_id),
            ),
        }
        .encode(out);
    }
    Ok(())
}

// IdFromLongTermId (0x44): LongTermId (24). §3.2.5.9 explicitly excludes any
// object-existence or prior-assignment check: the ObjectId is CONSTRUCTED from
// the mapped REPLID and the supplied counter, so an id the gateway never
// converted (a client-reserved GID, say) still converts.
async fn rop_arm_rop_id_from_long_term_id(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let long_term_id = cur.take_bytes(24)?;
        let replica = crate::mapi::logon::replica_guid(ctx.username);
        match decode_long_term_id(long_term_id, replica) {
            Some(counter) => RopIdFromLongTermIdSuccess {
                input_handle_index: idx,
                return_value: RopErrorCode::Success,
                object_id: crate::mapi::store::object_id_from_gid(counter),
            }
            .encode(out),
            // A GUID that is not this mailbox's replica: the id belongs to
            // another store, so it has no ObjectId here.
            None => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out),
        }
    }
    Ok(())
}

/// `RopReadPerUserInformation` (0x63, [MS-OXCROPS] §2.2.3.12.1): `FolderId`
/// (a 24-byte LongTermID) · Reserved(1) · DataOffset(4) · MaxDataSize(2).
/// Per-user information exists only for public folders, which this gateway
/// does not host, so the answer is `NotFound`. The whole body is consumed so a
/// following ROP in the same Execute chain stays aligned.
async fn rop_arm_rop_read_per_user_information(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_bytes(24)?;
        let _reserved = cur.take_u8()?;
        let _data_offset = cur.take_u32_le()?;
        let _max_data_size = cur.take_u16_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NotFound,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopWritePerUserInformation` (0x64, [MS-OXCROPS] §2.2.3.13.1): `FolderId`
/// (24-byte LongTermID) · HasFinished(1) · DataOffset(4) · DataSize(2) · Data
/// · ReplGuid(16, present only when `DataOffset == 0` AND the logon was
/// created with `LogonFlags.Private`). `HasFinished` does NOT control the
/// field: consuming it on the wrong condition ate 16 bytes of the following
/// ROP (or left a GUID in the chain). No public folders exist here, so the
/// answer is `NotFound`; the exact body is consumed regardless.
async fn rop_arm_rop_write_per_user_information(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let _folder_id = cur.take_bytes(24)?;
        let _has_finished = cur.take_u8()?;
        let data_offset = cur.take_u32_le()?;
        let data_size = usize::from(cur.take_u16_le()?);
        let _data = cur.take_bytes(data_size)?;
        let private_logon = ctx
            .sessions
            .with_session_mut(ctx.session_id, |s| s.is_private_logon())
            .unwrap_or(false);
        if data_offset == 0 && private_logon {
            let _repl_guid = cur.take_bytes(16)?;
        }
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NotFound,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopGetPerUserGuid` (0x61, [MS-OXCROPS] §2.2.3.11.1): `LongTermId(24)`.
/// Public-folder per-user information does not exist in this store, so
/// `NotFound` (the whole body is consumed to keep the chain aligned).
async fn rop_arm_rop_get_per_user_guid(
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
            return_value: RopErrorCode::NotFound,
        }
        .encode(out);
    }
    Ok(())
}

/// [MS-OXCSTOR] §3.2.3: the receive-folder rows a mailbox starts with.
const RECEIVE_FOLDER_DEFAULT_CLASSES: [&str; 4] = ["", "IPM", "Report.IPM", "IPC"];

/// Current UTC time as a FILETIME (100 ns ticks since 1601-01-01), for the
/// receive-folder table's `PidTagLastModificationTime` column (§2.2.1.4.2).
fn now_filetime() -> u64 {
    const FILETIME_EPOCH_OFFSET: i64 = 116_444_736_000_000_000;
    chrono::Utc::now()
        .timestamp_millis()
        .checked_mul(10_000)
        .and_then(|ticks| ticks.checked_add(FILETIME_EPOCH_OFFSET))
        .and_then(|ticks| u64::try_from(ticks).ok())
        .unwrap_or(0)
}

/// Validate a receive-folder `MessageClass` per [MS-OXCSTOR] §2.2.1.2.1:
/// printable ASCII, no leading/trailing/adjacent periods, non-empty and ≤254
/// bytes (the 255-byte limit includes the NUL the wire carries).
fn valid_message_class(class: &str) -> bool {
    !class.is_empty()
        && class.len() < 255
        && class.bytes().all(|b| (32..=126).contains(&b))
        && !class.starts_with('.')
        && !class.ends_with('.')
        && !class.contains("..")
}

/// `RopSetReceiveFolder` class rules (§2.2.1.3.1). Unlike a general message
/// class the EMPTY string is valid here — it is the default row — and only the
/// combination of an empty class with a zero FolderId is an error (§3.2.5.3).
fn valid_receive_folder_class(class: &str) -> bool {
    class.is_empty() || valid_message_class(class)
}

/// §3.2.3: "" / "IPM" / "Report.IPM" deliver to the Inbox, "IPC" to Root.
fn receive_folder_is_root_default(class: &str) -> bool {
    class.eq_ignore_ascii_case("IPC")
}

/// Build one `StandardPropertyRow` body for the receive-folder table
/// ([MS-OXCROPS] §2.2.3.4.2 / [MS-OXCSTOR] §2.2.1.4.2): the fixed three-column
/// `ValueArray` `PidTagFolderId` (PtypInteger64) · `PidTagMessageClass`
/// (PtypString8, NUL-terminated ASCII) · `PidTagLastModificationTime`
/// (PtypTime), in that order and no others. A missing third value makes the
/// client read the next row's Flag byte as the FILETIME.
fn receive_folder_row(class: &str, folder_id: u64, modified: u64) -> Vec<u8> {
    use crate::mapi::data::PropertyValue;
    let mut row = Vec::with_capacity(1 + 8 + class.len() + 1 + 8);
    row.push(0x00); // StandardPropertyRow flag: all values present.
    PropertyValue::Integer64(folder_id as i64).encode(&mut row);
    PropertyValue::String8(class.to_string()).encode(&mut row);
    PropertyValue::Time(modified).encode(&mut row);
    row
}

/// Resolve the mailbox's Inbox FID through the JMAP `inbox` role.
async fn resolve_inbox_fid(ctx: &RopContext<'_>) -> Result<u64, RopErrorCode> {
    let (Some(jc), Some(pw)) = (ctx.jmap, ctx.password) else {
        return Err(RopErrorCode::DiskError);
    };
    let account = jc.get_account_id(ctx.username, pw).await.map_err(|e| {
        tracing::warn!(error = %e, "receive folder: account lookup failed");
        RopErrorCode::DiskError
    })?;
    if account.is_empty() {
        return Err(RopErrorCode::DiskError);
    }
    let ids = jc
        .get_mailbox_ids_for_role(&account, "inbox", ctx.username, pw)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "receive folder: inbox lookup failed");
            RopErrorCode::DiskError
        })?;
    ids.first()
        .map(|id| store::folder_id_from_backend(id))
        .ok_or(RopErrorCode::DiskError)
}

/// Load the persisted receive-folder table into the session's working set. A
/// read failure is a typed error: serving a table with no rows would tell the
/// client that the mailbox has no receive folder at all.
async fn load_receive_folders(ctx: &RopContext<'_>) -> Result<(), RopErrorCode> {
    let Some(storage) = ctx.storage else {
        return Ok(());
    };
    // Capture the mutation generation AND a START ticket BEFORE the read: a
    // `SetReceiveFolder` that commits while this read is in flight already
    // mirrored its row into the session, so adopting the older snapshot would
    // resurrect the previous folder id. The ticket orders two concurrent
    // refreshes by START time, so an older read can never overwrite a newer
    // one even when neither saw a mutation.
    let (generation, ticket) = ctx
        .sessions
        .with_session_mut(ctx.session_id, |s| {
            (
                s.receive_folders_generation(),
                s.begin_receive_folder_refresh(),
            )
        })
        .unwrap_or((0, 0));
    let rows = storage
        .get_mapi_receive_folders(ctx.username)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "receive folder: table read failed");
            RopErrorCode::DiskError
        })?;
    // A row written by a build whose ObjectId layout put the ReplicaId in the
    // HIGH half can never resolve: every folder id this build issues carries
    // `REPLID` in the low 16 bits ([MS-OXCDATA] §2.2.1.3.1). Drop such a row
    // so the §3.2.3 defaults re-seed and the client can re-register it — the
    // alternative is answering `RopGetReceiveFolder` with an id
    // `RopOpenFolder` rejects.
    let rows = rows
        .into_iter()
        .filter(|(key, _, folder_id, _)| {
            let current = crate::mapi::store::is_current_folder_id_layout(*folder_id);
            if !current {
                tracing::warn!(
                    class = %key,
                    "receive folder: dropping a row written with a foreign ObjectId layout"
                );
            }
            current
        })
        .collect::<Vec<_>>();
    ctx.sessions.with_session_mut(ctx.session_id, |s| {
        s.replace_receive_folders_if_unchanged(generation, ticket, rows);
    });
    Ok(())
}

/// Persist one row to the store (when configured) and mirror it into the
/// session's working set. The store write happens first: a failed write is a
/// typed error and leaves the session unchanged, so a registration is never
/// acknowledged before it is durable.
async fn persist_receive_folder(
    ctx: &RopContext<'_>,
    class: &str,
    folder_id: u64,
    modified: u64,
) -> Result<(), RopErrorCode> {
    if let Some(storage) = ctx.storage {
        storage
            .set_mapi_receive_folder(
                ctx.username,
                &class.to_ascii_lowercase(),
                class,
                folder_id,
                modified,
            )
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "receive folder: write failed");
                RopErrorCode::DiskError
            })?;
    }
    ctx.sessions.with_session_mut(ctx.session_id, |s| {
        s.set_receive_folder(class, folder_id, modified)
    });
    Ok(())
}

/// Seed one §3.2.3 default WITHOUT overwriting a registration that already
/// exists. The defaults are applied to every mailbox on first use; an upsert
/// would silently replace a client's own `SetReceiveFolder` (e.g. "" →
/// Archive) with Inbox on the next session.
async fn seed_receive_folder(
    ctx: &RopContext<'_>,
    class: &str,
    folder_id: u64,
    modified: u64,
) -> Result<(), RopErrorCode> {
    let key = class.to_ascii_lowercase();
    // A `SetReceiveFolder` that commits while the insert is in flight is
    // NEWER; adopting the insert's row would overwrite it. A refresh that
    // STARTED AFTER this seed is ordered by the START ticket, so it cannot be
    // overwritten by this seed's stale insert result.
    let (generation, ticket) = ctx
        .sessions
        .with_session_mut(ctx.session_id, |s| {
            (
                s.receive_folders_generation(),
                s.begin_receive_folder_refresh(),
            )
        })
        .unwrap_or((0, 0));
    if let Some(storage) = ctx.storage {
        // The stored row wins: a concurrent session may have registered the
        // class (or another default) while this one was resolving the Inbox.
        let (explicit, stored_fid, stored_modified) = storage
            .insert_mapi_receive_folder_if_absent(ctx.username, &key, class, folder_id, modified)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "receive folder: seed failed");
                RopErrorCode::DiskError
            })?;
        // A pre-upgrade row cannot resolve, so it is not "present": overwrite
        // it with the seed instead of mirroring an id `RopOpenFolder` rejects.
        // The replace is a CAS on the legacy FID: if a concurrent
        // `SetReceiveFolder` already re-pointed the class to a valid folder,
        // the CAS matches nothing and the WINNING row is adopted instead, so
        // the seed never clobbers a newer explicit registration.
        if !crate::mapi::store::is_current_folder_id_layout(stored_fid) {
            tracing::warn!(
                class = %key,
                "receive folder: replacing a row written with a foreign ObjectId layout"
            );
            let winning = storage
                .replace_mapi_receive_folder_if_unchanged(
                    ctx.username,
                    &key,
                    class,
                    stored_fid,
                    folder_id,
                    modified,
                )
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, "receive folder: replace failed");
                    RopErrorCode::DiskError
                })?;
            if let Some((explicit, fid, modi)) = winning {
                ctx.sessions.with_session_mut(ctx.session_id, |s| {
                    s.replace_legacy_receive_folder_if_unchanged(
                        generation, ticket, &explicit, fid, modi,
                    )
                });
            }
            return Ok(());
        }
        ctx.sessions.with_session_mut(ctx.session_id, |s| {
            s.set_receive_folder_if_unchanged(
                generation,
                ticket,
                &explicit,
                stored_fid,
                stored_modified,
            )
        });
    } else {
        ctx.sessions.with_session_mut(ctx.session_id, |s| {
            if !s.has_receive_folder(class) {
                s.set_receive_folder(class, folder_id, modified);
            }
        });
    }
    Ok(())
}

/// Seed the "IPC" default (§3.2.3). It targets the mailbox Root, so it needs no
/// backend lookup and is always resolvable.
///
/// Seeded only while the table is still EMPTY (first use). The client may
/// delete the IPC row with `RopSetReceiveFolder(IPC, 0)` (§3.2.5.3); re-seeding
/// it on every lookup would resurrect a registration the client removed. The
/// other §3.2.3 defaults (`""`, `IPM`, `Report.IPM`) are refused by
/// `RopSetReceiveFolder` and therefore always remain, so a table that is
/// non-empty can never be a fresh mailbox.
async fn seed_root_receive_folder(ctx: &RopContext<'_>) -> Result<(), RopErrorCode> {
    let missing = ctx
        .sessions
        .with_session_mut(ctx.session_id, |s| s.receive_folder_entries().is_empty())
        .ok_or(RopErrorCode::NotFound)?;
    if !missing {
        return Ok(());
    }
    let root = store::folder_id_from_backend("ROOT");
    seed_receive_folder(ctx, "IPC", root, now_filetime()).await
}

/// Seed the Inbox-backed defaults (§3.2.3: "", "IPM", "Report.IPM"). Only
/// called when a lookup actually needs them, so a mailbox whose table is
/// already persisted never re-resolves the Inbox.
async fn seed_inbox_receive_folders(ctx: &RopContext<'_>) -> Result<(), RopErrorCode> {
    let Some(missing) = ctx.sessions.with_session_mut(ctx.session_id, |s| {
        RECEIVE_FOLDER_DEFAULT_CLASSES
            .iter()
            .copied()
            .filter(|class| !receive_folder_is_root_default(class) && !s.has_receive_folder(class))
            .collect::<Vec<_>>()
    }) else {
        return Err(RopErrorCode::NotFound);
    };
    if missing.is_empty() {
        return Ok(());
    }
    let inbox = resolve_inbox_fid(ctx).await?;
    let modified = now_filetime();
    for class in missing {
        seed_receive_folder(ctx, class, inbox, modified).await?;
    }
    Ok(())
}

/// The FIDs the user's mailbox actually contains, for the §3.2.5.3 rule that a
/// receive folder MUST be a folder within it. A missing backend or a failed
/// lookup is a typed error, never an unvalidated accept.
async fn mailbox_folder_ids(
    ctx: &RopContext<'_>,
) -> Result<std::collections::HashSet<u64>, RopErrorCode> {
    // No backend configured means no folder can be validated: the caller must
    // refuse the registration rather than accept an unverifiable FID.
    let (Some(jc), Some(pw)) = (ctx.jmap, ctx.password) else {
        return Err(RopErrorCode::DiskError);
    };
    let account = jc.get_account_id(ctx.username, pw).await.map_err(|e| {
        tracing::warn!(error = %e, "receive folder: account lookup failed");
        RopErrorCode::DiskError
    })?;
    if account.is_empty() {
        return Err(RopErrorCode::DiskError);
    }
    let listing = jc
        .query_all_mailboxes(ctx.username, pw)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "receive folder: mailbox listing failed");
            RopErrorCode::DiskError
        })?;
    let mut known = std::collections::HashSet::with_capacity(listing.mailboxes.len() + 1);
    known.insert(store::folder_id_from_backend("ROOT"));
    for mailbox in &listing.mailboxes {
        if let Some(id) = mailbox.id.as_deref() {
            known.insert(store::folder_id_from_backend(id));
        }
    }
    Ok(known)
}

/// `RopGetReceiveFolder` (0x27, [MS-OXCROPS] §2.2.3.2): resolve the class
/// through its parent classes ([MS-OXCSTOR] §2.2.1.2) over the mailbox's
/// persisted table, seeding the §3.2.3 defaults when the class is otherwise
/// unresolved. An unresolvable class is a typed error, never a false Success.
async fn rop_arm_rop_get_receive_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = RopGetReceiveFolderRequest::decode(cur)?;
        let class = String::from_utf8_lossy(&req.message_class)
            .trim_end_matches('\0')
            .to_string();
        let lookup = || {
            ctx.sessions
                .with_session_mut(ctx.session_id, |s| s.receive_folder(&class))
                .flatten()
        };
        let exact = || {
            ctx.sessions
                .with_session_mut(ctx.session_id, |s| s.receive_folder_exact(&class))
                .flatten()
        };
        let resolved = async {
            load_receive_folders(ctx).await?;
            // The IPC row targets the mailbox Root and needs no backend.
            seed_root_receive_folder(ctx).await?;
            // An EXACT registration (IPC, or a class the client registered) is
            // the answer; no backend is needed.
            if let Some(pair) = exact() {
                return Ok(pair);
            }
            // §3.2.3: the mailbox table STARTS with "", "IPM", "Report.IPM" and
            // "IPC" targeting Inbox, so those rows are seeded insert-if-absent
            // BEFORE the parent-chain walk. Seeding only on a miss would let a
            // client's `SetReceiveFolder("", Archive)` answer `IPM.Note` with
            // Archive and make the result depend on whether
            // `GetReceiveFolderTable` had run first. Insert-if-absent never
            // overwrites a client registration. A backend that cannot resolve
            // the Inbox is a typed error only when the fallback is actually
            // needed — a class resolved by its own or a parent registration
            // still answers.
            let seeded = seed_inbox_receive_folders(ctx).await;
            if let Some(pair) = lookup() {
                return Ok(pair);
            }
            seeded?;
            Err(RopErrorCode::NotFound)
        }
        .await;
        match resolved {
            Ok((folder_id, explicit)) => {
                // §2.2.3.2.2: RopId · InputHandleIndex · ReturnValue(4) ·
                // FolderId(8) · ExplicitMessageClass (NUL-terminated ASCII).
                out.push(rop_id.to_u8());
                out.push(req.input_handle_index);
                out.extend_from_slice(&RopErrorCode::Success.to_u32().to_le_bytes());
                out.extend_from_slice(&folder_id.to_le_bytes());
                out.extend_from_slice(explicit.as_bytes());
                out.push(0);
            }
            Err(code) => RopErrorResponse {
                rop_id,
                output_handle_index: req.input_handle_index,
                return_value: code,
            }
            .encode(out),
        }
    }
    Ok(())
}

/// `RopSetReceiveFolder` (0x26, [MS-OXCROPS] §2.2.3.3): validate the class and
/// the target folder, then upsert — or, for a zero FolderId, delete — the row
/// ([MS-OXCSTOR] §3.2.5.3). The change is persisted before it is acknowledged,
/// so a registration survives a reconnect and a gateway restart.
async fn rop_arm_rop_set_receive_folder(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let folder_id = cur.take_u64_le()?;
        let raw = cur.take_nul_terminated(255)?;
        let class = String::from_utf8_lossy(&raw)
            .trim_end_matches('\0')
            .to_string();
        let outcome = async {
            if !valid_receive_folder_class(&class) {
                return Err(RopErrorCode::InvalidParameter);
            }
            // §3.2.5.3: the IPM and Report.IPM rows are not client-configurable.
            if class.eq_ignore_ascii_case("IPM") || class.eq_ignore_ascii_case("Report.IPM") {
                return Err(RopErrorCode::AccessDenied);
            }
            if class.is_empty() && folder_id == 0 {
                return Err(RopErrorCode::GenericError);
            }
            load_receive_folders(ctx).await?;
            // §3.2.3: the default rows are part of every mailbox's table. Seed
            // them BEFORE a client registration can consume the last of
            // `MAX_RECEIVE_FOLDERS`: otherwise a fresh mailbox that accepted
            // 1,024 custom classes could never seed "IPC"/"IPM" again, and
            // `RopGetReceiveFolderTable` would answer a typed error forever.
            seed_root_receive_folder(ctx).await?;
            seed_inbox_receive_folders(ctx).await?;
            let key = class.to_ascii_lowercase();
            if folder_id == 0 {
                if let Some(storage) = ctx.storage {
                    storage
                        .delete_mapi_receive_folder(ctx.username, &key)
                        .await
                        .map_err(|e| {
                            tracing::warn!(error = %e, "receive folder: delete failed");
                            RopErrorCode::DiskError
                        })?;
                }
                ctx.sessions
                    .with_session_mut(ctx.session_id, |s| s.remove_receive_folder(&class));
                return Ok(());
            }
            // §3.2.5.3: the receive folder MUST be a folder within the user's
            // mailbox. FAIL CLOSED: without a backend inventory there is
            // nothing to validate against, and an empty set used to mean
            // "accept anything".
            let known = mailbox_folder_ids(ctx).await?;
            // §3.2.5.3: the receive folder MUST be a folder of the mailbox.
            // A client-created search folder is SESSION-scoped (it vanishes on
            // `RopRelease`/reconnect and no mailbox backs it), so persisting it
            // would leave a registration `RopOpenFolder` can never resolve.
            if !known.contains(&folder_id) {
                return Err(RopErrorCode::NotFound);
            }
            let modified = now_filetime();
            persist_receive_folder(ctx, &class, folder_id, modified).await?;
            Ok(())
        }
        .await;
        let return_value = match outcome {
            Ok(()) => RopErrorCode::Success,
            Err(code) => code,
        };
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopGetReceiveFolderTable` (0x68, [MS-OXCROPS] §2.2.3.4.1): `LogonId ·
/// InputHandleIndex`. Returns the mailbox's whole receive-folder table,
/// including the §3.2.3 default rows, each carrying the three properties
/// §2.2.1.4.2 mandates. A read or Inbox-resolution failure is a typed error
/// rather than an empty table, which would tell the client that no receive
/// folder exists.
async fn rop_arm_rop_get_receive_folder_table(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let entries = async {
            load_receive_folders(ctx).await?;
            seed_root_receive_folder(ctx).await?;
            seed_inbox_receive_folders(ctx).await?;
            ctx.sessions
                .with_session_mut(ctx.session_id, |s| s.receive_folder_entries())
                .ok_or(RopErrorCode::NotFound)
        }
        .await;
        match entries {
            Ok(mut entries) => {
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                let rows = entries
                    .iter()
                    .map(|(class, fid, modified)| receive_folder_row(class, *fid, *modified))
                    .collect();
                crate::mapi::rops::RopGetReceiveFolderTableSuccess {
                    input_handle_index: idx,
                    return_value: RopErrorCode::Success,
                    rows,
                }
                .encode(out);
            }
            Err(code) => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: code,
            }
            .encode(out),
        }
    }
    Ok(())
}

/// `RopGetTransportFolder` (0x6D, [MS-OXCROPS] §2.2.7.8.1): `LogonId ·
/// InputHandleIndex`. Returns the folder the transport stages outgoing mail
/// in. The gateway submits directly through `RopSubmitMessage`, so it has no
/// temporary transport folder of its own; it reports a backend mailbox whose
/// JMAP role is `outbox` when the server defines one, else `NotFound`.
async fn rop_arm_rop_get_transport_folder(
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
        let (_, idx) = decode_header3(cur)?;
        if sessions.with_handle(session_id, idx, |_| ()).is_none() {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out);
            return Ok(());
        }
        let outbox = match (jmap, password) {
            (Some(jc), Some(pw)) => match jc.get_account_id(username, pw).await {
                Ok(account) if !account.is_empty() => jc
                    .get_mailbox_ids_for_role(&account, "outbox", username, pw)
                    .await
                    .ok()
                    .and_then(|ids| ids.first().cloned()),
                _ => None,
            },
            _ => None,
        };
        match outbox {
            Some(id) => crate::mapi::rops::RopGetTransportFolderSuccess {
                input_handle_index: idx,
                return_value: RopErrorCode::Success,
                folder_id: store::folder_id_from_backend(&id),
            }
            .encode(out),
            None => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out),
        }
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
            {
                if let Err(e) = storage
                    .delete_folders_journaled(username, &destroyed_ids)
                    .await
                {
                    tracing::warn!(
                        error = %e,
                        "HardDelete: failed to prune EAS folder map for destroyed subfolders"
                    );
                    mirror_ok = false;
                }
                // Drop receive-folder registrations that pointed into the
                // deleted subtree so they are not returned as dead
                // destinations. A failure is retryable (destroy is idempotent).
                let folder_ids: Vec<u64> = destroyed_ids
                    .iter()
                    .map(|id| store::folder_id_from_backend(id))
                    .collect();
                if let Err(e) = storage
                    .delete_mapi_receive_folders_in(username, &folder_ids)
                    .await
                {
                    tracing::warn!(
                        error = %e,
                        "HardDelete: failed to prune receive-folder registrations"
                    );
                    mirror_ok = false;
                }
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
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // §2.2.5.17.1: LogonId · InputHandleIndex · CategoryId(8).
        // [MS-OXCTABL] §3.2.5.18: a non-contents-table object is
        // ecNotSupported; a CategoryId naming no row is ecNotFound. The gateway
        // emits no categories, so a real CONTENTS table answers ecNotFound, but
        // a hierarchy/attachment/rules/permissions table is a different error,
        // not a missing category.
        let (_, idx) = decode_header3(cur)?;
        let _category_id = cur.take_u64_le()?;
        // Classify by `is_contents`, not `is_hierarchy`: attachment, rules and
        // permissions tables have BOTH flags false, so `is_hierarchy == false`
        // misreported them as contents tables.
        let is_contents = ctx
            .sessions
            .with_handle(ctx.session_id, idx, |h| match h {
                crate::mapi::session::Handle::Table { is_contents, .. } => Some(*is_contents),
                _ => None,
            })
            .unwrap_or(None);
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: match is_contents {
                // A contents table never emits a category id, so every
                // CategoryId names no row.
                Some(true) => RopErrorCode::NotFound,
                // [MS-OXCTABL] §3.2.5.18: any other table is ecNotSupported.
                Some(false) | None => RopErrorCode::NoSupport,
            },
        }
        .encode(out);
    }
    Ok(())
}

async fn rop_arm_rop_get_collapse_state(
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
        // [MS-OXCROPS] §2.2.5.18.1: RowId (8) + RowInstanceNumber (4). Both
        // identify the row to preserve as the table cursor; §2.2.2.19.2 makes
        // the returned CollapseState carry it so a later RopSetCollapseState
        // can hand back a bookmark for THAT row.
        let (_, idx) = decode_header3(cur)?;
        let row_id = cur.take_u64_le()?;
        let row_instance_number = cur.take_u32_le()?;
        // [MS-OXCTABL] §3.2.5.19: only a CONTENTS table supports a collapse
        // state; any other table (hierarchy, attachment, rules, permissions)
        // is ecNotSupported. A non-table handle keeps the NotFound path below.
        let contents = sessions
            .with_handle(session_id, idx, |h| match h {
                Handle::Table { is_contents, .. } => Some(*is_contents),
                _ => None,
            })
            .unwrap_or(None);
        if contents == Some(false) {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NoSupport,
            }
            .encode(out);
            return Ok(());
        }
        let stored = sessions
            .with_session_mut(session_id, |s| match s.handle_mut(idx) {
                Some(Handle::Table { collapse_state, .. }) => {
                    // Re-wrap the CLIENT payload only, so repeated
                    // Get/Set round-trips do not nest envelopes.
                    let client = decode_collapse_state(collapse_state)
                        .map(|(_, _, payload)| payload.to_vec())
                        .unwrap_or_else(|| collapse_state.clone());
                    if client.len() > MAX_COLLAPSE_STATE_BYTES {
                        return None;
                    }
                    let envelope = encode_collapse_state(row_id, row_instance_number, &client);
                    *collapse_state = envelope.clone();
                    Some(envelope)
                }
                _ => None,
            })
            .flatten();
        match stored {
            // §2.2.5.18.2: ReturnValue(4) · CollapseStateSize(2) · CollapseState.
            Some(state) => {
                out.push(rop_id.to_u8());
                out.push(idx);
                out.extend_from_slice(&RopErrorCode::Success.to_u32().to_le_bytes());
                let size = u16::try_from(state.len()).unwrap_or(0);
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&state);
            }
            None => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotFound,
            }
            .encode(out),
        }
    }
    Ok(())
}

async fn rop_arm_rop_expand_row(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        // §2.2.5.16.1: LogonId · InputHandleIndex · MaxRowCount(2) ·
        // CategoryId(8). [MS-OXCTABL] §3.2.5.17: a non-contents-table object
        // is ecNotSupported, and a CategoryId naming no row is ecNotFound. The
        // gateway never emits a category id, so on a real CONTENTS table every
        // CategoryId is nonexistent — but a hierarchy/attachment/rules/
        // permissions table is a different error, not a missing category.
        let (_, idx) = decode_header3(cur)?;
        let _max_row_count = cur.take_u16_le()?;
        let _category_id = cur.take_u64_le()?;
        // Classify by `is_contents` (attachment/rules/permissions tables set
        // neither flag, so `is_hierarchy == false` misclassified them).
        let is_contents = ctx
            .sessions
            .with_handle(ctx.session_id, idx, |h| match h {
                crate::mapi::session::Handle::Table { is_contents, .. } => Some(*is_contents),
                _ => None,
            })
            .unwrap_or(None);
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: match is_contents {
                Some(true) => RopErrorCode::NotFound,
                // [MS-OXCTABL] §3.2.5.17: any other table is ecNotSupported.
                Some(false) | None => RopErrorCode::NoSupport,
            },
        }
        .encode(out);
    }
    Ok(())
}

/// Cap on the number of recipient rows one `RopReadRecipients` response
/// carries; a client pages with the starting `RowId`. `RowCount` is a single
/// byte ([MS-OXCMSG] §2.2.3.6.2) and MUST be less than 0xFF, so the largest
/// legal page is 254 rows.
const READ_RECIPIENTS_MAX_ROWS: usize = 254;

/// Cap on the encoded row set of ONE `RopReadRecipients` response. 255 rows
/// carrying a 4,096-character display name are ~2 MB in a single ROP, and an
/// Execute chain may repeat the nine-byte request: without this, one request
/// can make the gateway build gigabytes of response. Rows are never split —
/// the client resumes from the next `RowId` ([MS-OXCROPS] §2.2.6.6.1).
const READ_RECIPIENTS_MAX_BYTES: usize = 256 * 1024;

async fn rop_arm_rop_read_recipients(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let row_id = cur.take_u32_le()?;
        let _reserved = cur.take_u16_le()?;
        // Honor the Execute budget: the 256 KiB per-ROP cap alone lets one
        // response consume the whole remaining budget and leave no room for
        // the `RopBufferTooSmall` continuation. The header allowance keeps the
        // fixed tail (RopId · handle · RV · RowCount) inside the budget.
        let max_bytes = READ_RECIPIENTS_MAX_BYTES.min(ctx.budget.saturating_sub(16));
        let result = match recipient_target(ctx, idx) {
            Ok(false) => ensure_compose(ctx, idx).await.map(|()| {
                ctx.sessions
                    .with_session_mut(ctx.session_id, |s| {
                        let compose = s.compose_mut(idx);
                        let mut rows = Vec::new();
                        let mut count: u8 = 0;
                        // A recipient that exists but does not fit the page is
                        // ecBufferTooSmall (§3.2.5.6), not an empty Success.
                        let has_more = compose.recipients.iter().any(|r| r.row_id >= row_id);
                        // §2.2.6.6.1: RowId is the first recipient row to
                        // return, not an index — client RowIds may be sparse.
                        // `recipients` is kept in RowId order. Each row is a
                        // full ReadRecipientRow (§2.2.6.6.2.1) so the client
                        // learns the RowId and the To/Cc/Bcc type of what it
                        // reads.
                        for recipient in compose.recipients.iter().filter(|r| r.row_id >= row_id) {
                            if usize::from(count) >= READ_RECIPIENTS_MAX_ROWS {
                                break;
                            }
                            let mut row = Vec::new();
                            crate::mapi::rops::encode_read_recipient_row(
                                recipient.row_id,
                                recipient.recipient_type,
                                &recipient.name,
                                &recipient.email,
                                &mut row,
                            );
                            if rows.len().saturating_add(row.len()) > max_bytes {
                                break;
                            }
                            rows.extend_from_slice(&row);
                            count = count.saturating_add(1);
                        }
                        (count, rows, has_more)
                    })
                    .unwrap_or((0, Vec::new(), false))
            }),
            Ok(true) => Err(RopErrorCode::NoSupport),
            Err(code) => Err(code),
        };
        match result {
            Ok((0, _, true)) => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::BufferTooSmall,
            }
            .encode(out),
            Ok((row_count, rows, _)) => RopReadRecipientsSuccess {
                input_handle_index: idx,
                return_value: RopErrorCode::Success,
                row_count,
                rows,
            }
            .encode(out),
            Err(code) => RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: code,
            }
            .encode(out),
        }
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
        // MS-OXCROPS §2.2.9.10.1: byte-range lock on a stream. The ROP is
        // OPTIONAL ([MS-OXCPRPT] §3.2.5.21), but an implementation that
        // reports success MUST reject a conflicting live lock. The gateway
        // does not track region locks, so a `Success` would be a false
        // acknowledgement (two requests for the same region would both
        // "win"). Answer the typed unsupported result instead, while still
        // consuming `LockFlags` so the rest of the Execute chain stays
        // aligned.
        let (_, idx) = decode_header3(cur)?;
        let _region_offset = cur.take_u64_le()?;
        let _region_size = cur.take_u64_le()?;
        let _lock_flags = cur.take_u32_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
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
        // §2.2.9.11.1: LogonId · InputHandleIndex · RegionOffset(8) ·
        // RegionSize(8) · LockFlags(4). LockFlags is ignored but MUST be
        // consumed to keep the Execute chain aligned. Unlock reports the same
        // typed unsupported result as the lock: no region lock was ever
        // granted.
        let (_, idx) = decode_header3(cur)?;
        let _region_offset = cur.take_u64_le()?;
        let _region_size = cur.take_u64_le()?;
        let _lock_flags = cur.take_u32_le()?;
        RopErrorResponse {
            rop_id,
            output_handle_index: idx,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

/// Largest GID batch one `RopGetLocalReplicaIds` request may reserve
/// ([MS-OXCFXICS] §3.2.5.9.4.7 lets a server cap the batch; clients are
/// documented to ask for at most a "moderate" range).
const MAX_GID_BATCH: u32 = 1_000_000;

/// Size of the GID space: `GlobalCount` is 6 bytes ([MS-OXCROPS] §2.2.13.13.2).
const GID_SPACE: u64 = 1 << 48;

/// Monotonic GID allocator for `RopGetLocalReplicaIds`.
///
/// The client keeps the ids it was handed and asks for more after a gateway
/// restart, so the base must not repeat. It is drawn at random per process
/// rather than derived from the wall clock: a clock-derived base hands the same
/// range out again when the clock repeats (two restarts within one second), and
/// because a batch (up to `MAX_GID_BATCH`) is far larger than the low-bit
/// granularity of a clock-seeded base, ranges seeded in different seconds
/// overlap as well. A random 48-bit base makes an overlap with any previous
/// process' ranges about 2^-48 per restart, independent of the batch size.
static NEXT_GID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn gid_allocator_seed() -> u64 {
    use std::sync::atomic::Ordering;
    let current = NEXT_GID.load(Ordering::Relaxed);
    if current != 0 {
        return current;
    }
    let bytes = uuid::Uuid::new_v4().into_bytes();
    let mut raw = [0u8; 8];
    raw[..6].copy_from_slice(&bytes[..6]);
    // Seed in the CLIENT-GID half (bit 47 set), the same policy the durable
    // allocator uses (`storage::gid_seed`). Store-derived ObjectIds keep bit 47
    // clear, so a process-local reservation can never name an existing
    // folder/message. Leave the top half of the upper range free for growth so
    // any realistic batch still fits below `GID_SPACE`. This does NOT make ids
    // unique across process restarts — only the durable counter does that.
    let half = 1u64 << 47;
    let span = (half / 2).max(1);
    let seed = half + (u64::from_le_bytes(raw) % span);
    match NEXT_GID.compare_exchange(0, seed, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => seed,
        Err(existing) => existing,
    }
}

/// Base of the CLIENT-GID half of the 48-bit space (bit 47 set). Every
/// store-derived ObjectId keeps this bit clear, so a reserved range that
/// starts below it could alias an existing folder/message.
const CLIENT_GID_BASE: u64 = 1 << 47;

/// Whether `count` ids starting at `start` fit inside the CLIENT half of the
/// 48-bit GID space. A start below the client half is refused (it could alias
/// a store-derived id); past the end the allocator answers `NotEnoughMemory`
/// rather than wrapping.
fn gid_batch_fits(start: u64, count: u32) -> bool {
    start >= CLIENT_GID_BASE
        && start
            .checked_add(u64::from(count))
            .is_some_and(|end| end <= GID_SPACE)
}

/// `RopOptionsData` (§2.2.7.9): no address-book provider behind the gateway
/// carries per-address-type options data, so the truthful success answer is
/// the spec's empty options block (Reserved=0x01, both sizes zero).
async fn rop_arm_rop_options_data(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = crate::mapi::rops::RopOptionsDataRequest::decode(cur)?;
        crate::mapi::rops::RopOptionsDataSuccess {
            input_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopTellVersion` (§2.2.12.9): the version of the "other server" in a
/// server-to-client-to-server upload. The gateway performs uploads itself, so
/// the value is recorded only to consume the frame; the acknowledgement is
/// the bare 6-byte envelope (§2.2.12.9.2).
async fn rop_arm_rop_tell_version(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = crate::mapi::rops::RopTellVersionRequest::decode(cur)?;
        RopErrorResponse {
            rop_id: RopId::ROP_TELL_VERSION,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::Success,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopProgress` (§2.2.8.13): the gateway performs every operation
/// synchronously, so there is no asynchronous task whose progress could be
/// reported or cancelled. The request body (`LogonId · InputHandleIndex ·
/// WantCancel`) is still decoded so the following ROPs in the chain stay
/// aligned, and a typed `NoSupport` is returned.
async fn rop_arm_rop_progress(
    _rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    _ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let req = crate::mapi::rops::RopProgressRequest::decode(cur)?;
        RopErrorResponse {
            rop_id: RopId::ROP_PROGRESS,
            output_handle_index: req.input_handle_index,
            return_value: RopErrorCode::NoSupport,
        }
        .encode(out);
    }
    Ok(())
}

/// `RopGetLocalReplicaIds` (§2.2.13.13): reserve `IdCount` GIDs under the
/// mailbox's replica GUID. The gateway never keys identity on GIDs (MAPI ids
/// are derived from JMAP ids), so handing out a private range is safe and
/// lets the client's local-message bookkeeping proceed.
///
/// The counter is PERSISTED per mailbox (`Storage::reserve_replica_gids`), so
/// a range handed out before a restart is never re-issued after it. Only a
/// deployment with no storage at all falls back to the process-local
/// clock/random-seeded allocator below, where uniqueness across restarts is
/// probabilistic rather than guaranteed.
async fn rop_arm_rop_get_local_replica_ids(
    rop_id: RopId,
    cur: &mut Buf<'_>,
    out: &mut Vec<u8>,
    ctx: &RopContext<'_>,
) -> RopOutcome {
    {
        let (_, idx) = decode_header3(cur)?;
        let id_count = cur.take_u32_le()?;
        if id_count > MAX_GID_BATCH {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        let batch = id_count.max(1);
        let durable = match ctx.storage {
            Some(storage) => match storage.reserve_replica_gids(ctx.username, batch).await {
                Ok(start) => Some(start),
                // §2.2.13.13 exhaustion is PERMANENT: answer the typed
                // NotEnoughMemory the client understands, not a retryable
                // DiskError (which would make it retry forever).
                Err(crate::storage::GidReserveError::Exhausted) => {
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: idx,
                        return_value: RopErrorCode::NotEnoughMemory,
                    }
                    .encode(out);
                    return Ok(());
                }
                Err(crate::storage::GidReserveError::Storage(e)) => {
                    tracing::warn!(error = %e, "GetLocalReplicaIds: GID allocation failed");
                    RopErrorResponse {
                        rop_id,
                        output_handle_index: idx,
                        return_value: RopErrorCode::DiskError,
                    }
                    .encode(out);
                    return Ok(());
                }
            },
            None => None,
        };
        let start = match durable {
            Some(start) => start,
            None => {
                gid_allocator_seed();
                NEXT_GID.fetch_add(u64::from(batch), std::sync::atomic::Ordering::Relaxed)
            }
        };
        if !gid_batch_fits(start, batch) {
            RopErrorResponse {
                rop_id,
                output_handle_index: idx,
                return_value: RopErrorCode::NotEnoughMemory,
            }
            .encode(out);
            return Ok(());
        }
        let mut global_count = [0u8; 6];
        // The GID is a GLOBCNT: the same 6-byte high-order-first value a
        // Folder/Message ID and a LongTermID carry ([MS-OXCFXICS] §2.2.2.5),
        // so it is written big-endian.
        global_count.copy_from_slice(&start.to_be_bytes()[2..]);
        crate::mapi::rops::RopGetLocalReplicaIdsSuccess {
            input_handle_index: idx,
            return_value: RopErrorCode::Success,
            repl_guid: crate::mapi::logon::replica_guid(ctx.username),
            global_count,
        }
        .encode(out);
    }
    Ok(())
}

/// `usize::try_from(u64)` with saturation.
///
/// The conversion cannot fail on a 64-bit target, but the type system still
/// demands a fallback; keeping it in one helper leaves the conversion sites
/// free of `unwrap_or_else`, which clippy rejects for a constant fallback
/// (`unnecessary_lazy_evaluations`).
fn saturating_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

// CopyToStream (0x3A): RopHeader (LogonId + SourceHandleIndex) then
// DestHandleIndex (1) + ByteCount (8). Copies `byte_count` bytes from
// the source stream buffer (advancing its cursor) into the destination
// stream buffer at its cursor (advancing too, marking it dirty) — the
// stream-copy primitive Classic Outlook uses when duplicating a body.
async fn rop_arm_rop_copy_to_stream(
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
        let (_, src_idx) = decode_header3(cur)?;
        let dest_idx = cur.take_u8()?;
        let byte_count = cur.take_u64_le()?;
        let outcome = sessions
            .with_session_mut(session_id, |s| {
                let stream_state = |s: &crate::mapi::session::Session, idx: u8| {
                    s.handle(idx).and_then(|h| match h {
                        Handle::Stream {
                            data,
                            cursor,
                            read_only,
                            ..
                        } => Some((stream_len(data), *cursor, *read_only)),
                        _ => None,
                    })
                };
                // §3.2.5.19: a destination that does not exist is the dedicated
                // `NullDestinationObject` outcome (0x00000503), not a generic
                // error.
                if src_idx == dest_idx {
                    // One handle: the source read advances the very cursor the
                    // destination write uses, so the extent validated below
                    // would not be the extent written. Refuse rather than
                    // grow the stream past the checked bound.
                    return CopyToStreamOutcome::Error(RopErrorCode::InvalidParameter);
                }
                let Some((dest_len, dest_cursor, dest_read_only)) = stream_state(s, dest_idx)
                else {
                    // §3.2.5.19 reserves the `NullDestinationObject` layout
                    // (0x00000503) for an EMPTY slot. A slot holding another
                    // object type is present but not a stream: a typed
                    // failure with zero counts, not "no such object".
                    return if s.handle(dest_idx).is_some() {
                        CopyToStreamOutcome::Error(RopErrorCode::InvalidParameter)
                    } else {
                        CopyToStreamOutcome::NullDestination
                    };
                };
                if dest_read_only {
                    return CopyToStreamOutcome::Error(RopErrorCode::AccessDenied);
                }
                let Some((src_len, src_cursor, _)) = stream_state(s, src_idx) else {
                    return CopyToStreamOutcome::Error(RopErrorCode::NotFound);
                };
                // Enforce the SAME per-stream ceiling and session compose
                // budget as `RopWriteStream`/`RopSetStreamSize` BEFORE any
                // buffer grows, and before the source cursor moves, so a
                // refused copy leaves both streams untouched.
                let requested = saturating_usize(byte_count);
                let read_n = requested.min(src_len.saturating_sub(saturating_usize(src_cursor)));
                let start = saturating_usize(dest_cursor).min(dest_len);
                let end = start.saturating_add(read_n);
                let staged_other = s.staged_compose_bytes().saturating_sub(dest_len);
                if end > cfg.max_attachment_bytes()
                    || staged_other.saturating_add(end) > cfg.mapi_max_compose_bytes()
                {
                    return CopyToStreamOutcome::Error(RopErrorCode::NotEnoughMemory);
                }
                // Read the source window (advancing only the source cursor).
                let chunk = {
                    let Some(Handle::Stream { data, cursor, .. }) = s.handle_mut(src_idx) else {
                        return CopyToStreamOutcome::Error(RopErrorCode::NotFound);
                    };
                    let cell = data.get_or_insert_with(|| stream_bytes(Vec::new()));
                    let buf = cell.read();
                    let start = usize::try_from(*cursor)
                        .unwrap_or_else(|_| buf.len())
                        .min(buf.len());
                    let end = start.saturating_add(read_n).min(buf.len());
                    let chunk = buf[start..end].to_vec();
                    drop(buf);
                    *cursor = u64::try_from(end).unwrap_or(u64::MAX);
                    chunk
                };
                let Some(Handle::Stream {
                    data,
                    cursor,
                    is_dirty,
                    ..
                }) = s.handle_mut(dest_idx)
                else {
                    return CopyToStreamOutcome::Error(RopErrorCode::NotFound);
                };
                let cell = data.get_or_insert_with(|| stream_bytes(Vec::new()));
                let mut buf = cell.write();
                let cursor_pos = usize::try_from(*cursor).unwrap_or_else(|_| buf.len());
                let start = cursor_pos.min(buf.len());
                if start > buf.len() {
                    buf.resize(start, 0);
                }
                let n = chunk.len();
                if start + n > buf.len() {
                    buf.resize(start + n, 0);
                }
                buf[start..start + n].copy_from_slice(&chunk);
                *cursor = u64::try_from(start + n).unwrap_or(u64::MAX);
                is_dirty.store(true, std::sync::atomic::Ordering::SeqCst);
                CopyToStreamOutcome::Success {
                    read: n as u64,
                    written: n as u64,
                }
            })
            .unwrap_or(CopyToStreamOutcome::Error(RopErrorCode::NotFound));
        match outcome {
            CopyToStreamOutcome::Success { read, written } => {
                crate::mapi::rops::RopCopyToStreamResponse {
                    source_handle_index: src_idx,
                    return_value: RopErrorCode::Success,
                    read_byte_count: read,
                    written_byte_count: written,
                }
                .encode(out);
            }
            CopyToStreamOutcome::NullDestination => {
                crate::mapi::rops::RopCopyToStreamNullDestination {
                    source_handle_index: src_idx,
                    dest_handle_index: u32::from(dest_idx),
                }
                .encode(out);
            }
            CopyToStreamOutcome::Error(code) => {
                // §2.2.9.9.2: every return other than 0x00000503 carries the
                // counts, so a failure keeps the response chain aligned.
                crate::mapi::rops::RopCopyToStreamResponse {
                    source_handle_index: src_idx,
                    return_value: code,
                    read_byte_count: 0,
                    written_byte_count: 0,
                }
                .encode(out);
            }
        }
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
    ctx: &RopContext<'_>,
) -> RopOutcome {
    let RopContext {
        session_id,
        sessions,
        cfg,
        ..
    } = *ctx;
    {
        // [MS-OXCPRPT] §3.2.5.24: the clone holds the SAME data — "changes
        // made to the stream in one Stream object MUST be immediately visible
        // in the other" — and starts at the source's CURRENT seek pointer,
        // after which the cursors are independent. The bytes live in one shared
        // cell, so the clone allocates nothing; only the per-handle cursor
        // differs.
        let (_, input_handle_index, output_handle_index) = decode_header4(cur)?;
        let return_value = sessions
            .with_session_mut(session_id, |s| {
                let Some(mut handle) = s.handle(input_handle_index).cloned() else {
                    return RopErrorCode::NotFound;
                };
                // `cursor` and `data` are inherited unchanged: the same cell,
                // a new handle.
                let Handle::Stream { data, .. } = &mut handle else {
                    return RopErrorCode::NotFound;
                };
                let len = stream_len(data);
                if len > cfg.max_attachment_bytes() {
                    return RopErrorCode::NotEnoughMemory;
                }
                // The shared dirty flag is inherited unchanged: the clone and
                // its source must agree on whether the bytes carry edits.
                s.set_handle(output_handle_index, handle);
                RopErrorCode::Success
            })
            .unwrap_or(RopErrorCode::NotFound);
        RopErrorResponse {
            rop_id,
            output_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

/// Upper bound on the ICS state a client may upload into one
/// `RopSynchronizationOpenCollector` context through the
/// `RopSynchronizationUploadStateStream*` ROPs ([MS-OXCFXICS] §2.2.3.2.2).
/// A real ICS state is a small `propList` (a REPLGUID plus a few IDSETs); 1 MiB
/// is generous and bounds a hostile client's across-request accumulation.
const MAX_SYNC_STATE_BYTES: usize = 1024 * 1024;

/// Aggregate ceiling on the transfer-state streams a session may hold
/// ([MS-OXCROPS] §2.2.13.8): every `RopSynchronizationGetTransferState` used to
/// clone the collector's whole ICS state into a fresh handle, so 256 calls
/// pinned 256 copies.
const MAX_SESSION_TRANSFER_STATE_BYTES: usize = 4 * 1024 * 1024;

/// `FolderType` 1: a generic (mail) folder ([MS-OXCFOLD] §2.2.1.2.1).
const FOLDER_GENERIC: u8 = 1;
/// `FolderType` 2: a search folder (§2.2.1.2.1).
const FOLDER_SEARCH: u8 = 2;

// Search-folder `SearchFlags` ([MS-OXCFOLD] §2.2.1.4.1 / §2.2.1.5.2).
/// Request bit: abort the search.
const SEARCH_FLAG_STOP: u32 = 0x0000_0001;
/// Request bit: search the specified folders' descendants too.
const SEARCH_FLAG_RECURSIVE: u32 = 0x0000_0004;
/// Request bit: the search is static.
const SEARCH_FLAG_STATIC: u32 = 0x0004_0000;
/// Response bit: the search results are complete.
const SEARCH_STATE_COMPLETE: u32 = 0x0000_1000;
/// [MS-OXCFOLD] §2.2.1.5.2: the initial population is still running.
const SEARCH_STATE_RUNNING: u32 = 0x0000_0001;
/// Response bit: the search covers descendants.
const SEARCH_STATE_RECURSIVE: u32 = 0x0000_0004;
/// Response bit: the search is static.
const SEARCH_STATE_STATIC: u32 = 0x0001_0000;

// SynchronizationOpenCollector (0x7E): RopHeader4 then a one-byte
// IsContentsCollector flag (MS-OXCROPS §2.2.13.7.1, [MS-OXCFXICS] §2.2.3.2.4.1).
// Creates a real synchronization UPLOAD context handle so the client can feed
// its ICS state in and read the checkpoint state back via
// RopSynchronizationGetTransferState; previously this answered NoSupport and
// aborted the client's upload path.
async fn rop_arm_rop_synchronization_open_collector(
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
        let (_, input_handle_index, output_handle_index) = decode_header4(cur)?;
        let is_contents = cur.take_u8()?;
        let parent = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Folder { backend_id, kind } => Some((backend_id.clone(), *kind)),
                Handle::Table {
                    parent_backend_id,
                    kind,
                    ..
                } => Some((parent_backend_id.clone(), *kind)),
                _ => None,
            })
            .flatten();
        let return_value = match parent {
            Some((parent_backend_id, kind)) => {
                sessions.with_session_mut(session_id, |s| {
                    s.set_handle(
                        output_handle_index,
                        Handle::SyncUploadContext {
                            parent_backend_id,
                            kind,
                            is_contents: is_contents != 0,
                            sync: crate::mapi::session::SyncState::default(),
                        },
                    );
                });
                RopErrorCode::Success
            }
            // §2.2.3.2.4.1.1: the input Server object MUST be a Folder.
            None => RopErrorCode::InvalidParameter,
        };
        RopErrorResponse {
            rop_id,
            output_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

// SynchronizationGetTransferState (0x82): RopHeader4 with no body
// (MS-OXCROPS §2.2.13.8.1, [MS-OXCFXICS] §2.2.3.2.3.1). Creates a FastTransfer
// download context for the checkpoint ICS state of the input synchronization
// upload context (or download context); `RopFastTransferSourceGetBuffer` then
// serves it. Previously this answered NoSupport.
async fn rop_arm_rop_synchronization_get_transfer_state(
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
        let (_, input_handle_index, output_handle_index) = decode_header4(cur)?;
        // §2.2.3.2.3.1.1: the input MUST be a synchronization upload context or
        // a synchronization download context. The upload context's checkpoint
        // state is the state the client uploaded (echoed inside
        // IncrSyncStateBegin/End); an empty state means "the server holds no
        // client-supplied state".
        let state = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::SyncUploadContext { sync, .. } => Some(Some(sync.completed.clone())),
                // A `RopSynchronizationConfigure` context carries the initial
                // state the client uploaded after Configure; an ordinary
                // FastTransfer destination cannot.
                Handle::FastTransferDestination {
                    is_synchronization: true,
                    sync,
                    ..
                } => Some(Some(sync.completed.clone())),
                _ => None,
            })
            .flatten();
        let return_value = match state {
            Some(state) => {
                let (state_bytes, forbidden) = build_transfer_state_stream(state.as_ref());
                let buffer = std::sync::Arc::new(state_bytes);
                // Bound the session's retained transfer-state streams: one
                // collector can be asked for a new context repeatedly, and
                // each used to clone the whole ICS state. The live-byte sum
                // and the insert run under ONE session lock, so two
                // concurrent GetTransferState calls cannot each pass the
                // check against the same pre-insert total and together pin
                // twice the ceiling.
                sessions
                    .with_session_mut(session_id, |s| {
                        // The output slot is being REPLACED, so its current
                        // buffer is released by the `set_handle` below: do not
                        // count it, or reusing one index for a second
                        // transfer-state stream would charge the old bytes
                        // against the ceiling a second time.
                        let live: usize = s
                            .handles
                            .iter()
                            .filter(|(idx, _)| **idx != output_handle_index)
                            .filter_map(|(_, h)| match h {
                                Handle::TransferState { buffer, .. } => Some(buffer.len()),
                                _ => None,
                            })
                            .sum();
                        if live.saturating_add(buffer.len()) > MAX_SESSION_TRANSFER_STATE_BYTES {
                            return RopErrorCode::NotEnoughMemory;
                        }
                        s.set_handle(
                            output_handle_index,
                            Handle::TransferState {
                                buffer,
                                cursor: 0,
                                done: false,
                                forbidden,
                            },
                        );
                        RopErrorCode::Success
                    })
                    .unwrap_or(RopErrorCode::NotFound)
            }
            None => RopErrorCode::InvalidParameter,
        };
        RopErrorResponse {
            rop_id,
            output_handle_index,
            return_value,
        }
        .encode(out);
    }
    Ok(())
}

/// Build the FastTransfer stream a `RopSynchronizationGetTransferState`
/// response serves: the `state` element
/// (`IncrSyncStateBegin propList IncrSyncStateEnd`, [MS-OXCFXICS] §2.2.4.1.5).
///
/// `propList = *propValue` ([MS-OXCFXICS] §2.2.4.1.2) — each uploaded state
/// value MUST be re-emitted as a tagged `propValue`, not as the raw payload
/// bytes. The tag comes from the upload's `StateProperty`, and every
/// non-fixed type is length-prefixed by `push_state_property` (§2.2.1.1.2's
/// checkpoint example), unlike a download `propValue` (§2.2.4.1.1).
/// The stream ENDS at `IncrSyncStateEnd`: `IncrSyncEnd` terminates a full
/// download stream, and a state stream is not one.
fn build_transfer_state_stream(
    state: Option<&std::collections::BTreeMap<u32, Vec<u8>>>,
) -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut b = IcsStreamBuilder::new().with_forbidden();
    b.push_marker(Marker::IncrSyncStateBegin);
    if let Some(state) = state {
        for (tag, value) in state {
            b.push_state_property(*tag, value);
        }
    }
    b.finish_with_parts(Marker::IncrSyncStateEnd)
}

/// Largest chunk start at `cursor` of at most `max` bytes whose END is a legal
/// FastTransfer split point ([MS-OXCFXICS] §2.2.4.1: never strictly inside a
/// marker/propDef/length/fixedSizeValue). Returns 0 when even the first atom
/// does not fit — the caller then answers InProgress with no data so the client
/// retries with a larger buffer instead of receiving a torn atom.
fn legal_transfer_take(
    len: usize,
    cursor: usize,
    max: usize,
    forbidden: &[(usize, usize)],
) -> usize {
    if cursor >= len {
        return 0;
    }
    let mut take = max.min(len - cursor);
    while take > 0 {
        let end = cursor + take;
        match forbidden.iter().find(|(s, e)| end > *s && end < *e) {
            Some((s, _)) => {
                let boundary = s.saturating_sub(cursor);
                if boundary == 0 {
                    return 0;
                }
                take = boundary;
            }
            None => break,
        }
    }
    take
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
    // A client may submit straight from the compose window, before the
    // message was ever saved: persist the staged composition first so the
    // send has a backend draft to submit. A save failure is retryable and
    // leaves the staged state intact.
    let (pre_id, pre_mailbox, pre_is_new, is_mail) = ctx
        .sessions
        .with_handle(ctx.session_id, input_handle_index, |h| match h {
            Handle::Message {
                backend_id,
                mailbox_id,
                is_new,
                kind,
                ..
            } => (
                backend_id.clone(),
                mailbox_id.clone(),
                *is_new,
                *kind == FolderKind::Mail,
            ),
            _ => (String::new(), String::new(), false, false),
        })
        .unwrap_or((String::new(), String::new(), false, false));
    let dirty = ctx
        .sessions
        .with_session_mut(ctx.session_id, |s| {
            s.compose(input_handle_index)
                .is_some_and(|c| c.dirty || !c.initialized)
        })
        .unwrap_or(false);
    if pre_is_new || (is_mail && dirty) {
        let (code, _mid) = save_composed_message(
            input_handle_index,
            &pre_id,
            &pre_mailbox,
            pre_is_new,
            None,
            ctx,
        )
        .await;
        if code != RopErrorCode::Success {
            return code;
        }
    }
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
    let mut rcpts = email_recipients(&email);
    // The draft's Bcc recipients live outside the message (see
    // `persist_draft_bcc`): without them here the message would be delivered
    // to every To/Cc recipient and silently skip every Bcc one.
    if let Some(storage) = ctx.storage {
        match storage.get_mapi_draft_bcc(ctx.username, &backend_id).await {
            Ok(bcc) => merge_envelope_recipients(&mut rcpts, &bcc),
            Err(e) => {
                // Sending without the Bcc recipients would silently drop them;
                // refusing the send keeps the draft intact for a retry.
                tracing::warn!(error = %e, email_id = %backend_id, "cannot read the draft's Bcc recipients");
                return RopErrorCode::DiskError;
            }
        }
    }
    if rcpts.is_empty() {
        return RopErrorCode::InvalidParameter;
    }

    if let Some(code) = claim_send_ledger(ctx, &ledger_key, retry_after_secs).await {
        return code;
    }

    let outcome = submit_draft_and_record(
        ctx,
        jc,
        pw,
        &account_id,
        &backend_id,
        &from_addr,
        &rcpts,
        &ledger_key,
    )
    .await;
    if outcome == RopErrorCode::Success
        && let Some(storage) = ctx.storage
        && let Err(e) = storage
            .delete_mapi_draft_bcc(ctx.username, &backend_id)
            .await
    {
        tracing::warn!(error = %e, email_id = %backend_id, "failed to clear the sent draft's Bcc");
    }
    outcome
}

/// Add `extra` addresses (the draft's stored Bcc recipients) to an envelope
/// recipient list, skipping duplicates and blanks. The To/Cc addresses are
/// already present, so a client that also staged the address as Bcc does not
/// produce a second RCPT.
pub(crate) fn merge_envelope_recipients(rcpts: &mut Vec<String>, extra: &[String]) {
    let mut seen: std::collections::HashSet<String> =
        rcpts.iter().map(|a| a.to_ascii_lowercase()).collect();
    for addr in extra {
        let addr = addr.trim();
        if !addr.is_empty() && seen.insert(addr.to_ascii_lowercase()) {
            rcpts.push(addr.to_string());
        }
    }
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
                if crate::jmap::is_permission_submission_rejection(&e) {
                    RopErrorCode::AccessDenied
                } else {
                    RopErrorCode::DiskError
                }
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
// The branch count mirrors the folder-kind and backend combinations a message
// open can resolve through; splitting it is tracked separately.
// skipcq: RS-R1000
async fn resolve_open_message_backend(
    sessions: &SessionManager,
    session_id: &uuid::Uuid,
    input_handle_index: u8,
    message_id: u64,
    jc: Option<&crate::jmap::JmapClient>,
    username: &str,
    password: Option<&secrecy::SecretString>,
) -> std::result::Result<(String, String, FolderKind), RopErrorCode> {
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
        FolderKind::Calendar => Ok((
            format!("{message_id:x}"),
            store::CALENDAR_BACKEND_ID.to_string(),
            FolderKind::Calendar,
        )),
        FolderKind::Contacts => Ok((
            format!("{message_id:x}"),
            store::CONTACTS_BACKEND_ID.to_string(),
            FolderKind::Contacts,
        )),
        _ => {
            // Mail (or Root): reverse `message_id_from_jmap` by enumerating
            // the parent mailbox. First try the still-cached row source.
            // A search-folder row carries its OWN source mailbox, so the
            // membership re-check below uses that instead of the table's
            // (empty) parent id.
            let cached = sessions
                .with_handle(session_id, input_handle_index, |h| match h {
                    Handle::Table { rows, .. } => rows
                        .iter()
                        .find(|r| r.row_id == message_id)
                        .and_then(|r| r.source.as_ref())
                        .and_then(|s| {
                            if let Some(e) = s.downcast_ref::<crate::jmap::JmapEmail>() {
                                e.id.clone().map(|id| (id, None))
                            } else {
                                s.downcast_ref::<SearchRowSource>().and_then(|sr| {
                                    sr.email
                                        .id
                                        .clone()
                                        .map(|id| (id, Some(sr.mailbox_ids.clone())))
                                })
                            }
                        }),
                    _ => None,
                })
                .flatten();
            if let Some((jid, own_mailboxes)) = cached {
                let candidates = own_mailboxes.unwrap_or_else(|| vec![parent_backend_id.clone()]);
                // The retained source is a CACHE from the last QueryRows. The
                // message may have been deleted or moved since, so re-check
                // that it is still a member of this mailbox before binding a
                // handle to it (a stale id would open a dead object). A
                // backend FAILURE is retryable (`DiskError`); reporting it as
                // "not found" would make the client drop a live message.
                let Some(jc) = jc else {
                    return Ok((String::default(), parent_backend_id, FolderKind::Mail));
                };
                let Some(pw) = password else {
                    return Ok((String::default(), parent_backend_id, FolderKind::Mail));
                };
                let account_id = match jc.get_account_id(username, pw).await {
                    Ok(a) if !a.is_empty() => a,
                    Ok(_) => return Ok((String::default(), parent_backend_id, FolderKind::Mail)),
                    Err(e) => {
                        tracing::warn!(error = %e, "open-message: account lookup failed");
                        return Err(RopErrorCode::DiskError);
                    }
                };
                // Try every mailbox the message was a member of when the row
                // was built: it may have left the first one while remaining in
                // another scoped mailbox, and the row is still valid then.
                for mailbox in &candidates {
                    match jc
                        .email_mailbox_membership(&account_id, &jid, mailbox, username, pw)
                        .await
                    {
                        Ok(crate::jmap::EmailMailboxMembership::Member) => {
                            return Ok((jid, mailbox.clone(), FolderKind::Mail));
                        }
                        Ok(_) => continue,
                        Err(e) => {
                            tracing::warn!(
                                target: "mapi",
                                email_id = %jid,
                                error = %e,
                                "revalidating a cached open-message id failed"
                            );
                            return Err(RopErrorCode::DiskError);
                        }
                    }
                }
                return Ok((
                    String::new(),
                    candidates.first().cloned().unwrap_or_default(),
                    FolderKind::Mail,
                ));
            }
            // Fall back: page the folder and match the hashed id. This is
            // only reached when the row source was already consumed by a prior
            // `RopQueryRows`, so it is rare and bounded by the configured
            // contents ceiling.
            let Some(jc) = jc else {
                return Ok((String::default(), parent_backend_id, FolderKind::Mail));
            };
            let Some(pw) = password else {
                return Ok((String::default(), parent_backend_id, FolderKind::Mail));
            };
            if parent_backend_id.is_empty() {
                return Ok((String::default(), parent_backend_id, FolderKind::Mail));
            }
            let account_id = match jc.get_account_id(username, pw).await {
                Ok(a) if !a.is_empty() => a,
                Ok(_) => return Ok((String::default(), parent_backend_id, FolderKind::Mail)),
                Err(e) => {
                    tracing::warn!(error = %e, "open-message: account lookup failed");
                    return Err(RopErrorCode::DiskError);
                }
            };
            let jid = find_jmap_email_id(
                jc,
                &account_id,
                &parent_backend_id,
                message_id,
                username,
                pw,
            )
            .await?;
            Ok((jid, parent_backend_id, FolderKind::Mail))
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
                    cid: None,
                    disposition: None,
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
    // A message being composed reports its STAGED state (subject, recipients,
    // body, attachments) so the client reads back exactly what it wrote,
    // including before the first save when there is no backend copy at all.
    if handle_shape == HandleShape::Message
        && kind == FolderKind::Mail
        && let Some(state) = compose_snapshot(ctx, input_handle_index)
    {
        let view = state.as_jmap_email(username, &mailbox_id);
        return Ok((
            store::email_to_cells(&view, tags, kind, &mailbox_id),
            row_id,
        ));
    }
    // A MAPI-created attachment's metadata is staged on its message.
    if handle_shape == HandleShape::Attachment && kind == FolderKind::Mail {
        let staged = sessions
            .with_handle(session_id, input_handle_index, |h| match h {
                Handle::Attachment {
                    is_new: true,
                    owner_handle,
                    attach_num,
                    ..
                } => Some((*owner_handle, *attach_num)),
                _ => None,
            })
            .flatten();
        if let Some((owner, num)) = staged
            && let Some(att) = sessions
                .with_session_mut(session_id, |s| {
                    s.compose(owner)
                        .and_then(|c| c.attachment(num).map(|a| a.as_jmap()))
                })
                .flatten()
        {
            return Ok((store::attachment_to_cells(&att, num, tags), row_id));
        }
    }
    // Calendar/Contacts item property reads FAIL CLOSED: a backend outage must
    // not be rendered as an item with no properties (GetPropertiesList would
    // then report an empty tag list as a success, and the client would cache a
    // blank appointment/contact).
    let mut calendar_rows: Option<Vec<crate::mapi::session::TableRow>> = None;
    let mut contact_rows: Option<Vec<crate::mapi::session::TableRow>> = None;
    if handle_shape == HandleShape::Message && !backend_id.is_empty() {
        if kind == FolderKind::Calendar
            && let Some(pw) = password
        {
            calendar_rows = Some(
                try_fetch_calendar_rows(cfg, caldav, username, pw, store::CALENDAR_BACKEND_ID)
                    .await
                    .map_err(|e| {
                        tracing::warn!("mapi calendar item properties: read failed: {}", e);
                        if e.downcast_ref::<CalendarTableTooLarge>().is_some() {
                            RopErrorCode::NotEnoughMemory
                        } else {
                            RopErrorCode::DiskError
                        }
                    })?,
            );
        } else if kind == FolderKind::Contacts
            && let Some(pw) = password
        {
            contact_rows = Some(
                try_fetch_contact_rows(
                    cfg,
                    jmap,
                    carddav,
                    username,
                    pw,
                    store::CONTACTS_BACKEND_ID,
                )
                .await
                .map_err(|e| {
                    tracing::warn!("mapi contact item properties: read failed: {}", e);
                    RopErrorCode::DiskError
                })?,
            );
        }
    }
    let cells = match (handle_shape, jmap, password) {
        // FAIL CLOSED: a backend outage is a typed error, never a set of
        // typed-NULL cells. Those cells are not `PropertyValue::Null`, so a
        // caller that filters "present" tags (RopGetPropertiesList) would
        // report every property as present with a zero value.
        (HandleShape::Message, Some(jc), Some(pw))
            if kind == FolderKind::Mail && !backend_id.is_empty() =>
        {
            let account_id = jc.get_account_id(username, pw).await.map_err(|e| {
                tracing::warn!(error = %e, "MAPI property read: account lookup failed");
                RopErrorCode::DiskError
            })?;
            if account_id.is_empty() {
                return Err(RopErrorCode::DiskError);
            }
            match jc
                .get_email(&account_id, &backend_id, username, pw, true)
                .await
            {
                // A vanished message (deleted since the table was built) has
                // genuinely absent properties.
                Ok(Some(e)) => store::email_to_cells(&e, tags, kind, &mailbox_id),
                Ok(None) => store::typed_null_cells(tags),
                Err(e) => {
                    tracing::warn!(error = %e, "MAPI property read: Email/get failed");
                    return Err(RopErrorCode::DiskError);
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
                Err(e) => {
                    tracing::warn!(error = %e, "MAPI property read: Mailbox/query failed");
                    return Err(RopErrorCode::DiskError);
                }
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
        // Calendar/Contacts reads need only the user's password: the
        // calendar path is CalDAV (or JMAP through the CalDAV client) and the
        // contact path tolerates a missing JMAP client. Requiring `jmap` here
        // made every appointment/contact read return typed-NULL cells on a
        // CalDAV-only deployment.
        (HandleShape::Message, _jmap, Some(_pw))
            if kind == FolderKind::Calendar && !backend_id.is_empty() =>
        {
            let target = u64::from_str_radix(&backend_id, 16)
                .unwrap_or_else(|_| store::folder_id_from_backend(&backend_id));
            calendar_rows
                .take()
                .unwrap_or_default()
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
                            r.row_id,
                        ))
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| store::typed_null_cells(tags))
        }
        (HandleShape::Message, _jmap, Some(_pw))
            if kind == FolderKind::Contacts && !backend_id.is_empty() =>
        {
            let target = u64::from_str_radix(&backend_id, 16)
                .unwrap_or_else(|_| store::folder_id_from_backend(&backend_id));
            contact_rows
                .take()
                .unwrap_or_default()
                .into_iter()
                .find_map(|r| {
                    if r.row_id == target
                        && let Some(src) = r.source
                        && let Some(v) =
                            src.downcast_ref::<crate::mapi::converters::ContactSource>()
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
/// `message_id_from_jmap` hash equals `target`. Returns `Ok("")` when the id
/// is not found (message deleted between the contents table and the open) and
/// `Err(DiskError)` when the backend read fails, so a transient outage is a
/// retryable error rather than a false "the message is gone".
async fn find_jmap_email_id(
    jc: &crate::jmap::JmapClient,
    account_id: &str,
    mailbox_id: &str,
    target: u64,
    username: &str,
    password: &secrecy::SecretString,
) -> std::result::Result<String, RopErrorCode> {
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
                return Err(RopErrorCode::DiskError);
            }
        };
        if ids.is_empty() {
            return Ok(String::default());
        }
        let received = ids.len() as u64;
        for jid in ids {
            if store::message_id_from_jmap(&jid) == target {
                return Ok(jid);
            }
        }
        if received < PAGE {
            return Ok(String::default());
        }
        position += PAGE;
    }
    Ok(String::default())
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
/// helper splits it, looks up the account id, and calls
/// `download_blob_capped`. Returns `None` on any failure; the caller turns a
/// required download's `None` into a retryable `NetworkError` rather than a
/// zero-byte success. `RopOpenStream` also rejects a declared attachment size
/// above `max_attachment_bytes`; the download itself is capped at the same
/// ceiling so a backend that under-declares the size cannot make the gateway
/// buffer more than the configured limit.
async fn materialise_attachment_blob(
    jc: Option<&crate::jmap::JmapClient>,
    password: Option<&secrecy::SecretString>,
    username: &str,
    packed_backend: &str,
    cfg: &crate::config::Config,
) -> Option<Vec<u8>> {
    let jc = jc?;
    let pw = password?;
    let (_email_id, blob_id) = packed_backend.split_once('\x1F')?;
    if blob_id.is_empty() {
        return None;
    }
    let account_id = jc.get_account_id(username, pw).await.ok()?;
    // Bound the transfer by the per-attachment ceiling DURING the read: the
    // client-wide response ceiling is far larger, so an unbounded download
    // would buffer an oversized attachment before any caller-side check.
    jc.download_blob_capped(
        &account_id,
        blob_id,
        username,
        pw,
        cfg.max_attachment_bytes(),
    )
    .await
    .map(|(bytes, _)| bytes)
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

/// Upper bound on the rows one `RopQueryRows` response may serve. The wire
/// `RowCount` is a MAXIMUM ([MS-OXCTABL] §2.2.5.4.1), so serving fewer is
/// spec-legal and bounds the per-response work and memory a client can
/// demand; the client asks again for the rest.
const MAPI_QUERY_ROWS_MAX: usize = 1024;

/// One JMAP `Email/query` page for a MAPI mail contents table.
struct EmailPage {
    rows: Vec<crate::mapi::session::TableRow>,
    total: u64,
    query_last_id: Option<String>,
    /// Ids the query returned, BEFORE `Email/get` hydration. This is the
    /// page's progress in the result set even when a concurrently deleted id
    /// was `notFound` and produced no row.
    returned: u64,
    /// The effective query limit (after the server's `maxObjectsInGet`
    /// clamp). `returned < limit` is the RFC 8620 §5.5 "last page" test.
    limit: u64,
    anchor_not_found: bool,
}

impl EmailPage {
    /// True when this page is the last one.
    ///
    /// A short page is the ONLY sound end test: a numeric
    /// `position + returned >= total` comparison is stale as soon as a
    /// concurrent insert/delete shifts the result set above the window, and
    /// with the RFC 8620 §5.5 `anchor` the rows are still correct while the
    /// numeric position is not — that comparison would then stop the walk
    /// early and lose the tail. A full page means "ask again"; the extra
    /// final request returns zero ids.
    fn exhausted(&self) -> bool {
        self.returned < self.limit
    }
}

/// A search-folder contents row: the JMAP email plus the mailbox it came from.
/// A search spans several folders, so the message's own folder (not the search
/// folder) must be used to render `PR_PARENT_FOLDER_ID`/`PR_ENTRYID` and to
/// resolve a later `RopOpenMessage` on the row.
struct SearchRowSource {
    email: crate::jmap::JmapEmail,
    /// Every mailbox the message belonged to when the search row was built,
    /// INTERSECTED with the resolved search scope. Keeping a membership in a
    /// folder outside the scope would let a client open the cached row through
    /// a mailbox the search never covered; the open revalidates against each
    /// scoped mailbox in turn.
    mailbox_ids: Vec<String>,
}

/// Run a search folder's persisted criteria: resolve `folder_ids` to backend
/// mailboxes, optionally expand each to its descendant subtree
/// (`RECURSIVE_SEARCH`), and drain the message rows of every folder in scope
/// (bounded by `mapi_max_contents_rows`). The caller MATERIALISES the match
/// set before installing the table (so `RopResetTable`, which clears the
/// restriction, cannot expose a non-matching row) and keeps the restriction
/// as well for `QueryPosition`/`FindRow` consistency.
async fn run_search_folder(
    cfg: &Config,
    jc: &crate::jmap::JmapClient,
    username: &str,
    password: &secrecy::SecretString,
    folder_ids: &[u64],
    search_flags: u32,
) -> Result<Option<Vec<crate::mapi::session::TableRow>>, RopErrorCode> {
    // `STOP_SEARCH` aborts the search before any backend work. `None` marks
    // that distinct outcome: the caller must serve an empty table WITHOUT
    // marking the population complete (a stopped search that never ran is not
    // a successful search with zero matches). `Some(rows)` is a real search.
    if search_flags & SEARCH_FLAG_STOP != 0 {
        return Ok(None);
    }
    let account_id = jc.get_account_id(username, password).await.map_err(|e| {
        tracing::warn!(error = %e, "JMAP account lookup for a MAPI search folder failed");
        RopErrorCode::DiskError
    })?;
    if account_id.is_empty() {
        return Err(RopErrorCode::DiskError);
    }
    let listing = jc
        .query_all_mailboxes(username, password)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "JMAP Mailbox/query for a MAPI search folder failed");
            RopErrorCode::DiskError
        })?;
    let mailboxes = listing.mailboxes;
    let root_fid = store::folder_id_from_backend("ROOT");
    let root_requested = folder_ids.contains(&root_fid);
    let mut scope: Vec<String> = Vec::new();
    for fid in folder_ids {
        let Some(id) = mailboxes
            .iter()
            .find(|m| {
                m.id.as_deref()
                    .map(store::folder_id_from_backend)
                    .is_some_and(|f| f == *fid)
            })
            .and_then(|m| m.id.as_deref())
        else {
            continue;
        };
        if !scope.iter().any(|s| s == id) {
            scope.push(id.to_string());
        }
    }
    if scope.is_empty() && !root_requested {
        return Ok(Some(Vec::new()));
    }
    if search_flags & SEARCH_FLAG_RECURSIVE != 0 {
        // The synthetic Root is not a JMAP mailbox. A recursive search scoped
        // to Root covers every top-level mailbox (and, through the subtree
        // walk below, their descendants); a non-recursive Root search has no
        // messages of its own and stays empty.
        let mut roots = scope.clone();
        if root_requested {
            for m in &mailboxes {
                if m.parent_id.is_none()
                    && let Some(id) = m.id.as_deref()
                    && !roots.iter().any(|s| s == id)
                {
                    roots.push(id.to_string());
                }
            }
        }
        let mut expanded: Vec<String> = Vec::new();
        for root in &roots {
            for id in mailbox_subtree_deepest_first(&mailboxes, root) {
                if !expanded.iter().any(|s| s == &id) {
                    expanded.push(id);
                }
            }
        }
        if !expanded.is_empty() {
            scope = expanded;
        }
    }
    let ceiling = cfg.mapi_max_contents_rows.max(1) as u64;
    let page_size = cfg.mapi_contents_page_size.max(1);
    let mut rows: Vec<crate::mapi::session::TableRow> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for mailbox_id in &scope {
        let folder_rows = drain_mailbox_rows(
            jc,
            username,
            password,
            &account_id,
            mailbox_id,
            &scope,
            page_size,
            ceiling,
        )
        .await?;
        for row in folder_rows {
            if seen.insert(row.row_id) {
                rows.push(row);
                if rows.len() as u64 > ceiling {
                    return Err(RopErrorCode::NotEnoughMemory);
                }
            }
        }
    }
    Ok(Some(rows))
}

/// Drain every message row of one mailbox, converting each row's source to a
/// [`SearchRowSource`] that remembers the mailbox. Bounded by `ceiling`; any
/// backend failure is a typed error (never a partial set).
#[allow(clippy::too_many_arguments)]
async fn drain_mailbox_rows(
    jc: &crate::jmap::JmapClient,
    username: &str,
    password: &secrecy::SecretString,
    account_id: &str,
    mailbox_id: &str,
    scope: &[String],
    page_size: usize,
    ceiling: u64,
) -> Result<Vec<crate::mapi::session::TableRow>, RopErrorCode> {
    let max_pages = usize::try_from(ceiling.div_ceil(page_size.max(1) as u64))
        .unwrap_or(usize::MAX)
        .saturating_add(2)
        .min(1_000_000);
    let mut all: Vec<crate::mapi::session::TableRow> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut position: u64 = 0;
    let mut anchor: Option<String> = None;
    let mut terminal = false;
    for _ in 0..max_pages {
        let mut page = query_email_page(
            jc,
            account_id,
            mailbox_id,
            page_size,
            position,
            anchor.as_deref(),
            username,
            password,
        )
        .await?;
        // A vanished anchor is re-read numerically just before the frontier,
        // the same rule `ensure_table_window` uses.
        let mut page_start = position;
        if page.anchor_not_found {
            page_start = position.saturating_sub(1);
            page = query_email_page(
                jc, account_id, mailbox_id, page_size, page_start, None, username, password,
            )
            .await?;
        }
        if page.total > ceiling {
            return Err(RopErrorCode::NotEnoughMemory);
        }
        let returned = page.returned;
        terminal = page.exhausted();
        anchor = page.query_last_id;
        for mut row in page.rows {
            if let Some(src) = row.source.take()
                && let Ok(email) = src.downcast::<crate::jmap::JmapEmail>()
            {
                let mut mailbox_ids: Vec<String> = email
                    .mailbox_ids
                    .as_ref()
                    .map(|m| {
                        m.iter()
                            .filter(|(_, member)| **member)
                            .map(|(id, _)| id.clone())
                            // Intersect with the search scope: a membership
                            // in a folder the search never covered must not
                            // keep the cached row openable.
                            .filter(|id| scope.iter().any(|s| s == id))
                            .collect()
                    })
                    .unwrap_or_default();
                if !mailbox_ids.iter().any(|id| id == mailbox_id) {
                    mailbox_ids.push(mailbox_id.to_string());
                }
                row.source = Some(std::sync::Arc::new(SearchRowSource {
                    email: (*email).clone(),
                    mailbox_ids,
                }));
            }
            if seen.insert(row.row_id) {
                all.push(row);
            }
        }
        if all.len() as u64 > ceiling {
            return Err(RopErrorCode::NotEnoughMemory);
        }
        position = page_start.saturating_add(returned);
        if terminal {
            break;
        }
    }
    if !terminal {
        // A server that never reports the end must not spin forever, and a
        // partial set is never a valid snapshot.
        tracing::warn!(
            mailbox_id = %mailbox_id,
            "MAPI search-folder drain did not terminate"
        );
        return Err(RopErrorCode::DiskError);
    }
    Ok(all)
}

/// Fetch one `Config::mapi_contents_page_size` page of a mailbox as table
/// rows. A backend failure is a typed [`RopErrorCode::DiskError`], never an
/// empty/partial page: the caller must not acknowledge a snapshot it could
/// not read.
#[allow(clippy::too_many_arguments)]
async fn query_email_page(
    jc: &crate::jmap::JmapClient,
    account_id: &str,
    mailbox_id: &str,
    page_size: usize,
    position: u64,
    anchor: Option<&str>,
    username: &str,
    password: &secrecy::SecretString,
) -> Result<EmailPage, RopErrorCode> {
    let limit = u64::try_from(page_size.max(1)).unwrap_or(u64::MAX);
    let params = crate::jmap::QueryEmailsParams {
        account_id,
        filter: Some(serde_json::json!({"inMailbox": mailbox_id})),
        sort: None,
        position,
        limit,
        anchor,
        anchor_offset: i32::from(anchor.is_some()),
        username,
        password,
    };
    let list = jc.query_emails(params).await.map_err(|e| {
        tracing::warn!(
            error = %e,
            mailbox_id = %mailbox_id,
            position,
            "JMAP Email/query for the MAPI contents table failed"
        );
        RopErrorCode::DiskError
    })?;
    let crate::jmap::EmailListResult {
        emails,
        total,
        query_last_id,
        anchor_not_found,
        limit,
        query_ids_len,
        ..
    } = list;
    let rows: Vec<crate::mapi::session::TableRow> = emails
        .into_iter()
        .filter_map(|e| {
            // A row without an id cannot be addressed by a later ROP, so it
            // must not become a phantom table row.
            let jid = e.id.clone()?;
            let source: std::sync::Arc<dyn std::any::Any + Send + Sync> = std::sync::Arc::new(e);
            Some(crate::mapi::session::TableRow {
                row_id: store::message_id_from_jmap(&jid),
                cells: Vec::new(),
                source: Some(source),
            })
        })
        .collect();
    // A MAPI table's absolute index space must match the JMAP result set. An
    // id that `Email/get` reported `notFound` (deleted between the query and
    // the get) would leave a hole, so the window's row count would no longer
    // line up with `total` and the client could never reach the end. Treat the
    // page as an inconsistent snapshot and let the caller retry: the next
    // query sees the shrunken result set and pages cleanly.
    if query_ids_len != rows.len() as u64 {
        tracing::warn!(
            mailbox_id = %mailbox_id,
            position,
            queried = query_ids_len,
            hydrated = rows.len(),
            "JMAP Email/query page lost ids during Email/get; refusing an inconsistent page"
        );
        return Err(RopErrorCode::DiskError);
    }
    Ok(EmailPage {
        rows,
        total,
        query_last_id,
        returned: query_ids_len,
        limit,
        anchor_not_found,
    })
}

/// Open a mail contents table with its FIRST page only, plus the page source
/// the handler uses to fetch the rest on demand.
///
/// ROADMAP P0 item 6: the previous builder drained the whole folder up to a
/// fixed ceiling and returned whatever it had collected when a page failed,
/// so a backend error or a large folder silently truncated the table. This
/// opens with the authoritative `total` and a bounded window; every later
/// page is fetched by `ensure_table_window`, and any failure is a typed
/// `DiskError` instead of a partial snapshot.
async fn open_email_contents_page(
    cfg: &Config,
    jc: &crate::jmap::JmapClient,
    username: &str,
    password: &secrecy::SecretString,
    mailbox_id: &str,
) -> Result<
    (
        Vec<crate::mapi::session::TableRow>,
        crate::mapi::session::JmapMailPageSource,
    ),
    RopErrorCode,
> {
    let account_id = jc.get_account_id(username, password).await.map_err(|e| {
        tracing::warn!(
            error = %e,
            mailbox_id = %mailbox_id,
            "JMAP account lookup for the MAPI contents table failed"
        );
        RopErrorCode::DiskError
    })?;
    if account_id.is_empty() {
        return Err(RopErrorCode::DiskError);
    }
    // Validated > 0 at startup; the floor keeps a zero from spinning a walk.
    let page_size = cfg.mapi_contents_page_size.max(1);
    let page = query_email_page(
        jc,
        &account_id,
        mailbox_id,
        page_size,
        0,
        None,
        username,
        password,
    )
    .await?;
    let exhausted = page.exhausted();
    let EmailPage {
        rows,
        total,
        query_last_id,
        returned,
        ..
    } = page;
    // `query_emails` already requires `total` when `calculateTotal` is set, so
    // an explicit zero with a non-empty page is an inconsistent server
    // response. Treating the page length as the total would cap the table at
    // one page and silently hide the rest of the folder; fail closed instead.
    if total == 0 && returned > 0 {
        tracing::warn!(
            mailbox_id = %mailbox_id,
            returned,
            "JMAP Email/query reported total 0 for a non-empty page; refusing a partial table"
        );
        return Err(RopErrorCode::DiskError);
    }
    let source = crate::mapi::session::JmapMailPageSource {
        mailbox_id: mailbox_id.to_string(),
        page_size,
        source_total: total,
        frontier: returned,
        next_anchor: query_last_id,
        exhausted,
        generation: 0,
    };
    Ok((rows, source))
}

/// A snapshot of a lazily paged table, read under the session lock.
#[derive(Clone)]
struct PagedTableState {
    source: crate::mapi::session::JmapMailPageSource,
    window_start: u64,
    window_len: u64,
    total: u64,
}

fn paged_table_state(ctx: &RopContext<'_>, handle_index: u8) -> Option<PagedTableState> {
    ctx.sessions
        .with_handle(ctx.session_id, handle_index, |h| match h {
            crate::mapi::session::Handle::Table {
                page_source: Some(src),
                window_start,
                rows,
                total,
                ..
            } => Some(PagedTableState {
                source: src.clone(),
                window_start: *window_start,
                window_len: rows.len() as u64,
                total: *total,
            }),
            _ => None,
        })
        .flatten()
}

/// Invalidate any in-flight page fetch for a table whose view is about to
/// change (Reset/Restrict/Sort).
fn bump_table_generation(ctx: &RopContext<'_>, handle_index: u8) {
    ctx.sessions.with_session_mut(ctx.session_id, |s| {
        if let Some(crate::mapi::session::Handle::Table {
            page_source: Some(src),
            ..
        }) = s.handle_mut(handle_index)
        {
            src.generation = src.generation.wrapping_add(1);
        }
    });
}

/// True when the loaded window already covers the requested absolute rows, or
/// when the table has nothing left to fetch (`start` at/after the total).
fn window_covers(state: &PagedTableState, start: u64, end: u64) -> bool {
    if state.total == 0 || start >= state.total {
        return true;
    }
    let end = end.min(state.total);
    start >= state.window_start && end <= state.window_start.saturating_add(state.window_len)
}

/// Ensure the live table holds the absolute rows `[start, end)`.
///
/// Only a lazily paged JMAP mail contents table needs work; a fully
/// materialised table returns immediately. Sequential forward reads continue
/// from the RFC 8620 §5.5 `anchor` so a concurrent insert/delete above the
/// window cannot shift a numeric offset and skip or duplicate a message.
///
/// The window is guaranteed to cover `start` on `Ok`: after the retry budget
/// is spent the function re-checks and answers a retryable `NetworkError`
/// rather than let the caller serve rows from a window that does not contain
/// its cursor.
async fn ensure_table_window(
    ctx: &RopContext<'_>,
    handle_index: u8,
    start: u64,
    end: u64,
) -> Result<(), RopErrorCode> {
    let Some(state) = paged_table_state(ctx, handle_index) else {
        return Ok(());
    };
    if window_covers(&state, start, end) {
        return Ok(());
    }
    let (Some(jc), Some(pw)) = (ctx.jmap, ctx.password) else {
        return Err(RopErrorCode::DiskError);
    };
    let account_id = jc.get_account_id(ctx.username, pw).await.map_err(|e| {
        tracing::warn!(error = %e, "JMAP account lookup for the MAPI table page failed");
        RopErrorCode::DiskError
    })?;
    if account_id.is_empty() {
        return Err(RopErrorCode::DiskError);
    }
    let page_size = state.source.page_size.max(1);
    let capacity = page_size
        .saturating_mul(4)
        .max(MAPI_QUERY_ROWS_MAX)
        .saturating_add(page_size);
    for _ in 0..8 {
        let Some(state) = paged_table_state(ctx, handle_index) else {
            return Ok(());
        };
        if window_covers(&state, start, end) {
            return Ok(());
        }
        let window_end = state.window_start.saturating_add(state.window_len);
        // Extend the current window when the requested rows start inside it;
        // otherwise fetch a fresh window at `start`.
        let append = start >= state.window_start && start <= window_end;
        let (fetch_position, fetch_anchor) = if append {
            (window_end, state.source.next_anchor.as_deref())
        } else {
            (start, None)
        };
        let mut position = fetch_position;
        let mut page = query_email_page(
            jc,
            &account_id,
            &state.source.mailbox_id,
            page_size,
            fetch_position,
            fetch_anchor,
            ctx.username,
            pw,
        )
        .await?;
        if page.anchor_not_found {
            // The anchor id vanished (deleted/moved). Re-read numerically just
            // before the frontier so the row after it is not skipped;
            // duplicates are filtered out when installing.
            position = fetch_position.saturating_sub(1);
            page = query_email_page(
                jc,
                &account_id,
                &state.source.mailbox_id,
                page_size,
                position,
                None,
                ctx.username,
                pw,
            )
            .await?;
        }
        let terminal = page.exhausted();
        let EmailPage {
            rows: incoming,
            total,
            query_last_id: anchor,
            returned,
            ..
        } = page;
        // A numeric fallback starts one row before the frontier. When that row
        // is already inside the window it is a harmless duplicate (filtered
        // below); when the window is empty it is BEFORE `window_start`, so the
        // result must replace the window rather than be appended out of order.
        let replace = !append || position < state.window_start;
        let applied = ctx
            .sessions
            .with_session_mut(ctx.session_id, |s| {
                let Some(crate::mapi::session::Handle::Table {
                    rows,
                    window_start,
                    page_source: Some(src),
                    total: table_total,
                    ..
                }) = s.handle_mut(handle_index)
                else {
                    return false;
                };
                if src.generation != state.source.generation
                    || src.frontier != state.source.frontier
                    || *window_start != state.window_start
                {
                    return false;
                }
                let mut incoming = incoming;
                if replace {
                    *rows = incoming;
                    *window_start = position;
                } else {
                    // A numeric fallback can overlap the previous page; keep
                    // the window duplicate-free (hash the window once).
                    let existing: std::collections::HashSet<u64> =
                        rows.iter().map(|r| r.row_id).collect();
                    incoming.retain(|r| !existing.contains(&r.row_id));
                    rows.extend(incoming);
                }
                src.frontier = position.saturating_add(returned);
                src.next_anchor = anchor;
                src.source_total = total;
                src.exhausted = terminal;
                // The page's total is authoritative even when it dropped to
                // zero (the mailbox was emptied): leaving a stale larger total
                // would keep the client asking for rows that no longer exist.
                *table_total = total;
                // Keep a bounded window, never evicting the rows the caller
                // asked for (`start`).
                let excess = rows.len().saturating_sub(capacity);
                let evictable =
                    usize::try_from(start.saturating_sub(*window_start)).unwrap_or(usize::MAX);
                let evict = excess.min(evictable);
                if evict > 0 {
                    rows.drain(..evict);
                    *window_start = window_start.saturating_add(evict as u64);
                }
                true
            })
            .unwrap_or(false);
        if !applied {
            // Another request changed the table; re-snapshot and retry.
            continue;
        }
        if terminal {
            return Ok(());
        }
    }
    // The table kept changing under this request. Re-check rather than let the
    // caller serve rows from a window that does not contain its cursor.
    match paged_table_state(ctx, handle_index) {
        None => Ok(()),
        Some(s) if window_covers(&s, start, end) => Ok(()),
        Some(_) => Err(RopErrorCode::NetworkError),
    }
}

/// Materialise every row of a lazily paged table into memory.
///
/// Used only by operations that need the WHOLE set (Restrict, SortTable,
/// FindRow, FastTransfer). A backend failure is a typed error and a folder
/// above `Config::mapi_max_contents_rows` answers `NotEnoughMemory`; neither
/// ever returns a silently truncated set.
async fn drain_table_source(ctx: &RopContext<'_>, handle_index: u8) -> Result<(), RopErrorCode> {
    let Some(state) = paged_table_state(ctx, handle_index) else {
        return Ok(());
    };
    let (Some(jc), Some(pw)) = (ctx.jmap, ctx.password) else {
        return Err(RopErrorCode::DiskError);
    };
    let ceiling = ctx.cfg.mapi_max_contents_rows.max(1) as u64;
    if state.total > ceiling {
        tracing::warn!(
            total = state.total,
            ceiling,
            mailbox_id = %state.source.mailbox_id,
            "MAPI table full drain exceeds the configured row ceiling"
        );
        return Err(RopErrorCode::NotEnoughMemory);
    }
    let account_id = jc.get_account_id(ctx.username, pw).await.map_err(|e| {
        tracing::warn!(error = %e, "JMAP account lookup for the MAPI table drain failed");
        RopErrorCode::DiskError
    })?;
    if account_id.is_empty() {
        return Err(RopErrorCode::DiskError);
    }
    let page_size = state.source.page_size.max(1);
    let max_pages = usize::try_from(ceiling.div_ceil(page_size as u64))
        .unwrap_or(usize::MAX)
        .saturating_add(2)
        .min(1_000_000);
    let mut all: Vec<crate::mapi::session::TableRow> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut position: u64 = 0;
    let mut anchor: Option<String> = None;
    let mut terminal = false;
    for _ in 0..max_pages {
        let mut page = query_email_page(
            jc,
            &account_id,
            &state.source.mailbox_id,
            page_size,
            position,
            anchor.as_deref(),
            ctx.username,
            pw,
        )
        .await?;
        // A vanished anchor is re-read numerically just before the frontier,
        // the same rule `ensure_table_window` uses: retrying at the unchanged
        // numeric position would step over the row that followed the deleted
        // anchor.
        let mut page_start = position;
        if page.anchor_not_found {
            page_start = position.saturating_sub(1);
            page = query_email_page(
                jc,
                &account_id,
                &state.source.mailbox_id,
                page_size,
                page_start,
                None,
                ctx.username,
                pw,
            )
            .await?;
        }
        if page.total > ceiling {
            return Err(RopErrorCode::NotEnoughMemory);
        }
        let returned = page.returned;
        terminal = page.exhausted();
        anchor = page.query_last_id;
        for r in page.rows {
            if seen.insert(r.row_id) {
                all.push(r);
            }
        }
        if all.len() as u64 > ceiling {
            return Err(RopErrorCode::NotEnoughMemory);
        }
        position = page_start.saturating_add(returned);
        if terminal {
            break;
        }
    }
    if !terminal {
        // A server that never reports the end must not spin forever, and a
        // partial set is never a valid snapshot.
        tracing::warn!(
            mailbox_id = %state.source.mailbox_id,
            "MAPI table drain did not terminate"
        );
        return Err(RopErrorCode::DiskError);
    }
    let applied = ctx
        .sessions
        .with_session_mut(ctx.session_id, |s| {
            let Some(crate::mapi::session::Handle::Table {
                rows,
                window_start,
                page_source,
                total,
                column_set,
                kind,
                parent_backend_id,
                restriction,
                ..
            }) = s.handle_mut(handle_index)
            else {
                return false;
            };
            let Some(src) = page_source.as_ref() else {
                return false;
            };
            if src.generation != state.source.generation {
                return false;
            }
            *rows = all;
            *window_start = 0;
            *page_source = None;
            // The drained set is the whole table; `total` must reflect the
            // ACTIVE view (the filtered count when a restriction is set).
            *total = filtered_indices(
                rows,
                column_set.as_slice(),
                restriction,
                *kind,
                parent_backend_id.as_str(),
            )
            .len() as u64;
            true
        })
        .unwrap_or(false);
    if !applied {
        return Err(RopErrorCode::NetworkError);
    }
    Ok(())
}

/// `Err` means the calendar could not be
/// read at all (an outage), which callers that must not present it as an
/// empty calendar have to know. An unconfigured CalDAV backend is `Ok(empty)`
/// — the gateway truthfully has no calendar to show. The rows retained across
/// collections are bounded by `Config::mapi_max_contents_rows`; a calendar
/// above it fails with [`CalendarTableTooLarge`] instead of pinning an
/// unbounded set (the caller answers `NotEnoughMemory`, a typed error).
async fn try_fetch_calendar_rows(
    cfg: &Config,
    caldav: Option<&crate::caldav::CaldavClient>,
    username: &str,
    password: &secrecy::SecretString,
    mailbox_id: &str,
) -> anyhow::Result<Vec<crate::mapi::session::TableRow>> {
    let _ = mailbox_id; // calendar uses the per-user collection href, not the
    // JMAP mailbox id (this is the synthetic Calendar folder).
    if cfg.caldav_base.is_empty() {
        tracing::debug!("mapi calendar contents: no caldav_base configured");
        return Ok(Vec::new());
    }
    let caldav = caldav.ok_or_else(|| anyhow::anyhow!("CalDAV client unavailable"))?;
    // `query_events` takes an ABSOLUTE collection URL (it hands the href
    // straight to reqwest). `calendar_collection_href` is the bare home path,
    // which reqwest rejects as a relative URL — so the calendar was ALWAYS
    // unreadable through this path. Discover the user's real calendar
    // collections (the same way the EAS/EWS calendar paths do) and query each.
    let collections = caldav
        .find_user_calendars(username, password.expose_secret())
        .await?;
    let now = chrono::Utc::now();
    let start = (now - chrono::Duration::days(730))
        .format("%Y%m%dT%H%M%SZ")
        .to_string();
    let end = (now + chrono::Duration::days(730))
        .format("%Y%m%dT%H%M%SZ")
        .to_string();
    let ceiling = cfg.mapi_max_contents_rows.max(1);
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // A repeated collection URL would re-REPORT the same events; the second
    // pass would then see a shrunken `remaining` and could answer
    // `CalendarTableTooLarge` for events already counted. Query each
    // collection once.
    let mut queried_hrefs = std::collections::HashSet::new();
    for href in &collections {
        if !queried_hrefs.insert(href.as_str()) {
            continue;
        }
        let raw = caldav
            .query_events(href, &start, &end, username, password.expose_secret())
            .await?;
        let remaining = ceiling.saturating_sub(rows.len());
        for row in parse_calendar_multistatus(&raw, href, remaining)? {
            if seen.insert(row.row_id) {
                rows.push(row);
                if rows.len() > ceiling {
                    tracing::warn!(
                        ceiling,
                        collections = collections.len(),
                        "MAPI calendar table exceeds the configured row ceiling"
                    );
                    return Err(CalendarTableTooLarge.into());
                }
            }
        }
    }
    Ok(rows)
}

/// The calendar table exceeded `Config::mapi_max_contents_rows`. A distinct
/// type so the caller can answer the permanent `NotEnoughMemory` instead of a
/// retryable `DiskError`.
#[derive(Debug)]
struct CalendarTableTooLarge;
impl std::fmt::Display for CalendarTableTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "calendar table exceeds the configured row ceiling")
    }
}
impl std::error::Error for CalendarTableTooLarge {}

/// `Err` means the address book could not be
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
                match crate::contacts::list_contacts_jmap(
                    jmap,
                    username,
                    password.expose_secret(),
                    crate::contacts::contact_photo_cap(cfg),
                )
                .await
                {
                    Ok(contacts) => {
                        return Ok(contacts
                            .into_iter()
                            .map(|c| {
                                contact_table_row(
                                    &c.href,
                                    &c.vcard,
                                    crate::contacts::contact_photo_cap(cfg),
                                )
                            })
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
fn contact_table_row(href: &str, vcard: &str, photo_cap: usize) -> crate::mapi::session::TableRow {
    let source: std::sync::Arc<dyn std::any::Any + Send + Sync> = std::sync::Arc::new(
        crate::mapi::converters::ContactSource::new(vcard, href, photo_cap),
    );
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
            match crate::carddav::CarddavClient::from_caldav_base(
                &cfg.caldav_base,
                crate::contacts::contact_vcard_body_cap(cfg),
            ) {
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
        .map(|c| contact_table_row(&c.href, &c.vcard, crate::contacts::contact_photo_cap(cfg)))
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
    cfg: &Config,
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
            crate::contacts::contact_photo_cap(cfg),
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
    // The contact-photo ceiling is the SAME value the LISTING uses, so a photo
    // the Contacts table advertises as `HasAttachments` is exactly one this
    // lookup can serve. It is capped at the fixed
    // `DEFAULT_MAX_ATTACHMENT_BYTES` (the `has_photo` classification constant)
    // and honours a lower configured `max_attachment_bytes`.
    let cap = crate::contacts::contact_photo_cap(cfg);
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
    let Some(vcard) =
        contact_vcard_from_href(cfg, jmap, carddav, username, password, &src.href).await?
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
    // buffer per request. This is the SAME contact-photo ceiling the
    // `has_photo` indicator and `targeted_contact_photo` use, so the served set
    // and the advertised set always match. The estimate is taken from the
    // base64 PAYLOAD only — a `data:` URI prefix and the `=` padding both
    // inflate the raw string and would reject a photo whose decoded size is
    // within the cap.
    let cap = crate::contacts::contact_photo_cap(cfg);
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

/// Extract the numeric status code from a WebDAV `<status>` line such as
/// `HTTP/1.1 404 Not Found` (or a bare `404`).
/// The `SearchFlags` a `RopGetSearchCriteria` response reports, describing the
/// STATE of the search ([MS-OXCFOLD] §2.2.1.5.2), not the request bits:
/// `SEARCH_COMPLETE` only once the population ran; `SEARCH_RUNNING` while the
/// initial population is in flight (distinct from a STOPped / never-run search,
/// state 0). The recursive/static request bits are echoed through.
fn search_state_flags(populated: bool, population_started: bool, search_flags: u32) -> u32 {
    let mut state = if populated { SEARCH_STATE_COMPLETE } else { 0 };
    if population_started && !populated {
        state |= SEARCH_STATE_RUNNING;
    }
    if search_flags & SEARCH_FLAG_RECURSIVE != 0 {
        state |= SEARCH_STATE_RECURSIVE;
    }
    if search_flags & SEARCH_FLAG_STATIC != 0 {
        state |= SEARCH_STATE_STATIC;
    }
    state
}

fn parse_dav_status_code(status_line: &str) -> Option<u16> {
    let mut tokens = status_line.split_whitespace();
    let first = tokens.next()?;
    let code_token = match first.get(..5) {
        Some(prefix) if prefix.eq_ignore_ascii_case("HTTP/") => tokens.next()?,
        _ => first,
    };
    if code_token.len() == 3 && code_token.bytes().all(|b| b.is_ascii_digit()) {
        code_token.parse::<u16>().ok()
    } else {
        None
    }
}

/// Parse a CalDAV `calendar-query` multistatus body into `TableRow`s whose
/// source is a `CalendarItem` built from each `<C:calendar-data>` iCalendar
/// blob (via `calendar::parse_ics_event`). The row id hashes the collection
/// href WITH the UID: two calendars may hold distinct copies of the same UID
/// (a meeting invitation delivered to both), and a UID-only id made the
/// collection merge drop the later copy so Outlook could not see or open it.
fn parse_calendar_multistatus(
    xml: &str,
    collection_href: &str,
    max_rows: usize,
) -> anyhow::Result<Vec<crate::mapi::session::TableRow>> {
    use quick_xml::Reader;
    use quick_xml::events::Event;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut in_calendar_data = false;
    let mut caldata_buf = String::new();
    let mut rows = Vec::new();
    let mut seen_rows = std::collections::HashSet::new();
    let mut saw_root_end = false;
    // Track the enclosing <propstat>: a <calendar-data> that was REQUESTED but
    // whose propstat carries a non-2xx status means the event data could not be
    // read. Returning the other events and dropping this one would present a
    // partial calendar as complete, so that is a typed error (an unrelated
    // optional property failing in a separate propstat is not).
    let mut in_propstat = false;
    let mut propstat_had_caldata = false;
    let mut propstat_status: Option<u16> = None;
    let mut in_status = false;
    let mut status_buf = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "propstat" => {
                in_propstat = true;
                propstat_had_caldata = false;
                propstat_status = None;
            }
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "status" => {
                in_status = true;
                status_buf.clear();
            }
            Ok(Event::Text(ref t)) if in_status => {
                status_buf.push_str(t);
            }
            Ok(Event::CData(ref t)) if in_status => {
                status_buf.push_str(t.as_ref());
            }
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                in_calendar_data = true;
                caldata_buf.clear();
                if in_propstat {
                    propstat_had_caldata = true;
                }
            }
            // A self-closing `<calendar-data/>` still marks the property as
            // requested in this propstat (its status says whether it failed).
            Ok(Event::Empty(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                if in_propstat {
                    propstat_had_caldata = true;
                }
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
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "status" => {
                in_status = false;
                let code = parse_dav_status_code(&status_buf);
                if in_propstat {
                    propstat_status = code;
                } else if code.is_some_and(|c| !(200..300).contains(&c)) {
                    // RFC 4918 §14.24: a `<response>` may carry a top-level
                    // `<status>` instead of a `<propstat>` when the resource
                    // itself failed (e.g. 404/403). Silently dropping it would
                    // present a partial calendar as complete.
                    return Err(anyhow::anyhow!(
                        "mapi calendar contents: resource response failed with status {}",
                        code.unwrap_or(0)
                    ));
                }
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
                    let row_id = store::message_id_from_jmap(&format!("{collection_href}#{uid}"));
                    if !seen_rows.insert(row_id) {
                        continue;
                    }
                    rows.push(crate::mapi::session::TableRow {
                        row_id,
                        cells: Vec::new(),
                        source: Some(source),
                    });
                    // Bound the retained rows WHILE parsing: a single
                    // collection with more events than the ceiling must not be
                    // fully materialised before the caller notices.
                    if rows.len() > max_rows {
                        return Err(CalendarTableTooLarge.into());
                    }
                }
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "propstat" => {
                if propstat_had_caldata
                    && propstat_status.is_some_and(|code| !(200..300).contains(&code))
                {
                    return Err(anyhow::anyhow!(
                        "mapi calendar contents: calendar-data propstat failed with status {}",
                        propstat_status.unwrap_or(0)
                    ));
                }
                in_propstat = false;
                propstat_had_caldata = false;
                propstat_status = None;
            }
            // A self-closing `<multistatus/>` (a valid empty multistatus per
            // RFC 4918 §13) is a complete empty snapshot, not a truncated body.
            Ok(Event::Empty(e)) if e.name().local_name().as_ref() == "multistatus" => {
                saw_root_end = true;
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "multistatus" => {
                saw_root_end = true;
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                // A malformed REPORT body is an OUTAGE, not "no events": returning
                // the rows accumulated so far would present a truncated calendar
                // as complete. The caller fails closed.
                return Err(anyhow::anyhow!(
                    "mapi calendar contents: multistatus parse error: {e}"
                ));
            }
            _ => {}
        }
        // Reuse the scratch buffer across iterations but shrink it back so
        // it never retains memory proportional to the largest event in the
        // multistatus response (matches the established quick-xml pattern in
        // `src/caldav.rs`).
        buf.clear();
    }
    if !saw_root_end {
        // A truncated body (a 207 with no closing `</multistatus>`) parses
        // without a quick-xml error but is not a complete snapshot.
        return Err(anyhow::anyhow!(
            "mapi calendar contents: truncated multistatus (no closing </multistatus>)"
        ));
    }
    Ok(rows)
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
            } else if let Some(sr) = src.downcast_ref::<SearchRowSource>() {
                // A search-folder row renders with its OWN source mailbox so
                // PR_PARENT_FOLDER_ID/PR_ENTRYID address the message's folder,
                // not the (absent) search-folder parent.
                store::email_to_cells(
                    &sr.email,
                    column_set,
                    kind,
                    sr.mailbox_ids.first().map(String::as_str).unwrap_or(""),
                )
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
                crate::mapi::converters::calendar_to_cells(c, column_set, mailbox_id, row.row_id)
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
                // `Order` 0x01 => descending ([MS-OXCDATA] §2.13.1).
                return if so.order & 0x01 != 0 {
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
mod tests;
