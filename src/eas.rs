// src/eas.rs
use crate::auth::AuthOutcome;
use crate::calendar::{parse_datetime, parse_ics_event};

use crate::error::GatewayError as Error;
use crate::jmap::{JmapClient, QueryCalendarEventsParams};
use crate::models::AppState;
use crate::permission::{PermissionContext, PermissionEnforcement};
use crate::sync::{self, SyncOptions, filter_type_to_start};
use crate::util::{canonicalize_username, normalize_username, resolve_xml_reference, xml_escape};
use crate::wbxml::Wbxml;
use crate::xml_fields::RequestFields;
use anyhow::Context;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue};
use axum::{
    body::Bytes,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Duration as ChronoDuration;
use dashmap::DashMap;
use futures_util::future::join_all;
use lru::LruCache;
use quick_xml::Reader;
use quick_xml::events::Event;
use roxmltree::Document;
use secrecy::{ExposeSecret, SecretString};
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Write as FmtWrite;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration as StdDuration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Mutex as TokioMutex;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_FREEBUSY_DAYS: i64 = 30;
/// Hard per-request body ceiling for EAS handler admission (1 MiB).
/// Larger sends (SendMail/SmartReply/SmartForward MIMEData) are rejected
/// at this layer independently of `Config::max_body_bytes`; the handler
/// decodes base64 MIMEData for the simple-message and relay paths.
const MAX_BODY_SIZE: usize = 1_048_576;

/// `Retry-After` advertised with the 503 returned when the authentication
/// backend is unreachable (AUDIT.md §17). Kept short so a client whose Ping
/// long-poll is interrupted by the outage re-attempts promptly once Stalwart
/// recovers; the value is advisory and clients typically apply their own
/// backoff on top. Shared with the EWS 503 path (`ews::ews_backend_unavailable`)
/// so both front doors advertise the same backoff.
pub const AUTH_BACKEND_RETRY_AFTER_SECS: u64 = 12;
const CALDAV_TIMEOUT: StdDuration = StdDuration::from_secs(30);
const MAX_PING_CACHE_ENTRIES: usize = 10_000;
/// How long a cached Ping parameter set stays usable without the device
/// re-pinging it. Devices re-issue Ping back-to-back, so an entry untouched
/// for this long belongs to a dead/re-provisioned device and must not steer
/// a future bare Ping (Status 2 storm / battery-drain guard).
const PING_CACHE_TTL: StdDuration = StdDuration::from_secs(60 * 60);
/// Upper bound on distinct device ids cached for a single mailbox. Re-provision
/// churn (new DeviceId per provisioning pass) must not let one account crowd
/// every other user out of the global LRU.
const MAX_PING_DEVICES_PER_OWNER: usize = 64;
/// Device ids are client-controlled strings; bound their contribution to the
/// cache key so a pathological client cannot blow up entry memory.
const MAX_PING_DEVICE_ID_LEN: usize = 64;

type PingCache = LruCache<String, PingCacheEntry>;

const _: () = assert!(MAX_PING_CACHE_ENTRIES > 0);
const _: () = assert!(MAX_PING_DEVICES_PER_OWNER > 0);

static PING_CACHE: LazyLock<TokioMutex<PingCache>> = LazyLock::new(|| {
    TokioMutex::new(LruCache::new(
        NonZeroUsize::new(MAX_PING_CACHE_ENTRIES).unwrap_or(NonZeroUsize::MIN),
    ))
});

/// Live Pings keyed `owner:device`, carrying a generation and a cancellation
/// token so a newly arriving Ping supersedes the previous outstanding one for
/// the same device (MS-ASCMD servers terminate the older request; without this
/// both Pings wake on the same change and answer `Status 2` together, then the
/// client's next Ping storms).
static PING_IN_FLIGHT: LazyLock<DashMap<String, (u64, CancellationToken)>> =
    LazyLock::new(DashMap::new);
static PING_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Normalise the client-supplied device id for cache/dedup keys.
fn ping_device_key_part(device_id: &str) -> String {
    device_id.chars().take(MAX_PING_DEVICE_ID_LEN).collect()
}

/// Fetch cached Ping parameters, expiring entries untouched for `PING_CACHE_TTL`.
async fn ping_cache_lookup(cache_key: &str) -> Option<PingCacheEntry> {
    let mut cache = PING_CACHE.lock().await;
    match cache.get(cache_key) {
        Some(entry) if entry.last_seen.elapsed() <= PING_CACHE_TTL => Some(entry.clone()),
        Some(_) => {
            cache.pop(cache_key);
            None
        }
        None => None,
    }
}

/// Store refresh Ping parameters for a device, bounding entries per owner.
async fn ping_cache_store(owner: &str, cache_key: String, entry: PingCacheEntry) {
    let mut cache = PING_CACHE.lock().await;
    let is_new = cache.put(cache_key.clone(), entry).is_none();
    if !is_new {
        return;
    }
    // New device id for this owner: if the owner now exceeds its fair share,
    // evict its stalest *other* entry so re-provision churn cannot crowd out
    // the global LRU.
    let prefix = format!("{}:", owner);
    let mut owner_count = 0usize;
    let mut oldest: Option<(String, Instant)> = None;
    for (key, value) in cache.iter() {
        if key.as_str() == cache_key || !key.starts_with(&prefix) {
            continue;
        }
        owner_count += 1;
        if oldest.as_ref().is_none_or(|(_, ts)| value.last_seen < *ts) {
            oldest = Some((key.clone(), value.last_seen));
        }
    }
    if owner_count >= MAX_PING_DEVICES_PER_OWNER
        && let Some((victim, _)) = oldest
    {
        cache.pop(&victim);
    }
}

/// RAII guard removing this Ping's entry from [`PING_IN_FLIGHT`] when the
/// request ends — but only if the entry still belongs to this Ping (a newer
/// Ping for the same device has a higher generation and survives).
struct PingInFlightGuard {
    key: String,
    generation: u64,
}

impl Drop for PingInFlightGuard {
    fn drop(&mut self) {
        PING_IN_FLIGHT.remove_if(&self.key, |_, (generation, _)| {
            *generation == self.generation
        });
    }
}

#[derive(Clone, Debug)]
struct PingFolder {
    id: String,
    class_name: String,
}

/// The content class of a folder a client subscribes to via EAS Ping.
///
/// Used to scope change-journal polling correctly: Tasks/Notes are gateway-local
/// (`resource_href` tags "task"/"note"), while Calendar/Email/Contacts flow through
/// `item_map`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PingFolderKind {
    Calendar,
    Email,
    Contacts,
    Tasks,
    Notes,
}

/// Classify a Ping folder by its collection id (falling back to class name).
///
/// Returns `None` for unknown folders, which `handle_ping` rejects with Status 7.
fn ping_folder_kind(folder: &PingFolder) -> Option<PingFolderKind> {
    let id = folder.id.as_str();
    match id {
        "1" => Some(PingFolderKind::Calendar),
        "2" | "3" | "4" | "5" | "6" | "12" => Some(PingFolderKind::Email),
        "8" => Some(PingFolderKind::Contacts),
        crate::tasks::TASKS_COLLECTION_ID => Some(PingFolderKind::Tasks),
        crate::tasks::NOTES_COLLECTION_ID => Some(PingFolderKind::Notes),
        _ => {
            // Fall back to the class name when the id is non-standard.
            match folder.class_name.to_ascii_lowercase().as_str() {
                "calendar" => Some(PingFolderKind::Calendar),
                "email" => Some(PingFolderKind::Email),
                "contacts" => Some(PingFolderKind::Contacts),
                "tasks" => Some(PingFolderKind::Tasks),
                "notes" => Some(PingFolderKind::Notes),
                _ => None,
            }
        }
    }
}

#[derive(Clone, Debug)]
struct PingCacheEntry {
    heartbeat: u64,
    folders: Vec<PingFolder>,
    /// Last time this device was seen pinging; drives TTL expiry so stale
    /// entries from dead or re-provisioned devices age out of the cache.
    last_seen: Instant,
}

/// RAII guard: releases the per-mailbox JMAP EventSource push monitor when
/// the Ping request ends, so the SSE stream is only held open while a client
/// is actually waiting on it.
struct PingMonitorGuard<'a> {
    registry: &'a crate::jmap_push::PushMonitorRegistry,
    owner: String,
}

impl Drop for PingMonitorGuard<'_> {
    fn drop(&mut self) {
        self.registry.release_email_monitor(&self.owner);
    }
}

#[derive(Clone, Debug, Default)]
struct ItemOperationsFetch {
    store: String,
    collection_id: Option<String>,
    server_id: Option<String>,
    long_id: Option<String>,
    file_reference: Option<String>,
    /// The raw `<Range>` value from this Fetch's `<Options>` block
    /// ([MS-ASCMD] §2.2.3.143.2): "m-n", zero-indexed inclusive bounds.
    /// Kept raw here; `parse_item_operations_byte_range` validates it and
    /// maps malformed values onto status 8.
    byte_range: Option<String>,
    /// The `<Options>` block inside this Fetch
    /// ([MS-ASCMD] §2.2.3.125.4), carrying airsyncbase:BodyPreference /
    /// BodyPartPreference ([MS-ASAIRS] §2.2.2.12, §2.2.2.3) and
    /// airsync:MIMESupport for the fetched item's body.
    options: Option<crate::eas_sync_options::EasSyncCollectionOptions>,
}

#[derive(Clone, Debug, Default)]
struct SearchRequest {
    store_name: String,
    query_text: Option<String>,
    range_start: usize,
    range_end: usize,
    /// The `<Options><MaxItems>` value parsed from the `<Store>` element
    /// ([MS-ASCMD] §2.2.3.103 MaxItems).
    max_items: Option<usize>,
}

#[derive(Clone, Debug, Default)]
struct EasRequest {
    command: String,
    sync_key: Option<String>,
    class: Option<String>,
    collection_id: Option<String>,
    device_id: Option<String>,
    policy_key: Option<String>,
    window_size: Option<usize>,
    get_changes: bool,
    filter_type: Option<u8>,
    /// The request arrived through Cloudflare's edge (`CF-RAY` header present).
    /// Ping uses this to clamp its hold time below Cloudflare's 125s default
    /// unanswered-request cutoff.
    via_cloudflare: bool,
}

/// A single Collection element within a Sync request.
/// Per MS-ASCMD §2.2.3.31.2, a Sync request can contain multiple
/// Collection elements inside the Collections container, allowing
/// the client to synchronize multiple folders in one request.
#[derive(Clone, Debug)]
struct SyncCollection {
    sync_key: Option<String>,
    collection_id: Option<String>,
    class: Option<String>,
    window_size: Option<usize>,
    /// Per MS-ASCMD §2.2.3.72, GetChanges defaults to true when absent.
    get_changes: bool,
    filter_type: Option<u8>,
    /// `<airsync:ConversationMode>` ([MS-ASCMD] §2.2.3.36.2, direct child of
    /// `<Collection>`): enables conversation-based filtering and the
    /// sync of conversation-based properties. Default when absent is
    /// disabled ([MS-ASCON] §2.2.2.5 semantics inverted only for
    /// GetItemEstimate; for Sync an absent element means "off").
    conversation_mode: bool,
    /// `<airsync:DeletesAsMoves>` ([MS-ASCMD] §2.2.1.21.3, direct child of
    /// `<Collection>`): 1/absent-with-tag means a client Delete soft-deletes
    /// the item into Deleted Items; 0 means permanent deletion. Absent element
    /// defaults to true (spec default).
    deletes_as_moves: bool,
    /// The parsed `<Options>` block ([MS-ASCMD] §2.2.3.125.6):
    /// FilterType, BodyPreference chain, BodyPartPreference, MIMESupport,
    /// MIMETruncation, MaxItems, Conflict, RightsManagementSupport.
    /// `None` when the request carried no `<Options>` for this collection,
    /// which means the sticky block from the previous request applies.
    options: Option<crate::eas_sync_options::EasSyncCollectionOptions>,
    /// The raw XML substring of this <Collection> element, used for
    /// mutation checks and apply_client_sync_mutations instead of
    /// the full request XML. This prevents cross-collection mutation
    /// leakage (e.g., Email <Add> being applied to Calendar collection).
    xml: String,
}

impl Default for SyncCollection {
    fn default() -> Self {
        Self {
            sync_key: None,
            collection_id: None,
            class: None,
            window_size: None,
            // Per MS-ASCMD §2.2.3.72, GetChanges is optional and
            // defaults to true (client wants server changes).
            get_changes: true,
            filter_type: None,
            conversation_mode: false,
            // [MS-ASCMD] §2.2.1.21.3: DeletesAsMoves defaults to true.
            deletes_as_moves: true,
            options: None,
            xml: String::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct CommandGrammar {
    namespace: &'static str,
    required_tags: &'static [&'static str],
    _optional_tags: &'static [&'static str],
}

fn command_grammar(command: &str) -> Option<CommandGrammar> {
    match command.to_ascii_lowercase().as_str() {
        "sync" => Some(CommandGrammar {
            namespace: "AirSync:",
            required_tags: &[], // Accept both single-collection and multi-collection structures; validated in validate_payload.
            _optional_tags: &[
                "SyncKey",
                "CollectionId",
                "Class",
                "Options",
                "Supported",
                "Commands",
                "WindowSize",
                "FilterType",
                "DeletesAsMoves",
                "GetChanges",
                "MoreAvailable",
                "Partial",
                "ConversationMode",
                "MIMESupport",
                "MIMETruncation",
                "MaxItems",
                "BodyPreference",
            ],
        }),
        "foldersync" => Some(CommandGrammar {
            namespace: "FolderHierarchy:",
            required_tags: &["SyncKey"],
            _optional_tags: &[],
        }),
        "foldercreate" => Some(CommandGrammar {
            namespace: "FolderHierarchy:",
            required_tags: &["SyncKey", "ParentId", "DisplayName"],
            _optional_tags: &["Type"],
        }),
        "folderdelete" => Some(CommandGrammar {
            namespace: "FolderHierarchy:",
            required_tags: &["SyncKey", "ServerId"],
            _optional_tags: &[],
        }),
        "folderupdate" => Some(CommandGrammar {
            namespace: "FolderHierarchy:",
            required_tags: &["SyncKey", "ServerId"],
            _optional_tags: &["ParentId", "DisplayName"],
        }),
        "gethierarchy" => Some(CommandGrammar {
            namespace: "FolderHierarchy:",
            required_tags: &[],
            _optional_tags: &[],
        }),
        "getattachment" => Some(CommandGrammar {
            namespace: "",
            required_tags: &[],
            _optional_tags: &["AttachmentName", "FileReference"],
        }),
        "find" => Some(CommandGrammar {
            namespace: "Find:",
            required_tags: &[],
            _optional_tags: &[
                "Find",
                "RowId",
                "Range",
                "SearchScope",
                "SearchCriteria",
                "GALSuffix",
                "GALLimit",
                "GALSearchCriterion",
                "GallerySearchCriterion",
            ],
        }),
        "provision" => Some(CommandGrammar {
            namespace: "Provision:",
            required_tags: &[],
            _optional_tags: &[
                "Policies",
                "Policy",
                "PolicyType",
                "PolicyKey",
                "Status",
                "Data",
            ],
        }),
        "settings" => Some(CommandGrammar {
            namespace: "Settings:",
            required_tags: &[],
            _optional_tags: &[
                "UserInformation",
                "Oof",
                "DevicePassword",
                "DeviceInformation",
            ],
        }),
        "ping" => Some(CommandGrammar {
            namespace: "Ping:",
            required_tags: &[],
            _optional_tags: &[
                "HeartbeatInterval",
                "Folders",
                "Folder",
                "Id",
                "Class",
                "MaxFolders",
            ],
        }),
        "itemoperations" => Some(CommandGrammar {
            namespace: "ItemOperations:",
            required_tags: &[],
            _optional_tags: &[
                "Fetch",
                "Store",
                "CollectionId",
                "ServerId",
                "LongId",
                "Options",
            ],
        }),
        "search" => Some(CommandGrammar {
            namespace: "Search:",
            required_tags: &[],
            _optional_tags: &["Store", "Name", "Query", "Options", "Range"],
        }),
        "meetingresponse" => Some(CommandGrammar {
            namespace: "MeetingResponse:",
            required_tags: &[],
            _optional_tags: &["RequestId", "UserResponse", "InstanceId", "SendResponse"],
        }),
        "resolverecipients" => Some(CommandGrammar {
            namespace: "ResolveRecipients:",
            required_tags: &[],
            _optional_tags: &["To", "Options", "MaxCertificates", "MaxAmbiguousRecipients"],
        }),
        "validatecert" => Some(CommandGrammar {
            namespace: "ValidateCert:",
            required_tags: &[],
            _optional_tags: &["Certificates", "Certificate", "CertChain"],
        }),
        "getitemestimate" => Some(CommandGrammar {
            namespace: "GetItemEstimate:",
            required_tags: &[],
            _optional_tags: &[
                "Collections",
                "Collection",
                "SyncKey",
                "CollectionId",
                "Class",
                "Options",
            ],
        }),
        "moveitems" => Some(CommandGrammar {
            namespace: "Move:",
            required_tags: &[],
            _optional_tags: &["Move", "SrcMsgId", "SrcFldId", "DstFldId"],
        }),
        "sendmail" => Some(CommandGrammar {
            namespace: "SendMail:",
            required_tags: &[],
            _optional_tags: &["ClientId", "SaveInSentItems", "MIMEData"],
        }),
        "smartreply" => Some(CommandGrammar {
            namespace: "SmartReply:",
            required_tags: &[],
            _optional_tags: &[
                "ClientId",
                "SaveInSentItems",
                "SourceMessageId",
                "SourceFolderId",
                "MIMEData",
            ],
        }),
        "smartforward" => Some(CommandGrammar {
            namespace: "SmartForward:",
            required_tags: &[],
            _optional_tags: &[
                "ClientId",
                "SaveInSentItems",
                "SourceMessageId",
                "SourceFolderId",
                "MIMEData",
            ],
        }),
        _ => None,
    }
}

fn validate_payload(command: &str, xml: &str) -> Result<(), &'static str> {
    let lower_cmd = command.to_ascii_lowercase();
    let grammar = command_grammar(&lower_cmd).ok_or("Unsupported command")?;
    if xml.trim().is_empty() {
        return Err("Empty request body");
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let (root_name, root_ns) = loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name().local_name().as_ref().to_string();
                let qname = e.name();
                let qname_bytes = qname.as_ref();

                let ns = if let Some(colon_pos) = qname_bytes.find(':') {
                    let prefix = &qname_bytes[..colon_pos];
                    e.attributes()
                        .flatten()
                        .find_map(|attr| {
                            let key = attr.key.as_ref();
                            if key.starts_with("xmlns:") && &key[6..] == prefix {
                                Some(attr.value.to_string())
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default()
                } else {
                    e.attributes()
                        .flatten()
                        .find_map(|attr| {
                            if attr.key.as_ref() == "xmlns" {
                                Some(attr.value.to_string())
                            } else {
                                None
                            }
                        })
                        .unwrap_or_default()
                };
                break (name, ns);
            }
            Ok(Event::Eof) | Err(_) => return Err("Missing root element"),
            _ => {}
        }
        buf.clear();
    };

    if root_name.to_ascii_lowercase() != lower_cmd {
        return Err("Root element does not match command");
    }
    // [MS-ASCMD] §2.2.1.14–§2.2.1.16: SendMail, SmartReply and SmartForward all
    // live on the shared `ComposeMail:` code page, so a conformant client sends
    // `<SendMail xmlns="ComposeMail:">`. The per-command URIs stay accepted for
    // clients that spell them that way.
    let namespace_ok = root_ns.is_empty()
        || root_ns.contains(grammar.namespace)
        || (matches!(
            lower_cmd.as_str(),
            "sendmail" | "smartreply" | "smartforward"
        ) && root_ns.contains("ComposeMail:"));
    if !namespace_ok {
        return Err("Invalid namespace");
    }

    // Helper to check if an element with the given local name appears in the XML.
    // This is more robust than naive string search (avoids false positives like <FooBar> or comments).
    fn element_exists(xml: &str, local_name: &str) -> bool {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) | Ok(Event::Empty(e))
                    if e.name().local_name().as_ref() == local_name =>
                {
                    return true;
                }
                Ok(Event::Eof) => return false,
                Ok(_) => {} // ignore other event types (Text, End, CData, etc.)
                Err(_) => return false,
            }
        }
    }

    // Validate required tags. For container elements (e.g., <Collections>), we only need to check for
    // the presence of the opening tag, as they contain nested elements and have no text content.
    // For non-container elements, we require non-empty text content (checked later by handler).
    for &required in grammar.required_tags {
        if !element_exists(xml, required) {
            return Err("Missing required tag");
        }
    }

    match lower_cmd.as_str() {
        "sync" => {
            // Custom validation for sync: accept either multi-collection (<Collections>) or legacy single-collection.
            let mut reader = Reader::from_str(xml);
            reader.config_mut().trim_text(true);
            let mut buf = Vec::new();
            let mut in_collections = false;
            let mut found_collection = false;
            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(Event::Start(e)) => {
                        let name = e.name().local_name();
                        if name.as_ref() == "Collections" {
                            in_collections = true;
                        } else if in_collections && name.as_ref() == "Collection" {
                            found_collection = true;
                        }
                    }
                    Ok(Event::End(e)) => {
                        if e.name().local_name().as_ref() == "Collections" {
                            in_collections = false;
                        }
                    }
                    Ok(Event::Eof) => break,
                    Ok(_) => {} // ignore all other event types (Empty, Text, CData, etc.)
                    Err(_) => return Err("Invalid XML in sync request"),
                }
                buf.clear();
            }
            if !found_collection {
                return Err("Missing required Collection element inside Collections");
            }

            // Add requires ClientId (per MS-ASCAL §2.2.3.22). Use element presence detection.
            if element_exists(xml, "Add") && !element_exists(xml, "ClientId") {
                return Err("Add requires ClientId");
            }
        }
        "meetingresponse" if extract_first_tag_text(xml, b"UserResponse").is_none() => {
            return Err("MeetingResponse requires UserResponse");
        }
        _ => {}
    }
    Ok(())
}

fn parse_basic_auth(headers: &HeaderMap) -> Option<(String, SecretString)> {
    let auth = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let auth = auth.trim();
    if !auth.to_ascii_lowercase().starts_with("basic ") {
        return None;
    }
    let b64 = &auth[6..].trim();
    let mut decoded = zeroize::Zeroizing::new(Vec::new());
    BASE64.decode_vec(b64.as_bytes(), decoded.as_mut()).ok()?;
    let creds = zeroize::Zeroizing::new(String::from_utf8(decoded.to_vec()).ok()?);
    let idx = creds.find(':')?;
    let raw_user = creds[..idx].to_string();
    // Strip domain prefix like "EXAMPLE\user" → "user"
    let user = normalize_username(&raw_user).to_string();
    let pass = SecretString::from(creds[idx + 1..].to_string());
    Some((user, pass))
}

fn extract_root_command(xml: &str) -> Option<String> {
    if xml.trim().is_empty() {
        return None;
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                return Some(e.name().local_name().as_ref().to_string());
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// Extract the inner content of every occurrence of `<tag>...</tag>` in
/// `xml`. Used for repeated sibling blocks such as Settings OofMessage nodes.
///
/// Deliberately NOT nesting-aware and NOT XML-aware: the first `</tag>` closes
/// the block, the inner bytes are returned verbatim (lossy UTF-8), and a block
/// with no close tag ends the scan. Callers rely on that (it is how the legacy
/// Settings/OofMessage shape is read); `ews::extract_all_tag_blocks_checked`
/// is the nesting-aware, whole-block variant.
///
/// The search is `memchr::memmem`, so the body is scanned in O(n); the
/// `windows().position()` walk this replaced was O(n·m) per block and ran on
/// every OofMessage/Request/SendResponse element.
fn extract_all_tag_blocks(xml: &str, tag: &[u8]) -> Vec<String> {
    let mut open = Vec::with_capacity(tag.len() + 2);
    open.push(b'<');
    open.extend_from_slice(tag);
    open.push(b'>');
    let mut close = Vec::with_capacity(tag.len() + 3);
    close.extend_from_slice(b"</");
    close.extend_from_slice(tag);
    close.push(b'>');
    let mut blocks = Vec::new();
    let bytes = xml.as_bytes();
    let mut pos = 0;
    while let Some(rel) = memchr::memmem::find(&bytes[pos..], &open) {
        let start = pos + rel + open.len();
        if let Some(rel_end) = memchr::memmem::find(&bytes[start..], &close) {
            blocks.push(String::from_utf8_lossy(&bytes[start..start + rel_end]).into_owned());
            pos = start + rel_end + close.len();
        } else {
            break;
        }
    }
    blocks
}

fn extract_first_tag_text(xml: &str, tag: &[u8]) -> Option<String> {
    crate::xml_fields::first_tag_text(xml, tag)
}

fn extract_all_tag_text(xml: &str, tag: &[u8]) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut inside = false;
    let mut value = String::new();
    let mut values = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref().as_bytes() == tag => {
                inside = true;
                value.clear();
            }
            Ok(Event::Text(t)) if inside => value.push_str(t.as_ref()),
            Ok(Event::CData(t)) if inside => value.push_str(t.as_ref()),
            Ok(Event::GeneralRef(r)) if inside => {
                value.push_str(&resolve_xml_reference(r.as_ref()))
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref().as_bytes() == tag => {
                inside = false;
                values.push(std::mem::take(&mut value));
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    values
}

/// Parse all Collection elements from a Sync request.
///
/// Per MS-ASCMD §2.2.3.31.2, a Sync request can contain 1..N Collection
/// elements inside the Collections container. Android clients (including
/// Gmail's Exchange account) send multi-collection Sync requests to
/// synchronize calendar and email folders in a single round-trip.
///
/// Each Collection contains its own SyncKey, CollectionId, Class,
/// WindowSize, FilterType, and GetChanges. The response MUST contain
/// a corresponding Collection element for each request Collection.
///
/// Parse all Collection elements from a Sync request.
///
/// Per MS-ASCMD §2.2.3.31.2, a Sync request can contain 1..N Collection
/// elements inside the Collections container. Android clients (including
/// Gmail's Exchange account) send multi-collection Sync requests to
/// synchronize calendar and email folders in a single round-trip.
///
/// Each Collection contains its own SyncKey, CollectionId, Class,
/// WindowSize, FilterType, and GetChanges. The response MUST contain
/// a corresponding Collection element for each request Collection.
///
/// The raw XML of each `<Collection>` element is captured using
/// `reader.buffer_position()` to obtain accurate byte offsets in the original
/// request string, preventing cross-collection mutation leakage when
/// checking permissions and applying mutations.
///
/// This parser tracks the nesting depth inside the current Collection to
/// ensure that only *direct child* elements are interpreted as collection-level
/// fields. This prevents <Add>/<Change> commands inside <Commands> from
/// contaminating the field values (e.g., an <Add><Class>...</Class></Add>
/// will not overwrite the collection's Class). It also handles CDATA
/// sections in the same way as text events, so field values wrapped in CDATA
/// are not silently lost.
/// Parse the global EAS Sync `WindowSize` — the `WindowSize` that is a
/// *direct child* of the `Sync` root element (MS-ASCMD §2.2.3.199), distinct
/// from the per-collection `WindowSize` nested inside `<Collection>`.
///
/// Spec interpretation of the value: 0 and values above 512 are treated as
/// 512. Returns `None` when the request carries no global WindowSize.
///
/// Depth-1 tracking is required because a naive "first `<WindowSize>` in the
/// document" scan would wrongly capture a collection-level element in
/// multi-collection requests.
fn parse_global_window_size(xml: &str) -> Option<usize> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    // 0 = at/above the root, 1 = direct child of the root element.
    let mut depth: usize = 0;
    let mut capture = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let is_target = depth == 1 && e.name().local_name().as_ref() == "WindowSize";
                if is_target {
                    capture = true;
                }
                depth += 1;
            }
            Ok(Event::End(_)) => {
                depth = depth.saturating_sub(1);
                if capture && depth == 1 {
                    // Leaving the target element without having seen text:
                    // an empty <WindowSize/> — treat as absent.
                    capture = false;
                }
            }
            Ok(Event::Text(t)) if capture => {
                let text = t.to_string();
                if let Ok(v) = text.trim().parse::<usize>() {
                    return Some(if v == 0 || v > 512 { 512 } else { v });
                }
                capture = false;
            }
            Ok(Event::CData(c)) if capture => {
                let text = c.to_string();
                if let Ok(v) = text.trim().parse::<usize>() {
                    return Some(if v == 0 || v > 512 { 512 } else { v });
                }
                capture = false;
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

fn parse_sync_collections(xml: &str) -> Vec<SyncCollection> {
    let mut reader = Reader::from_str(xml);
    // Text is NOT trimmed per event: a value containing an entity is split into
    // several text events, and trimming each one would drop the whitespace
    // around the entity. Values are trimmed once, when committed.
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut collections = Vec::new();
    let mut current_collection: Option<SyncCollection> = None;
    let mut collection_start: Option<u64> = None;
    // Depth counter: 0 = not inside a Collection, 1 = inside the Collection element but not in a child, >1 = nested deeper.
    let mut depth: usize = 0;
    // Current tag name when we are at depth 1 (direct child of Collection).
    let mut current_tag: Option<Vec<u8>> = None;
    // Accumulates a direct child's character data across every event quick-xml
    // splits it into. A value containing an entity (`&amp;` in a CalDAV href)
    // arrives as Text + GeneralRef + Text, so assigning per event would keep
    // only the LAST segment and silently truncate the CollectionId.
    let mut child_text = String::new();

    loop {
        let start_pos = reader.buffer_position();
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().local_name();
                if name.as_ref() == "Collection" {
                    // Entering a new Collection element.
                    collection_start = Some(start_pos);
                    current_collection = Some(SyncCollection::default());
                    depth = 1;
                    current_tag = None;
                } else if depth == 1 && current_collection.is_some() {
                    // Direct child of Collection: track its tag name for potential text capture.
                    current_tag = Some(name.as_ref().as_bytes().to_vec());
                    child_text.clear();
                    depth = 2;
                } else if depth >= 2 {
                    // Nested further inside; increment depth.
                    depth += 1;
                }
            }
            Ok(Event::Text(t)) => {
                // Text content of a direct child element. `decode` borrows when
                // the bytes are already valid UTF-8, so no allocation happens
                // for the common case.
                if depth == 2 {
                    child_text.push_str(t.as_ref());
                }
                // For depth > 2 we ignore text inside deeper nested structures.
            }
            Ok(Event::CData(cdata)) => {
                // Treat CDATA exactly like Text.
                if depth == 2 {
                    child_text.push_str(cdata.as_ref());
                }
            }
            Ok(Event::GeneralRef(r)) => {
                // An entity inside a direct child's text: append the DECODED
                // character so the accumulated value is the complete string.
                if depth == 2 {
                    child_text.push_str(&resolve_xml_reference(r.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                if e.name().local_name().as_ref() == "Collection" {
                    if let Some(mut coll) = current_collection.take() {
                        // After reading the End event, buffer_position() is just after the closing '>'
                        let end_pos = reader.buffer_position();
                        if let Some(start) = collection_start.take() {
                            let start_idx = start as usize;
                            let end_idx = end_pos as usize;
                            if start_idx < end_idx && end_idx <= xml.len() {
                                coll.xml = xml[start_idx..end_idx].to_string();
                            } else {
                                tracing::warn!(
                                    "parse_sync_collections: invalid slice start={}, end={}, xml_len={}",
                                    start_idx,
                                    end_idx,
                                    xml.len()
                                );
                            }
                        }
                        // Parse the <Options> block ([MS-ASCMD] §2.2.3.125.6)
                        // and the collection-level control elements
                        // (<ConversationMode>, <DeletesAsMoves>) from the raw
                        // Collection XML; they live at Collection scope.
                        let parsed = crate::eas_sync_options::parse_collection_options(&coll.xml);
                        coll.conversation_mode = parsed.controls.conversation_mode.unwrap_or(false);
                        coll.deletes_as_moves = parsed.controls.deletes_as_moves.unwrap_or(true);
                        coll.options = if parsed.options.explicitly_set {
                            Some(parsed.options)
                        } else {
                            None
                        };
                        collections.push(coll);
                    }
                    depth = 0;
                    current_tag = None;
                } else if depth == 2 {
                    // Closing a direct child element of Collection: the value is
                    // complete now, so commit it (moving the buffer, not cloning).
                    if let Some(tag) = current_tag.take()
                        && let Some(coll) = current_collection.as_mut()
                    {
                        let text = std::mem::take(&mut child_text);
                        let value = text.trim();
                        match tag.as_slice() {
                            b"SyncKey" => coll.sync_key = Some(value.to_string()),
                            b"CollectionId" => coll.collection_id = Some(value.to_string()),
                            b"Class" => coll.class = Some(value.to_string()),
                            b"WindowSize" => coll.window_size = value.parse().ok(),
                            b"FilterType" => coll.filter_type = value.parse().ok(),
                            b"GetChanges" => coll.get_changes = value != "0",
                            _ => {}
                        }
                    }
                    depth = 1;
                } else if depth > 2 {
                    depth -= 1;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                tracing::debug!("parse_sync_collections: XML error: {}", e);
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    collections
}

fn value_from_query(query: &HashMap<String, String>, key: &str) -> Option<String> {
    query
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.clone())
}

fn command_from_query(query: &HashMap<String, String>) -> Option<String> {
    query
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Cmd"))
        .map(|(_, v)| v.clone())
}

fn parse_ping_folders(xml: &str) -> Vec<PingFolder> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut in_folder = false;
    let mut in_id = false;
    let mut in_class = false;
    let mut current_id: Option<String> = None;
    let mut current_class: Option<String> = None;
    let mut id_buf = String::new();
    let mut class_buf = String::new();
    let mut folders = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "Folder" => {
                in_folder = true;
                current_id = None;
                current_class = None;
            }
            Ok(Event::Start(e)) if in_folder && e.name().local_name().as_ref() == "Id" => {
                in_id = true;
                id_buf.clear();
            }
            Ok(Event::Start(e)) if in_folder && e.name().local_name().as_ref() == "Class" => {
                in_class = true;
                class_buf.clear();
            }
            Ok(Event::Text(t)) if in_id => id_buf.push_str(t.as_ref()),
            Ok(Event::Text(t)) if in_class => class_buf.push_str(t.as_ref()),
            Ok(Event::GeneralRef(r)) if in_id => {
                id_buf.push_str(&resolve_xml_reference(r.as_ref()))
            }
            Ok(Event::GeneralRef(r)) if in_class => {
                class_buf.push_str(&resolve_xml_reference(r.as_ref()))
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "Id" => {
                in_id = false;
                current_id = Some(std::mem::take(&mut id_buf));
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "Class" => {
                in_class = false;
                current_class = Some(std::mem::take(&mut class_buf));
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "Folder" => {
                if let (Some(id), Some(class_name)) = (current_id.take(), current_class.take()) {
                    folders.push(PingFolder { id, class_name });
                }
                in_folder = false;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    folders
}

fn parse_item_operations_fetches(xml: &str) -> Vec<ItemOperationsFetch> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut fetches = Vec::new();
    let mut current: Option<ItemOperationsFetch> = None;
    let mut current_tag: Option<Vec<u8>> = None;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().local_name().as_ref() == "Fetch" => {
                current = Some(ItemOperationsFetch::default());
                current_tag = None;
            }
            Ok(Event::Start(e)) if current.is_some() => {
                current_tag = Some(e.name().local_name().as_ref().as_bytes().to_vec());
            }
            Ok(Event::Text(t)) if current.is_some() => {
                let text = t.to_string();
                if let Some(fetch) = current.as_mut() {
                    match current_tag.as_deref() {
                        Some(b"Store") => fetch.store = text,
                        Some(b"CollectionId") => fetch.collection_id = Some(text),
                        Some(b"ServerId") => fetch.server_id = Some(text),
                        Some(b"LongId") => fetch.long_id = Some(text),
                        Some(b"FileReference") => fetch.file_reference = Some(text),
                        Some(b"Range") => fetch.byte_range = Some(text),
                        _ => {}
                    }
                }
            }
            Ok(Event::GeneralRef(r)) if current.is_some() => {
                let text = resolve_xml_reference(r.as_ref());
                if let Some(fetch) = current.as_mut() {
                    match current_tag.as_deref() {
                        Some(b"Store") => fetch.store = text,
                        Some(b"CollectionId") => fetch.collection_id = Some(text),
                        Some(b"ServerId") => fetch.server_id = Some(text),
                        Some(b"LongId") => fetch.long_id = Some(text),
                        Some(b"FileReference") => fetch.file_reference = Some(text),
                        Some(b"Range") => fetch.byte_range = Some(text),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) if e.name().local_name().as_ref() == "Fetch" => {
                if let Some(fetch) = current.take() {
                    fetches.push(fetch);
                }
                current_tag = None;
            }
            Ok(Event::End(_)) if current.is_some() => current_tag = None,
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    // Attach each `<Fetch>` block's `<Options>` ([MS-ASCMD] §2.2.3.125.4)
    // — airsyncbase:BodyPreference / BodyPartPreference and
    // airsync:MIMESupport — to its fetch, in document order.
    // `extract_all_tag_blocks` returns the blocks in the same order the
    // streaming parser emitted them.
    let blocks = extract_all_tag_blocks(xml, b"Fetch");
    for (fetch, block) in fetches.iter_mut().zip(blocks) {
        let parsed = crate::eas_sync_options::parse_collection_options(&block);
        if parsed.options.explicitly_set {
            fetch.options = Some(parsed.options);
        }
    }
    fetches
}

/// One `<Move>` operation inside an `ItemOperations` request
/// ([MS-ASCMD] §2.2.3.117.1). The spec shape is a conversation move
/// (`ConversationId` + `DstFldId`); the gateway also accepts a single-message
/// address (`SrcMsgId`/`SrcFldId`) because that is the shape Outlook clients
/// have been observed to send and it maps 1:1 onto the MoveItems machinery.
#[derive(Debug, Clone, Default)]
struct ItemOperationsMove {
    conversation_id: Option<String>,
    src_msg_id: Option<String>,
    src_fld_id: Option<String>,
    dst_fld_id: String,
}

/// One `<EmptyFolderContents>` operation inside an `ItemOperations` request
/// ([MS-ASCMD] §2.2.3.58).
#[derive(Debug, Clone, Default)]
struct ItemOperationsEmptyFolder {
    collection_id: String,
    delete_subfolders: bool,
}

fn parse_item_operations_moves(xml: &str) -> Vec<ItemOperationsMove> {
    extract_all_tag_blocks(xml, b"Move")
        .into_iter()
        .map(|block| ItemOperationsMove {
            conversation_id: extract_first_tag_text(&block, b"ConversationId"),
            src_msg_id: extract_first_tag_text(&block, b"SrcMsgId"),
            src_fld_id: extract_first_tag_text(&block, b"SrcFldId"),
            dst_fld_id: extract_first_tag_text(&block, b"DstFldId").unwrap_or_default(),
        })
        .collect()
}

fn parse_item_operations_empty_folders(xml: &str) -> Vec<ItemOperationsEmptyFolder> {
    extract_all_tag_blocks(xml, b"EmptyFolderContents")
        .into_iter()
        .map(|block| ItemOperationsEmptyFolder {
            collection_id: extract_first_tag_text(&block, b"CollectionId").unwrap_or_default(),
            delete_subfolders: block.contains("<DeleteSubFolders>")
                || block.contains("<DeleteSubFolders/>"),
        })
        .collect()
}

/// Extract the `<Options>` block inner XML from a `<Store>` element in a
/// Search command request ([MS-ASCMD] §2.2.3.125.5 Options (Search)).
///
/// Returns the full `<Options>...</Options>` element so callers can parse
/// Range / MaxItems / etc. from the correct scope rather than matching the
/// `Range` local name anywhere in the document (which could pick up an
/// ItemOperations `<Options>` echo or a stray `Range` from another command).
fn extract_store_options(xml: &str) -> Option<String> {
    // Find the first <Store> element.
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut found_store = false;
    let mut store_depth = 0usize;
    let mut store_start = None;
    loop {
        let before = reader.buffer_position() as usize;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if !found_store && e.name().local_name().as_ref().as_bytes() == b"Store" {
                    found_store = true;
                    store_start = Some(before);
                    store_depth = 1;
                } else if found_store {
                    store_depth += 1;
                }
            }
            Ok(Event::End(_)) if found_store => {
                store_depth -= 1;
                if store_depth == 0 {
                    break;
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
    let start = store_start?;

    // Now scan from inside <Store> for <Options>...</Options>.
    let mut reader = quick_xml::Reader::from_str(&xml[start..]);
    let mut buf = Vec::new();
    let mut opt_depth = 0usize;
    let mut found_opt = false;
    let mut opt_start = 0usize;
    loop {
        let before = reader.buffer_position() as usize;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if !found_opt && e.name().local_name().as_ref().as_bytes() == b"Options" {
                    found_opt = true;
                    opt_start = before;
                    opt_depth = 1;
                } else if found_opt {
                    opt_depth += 1;
                }
            }
            Ok(Event::End(_)) if found_opt => {
                opt_depth -= 1;
                if opt_depth == 0 {
                    return xml[start + opt_start..start + reader.buffer_position() as usize]
                        .get(..)
                        .map(str::to_string);
                }
            }
            Ok(Event::Empty(e))
                if !found_opt && e.name().local_name().as_ref().as_bytes() == b"Options" =>
            {
                return xml[start + before..start + reader.buffer_position() as usize]
                    .get(..)
                    .map(str::to_string);
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// Parse the `<Range>` value out of an `<Options>` block XML string.
///
/// Returns `None` when no `<Range>` child is present or its text content
/// cannot be parsed.
fn parse_options_range(options_xml: &str) -> Option<String> {
    extract_first_tag_text(options_xml, b"Range")
}

/// Parse the `<MaxItems>` value out of an `<Options>` block XML string.
///
/// Returns `None` when no `<MaxItems>` child is present or its text content
/// is not a valid non-negative integer.
fn parse_options_max_items(options_xml: &str) -> Option<usize> {
    extract_first_tag_text(options_xml, b"MaxItems").and_then(|v| v.trim().parse::<usize>().ok())
}

/// Parse search request XML into a `SearchRequest`, extracting `<Options>`
/// (specifically `<Range>` and `<MaxItems>`) from within the `<Store>` element
/// per [MS-ASCMD] §2.2.3.125.5 Options (Search).
///
/// The client-supplied `<Range>` is validated before it reaches the Search
/// handlers: `range_end` is capped below `usize::MAX` so that `range_end + 1`
/// (GAL lookup bound) and `range_end - range_start + 1` (window length) can
/// never overflow, and `range_start` is clamped to `range_end` so a malformed
/// "n-m" with `n > m` degrades to a zero-width window rather than an
/// underflow.
fn parse_search_request(xml: &str) -> SearchRequest {
    // [MS-ASCMD] §2.2.3.143.3: the default Range for a Mailbox Store is
    // "0-99" (100 results); GAL defaults to the same 0-99 window.
    let options_xml = extract_store_options(xml).unwrap_or_default();
    let range = parse_options_range(&options_xml).unwrap_or_else(|| "0-99".to_string());
    let max_items = parse_options_max_items(&options_xml);
    let (range_start, range_end) = range
        .split_once('-')
        .and_then(|(s, e)| {
            Some((
                s.trim().parse::<usize>().ok()?,
                e.trim().parse::<usize>().ok()?,
            ))
        })
        .unwrap_or((0, 99));
    let range_end = range_end.min(usize::MAX - 1);
    let range_start = range_start.min(range_end);
    let fields = RequestFields::parse(xml);
    SearchRequest {
        store_name: fields
            .first(b"Name")
            .unwrap_or_else(|| "Mailbox".to_string()),
        query_text: fields.first(b"Query").map(|v| v.trim().to_string()),
        range_start,
        range_end,
        max_items,
    }
}

/// Build the list of active email addresses for the given user.
///
/// Always uses `mail_domain` as the email domain, extracting only the local
/// part from `username`. This ensures the primary SMTP address matches
/// GATEWAY_MAIL_DOMAIN regardless of the domain the client supplied during
/// authentication (e.g. `contact@exchange.com` → `contact@example.com`).
fn active_user_emails(username: &str, mail_domain: &str) -> Vec<String> {
    crate::util::user_primary_email(username, mail_domain)
        .map(|e| vec![e])
        .unwrap_or_default()
}

type DeviceInfo = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn make_request_id() -> String {
    Uuid::new_v4().to_string()
}

fn parse_device_information(xml: &str) -> DeviceInfo {
    let fields = RequestFields::parse(xml);
    (
        fields.first(b"FriendlyName"),
        fields.first(b"Model"),
        fields.first(b"OS"),
        fields.first(b"PhoneNumber"),
        fields.first(b"IMEI"),
        fields.first(b"UserAgent"),
    )
}

fn parse_request(query: &HashMap<String, String>, xml: &str, headers: &HeaderMap) -> EasRequest {
    // ONE index for every field this function reads: the per-tag helper
    // restarted at the top of the document for each one, so an absent field
    // (SyncKey on a SendMail, say) tokenised the whole body — including a
    // 40 MiB `MIMEData` — once per lookup.
    let fields = RequestFields::parse(xml);
    // MS-ASCMD §2.2.3.199: the server interprets the value 0 (zero) and
    // values above 512 as 512. This path only feeds the legacy
    // single-collection fallback, where the request's WindowSize is the
    // collection's own window.
    let window_size = fields
        .first(b"WindowSize")
        .and_then(|v| v.parse::<usize>().ok())
        .map(|v| if v == 0 || v > 512 { 512 } else { v });
    let get_changes = fields
        .first(b"GetChanges")
        .map(|v| v.trim() != "0")
        .unwrap_or(true);
    let filter_type = fields
        .first(b"FilterType")
        .and_then(|v| v.parse::<u8>().ok());

    let policy_key = headers
        .get("X-MS-PolicyKey")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| fields.first(b"PolicyKey"));

    EasRequest {
        command: extract_root_command(xml)
            .or_else(|| command_from_query(query))
            .unwrap_or_default(),
        sync_key: fields.first(b"SyncKey"),
        class: fields.first(b"Class"),
        collection_id: fields.first(b"CollectionId"),
        device_id: value_from_query(query, "DeviceId"),
        policy_key,
        window_size,
        get_changes,
        filter_type,
        // `CF-RAY` is emitted exclusively by Cloudflare's edge, so its
        // presence identifies requests subject to the 125s Proxy Read Timeout if left
        // unanswered (cloudflared tunnels traverse the same edge).
        via_cloudflare: headers.contains_key("CF-RAY"),
    }
}

pub(crate) fn scoped_collection_id(visible_collection_id: &str, device_id: &str) -> String {
    format!("{visible_collection_id}::{device_id}")
}

fn inject_common_headers(resp: &mut Response, request_id: &str) {
    let h = resp.headers_mut();
    h.insert("MS-Server-ActiveSync", HeaderValue::from_static("16.1"));
    h.insert("X-MS-ProtocolVersion", HeaderValue::from_static("16.1"));
    h.insert(
        "Cache-Control",
        HeaderValue::from_static("private, no-store"),
    );
    h.insert("Pragma", HeaderValue::from_static("no-cache"));
    h.insert(
        "Strict-Transport-Security",
        HeaderValue::from_static("max-age=63072000; includeSubDomains"),
    );
    h.insert(
        "X-Request-Id",
        HeaderValue::from_str(request_id).unwrap_or_else(|e| {
            tracing::warn!("Invalid X-Request-Id value '{}': {}", request_id, e);
            HeaderValue::from_static("unknown")
        }),
    );
}

/// Pre-validated Bearer challenge header value. Uses `from_static` to avoid
/// per-request heap allocation and string parsing — the value is a compile-time
/// constant that must never change.
///
/// Per MS-XOAUTH §4.1 and the Outlook for iOS/Android hybrid modern auth
/// documentation, on-premises Exchange Server returns a Bearer challenge with
/// three parameters:
///
/// - `client_id`: The well-known Exchange ActiveSync application ID in
///   Microsoft Entra ID (`00000002-0000-0ff1-ce00-000000000000`).
/// - `trusted_issuers`: The well-known Microsoft STS issuer GUID with wildcard
///   tenant (`00000001-0001-0000-c000-000000000000@*`), meaning "trust all
///   Microsoft Entra ID tenants".
/// - `authorization_uri`: The common Microsoft Entra ID OAuth 2.0
///   authorization endpoint (`https://login.microsoftonline.com/common/oauth2/authorize`).
///
/// Microsoft's AutoDetect cloud service requires the `authorization_uri`
/// parameter to recognise the endpoint as a valid ActiveSync server. Without
/// it, AutoDetect reports "missing authorization URL" and falls back to IMAP,
/// making the calendar unusable in Outlook for iOS/Android.
///
/// The gateway only supports Basic authentication. The Bearer header is
/// included solely for AutoDetect discovery compatibility. When a client
/// attempts Bearer auth, `parse_basic_auth()` rejects it and the client
/// falls back to Basic.
const BEARER_WWW_AUTHENTICATE: HeaderValue = HeaderValue::from_static(concat!(
    "Bearer ",
    "client_id=\"",
    "00000002-0000-0ff1-ce00-000000000000",
    "\", ",
    "trusted_issuers=\"",
    "00000001-0001-0000-c000-000000000000@*",
    "\", ",
    "authorization_uri=\"",
    "https://login.microsoftonline.com/common/oauth2/authorize",
    "\""
));

/// The well-known Exchange ActiveSync application ID embedded in
/// [`BEARER_WWW_AUTHENTICATE`]. Exposed for test assertions only.
#[cfg(test)]
const EXCHANGE_ACTIVESYNC_CLIENT_ID: &str = "00000002-0000-0ff1-ce00-000000000000";

/// The well-known Microsoft STS issuer embedded in
/// [`BEARER_WWW_AUTHENTICATE`]. Exposed for test assertions only.
#[cfg(test)]
const TRUSTED_ISSUERS: &str = "00000001-0001-0000-c000-000000000000@*";

/// The Microsoft Entra ID OAuth 2.0 authorization endpoint embedded in
/// [`BEARER_WWW_AUTHENTICATE`]. Exposed for test assertions only.
#[cfg(test)]
const AUTHORIZATION_URI: &str = "https://login.microsoftonline.com/common/oauth2/authorize";

fn unauth_response(request_id: &str) -> Response {
    // Return both Bearer and Basic WWW-Authenticate headers.
    //
    // Microsoft's AutoDetect cloud service (prod-autodetect.outlookmobile.com)
    // probes the ActiveSync endpoint with an empty Bearer challenge to determine
    // whether the server is compatible with Outlook mobile. The Bearer header
    // MUST include `authorization_uri` — without it, AutoDetect reports
    // "missing authorization URL" and falls back to IMAP, making the calendar
    // unusable in Outlook for iOS/Android.
    //
    // Per MS-XOAUTH §4.1, on-premises Exchange Server returns:
    //   WWW-Authenticate: Bearer client_id="00000002-0000-0ff1-ce00-000000000000",
    //     trusted_issuers="00000001-0001-0000-c000-000000000000@*",
    //     authorization_uri="https://login.microsoftonline.com/common/oauth2/authorize"
    //   WWW-Authenticate: Basic realm="..."
    //
    // The gateway only supports Basic authentication. The Bearer header is
    // included solely for AutoDetect discovery compatibility. When a client
    // actually attempts Bearer auth, parse_basic_auth() rejects it and this
    // 401 is returned again; the client then falls back to Basic.
    let mut r = (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE.as_str(),
            "Basic realm=\"Microsoft-Server-ActiveSync\"",
        )],
        "Unauthorized",
    )
        .into_response();
    r.headers_mut()
        .append(header::WWW_AUTHENTICATE, BEARER_WWW_AUTHENTICATE.clone());
    inject_common_headers(&mut r, request_id);
    r
}

fn options_response(request_id: &str) -> Response {
    let mut r = (
        StatusCode::OK,
        [
            ("Allow", "OPTIONS,POST"),
            (
                "MS-ASProtocolVersions",
                "12.0,12.1,14.0,14.1,16.0,16.1",
            ),
            (
                "MS-ASProtocolCommands",
                "Sync,FolderSync,Provision,MeetingResponse,MoveItems,Settings,Ping,ItemOperations,Search,ResolveRecipients,GetItemEstimate,ValidateCert,SendMail,SmartReply,SmartForward,FolderCreate,FolderDelete,FolderUpdate,GetHierarchy,GetAttachment,Find",
            ),
        ],
        "",
    )
        .into_response();
    inject_common_headers(&mut r, request_id);
    r
}

fn bad_request_response(request_id: &str, msg: &str) -> Response {
    let mut r = (
        StatusCode::BAD_REQUEST,
        [(
            header::CONTENT_TYPE.as_str(),
            "application/xml; charset=utf-8",
        )],
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="AirSync:">4</Status><!-- {} -->"#,
            msg
        ),
    )
        .into_response();
    inject_common_headers(&mut r, request_id);
    r
}

/// 503 Service Unavailable for a temporarily unreachable authentication
/// backend (AUDIT.md §17).
///
/// Per [MS-ASHTTP] §3.1.5.2.3 a 503 tells the client to back off and retry,
/// and is emphatically not the 401 that makes Outlook prompt for a password.
/// A `Retry-After` header is included so the client's backoff is bounded.
///
/// The `Status` value 111 ("ServerErrorRetry") is only supported by EAS 14.0
/// and later ([MS-ASCMD] §2.2.3.177.8); for 2.5/12.0/12.1 the protocol
/// specifies the bare HTTP 503 with no status element. The gateway advertises
/// 12.0/12.1 in its `OPTIONS` response, so the element is emitted only for 14.0+
/// and omitted otherwise — the 503 itself is the retry signal for older
/// clients. With no protocol version supplied (unusual, but possible) we fall
/// back to the widest-compatibility form: the bare 503.
fn service_unavailable_response(
    request_id: &str,
    retry_after_secs: u64,
    protocol_version: Option<&str>,
) -> Response {
    let status_element = if protocol_version.is_some_and(eas_supports_server_error_retry) {
        r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="AirSync:">111</Status>"#
    } else {
        ""
    };
    let mut r = (
        StatusCode::SERVICE_UNAVAILABLE,
        [(
            header::CONTENT_TYPE.as_str(),
            "application/xml; charset=utf-8",
        )],
        status_element.to_string(),
    )
        .into_response();
    r.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from_str(&retry_after_secs.to_string())
            .unwrap_or_else(|_| HeaderValue::from_static("10")),
    );
    inject_common_headers(&mut r, request_id);
    r
}

/// Whether an EAS protocol version supports the `Status` value 111
/// ("ServerErrorRetry").
///
/// [MS-ASCMD] §2.2.3.177.8 marks 111 as "Supported by: 14.0, 14.1, 16.0, 16.1"
/// and specifies that for 2.5, 12.0, and 12.1 an HTTP 503 is returned *instead
/// of* the status value. Parsed as a major/minor tuple so 12.1 and 16.0 can
/// never be confused by a string comparison.
fn eas_supports_server_error_retry(version: &str) -> bool {
    let mut parts = version.trim().split('.');
    let major: u32 = match parts.next().and_then(|s| s.parse().ok()) {
        Some(m) => m,
        None => return false,
    };
    let minor: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or_default();
    (major, minor) >= (14, 0)
}

fn xml_or_wbxml_response(wbxml: &Wbxml, as_wbxml: bool, xml: &str, request_id: &str) -> Response {
    let mut r = if as_wbxml {
        match wbxml.encode(xml) {
            Ok(b) => (
                StatusCode::OK,
                [(
                    header::CONTENT_TYPE.as_str(),
                    "application/vnd.ms-sync.wbxml",
                )],
                b,
            )
                .into_response(),
            Err(e) => {
                // Log detailed error to diagnose 500s
                let preview = if xml.len() > 500 { &xml[..500] } else { xml };
                tracing::error!(
                    request_id = %request_id,
                    error = %e,
                    xml_len = xml.len(),
                    preview = %preview,
                    "WBXML encode failed"
                );
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [(header::CONTENT_TYPE.as_str(), "text/plain; charset=utf-8")],
                    format!("WBXML Encode Err: {}", e).into_bytes(),
                )
                    .into_response()
            }
        }
    } else {
        (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE.as_str(),
                "application/xml; charset=utf-8",
            )],
            xml.to_string().into_bytes(),
        )
            .into_response()
    };
    inject_common_headers(&mut r, request_id);
    r
}

fn unsupported_command_response(
    cmd: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="AirSync:">5</Status><!-- Unsupported command: {} -->"#,
        cmd
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &body, request_id)
}

fn success_status_response(
    wbxml: &Wbxml,
    as_wbxml: bool,
    root: &str,
    ns: &str,
    status: &str,
    extra_inner: &str,
    request_id: &str,
) -> Response {
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><{root} xmlns="{ns}"><Status>{status}</Status>{extra_inner}</{root}>"#,
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id)
}

/// Answer whether the supplied PolicyKey satisfies the optional enforcement
/// gate ([MS-ASPROV] §4.1.1). Returns `true` (allow) when enforcement is
/// disabled, when the command is `Provision`/`OPTIONS` (the client must be
/// able to bootstrap and re-provision), or when the key matches the stored one.
async fn policy_key_accepted(
    state: &Arc<AppState>,
    owner: &str,
    device_id: &str,
    command: &str,
    supplied_key: Option<&str>,
) -> bool {
    if !state.cfg.eas_require_policy_key || matches!(command, "Provision" | "OPTIONS") {
        return true;
    }
    let supplied = supplied_key.unwrap_or("0");
    match state.storage.get_provision_policy(owner, device_id).await {
        Ok(Some((stored, _))) => stored.as_bytes().ct_eq(supplied.as_bytes()).into(),
        _ => false,
    }
}

fn eas_provision_doc_xml() -> &'static str {
    // [MS-ASPROV] §2.2.2.1.1: the Data element of a Provision response
    // carries an EASProvisionDoc in the Provision namespace. The declaration
    // URI must be the exact-case "Provision:" so the WBXML encoder maps the
    // doc's unqualified children to code page 14 ([MS-ASWBXML]) directly
    // instead of relying on the ambient default-namespace fallback.
    r#"<EASProvisionDoc xmlns="Provision:">
<DevicePasswordEnabled>0</DevicePasswordEnabled>
<AlphanumericDevicePasswordRequired>0</AlphanumericDevicePasswordRequired>
<PasswordRecoveryEnabled>0</PasswordRecoveryEnabled>
<RequireStorageCardEncryption>0</RequireStorageCardEncryption>
<AttachmentsEnabled>1</AttachmentsEnabled>
<MinDevicePasswordLength/>
<MaxInactivityTimeDeviceLock>9999</MaxInactivityTimeDeviceLock>
<MaxDevicePasswordFailedAttempts>8</MaxDevicePasswordFailedAttempts>
<MaxAttachmentSize/>
<AllowSimpleDevicePassword>1</AllowSimpleDevicePassword>
<DevicePasswordExpiration/>
<DevicePasswordHistory>0</DevicePasswordHistory>
<AllowStorageCard>1</AllowStorageCard>
<AllowCamera>1</AllowCamera>
<RequireDeviceEncryption>0</RequireDeviceEncryption>
<AllowUnsignedApplications>1</AllowUnsignedApplications>
<AllowUnsignedInstallationPackages>1</AllowUnsignedInstallationPackages>
<MinDevicePasswordComplexCharacters>1</MinDevicePasswordComplexCharacters>
<AllowWiFi>1</AllowWiFi>
<AllowTextMessaging>1</AllowTextMessaging>
<AllowPOPIMAPEmail>1</AllowPOPIMAPEmail>
<AllowBluetooth>2</AllowBluetooth>
<AllowIrDA>1</AllowIrDA>
<RequireManualSyncWhenRoaming>0</RequireManualSyncWhenRoaming>
<AllowDesktopSync>1</AllowDesktopSync>
<MaxCalendarAgeFilter>0</MaxCalendarAgeFilter>
<AllowHTMLEmail>1</AllowHTMLEmail>
<MaxEmailAgeFilter>0</MaxEmailAgeFilter>
<MaxEmailBodyTruncationSize>-1</MaxEmailBodyTruncationSize>
<MaxEmailHTMLBodyTruncationSize>-1</MaxEmailHTMLBodyTruncationSize>
<RequireSignedSMIMEMessages>0</RequireSignedSMIMEMessages>
<RequireEncryptedSMIMEMessages>0</RequireEncryptedSMIMEMessages>
<RequireSignedSMIMEAlgorithm>0</RequireSignedSMIMEAlgorithm>
<RequireEncryptionSMIMEAlgorithm>0</RequireEncryptionSMIMEAlgorithm>
<AllowSMIMEEncryptionAlgorithmNegotiation>2</AllowSMIMEEncryptionAlgorithmNegotiation>
<AllowSMIMESoftCerts>1</AllowSMIMESoftCerts>
<AllowBrowser>1</AllowBrowser>
<AllowConsumerEmail>1</AllowConsumerEmail>
<AllowRemoteDesktop>1</AllowRemoteDesktop>
<AllowInternetSharing>1</AllowInternetSharing>
</EASProvisionDoc>"#
}

async fn handle_provision(
    state: &Arc<AppState>,
    owner: &str,
    req: &EasRequest,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let device_id = req
        .device_id
        .clone()
        .unwrap_or_else(|| "unknown-device".to_string());
    let incoming_key = req.policy_key.clone().unwrap_or_else(|| "0".to_string());
    let (friendly_name, model, os, phone_number, imei, user_agent) = parse_device_information(xml);
    if [
        friendly_name.as_ref(),
        model.as_ref(),
        os.as_ref(),
        phone_number.as_ref(),
        imei.as_ref(),
        user_agent.as_ref(),
    ]
    .iter()
    .any(|v| v.is_some())
    {
        let _ = state
            .storage
            .upsert_device_info(&crate::storage::DeviceInfoParams {
                owner,
                device_id: &device_id,
                friendly_name: friendly_name.as_deref().unwrap_or(""),
                model: model.as_deref().unwrap_or(""),
                os: os.as_deref().unwrap_or(""),
                phone_number: phone_number.as_deref().unwrap_or(""),
                imei: imei.as_deref().unwrap_or(""),
                user_agent: user_agent.as_deref().unwrap_or(""),
            })
            .await;
    }
    if incoming_key.as_bytes().ct_eq(b"0").into() {
        let server_policy_key = Uuid::new_v4().simple().to_string();
        let _ = state
            .storage
            .set_provision_policy(owner, &device_id, &server_policy_key, "pending")
            .await;
        let response = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Provision xmlns="Provision:" xmlns:Settings="Settings:">
  <Settings:DeviceInformation>
    <Settings:Status>1</Settings:Status>
  </Settings:DeviceInformation>
  <Status>1</Status>
  <Policies>
    <Policy>
      <PolicyType>MS-EAS-Provisioning-WBXML</PolicyType>
      <Status>1</Status>
      <PolicyKey>{policy_key}</PolicyKey>
      <Data>
        {doc}
      </Data>
    </Policy>
  </Policies>
</Provision>"#,
            policy_key = server_policy_key,
            doc = eas_provision_doc_xml()
        );
        return xml_or_wbxml_response(wbxml, as_wbxml, &response, request_id);
    }
    let valid = match state.storage.get_provision_policy(owner, &device_id).await {
        Ok(Some((stored, _))) => stored.as_bytes().ct_eq(incoming_key.as_bytes()).into(),
        _ => false,
    };
    if valid {
        let _ = state
            .storage
            .set_provision_policy(owner, &device_id, &incoming_key, "acknowledged")
            .await;
        let response = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Provision xmlns="Provision:">
  <Status>1</Status>
  <Policies>
    <Policy>
      <PolicyType>MS-EAS-Provisioning-WBXML</PolicyType>
      <Status>1</Status>
      <PolicyKey>{}</PolicyKey>
    </Policy>
  </Policies>
</Provision>"#,
            incoming_key
        );
        return xml_or_wbxml_response(wbxml, as_wbxml, &response, request_id);
    }
    success_status_response(
        wbxml,
        as_wbxml,
        "Provision",
        "Provision:",
        "2",
        "",
        request_id,
    )
}

async fn handle_folder_sync(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    req: &EasRequest,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let collection_id = scoped_collection_id(
        "folderhierarchy",
        req.device_id.as_deref().unwrap_or("unknown-device"),
    );
    let incoming = req.sync_key.as_deref().unwrap_or("0");
    let stored = match state.storage.get_sync_key(owner, &collection_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "FolderSync: failed to read stored sync key");
            return folder_sync_error_response(wbxml, as_wbxml, request_id);
        }
    };
    // The client's watermark, if any (a `seq:<id>` token stored by a prior
    // FolderSync). Used both for key validation and for the staleness check.
    let stored_since = stored
        .as_ref()
        .and_then(|(_, token)| token.as_deref())
        .and_then(|t| t.strip_prefix("seq:"))
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    if incoming != "0" {
        match stored.as_ref() {
            Some((expected, _)) if expected.as_bytes().ct_eq(incoming.as_bytes()).into() => {}
            _ => {
                let xml = r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><Status>9</Status><SyncKey>0</SyncKey></FolderSync>"#;
                return xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id);
            }
        }
    }
    // Replay any deferred folder-map prune (a `pending_folder_prune` row whose
    // backend destroy already succeeded but whose mirror failed) BEFORE the head
    // capture, so the `folder-delete` it journals is inside this window and is
    // delivered by this very FolderSync; a retry can no longer re-derive the id
    // from the live backend. Each intent is reconciled against the LIVE mailbox
    // set first, so an intent for a folder whose destroy is still in flight (or
    // was refused) is NOT pruned — pruning it would drop a live folder's mapping.
    // Non-fatal: a failure leaves the pending row for the next read, and the
    // primary FolderSync work is never blocked by a replay.
    crate::eas_folders::reconcile_deferred_folder_prunes(state, owner, password).await;
    // Read the journal head, the folder journal rows for (stored_since, head],
    // and the complete folder map within ONE SQLite read transaction, so the
    // rendered hierarchy reflects a single consistent snapshot: a mutation
    // journaled between the head read and the folder-map read is not folded into
    // this response's watermark, and the initial folder list does not reflect a
    // change newer than the captured journal head.
    let snapshot = match state
        .storage
        .snapshot_folder_sync_data(owner, stored_since)
        .await
    {
        Ok(data) => data,
        Err(e) => {
            tracing::warn!(error = %e, "FolderSync: failed to read folder sync snapshot");
            return folder_sync_error_response(wbxml, as_wbxml, request_id);
        }
    };
    // §16: a watermark below the pruned journal floor can no longer reconstruct
    // its delta, so the client is forced to re-prime. The floor comes from the
    // SAME transaction as the rows above, so pruning cannot advance between the
    // decision and the snapshot (and a floor-read failure surfaces as the
    // snapshot error — a retryable server error — instead of a Status 9 that
    // would silently drop the window the client asked for).
    if incoming != "0" && stored_since < snapshot.pruned_through {
        tracing::info!(
            user = %owner,
            since = stored_since,
            floor = snapshot.pruned_through,
            "FolderSync watermark below the pruned journal floor; forcing re-prime"
        );
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><Status>9</Status><SyncKey>0</SyncKey></FolderSync>"#;
        return xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id);
    }
    let (render_until, journal_rows, folder_rows) =
        (snapshot.head, snapshot.journal, snapshot.folders);
    let new_sync_key = Uuid::new_v4().simple().to_string();
    let changes = if incoming == "0" {
        // Per MS-ASCMD §2.2.3.186.3 (FolderSync Type), the default-folder Type
        // values are: 2=Inbox, 3=Drafts, 4=Deleted Items, 5=Sent Items,
        // 6=Outbox, 7=Tasks, 8=Calendar, 9=Contacts, 10=Notes, 12=User mail.
        //
        // Only include email folders when email is actually available, otherwise
        // clients will attempt to sync them and hit errors. Contacts are gated on
        // CardDAV availability for the same reason. Calendar, Tasks and Notes are
        // always present (Calendar via JMAP/CalDAV, Tasks/Notes gateway-local).
        let can_read_email = state.can_read_email();
        let can_read_contacts = state.can_read_contacts();

        let email_folders = if can_read_email {
            crate::email::eas_email_folders_xml()
        } else {
            String::new()
        };
        let contacts_folder = if can_read_contacts {
            r#"<Add><ServerId>8</ServerId><ParentId>0</ParentId><DisplayName>Contacts</DisplayName><Type>9</Type></Add>"#
        } else {
            ""
        };

        // User-created folders persisted by FolderCreate ([MS-ASCMD] §2.2.1.3),
        // rendered from the folder map captured in the same snapshot.
        let user_folders = render_user_folders_add(&folder_rows);
        let user_count = user_folders.matches("<Add>").count();

        // Calendar(1) + Tasks(1) + Notes(1) [+ Contacts(1)] [+ 6 email folders]
        // [+ user-created folders].
        let count =
            3 + usize::from(can_read_contacts) + if can_read_email { 6 } else { 0 } + user_count;
        format!(
            r#"<Changes><Count>{count}</Count>
<Add><ServerId>1</ServerId><ParentId>0</ParentId><DisplayName>Calendar</DisplayName><Type>8</Type></Add>
<Add><ServerId>7</ServerId><ParentId>0</ParentId><DisplayName>Tasks</DisplayName><Type>7</Type></Add>
<Add><ServerId>10</ServerId><ParentId>0</ParentId><DisplayName>Notes</DisplayName><Type>10</Type></Add>
{contacts_folder}
{email_folders}
{user_folders}
</Changes>"#
        )
    } else {
        // Incremental FolderSync: report the folder-hierarchy changes journaled
        // since the client's stored watermark, so a client that already primed
        // the hierarchy is told about FolderCreate/Update/Delete mutations
        // ([MS-ASCMD] §2.2.3.25).
        match render_folder_hierarchy_changes(
            state,
            owner,
            stored_since,
            render_until,
            Some(journal_rows),
            Some(folder_rows),
        )
        .await
        {
            Ok(changes) => changes,
            Err(e) => {
                tracing::warn!(error = %e, "FolderSync: failed to render folder-hierarchy changes");
                return folder_sync_error_response(wbxml, as_wbxml, request_id);
            }
        }
    };
    // The watermark is exactly the head captured BEFORE rendering, so the
    // acknowledged sequence never includes a row the response did not carry. A
    // PRIME cites the greater of the head and the prune floor: a fully pruned
    // journal reports head 0 while the floor has moved on, so a token of 0
    // would be stale on the very next delta and the client would re-prime
    // forever.
    let latest_seq = render_until.max(snapshot.pruned_through);
    // Persist the new SyncKey + `seq:` token AND the journal watermark (which
    // Ping / GetItemEstimate read from `journal_seq`) in ONE transaction,
    // CONDITIONAL on the incoming key. Learnings:
    //  - acknowledging a key the gateway never wrote makes every follow-up
    //    request fail as an invalid SyncKey, so a write failure is a server
    //    error, not Status 1;
    //  - the key comparison must be atomic with the write: two concurrent
    //    FolderSync requests for this device-collection would otherwise both
    //    pass the in-memory check and the later write would overwrite the pin
    //    the first one issued.
    match state
        .storage
        .commit_folder_sync(owner, &collection_id, incoming, &new_sync_key, latest_seq)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                user = %owner,
                collection_id,
                "FolderSync: stored SyncKey changed during the request; asking the client to re-prime"
            );
            let xml = r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><Status>9</Status><SyncKey>0</SyncKey></FolderSync>"#;
            return xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id);
        }
        Err(e) => {
            tracing::warn!(error = %e, "FolderSync: failed to persist new sync key");
            return folder_sync_error_response(wbxml, as_wbxml, request_id);
        }
    }
    let resp_xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><Status>1</Status><SyncKey>{}</SyncKey>{}</FolderSync>"#,
        new_sync_key, changes
    );
    let mut r = xml_or_wbxml_response(wbxml, as_wbxml, &resp_xml, request_id);
    if incoming == "0" {
        r.headers_mut()
            .insert("X-MS-RP", HeaderValue::from_static("1"));
    }
    r
}

/// FolderSync error response ([MS-ASCMD] §2.2.3.25, Status 6 = server error).
/// Sent when the hierarchy could not be read, so the client retries instead of
/// accepting an empty change set that silently skips mutations.
fn folder_sync_error_response(wbxml: &Wbxml, as_wbxml: bool, request_id: &str) -> Response {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><Status>6</Status></FolderSync>"#;
    xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id)
}

/// Render the `<Add>` entries for every user-created folder in the captured
/// snapshot. Pure: it renders exactly the rows the caller read, so the
/// hierarchy and the entries describe the same instant.
fn render_user_folders_add(folders: &[crate::storage::FolderRow]) -> String {
    let mut xml = String::new();
    for row in folders {
        let (server_id, parent_id, display_name, folder_type) =
            crate::eas_folders::folder_wire_tuple(row);
        let _ = write!(
            xml,
            "<Add><ServerId>{}</ServerId><ParentId>{}</ParentId><DisplayName>{}</DisplayName><Type>{}</Type></Add>",
            xml_escape(&server_id),
            xml_escape(&parent_id),
            xml_escape(&display_name),
            folder_type,
        );
    }
    xml
}

/// Render the incremental FolderSync `<Changes>` for folder-hierarchy journal
/// rows with `since < id <= until`. A delete wins over a prior add/update for
/// the same ServerId (latest op in journal order), and each ServerId is emitted
/// once. `until` is the head captured before rendering (see the caller), so the
/// window never includes a row the caller has not acknowledged.
///
/// Fail-closed: a journal or folder-map read error is propagated rather than
/// collapsed to an empty delta, so the caller answers an error instead of
/// acknowledging an empty change set and advancing the SyncKey past changes it
/// never delivered.
async fn render_folder_hierarchy_changes(
    state: &Arc<AppState>,
    owner: &str,
    since: i64,
    until: i64,
    journal_rows: Option<Vec<crate::storage::JournalRow>>,
    folder_rows: Option<Vec<crate::storage::FolderRow>>,
) -> crate::error::Result<String> {
    let rows = match journal_rows {
        Some(rows) => rows,
        None => {
            state
                .storage
                .list_folder_journal_since(owner, since, until)
                .await?
        }
    };
    if rows.is_empty() {
        return Ok(r#"<Changes><Count>0</Count></Changes>"#.to_string());
    }
    // Collapse each ServerId's journal entries relative to the client's
    // starting state. The latest op alone is NOT enough: if a folder was added
    // and then renamed before this device synced, the retained op is
    // `folder-update` — but a device that never received the add would be told
    // `Update` for a folder it has never seen. So an `Add` anywhere in the
    // window pins the folder as `Add` (the client lacks it), while a
    // `Delete` as the latest op wins outright. Track both in first-seen order.
    let mut order: Vec<String> = Vec::new();
    let mut latest: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut saw_add: std::collections::HashSet<String> = std::collections::HashSet::new();
    for row in &rows {
        if !latest.contains_key(&row.server_id) {
            order.push(row.server_id.clone());
        }
        if row.op == "folder-add" {
            saw_add.insert(row.server_id.clone());
        }
        latest.insert(row.server_id.clone(), row.op.clone());
    }
    let folders = match folder_rows {
        Some(rows) => rows,
        None => state.storage.list_folders(owner).await?,
    };
    let by_id: std::collections::HashMap<&str, &crate::storage::FolderRow> =
        folders.iter().map(|f| (f.server_id.as_str(), f)).collect();

    // [MS-ASCMD] §2.2.3.25 fixes the child order of `Changes`: Count, then all
    // Update elements, then Delete, then Add. A schema-driven client parser is
    // entitled to rely on it, so the per-folder decisions are bucketed and
    // emitted in that order (per-folder compaction is unchanged).
    let mut updates = String::new();
    let mut deletes = String::new();
    let mut adds = String::new();
    let mut count = 0usize;
    for server_id in &order {
        let op = latest.get(server_id).map(String::as_str).unwrap_or("");
        match op {
            "folder-delete" => {
                let _ = write!(
                    deletes,
                    "<Delete><ServerId>{}</ServerId></Delete>",
                    xml_escape(server_id)
                );
                count += 1;
            }
            "folder-add" | "folder-update" => {
                let Some(row) = by_id.get(server_id.as_str()) else {
                    // The folder vanished before this delta was built; report a
                    // delete rather than a stale add.
                    let _ = write!(
                        deletes,
                        "<Delete><ServerId>{}</ServerId></Delete>",
                        xml_escape(server_id)
                    );
                    count += 1;
                    continue;
                };
                // A folder added since the client's watermark must be an `Add`
                // even if it was later renamed (`saw_add`); only a folder the
                // client already had is an `Update`.
                let target = if saw_add.contains(server_id) {
                    &mut adds
                } else {
                    &mut updates
                };
                let tag = if saw_add.contains(server_id) {
                    "Add"
                } else {
                    "Update"
                };
                let _ = write!(
                    target,
                    "<{tag}><ServerId>{}</ServerId><ParentId>{}</ParentId><DisplayName>{}</DisplayName><Type>{}</Type></{tag}>",
                    xml_escape(&row.server_id),
                    xml_escape(&row.parent_id),
                    xml_escape(&row.display_name),
                    row.folder_type,
                );
                count += 1;
            }
            _ => {}
        }
    }
    Ok(format!(
        "<Changes><Count>{count}</Count>{updates}{deletes}{adds}</Changes>"
    ))
}

/// Everything a Ping invocation needs beyond the response encoder, grouped
/// to keep `handle_ping` readable as the surface grows.
struct PingInvocation<'a> {
    owner: &'a str,
    password: &'a SecretString,
    req: &'a EasRequest,
    xml: &'a str,
    request_id: &'a str,
}

/// Build the Ping `Status 2` response listing `folder_ids` as changed.
fn ping_changed_response(
    wbxml: &Wbxml,
    as_wbxml: bool,
    folder_ids: &[String],
    request_id: &str,
) -> Response {
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>2</Status><Folders>{}</Folders></Ping>"#,
        folder_ids
            .iter()
            .map(|id| format!("<Folder>{}</Folder>", xml_escape(id)))
            .collect::<Vec<_>>()
            .join("")
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id)
}

/// Response for a Ping superseded by a newer Ping on the same device: a clean
/// `Status 1` so the client releases the old request and continues on the new
/// one, instead of both requests racing on the same change set.
fn ping_superseded_response(wbxml: &Wbxml, as_wbxml: bool, request_id: &str) -> Response {
    let xml =
        r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>1</Status></Ping>"#;
    xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id)
}

/// Resolve the concrete JMAP mailbox id backing an EAS email CollectionId, for
/// the mailbox-scoped `Email/queryChanges` feed. A user-created folder's EAS
/// ServerId *is* the mailbox id; a system role (Inbox, Drafts, …) resolves
/// through its JMAP role.
///
/// Returns `Ok(Some(mailbox_id))` on successful resolution, `Ok(None)` when the
/// collection has no mailbox (Outbox) or is genuinely unknown (caller may fall
/// back to the raw EAS id and report Status 8), and `Err` on a backend/lookup
/// failure (caller must fail closed with a retryable server error, never a
/// silent empty result).
async fn resolve_email_mailbox_id(
    state: &Arc<AppState>,
    jmap: &Arc<JmapClient>,
    account_id: &str,
    owner: &str,
    password: &SecretString,
    collection_id: &str,
) -> anyhow::Result<Option<String>> {
    // A storage or backend failure must PROPAGATE: flattening it to `None`
    // would answer a retryable outage as "this collection has no mailbox"
    // (Status 8, a permanent client error) and the folder would stop syncing
    // until a manual re-prime.
    match state.storage.get_folder(owner, collection_id).await {
        Ok(Some(row)) if row.backend_kind == "jmap" => return Ok(Some(row.backend_id)),
        Ok(_) => {}
        Err(e) => {
            return Err(anyhow::anyhow!(
                "failed to resolve folder {collection_id} for email sync: {e}"
            ));
        }
    }
    let Some(role) = crate::email::eas_collection_id_to_mailbox_role(collection_id) else {
        return Ok(None);
    };
    let ids = jmap
        .get_mailbox_ids_for_role(account_id, role, owner, password)
        .await?;
    Ok(ids.into_iter().next())
}

/// Run one Ping's per-folder email probe under the SAME heartbeat and
/// supersession bounds as the Tasks/Notes backend probes: a slow
/// `Email/queryChanges` must never push the response past the heartbeat
/// deadline, and a newer Ping for the same device must be able to cancel the
/// in-flight work. `None` means the Ping was superseded (the caller answers the
/// superseded response immediately); a probe that ran out of budget reports no
/// change and the next tick (or the journal check) retries it.
#[allow(clippy::too_many_arguments)]
async fn probe_email_folder_changes_bounded(
    deadline: Instant,
    supersede_token: &CancellationToken,
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    device_id: &str,
    email_folder_ids: &[String],
    jmap_account: &Option<(Arc<JmapClient>, String)>,
    request_id: &str,
) -> Option<Vec<String>> {
    let budget = deadline.saturating_duration_since(Instant::now());
    let ctx = EmailProbeCtx {
        state,
        owner,
        password,
        device_id,
        request_id,
    };
    let outcome = tokio::select! {
        biased;
        _ = supersede_token.cancelled() => return None,
        r = tokio::time::timeout(
            budget,
            probe_email_folder_changes(&ctx, email_folder_ids, jmap_account, deadline),
        ) => r,
    };
    // A probe that ran out of budget returns whatever it CONFIRMED before the
    // deadline (see `probe_email_folder_changes`); only a superseded Ping
    // discards that evidence.
    Some(outcome.unwrap_or_default())
}

/// Per-folder mailbox-scoped `Email/queryChanges` probe: returns the pinged
/// email folders whose stored JMAP query state no longer matches the server's.
/// Run at Ping start (to catch changes that landed while no Ping was in
/// flight), on every owner-matching push event (to pinpoint exactly which
/// folders changed instead of over-reporting), and after a lagged broadcast (to
/// recover from dropped push events, since the monitor does not write to the
/// journal).
async fn probe_email_folder_changes(
    ctx: &EmailProbeCtx<'_>,
    email_folder_ids: &[String],
    jmap_account: &Option<(Arc<JmapClient>, String)>,
    deadline: Instant,
) -> Vec<String> {
    let Some((jmap, account_id)) = jmap_account.as_ref() else {
        return Vec::new();
    };
    let request_id = ctx.request_id;
    let mut changed = Vec::new();
    for folder_id in email_folder_ids {
        // Budget the folders INDIVIDUALLY. A single slow folder must not throw
        // away the folders already examined (their evidence is what lets this
        // Ping answer Status 2 now instead of sleeping until the next push
        // event), so the walk stops at the deadline and RETURNS what it
        // confirmed.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            tracing::debug!(
                request_id = %request_id,
                "EAS Ping email probe ran out of its heartbeat budget; answering with the folders confirmed so far"
            );
            break;
        }
        match tokio::time::timeout(
            remaining,
            probe_one_email_folder(ctx, jmap, account_id, folder_id),
        )
        .await
        {
            // Return on the FIRST confirmed change: the client re-syncs that
            // folder now, and the remaining folders are reported by the next
            // Ping (the lowest-latency answer for mail arrival).
            Ok(true) => {
                changed.push(folder_id.clone());
                return changed;
            }
            Ok(false) => {}
            Err(_) => {
                tracing::debug!(
                    request_id = %request_id,
                    folder_id = %folder_id,
                    "EAS Ping email probe hit its heartbeat budget; answering with the folders confirmed so far"
                );
                break;
            }
        }
    }
    changed
}

/// Request-scoped inputs for [`probe_one_email_folder`] (kept in a struct so
/// the per-folder probe stays under clippy's argument-count threshold).
struct EmailProbeCtx<'a> {
    state: &'a Arc<AppState>,
    owner: &'a str,
    password: &'a SecretString,
    device_id: &'a str,
    request_id: &'a str,
}

/// Probe ONE pinged email folder: `true` when its stored JMAP query state no
/// longer matches the server's (a membership change, an in-place flag edit, or a
/// state the backend can no longer calculate).
async fn probe_one_email_folder(
    ctx: &EmailProbeCtx<'_>,
    jmap: &Arc<JmapClient>,
    account_id: &str,
    folder_id: &str,
) -> bool {
    let EmailProbeCtx {
        state,
        owner,
        password,
        device_id,
        request_id,
    } = *ctx;
    let collection_id = scoped_collection_id(folder_id, device_id);
    let jmap_state = state
        .storage
        .get_sync_key(owner, &collection_id)
        .await
        .ok()
        .flatten()
        .and_then(|(_, token)| token)
        .filter(|t| !t.starts_with("seq:"));
    let Some(since) = jmap_state else {
        return false;
    };
    // Probe the SAME mailbox-scoped feed the delta uses; the account-wide
    // `Email/changes` would report every other folder's mail and wake this
    // folder spuriously.
    let mailbox_id =
        match resolve_email_mailbox_id(state, jmap, account_id, owner, password, folder_id).await {
            Ok(Some(m)) => m,
            Ok(None) => return false,
            Err(e) => {
                tracing::warn!(
                    request_id = %request_id,
                    error = %e,
                    "Failed to resolve source mailbox id; skipping Ping folder probe"
                );
                return false;
            }
        };
    match jmap
        .query_email_changes(account_id, &mailbox_id, &since, owner, password, Some(1))
        .await
    {
        Ok(changes) => {
            // `updated` (flag/read edits that don't change membership) must
            // wake the Ping folder just like membership changes; the
            // keyword-baseline scan surfaces them as `<t:Update>`/`<Change>`
            // ops, and the next delta won't emit them if this probe stays
            // silent until an unrelated membership event arrives.
            !changes.created.is_empty()
                || !changes.destroyed.is_empty()
                || !changes.updated.is_empty()
                || changes.new_state != since
        }
        Err(e) => {
            // A state the backend can no longer compute means the delta
            // will re-prime; wake the folder so the client Syncs now.
            // `Email/queryChanges` maps `tooManyChanges` (the probe requests
            // only ONE change, so any backlog overflows it) to the same
            // typed error, so a pending backlog also wakes the folder. Any
            // other error is transient and deferred to the push/journal
            // checks.
            if e.downcast_ref::<crate::jmap::CannotCalculateChanges>()
                .is_some()
            {
                true
            } else {
                tracing::debug!(
                    request_id = %request_id,
                    error = %e,
                    "EAS Ping Email/queryChanges probe failed; deferring to push/journal checks"
                );
                false
            }
        }
    }
}

/// Effective Ping hold time after the Cloudflare edge guard: an explicit
/// `GATEWAY_MAX_PING_HEARTBEAT` cap always wins; otherwise Cloudflare-proxied
/// requests (`CF-RAY` header) are clamped to
/// [`crate::config::DEFAULT_CLOUDFLARE_PING_CAP_SECS`]; direct requests keep
/// the negotiated heartbeat untouched.
fn effective_ping_heartbeat(
    requested: u64,
    configured_cap: Option<u64>,
    via_cloudflare: bool,
) -> u64 {
    match configured_cap {
        Some(cap) => requested.min(cap),
        None if via_cloudflare => requested.min(crate::config::DEFAULT_CLOUDFLARE_PING_CAP_SECS),
        None => requested,
    }
}

async fn handle_ping(
    state: &Arc<AppState>,
    inv: &PingInvocation<'_>,
    wbxml: &Wbxml,
    as_wbxml: bool,
) -> Response {
    let PingInvocation {
        owner,
        password,
        req,
        xml,
        request_id,
    } = *inv;
    const MIN_HEARTBEAT_SECS: u64 = 60;
    const MAX_HEARTBEAT_SECS: u64 = 3540;
    const MAX_PING_FOLDERS: usize = 200;
    let device_id = req.device_id.as_deref().unwrap_or("unknown-device");
    let cache_key = format!("{}:{}", owner, ping_device_key_part(device_id));

    let cached = ping_cache_lookup(&cache_key).await;

    let heartbeat = extract_first_tag_text(xml, b"HeartbeatInterval")
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| cached.as_ref().map(|e| e.heartbeat));
    let folders = {
        let parsed = parse_ping_folders(xml);
        if parsed.is_empty() {
            cached.map(|e| e.folders).unwrap_or_default()
        } else {
            parsed
        }
    };

    if heartbeat.is_none() || folders.is_empty() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>3</Status></Ping>"#;
        return xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id);
    }
    let heartbeat = heartbeat.unwrap_or(MIN_HEARTBEAT_SECS);
    if !(MIN_HEARTBEAT_SECS..=MAX_HEARTBEAT_SECS).contains(&heartbeat) {
        let corrected = heartbeat.clamp(MIN_HEARTBEAT_SECS, MAX_HEARTBEAT_SECS);
        let xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>5</Status><HeartbeatInterval>{}</HeartbeatInterval></Ping>"#,
            corrected
        );
        return xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id);
    }
    // ---- Cloudflare edge-termination guard (audit P0 #1) -----------------
    // Requests proxied through Cloudflare (every cloudflared tunnel request
    // traverses the CF edge and carries a `CF-RAY` header) are terminated
    // with HTTP 524 after 125s without a response. Any Ping heartbeat longer
    // than that silently breaks push: the client sees a 524, retry-loops,
    // and new mail arrives late. Clamp the *effective* hold time (never the
    // protocol-level heartbeat negotiation or the cached parameters) to
    // `config.max_ping_heartbeat_secs` when explicitly configured, otherwise
    // to `DEFAULT_CLOUDFLARE_PING_CAP_SECS` for Cloudflare-proxied requests
    // only. Answering Status 1 early is spec-legal — MS-ASCMD §2.2.3.79.7
    // allows the server to end a Ping at any time — so the client simply
    // re-issues Ping before the edge cuts the connection.
    let effective_heartbeat = effective_ping_heartbeat(
        heartbeat,
        state.cfg.max_ping_heartbeat_secs,
        req.via_cloudflare,
    );
    if effective_heartbeat != heartbeat {
        tracing::debug!(
            request_id = %request_id,
            device = %device_id,
            requested_heartbeat = heartbeat,
            effective_heartbeat,
            "clamping EAS Ping hold time below Cloudflare edge timeout"
        );
    }

    if folders.len() > MAX_PING_FOLDERS {
        let xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>6</Status><MaxFolders>{}</MaxFolders></Ping>"#,
            MAX_PING_FOLDERS
        );
        return xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id);
    }
    if folders.iter().any(|f| ping_folder_kind(f).is_none()) {
        // Status 7: one or more folders are not valid for Ping (unknown type).
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>7</Status></Ping>"#;
        return xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id);
    }

    ping_cache_store(
        owner,
        cache_key.clone(),
        PingCacheEntry {
            heartbeat,
            folders: folders.clone(),
            last_seen: Instant::now(),
        },
    )
    .await;

    // One outstanding Ping per device: a fresh Ping supersedes any older one
    // still sleeping on this device. Without this, two overlapping Pings both
    // wake on the same change and both answer Status 2 — the classic battery
    // drain storm. The superseded Ping answers Status 1 promptly; the client
    // immediately re-issues and lands on the surviving request.
    let ping_generation = PING_GENERATION.fetch_add(1, AtomicOrdering::Relaxed);
    let supersede_token = CancellationToken::new();
    if let Some((_, previous)) = PING_IN_FLIGHT.insert(
        cache_key.clone(),
        (ping_generation, supersede_token.clone()),
    ) {
        tracing::debug!(
            request_id = %request_id,
            device = %device_id,
            "superseding outstanding Ping for device"
        );
        previous.cancel();
    }
    // Generation-checked removal: a supersede race must never let this Ping's
    // guard delete the newer Ping's entry.
    let _in_flight_guard = PingInFlightGuard {
        key: cache_key.clone(),
        generation: ping_generation,
    };

    // The hold deadline starts HERE, before any backend work: the startup probe
    // and the account lookup below are network calls, and letting them run
    // outside the deadline would hold the response past the negotiated
    // heartbeat (Cloudflare then answers 524) and would keep a superseded Ping
    // alive while its replacement waits.
    let deadline = Instant::now() + StdDuration::from_secs(effective_heartbeat);

    // ---- Live push wiring (audit gap #13) ---------------------------------
    // Email change detection previously relied solely on the ≤15s
    // change-journal poll below, so new mail could lag a full tick after
    // arrival. With live JMAP EventSource push (RFC 8620 §7.3) the Ping wakes
    // the instant the mailbox state advances: register the mailbox in the
    // shared push monitor (deduplicated per mailbox, released when this Ping
    // ends via `PingMonitorGuard`) and probe the stored JMAP Email state once
    // up front so a change that landed while no Ping was in flight is also
    // caught (covers the gap between consecutive Pings).
    let email_folder_ids: Vec<String> = folders
        .iter()
        .filter(|f| matches!(ping_folder_kind(f), Some(PingFolderKind::Email)))
        .map(|f| f.id.clone())
        .collect();
    // Subscribe *before* registering the monitor so an event published in
    // between is never lost to this Ping.
    let mut notify_rx = if email_folder_ids.is_empty() {
        None
    } else {
        Some(state.subscription_manager.subscribe_raw())
    };
    let push_guard = if notify_rx.is_none() {
        None
    } else {
        state.jmap_client.as_ref().map(|jmap| {
            state.push_registry.ensure_email_monitor(
                jmap.clone(),
                owner.to_string(),
                password.clone(),
                state.subscription_manager.clone(),
            );
            PingMonitorGuard {
                registry: &state.push_registry,
                owner: owner.to_string(),
            }
        })
    };
    // Resolve the JMAP account once per Ping; reused by every probe below. The
    // startup probe runs under the SAME bound as the wait loop's probes
    // (remaining heartbeat + supersession): a slow backend must neither consume
    // the heartbeat before the loop starts nor block a replacement Ping. When
    // the budget is exhausted the loop below exits at the deadline and answers a
    // clean Status 1 (the client simply re-issues), and a fast probe still
    // reports a pending change immediately with Status 2.
    let (jmap_account, probe_changed) = tokio::select! {
        biased;
        _ = supersede_token.cancelled() => {
            return ping_superseded_response(wbxml, as_wbxml, request_id);
        }
        r = timeout(
            deadline.saturating_duration_since(Instant::now()),
            async {
                let jmap_account: Option<(Arc<JmapClient>, String)> = if push_guard.is_some() {
                    match state.jmap_client.as_ref() {
                        Some(jmap) => match jmap.get_account_id(owner, password).await {
                            Ok(id) if !id.is_empty() => Some((jmap.clone(), id)),
                            _ => None,
                        },
                        None => None,
                    }
                } else {
                    None
                };
                let changed = probe_email_folder_changes(
                    &EmailProbeCtx {
                        state,
                        owner,
                        password,
                        device_id,
                        request_id,
                    },
                    &email_folder_ids,
                    &jmap_account,
                    deadline,
                )
                .await;
                (jmap_account, changed)
            },
        ) => r,
    }
    // Budget exhausted (or the join was cancelled): no change found yet; the
    // wait loop below answers a clean Status 1 at the deadline.
    .unwrap_or_default();
    if !probe_changed.is_empty() {
        return ping_changed_response(wbxml, as_wbxml, &probe_changed, request_id);
    }

    // Per-folder journal baselines, used only by folders with no persisted
    // watermark at all (never synced: no `seq:` token and no `journal_seq`
    // column value). Captured once here — before the loop starts — so a
    // change landing after this point is still reported, while pre-existing
    // journal history is not replayed.
    let mut journal_baselines: HashMap<String, i64> = HashMap::new();
    for folder in &folders {
        if matches!(ping_folder_kind(folder), None | Some(PingFolderKind::Email)) {
            continue;
        }
        let collection_id = scoped_collection_id(&folder.id, device_id);
        let watermark = state
            .storage
            .journal_watermark(owner, &collection_id)
            .await
            .ok()
            .flatten();
        if watermark.is_none() {
            let head = state.storage.get_latest_change_seq().await.unwrap_or(0);
            journal_baselines.insert(folder.id.clone(), head);
        }
    }

    // §15: Tasks/Notes are Stalwart-backed (CalDAV VTODO/VJOURNAL), but the
    // reconcile that imports backend edits runs in Sync — so a Ping waiting
    // between Syncs would sleep through a Stalwart-side edit. Each tick probes
    // the backend's etag inventory (one getetag-only REPORT per collection)
    // and, when it no longer matches the mirror, runs the same reconcile the
    // Sync path uses; its journal writes then flow into the per-folder
    // journal check in the SAME pass, so the Ping answers Status 2 within one
    // tick of the backend change. A probe or reconcile failure disables the
    // probe for its OWN class only (backend down, or the user never synced
    // Tasks so that collection 404s) — journal detection keeps working, and an
    // unavailable Tasks collection never masks a populated Notes collection —
    // so a dead backend is never re-hit every 15 seconds.
    let ping_tasks = folders
        .iter()
        .any(|f| matches!(ping_folder_kind(f), Some(PingFolderKind::Tasks)));
    let ping_notes = folders
        .iter()
        .any(|f| matches!(ping_folder_kind(f), Some(PingFolderKind::Notes)));
    // Probes are disabled per class: a Tasks collection that 404s (never
    // synced, never created) must not stop Notes probing, and vice versa.
    // `probes_disabled` is the hard off-switch for construction failures.
    let mut probes_disabled = false;
    let mut tasks_probe_disabled = false;
    let mut notes_probe_disabled = false;

    while Instant::now() < deadline {
        if supersede_token.is_cancelled() {
            // This Ping was superseded by a newer one for the same device.
            return ping_superseded_response(wbxml, as_wbxml, request_id);
        }
        let probe_tasks = ping_tasks && !tasks_probe_disabled;
        let probe_notes = ping_notes && !notes_probe_disabled;
        if !probes_disabled && !state.cfg.caldav_base.is_empty() && (probe_tasks || probe_notes) {
            let password = password.expose_secret();
            // Bound the whole probe by the time left in this Ping and by
            // supersession: two collections of REPORTs must never push the
            // response past the heartbeat deadline (a single request already
            // has its own 30s client timeout, but the SUM could still
            // overshoot), and a newer Ping for the same device must be able to
            // cancel the in-flight backend work promptly.
            let probe_budget = deadline.saturating_duration_since(Instant::now());
            let probe_outcome = tokio::select! {
                biased;
                _ = supersede_token.cancelled() => {
                    return ping_superseded_response(wbxml, as_wbxml, request_id);
                }
                r = timeout(
                    probe_budget,
                    crate::tasks::backend_inventory_changed(
                        state, owner, password, probe_tasks, probe_notes,
                    ),
                ) => r,
            };
            match probe_outcome {
                Ok(Ok(probe)) => {
                    // A probe failure disables only its own class; a reconcile
                    // failure disables only the class whose reconcile failed.
                    // Each reconcile is bounded by whatever remains of the
                    // heartbeat and by supersession.
                    if probe.tasks_failed {
                        tasks_probe_disabled = true;
                    }
                    if probe.notes_failed {
                        notes_probe_disabled = true;
                    }
                    if probe.tasks_changed {
                        let budget = deadline.saturating_duration_since(Instant::now());
                        let outcome = tokio::select! {
                            biased;
                            _ = supersede_token.cancelled() => {
                                return ping_superseded_response(wbxml, as_wbxml, request_id);
                            }
                            r = timeout(
                                budget,
                                crate::tasks::reconcile_tasks(state, owner, password),
                            ) => r,
                        };
                        match outcome {
                            Ok(Err(e)) => {
                                tracing::warn!(error = %e, "Ping Tasks reconcile failed");
                                tasks_probe_disabled = true;
                            }
                            Err(_) => {
                                tracing::debug!("Ping Tasks reconcile exceeded heartbeat budget");
                                tasks_probe_disabled = true;
                            }
                            Ok(Ok(())) => {}
                        }
                    }
                    if probe.notes_changed {
                        let budget = deadline.saturating_duration_since(Instant::now());
                        let outcome = tokio::select! {
                            biased;
                            _ = supersede_token.cancelled() => {
                                return ping_superseded_response(wbxml, as_wbxml, request_id);
                            }
                            r = timeout(
                                budget,
                                crate::tasks::reconcile_notes(state, owner, password),
                            ) => r,
                        };
                        match outcome {
                            Ok(Err(e)) => {
                                tracing::warn!(error = %e, "Ping Notes reconcile failed");
                                notes_probe_disabled = true;
                            }
                            Err(_) => {
                                tracing::debug!("Ping Notes reconcile exceeded heartbeat budget");
                                notes_probe_disabled = true;
                            }
                            Ok(Ok(())) => {}
                        }
                    }
                }
                Ok(Err(e)) => {
                    tracing::debug!(error = %e, "Ping backend inventory probe failed");
                    probes_disabled = true;
                }
                Err(_) => {
                    tracing::debug!("Ping backend inventory probe exceeded the heartbeat budget");
                    // Out of time: answer Status 1 cleanly rather than run the
                    // journal scan against a stale deadline.
                    let xml = r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>1</Status></Ping>"#;
                    return xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id);
                }
            }
        }
        let mut changed_folders = Vec::new();
        for folder in &folders {
            let kind = match ping_folder_kind(folder) {
                Some(k) => k,
                None => continue,
            };
            // Email never consults the change journal: its per-device sync
            // state is a JMAP `Email` state token, not a `seq:` watermark, so
            // the journal watermark would have to be fabricated (previously
            // `0`, which matched every calendar/contacts row the owner ever
            // journaled — a permanent Status 2 storm). Email changes arrive
            // exclusively through the live push wake + Email/changes probe.
            if kind == PingFolderKind::Email {
                continue;
            }

            // Watermark persisted by the collection's last sync completion
            // (a `seq:` token or the `journal_seq` column for collections
            // whose sync token carries a provider state). Folders with no
            // watermark at all — never synced — fall back to the journal head
            // captured at Ping start, so only changes *after* this Ping began
            // can fire; the pre-existing journal history surviving a restart
            // is never replayed as a storm.
            let collection_id = scoped_collection_id(&folder.id, device_id);
            let since = state
                .storage
                .journal_watermark(owner, &collection_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| journal_baselines.get(&folder.id).copied().unwrap_or(0));

            // §16: a watermark below the pruned journal floor can no longer
            // reconstruct its delta, so Ping must wake the folder and let the
            // follow-up Sync force a full resync (status 3). This is the
            // delivery half of the stale-watermark contract — without it a
            // long-offline device would sleep through its own re-prime.
            //
            // Fail CLOSED: a floor-lookup error is treated as stale so the
            // device is woken and re-primes; assuming "not stale" would let
            // it sleep indefinitely over a window that may have been erased.
            let stale = state
                .storage
                .journal_window_stale(owner, since)
                .await
                .unwrap_or(true);

            let changed = stale
                || match kind {
                    // Tasks and Notes are gateway-local stores journaled with a
                    // distinct resource_href tag ("task" / "note"), so we can scope
                    // change detection precisely to those folders.
                    PingFolderKind::Tasks => state
                        .storage
                        .list_journal_since_seq(owner, since)
                        .await
                        .unwrap_or_default()
                        .iter()
                        .any(|r| matches!(r.resource_href.as_deref(), Some("task"))),
                    PingFolderKind::Notes => state
                        .storage
                        .list_journal_since_seq(owner, since)
                        .await
                        .unwrap_or_default()
                        .iter()
                        .any(|r| matches!(r.resource_href.as_deref(), Some("note"))),
                    // Calendar and Contacts changes flow through item_map and the
                    // shared change journal (op='upsert') plus delete tombstones.
                    PingFolderKind::Calendar | PingFolderKind::Contacts => {
                        let changed = state
                            .storage
                            .list_changes_since_seq(owner, since, 1000)
                            .await
                            .unwrap_or_default();
                        let deleted = state
                            .storage
                            .list_deleted_since_seq(owner, since)
                            .await
                            .unwrap_or_default();
                        !changed.is_empty() || !deleted.is_empty()
                    }
                    // Email folders are skipped before this match (their sync
                    // state is a JMAP token, not a journal watermark). Answer
                    // "unchanged" defensively rather than panicking if that
                    // guard is ever moved.
                    PingFolderKind::Email => false,
                };

            if changed {
                changed_folders.push(folder.id.as_str());
            }
        }
        if !changed_folders.is_empty() {
            let xml = format!(
                r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>2</Status><Folders>{}</Folders></Ping>"#,
                changed_folders
                    .iter()
                    .map(|id| format!("<Folder>{}</Folder>", xml_escape(id)))
                    .collect::<Vec<_>>()
                    .join("")
            );
            return xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id);
        }
        if Instant::now() >= deadline {
            let xml = r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>1</Status></Ping>"#;
            return xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let tick = remaining.min(StdDuration::from_secs(15));
        use tokio::sync::broadcast::error::RecvError;
        // Why the wake happened, if it did before the poll tick elapsed.
        enum Wake {
            Tick,
            OwnerEvent(crate::notifications::NotificationEvent),
            Lagged,
            Superseded,
        }
        let wake = match notify_rx.as_mut() {
            Some(rx) => {
                let tick_deadline = Instant::now() + tick;
                loop {
                    let t = tick_deadline.saturating_duration_since(Instant::now());
                    if t.is_zero() {
                        break Wake::Tick;
                    }
                    tokio::select! {
                        _ = supersede_token.cancelled() => break Wake::Superseded,
                        _ = tokio::time::sleep(t) => break Wake::Tick,
                        recv = rx.recv() => match recv {
                            Ok(ev) if ev.owner() == owner => break Wake::OwnerEvent(ev),
                            // Foreign-owner events share this broadcast feed;
                            // keep waiting out the tick instead of re-running
                            // this Ping's journal/storage queries (which would
                            // scale queries with global notification rate).
                            Ok(_) => continue,
                            Err(RecvError::Lagged(_)) => break Wake::Lagged,
                            Err(RecvError::Closed) => {
                                notify_rx = None;
                                break Wake::Tick;
                            }
                        },
                    }
                }
            }
            None => {
                tokio::select! {
                    _ = supersede_token.cancelled() => Wake::Superseded,
                    _ = tokio::time::sleep(tick) => Wake::Tick,
                }
            }
        };
        match wake {
            Wake::Superseded => {
                return ping_superseded_response(wbxml, as_wbxml, request_id);
            }
            Wake::Tick => {}
            Wake::OwnerEvent(ev) => {
                // Probe JMAP directly so only email folders whose stored state
                // actually advanced are reported — calendar/contacts events and
                // foreign-folder email changes fall through to the journal
                // checks on the next loop pass instead of forcing an
                // over-broad Status 2.
                let changed = if jmap_account.is_some() {
                    match probe_email_folder_changes_bounded(
                        deadline,
                        &supersede_token,
                        state,
                        owner,
                        password,
                        device_id,
                        &email_folder_ids,
                        &jmap_account,
                        request_id,
                    )
                    .await
                    {
                        Some(changed) => changed,
                        None => return ping_superseded_response(wbxml, as_wbxml, request_id),
                    }
                } else if matches!(ev, crate::notifications::NotificationEvent::NewMail { .. }) {
                    // No JMAP session to verify against. NewMail is an
                    // unambiguous email event, and the push monitor is then
                    // the only email signal this Ping can see, so report the
                    // pinged email folders rather than sleeping through it.
                    email_folder_ids.clone()
                } else {
                    Vec::new()
                };
                if !changed.is_empty() {
                    return ping_changed_response(wbxml, as_wbxml, &changed, request_id);
                }
            }
            Wake::Lagged => {
                // Push events were dropped under burst. The monitor does not
                // write to the change journal, so re-probe JMAP state per
                // folder; without a live JMAP session, conservatively report
                // the email folders rather than risk sleeping through mail.
                let changed = if jmap_account.is_some() {
                    match probe_email_folder_changes_bounded(
                        deadline,
                        &supersede_token,
                        state,
                        owner,
                        password,
                        device_id,
                        &email_folder_ids,
                        &jmap_account,
                        request_id,
                    )
                    .await
                    {
                        Some(changed) => changed,
                        None => return ping_superseded_response(wbxml, as_wbxml, request_id),
                    }
                } else {
                    email_folder_ids.clone()
                };
                if !changed.is_empty() {
                    return ping_changed_response(wbxml, as_wbxml, &changed, request_id);
                }
            }
        }
    }

    // Timeout reached with no changes
    let xml =
        r#"<?xml version="1.0" encoding="utf-8"?><Ping xmlns="Ping:"><Status>1</Status></Ping>"#;
    xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id)
}

/// Map a Settings Oof Set request's `<OofMessage>` nodes to the per-audience
/// replies and the ExternalAudience they imply ([MS-ASCMD] §2.2.3.122:
/// one OofMessage per audience, each naming it with exactly one
/// AppliesTo* element; §2.2.3.118.1: no AppliesTo* elements at all means
/// the single external reply covers all external senders).
///
/// The WBXML decoder renders a valueless element as
/// `<AppliesToInternal></AppliesToInternal>` (Start, then End) — never the
/// self-closing `<AppliesToInternal/>` form a plain XML request carries —
/// so the audience tags are matched by OPEN-tag prefix: that covers `<Tag>`,
/// `<Tag/>`, and attribute-carrying forms alike, while `</Tag>` can never
/// match (the `/` precedes the name in a close tag).
struct OofWireMessages {
    internal_reply: Option<String>,
    external_reply: Option<String>,
    external_audience: crate::oof::ExternalAudience,
    internal_body_type: u8,
    external_body_type: u8,
    /// Whether the request carried ANY `OofMessage` block. `OofMessage` is
    /// OPTIONAL (§2.2.3.123), and an omitted block means "leave the stored
    /// reply alone" — so the caller must merge instead of writing empties.
    has_messages: bool,
}

/// [MS-ASCMD] §2.2.3.123: `BodyType` is 1 (plain text) or 2 (HTML); anything
/// else is treated as text so an unknown value never corrupts the reply.
fn oof_body_type(block: &str) -> u8 {
    match extract_first_tag_text(block, b"BodyType")
        .as_deref()
        .map(str::trim)
    {
        Some("2") => 2,
        _ => 1,
    }
}

fn oof_audience_from_oof_messages(oof_inner: &str) -> OofWireMessages {
    let mut internal_reply = extract_first_tag_text(oof_inner, b"InternalReply");
    let mut external_reply = extract_first_tag_text(oof_inner, b"ExternalReply");
    let mut internal_body_type = 1;
    let mut external_body_type = 1;
    let mut has_known = false;
    let mut has_unknown = false;
    let blocks = extract_all_tag_blocks(oof_inner, b"OofMessage");
    let has_messages = !blocks.is_empty();
    for block in blocks {
        let enabled_text = extract_first_tag_text(&block, b"Enabled").unwrap_or_default();
        if enabled_text != "1" {
            continue;
        }
        let reply = extract_first_tag_text(&block, b"ReplyMessage");
        let body_type = oof_body_type(&block);
        if block.contains("<AppliesToInternal") {
            internal_reply = reply.clone();
            internal_body_type = body_type;
        }
        if block.contains("<AppliesToExternalKnown") {
            has_known = true;
            external_body_type = body_type;
            external_reply = reply.clone().or(external_reply);
        }
        if block.contains("<AppliesToExternalUnknown") {
            has_unknown = true;
            external_body_type = body_type;
            external_reply = reply.or(external_reply);
        }
    }
    let external_audience = match (has_known, has_unknown) {
        (true, true) => crate::oof::ExternalAudience::All,
        (true, false) => crate::oof::ExternalAudience::KnownExternal,
        (false, true) => crate::oof::ExternalAudience::External,
        // Neither external audience enabled: the client asked for NO external
        // replies, which is not the same as "all external senders".
        (false, false) => crate::oof::ExternalAudience::None,
    };
    OofWireMessages {
        internal_reply,
        external_reply,
        external_audience,
        internal_body_type,
        external_body_type,
        has_messages,
    }
}

/// Handle the EAS `MeetingResponse` command ([MS-ASCMD] §2.2.1.11).
///
/// The request carries 1..N `<Request>` blocks ([MS-ASCMD] §6.25); each is
/// processed independently and answered by one `<Result>` in request order
/// ([MS-ASCMD] §6.26). Per-request failures (invalid item, nonexistent
/// instance, organizer self-response, …) get their own
/// [MS-ASCMD] §2.2.3.177.9 status without aborting the remaining requests.
async fn handle_meeting_response(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    use crate::meeting::message::{MeetingMessageGenerator, MeetingResponseResult};
    use crate::meeting::response::ResponseDecision;
    use crate::meeting::rsvp::{self, RsvpRequest, RsvpSource};

    // §6.25: at least one <Request> is required. A request with none is
    // malformed — the command cannot produce a spec-shaped response.
    let request_blocks = extract_all_tag_blocks(xml, b"Request");
    if request_blocks.is_empty() {
        return bad_request_response(request_id, "MeetingResponse requires a Request element");
    }

    let generator = MeetingMessageGenerator::new();
    let mut results: Vec<MeetingResponseResult> = Vec::with_capacity(request_blocks.len());

    for block in &request_blocks {
        // Address element ([MS-ASCMD] §2.2.3.151 / §2.2.3.98.2): exactly one
        // of RequestId / search:LongId. `RequestId MUST NOT be present … if
        // the search:LongId element is present`.
        let request_id_el = extract_first_tag_text(block, b"RequestId");
        let long_id = extract_first_tag_text(block, b"LongId");
        let address = match (&request_id_el, &long_id) {
            (Some(rid), None) => Some(rid.clone()),
            (None, Some(lid)) => Some(lid.clone()),
            (Some(_), Some(_)) | (None, None) => None,
        };

        // UserResponse ([MS-ASCMD] §2.2.3.194) is required and restricted to
        // 1 (accept) / 2 (tentative) / 3 (decline).
        let user_response = extract_first_tag_text(block, b"UserResponse")
            .and_then(|v| v.trim().parse::<u8>().ok());
        let decision = match user_response {
            Some(1) => Some(ResponseDecision::Accept),
            Some(2) => Some(ResponseDecision::Tentative),
            Some(3) => Some(ResponseDecision::Decline),
            _ => None,
        };

        // InstanceId ([MS-ASCMD] §2.2.3.92.1): dateTime value naming the
        // occurrence. Schema-valid but unparseable → status 104; keep the raw
        // wire string for the response echo.
        let instance_wire = extract_first_tag_text(block, b"InstanceId");
        let instance_id = instance_wire.as_deref().and_then(parse_datetime);
        if instance_wire.is_some() && instance_id.is_none() {
            results.push(MeetingResponseResult {
                request_id: request_id_el.clone(),
                status: rsvp::STATUS_INSTANCE_MALFORMED,
                calendar_id: None,
                instance_id: instance_wire.clone(),
            });
            continue;
        }

        // SendResponse ([MS-ASCMD] §2.2.3.163): present ⇒ email the organizer;
        // absent ⇒ no email. Optional children: airsyncbase:Body (reply text)
        // and ProposedStartTime/ProposedEndTime ([MS-ASCMD] §2.2.3.141 /
        // §2.2.3.140 — Compact DateTime, and each requires the other).
        let send_response = extract_all_tag_blocks(block, b"SendResponse")
            .into_iter()
            .next();
        let send_reply = send_response.is_some();
        let reply_body_text = send_response
            .as_deref()
            .and_then(|inner| extract_first_tag_text(inner, b"Data"));
        let proposed_start = send_response
            .as_deref()
            .and_then(|inner| extract_first_tag_text(inner, b"ProposedStartTime"))
            .and_then(|v| parse_datetime(&v));
        let proposed_end = send_response
            .as_deref()
            .and_then(|inner| extract_first_tag_text(inner, b"ProposedEndTime"))
            .and_then(|v| parse_datetime(&v));

        let invalid = |results: &mut Vec<MeetingResponseResult>,
                       request_id_el: &Option<String>,
                       instance_wire: &Option<String>| {
            results.push(MeetingResponseResult {
                request_id: request_id_el.clone(),
                status: rsvp::STATUS_INVALID_ITEM,
                calendar_id: None,
                instance_id: instance_wire.clone(),
            });
        };

        let (Some(address), Some(decision)) = (address, decision) else {
            invalid(&mut results, &request_id_el, &instance_wire);
            continue;
        };
        // §2.2.3.140/§2.2.3.141: the proposed-time pair is all-or-nothing.
        if proposed_start.is_some() != proposed_end.is_some() {
            invalid(&mut results, &request_id_el, &instance_wire);
            continue;
        }

        // Resolve the addressed item. `em-` prefixed ids are JMAP emails
        // (meeting-request messages); anything else is looked up in the
        // calendar item map.
        let source =
            if let Some(jmap_email_id) = crate::email::jmap_id_from_email_server_id(&address) {
                RsvpSource::Email {
                    jmap_email_id: jmap_email_id.to_string(),
                }
            } else {
                let known_calendar_item = state
                    .storage
                    .get_ews_item_by_server_id(username, &address)
                    .await
                    .ok()
                    .flatten()
                    .is_some();
                if known_calendar_item {
                    RsvpSource::CalendarItem {
                        server_id: address.clone(),
                    }
                } else {
                    // [MS-ASCMD] §2.2.3.177.9: "referencing an item other than a
                    // meeting request, email, or calendar item".
                    invalid(&mut results, &request_id_el, &instance_wire);
                    continue;
                }
            };

        let req = RsvpRequest {
            decision,
            instance_id,
            send_reply,
            reply_body_text,
            proposed_start,
            proposed_end,
        };

        let outcome = match rsvp::apply_rsvp(state, username, password, &source, &req).await {
            Ok(outcome) => outcome,
            Err(failure) => rsvp::RsvpOutcome::failure(&failure),
        };

        // [MS-ASCMD] §2.2.3.18: CalendarId is returned "if the meeting
        // request was not declined" — never for a decline.
        let calendar_id = match decision {
            ResponseDecision::Decline => None,
            _ => outcome.calendar_server_id.clone(),
        };

        results.push(MeetingResponseResult {
            request_id: request_id_el.clone(),
            status: outcome.status,
            calendar_id,
            instance_id: instance_wire.clone(),
        });
    }

    let payload = generator.generate_eas_meeting_response(&results);
    xml_or_wbxml_response(wbxml, as_wbxml, &payload, request_id)
}

async fn handle_settings(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
    xml_body: &str,
) -> Response {
    let primary_email = username.to_string();
    let mut sections = String::new();
    let has_user_info =
        xml_body.contains("<UserInformation>") || xml_body.contains("<UserInformation/>");
    let has_oof = xml_body.contains("<Oof>") || xml_body.contains("<Oof/>");
    let has_device_password =
        xml_body.contains("<DevicePassword>") || xml_body.contains("<DevicePassword/>");
    let has_device_information =
        xml_body.contains("<DeviceInformation>") || xml_body.contains("<DeviceInformation/>");
    // [MS-ASCMD] §2.2.3.122: the Oof section carries either `<Get/>` or
    // `<Set>…</Set>`. A GET renders the OofState/OofMessage block and must not
    // write; a SET answers a bare `<Oof><Status>…</Status></Oof>`.
    let oof_inner = {
        if let Some(start) = xml_body.find("<Oof>") {
            let start_idx = start + 5; // after "<Oof>"
            if let Some(end) = xml_body[start_idx..].find("</Oof>") {
                &xml_body[start_idx..start_idx + end]
            } else {
                &xml_body[start_idx..]
            }
        } else {
            ""
        }
    };
    // The Set marker lives INSIDE the Oof block (`<Oof><Set>`), so it has to
    // be looked for there. Testing the text before `<Oof>` made every request
    // read as a Get, which sent an Oof GET down the write path (parsing an
    // absent OofState as 0 and disabling the user's auto-reply).
    let oof_is_set = oof_inner.contains("<Set");
    let mut oof_set_status: Option<u8> = None;

    if !oof_inner.is_empty() && oof_is_set {
        // A Settings command Oof Set request carries OofState, optional
        // StartTime/EndTime (when OofState is 2), and one OofMessage node
        // per audience ([MS-ASCMD] §2.2.3.122).
        let oof_state_text =
            extract_first_tag_text(oof_inner, b"OofState").unwrap_or("0".to_string());
        let (enabled, time_based) = match oof_state_text.as_str() {
            "2" => (true, true),
            "1" => (true, false),
            _ => (false, false),
        };
        let start_time = extract_first_tag_text(oof_inner, b"StartTime")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));
        let end_time = extract_first_tag_text(oof_inner, b"EndTime")
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));

        // Audience-specific messages arrive as OofMessage nodes, each naming
        // its audience with exactly one of the AppliesTo* elements
        // ([MS-ASCMD] §2.2.3.123).
        let mut wire = oof_audience_from_oof_messages(oof_inner);
        // OofMessage is OPTIONAL ([MS-ASCMD] §2.2.3.123), and an omitted
        // message means "leave the reply alone", not "clear it": a bare
        // `<Set><OofState>0</OofState></Set>` must not erase the message the
        // user will want when re-enabling OOF. Merge the stored reply (and
        // audience/body types) before writing, so the write carries the full
        // desired state and an explicit clear (an OofMessage with an empty
        // ReplyMessage) still clears.
        let mut merge_failed = false;
        if !wire.has_messages
            && let Some(oof_mgr) = &state.oof_manager
        {
            match oof_mgr.get_oof_settings(username, password).await {
                Ok(current) => {
                    wire.internal_reply = current.internal_reply;
                    wire.external_reply = current.external_reply;
                    wire.external_audience = current.external_audience;
                    wire.internal_body_type = current.internal_body_type;
                    wire.external_body_type = current.external_body_type;
                }
                Err(e) => {
                    tracing::warn!(
                        target: "eas",
                        user = %username,
                        error = %e,
                        "Failed to read the current OOF settings before a partial Set"
                    );
                    // Failing the Set is safer than writing an empty reply:
                    // that would silently erase the user's stored message.
                    merge_failed = true;
                }
            }
        }

        let settings = crate::oof::OofSettings {
            enabled,
            external_audience: wire.external_audience,
            internal_reply: wire.internal_reply,
            external_reply: wire.external_reply,
            internal_body_type: wire.internal_body_type,
            external_body_type: wire.external_body_type,
            start_time: if time_based { start_time } else { None },
            end_time: if time_based { end_time } else { None },
        };

        // [MS-ASCMD] §2.2.3.122: Status 1 only when the settings were stored,
        // Status 6 otherwise. Swallowing the failure made EAS report success
        // while nothing was ever written (AUDIT.md §3).
        oof_set_status = Some(if merge_failed {
            6
        } else {
            match &state.oof_manager {
                Some(oof_mgr) => match oof_mgr.set_oof_settings(username, password, settings).await
                {
                    Ok(_) => 1,
                    Err(e) => {
                        tracing::warn!(target: "eas", user = %username, error = %e, "Failed to set OOF settings");
                        6
                    }
                },
                None => 6,
            }
        });
    }

    if has_device_information {
        // [MS-ASCMD] §2.2.3.45: the Settings response echoes the
        // DeviceInformation container with a Status child (device
        // information is write-only, so there is no Get form). The section is
        // accepted and acknowledged; leaving it out made a client that
        // requires the echo loop on Settings.
        sections.push_str("<DeviceInformation><Status>1</Status></DeviceInformation>");
    }
    if has_user_info || (!has_oof && !has_device_password && !has_device_information) {
        // [MS-ASCMD] §2.2.3.192/§2.2.3.5: for 16.1 clients the addresses are
        // returned under UserInformation/Get/Accounts/Account, with a single
        // EmailAddresses container holding one SMTPAddress per address plus
        // the primary SMTP address ([MS-ASCMD] §2.2.3.57/§2.2.3.171).
        let smtp_addresses = active_user_emails(username, &state.cfg.mail_domain)
            .into_iter()
            .map(|email| format!("<SMTPAddress>{}</SMTPAddress>", xml_escape(&email)))
            .collect::<String>();
        let _ = write!(
            sections,
            r#"<UserInformation>
    <Status>1</Status>
    <Get>
      <Accounts>
        <Account>
          <AccountId>1</AccountId>
          <AccountName>{}</AccountName>
          <SendDisabled>0</SendDisabled>
          <EmailAddresses>
            {}
            <PrimarySmtpAddress>{}</PrimarySmtpAddress>
          </EmailAddresses>
        </Account>
      </Accounts>
    </Get>
  </UserInformation>"#,
            xml_escape(&primary_email),
            smtp_addresses,
            xml_escape(&primary_email)
        );
    }
    if has_oof && oof_is_set {
        // A Set request answers a bare Status ([MS-ASCMD] §2.2.3.122); the
        // client reads its settings back with a separate Get.
        sections.push_str(&format!(
            "<Oof><Status>{}</Status></Oof>",
            oof_set_status.unwrap_or(1)
        ));
    } else if has_oof {
        // Query OOF settings for this user. The Oof Get response carries
        // OofState, optional StartTime/EndTime, and one OofMessage node per
        // audience ([MS-ASCMD] §2.2.3.122/§2.2.3.123).
        let oof_section = if let Some(oof_mgr) = &state.oof_manager {
            match oof_mgr.get_oof_settings(username, password).await {
                Ok(settings) => {
                    let (state_val, time_based) = if settings.enabled
                        && settings.start_time.is_some()
                        && settings.end_time.is_some()
                    {
                        ("2", true)
                    } else if settings.enabled {
                        ("1", false)
                    } else {
                        ("0", false)
                    };
                    let duration = match (settings.start_time, settings.end_time) {
                        (Some(start), Some(end)) if time_based => format!(
                            "<StartTime>{}</StartTime><EndTime>{}</EndTime>",
                            start.to_rfc3339(),
                            end.to_rfc3339()
                        ),
                        _ => String::new(),
                    };
                    let internal_reply =
                        xml_escape(settings.internal_reply.as_deref().unwrap_or(""));
                    let external_reply =
                        xml_escape(settings.external_reply.as_deref().unwrap_or(""));

                    let enabled_flag = |on: bool| if on { "1" } else { "0" };
                    let (external_known, external_unknown) = match settings.external_audience {
                        crate::oof::ExternalAudience::All => (true, true),
                        crate::oof::ExternalAudience::KnownExternal => (true, false),
                        crate::oof::ExternalAudience::External => (false, true),
                        crate::oof::ExternalAudience::None => (false, false),
                    };
                    let oof_message = |audience: &str, on: bool, reply: &str, body_type: u8| {
                        format!(
                            "<OofMessage><{}/><Enabled>{}</Enabled><ReplyMessage>{}</ReplyMessage><BodyType>{}</BodyType></OofMessage>",
                            audience,
                            enabled_flag(on),
                            reply,
                            body_type
                        )
                    };
                    format!(
                        r#"<Oof>
    <Status>1</Status>
    <Get>
      <OofState>{}</OofState>
      {}
      {}{}{}
    </Get>
  </Oof>"#,
                        state_val,
                        duration,
                        oof_message(
                            "AppliesToInternal",
                            settings.enabled,
                            &internal_reply,
                            settings.internal_body_type
                        ),
                        if external_known {
                            oof_message(
                                "AppliesToExternalKnown",
                                settings.enabled,
                                &external_reply,
                                settings.external_body_type,
                            )
                        } else {
                            String::new()
                        },
                        if external_unknown {
                            oof_message(
                                "AppliesToExternalUnknown",
                                settings.enabled,
                                &external_reply,
                                settings.external_body_type,
                            )
                        } else {
                            String::new()
                        },
                    )
                }
                Err(e) => {
                    tracing::warn!(target: "eas", user = %username, error = %e, "Failed to get OOF settings");
                    // Report the failure instead of a false "disabled"
                    // success: a transient backend error is Status 6, so the
                    // client retries rather than overwriting the user's real
                    // settings with an empty reply.
                    "<Oof><Status>6</Status></Oof>".to_string()
                }
            }
        } else {
            // No OOF backend configured.
            "<Oof><Status>6</Status></Oof>".to_string()
        };

        sections.push_str(&oof_section);
    }
    if has_device_password {
        // The DevicePassword response reports the status of the Set
        // operation only ([MS-ASCMD] §2.2.3.46).
        sections.push_str("<DevicePassword><Status>1</Status></DevicePassword>");
    }
    let response = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:">
  <Status>1</Status>
  {}
</Settings>"#,
        sections
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &response, request_id)
}

async fn handle_get_item_estimate(
    state: &Arc<AppState>,
    owner: &str,
    req: &EasRequest,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let visible_collection_id = req.collection_id.as_deref().unwrap_or("1");
    let collection_id = scoped_collection_id(
        visible_collection_id,
        req.device_id.as_deref().unwrap_or("unknown-device"),
    );
    let incoming = req.sync_key.as_deref().unwrap_or("0");
    let stored = state
        .storage
        .get_sync_key(owner, &collection_id)
        .await
        .ok()
        .flatten();
    if incoming != "0" {
        match stored.as_ref() {
            Some((expected, _)) if expected.as_bytes().ct_eq(incoming.as_bytes()).into() => {}
            _ => {
                let xml = format!(
                    r#"<?xml version="1.0" encoding="utf-8"?><GetItemEstimate xmlns="GetItemEstimate:"><Response><Status>4</Status><Collection><CollectionId>{}</CollectionId><Estimate>0</Estimate></Collection></Response></GetItemEstimate>"#,
                    visible_collection_id
                );
                return xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id);
            }
        }
    }
    // Use the persisted journal watermark (a `seq:` token or the `journal_seq`
    // column recorded at sync completion). A collection whose token is a
    // provider state (JMAP query_state) previously fell through to 0 and
    // counted the entire journal — wrong (overcount) before pruning and
    // wrong (undercount) once pruning has removed rows below watermarks.
    let since = if incoming == "0" {
        0
    } else {
        state
            .storage
            .journal_watermark(owner, &collection_id)
            .await
            .ok()
            .flatten()
            .unwrap_or(0)
    };
    // §16: a stale watermark (pruning erased part of the delta it needs)
    // cannot be estimated against — the count would be wrong and the client
    // would then resume from a re-keyed gap. Report the invalid-key status
    // (GetItemEstimate uses 4, [MS-ASCMD] §2.2.3.177.8) so the client
    // re-primes with SyncKey 0.
    //
    // Fail CLOSED: if the floor lookup itself errors, treat the window as
    // stale and force a re-prime rather than assuming it is intact (a
    // transient storage error must never let a client resume across a gap).
    if incoming != "0"
        && state
            .storage
            .journal_window_stale(owner, since)
            .await
            .unwrap_or(true)
    {
        let xml = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><GetItemEstimate xmlns="GetItemEstimate:"><Response><Status>4</Status><Collection><CollectionId>{}</CollectionId><Estimate>0</Estimate></Collection></Response></GetItemEstimate>"#,
            visible_collection_id
        );
        return xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id);
    }
    let changed = state
        .storage
        .list_changes_since_seq(owner, since, 1000)
        .await
        .unwrap_or_default();
    let deleted = state
        .storage
        .list_deleted_since_seq(owner, since)
        .await
        .unwrap_or_default();
    let estimate = changed.len() + deleted.len();
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><GetItemEstimate xmlns="GetItemEstimate:"><Response><Status>1</Status><Collection><CollectionId>{}</CollectionId><Estimate>{}</Estimate></Collection></Response></GetItemEstimate>"#,
        visible_collection_id, estimate
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &xml, request_id)
}

/// Parse an ItemOperations byte-range value ([MS-ASCMD] §2.2.3.143.2):
/// "a string value in the format \"m-n\", where m is less than or equal to
/// n … The byte range is zero-indexed". Returns the half-open `[m, n+1)`
/// window, or `None` when the value is malformed (m > n, unparsable) —
/// the caller answers with status 8 ("The byte-range is invalid or too
/// large").
fn parse_item_operations_byte_range(raw: &str) -> Option<std::ops::Range<u64>> {
    let (m, n) = raw.split_once('-')?;
    let m: u64 = m.trim().parse().ok()?;
    let n: u64 = n.trim().parse().ok()?;
    if m > n {
        return None;
    }
    // n is the inclusive last byte; overflow-safe n+1. A range whose end is
    // u64::MAX cannot name a real byte, so treat it as malformed rather
    // than wrapping to 0.
    Some(m..n.checked_add(1)?)
}

/// Append `bytes` base64-encoded to `out` in fixed-size chunks
/// ([MS-ASDTYPE] §2.3 byte content: "a base64 encoding of the binary
/// document" — [MS-ASCMD] §2.2.3.39.2) without materializing a second
/// full-size copy of the content: the previous
/// `BASE64.encode(&bytes)` step allocated the entire encoded body as a
/// temporary before it was pushed into the response string.
fn push_base64(out: &mut String, bytes: &[u8]) {
    const CHUNK: usize = 3 * 1024;
    let mut scratch = String::with_capacity(4 * 1024);
    for piece in bytes.chunks(CHUNK) {
        scratch.clear();
        BASE64.encode_string(piece, &mut scratch);
        out.push_str(&scratch);
    }
}

/// One ItemOperations Fetch outcome: either a per-Fetch status
/// ([MS-ASCMD] §2.2.3.177.8) or the attachment bytes the response carries.
///
/// `AttachmentFetchOutcome` holds the *raw* (unencoded) bytes for the
/// requested window plus the metadata the response `Properties` needs:
/// `AirSyncBase:ContentType`, `Total` ([MS-ASCMD] §2.2.3.184.2) and the
/// authoritative `Range` ([MS-ASCMD] §2.2.3.143.2). Base64 (inline
/// delivery) or part indexing (multipart delivery, §2.2.1.10.1) is applied
/// by the renderer.
#[derive(Debug)]
struct AttachmentFetchOutcome {
    /// Window bytes (already sliced when the request carried a Range).
    data: Vec<u8>,
    content_type: String,
    /// Whole-item size in bytes; `Total` is omitted from the response when
    /// the backend does not report it ([MS-ASCMD] §2.2.3.184.2, 0...1).
    total_size: Option<u64>,
    /// The authoritative half-open `[start, end)` window `data` covers.
    window: (u64, u64),
    /// Whether the window was served in full; `false` → Status 17
    /// ("Partial success; a Fetch … operation completed partially").
    complete: bool,
}

/// Fetch an email attachment's bytes from the user's JMAP account, honoring
/// the request's byte-range ([MS-ASCMD] §2.2.3.143.2).
///
/// EAS email attachment `FileReference`s carry the JMAP blobId. The
/// credentials are the requesting user's own, so a blobId from another
/// mailbox simply fails at Stalwart with 403/404 — classified by
/// [`crate::jmap::BlobFetchError`] into the ItemOperations statuses below.
///
/// Returns the Fetch-scoped [MS-ASCMD] §2.2.3.177.8 status on error:
/// 3 (server error), 8 (byte-range invalid or too large), 11 (requested
/// data size too large), 15 (attachment or attachment ID is invalid) or
/// 16 (access to the resource is denied).
async fn handle_email_attachment_fetch(
    jmap: &Arc<JmapClient>,
    username: &str,
    password: &SecretString,
    blob_id: &str,
    byte_range: Option<std::ops::Range<u64>>,
    max_bytes: usize,
) -> Result<AttachmentFetchOutcome, u16> {
    let account_id = jmap
        .get_account_id(username, password)
        .await
        .map_err(|_| 3u16)?;
    let fetch = jmap
        .download_blob_range(
            &account_id,
            blob_id,
            username,
            password,
            byte_range,
            max_bytes,
        )
        .await
        .map_err(|e| {
            use crate::jmap::BlobFetchError as E;
            tracing::error!(
                file_reference = %blob_id,
                error = %e,
                "ItemOperations JMAP attachment fetch failed"
            );
            match e {
                E::InvalidBlobId | E::NotFound(_) => 15u16,
                E::AccessDenied(_) => 16,
                E::TooLarge { .. } => 11,
                E::RangeTooLarge { .. } | E::RangeStartsPastEof { .. } => 8,
                E::Server(_) => 3,
            }
        })?;
    if fetch.data.is_empty() && fetch.window == (0, 0) {
        // [MS-ASCMD] §2.2.3.94.1 status 10: "The file is empty." A served
        // window is (0,0) only when the item itself holds no bytes; a
        // short ranged window of a non-empty file is complete=false → 17.
        return Err(10);
    }
    Ok(AttachmentFetchOutcome {
        data: fetch.data,
        content_type: fetch.content_type,
        total_size: fetch.total_size,
        window: fetch.window,
        complete: fetch.complete,
    })
}

/// Slice a gateway-managed (calendar) attachment's stored content into an
/// [`AttachmentFetchOutcome`] for the requested byte window
/// ([MS-ASCMD] §2.2.3.143.2), applying the same window semantics the JMAP
/// path enforces.
///
/// Returns the Fetch-scoped [MS-ASCMD] §2.2.3.177.8 status on error:
/// - 15: the stored content is not valid base64 — the attachment or
///   attachment ID is invalid ([MS-ASDTYPE] §2.3 byte content).
/// - 11: no Range was requested and the whole item exceeds the budget
///   ("The requested data size is too large").
/// - 8: the Range starts at/after the end of the content, or the window
///   exceeds the budget ("The byte-range is invalid or too large").
fn calendar_attachment_outcome(
    attachment: &crate::attachment::FileAttachment,
    byte_range: Option<std::ops::Range<u64>>,
    max_bytes: usize,
) -> Result<AttachmentFetchOutcome, u16> {
    let content = BASE64
        .decode(attachment.content_base64.trim())
        .map_err(|e| {
            tracing::error!(
                attachment_id = %attachment.id,
                error = %e,
                "Stored calendar attachment content is not valid base64"
            );
            // [MS-ASCMD] §2.2.3.177.8 status 15: "Attachment fetch provider -
            // Attachment or attachment ID is invalid."
            15u16
        })?;
    let total = content.len() as u64;
    if total == 0 && byte_range.is_none() {
        // [MS-ASCMD] §2.2.3.94.1 status 10: "The file is empty."
        return Err(10);
    }
    let (window, complete) = if let Some(range) = byte_range {
        if range.start >= total {
            // [MS-ASCMD] §2.2.3.177.8 status 8: "The byte-range is invalid
            // or too large" — no byte of the range exists in the item.
            return Err(8);
        }
        if range.end - range.start > max_bytes as u64 {
            return Err(8);
        }
        // The window clamps at EOF when it reaches past the content;
        // the response reports the authoritative shortened window and
        // status 17 ("Partial success").
        let end = range.end.min(total);
        ((range.start, end), end >= range.end)
    } else {
        if total > max_bytes as u64 {
            // [MS-ASCMD] §2.2.3.177.8 status 11: "The requested data
            // size is too large" — the client can retry with explicit
            // windowed ranges.
            return Err(11);
        }
        ((0, total), true)
    };
    let data = content[window.0 as usize..window.1 as usize].to_vec();
    Ok(AttachmentFetchOutcome {
        data,
        content_type: if attachment.content_type.is_empty() {
            "application/octet-stream".to_string()
        } else {
            attachment.content_type.clone()
        },
        total_size: Some(total),
        window,
        complete,
    })
}

/// Fetch one email item for ItemOperations, rendering `<Properties>` per
/// the resolved request/sticky options ([MS-ASCMD] §2.2.3.125.4,
/// [MS-ASCON] §3.2.5.7, [MS-ASAIRS] §2.2.2.12).
///
/// Returns the Fetch-scoped [MS-ASCMD] §2.2.3.177.8 status on error:
/// 6 (object not found), 3 (server error), 14 (conversion failure) or 164
/// (a BodyPartPreference whose Type is not 2, [MS-ASCON] §3.2.5.7).
async fn handle_email_item_fetch(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    options: &crate::eas_sync_options::EasSyncCollectionOptions,
    server_id: &str,
) -> Result<String, u16> {
    let jmap = match state.jmap_client.as_ref() {
        Some(j) if state.cfg.email_enabled => j.clone(),
        _ => {
            // The email backend is unreachable from this deployment: a
            // server-side failure, not a missing object.
            return Err(3);
        }
    };
    let Some(jmap_id) = crate::email::jmap_id_from_email_server_id(server_id) else {
        // Malformed server id: the object it names cannot exist.
        return Err(6);
    };
    let account_id = match jmap.get_account_id(username, password).await {
        Ok(id) => id,
        Err(_) => return Err(3),
    };
    let emails = match jmap
        .get_emails(
            &account_id,
            std::slice::from_ref(&jmap_id.to_string()),
            None,
            username,
            password,
            true,
        )
        .await
    {
        Ok(emails) => emails,
        Err(_) => return Err(3),
    };
    let Some(email) = emails.into_iter().next() else {
        return Err(6);
    };

    // [MS-ASCON] §3.2.5.7 presence table: a BodyPart is emitted when the
    // request carried a BodyPartPreference; the Body element is emitted
    // unless the request carried ONLY a BodyPartPreference. A
    // BodyPartPreference Type other than 2 is answered with status 164.
    let part_pref = options.body_part_preference.clone();
    if let Some(pref) = &part_pref
        && pref.body_type != 2
    {
        return Err(164);
    }
    let body_pref_requested = !options.body_preferences.is_empty();
    let mut properties = String::new();
    if body_pref_requested || part_pref.is_none() {
        properties.push_str(&crate::email::render_negotiated_eas_body(
            &email, options, true,
        ));
    }
    if let Some(pref) = &part_pref {
        properties.push_str(&crate::email::render_eas_body_part(&email, pref));
    }
    Ok(properties)
}

/// Resolve the effective options for one ItemOperations Fetch:
/// [MS-ASCMD] §2.2.3.125.6 — "The server preserves the Options block across
/// requests, using a concept referred to as 'sticky options'. If the Options
/// block is not included in a request, the previous Options block is used."
/// Sync persists that block under the device-scoped key
/// `"{collection_id}::{device_id}"` (`scoped_collection_id`), so this lookup
/// MUST use the same scoped key or the stored row is never found and the
/// Fetch silently falls back to default options.
async fn item_operations_sticky_options(
    state: &Arc<AppState>,
    username: &str,
    collection_id: &str,
    device_id: &str,
    request_options: Option<crate::eas_sync_options::EasSyncCollectionOptions>,
) -> crate::eas_sync_options::EasSyncCollectionOptions {
    let sticky_key = scoped_collection_id(collection_id, device_id);
    let sticky = state
        .storage
        .get_sync_collection_options(username, &sticky_key)
        .await
        .ok()
        .flatten();
    crate::eas_sync_options::EasSyncCollectionOptions::resolve_sticky(sticky, request_options)
        .unwrap_or_default()
}

/// Per-Fetch error response ([MS-ASCMD] §2.2.3.177.8). Per the
/// §2.2.3.67.1 response-Fetch child table, `Status` leads and the
/// address elements the request used are echoed after it; the response
/// Fetch carries no `Store` child.
fn item_operations_fetch_error_xml(address_xml: &str, status: u16) -> String {
    format!("<Fetch><Status>{}</Status>{}</Fetch>", status, address_xml)
}

/// Render the `<Properties>` element of a successful attachment Fetch
/// ([MS-ASCMD] §2.2.3.139.2): `AirSyncBase:ContentType`
/// ([MS-ASAIRS] §2.2.2.18.2), the whole-item size in `Total`
/// ([MS-ASCMD] §2.2.3.184.2), the authoritative byte window in `Range`
/// ([MS-ASCMD] §2.2.3.143.2 — emitted only when the request carried a
/// Range; the §4.10.4.4 whole-attachment example has no Range), and the
/// content itself: base64 in `Data` for inline delivery ([MS-ASCMD]
/// §2.2.3.39.2: "The content of the Data element is a base64 encoding of
/// the binary document, attachment, or body data") or a `Part` index for
/// multipart delivery (§2.2.3.130: for a mailbox attachment "the Part
/// element is a child of the Properties element").
fn render_attachment_properties(
    outcome: &AttachmentFetchOutcome,
    range_requested: bool,
    part_index: Option<u32>,
) -> String {
    let mut xml = String::with_capacity(512 + (outcome.data.len() / 3) * 4);
    xml.push_str("<Properties>");
    let _ = write!(
        xml,
        "<AirSyncBase:ContentType>{}</AirSyncBase:ContentType>",
        xml_escape(&outcome.content_type)
    );
    if let Some(total) = outcome.total_size {
        let _ = write!(xml, "<Total>{}</Total>", total);
    }
    if range_requested {
        // Inclusive last byte per the "m-n" wire format.
        let _ = write!(
            xml,
            "<Range>{}-{}</Range>",
            outcome.window.0,
            outcome.window.1 - 1
        );
    }
    match part_index {
        Some(index) => {
            let _ = write!(xml, "<Part>{}</Part>", index);
        }
        None => {
            xml.push_str("<Data>");
            push_base64(&mut xml, &outcome.data);
            xml.push_str("</Data>");
        }
    }
    xml.push_str("</Properties>");
    xml
}

/// Move the fetched email body's `AirSyncBase:Data` content out of the
/// rendered XML so it can travel as a raw binary part of a multipart
/// ItemOperations response ([MS-ASCMD] §2.2.1.10.1, §2.2.3.130: the Part
/// element "replaces the Data element … as a child of the
/// airsyncbase:Body element").
///
/// Returns the XML with the Body's `Data` replaced by `<Part>n</Part>`
/// plus the unescaped body content for the binary part. `None` means the
/// properties carry no inline body Data (withheld or empty), in which case
/// they are emitted unchanged.
fn extract_body_for_multipart(properties: &str, part_index: u32) -> Option<(String, String)> {
    const OPEN: &str = "<AirSyncBase:Body>";
    const DATA_OPEN: &str = "<AirSyncBase:Data>";
    const DATA_CLOSE: &str = "</AirSyncBase:Data>";
    let body_start = properties.find(OPEN)? + OPEN.len();
    let data_open = properties[body_start..].find(DATA_OPEN)? + body_start;
    let data_close = properties[data_open..].find(DATA_CLOSE)? + data_open;
    let escaped = &properties[data_open + DATA_OPEN.len()..data_close];
    // The renderer emitted XML-escaped character data ([MS-ASDTYPE] §2.3);
    // the binary part carries the raw characters ([MS-ASCMD] §4.10.5.2).
    let mut raw = String::with_capacity(escaped.len());
    let mut chars = escaped.char_indices();
    while let Some((i, c)) = chars.next() {
        if c != '&' {
            raw.push(c);
            continue;
        }
        let rest = &escaped[i + 1..];
        let semi = rest.find(';')?;
        let replacement = crate::util::resolve_xml_reference_strict(&rest[..semi])?;
        raw.push_str(&replacement);
        for _ in 0..semi + 1 {
            chars.next();
        }
    }
    let mut out =
        String::with_capacity(properties.len() + 16 - (data_close - data_open - DATA_OPEN.len()));
    out.push_str(&properties[..data_open]);
    let _ = write!(out, "<Part>{}</Part>", part_index);
    out.push_str(&properties[data_close + DATA_CLOSE.len()..]);
    Some((out, raw))
}

/// Assemble a multipart ItemOperations response body per [MS-ASCMD]
/// §2.2.1.10.1.1: `PartsCount` (4 bytes, little-endian), one `PartMetaData`
/// (§2.2.1.10.1.1.1: `Offset` + `Length`, 4 bytes each, little-endian) per
/// part, then the parts themselves — part 0 is the WBXML, subsequent parts
/// the raw content ([MS-ASCMD] §2.2.1.10.1: "a multipart structure with the
/// WBXML being the first part, and the requested data populating the
/// subsequent parts"). Offsets count from the first byte of the
/// `MultiPartResponse` structure.
fn multipart_item_operations_response(
    wbxml: &Wbxml,
    xml: &str,
    content_parts: Vec<Vec<u8>>,
    request_id: &str,
) -> Response {
    let wbxml_part = match wbxml.encode(xml) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(
                request_id = %request_id,
                error = %e,
                "WBXML encode failed for multipart ItemOperations response"
            );
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE.as_str(), "text/plain; charset=utf-8")],
                format!("WBXML Encode Err: {}", e).into_bytes(),
            )
                .into_response();
        }
    };
    let mut parts = Vec::with_capacity(content_parts.len() + 1);
    parts.push(wbxml_part);
    parts.extend(content_parts);
    let metadata_len = 4 + 8 * parts.len();
    let total_len = metadata_len + parts.iter().map(|p| p.len()).sum::<usize>();
    let Ok(total_len) = u32::try_from(total_len) else {
        tracing::error!(
            request_id = %request_id,
            total_len,
            "Multipart ItemOperations response exceeds the 4-byte PartMetaData offset space"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE.as_str(), "text/plain; charset=utf-8")],
            "Multipart response too large".to_string().into_bytes(),
        )
            .into_response();
    };
    let mut body = Vec::with_capacity(total_len as usize);
    body.extend_from_slice(&(parts.len() as u32).to_le_bytes());
    let mut offset = metadata_len as u32;
    for part in &parts {
        body.extend_from_slice(&offset.to_le_bytes());
        body.extend_from_slice(&(part.len() as u32).to_le_bytes());
        offset += part.len() as u32;
    }
    for part in parts {
        body.extend_from_slice(&part);
    }
    let mut r = (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE.as_str(),
            "application/vnd.ms-sync.multipart",
        )],
        body,
    )
        .into_response();
    inject_common_headers(&mut r, request_id);
    r
}

/// Whether the request asked for multipart content delivery via the
/// `MS-ASAcceptMultiPart` header ([MS-ASHTTP] §2.2.1.1.2.5): "'T' (TRUE)
/// … the client is requesting that the server return content in multipart
/// format. If the header is not present, or is present and set to 'F', the
/// client is requesting that the server return content in inline format."
fn multipart_requested(headers: &HeaderMap) -> bool {
    headers
        .get("MS-ASAcceptMultiPart")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("T"))
}

/// Request-scoped inputs for an `ItemOperations` command ([MS-ASCMD]
/// §2.2.1.10). Grouped so the handler stays under clippy's argument-count
/// threshold (mirrors [`SyncCtx`]/[`FolderCmdCtx`]).
struct ItemOperationsCtx<'a> {
    state: &'a Arc<AppState>,
    username: &'a str,
    password: &'a SecretString,
    xml: &'a str,
    wbxml: &'a Wbxml,
    as_wbxml: bool,
    request_id: &'a str,
    device_id: &'a str,
    multipart: bool,
}

/// One Fetch's request-scoped inputs for resolving a FileReference against
/// either attachment store. Grouped so the resolution stays out of
/// [`handle_item_operations`], which owns request ordering, the
/// `served_content_bytes` budget and multipart part numbering.
struct AttachmentFetchRequest<'a> {
    state: &'a Arc<AppState>,
    username: &'a str,
    password: &'a SecretString,
    owner_lower: &'a str,
    file_ref: &'a str,
    /// The requested window (`Range<u64>` is not `Copy`, hence the clone in the
    /// destructure below).
    byte_range: Option<std::ops::Range<u64>>,
    max_bytes: usize,
}

/// Resolve one `<Fetch>`'s FileReference to attachment bytes, or the
/// [MS-ASCMD] §2.2.3.177.8 status that classifies the failure. The `bool` is
/// true for a gateway-managed (calendar) attachment, which the caller
/// announces with `<AirSync:Class>Calendar</AirSync:Class>`.
async fn resolve_attachment_fetch(
    req: &AttachmentFetchRequest<'_>,
) -> Result<(AttachmentFetchOutcome, bool), u16> {
    let state = req.state;
    let username = req.username;
    let password = req.password;
    let owner_lower = req.owner_lower;
    let file_ref = req.file_ref;
    let byte_range = req.byte_range.clone();
    let max_bytes = req.max_bytes;
    match state
        .attachment_manager
        .get_attachment(owner_lower, file_ref)
        .await
    {
        Ok(Some(attachment)) => {
            // Gateway-managed (calendar) attachment: enforce the
            // parent item's read permission first. Without an
            // owner row the access cannot be established, so the
            // request is denied ([MS-ASCMD] §2.2.3.177.8 status
            // 16, "Access to the resource is denied").
            let item_owner = match state
                .storage
                .get_item_owner(&attachment.parent_item_server_id)
                .await
            {
                Ok(Some(o)) => o,
                Ok(None) => return Err(16),
                Err(e) => {
                    tracing::error!(error = %e, "Failed to get item owner");
                    return Err(3);
                }
            };
            let calendar_folder_id = crate::ews_folders::folder_id_for(
                &item_owner,
                crate::ews_folders::DistinguishedFolder::Calendar,
            );
            let enforcement = PermissionEnforcement::new(&state.storage);
            let perm_ctx = PermissionContext::new(
                username.to_string(),
                item_owner.clone(),
                calendar_folder_id,
            );
            match enforcement.can_read_item(&perm_ctx).await {
                Ok(true) => {}
                Ok(false) => return Err(16),
                Err(e) => {
                    tracing::error!(error = %e, "Permission check failed");
                    return Err(3);
                }
            }
            calendar_attachment_outcome(&attachment, byte_range, max_bytes)
                .map(|outcome| (outcome, true))
        }
        Ok(None) => {
            // Not a gateway-managed attachment: EAS email
            // attachment FileReferences carry the JMAP blobId, so
            // fetch the bytes from the user's own JMAP account.
            let Some(jmap) = state
                .jmap_client
                .clone()
                .filter(|_| state.cfg.email_enabled)
            else {
                // The email backend is unreachable from this
                // deployment: a server-side failure.
                return Err(3);
            };
            handle_email_attachment_fetch(
                &jmap, username, password, file_ref, byte_range, max_bytes,
            )
            .await
            .map(|outcome| (outcome, false))
        }
        Err(e) => {
            tracing::error!(
                "ItemOperations attachment fetch error for {}: {}",
                file_ref,
                e
            );
            // The attachment store itself failed: a server-side
            // failure, not a missing attachment.
            Err(3)
        }
    }
}

/// Destination of an `ItemOperations`/`MoveItems` move resolved to a JMAP
/// target: a distinguished role or a concrete mailbox id.
enum ItemMoveDest {
    Role(&'static str),
    Mailbox(String),
}

/// Resolve a collection id used as a move DESTINATION into a JMAP target.
///
/// `Err(2)` = invalid/unsupported destination (permanent), `Err(3)` = the
/// backend or the folder map could not answer (retryable). Resolution mirrors
/// `handle_move_items`: system ids and role aliases map to roles; a
/// user-created folder maps through the owner-scoped `folder_map`.
async fn resolve_item_move_destination(
    state: &Arc<AppState>,
    username: &str,
    dst_fld_id: &str,
) -> Result<ItemMoveDest, u8> {
    let role = match dst_fld_id {
        "2" => Some("inbox"),
        "3" => Some("drafts"),
        "4" => Some("trash"),
        "5" => Some("sent"),
        "6" => return Err(2), // Outbox is not a real mailbox
        "12" => Some("junk"),
        other => match other.to_ascii_lowercase().as_str() {
            "inbox" => Some("inbox"),
            "drafts" => Some("drafts"),
            "deleteditems" => Some("trash"),
            "sentitems" => Some("sent"),
            "junkemail" => Some("junk"),
            "outbox" => return Err(2),
            _ => None,
        },
    };
    if let Some(role) = role {
        return Ok(ItemMoveDest::Role(role));
    }
    match state.storage.get_folder(username, dst_fld_id).await {
        Ok(Some(row)) if row.backend_kind == "jmap" => Ok(ItemMoveDest::Mailbox(row.backend_id)),
        Ok(_) => Err(2),
        Err(e) => {
            tracing::warn!(
                error = %e,
                dst_fld_id,
                "ItemOperations Move: folder_map lookup failed for the destination"
            );
            Err(3)
        }
    }
}

/// Move one message addressed by `SrcMsgId`/`SrcFldId` to `DstFldId`, reusing
/// the same JMAP move primitives as `MoveItems`. Returns an `ItemOperations`
/// status (§2.2.3.177.8): 1 success, 2 protocol error, 3 server error,
/// 6 object not found.
async fn item_operations_move_one_message(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    src_msg_id: &str,
    src_fld_id: Option<&str>,
    dst_fld_id: &str,
) -> u8 {
    if dst_fld_id.is_empty() {
        return 2;
    }
    if !crate::email::is_email_server_id(src_msg_id) {
        // Calendar/contact items cannot change collection in this gateway.
        return 156;
    }
    let Some(jmap) = state
        .jmap_client
        .as_ref()
        .filter(|_| state.cfg.email_enabled)
    else {
        return 3;
    };
    let account_id = match jmap.get_account_id(username, password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "ItemOperations Move: JMAP account lookup failed");
            return 3;
        }
    };
    let source_mailbox: Option<String> = match src_fld_id.filter(|s| !s.is_empty()) {
        Some(folder) => {
            match eas_mail_collection_mailbox_id(
                state,
                jmap,
                &account_id,
                folder,
                username,
                password,
            )
            .await
            {
                Ok(Some(mb)) => Some(mb),
                Ok(None) => return 6,
                Err(e) => {
                    tracing::warn!(error = %e, folder, "ItemOperations Move: source resolution failed");
                    return 3;
                }
            }
        }
        None => None,
    };
    let dest = match resolve_item_move_destination(state, username, dst_fld_id).await {
        Ok(d) => d,
        Err(status) => return status,
    };
    if let Some(src_mb) = source_mailbox.as_deref() {
        let Some(jmap_id) = crate::email::jmap_id_from_email_server_id(src_msg_id) else {
            return 6;
        };
        match jmap
            .email_mailbox_membership(&account_id, jmap_id, src_mb, username, password)
            .await
        {
            Ok(crate::jmap::EmailMailboxMembership::Member) => {}
            Ok(
                crate::jmap::EmailMailboxMembership::NotMember
                | crate::jmap::EmailMailboxMembership::Absent,
            ) => return 6,
            Err(e) => {
                tracing::warn!(error = %e, "ItemOperations Move: membership check failed");
                return 3;
            }
        }
    }
    let moved = match &dest {
        ItemMoveDest::Role(role) => {
            crate::email::move_email_via_jmap(
                state,
                jmap,
                &account_id,
                src_msg_id,
                role,
                source_mailbox.as_deref(),
                username,
                password,
            )
            .await
        }
        ItemMoveDest::Mailbox(mailbox_id) => {
            crate::email::move_email_to_mailbox_via_jmap(
                state,
                jmap,
                &account_id,
                src_msg_id,
                mailbox_id,
                source_mailbox.as_deref(),
                username,
                password,
            )
            .await
        }
    };
    match moved {
        Ok(_) => 1,
        Err(e) => {
            tracing::error!(error = %e, "ItemOperations Move failed");
            3
        }
    }
}

/// Render one `ItemOperations` `<Move>` response element (§2.2.3.117.1).
async fn item_operations_move_response(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    mv: &ItemOperationsMove,
) -> String {
    let conversation_echo = mv
        .conversation_id
        .as_deref()
        .map(|c| format!("<ConversationId>{}</ConversationId>", xml_escape(c)))
        .unwrap_or_default();
    let status = if let Some(src) = mv.src_msg_id.as_deref().filter(|s| !s.is_empty()) {
        item_operations_move_one_message(
            state,
            username,
            password,
            src,
            mv.src_fld_id.as_deref(),
            &mv.dst_fld_id,
        )
        .await
    } else if mv.conversation_id.is_some() {
        // The EAS ConversationId is a one-way GUID over the JMAP thread id
        // (see `email::conversation_id_bytes`), so a conversation move cannot
        // be reversed into a message set. Answer "action not supported"
        // instead of a false success or an HTTP 400.
        tracing::warn!(
            "ItemOperations Move by ConversationId is not supported; item left in place"
        );
        156
    } else {
        2
    };
    format!("<Move>{conversation_echo}<Status>{status}</Status></Move>")
}

/// Empty every message in a JMAP mailbox, paging until it drains. Returns the
/// number of messages the server confirmed destroyed.
async fn empty_jmap_mailbox(
    jmap: &JmapClient,
    account_id: &str,
    mailbox_id: &str,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<usize> {
    const PAGE: u64 = 500;
    const MAX_PASSES: usize = 10_000;
    let mut destroyed = 0usize;
    for _ in 0..MAX_PASSES {
        let ids = jmap
            .query_email_ids(crate::jmap::QueryEmailsParams {
                account_id,
                filter: Some(serde_json::json!({ "inMailbox": mailbox_id })),
                sort: None,
                position: 0,
                limit: PAGE,
                anchor: None,
                anchor_offset: 0,
                username,
                password,
            })
            .await?;
        if ids.is_empty() {
            return Ok(destroyed);
        }
        let n = jmap
            .destroy_emails(account_id, &ids, username, password)
            .await?;
        destroyed += n;
        if n == 0 {
            // The server refused every id; stop rather than loop forever.
            return Ok(destroyed);
        }
    }
    Ok(destroyed)
}

/// Collect every descendant mailbox of `root` (deepest-first) from a flat
/// `Mailbox/get` list, so a subtree destroy never hits `mailboxHasChild`.
fn descendant_mailboxes_deepest_first(
    mailboxes: &[crate::jmap::JmapMailbox],
    root: &str,
) -> Vec<String> {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for mb in mailboxes {
        if let (Some(id), Some(parent)) = (mb.id.as_deref(), mb.parent_id.as_deref()) {
            children.entry(parent).or_default().push(id);
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<&str> = children.get(root).cloned().unwrap_or_default();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        out.push(id.to_string());
        if let Some(kids) = children.get(id) {
            stack.extend(kids.iter().copied());
        }
    }
    out.reverse();
    out
}

/// Empty one folder and, when requested, delete its subfolders. Returns an
/// `ItemOperations` status (§2.2.3.177.8): 1 success, 3 server error,
/// 17 partial success.
async fn empty_eas_folder(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    collection_id: &str,
    delete_subfolders: bool,
) -> u8 {
    let Some(jmap) = state
        .jmap_client
        .as_ref()
        .filter(|_| state.cfg.email_enabled)
    else {
        return 3;
    };
    let account_id = match jmap.get_account_id(username, password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(error = %e, "ItemOperations EmptyFolderContents: account lookup failed");
            return 3;
        }
    };
    let mailbox_id = match eas_mail_collection_mailbox_id(
        state,
        jmap,
        &account_id,
        collection_id,
        username,
        password,
    )
    .await
    {
        Ok(Some(mb)) => mb,
        Ok(None) => return 3,
        Err(e) => {
            tracing::warn!(error = %e, collection_id, "EmptyFolderContents: collection resolution failed");
            return 3;
        }
    };
    if let Err(e) = empty_jmap_mailbox(jmap, &account_id, &mailbox_id, username, password).await {
        tracing::error!(error = %e, "EmptyFolderContents: message deletion failed");
        return 3;
    }
    if !delete_subfolders {
        return 1;
    }
    let mailboxes = match jmap.query_all_mailboxes(username, password).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(error = %e, "EmptyFolderContents: mailbox enumeration failed");
            return 3;
        }
    };
    let mut partial = false;
    for id in descendant_mailboxes_deepest_first(&mailboxes.mailboxes, &mailbox_id) {
        match jmap
            .destroy_mailbox(&account_id, &id, true, username, password)
            .await
        {
            Ok(outcome) if outcome.is_gone() => {}
            // Not gone (refused) leaves the mailbox behind: report partial.
            Ok(_) => partial = true,
            Err(e) => {
                tracing::error!(error = %e, mailbox_id = %id, "EmptyFolderContents: subfolder destroy failed");
                return 3;
            }
        }
    }
    if partial { 17 } else { 1 }
}

/// Render one `ItemOperations` `<EmptyFolderContents>` response element
/// (§2.2.3.58, §4.14.4.2 example order: Status then airsync:CollectionId).
async fn item_operations_empty_response(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    ef: &ItemOperationsEmptyFolder,
) -> String {
    if ef.collection_id.is_empty() {
        return "<EmptyFolderContents><Status>2</Status></EmptyFolderContents>".to_string();
    }
    let status = empty_eas_folder(
        state,
        username,
        password,
        &ef.collection_id,
        ef.delete_subfolders,
    )
    .await;
    format!(
        "<EmptyFolderContents><Status>{status}</Status><AirSync:CollectionId>{}</AirSync:CollectionId></EmptyFolderContents>",
        xml_escape(&ef.collection_id)
    )
}

async fn handle_item_operations(ctx: &ItemOperationsCtx<'_>) -> Response {
    let ItemOperationsCtx {
        state,
        username,
        password,
        xml,
        wbxml,
        as_wbxml,
        request_id,
        device_id,
        multipart,
    } = *ctx;
    let fetches = parse_item_operations_fetches(xml);
    let moves = parse_item_operations_moves(xml);
    let empty_folders = parse_item_operations_empty_folders(xml);
    if fetches.is_empty() && moves.is_empty() && empty_folders.is_empty() {
        // [MS-ASCMD] §2.2.3.177.8 status 2 (protocol error): a recognised
        // operation is required. Answer WBXML/XML with a Status instead of an
        // HTTP 400 so the client can display a meaningful error (§11).
        let response = r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:"><Status>2</Status></ItemOperations>"#;
        return xml_or_wbxml_response(wbxml, as_wbxml, response, request_id);
    }
    let caldav = if fetches.is_empty() {
        None
    } else {
        match state.caldav() {
            Ok(c) => Some(c),
            Err(e) => {
                return bad_request_response(
                    request_id,
                    &format!("CalDAV client unavailable: {e}"),
                );
            }
        }
    };
    let owner_lower = crate::util::normalize_email(username);
    let mut responses = String::new();
    // Binary parts of the multipart response ([MS-ASCMD] §2.2.1.10.1);
    // part n+1 holds the content the WBXML's <Part>n</Part> references.
    let mut content_parts: Vec<Vec<u8>> = Vec::new();
    // The same configured attachment budget caps both a single Fetch and
    // the cumulative content bytes one ItemOperations response may carry
    // ([MS-ASCMD] §2.2.3.67: "Multiple fetch operations can be included
    // within one ItemOperations request", so the per-request total needs a
    // bound of its own — the request-body limit only bounds the Fetch
    // *addresses*, not the attachment data each one materializes). A Fetch
    // that would overflow the remainder is answered per
    // [MS-ASCMD] §2.2.3.177.8 status 11 ("The requested data size is too
    // large", Item scope) while the remaining Fetches still execute in
    // request order.
    let attachment_budget = state.cfg.max_attachment_bytes();
    let mut served_content_bytes: usize = 0;
    for fetch in fetches {
        let store = if fetch.store.is_empty() {
            "Mailbox".to_string()
        } else {
            fetch.store
        };
        let collection_id = fetch.collection_id.unwrap_or_else(|| "1".to_string());
        // Address echo for the response Fetch per the §2.2.3.67.1 child
        // table: airsyncbase:FileReference, or airsync:CollectionId with
        // airsync:ServerId, or airsync:CollectionId with search:LongId —
        // whichever form the request addressed the Fetch with.
        let address_xml = if let Some(fr) = fetch.file_reference.as_deref() {
            format!(
                "<AirSyncBase:FileReference>{}</AirSyncBase:FileReference>",
                xml_escape(fr)
            )
        } else if let Some(sid) = fetch.server_id.as_deref() {
            format!(
                "<AirSync:CollectionId>{}</AirSync:CollectionId><AirSync:ServerId>{}</AirSync:ServerId>",
                xml_escape(&collection_id),
                xml_escape(sid)
            )
        } else if let Some(lid) = fetch.long_id.as_deref() {
            format!(
                "<AirSync:CollectionId>{}</AirSync:CollectionId><Search:LongId>{}</Search:LongId>",
                xml_escape(&collection_id),
                xml_escape(lid)
            )
        } else {
            String::new()
        };

        // [MS-ASCMD] §2.2.3.178.2: the only valid Store values are
        // "Mailbox" and "Document Library"; this gateway has no document
        // library backend, so anything but Mailbox is answered with
        // §2.2.3.177.8 status 9 ("The store is unknown or unsupported").
        if !store.eq_ignore_ascii_case("Mailbox") {
            responses.push_str(&item_operations_fetch_error_xml(&address_xml, 9));
            continue;
        }

        // [MS-ASCMD] §2.2.3.125.6: a Fetch without its own <Options> reuses
        // the sticky block the previous Sync request established for this
        // device-scoped collection.
        let resolved_fetch_options = item_operations_sticky_options(
            state,
            username,
            &collection_id,
            device_id,
            fetch.options.clone(),
        )
        .await;

        if let Some(file_ref) = fetch.file_reference.as_deref() {
            // [MS-ASCMD] §2.2.3.143.2: "If the airsyncbase:FileReference
            // element is present in the request, then the Range element is
            // the only valid child element of the Options element." Any
            // other option is rejected per §2.2.3.125.3 with status 2
            // ("If the client specifies an option that is invalid for the
            // parent element, the server returns a Status element value
            // of 2").
            if let Some(options) = &fetch.options
                && options.is_meaningful()
            {
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 2));
                continue;
            }
            // A present-but-malformed Range is a byte-range violation:
            // status 8 ("The byte-range is invalid or too large").
            let byte_range = match fetch.byte_range.as_deref() {
                Some(raw) => match parse_item_operations_byte_range(raw) {
                    Some(r) => Some(r),
                    None => {
                        tracing::debug!(range = %raw, "ItemOperations: malformed Range value");
                        responses.push_str(&item_operations_fetch_error_xml(&address_xml, 8));
                        continue;
                    }
                },
                None => None,
            };
            let range_requested = byte_range.is_some();
            let max_bytes = attachment_budget;

            // The attachment bytes come from one of two stores, selected by
            // the FileReference itself: gateway-managed calendar attachments
            // live in the gateway's SQLite store, everything else is a JMAP
            // blobId fetched from the user's own account. Both funnel into
            // the same window slicing and the same response renderer; only
            // the byte source and the failure classification differ.
            // The attachment bytes come from one of two stores, selected by
            // the FileReference itself: gateway-managed calendar attachments
            // live in the gateway's SQLite store, everything else is a JMAP
            // blobId fetched from the user's own account. Both funnel into the
            // same window slicing and the same response renderer; only the
            // byte source and the failure classification differ.
            let outcome = resolve_attachment_fetch(&AttachmentFetchRequest {
                state,
                username,
                password,
                owner_lower: &owner_lower,
                file_ref,
                byte_range,
                max_bytes,
            })
            .await;

            match outcome {
                Ok((mut outcome, is_calendar)) => {
                    // The cumulative per-request budget: a single Fetch is
                    // already capped at `attachment_budget` by the outcome
                    // itself, so this only trips once earlier Fetches of the
                    // same request have consumed the remainder — exactly the
                    // status 11 case ("The requested data size is too large",
                    // Item scope, [MS-ASCMD] §2.2.3.177.8).
                    if served_content_bytes.saturating_add(outcome.data.len()) > attachment_budget {
                        tracing::debug!(
                            served_bytes = served_content_bytes,
                            fetch_bytes = outcome.data.len(),
                            budget = attachment_budget,
                            "ItemOperations: per-request attachment budget exhausted"
                        );
                        responses.push_str(&item_operations_fetch_error_xml(&address_xml, 11));
                        continue;
                    }
                    served_content_bytes += outcome.data.len();
                    // [MS-ASCMD] §2.2.3.177.8: 17 = "Partial success; a
                    // Fetch … operation completed partially" — the served
                    // window hit EOF before covering the requested range.
                    let status = if outcome.complete { 1 } else { 17 };
                    let part_index = if multipart {
                        // The raw bytes move into the binary part; the WBXML
                        // references them by index via <Part>.
                        content_parts.push(std::mem::take(&mut outcome.data));
                        Some(content_parts.len() as u32)
                    } else {
                        None
                    };
                    let properties =
                        render_attachment_properties(&outcome, range_requested, part_index);
                    // The §4.10.4.4 whole-attachment example carries no
                    // airsync:Class; the gateway keeps announcing Calendar
                    // ([MS-ASCMD] §2.2.3.27.3) for its own managed
                    // attachments so clients can tell the two stores apart.
                    let class_xml = if is_calendar {
                        "<AirSync:Class>Calendar</AirSync:Class>"
                    } else {
                        ""
                    };
                    let _ = write!(
                        responses,
                        "<Fetch><Status>{}</Status>{}{}{}</Fetch>",
                        status, address_xml, class_xml, properties
                    );
                }
                Err(status) => {
                    responses.push_str(&item_operations_fetch_error_xml(&address_xml, status));
                }
            }
            continue;
        }

        let Some(server_id) = fetch.server_id.or(fetch.long_id) else {
            // [MS-ASCMD] §2.2.3.177.8: 2 = "Protocol error - protocol
            // violation/XML validation error" — a Fetch with neither
            // ServerId nor LongId nor FileReference violates the schema.
            responses.push_str(&item_operations_fetch_error_xml(&address_xml, 2));
            continue;
        };

        // Email items live in the JMAP backend; calendar items below go
        // through the CalDAV/JMAP-calendar store. Splitting on the
        // server-id prefix keeps each backend on its own fetch path.
        if crate::email::is_email_server_id(&server_id) {
            let properties = match handle_email_item_fetch(
                state,
                username,
                password,
                &resolved_fetch_options,
                &server_id,
            )
            .await
            {
                Ok(props) => props,
                Err(status) => {
                    responses.push_str(&item_operations_fetch_error_xml(&address_xml, status));
                    continue;
                }
            };
            // In multipart mode the negotiated body travels as a raw
            // binary part referenced by <Part> ([MS-ASCMD] §2.2.1.10.1,
            // §2.2.3.130); without inline body data the properties stay
            // as rendered. The part bytes count against the same
            // per-request budget as attachment windows; a body that would
            // overflow the remainder is answered with status 11 instead
            // ([MS-ASCMD] §2.2.3.177.8, Item scope). The first Fetch of a
            // request is never rejected here: its own negotiated
            // preferences ([MS-ASCMD] §2.2.3.125.4) govern its size.
            let properties = if multipart {
                match extract_body_for_multipart(&properties, content_parts.len() as u32 + 1) {
                    Some((xml_without_data, raw_body)) => {
                        if served_content_bytes > 0
                            && served_content_bytes.saturating_add(raw_body.len())
                                > attachment_budget
                        {
                            tracing::debug!(
                                served_bytes = served_content_bytes,
                                body_bytes = raw_body.len(),
                                budget = attachment_budget,
                                "ItemOperations: per-request content budget exhausted"
                            );
                            responses.push_str(&item_operations_fetch_error_xml(&address_xml, 11));
                            continue;
                        }
                        served_content_bytes += raw_body.len();
                        content_parts.push(raw_body.into_bytes());
                        xml_without_data
                    }
                    None => properties,
                }
            } else {
                properties
            };
            let _ = write!(
                responses,
                "<Fetch><Status>1</Status>{}<AirSync:Class>Email</AirSync:Class><Properties>{}</Properties></Fetch>",
                address_xml, properties
            );
            continue;
        }

        match state.storage.get_item_owner(&server_id).await {
            Ok(None) => {
                // [MS-ASCMD] §2.2.3.177.8: 6 = "The object was not found".
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 6));
                continue;
            }
            Err(e) => {
                tracing::error!("Failed to lookup item owner for {}: {}", server_id, e);
                // [MS-ASCMD] §2.2.3.177.8: 3 = "Server error".
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 3));
                continue;
            }
            _ => {}
        };

        let calendar_folder_id = crate::ews_folders::folder_id_for(
            &owner_lower,
            crate::ews_folders::DistinguishedFolder::Calendar,
        );
        let enforcement = PermissionEnforcement::new(&state.storage);
        let perm_ctx = PermissionContext::new(
            username.to_string(),
            owner_lower.to_string(),
            calendar_folder_id.clone(),
        );
        match enforcement.can_read_item(&perm_ctx).await {
            Ok(true) => {}
            Ok(false) => {
                // [MS-ASCMD] §2.2.3.177.8: 16 = "Access to the resource is
                // denied" (4 is the document-library URI code).
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 16));
                continue;
            }
            Err(e) => {
                tracing::error!("Permission check failed for item {}: {}", server_id, e);
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 3));
                continue;
            }
        }

        let lookup = match state
            .storage
            .get_ews_item_by_server_id(&owner_lower, &server_id)
            .await
        {
            Ok(Some(row)) => row,
            _ => {
                // [MS-ASCMD] §2.2.3.177.8: 6 = "The object was not found".
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 6));
                continue;
            }
        };

        // Try JMAP Calendar first if enabled and item is JMAP-backed
        let mut jmap_ics: Option<String> = None;
        if state.cfg.prefer_jmap_calendar
            && let Some(jmap) = &state.jmap_client
            && lookup.resource_href.starts_with("jmap://")
        {
            // Parse: jmap://calendar/{account_id}/{event_id}
            let after = lookup.resource_href.trim_start_matches("jmap://calendar/");
            let parts: Vec<&str> = after.split('/').collect();
            if parts.len() == 2 {
                let account_id = parts[0];
                let event_id = parts[1];
                match jmap
                    .get_calendar_event(account_id, event_id, &owner_lower, password)
                    .await
                {
                    Ok((ics, _event_id, _etag)) => {
                        jmap_ics = Some(ics);
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, "ItemOperations: JMAP fetch failed, falling back to CalDAV");
                    }
                }
            }
        }

        // Fetch from CalDAV if JMAP didn't yield data
        let (ics, _etag) = if let Some(ics) = jmap_ics {
            (ics, None)
        } else {
            // The CalDAV client is resolved above whenever `fetches` is
            // non-empty; a None here is impossible but handled as a server
            // error rather than an unwrap.
            let Some(caldav) = caldav.as_ref() else {
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 3));
                continue;
            };
            let get_future = caldav.get_event(
                &lookup.resource_href,
                &owner_lower,
                password.expose_secret(),
            );
            let Ok(Ok((ics, etag))) = timeout(CALDAV_TIMEOUT, get_future).await else {
                // [MS-ASCMD] §2.2.3.177.8: 3 = "Server error".
                responses.push_str(&item_operations_fetch_error_xml(&address_xml, 3));
                continue;
            };
            (ics, etag)
        };
        let Some(item) = parse_ics_event(&ics) else {
            // [MS-ASCMD] §2.2.3.177.8: 14 = "Mailbox fetch
            // provider - the item failed conversion".
            responses.push_str(&item_operations_fetch_error_xml(&address_xml, 14));
            continue;
        };
        let mut app_data =
            sync::render_calendar_app_data_with_options(&item, &resolved_fetch_options);
        if let Ok(att_list) = state
            .attachment_manager
            .get_attachments_for_item(&owner_lower, &server_id)
            .await
            && !att_list.is_empty()
        {
            let summaries: Vec<_> = att_list.iter().map(|a| a.to_eas_summary()).collect();
            app_data.push_str(&crate::attachment::render_eas_attachments_xml(&summaries));
        }
        let _ = write!(
            responses,
            "<Fetch><Status>1</Status>{}<AirSync:Class>Calendar</AirSync:Class><Properties>{}</Properties></Fetch>",
            address_xml, app_data
        );
    }
    // [MS-ASCMD] §2.2.3.117.1/§2.2.3.58: Move and EmptyFolderContents are
    // legal siblings of Fetch inside the single <Response> element.
    for mv in &moves {
        responses.push_str(&item_operations_move_response(state, username, password, mv).await);
    }
    for ef in &empty_folders {
        responses.push_str(&item_operations_empty_response(state, username, password, ef).await);
    }
    let response = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSync="AirSync:" xmlns:Search="Search:" xmlns:Calendar="Calendar:" xmlns:AirSyncBase="AirSyncBase:"><Status>1</Status><Response>{}</Response></ItemOperations>"#,
        responses
    );
    // [MS-ASHTTP] §2.2.1.1.2.5: a request carrying
    // `MS-ASAcceptMultiPart: T` gets the WBXML as part 0 and every fetched
    // binary payload as a raw part, instead of base64-inflated inline
    // content; without the header the response stays inline
    // ([MS-ASCMD] §2.2.1.10.1).
    if multipart {
        multipart_item_operations_response(wbxml, &response, content_parts, request_id)
    } else {
        xml_or_wbxml_response(wbxml, as_wbxml, &response, request_id)
    }
}

/// Resolve an EAS email collection id (system id, role alias, or a
/// user-created folder's ServerId) to the JMAP mailbox id backing it.
///
/// `Ok(None)` = a collection with no JMAP mailbox (Outbox, or a non-mail
/// folder); `Err` = the backend or storage could not answer, which is a
/// retryable condition and must never be read as "no such folder".
async fn eas_mail_collection_mailbox_id(
    state: &Arc<AppState>,
    jmap: &Arc<crate::jmap::JmapClient>,
    account_id: &str,
    collection_id: &str,
    username: &str,
    password: &SecretString,
) -> anyhow::Result<Option<String>> {
    let role = match collection_id {
        "2" => Some("inbox"),
        "3" => Some("drafts"),
        "4" => Some("trash"),
        "5" => Some("sent"),
        "12" => Some("junk"),
        "6" => return Ok(None),
        other => match other.to_ascii_lowercase().as_str() {
            "inbox" => Some("inbox"),
            "drafts" => Some("drafts"),
            "deleteditems" => Some("trash"),
            "sentitems" => Some("sent"),
            "junkemail" => Some("junk"),
            "outbox" => return Ok(None),
            _ => None,
        },
    };
    if let Some(role) = role {
        let ids = jmap
            .get_mailbox_ids_for_role(account_id, role, username, password)
            .await?;
        return Ok(ids.into_iter().next());
    }
    match state.storage.get_folder(username, collection_id).await? {
        Some(row) if row.backend_kind == "jmap" => Ok(Some(row.backend_id)),
        // A mapped non-mail folder (a CalDAV calendar collection).
        Some(_) => Ok(None),
        // A user-created mail folder's EAS ServerId IS its JMAP mailbox id
        // (FolderCreate returns it), so an unmapped id is still a candidate;
        // the membership check below rejects it if nothing matches.
        None => Ok(Some(collection_id.to_string())),
    }
}

/// Handle EAS MoveItems command.
///
/// Moves items between folders. Supports email (via JMAP) and calendar (within default calendar).
/// If the destination is not supported, returns an appropriate error status.
async fn handle_move_items(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    // Parse the MoveItems XML to extract each <Move> element
    let doc = match Document::parse(xml) {
        Ok(d) => d,
        Err(e) => {
            tracing::debug!(request_id = %request_id, "Failed to parse MoveItems XML: {}", e);
            return bad_request_response(request_id, "Invalid MoveItems XML");
        }
    };

    let mut responses = String::new();
    let mut overall_status = 1u8; // Success by default; any failure sets to failure and continues

    // Iterate over Move elements under MoveItems (any namespace prefix)
    for move_elem in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Move")
    {
        let src_msg_id = move_elem
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "SrcMsgId")
            .and_then(|n| n.text())
            .map(String::from)
            .unwrap_or_default();
        let dst_fld_id = move_elem
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "DstFldId")
            .and_then(|n| n.text())
            .map(String::from)
            .unwrap_or_default();
        let src_fld_id = move_elem
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "SrcFldId")
            .and_then(|n| n.text())
            .map(String::from);

        if src_msg_id.is_empty() || dst_fld_id.is_empty() {
            // [MS-ASCMD] §2.2.3.177.10: 1 = invalid source Item ID,
            // 2 = invalid destination collection ID. A malformed request is
            // item-scoped, not "the source and destination are the same" (4).
            overall_status = if src_msg_id.is_empty() { 1 } else { 2 };
            let _ = write!(
                responses,
                r#"<Response><SrcMsgId>{}</SrcMsgId><Status>{}</Status></Response>"#,
                xml_escape(&src_msg_id),
                overall_status
            );
            continue;
        }

        // Determine item type by server ID prefix
        let is_email = crate::email::is_email_server_id(&src_msg_id);

        // For email, move via JMAP
        if is_email {
            if !state.email_available() {
                overall_status = 5; // ErrorInvalidRequest?
                let _ = write!(
                    responses,
                    r#"<Response><SrcMsgId>{}</SrcMsgId><Status>{}</Status></Response>"#,
                    xml_escape(&src_msg_id),
                    overall_status
                );
                continue;
            }

            // Map destination folder CollectionId to a JMAP destination. System
            // ids / role aliases resolve to a role; anything else may be a
            // user-created mail folder whose EAS ServerId IS the JMAP mailbox id
            // (returned by FolderCreate), which has no role — resolve it through
            // the owner-scoped `folder_map` so mail can be moved into it.
            enum MoveDest<'a> {
                Role(&'a str),
                Mailbox(String),
            }
            let target: MoveDest = match dst_fld_id.as_str() {
                "2" => MoveDest::Role("inbox"),
                "3" => MoveDest::Role("drafts"),
                "4" => MoveDest::Role("trash"),
                "5" => MoveDest::Role("sent"),
                "6" => {
                    // Outbox is not a real mailbox: an invalid destination
                    // collection ID is status 2, not 4 ("source and destination
                    // are the same").
                    let _ = write!(
                        responses,
                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>2</Status></Response>"#,
                        xml_escape(&src_msg_id)
                    );
                    continue;
                }
                "12" => MoveDest::Role("junk"),
                other => {
                    // Distinguished-folder aliases, or a user-created folder.
                    let alias = match other.to_ascii_lowercase().as_str() {
                        "inbox" => Some("inbox"),
                        "drafts" => Some("drafts"),
                        "deleteditems" => Some("trash"),
                        "sentitems" => Some("sent"),
                        "junkemail" => Some("junk"),
                        _ => None,
                    };
                    match alias {
                        Some(role) => MoveDest::Role(role),
                        None => {
                            // Resolve a user-created mail folder via `folder_map`.
                            // A read failure is a transient condition (status 7,
                            // retry), never "no such folder" (status 2).
                            match state.storage.get_folder(username, other).await {
                                Ok(Some(row)) if row.backend_kind == "jmap" => {
                                    MoveDest::Mailbox(row.backend_id)
                                }
                                Ok(_) => {
                                    // The destination folder exists but has no
                                    // JMAP mapping: the item is not movable to
                                    // it under this collection.
                                    let _ = write!(
                                        responses,
                                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>2</Status></Response>"#,
                                        xml_escape(&src_msg_id)
                                    );
                                    continue;
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        error = %e,
                                        dst_fld_id = %dst_fld_id,
                                        "MoveItems: folder_map lookup failed for the destination"
                                    );
                                    let _ = write!(
                                        responses,
                                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>7</Status></Response>"#,
                                        xml_escape(&src_msg_id)
                                    );
                                    continue;
                                }
                            }
                        }
                    }
                }
            };

            // Get JMAP client and account ID. Both failures are transient
            // server conditions: status 7 ("Retry the MoveItems command").
            let Some(jmap) = state.jmap_client.as_ref() else {
                let _ = write!(
                    responses,
                    r#"<Response><SrcMsgId>{}</SrcMsgId><Status>7</Status></Response>"#,
                    xml_escape(&src_msg_id)
                );
                continue;
            };

            let account_id = match jmap.get_account_id(username, password).await {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!(error = %e, "MoveItems: failed to get JMAP account ID");
                    let _ = write!(
                        responses,
                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>7</Status></Response>"#,
                        xml_escape(&src_msg_id)
                    );
                    continue;
                }
            };

            // [MS-ASCMD] §2.2.3.177.10 status 1: the SrcMsgId must currently
            // belong to the SrcFldId collection ("the item … has been previously
            // moved out of the folder"). Without this check a stale <Move> from
            // folder A would relocate a message that now lives in folder B. The
            // source collection is validated with the same owner-scoped mapping
            // used for the destination; an unreadable mapping or a failed
            // membership probe is transient (status 7), a confirmed absence or
            // non-membership is status 1. A request that omits SrcFldId (not
            // schema-valid, but harmless to accept) skips the check.
            // [MS-ASCMD] §2.2.3.117 (`Move`): `SrcFldId` is REQUIRED. Without it
            // the move helper would rewrite the message's whole membership set
            // instead of removing exactly the named source, so the request is
            // rejected before anything is touched (status 5, invalid request).
            let Some(src_folder_id) = src_fld_id.as_deref().filter(|s| !s.is_empty()) else {
                let _ = write!(
                    responses,
                    r#"<Response><SrcMsgId>{}</SrcMsgId><Status>5</Status></Response>"#,
                    xml_escape(&src_msg_id)
                );
                continue;
            };
            let source_mailbox: Option<String> = match eas_mail_collection_mailbox_id(
                state,
                jmap,
                &account_id,
                src_folder_id,
                username,
                password,
            )
            .await
            {
                Ok(Some(mb)) => Some(mb),
                Ok(None) => {
                    let _ = write!(
                        responses,
                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>1</Status></Response>"#,
                        xml_escape(&src_msg_id)
                    );
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        src_fld_id = %src_folder_id,
                        "MoveItems: source collection resolution failed"
                    );
                    let _ = write!(
                        responses,
                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>7</Status></Response>"#,
                        xml_escape(&src_msg_id)
                    );
                    continue;
                }
            };
            // [MS-ASCMD] §2.2.3.177.10 status 4: source and destination are the
            // SAME collection. The identity is the CONCRETE JMAP mailbox id, not
            // the wire string: a system alias ("2", "inbox") and the backend id
            // name the same folder, and JMAP ids are opaque (case-SENSITIVE), so
            // a raw string comparison is both too lenient and too strict.
            // The destination role is resolved HERE so its two failure modes are
            // distinct: a role the account does not have is an invalid
            // destination (status 2, permanent), while a failed lookup is a
            // transient server condition (status 7, retry). Flattening the error
            // to `None` would let a backend outage be reported as a bad request.
            let dest_mailbox: Option<String> = match &target {
                MoveDest::Mailbox(mb) => Some(mb.clone()),
                MoveDest::Role(role) => {
                    match jmap
                        .get_mailbox_ids_for_role(&account_id, role, username, password)
                        .await
                    {
                        Ok(ids) => match ids.into_iter().next() {
                            Some(id) => Some(id),
                            None => {
                                let _ = write!(
                                    responses,
                                    r#"<Response><SrcMsgId>{}</SrcMsgId><Status>2</Status></Response>"#,
                                    xml_escape(&src_msg_id)
                                );
                                continue;
                            }
                        },
                        Err(e) => {
                            tracing::warn!(
                                error = %e,
                                role = %role,
                                "MoveItems: destination role resolution failed"
                            );
                            let _ = write!(
                                responses,
                                r#"<Response><SrcMsgId>{}</SrcMsgId><Status>7</Status></Response>"#,
                                xml_escape(&src_msg_id)
                            );
                            continue;
                        }
                    }
                }
            };
            if let (Some(src_mb), Some(dst_mb)) =
                (source_mailbox.as_deref(), dest_mailbox.as_deref())
                && src_mb == dst_mb
            {
                let _ = write!(
                    responses,
                    r#"<Response><SrcMsgId>{}</SrcMsgId><Status>4</Status></Response>"#,
                    xml_escape(&src_msg_id)
                );
                continue;
            }

            if let Some(src_mb) = source_mailbox.as_deref() {
                let Some(jmap_id) = crate::email::jmap_id_from_email_server_id(&src_msg_id) else {
                    let _ = write!(
                        responses,
                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>1</Status></Response>"#,
                        xml_escape(&src_msg_id)
                    );
                    continue;
                };
                match jmap
                    .email_mailbox_membership(&account_id, jmap_id, src_mb, username, password)
                    .await
                {
                    Ok(crate::jmap::EmailMailboxMembership::Member) => {}
                    Ok(
                        crate::jmap::EmailMailboxMembership::NotMember
                        | crate::jmap::EmailMailboxMembership::Absent,
                    ) => {
                        let _ = write!(
                            responses,
                            r#"<Response><SrcMsgId>{}</SrcMsgId><Status>1</Status></Response>"#,
                            xml_escape(&src_msg_id)
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            src_msg_id = %src_msg_id,
                            "MoveItems: source membership check failed"
                        );
                        let _ = write!(
                            responses,
                            r#"<Response><SrcMsgId>{}</SrcMsgId><Status>7</Status></Response>"#,
                            xml_escape(&src_msg_id)
                        );
                        continue;
                    }
                }
            }

            // Perform the move
            let move_result = match &target {
                MoveDest::Role(role) => {
                    crate::email::move_email_via_jmap(
                        state,
                        jmap,
                        &account_id,
                        &src_msg_id,
                        role,
                        source_mailbox.as_deref(),
                        username,
                        password,
                    )
                    .await
                }
                MoveDest::Mailbox(mailbox_id) => {
                    crate::email::move_email_to_mailbox_via_jmap(
                        state,
                        jmap,
                        &account_id,
                        &src_msg_id,
                        mailbox_id,
                        source_mailbox.as_deref(),
                        username,
                        password,
                    )
                    .await
                }
            };
            match move_result {
                Ok(_new_change_key) => {
                    // Success: [MS-ASCMD] §6.28 MoveItems Response requires
                    // <Response><SrcMsgId/><Status/><DstMsgId/></Response>.
                    // Status 3 = success ([MS-ASCMD] §2.2.3.177.8); Status 1
                    // means invalid source folder. Return Status 3 and
                    // preserve DstMsgId.
                    let _ = write!(
                        responses,
                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>3</Status><DstMsgId>{}</DstMsgId></Response>"#,
                        xml_escape(&src_msg_id),
                        xml_escape(&src_msg_id) // DstMsgId equals moved item id
                    );
                }
                Err(e) => {
                    tracing::error!(error = %e, "MoveItems email move failed");
                    // [MS-ASCMD] §2.2.3.177.10 status 7: a transient server
                    // condition ("Retry the MoveItems command"). 8 is not a
                    // MoveItems status at all.
                    let _ = write!(
                        responses,
                        r#"<Response><SrcMsgId>{}</SrcMsgId><Status>7</Status></Response>"#,
                        xml_escape(&src_msg_id)
                    );
                }
            }
        } else {
            // Calendar item move. Exactly one calendar collection is exposed
            // for Sync ("1", alias "calendar"), so an event's calendar can only
            // change by moving it INTO or OUT OF that collection — which this
            // gateway cannot do (no cross-collection calendar move exists in
            // the backend translation). Reporting success for a same-collection
            // move would tell the client an item changed calendars when nothing
            // changed, so the spec's own statuses are answered instead:
            //   4 = source and destination collection IDs are the same
            //   2 = invalid destination collection ID
            //   1 = invalid source collection ID
            // ([MS-ASCMD] §2.2.3.177.10).
            let is_default_calendar = |id: &str| id == "1" || id.eq_ignore_ascii_case("calendar");
            let dst_is_calendar = is_default_calendar(&dst_fld_id);
            // An omitted SrcFldId cannot name a collection other than the one
            // the item was addressed in, so it is treated as the same source.
            let src_is_calendar = src_fld_id
                .as_deref()
                .is_none_or(|src| src.is_empty() || is_default_calendar(src));
            let status = if dst_is_calendar && src_is_calendar {
                4
            } else if !dst_is_calendar {
                2
            } else {
                1
            };
            let _ = write!(
                responses,
                r#"<Response><SrcMsgId>{}</SrcMsgId><Status>{status}</Status></Response>"#,
                xml_escape(&src_msg_id)
            );
        }
    }

    // If no <Move> elements were processed, return error
    if responses.is_empty() {
        // No <Move> element at all: [MS-ASCMD] §2.2.3.177.8 status 5
        // (invalid request). The root <Status> below carries it; adding a
        // second <Status> child here would duplicate the element.
        overall_status = 5;
    }

    // [MS-ASCMD] §6.28: <MoveItems> has an optional root <Status> followed by
    // one <Response> per requested item.
    let payload = render_move_items_response(overall_status, &responses);

    xml_or_wbxml_response(wbxml, as_wbxml, &payload, request_id)
}

/// Render the `<MoveItems>` response document ([MS-ASCMD] §6.28).
///
/// The per-item result element is `<Response>`, NOT `<Move>` — the request
/// uses `<Move>` and the response uses `<Response>`; both live on the `Move`
/// code page. Each `<Response>` carries `<SrcMsgId>`, `<Status>`, and (on
/// success) `<DstMsgId>`.
fn render_move_items_response(overall_status: u8, responses: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><MoveItems xmlns="Move:"><Status>{overall_status}</Status>{responses}</MoveItems>"#
    )
}

/// Fetch free-busy information via JMAP Calendar (urn:ietf:params:jmap:calendars).
///
/// Uses `CalendarEvent/query` + `CalendarEvent/get` with the `iCalendar` property
/// to obtain ICS data, then renders the merged free-busy string using the same
/// logic as the CalDAV path.
///
/// Returns `Some(merged_freebusy_string)` on success, `None` to fall back to CalDAV.
async fn fetch_freebusy_jmap_eas(
    jmap: &Arc<JmapClient>,
    mailbox: &str,
    password: &SecretString,
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
    safe_interval: i64,
) -> Option<String> {
    // Check if JMAP Calendar is supported
    if !jmap.supports_calendar(mailbox, password).await {
        return None;
    }

    // Guard against invalid safe_interval (division by zero)
    if safe_interval <= 0 {
        tracing::warn!(target: "eas", ?safe_interval, "Invalid safe_interval; falling back to CalDAV");
        return None;
    }

    let account_id = match jmap.get_calendar_account_id(mailbox, password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::debug!(target: "eas", error = %e, "JMAP Calendar account ID lookup failed");
            return None;
        }
    };

    // Preferred when advertised: Principal/getAvailability is the JMAP
    // free/busy primitive and avoids the ICS round-trip. EAS only needs the
    // merged string, so the detailed-event XML is discarded here.
    if jmap.supports_availability(mailbox, password).await {
        match jmap
            .get_availability(
                &account_id,
                &start.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                &end.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                mailbox,
                password,
            )
            .await
        {
            Ok(data) => {
                if let Some((merged, _)) =
                    JmapClient::availability_to_merged_freebusy(&data, start, end, safe_interval)
                {
                    return Some(merged);
                }
            }
            Err(e) => {
                tracing::debug!(
                    target: "eas",
                    error = %e,
                    "Principal/getAvailability failed; falling back to event query"
                );
            }
        }
    }

    let result = match jmap
        .query_calendar_events(QueryCalendarEventsParams {
            account_id: &account_id,
            calendar_id: None,
            // RFC 3339 extended format required by Stalwart's JMAP
            // CalendarEvent/query filter deserializer (not basic ISO 8601)
            start: &start.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            end: &end.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            position: 0,
            limit: 1000,
            username: mailbox,
            password,
        })
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(target: "eas", error = %e, "JMAP Calendar event query failed");
            return None;
        }
    };

    let slot_count = (((end - start).num_seconds().max(0) + (safe_interval * 60 - 1))
        / (safe_interval * 60)) as usize;
    let mut merged = vec!['0'; slot_count];

    for event in &result.events {
        if let Some(ics) = event.to_ics()
            && let Some(item) = parse_ics_event(&ics)
        {
            let sd = match item.busy_status.unwrap_or(2) {
                0 => '0',
                1 => '1',
                3 => '3',
                _ => '2',
            };
            for (i, slot) in merged.iter_mut().enumerate() {
                let ss = start + ChronoDuration::minutes((i as i64) * safe_interval);
                let se = ss + ChronoDuration::minutes(safe_interval);
                if item.start < se && item.end > ss && sd > *slot {
                    *slot = sd;
                }
            }
        }
    }

    Some(merged.into_iter().collect())
}

async fn merged_freebusy_for_mailbox(
    state: &Arc<AppState>,
    mailbox: &str,
    password: &SecretString,
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
    slot_minutes: i64,
) -> String {
    let safe_interval = slot_minutes.clamp(5, 1440);
    let slot_count = (((end - start).num_seconds().max(0) + (safe_interval * 60 - 1))
        / (safe_interval * 60)) as usize;
    if slot_count == 0 {
        return "4".to_string();
    }
    let mut merged = vec!['0'; slot_count];

    // Try JMAP Calendar first (urn:ietf:params:jmap:calendars) unless configured to prefer CalDAV.
    // Falls back to CalDAV if JMAP Calendar is unavailable or fails.
    if !state.cfg.prefer_caldav_freebusy
        && let Some(jmap) = &state.jmap_client
    {
        if let Some(result) =
            fetch_freebusy_jmap_eas(jmap, mailbox, password, start, end, safe_interval).await
        {
            return result;
        }
        tracing::debug!(target: "eas", "JMAP Calendar free-busy failed, falling back to CalDAV");
    }

    let caldav = match state.caldav() {
        Ok(c) => c,
        Err(_) => {
            merged.fill('4');
            return merged.into_iter().collect();
        }
    };
    let calendars = timeout(
        CALDAV_TIMEOUT,
        caldav.find_user_calendars(mailbox, password.expose_secret()),
    )
    .await
    .ok()
    .and_then(|r| r.ok());
    if let Some(calendars) = calendars
        && let Some(collection_href) = calendars.first()
    {
        let query_result = timeout(
            CALDAV_TIMEOUT,
            caldav.query_events(
                collection_href,
                &start.format("%Y%m%dT%H%M%SZ").to_string(),
                &end.format("%Y%m%dT%H%M%SZ").to_string(),
                mailbox,
                password.expose_secret(),
            ),
        )
        .await
        .ok()
        .and_then(|r| r.ok());
        if let Some(events_xml) = query_result {
            let mut reader = Reader::from_str(&events_xml);
            reader.config_mut().trim_text(false);
            let mut buf = Vec::new();
            let mut in_cal_data = false;
            let mut caldata_buf = String::new();
            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(Event::Start(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                        in_cal_data = true;
                        caldata_buf.clear();
                    }
                    Ok(Event::Text(ref t)) if in_cal_data => {
                        caldata_buf.push_str(t);
                    }
                    Ok(Event::CData(ref t)) if in_cal_data => {
                        caldata_buf.push_str(t.as_ref());
                    }
                    Ok(Event::GeneralRef(ref r)) if in_cal_data => {
                        caldata_buf.push_str(&resolve_xml_reference(r.as_ref()));
                    }
                    Ok(Event::End(e)) if e.name().local_name().as_ref() == "calendar-data" => {
                        in_cal_data = false;
                        let ics = caldata_buf.trim();
                        // Skip empty calendar-data (likely calendar collection root)
                        if !ics.is_empty()
                            && let Some(item) = parse_ics_event(ics)
                        {
                            let sd = match item.busy_status.unwrap_or(2) {
                                0 => '0',
                                1 => '1',
                                3 => '3',
                                _ => '2',
                            };
                            for (i, slot) in merged.iter_mut().enumerate() {
                                let ss =
                                    start + ChronoDuration::minutes((i as i64) * safe_interval);
                                let se = ss + ChronoDuration::minutes(safe_interval);
                                if item.start < se && item.end > ss && sd > *slot {
                                    *slot = sd;
                                }
                            }
                        }
                    }
                    Ok(Event::Eof) => break,
                    _ => {}
                }
                buf.clear();
            }
        } else {
            merged.fill('4');
        }
    } else {
        merged.fill('4');
    }
    merged.into_iter().collect()
}

async fn handle_resolve_recipients(
    state: &Arc<AppState>,
    username: &str,
    password: SecretString,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let fields = RequestFields::parse(xml);
    let recipients = {
        let parsed = extract_all_tag_text(xml, b"To")
            .into_iter()
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>();
        if parsed.is_empty() {
            vec![username.to_string()]
        } else {
            parsed
        }
    };
    // MS-ASCMD §2.2.1.15 Options: CertificateRetrieval (§2.2.3.22) and
    // MaxCertificates (§2.2.3.101) govern the S/MIME GAL `Certificates`
    // block; MaxAmbiguousRecipients (§2.2.3.100) bounds the suggestions
    // list. All are optional; CertificateRetrieval defaults to 1
    // ("do not retrieve certificates").
    let certificate_retrieval: Option<u32> = match fields.first(b"CertificateRetrieval") {
        Some(v) => match v.trim().parse::<u32>() {
            Ok(n @ 1..=3) => Some(n),
            _ => {
                // MS-ASCMD §2.2.3.177.12: request-level Status 5 -
                // protocol error, invalid parameter.
                return xml_or_wbxml_response(
                    wbxml,
                    as_wbxml,
                    r#"<?xml version="1.0" encoding="utf-8"?><ResolveRecipients xmlns="ResolveRecipients:"><Status>5</Status></ResolveRecipients>"#,
                    request_id,
                );
            }
        },
        None => Some(1),
    };
    let max_certificates: Option<u32> = match fields.first(b"MaxCertificates") {
        Some(v) => match v.trim().parse::<u32>() {
            // MS-ASCMD §2.2.3.101: value is limited to 0-9999.
            Ok(n) if n <= 9999 => Some(n),
            _ => {
                return xml_or_wbxml_response(
                    wbxml,
                    as_wbxml,
                    r#"<?xml version="1.0" encoding="utf-8"?><ResolveRecipients xmlns="ResolveRecipients:"><Status>5</Status></ResolveRecipients>"#,
                    request_id,
                );
            }
        },
        None => None,
    };
    let max_ambiguous: u32 = match fields.first(b"MaxAmbiguousRecipients") {
        Some(v) => match v.trim().parse::<u32>() {
            // MS-ASCMD §2.2.3.100: value is limited to 0-9999.
            Ok(n) if n <= 9999 => n,
            _ => {
                return xml_or_wbxml_response(
                    wbxml,
                    as_wbxml,
                    r#"<?xml version="1.0" encoding="utf-8"?><ResolveRecipients xmlns="ResolveRecipients:"><Status>5</Status></ResolveRecipients>"#,
                    request_id,
                );
            }
        },
        None => 100, // Exchange default when the client does not bound the list.
    };

    let availability_requested = xml.contains("<Availability>");
    let availability_window = if availability_requested {
        let Some(start) = fields.first(b"StartTime").and_then(|v| parse_datetime(&v)) else {
            return bad_request_response(
                request_id,
                "ResolveRecipients Availability requires StartTime",
            );
        };
        let end = {
            let pe = fields
                .first(b"EndTime")
                .and_then(|v| parse_datetime(&v))
                .unwrap_or_else(|| start + ChronoDuration::days(7));
            let max_end = start + ChronoDuration::days(MAX_FREEBUSY_DAYS);
            let clamped = if pe > max_end { max_end } else { pe };
            if clamped <= start {
                start + ChronoDuration::days(7)
            } else {
                clamped
            }
        };
        Some((start, end))
    } else {
        None
    };

    let freebusy_futures = recipients.iter().map(|recipient| {
        let state = state.clone();
        let recipient = recipient.clone();
        let password = password.clone();
        let window = availability_window;
        async move {
            if let Some((start, end)) = window {
                merged_freebusy_for_mailbox(&state, &recipient, &password, start, end, 30).await
            } else {
                String::new()
            }
        }
    });
    let freebusy_results = join_all(freebusy_futures).await;

    // Perform directory lookup for each recipient to get display name and email.
    // We use spawn_blocking to run the synchronous directory search.
    let lookup_futures = recipients.iter().map(|recipient| {
        let state = state.clone();
        let query = recipient.clone();
        async move {
            let Some(directory) = state.directory.clone() else {
                return Ok(Vec::<crate::directory::Contact>::new());
            };
            let search_result =
                tokio::task::spawn_blocking(move || directory.search_blocking(&query, None))
                    .await
                    .map_err(|e| Error::Internal(e.to_string()))?
                    .map_err(|e| Error::Internal(e.to_string()))?;
            Ok(search_result.contacts)
        }
    });
    let lookup_results = join_all(lookup_futures).await;

    // The legacy fallback above synthesises one recipient per requested To
    // when the directory is empty/unavailable; treat recipients.len() as the
    // authoritative count only when lookup succeeded.
    let now_unix = chrono::Utc::now().timestamp();
    let mut responses_xml = String::new();
    for (i, recipient) in recipients.iter().enumerate() {
        let freebusy = &freebusy_results[i];
        let lookup_res: &Result<Vec<crate::directory::Contact>, Error> = &lookup_results[i];

        // Up to `max_ambiguous` matches per To; larger match sets are
        // partial (Response Status 3), multiple matches are ambiguous
        // suggestions (Status 2, no certificate nodes per
        // MS-ASCMD §2.2.3.177.12).
        let requested = recipient.clone();
        let mut matches: Vec<(String, String)> = match lookup_res {
            Ok(contacts) if !contacts.is_empty() => contacts
                .iter()
                .map(|c| (c.display_name.clone(), c.email.clone()))
                .collect(),
            _ => vec![(recipient.clone(), recipient.clone())],
        };
        let total_matches = matches.len() as u32;
        let truncated = total_matches > max_ambiguous;
        matches.truncate(max_ambiguous as usize);
        let response_status: u8 = if truncated {
            3
        } else if matches.len() > 1 {
            2
        } else {
            1
        };

        let mut recipient_xml = String::new();
        for (display_name, email) in &matches {
            let avail_xml = if availability_window.is_some() {
                format!(
                    "<Availability><Status>1</Status><MergedFreeBusy>{}</MergedFreeBusy></Availability>",
                    freebusy
                )
            } else {
                String::new()
            };

            // Certificates block (S/MIME in GAL, audit item 9): only
            // emitted for exactly-resolved recipients when the client opted
            // in with CertificateRetrieval 2 or 3.
            let mut certificates_xml = String::new();
            if response_status == 1
                && let Some(retrieval) = certificate_retrieval
                && retrieval != 1
            {
                let email_key = email.to_lowercase();
                let certs = match state.storage.get_smime_certs(&email_key, now_unix).await {
                    Ok(certs) => certs,
                    Err(e) => {
                        tracing::error!(
                            error = %e,
                            recipient = %email_key,
                            "S/MIME GAL certificate store lookup failed"
                        );
                        Vec::new()
                    }
                };
                let limit = max_certificates.unwrap_or(u32::MAX);
                certificates_xml = if certs.is_empty() {
                    // Status 7: no valid S/MIME certificate for recipient.
                    "<Certificates><Status>7</Status></Certificates>".to_string()
                } else if certs.len() as u32 > limit {
                    // Status 8: the MaxCertificates limit was reached; no
                    // certificates are returned, only the unreturned count.
                    format!(
                        "<Certificates><Status>8</Status><CertificateCount>{}</CertificateCount><RecipientCount>{}</RecipientCount></Certificates>",
                        certs.len(),
                        matches.len()
                    )
                } else {
                    // Status 1 + full X.509 certificates. MS-ASCMD splits
                    // retrieval modes: 2 -> full X.509 `<Certificate>`,
                    // 3 -> proprietary `<MiniCertificate>`. The
                    // minicertificate BLOB format is not defined in any
                    // Open Specification; full certificates are a strict
                    // superset, so both modes receive `<Certificate>`.
                    let mut block = format!(
                        "<Certificates><Status>1</Status><CertificateCount>{}</CertificateCount><RecipientCount>{}</RecipientCount>",
                        certs.len(),
                        matches.len()
                    );
                    use base64::Engine;
                    for cert in &certs {
                        let _ = write!(
                            block,
                            "<Certificate>{}</Certificate>",
                            base64::engine::general_purpose::STANDARD.encode(&cert.cert_der)
                        );
                    }
                    block.push_str("</Certificates>");
                    block
                };
            }

            let _ = write!(
                recipient_xml,
                "<Recipient><Type>1</Type><DisplayName>{}</DisplayName><EmailAddress>{}</EmailAddress>{}{}</Recipient>",
                xml_escape(display_name),
                xml_escape(email),
                avail_xml,
                certificates_xml
            );
        }
        let _ = write!(
            responses_xml,
            "<Response><To>{}</To><Status>{}</Status><RecipientCount>{}</RecipientCount>{}</Response>",
            xml_escape(&requested),
            response_status,
            matches.len(),
            recipient_xml
        );
    }
    if recipients.is_empty() {
        let claimed = username.to_string();
        let _ = write!(
            responses_xml,
            "<Response><To>{}</To><Status>1</Status><RecipientCount>0</RecipientCount></Response>",
            xml_escape(&claimed)
        );
    }
    let response = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><ResolveRecipients xmlns="ResolveRecipients:"><Status>1</Status>{}</ResolveRecipients>"#,
        responses_xml
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &response, request_id)
}

/// Build the `<Search>` response envelope shared by every Store type.
///
/// [MS-ASCMD] §6.35: `<Result>` is a DIRECT child of `<Store>`, and the
/// `<airsync:Class>` / `<airsync:CollectionId>` / `<LongId>` elements it
/// carries live on the AirSync / Search code pages — so the response root must
/// declare them. Emitting them unqualified inside a `Search:`-rooted document
/// resolves them against the Search code page, where `Class`/`CollectionId`
/// have no token at all: WBXML encoding fails and the client gets a 500.
///
/// `extra_ns` carries the store-specific namespace declarations (`GAL` for a
/// GAL store).
fn search_response_envelope(
    store_status: &str,
    range_xml: Option<&str>,
    total: Option<usize>,
    results_xml: &str,
    extra_ns: &str,
) -> String {
    let mut inner = String::new();
    if let Some(range) = range_xml {
        let _ = write!(inner, "<Range>{}</Range>", xml_escape(range));
    }
    if let Some(total) = total {
        let _ = write!(inner, "<Total>{}</Total>", total);
    }
    inner.push_str(results_xml);
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Search xmlns="Search:" xmlns:AirSync="AirSync:" xmlns:Email="Email:" xmlns:AirSyncBase="AirSyncBase:"{extra_ns}>
  <Status>1</Status>
  <Response>
    <Store>
      <Status>{}</Status>
      {}
    </Store>
  </Response>
</Search>"#,
        xml_escape(store_status),
        inner
    )
}

/// Handle the EAS Search command ([MS-ASCMD] §2.2.1.16).
///
/// Store `Mailbox` is served from JMAP: the free-text `<Query>` is translated
/// into an RFC 8621 §4.4.1 `Email/query` filter and the results are rendered
/// with the same AppData renderer the Sync path uses, so a hit is directly
/// fetchable through ItemOperations with the returned `<LongId>`.
/// `DocumentLibrary` has no backing store in this deployment (status 11);
/// `GAL` searches the directory via the shared GAL path.
async fn handle_search(
    state: &Arc<AppState>,
    username: &str,
    password: SecretString,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let req = parse_search_request(xml);
    if req.store_name.eq_ignore_ascii_case("GAL") {
        return handle_gal_search(
            state, username, &password, &req, wbxml, as_wbxml, request_id,
        )
        .await;
    }
    if !req.store_name.eq_ignore_ascii_case("Mailbox") {
        // DocumentLibrary (and any unknown store) is not served here.
        let r = search_response_envelope("11", None, None, "", "");
        return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
    }
    if !state.can_read_email() {
        let r = search_response_envelope("6", None, None, "", "");
        return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
    }
    let Some(jmap) = state.jmap_client.as_ref() else {
        let r = search_response_envelope("6", None, None, "", "");
        return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
    };
    let account_id = match jmap.get_account_id(username, &password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(request_id = %request_id, error = %e, "Search: JMAP account lookup failed");
            let r = search_response_envelope("6", None, None, "", "");
            return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
        }
    };

    // RFC 8621 §4.4.1 filter: a bare term searches every text property;
    // "field:value" narrows to one property (the EWS/OWA AQS grammar the
    // EAS client uses is the same one EWS accepts, so reuse that parser).
    let filter = req
        .query_text
        .as_deref()
        .and_then(crate::ews_search::ews_aqs_to_jmap_filter)
        .unwrap_or_else(|| serde_json::json!({}));

    // [MS-ASCMD] §2.2.3.143.3: the Mailbox default range is 0-99.
    let range_start = req.range_start;
    let range_end = req.range_end.max(range_start);
    let mut limit = (range_end - range_start + 1) as u64;
    // [MS-ASCMD] §2.2.3.103 MaxItems caps the number of items returned from a
    // search; it further narrows the Range window when present.
    if let Some(mi) = req.max_items
        && mi < limit as usize
    {
        limit = mi as u64;
    }

    let result = match jmap
        .query_emails(crate::jmap::QueryEmailsParams {
            account_id: &account_id,
            filter: Some(filter),
            sort: None,
            position: range_start as u64,
            limit,
            anchor: None,
            anchor_offset: 0,
            username,
            password: &password,
        })
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(request_id = %request_id, error = %e, "Search: JMAP Email/query failed");
            let r = search_response_envelope("6", None, None, "", "");
            return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
        }
    };

    let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let results_xml = result
        .emails
        .iter()
        .map(|email| {
            let jmap_id = email.id.as_deref().unwrap_or("unknown");
            let server_id = crate::email::email_server_id_from_jmap_id(jmap_id);
            let app_data = crate::email::render_jmap_email_as_eas_application_data_with_options(
                email,
                &server_id,
                "2",
                &options,
                false,
                false,
            );
            format!(
                "<Result><AirSync:Class>Email</AirSync:Class><LongId>{}</LongId><AirSync:CollectionId>2</AirSync:CollectionId><Properties>{}</Properties></Result>",
                xml_escape(&server_id),
                app_data
            )
        })
        .collect::<String>();

    // The echoed Range reflects the window actually served, clamped to the
    // real hit count ([MS-ASCMD] §2.2.3.143.3: "the number of matching
    // entries that are being returned").
    let served = result.emails.len();
    let total = result.total as usize;
    let range_xml = if served == 0 {
        format!("{range_start}-{range_start}")
    } else {
        format!("{}-{}", range_start, range_start + served - 1)
    };
    let response = search_response_envelope("1", Some(&range_xml), Some(total), &results_xml, "");
    xml_or_wbxml_response(wbxml, as_wbxml, &response, request_id)
}

// =====================================================================
// AUDIT4 §5: FolderCreate / FolderDelete / FolderUpdate /
// GetHierarchy / GetAttachment / Find (legacy compatibility commands)
// =====================================================================

fn wbxml_response(xml: &str, as_wbxml: bool, wbxml: &Wbxml, request_id: &str) -> Response {
    xml_or_wbxml_response(wbxml, as_wbxml, xml, request_id)
}

/// Request-scoped context for the EAS folder-mutation commands
/// (`FolderCreate`/`FolderDelete`/`FolderUpdate`) and `GetHierarchy`. Bundled
/// so each handler stays under clippy's argument-count threshold.
#[derive(Clone, Copy)]
struct FolderCmdCtx<'a> {
    state: &'a Arc<AppState>,
    owner: &'a str,
    password: &'a SecretString,
    device_id: &'a str,
    xml: &'a str,
    wbxml: &'a Wbxml,
    as_wbxml: bool,
    request_id: &'a str,
}

/// `FolderCreate` ([MS-ASCMD] §2.2.1.3). Backed by JMAP `Mailbox/set` for mail
/// folders and CalDAV `MKCALENDAR` for calendar-family folders; the mapping is
/// persisted so the folder survives restarts and appears in FolderSync.
async fn handle_folder_create(ctx: &FolderCmdCtx<'_>) -> Response {
    let FolderCmdCtx {
        state,
        owner,
        password,
        device_id,
        xml,
        wbxml,
        as_wbxml,
        request_id,
    } = *ctx;
    // ONE index for the whole command: SyncKey, ServerId, ParentId,
    // DisplayName and Type all live in the same (small) request body.
    let fields = RequestFields::parse(xml);
    // [MS-ASCMD] §2.2.3.181.1: validate the supplied SyncKey against this
    // device's stored hierarchy key BEFORE any mutation. A mismatch answers a
    // bare Status 9 (no `SyncKey` element on a failed command), so an obsolete
    // key can never create a folder or rotate the device's current key. An
    // unreadable stored key is a retryable Status 6, never a mismatch.
    let supplied_key = fields.first(b"SyncKey").unwrap_or_default();
    match crate::eas_folders::folder_sync_key_matches(state, owner, device_id, &supplied_key).await
    {
        crate::eas_folders::FolderSyncKeyVerdict::Match => {}
        crate::eas_folders::FolderSyncKeyVerdict::Mismatch => {
            let body = crate::eas_folders::invalid_folder_sync_key_response("FolderCreate");
            return wbxml_response(&body, as_wbxml, wbxml, request_id);
        }
        crate::eas_folders::FolderSyncKeyVerdict::Unavailable => {
            let body = crate::eas_folders::folder_mutation_server_error_response("FolderCreate");
            return wbxml_response(&body, as_wbxml, wbxml, request_id);
        }
    }
    let parent_id = fields
        .first(b"ParentId")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let display_name = fields
        .first(b"DisplayName")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    // `<Type>` is a required child ([MS-ASCMD] §2.2.3.186.2). A missing or
    // non-numeric value is a malformed request (Status 10), NOT an invitation
    // to default to a mail folder — defaulting would create a mailbox the
    // client never asked for.
    let folder_type = match fields
        .first(b"Type")
        .and_then(|s| s.trim().parse::<i64>().ok())
    {
        Some(t) => t,
        None => {
            let sync_key =
                crate::eas_folders::current_hierarchy_sync_key(state, owner, device_id).await;
            let body = crate::eas_folders::render_create_response(
                &crate::eas_folders::FolderMutationResult::status(10),
                &sync_key,
            );
            return wbxml_response(&body, as_wbxml, wbxml, request_id);
        }
    };
    let result = crate::eas_folders::create_folder(
        state,
        owner,
        password,
        &parent_id,
        &display_name,
        folder_type,
    )
    .await;
    // The folder mapping AND its `folder-add` journal row are written
    // atomically inside `create_folder`, so no separate journal call is needed
    // here (and a failure there already yields a non-success status).
    let sync_key = if result.status == 1 {
        crate::eas_folders::rotate_hierarchy_sync_key(state, owner, device_id, &supplied_key).await
    } else {
        crate::eas_folders::current_hierarchy_sync_key(state, owner, device_id).await
    };
    let body = crate::eas_folders::render_create_response(&result, &sync_key);
    wbxml_response(&body, as_wbxml, wbxml, request_id)
}

async fn handle_folder_delete(ctx: &FolderCmdCtx<'_>) -> Response {
    let FolderCmdCtx {
        state,
        owner,
        password,
        device_id,
        xml,
        wbxml,
        as_wbxml,
        request_id,
    } = *ctx;
    // ONE index for the whole command: SyncKey, ServerId, ParentId,
    // DisplayName and Type all live in the same (small) request body.
    let fields = RequestFields::parse(xml);
    // [MS-ASCMD] §2.2.3.181.1: validate the SyncKey before deleting. A mismatch
    // answers a bare Status 9 (no `SyncKey` on a failed command); an obsolete
    // key must never delete a folder. An unreadable stored key is a retryable
    // Status 6, never a mismatch.
    let supplied_key = fields.first(b"SyncKey").unwrap_or_default();
    match crate::eas_folders::folder_sync_key_matches(state, owner, device_id, &supplied_key).await
    {
        crate::eas_folders::FolderSyncKeyVerdict::Match => {}
        crate::eas_folders::FolderSyncKeyVerdict::Mismatch => {
            let body = crate::eas_folders::invalid_folder_sync_key_response("FolderDelete");
            return wbxml_response(&body, as_wbxml, wbxml, request_id);
        }
        crate::eas_folders::FolderSyncKeyVerdict::Unavailable => {
            let body = crate::eas_folders::folder_mutation_server_error_response("FolderDelete");
            return wbxml_response(&body, as_wbxml, wbxml, request_id);
        }
    }
    let server_id = fields
        .first(b"ServerId")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let result = crate::eas_folders::delete_folder(state, owner, password, &server_id).await;
    // The `folder-delete` journal rows for the target and every descendant are
    // written atomically with the mirror prune inside `delete_folder`.
    let sync_key = if result.status == 1 {
        crate::eas_folders::rotate_hierarchy_sync_key(state, owner, device_id, &supplied_key).await
    } else {
        crate::eas_folders::current_hierarchy_sync_key(state, owner, device_id).await
    };
    let body = crate::eas_folders::render_status_response("FolderDelete", &result, &sync_key);
    wbxml_response(&body, as_wbxml, wbxml, request_id)
}

async fn handle_folder_update(ctx: &FolderCmdCtx<'_>) -> Response {
    let FolderCmdCtx {
        state,
        owner,
        password,
        device_id,
        xml,
        wbxml,
        as_wbxml,
        request_id,
    } = *ctx;
    // ONE index for the whole command: SyncKey, ServerId, ParentId,
    // DisplayName and Type all live in the same (small) request body.
    let fields = RequestFields::parse(xml);
    // [MS-ASCMD] §2.2.3.181.1: validate the SyncKey before updating. A mismatch
    // answers a bare Status 9 (no `SyncKey` on a failed command); an obsolete
    // key must never rename/move a folder. An unreadable stored key is a
    // retryable Status 6, never a mismatch.
    let supplied_key = fields.first(b"SyncKey").unwrap_or_default();
    match crate::eas_folders::folder_sync_key_matches(state, owner, device_id, &supplied_key).await
    {
        crate::eas_folders::FolderSyncKeyVerdict::Match => {}
        crate::eas_folders::FolderSyncKeyVerdict::Mismatch => {
            let body = crate::eas_folders::invalid_folder_sync_key_response("FolderUpdate");
            return wbxml_response(&body, as_wbxml, wbxml, request_id);
        }
        crate::eas_folders::FolderSyncKeyVerdict::Unavailable => {
            let body = crate::eas_folders::folder_mutation_server_error_response("FolderUpdate");
            return wbxml_response(&body, as_wbxml, wbxml, request_id);
        }
    }
    let server_id = fields
        .first(b"ServerId")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    // [MS-ASCMD] §6.16 (FolderUpdateRequest.xsd) requires BOTH `ParentId` and
    // `DisplayName` (minLength 1). A request missing either carries no update
    // intent, so it is answered with Status 10 ("Incorrectly formatted request")
    // rather than being silently turned into a no-op that reports success.
    let parent_id = fields
        .first(b"ParentId")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let display_name = fields
        .first(b"DisplayName")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let (Some(parent_id), Some(display_name)) = (parent_id, display_name) else {
        let body = crate::eas_folders::render_status_response(
            "FolderUpdate",
            &crate::eas_folders::FolderMutationResult::status(10),
            &crate::eas_folders::current_hierarchy_sync_key(state, owner, device_id).await,
        );
        return wbxml_response(&body, as_wbxml, wbxml, request_id);
    };
    let result = crate::eas_folders::update_folder(
        state,
        owner,
        password,
        &server_id,
        &parent_id,
        &display_name,
    )
    .await;
    // The mapping update AND its `folder-update` journal row are written
    // atomically inside `update_folder`.
    let sync_key = if result.status == 1 {
        crate::eas_folders::rotate_hierarchy_sync_key(state, owner, device_id, &supplied_key).await
    } else {
        crate::eas_folders::current_hierarchy_sync_key(state, owner, device_id).await
    };
    let body = crate::eas_folders::render_status_response("FolderUpdate", &result, &sync_key);
    wbxml_response(&body, as_wbxml, wbxml, request_id)
}

/// Legacy GetHierarchy ([MS-ASCMD] §2.2.1.8). Required only for protocol
/// versions 2.5/12.0/12.1; 14.0+ clients use FolderSync for the same list.
/// Renders the §6.19 response schema: `<Folders>` with `<Folder>` children
/// in DisplayName/ServerId/Type/ParentId order, listing email folders only.
async fn handle_get_hierarchy(ctx: &FolderCmdCtx<'_>) -> Response {
    let FolderCmdCtx {
        state,
        owner,
        password,
        wbxml,
        as_wbxml,
        request_id,
        ..
    } = *ctx;
    if !state.can_read_email() {
        // [MS-ASCMD] §2.2.1.8: unlike other commands there is NO `GetHierarchy`
        // top-level element — `<Folders>` IS the response root (§6.19 schema).
        let body =
            r#"<?xml version="1.0" encoding="utf-8"?><Folders xmlns="FolderHierarchy:"></Folders>"#;
        return wbxml_response(body, as_wbxml, wbxml, request_id);
    }
    // [MS-ASCMD] §6.19: emit no <Add> wrapper — the FolderSync entry shape
    // is invalid here; use bare <Folder> children in spec order.
    let mut folders = String::new();
    // [MS-ASCMD] §2.2.3.186.4 (Type (GetHierarchy)): 1 = user-created folder
    // (generic), 2 = Inbox, 3 = Drafts, 4 = Deleted Items, 5 = Sent Items,
    // 6 = Outbox. Junk Email has no legacy distinguished type, so it is 1.
    for (id, parent_id, display_name, folder_type) in [
        ("2", "0", "Inbox", 2u8),
        ("3", "0", "Drafts", 3),
        ("4", "0", "Deleted Items", 4),
        ("5", "0", "Sent Items", 5),
        ("6", "0", "Outbox", 6),
        ("12", "0", "Junk Email", 1),
    ] {
        let _ = write!(
            folders,
            "<Folder><DisplayName>{display_name}</DisplayName><ServerId>{id}</ServerId><Type>{folder_type}</Type><ParentId>{parent_id}</ParentId></Folder>"
        );
    }
    // User-created folders persisted by FolderCreate ([MS-ASCMD] §2.2.1.3).
    // A read failure must NOT be answered with a hierarchy that silently omits
    // them: the client would treat the partial list as the complete hierarchy.
    // Fail closed with the spec's HTTP 500 instead.
    //
    // Replay any deferred folder-map prune first, so a folder whose backend was
    // already destroyed but whose mirror failed is dropped from this hierarchy
    // (and journaled for FolderSync). Each intent is reconciled against the LIVE
    // mailbox set first, so a live folder's mapping is never dropped. Non-fatal:
    // a failure leaves the pending row for the next read.
    crate::eas_folders::reconcile_deferred_folder_prunes(state, owner, password).await;
    let user_folders = match state.storage.list_folders(owner).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "GetHierarchy: failed to list user-created folders");
            return get_hierarchy_server_error(request_id);
        }
    };
    for row in user_folders {
        // [MS-ASCMD] §2.2.1.8: GetHierarchy "includes only email folders" — a
        // persisted Type 13 CalDAV calendar folder must be excluded, and a
        // persisted mail folder Type must be rendered as the GetHierarchy-legal
        // Type 1 (generic); §2.2.3.186.4 lists only 1–6 as valid GetHierarchy
        // values, so the FolderSync type 12 (user mail) is NOT legal here.
        if row.backend_kind != "jmap" {
            continue;
        }
        let get_hierarchy_type: i64 = 1;
        let _ = write!(
            folders,
            "<Folder><DisplayName>{}</DisplayName><ServerId>{}</ServerId><Type>{}</Type><ParentId>{}</ParentId></Folder>",
            xml_escape(&row.display_name),
            xml_escape(&row.server_id),
            get_hierarchy_type,
            xml_escape(&row.parent_id),
        );
    }
    // [MS-ASCMD] §2.2.1.8/§6.19: `<Folders>` is the top-level element (there is
    // no `GetHierarchy` response root), with bare `<Folder>` children.
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Folders xmlns="FolderHierarchy:">{folders}</Folders>"#
    );
    wbxml_response(&body, as_wbxml, wbxml, request_id)
}

/// Request-scoped inputs for a legacy `GetAttachment` command
/// ([MS-ASCMD] §2.2.1.7). Grouped so the handler stays under clippy's
/// argument-count threshold.
struct GetAttachmentCtx<'a> {
    state: &'a Arc<AppState>,
    owner: &'a str,
    password: &'a SecretString,
    xml: &'a str,
    attachment_name: Option<&'a str>,
    wbxml: &'a Wbxml,
    as_wbxml: bool,
    request_id: &'a str,
}

/// Legacy GetAttachment ([MS-ASCMD] §2.2.1.7). The request carries the
/// attachment name in the `AttachmentName` command parameter (no XML body
/// is required) and the attachment bytes are returned in the response
/// BODY with the content type in the `Content-Type` header — not in a
/// `GetAttachment` XML envelope. Only 2.5/12.0/12.1 define this command;
/// 14.0+ uses ItemOperations Fetch. A missing name is Status 2
/// ("Invalid/incomplete request"), a missing attachment is the spec's
/// HTTP 500, and an empty attachment is the same 500.
async fn handle_get_attachment(ctx: &GetAttachmentCtx<'_>) -> Response {
    let GetAttachmentCtx {
        state,
        owner,
        password,
        xml,
        attachment_name,
        wbxml,
        as_wbxml,
        request_id,
    } = *ctx;
    let file_ref = attachment_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| extract_first_tag_text(xml, b"AttachmentName").map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .or_else(|| extract_first_tag_text(xml, b"FileReference").map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty());
    let Some(file_ref) = file_ref else {
        let body = r#"<?xml version="1.0" encoding="utf-8"?><GetAttachment xmlns="Email:"><Status>2</Status></GetAttachment>"#;
        return wbxml_response(body, as_wbxml, wbxml, request_id);
    };
    if !state.can_read_email() {
        return get_attachment_server_error(request_id);
    }
    let Some(jmap) = state
        .jmap_client
        .clone()
        .filter(|_| state.cfg.email_enabled)
    else {
        return get_attachment_server_error(request_id);
    };
    match handle_email_attachment_fetch(
        &jmap,
        owner,
        password,
        &file_ref,
        None,
        state.cfg.max_attachment_bytes(),
    )
    .await
    {
        Ok(outcome) if !outcome.data.is_empty() => {
            // The bytes are the response body; Content-Type travels in the
            // header ([MS-ASCMD] §2.2.1.7). Inject the common EAS headers.
            let mut r = (
                StatusCode::OK,
                [("Content-Type", outcome.content_type.as_str())],
                outcome.data,
            )
                .into_response();
            inject_common_headers(&mut r, request_id);
            r
        }
        _ => get_attachment_server_error(request_id),
    }
}

/// The spec's "request failed" answer for `GetHierarchy`: an HTTP 500
/// ([MS-ASCMD] §2.2.1.8). Used when the user-created folder list cannot be
/// read, so the client is never handed a hierarchy that silently omits folders.
fn get_hierarchy_server_error(request_id: &str) -> Response {
    let mut r = (
        StatusCode::INTERNAL_SERVER_ERROR,
        [("Content-Type", "application/xml; charset=utf-8")],
        r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="AirSync:">500</Status>"#,
    )
        .into_response();
    inject_common_headers(&mut r, request_id);
    r
}

/// The spec's "attachment deleted / not found" answer for GetAttachment:
/// an HTTP 500 ([MS-ASCMD] §2.2.1.7).
fn get_attachment_server_error(request_id: &str) -> Response {
    let mut r = (
        StatusCode::INTERNAL_SERVER_ERROR,
        [("Content-Type", "application/xml; charset=utf-8")],
        r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="AirSync:">500</Status>"#,
    )
        .into_response();
    inject_common_headers(&mut r, request_id);
    r
}

/// Legacy Find ([MS-ASCMD] §2.2.1.2, removed in 14.0). The modern
/// replacement is Search (Store=GAL/Mailbox). Find has its own
/// request/response shape (`<Find>` with `GALSearchCriterion` /
/// `MailBoxSearchCriterion`, `<ExecuteSearch>`, `<Response>/<Result>`
/// carrying `airsync:Class` / `airsync:CollectionId` and per-result
/// `email:*` vs `gal:*` property blocks), so the Search envelopes
/// cannot be reused verbatim. The gateway routes each Find form to
/// the matching Search path: GAL criteria to the GAL path, mailbox
/// criteria to the mailbox path, rendered in the Find shape. The
/// mailbox path reuses the JMAP email search query (the same filter
/// the Search command builds) and renders `email:*` properties
/// (Subject/DisplayName/EmailAddress) — the only fields the EAS
/// mailbox search returns.
async fn handle_find(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let is_gal = xml.to_ascii_lowercase().contains("galsearchcriterion")
        || xml.to_ascii_lowercase().contains("galsearch");
    if is_gal {
        // GAL criteria → GAL path, in the Find response shape.
        return handle_gal_search(
            state,
            owner,
            password,
            &find_as_search_request(xml),
            wbxml,
            as_wbxml,
            request_id,
        )
        .await;
    }
    handle_find_mailbox(state, owner, password, xml, wbxml, as_wbxml, request_id).await
}

/// Convert a Find request body into the SearchRequest the GAL path
/// consumes (query text + window), so the GAL dispatch is shared.
fn find_as_search_request(xml: &str) -> SearchRequest {
    let fields = RequestFields::parse(xml);
    let query = fields
        .first(b"Query")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let range_start = fields
        .first(b"RowStart")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let range_end = fields
        .first(b"NumRows")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| range_start + n.saturating_sub(1))
        .unwrap_or(usize::MAX);
    SearchRequest {
        store_name: "GAL".to_string(),
        query_text: Some(query),
        range_start,
        range_end,
        max_items: None,
    }
}

/// Mailbox branch of Find: JMAP email search with the Find response
/// shape (`airsync:Class`, `airsync:CollectionId`, `email:*` props).
async fn handle_find_mailbox(
    state: &Arc<AppState>,
    owner: &str,
    password: &SecretString,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let fields = RequestFields::parse(xml);
    let query = fields
        .first(b"Query")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let range_start = fields
        .first(b"RowStart")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let range_end = fields
        .first(b"NumRows")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| range_start + n.saturating_sub(1))
        .unwrap_or(usize::MAX);
    if !state.can_read_email() {
        let r = find_response_xml("6", "");
        return wbxml_response(&r, as_wbxml, wbxml, request_id);
    }
    let Some(jmap) = state
        .jmap_client
        .clone()
        .filter(|_| state.cfg.email_enabled)
    else {
        let r = find_response_xml("6", "");
        return wbxml_response(&r, as_wbxml, wbxml, request_id);
    };
    let account_id = match jmap.get_account_id(owner, password).await {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(request_id = %request_id, error = %e, "Find mailbox: JMAP account lookup failed");
            let r = find_response_xml("6", "");
            return wbxml_response(&r, as_wbxml, wbxml, request_id);
        }
    };
    let window = range_end.saturating_sub(range_start) + 1;
    // The JMAP Email/query filter has no full-text "search" operator
    // the gateway renders for Find, so the mailbox branch lists the
    // account's most-recent emails in the requested window. The query
    // text is applied as a subject/from substring predicate in memory:
    // an empty query returns the window unfiltered. The total reported
    // to the client is the account-wide total from the query result.
    let result = match jmap
        .query_emails(crate::jmap::QueryEmailsParams {
            account_id: &account_id,
            filter: None,
            sort: None,
            position: range_start as u64,
            limit: window as u64,
            anchor: None,
            anchor_offset: 0,
            username: owner,
            password,
        })
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(request_id = %request_id, error = %e, "Find mailbox: email search failed");
            let r = find_response_xml("6", "");
            return wbxml_response(&r, as_wbxml, wbxml, request_id);
        }
    };
    let total = result.total;
    let needle = query.to_ascii_lowercase();
    let mut results = String::new();
    let mut shown = 0usize;
    for email in result.emails.iter() {
        if shown >= window {
            break;
        }
        let subject = email.subject.clone().unwrap_or_default();
        let from = match &email.from {
            Some(list) => list
                .iter()
                .map(|a| a.email.clone().unwrap_or_default())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
            None => String::new(),
        };
        if !needle.is_empty()
            && !subject.to_ascii_lowercase().contains(&needle)
            && !from.to_ascii_lowercase().contains(&needle)
        {
            continue;
        }
        let subject = xml_escape(&subject);
        let from = xml_escape(&from);
        let _ = write!(
            results,
            "<Result><airsync:Class>Email</airsync:Class><airsync:CollectionId>2</airsync:CollectionId><email:DisplayName>{from}</email:DisplayName><email:Subject>{subject}</email:Subject><email:EmailAddress>{from}</email:EmailAddress></Result>"
        );
        shown += 1;
    }
    let _ = total;
    let r = find_response_xml("1", &results);
    wbxml_response(&r, as_wbxml, wbxml, request_id)
}

/// The Find response envelope ([MS-ASCMD] §2.2.1.2, §2.2.3.x): a
/// `<Status>` followed by `<Response>` children, each carrying a
/// `<Result>` whose status is the same code.
fn find_response_xml(status: &str, results: &str) -> String {
    if results.is_empty() {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><Find xmlns="Find:" xmlns:airsync="AirSync:" xmlns:email="Email:"><Status>{status}</Status><Response><Status>{status}</Status><Result></Result></Response></Find>"#
        )
    } else {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><Find xmlns="Find:" xmlns:airsync="AirSync:" xmlns:email="Email:"><Status>{status}</Status><Response><Status>{status}</Status>{results}</Response></Find>"#
        )
    }
}

/// Handle the `Store=GAL` form of the Search command ([MS-ASCMD] §4.13).
///
/// The GAL is the server directory, so this reuses the same
/// `DirectoryService` lookup ResolveRecipients uses and renders the result on
/// the Search code page with `<gal:*>` property children ([MS-ASCMD] §6.35).
async fn handle_gal_search(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    req: &SearchRequest,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    let _ = (username, password);
    let Some(directory) = state.directory.clone() else {
        let r = search_response_envelope("8", None, None, "", "");
        return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
    };
    let query = req.query_text.clone().unwrap_or_default();
    let range_start = req.range_start;
    let range_end = req.range_end.max(range_start);
    let contacts = match tokio::task::spawn_blocking(move || {
        directory.search_blocking(&query, Some(range_end + 1))
    })
    .await
    {
        Ok(Ok(result)) => result.contacts,
        Ok(Err(e)) => {
            tracing::warn!(request_id = %request_id, error = %e, "Search GAL directory lookup failed");
            let r = search_response_envelope("6", None, None, "", "");
            return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
        }
        Err(e) => {
            tracing::error!(request_id = %request_id, error = %e, "Search GAL directory task failed");
            let r = search_response_envelope("6", None, None, "", "");
            return xml_or_wbxml_response(wbxml, as_wbxml, &r, request_id);
        }
    };
    // The directory lookup is bounded by `range_end + 1`, so the number of
    // matches is only a lower bound on the real total when the window is
    // saturated ([MS-ASCMD] §2.2.3.184.3: <Total> is the total match count).
    let truncated = contacts.len() > range_end;
    let total = if truncated {
        // Report at least the highest index served + 1.
        range_end + 1
    } else {
        contacts.len()
    };
    let window = contacts
        .iter()
        .skip(range_start)
        .take(range_end - range_start + 1);
    let mut results_xml = String::new();
    for contact in window {
        let mut props = format!(
            "<GAL:DisplayName>{}</GAL:DisplayName>",
            xml_escape(&contact.display_name)
        );
        if let Some(title) = contact.title.as_deref() {
            let _ = write!(props, "<GAL:Title>{}</GAL:Title>", xml_escape(title));
        }
        if let Some(office) = contact.office.as_deref() {
            let _ = write!(props, "<GAL:Office>{}</GAL:Office>", xml_escape(office));
        }
        if let Some(company) = contact.company.as_deref() {
            let _ = write!(props, "<GAL:Company>{}</GAL:Company>", xml_escape(company));
        }
        if let Some(phone) = contact.phone.as_deref() {
            let _ = write!(
                props,
                "<GAL:Phone>{}</GAL:Phone><GAL:MobilePhone>{}</GAL:MobilePhone>",
                xml_escape(phone),
                xml_escape(phone)
            );
        }
        let _ = write!(
            props,
            "<GAL:EmailAddress>{}</GAL:EmailAddress>",
            xml_escape(&contact.email)
        );
        let _ = write!(
            results_xml,
            "<Result><Properties>{props}</Properties></Result>"
        );
    }
    let served = results_xml.matches("<Result>").count();
    let range_xml = if served == 0 {
        format!("{range_start}-{range_start}")
    } else {
        format!("{}-{}", range_start, range_start + served - 1)
    };
    let response = search_response_envelope(
        "1",
        Some(&range_xml),
        Some(total),
        &results_xml,
        " xmlns:GAL=\"GAL:\"",
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &response, request_id)
}

/// How long a `pending` SendMail ledger row (an UNKNOWN submission outcome)
/// blocks a resubmission of the same ClientId before the earlier attempt is
/// treated as failed. Long enough to cover a slow submission, short enough that
/// a genuinely failed send is not stuck.
const SENDMAIL_UNKNOWN_RETRY_AFTER_SECS: u64 = 300;

/// Handle EAS SendMail / SmartReply / SmartForward commands
/// (MS-ASCMD §2.2.1.17/2.2.1.19/2.2.1.20).
///
/// Per MS-ASCMD, these commands deliver a client-constructed MIME message
/// (`MIMEData`). The gateway parses that MIME with `mail-parser` to recover
/// the true envelope (From/To/Cc/Bcc), subject, bodies, and threading
/// headers; a structurally simple message is re-created losslessly via JMAP
/// EmailSubmission (SMTP fallback), while anything with attachments, S/MIME,
/// or nested parts is relayed byte-for-byte over SMTP — mail content is
/// never dropped or silently rewritten. SmartReply/SmartForward resolve the
/// referenced message via CollectionId/ItemId so In-Reply-To/References are
/// set even when the client omits them.
async fn handle_send_mail(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    xml: &str,
    wbxml: &Wbxml,
    as_wbxml: bool,
    request_id: &str,
) -> Response {
    if !state.cfg.email_enabled {
        return xml_or_wbxml_response(
            wbxml,
            as_wbxml,
            // Per MS-ASCMD §2.2.1.17, Status 4 = "Mailbox server error".
            // Returning Status 1 (Success) when email is disabled would cause
            // the client to believe the email was sent — silent email loss.
            r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">4</Status>"#,
            request_id,
        );
    }
    // Parse the EAS SendMail/SmartReply/SmartForward request and extract the
    // client-supplied MIME content plus (for SmartReply/SmartForward) the
    // referenced original message.
    let req = crate::email::parse_eas_sendmail(xml);
    let Some(mime_data_b64) = req.as_ref().and_then(|r| r.mime_data.clone()) else {
        // Per MS-ASCMD §2.2.1.17, Status 2 = "Protocol error" — the request
        // XML was malformed or missing required MIME content. Returning
        // Status 1 (Success) here would cause silent email loss.
        tracing::warn!(
            "EAS SendMail/SmartReply/SmartForward: failed to parse MIME content from request"
        );
        return xml_or_wbxml_response(
            wbxml,
            as_wbxml,
            r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">2</Status>"#,
            request_id,
        );
    };

    // Per MS-ASCMD §2.2.1.7, MIMEData is transported base64-encoded (as
    // WBXML opaque data in binary requests and as base64 text in XML
    // requests), so it must be decoded before parsing or relaying.
    let mime_data: Vec<u8> = {
        use base64::Engine;
        let value: String = mime_data_b64.split_whitespace().collect();
        match base64::engine::general_purpose::STANDARD.decode(&value) {
            Ok(decoded) => decoded,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "EAS SendMail/SmartReply/SmartForward: MIMEData is not valid base64"
                );
                return xml_or_wbxml_response(
                    wbxml,
                    as_wbxml,
                    r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">2</Status>"#,
                    request_id,
                );
            }
        }
    };

    let req_ref = req.as_ref();
    // The command name is recovered from the request's root element so this
    // handler works identically for all three commands. Only SmartReply
    // enriches threading headers from the referenced item
    // (MS-ASCMD §2.2.1.19/20 CollectionId + ItemId).
    let smart_kind = if xml.contains("<SmartReply") || xml.contains(":SmartReply") {
        crate::email::EasSmartKind::SmartReply
    } else if xml.contains("<SmartForward") || xml.contains(":SmartForward") {
        crate::email::EasSmartKind::SmartForward
    } else {
        crate::email::EasSmartKind::SendMail
    };
    let reference_item_id = if smart_kind == crate::email::EasSmartKind::SendMail {
        None
    } else {
        req_ref.and_then(|r| r.item_id.as_deref())
    };

    // [MS-ASCMD] §2.2.3.28: the ClientId identifies THIS send request, and the
    // server is expected to remember it (§2.2.3.177.8 status 118 "Message
    // Previously Sent"). The ledger below makes a client retry — a lost
    // response, a network drop — idempotent instead of submitting the message a
    // second time.
    let client_id = req_ref
        .and_then(|r| r.client_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty());
    if let Some(client_id) = client_id {
        // A pending ClientId is NOT released on elapsed time alone: the earlier
        // attempt's outcome is unknown, so reconcile it against the backend
        // first. A Sent copy carrying this message's `Message-ID` proves the
        // send happened → 118. No copy → the claim below decides (resend only
        // once the cool-down has expired).
        //
        // The reconciliation runs on EVERY retry, not only after the cool-down:
        // `claim_email_submission` releases an expired row on its own clock, so
        // a retry that OBSERVED a row still inside its cool-down and then lost
        // the race with the clock would otherwise resubmit without ever having
        // looked for the earlier attempt's Sent copy.
        if let Ok(Some((state_name, _age))) = state
            .storage
            .get_email_submission_state(username, client_id)
            .await
            && state_name == "pending"
        {
            // No Message-ID to reconcile by means the claim's cool-down expiry
            // below is the only release path; the ledger still prevents a
            // concurrent double submit.
            if let Some(message_id) = crate::email::mime_message_id(&mime_data) {
                {
                    match crate::email::reconcile_sent_copy(state, username, password, &message_id)
                        .await
                    {
                        Ok(true) => {
                            tracing::info!(
                                client_id,
                                "SendMail: the earlier attempt did reach the backend; reporting MessagePreviouslySent"
                            );
                            if let Err(e) = state
                                .storage
                                .set_email_submission_state(username, client_id, "submitted")
                                .await
                            {
                                tracing::error!(error = %e, "SendMail: failed to record the reconciled submission");
                            }
                            return xml_or_wbxml_response(
                                wbxml,
                                as_wbxml,
                                r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">118</Status>"#,
                                request_id,
                            );
                        }
                        Ok(false) => {}
                        Err(e) => {
                            // The outcome cannot be established: keep the
                            // ClientId blocked rather than risk a duplicate.
                            tracing::warn!(
                                error = %e,
                                client_id,
                                "SendMail: could not reconcile the earlier attempt; keeping it blocked"
                            );
                            return xml_or_wbxml_response(
                                wbxml,
                                as_wbxml,
                                r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">4</Status>"#,
                                request_id,
                            );
                        }
                    }
                }
            }
        }
        // ONE atomic claim decides the whole race ([MS-ASCMD] §2.2.3.28): a
        // confirmed submission answers 118 without resending, an unresolved
        // earlier attempt inside its cool-down answers retryably, and two
        // concurrent retries of the same ClientId cannot both submit — the
        // loser's conditional upsert matches no row. The claim also refreshes
        // the pending timestamp, so a resend after the cool-down starts a fresh
        // window instead of leaving the original (already expired) one behind.
        match state
            .storage
            .claim_email_submission(
                username,
                client_id,
                SENDMAIL_UNKNOWN_RETRY_AFTER_SECS as i64,
            )
            .await
        {
            Ok(crate::storage::EmailSubmissionClaim::Claimed) => {}
            Ok(crate::storage::EmailSubmissionClaim::AlreadySubmitted) => {
                tracing::info!(
                    client_id,
                    "SendMail: ClientId was already submitted; reporting MessagePreviouslySent"
                );
                return xml_or_wbxml_response(
                    wbxml,
                    as_wbxml,
                    r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">118</Status>"#,
                    request_id,
                );
            }
            Ok(crate::storage::EmailSubmissionClaim::InFlight) => {
                tracing::warn!(
                    client_id,
                    "SendMail: earlier attempt has an unknown outcome; refusing to resubmit yet"
                );
                return xml_or_wbxml_response(
                    wbxml,
                    as_wbxml,
                    r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">4</Status>"#,
                    request_id,
                );
            }
            // A failed claim must not silently disable the dedupe: answer
            // retryably rather than risk a second submission.
            Err(e) => {
                tracing::error!(error = %e, "SendMail: failed to claim the submission ledger");
                return xml_or_wbxml_response(
                    wbxml,
                    as_wbxml,
                    r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">4</Status>"#,
                    request_id,
                );
            }
        }
    }

    // Parse the MIME with mail-parser, re-express it via JMAP
    // EmailSubmission when it is structurally simple (lossless), otherwise
    // relay the bytes over SMTP with a minimal header rewrite and, when
    // SaveInSentItems is set, import the copy into Sent via JMAP Email/import.
    let send_result = crate::email::send_eas_mime_message(
        state,
        username,
        password,
        &mime_data,
        smart_kind,
        reference_item_id,
        req_ref.map(|r| r.save_in_sent).unwrap_or(true),
    )
    .await;
    if let Some(client_id) = client_id {
        // A confirmed send is `submitted` (a later retry answers 118); a
        // definitive failure is `rejected` (a retry may resend); an UNCONFIRMED
        // outcome stays `pending` so the cool-down above applies.
        let unconfirmed = send_result.as_ref().err().is_some_and(|e| {
            e.downcast_ref::<crate::jmap::SubmissionUnconfirmed>()
                .is_some()
        });
        let next = if send_result.is_ok() {
            Some("submitted")
        } else if unconfirmed {
            None
        } else {
            Some("rejected")
        };
        if let Some(next) = next
            && let Err(e) = state
                .storage
                .set_email_submission_state(username, client_id, next)
                .await
        {
            // The message was (or was not) sent either way; the ledger write is
            // best-effort here so a storage hiccup cannot turn a completed send
            // into a client-visible failure.
            tracing::error!(error = %e, state = next, "SendMail: failed to record the submission outcome");
        }
    }
    if let Err(e) = send_result {
        tracing::error!(
            error = %e,
            "Failed to send EAS SendMail/SmartReply/SmartForward message"
        );
        // [MS-ASCMD] §2.2.3.177.5: a message the backend is configured not to
        // accept because of its size is Status 5 ("the message is too large"),
        // not a generic 4. A permanent From rejection is Status 4.
        let status = if e.downcast_ref::<crate::jmap::MessageTooLarge>().is_some() {
            5
        } else {
            4
        };
        return xml_or_wbxml_response(
            wbxml,
            as_wbxml,
            &format!(
                r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">{status}</Status>"#
            ),
            request_id,
        );
    }

    // Per MS-ASCMD, SendMail/SmartReply/SmartForward return Status 1 on success
    xml_or_wbxml_response(
        wbxml,
        as_wbxml,
        r#"<?xml version="1.0" encoding="utf-8"?><Status xmlns="ComposeMail:">1</Status>"#,
        request_id,
    )
}

/// Request-scoped context for one EAS Sync command. Bundled into a struct so
/// `handle_sync_collections` stays under clippy's argument-count threshold.
#[derive(Clone, Copy)]
struct SyncCtx<'a> {
    state: &'a Arc<AppState>,
    username: &'a str,
    password: &'a SecretString,
    wbxml: &'a Wbxml,
    as_wbxml: bool,
    request_id: &'a str,
    device_id: &'a str,
    /// Global Sync `WindowSize` (direct child of the `Sync` element,
    /// MS-ASCMD §2.2.3.199), already clamped per spec (0 and >512 → 512).
    /// `None` = not sent by the client.
    global_window_size: Option<usize>,
}

/// True when `collection_id` names a built-in (system) EAS collection whose
/// content class is fully determined by the id itself, so a Class-omitted Sync
/// never needs the persisted `folder_map` to route it. User-created folders
/// (a FolderCreate ServerId: a JMAP mailbox id or a CalDAV collection href) are
/// deliberately NOT matched here and always go through the mapping lookup.
fn is_system_sync_collection(collection_id: &str) -> bool {
    // Email system folders (Inbox/Drafts/Deleted Items/Sent Items/Outbox/Junk).
    crate::email::is_eas_email_collection_id(collection_id)
        // Calendar.
        || collection_id == "1"
        // Contacts.
        || collection_id == "8"
        || collection_id.eq_ignore_ascii_case("contacts")
        // Tasks and Notes.
        || collection_id == crate::tasks::TASKS_COLLECTION_ID
        || collection_id.eq_ignore_ascii_case("tasks")
        || collection_id == crate::tasks::NOTES_COLLECTION_ID
        || collection_id.eq_ignore_ascii_case("notes")
}

/// Handle a multi-collection EAS Sync command.
///
/// Per MS-ASCMD §2.2.3.31.2, a Sync request can contain 1..N Collection elements.
/// Android clients (including Gmail's Exchange account) typically send all folders
/// in a single Sync request. This function processes each collection independently
/// and combines the responses into a single multi-collection Sync response.
async fn handle_sync_collections(ctx: &SyncCtx<'_>, collections: &[SyncCollection]) -> Response {
    let SyncCtx {
        state,
        username,
        password,
        wbxml,
        as_wbxml,
        request_id,
        device_id,
        global_window_size,
    } = *ctx;
    let mut collection_responses: Vec<String> = Vec::new();

    // One owner-identity snapshot per REQUEST: every calendar collection below
    // would otherwise re-run the two owner-wide `item_map` scans
    // `CalendarIdentity::load` performs. Anything that writes a mapping
    // invalidates it (see the mutation arm and `perform_sync`).
    let identity_cache = sync::SyncIdentityCache::new();

    // Remaining global WindowSize budget (MS-ASCMD §2.2.3.199: the WindowSize
    // child of the Sync element "impose[s] a global limit on the number of
    // changes that are returned by the server"). `None` = the client sent no
    // global WindowSize, so only per-collection windows apply.
    let mut remaining_global: Option<usize> = global_window_size;

    for coll in collections {
        // "The server will stop processing after the global WindowSize has
        // been filled and simply not process the remaining collections. Any
        // server-side changes that are pending in the unprocessed collections
        // are picked up in the next synchronization." (MS-ASCMD §2.2.3.199)
        if remaining_global == Some(0) {
            tracing::debug!(
                request_id = %request_id,
                "Global WindowSize exhausted; skipping remaining Sync collections"
            );
            continue;
        }

        let collection_id = coll.collection_id.as_deref().unwrap_or("1");
        let state_collection_id = scoped_collection_id(collection_id, device_id);
        let incoming_key = coll.sync_key.as_deref().unwrap_or("0");
        // Sticky <Options> ([MS-ASCMD] §2.2.3.125.6): "If the Options block
        // is not included in a request, the previous Options block is used.
        // Whenever the client specifies new options … the server MUST replace
        // the original Options block with the new Options block." Resolved
        // against the per-device collection's last stored block and persisted
        // so a mid-session gateway restart cannot silently drop body
        // preferences Outlook sent on the initial SyncKey-0 request.
        let sticky = state
            .storage
            .get_sync_collection_options(username, &state_collection_id)
            .await
            .ok()
            .flatten();
        let resolved_options = crate::eas_sync_options::EasSyncCollectionOptions::resolve_sticky(
            sticky,
            coll.options.clone(),
        );
        if let Some(opts) = resolved_options.as_ref()
            && let Err(e) = state
                .storage
                .set_sync_collection_options(username, &state_collection_id, opts)
                .await
        {
            tracing::warn!(request_id = %request_id, error = %e, "Failed to persist sticky Sync options");
        }
        // This collection's effective response window: the per-collection
        // WindowSize (spec clamps 0 and >512 to 512; absent = 100) capped by
        // the remaining global budget.
        let effective_collection_window = effective_sync_window(coll.window_size, remaining_global);
        // Per MS-ASCMD §2.2.3.30, <Class> is optional in Sync requests.
        // When absent, infer from CollectionId using the central EAS email
        // folder mapping; ID "1" is Calendar. Previously, defaulting to "Calendar" caused
        // email Sync requests to be routed to the calendar path, returning
        // zero email items (the root cause of "no emails in Gmail on Android").
        //
        // A user-created mail folder ([MS-ASCMD] §2.2.1.3) has a CollectionId
        // that is neither a system id nor a role; when <Class> is absent the
        // persisted `folder_map` mapping is consulted so such a request reaches
        // the email handler (its backend_kind is "jmap") instead of falling
        // through to the "unsupported collection" Status 4. The SAME mapping
        // disambiguates a user-created calendar-family folder (a CalDAV
        // collection, Type 13), so it is read ONCE and reused by both the
        // email and calendar inference.
        //
        // A transient storage read failure must NOT be flattened to "no
        // mapping": an omitted-Class custom folder would then fall through to
        // the unsupported-collection Status 4 and never sync. Fail closed
        // (retryable Status 6) for THIS collection so the next Sync re-reads
        // the mapping, matching the class-specific handlers' own fail-closed
        // resolution. A SYSTEM collection's class is inferable from its id
        // alone, so the mapping is not consulted for it (and its read can never
        // block it).
        let mapped_backend_kind: Option<String> = if coll.class.is_none()
            && !is_system_sync_collection(collection_id)
        {
            match state.storage.get_folder(username, collection_id).await {
                Ok(row) => row.map(|r| r.backend_kind),
                Err(e) => {
                    tracing::warn!(
                        request_id = %request_id,
                        collection_id = %collection_id,
                        error = %e,
                        "Failed to read folder mapping for Class-omitted Sync; deferring"
                    );
                    collection_responses.push(format!(
                        "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>5</Status></Collection>",
                        xml_escape(coll.class.as_deref().unwrap_or("")),
                        xml_escape(incoming_key),
                        xml_escape(collection_id)
                    ));
                    continue;
                }
            }
        } else {
            None
        };
        let is_email = match coll.class.as_deref() {
            Some(c) if c.eq_ignore_ascii_case("Email") => true,
            Some(_) => crate::email::is_eas_email_collection_id(collection_id),
            None => {
                crate::email::is_eas_email_collection_id(collection_id)
                    || mapped_backend_kind.as_deref() == Some("jmap")
            }
        };

        // Determine if this is Calendar sync. Collection ID "1" is Calendar.
        // When <Class> is absent, a mapped CalDAV collection (a user-created
        // calendar-family folder, [MS-ASCMD] §2.2.3.186.2 Type 13) is Calendar
        // too: without this inference the request would fall through to the
        // unsupported-collection Status 4 and the folder could never sync.
        let is_calendar = coll
            .class
            .as_deref()
            .map(|c| c.eq_ignore_ascii_case("Calendar"))
            .unwrap_or_else(|| {
                collection_id == "1" || mapped_backend_kind.as_deref() == Some("caldav")
            });

        // Determine if this is Contacts sync. Per MS-ASCMD, Contacts class is "Contacts".
        // Collection ID for contacts is often "8" (the Contacts folder).
        let is_contacts = coll
            .class
            .as_deref()
            .map(|c| c.eq_ignore_ascii_case("Contacts"))
            .unwrap_or_else(|| {
                collection_id == "8" || collection_id.eq_ignore_ascii_case("contacts")
            });

        // Determine if this is Tasks sync. Per MS-ASCMD, Tasks class is "Tasks".
        // Collection ID "7" is the default Tasks folder.
        let is_tasks = coll
            .class
            .as_deref()
            .map(|c| c.eq_ignore_ascii_case("Tasks"))
            .unwrap_or_else(|| {
                collection_id == crate::tasks::TASKS_COLLECTION_ID
                    || collection_id.eq_ignore_ascii_case("tasks")
            });

        // Determine if this is Notes sync. Per MS-ASCMD, Notes class is "Notes".
        // Collection ID "10" is the default Notes folder.
        let is_notes = coll
            .class
            .as_deref()
            .map(|c| c.eq_ignore_ascii_case("Notes"))
            .unwrap_or_else(|| {
                collection_id == crate::tasks::NOTES_COLLECTION_ID
                    || collection_id.eq_ignore_ascii_case("notes")
            });

        // Email-class client mutations the gateway must apply before
        // rendering the delta: flag/read <Change> and <Delete> ([MS-ASEMAIL]
        // §3.2.5.4.2). Matched on the raw AirSync tags; the Email class never
        // uses <Add> in a Sync request (drafts go through ComposeMail).
        let has_email_mutations = coll.xml.contains("<Change>") || coll.xml.contains("<Delete>");
        // [MS-ASCMD] §2.2.3.181.4: a non-zero SyncKey MUST match the key this
        // collection last issued. Validate it BEFORE applying the client's
        // flag/read/delete mutations, exactly as the Calendar branch below does:
        // a request whose window is rejected must not mutate the mailbox, and a
        // stale-key RETRY must not re-apply the mutations. A MISSING key cannot
        // be resumed, so it is stale; a storage READ failure is NOT evidence
        // that the client's key is obsolete — it is a retryable server error
        // with the incoming key echoed.
        if is_email && state.can_read_email() && incoming_key != "0" {
            let key_state = state
                .storage
                .get_sync_key(username, &state_collection_id)
                .await;
            let (stale, read_failed) = match key_state {
                Ok(Some((stored, _))) => (stored != incoming_key, false),
                Ok(None) => (true, false),
                Err(e) => {
                    tracing::warn!(
                        request_id = %request_id,
                        collection_id = %collection_id,
                        error = %e,
                        "Email SyncKey read failed; answering a retryable server error"
                    );
                    (false, true)
                }
            };
            if read_failed || stale {
                collection_responses.push(if read_failed {
                    format!(
                        "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>5</Status></Collection>",
                        xml_escape(incoming_key),
                        xml_escape(collection_id)
                    )
                } else {
                    format!(
                        "<Collection><Class>Email</Class><SyncKey>0</SyncKey><CollectionId>{}</CollectionId><Status>3</Status></Collection>",
                        xml_escape(collection_id)
                    )
                });
                continue;
            }
        }
        let coll_xml = if is_email {
            if state.can_read_email() {
                // `None` means the client's mutations could not be applied. The
                // whole collection is then answered with a retryable Status 5
                // and the delta is NOT rendered: running it would advance the
                // SyncKey past changes the client never received while its own
                // flag/read/delete edits were dropped. Injecting a nested
                // `<Collection>` into the delta (the previous behavior) also
                // produced a malformed response.
                let email_mutation_responses = if has_email_mutations {
                    match apply_email_client_mutations(
                        state,
                        username,
                        password,
                        collection_id,
                        &coll.xml,
                        coll.deletes_as_moves,
                    )
                    .await
                    {
                        Ok(resp) => Some(resp),
                        Err(e) => {
                            tracing::warn!(
                                request_id = %request_id,
                                error = %e,
                                "Email mutation apply failed, returning retryable Status 5"
                            );
                            None
                        }
                    }
                } else {
                    Some(String::new())
                };
                let email_sync_result = match email_mutation_responses {
                    None => Err(anyhow::anyhow!(
                        "client email mutations could not be applied; retry the Sync"
                    )),
                    Some(responses) => match handle_email_sync(&EmailSyncRequestCtx {
                        state,
                        username,
                        password,
                        collection_id,
                        state_collection_id: &state_collection_id,
                        incoming_sync_key: incoming_key,
                        window: effective_collection_window,
                        options: resolved_options.as_ref(),
                        conversation_mode: coll.conversation_mode,
                        get_changes: coll.get_changes,
                    })
                    .await
                    {
                        Ok(xml_str) => Ok(crate::email::inject_collection_responses(
                            xml_str, &responses,
                        )),
                        Err(e) => Err(e),
                    },
                };
                match email_sync_result {
                    Ok(xml_str) => xml_str,
                    Err(e) if e.downcast_ref::<EmailPrimeRequired>().is_some() => {
                        // [MS-ASCMD] §2.2.3.177.8 status 3 with SyncKey 0: the
                        // client discards its key and re-primes the collection.
                        format!(
                            "<Collection><Class>Email</Class><SyncKey>0</SyncKey><CollectionId>{}</CollectionId><Status>3</Status></Collection>",
                            xml_escape(collection_id)
                        )
                    }
                    Err(e) => {
                        // [MS-ASCMD] §2.2.3.177.17: Status 6 is an ITEM-scoped
                        // "client/server conversion" error ("Stop sending the
                        // item. This is not a transient condition"), so it must
                        // not signal a retryable server-side failure such as a
                        // transient `Mailbox/query` lookup. Answer Status 5
                        // ("Server error", GLOBAL scope: "frequently a transient
                        // condition … Retry the synchronization") with the
                        // incoming key untouched so the next Sync retries.
                        tracing::warn!(
                            request_id = %request_id,
                            error = %e,
                            "Email sync failed, returning retryable Status 5"
                        );
                        format!(
                            "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>5</Status></Collection>",
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        )
                    }
                }
            } else {
                let new_sync_key = Uuid::new_v4().simple().to_string();
                // A key the client is told but the gateway never stored would be
                // rejected as stale on the very next non-zero Sync (Status 3), so
                // the client re-primes forever while storage is failing. Answer
                // the retryable Status 5 with the incoming key instead.
                match state
                    .storage
                    .set_sync_key(username, &state_collection_id, &new_sync_key, None)
                    .await
                {
                    Ok(()) => format!(
                        "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status></Collection>",
                        xml_escape(&new_sync_key),
                        xml_escape(collection_id)
                    ),
                    Err(e) => {
                        tracing::warn!(request_id = %request_id, error = %e, "Failed to set email sync key; deferring");
                        format!(
                            "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>5</Status></Collection>",
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        )
                    }
                }
            }
        } else if is_calendar {
            let coll_xml_ref = &coll.xml;
            let owner = crate::ews::owner_from_username(username);
            let calendar_folder_id = crate::ews_folders::folder_id_for(
                owner,
                crate::ews_folders::DistinguishedFolder::Calendar,
            );
            let enforcement = PermissionEnforcement::new(&state.storage);
            let perm_ctx = PermissionContext::new(
                username.to_string(),
                owner.to_string(),
                calendar_folder_id.clone(),
            );

            let has_mutations = coll_xml_ref.contains("<Add")
                || coll_xml_ref.contains("<Change")
                || coll_xml_ref.contains("<Delete")
                || coll_xml_ref.contains(":Add")
                || coll_xml_ref.contains(":Change")
                || coll_xml_ref.contains(":Delete");

            // [MS-ASCMD] §2.2.3.181.4: a non-zero SyncKey MUST match the key
            // this collection last issued. Validate it BEFORE applying client
            // mutations: applying them first would PUT the Adds and record them
            // in the delivery ledger, and only then be answered with Status 3, so
            // the re-prime that follows would treat them as already delivered.
            // A MISSING key cannot be resumed, so it is stale; a storage READ
            // failure is NOT evidence that the client's key is obsolete —
            // answering Status 3 would tell it to throw the window away and
            // re-prime. Report the read failure separately as a retryable server
            // error with the incoming key untouched.
            let (stale_sync_key, stale_key_read_failed) = if incoming_key == "0" {
                (false, false)
            } else {
                match state
                    .storage
                    .get_sync_key(username, &state_collection_id)
                    .await
                {
                    Ok(Some((stored, _))) => (stored != incoming_key, false),
                    Ok(None) => (true, false),
                    Err(e) => {
                        tracing::warn!(
                            request_id = %request_id,
                            collection_id = %collection_id,
                            error = %e,
                            "SyncKey read failed; answering a retryable server error"
                        );
                        (false, true)
                    }
                }
            };

            let mut mutation_responses = String::new();
            let proceed = if has_mutations {
                let mut ok = true;
                if coll_xml_ref.contains("<Add") || coll_xml_ref.contains(":Add") {
                    match enforcement.can_create_item(&perm_ctx).await {
                        Ok(allowed) => ok &= allowed,
                        Err(e) => {
                            tracing::warn!(
                                request_id = %request_id,
                                collection_id = %collection_id,
                                error = %e,
                                "Permission check failed for can_create_item"
                            );
                            ok = false;
                        }
                    }
                }
                if ok && (coll_xml_ref.contains("<Change") || coll_xml_ref.contains(":Change")) {
                    match enforcement.can_edit_item(&perm_ctx).await {
                        Ok(allowed) => ok &= allowed,
                        Err(e) => {
                            tracing::warn!(
                                request_id = %request_id,
                                collection_id = %collection_id,
                                error = %e,
                                "Permission check failed for can_edit_item"
                            );
                            ok = false;
                        }
                    }
                }
                if ok && (coll_xml_ref.contains("<Delete") || coll_xml_ref.contains(":Delete")) {
                    match enforcement.can_delete_item(&perm_ctx).await {
                        Ok(allowed) => ok &= allowed,
                        Err(e) => {
                            tracing::warn!(
                                request_id = %request_id,
                                collection_id = %collection_id,
                                error = %e,
                                "Permission check failed for can_delete_item"
                            );
                            ok = false;
                        }
                    }
                }
                ok
            } else {
                true
            };

            // Compute the result XML, handling errors inline
            let result_xml = if stale_key_read_failed {
                // [MS-ASCMD] §2.2.3.177.17: Status 5 is a GLOBAL-scope server
                // error ("frequently a transient condition … Retry the
                // synchronization"); the incoming key is echoed untouched so the
                // retry resumes the same window.
                format!(
                    "<Collection><Class>Calendar</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>5</Status></Collection>",
                    xml_escape(incoming_key),
                    xml_escape(collection_id)
                )
            } else if stale_sync_key {
                format!(
                    "<Collection><Class>Calendar</Class><SyncKey>0</SyncKey><CollectionId>{}</CollectionId><Status>3</Status></Collection>",
                    xml_escape(collection_id)
                )
            } else if has_mutations && !proceed {
                tracing::warn!(
                    request_id = %request_id,
                    collection_id = %collection_id,
                    "Calendar mutation permission denied"
                );
                format!(
                    "<Collection><Class>Calendar</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>4</Status></Collection>",
                    xml_escape(incoming_key),
                    xml_escape(collection_id)
                )
            } else if has_mutations {
                match sync::apply_client_sync_mutations(
                    state.clone(),
                    username,
                    &state_collection_id,
                    username,
                    password.expose_secret(),
                    coll_xml_ref,
                )
                .await
                {
                    Ok(results) => {
                        mutation_responses = sync::render_client_mutation_responses(&results);
                        // The mutations just wrote `item_map` rows the cached
                        // identity snapshot predates: drop it so this
                        // collection's delta (and every later collection)
                        // resolves ServerIds against the current state.
                        identity_cache.invalidate();
                        // Continue to sync below
                        String::new() // marker to indicate we should still sync
                    }
                    Err(e) => {
                        tracing::error!(
                            "request_id={} failed applying Sync mutations: {}",
                            request_id,
                            e
                        );
                        format!(
                            "<Collection><Class>Calendar</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        )
                    }
                }
            } else {
                // No mutations; will sync directly below
                String::new()
            };

            // If result_xml is non-empty, that's our final collection response
            // otherwise, we need to call perform_sync
            if result_xml.is_empty() {
                let opts = SyncOptions {
                    window_size: effective_collection_window,
                    get_changes: coll.get_changes,
                    // FilterType is a child of <Options> for every class
                    // ([MS-ASCMD] §2.2.3.68.2); the sticky block carries it
                    // across requests.
                    filter_start: resolved_options
                        .as_ref()
                        .and_then(|o| o.filter_type)
                        .map(filter_type_to_start)
                        .unwrap_or_else(|| chrono::Utc::now() - ChronoDuration::weeks(52)),
                    // The same sticky block drives body negotiation
                    // ([MS-ASAIRS] §2.2.2.12) for every rendered item.
                    body_options: resolved_options.clone().unwrap_or_default(),
                };
                match sync::perform_sync(&sync::PerformSyncParams {
                    state: state.clone(),
                    owner: username,
                    collection_id,
                    state_collection_id: &state_collection_id,
                    incoming_sync_key: incoming_key,
                    content_class: "Calendar",
                    opts,
                    username,
                    password: password.expose_secret(),
                    client_mutation_responses: &mutation_responses,
                    identity_cache: Some(&identity_cache),
                })
                .await
                {
                    Ok(resp_xml) => extract_inner_collection(&resp_xml),
                    Err(e) => {
                        tracing::error!("request_id={} Sync Error: {}", request_id, e);
                        format!(
                            "<Collection><Class>Calendar</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        )
                    }
                }
            } else {
                result_xml
            }
        } else if is_contacts {
            // Contacts sync via CardDAV with client mutation support.
            // Yields this collection's XML (rather than returning early) so
            // multi-collection Sync responses keep every collection and the
            // global WindowSize budget can be honored across them.
            let mut contact_mutation_responses = String::new();

            // Setup permission enforcement for contacts
            let coll_xml_ref = &coll.xml;
            let owner = crate::ews::owner_from_username(username);
            // Determine folder ID for permission checks (use collection_id)
            let folder_id = if collection_id == "8" {
                "8".to_string()
            } else {
                collection_id.to_string()
            };
            let enforcement = PermissionEnforcement::new(&state.storage);
            let perm_ctx =
                PermissionContext::new(username.to_string(), owner.to_string(), folder_id.clone());

            // Detect if there are client mutations (Add/Change/Delete)
            let has_mutations = coll_xml_ref.contains("<Add")
                || coll_xml_ref.contains("<Change")
                || coll_xml_ref.contains("<Delete")
                || coll_xml_ref.contains(":Add")
                || coll_xml_ref.contains(":Change")
                || coll_xml_ref.contains(":Delete");

            // Error short-circuit: set once, checked before the server-side
            // change delivery below.
            let mut error_xml: Option<String> = None;

            // Apply client mutations if present
            if has_mutations {
                // Permission checks similar to calendar
                let mut ok = true;
                if coll_xml_ref.contains("<Add") || coll_xml_ref.contains(":Add") {
                    match enforcement.can_create_item(&perm_ctx).await {
                        Ok(allowed) => ok &= allowed,
                        Err(e) => {
                            tracing::warn!(request_id = %request_id, collection_id = %collection_id, error = %e, "Permission check failed for can_create_item (contacts)");
                            ok = false;
                        }
                    }
                }
                if ok && (coll_xml_ref.contains("<Change") || coll_xml_ref.contains(":Change")) {
                    match enforcement.can_edit_item(&perm_ctx).await {
                        Ok(allowed) => ok &= allowed,
                        Err(e) => {
                            tracing::warn!(request_id = %request_id, collection_id = %collection_id, error = %e, "Permission check failed for can_edit_item (contacts)");
                            ok = false;
                        }
                    }
                }
                if ok && (coll_xml_ref.contains("<Delete") || coll_xml_ref.contains(":Delete")) {
                    match enforcement.can_delete_item(&perm_ctx).await {
                        Ok(allowed) => ok &= allowed,
                        Err(e) => {
                            tracing::warn!(request_id = %request_id, collection_id = %collection_id, error = %e, "Permission check failed for can_delete_item (contacts)");
                            ok = false;
                        }
                    }
                }

                if !ok {
                    // Permission denied for mutations
                    error_xml = Some(format!(
                        "<Collection><Class>Contacts</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>4</Status></Collection>",
                        xml_escape(incoming_key),
                        xml_escape(collection_id)
                    ));
                } else {
                    // Apply the client mutations
                    match crate::contacts::apply_contacts_mutations(
                        state,
                        username,
                        password.expose_secret(),
                        coll_xml_ref,
                    )
                    .await
                    {
                        Ok(results) => {
                            contact_mutation_responses =
                                crate::contacts::render_contacts_mutation_responses(&results);
                        }
                        Err(e) => {
                            tracing::error!(request_id = %request_id, error = %e, "Failed to apply contacts mutations");
                            error_xml = Some(format!(
                                "<Collection><Class>Contacts</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                                xml_escape(incoming_key),
                                xml_escape(collection_id)
                            ));
                        }
                    }
                }
            }

            match error_xml {
                Some(xml) => xml,
                None => {
                    // Perform server-side sync to fetch changes (after applying
                    // client mutations), windowed per MS-ASCMD §2.2.3.199.
                    match crate::contacts::sync_contacts(
                        state,
                        username,
                        password.expose_secret(),
                        Some(incoming_key),
                        device_id,
                        Some(effective_collection_window),
                    )
                    .await
                    {
                        Ok(result) => {
                            // Fetch the new sync key stored by sync_contacts
                            let new_sync_key = match state
                                .storage
                                .get_sync_key(username, &state_collection_id)
                                .await
                            {
                                Ok(Some((key, _))) => key,
                                Ok(None) => Uuid::new_v4().simple().to_string(),
                                Err(_) => {
                                    tracing::warn!(request_id = %request_id, collection_id = %collection_id, "Failed to get sync key for contacts, generating fresh");
                                    Uuid::new_v4().simple().to_string()
                                }
                            };
                            let more_tag = if result.more_available {
                                "<MoreAvailable/>"
                            } else {
                                ""
                            };
                            format!(
                                "<Collection><Class>Contacts</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status>{}{}<Commands>{}</Commands></Collection>",
                                xml_escape(&new_sync_key),
                                xml_escape(collection_id),
                                more_tag,
                                contact_mutation_responses,
                                result.commands_xml
                            )
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "Contacts sync failed");
                            format!(
                                "<Collection><Class>Contacts</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                                xml_escape(incoming_key),
                                xml_escape(collection_id)
                            )
                        }
                    }
                }
            }
        } else if is_tasks {
            handle_local_content_sync(&LocalContentSyncCtx {
                state,
                username,
                password: password.expose_secret(),
                collection_id,
                state_collection_id: &state_collection_id,
                incoming_key,
                coll,
                kind: LocalContentKind::Tasks,
                global_budget: remaining_global,
            })
            .await
        } else if is_notes {
            handle_local_content_sync(&LocalContentSyncCtx {
                state,
                username,
                password: password.expose_secret(),
                collection_id,
                state_collection_id: &state_collection_id,
                incoming_key,
                coll,
                kind: LocalContentKind::Notes,
                global_budget: remaining_global,
            })
            .await
        } else {
            // Truly unsupported collection type.
            tracing::warn!(
                request_id = %request_id,
                collection_id = %collection_id,
                class = coll.class.as_deref().unwrap_or("(none)"),
                "Unsupported collection type for Sync; rejecting"
            );
            format!(
                "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>4</Status></Collection>",
                xml_escape(coll.class.as_deref().unwrap_or("")),
                xml_escape(incoming_key),
                xml_escape(collection_id)
            )
        };

        collection_responses.push(coll_xml.clone());

        // Global WindowSize accounting: subtract this collection's delivered
        // commands from the remaining budget (MS-ASCMD §2.2.3.199).
        if let Some(remaining) = remaining_global {
            remaining_global = Some(remaining.saturating_sub(count_sync_commands(&coll_xml)));
        }
    }

    // Build multi-collection response
    let collections_xml = collection_responses.join("");
    let resp_xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Sync xmlns="AirSync:" xmlns:Email="Email:" xmlns:Email2="Email2:" xmlns:Calendar="Calendar:" xmlns:Contacts="Contacts:" xmlns:Tasks="Tasks:" xmlns:Notes="Notes:" xmlns:AirSyncBase="AirSyncBase:"><Collections>{collections_xml}</Collections></Sync>"#
    );
    xml_or_wbxml_response(wbxml, as_wbxml, &resp_xml, request_id)
}

/// Extract the inner `<Collection>...</Collection>` element from a single-collection
/// Sync response produced by `perform_sync`. This strips the outer envelope
/// (`<Sync><Collections>...</Collections></Sync>`) to allow nesting inside
/// a multi-collection response.
fn extract_inner_collection(resp_xml: &str) -> String {
    // Find the start of a <Collection> element (avoid matching <Collections>)
    let start = resp_xml
        .find("<Collection>")
        .or_else(|| resp_xml.find("<Collection "));
    let end = resp_xml.rfind("</Collection>");
    if let (Some(start), Some(end)) = (start, end) {
        let end_full = end + "</Collection>".len();
        return resp_xml[start..end_full].to_string();
    }
    // Fallback: return the whole XML as-is
    resp_xml.to_string()
}
/// Identifies which gateway-local content class a Sync collection targets.
#[derive(Clone, Copy)]
enum LocalContentKind {
    Tasks,
    Notes,
}

impl LocalContentKind {
    fn class_name(self) -> &'static str {
        match self {
            LocalContentKind::Tasks => "Tasks",
            LocalContentKind::Notes => "Notes",
        }
    }

    /// Change-journal `resource_href` discriminator for this content class.
    fn resource_href(self) -> &'static str {
        match self {
            LocalContentKind::Tasks => "task",
            LocalContentKind::Notes => "note",
        }
    }
}

/// Request-scoped context for one gateway-local Tasks/Notes Sync collection,
/// mirroring `SyncCtx` so the handler stays under clippy's argument-count
/// threshold.
#[derive(Clone, Copy)]
struct LocalContentSyncCtx<'a> {
    state: &'a Arc<AppState>,
    username: &'a str,
    password: &'a str,
    collection_id: &'a str,
    state_collection_id: &'a str,
    incoming_key: &'a str,
    coll: &'a SyncCollection,
    kind: LocalContentKind,
    global_budget: Option<usize>,
}

/// Handle a Sync collection for the gateway-local Tasks or Notes store.
///
/// Unlike Calendar/Email/Contacts (which diff an upstream JMAP/CardDAV state),
/// these namespaces live entirely in the gateway's SQLite store, so each Sync
/// renders the full owned set as `<Add>` elements. The collection still follows
/// the MS-ASCMD Sync contract: the incoming SyncKey is validated (Status 3 on
/// mismatch, per §2.2.3.177.17), the returned SyncKey is rotated and tied to the
/// current change-journal sequence (so Ping/direct-push can detect further
/// changes without a full resend), server changes are wrapped in `<Commands>`,
/// and GetChanges/WindowSize are honoured. A malformed command body is reported
/// as a protocol error (Status 4) rather than silently truncating mutations.
async fn handle_local_content_sync(ctx: &LocalContentSyncCtx<'_>) -> String {
    let LocalContentSyncCtx {
        state,
        username,
        password,
        collection_id,
        state_collection_id,
        incoming_key,
        coll,
        kind,
        global_budget,
    } = *ctx;
    let class = kind.class_name();

    // A non-zero incoming key must match the last key issued for this
    // collection, otherwise the client must re-prime with SyncKey 0
    // (MS-ASCMD Status 3). This runs BEFORE any mutation is applied: a
    // rejected request must have no side effects it cannot acknowledge.
    if incoming_key != "0" {
        let valid = match state
            .storage
            .get_sync_key(username, state_collection_id)
            .await
        {
            Ok(Some((stored, _))) => stored == incoming_key,
            _ => false,
        };
        if !valid {
            return format!(
                "<Collection><Class>{}</Class><SyncKey>0</SyncKey><CollectionId>{}</CollectionId><Status>3</Status></Collection>",
                class,
                xml_escape(collection_id)
            );
        }
    }

    // A windowed initial sync may still be in progress: its keyset cursor
    // (highest delivered server_id) makes this Sync resume the live set
    // instead of restarting it.
    let pending_cursor = state
        .storage
        .get_local_sync_cursor(username, state_collection_id)
        .await
        .unwrap_or(None);

    // §16 stale-watermark guard: the client is resuming from a journal
    // position that pruning has already erased part of (a device offline
    // longer than the pruning safety window, or one whose watermark the
    // floor scan could not observe). The delta it asks for cannot be
    // reconstructed, so force a clean full resync (Sync status 3) instead of
    // silently resuming across a re-keyed gap. A continuation window is
    // anchored to its cursor's `base_seq`; a delta to the stored `seq:`
    // token. `incoming_key == "0"` is itself a full resync and never stale.
    //
    // This MUST precede mutation application: otherwise a stale-key request
    // that also carries Add/Change/Delete commands would apply them and then
    // return Status 3 with no `<Responses>` acknowledgement, leaving the
    // client unable to reconcile the applied changes.
    if incoming_key != "0" {
        // Mirror exactly what the delta/continuation branches will resume from:
        // a continuation window's cursor `base_seq`, else the stored `seq:`
        // token (an unreadable token resumes from 0 — a full journal replay,
        // which pruning may have made impossible).
        let resume_seq = match pending_cursor.as_ref() {
            Some((_, cursor_base)) => *cursor_base,
            None => state
                .storage
                .get_sync_key(username, state_collection_id)
                .await
                .ok()
                .flatten()
                .and_then(|(_, token)| token)
                .and_then(|t| t.strip_prefix("seq:").and_then(|n| n.parse::<i64>().ok()))
                .unwrap_or(0),
        };
        // Fail CLOSED: a floor-lookup error is treated as stale so the client
        // re-primes; assuming "not stale" could let it resume across a gap.
        if state
            .storage
            .journal_window_stale(username, resume_seq)
            .await
            .unwrap_or(true)
        {
            tracing::info!(
                collection_id = %collection_id,
                class = class,
                resume_seq,
                "Stale {} watermark below the pruned journal floor; forcing full resync",
                class
            );
            // Conditionally abandon the in-flight window cursor: only clear
            // the exact cursor we scanned, so a cursor persisted by a
            // concurrent SyncKey 0 prime is never erased.
            if let Some((last_key, cursor_base)) = pending_cursor.as_ref()
                && let Err(e) = state
                    .storage
                    .clear_local_sync_cursor_if(
                        username,
                        state_collection_id,
                        last_key,
                        *cursor_base,
                    )
                    .await
            {
                tracing::warn!(error = %e, "Failed to clear stale {} sync cursor", class);
            }
            return format!(
                "<Collection><Class>{}</Class><SyncKey>0</SyncKey><CollectionId>{}</CollectionId><Status>3</Status></Collection>",
                class,
                xml_escape(collection_id)
            );
        }
    }

    // Parse and apply client mutations (Add/Change/Delete). A malformed command
    // body is a protocol error (Status 4) rather than silently truncating the set.
    let mut mutation_responses = String::new();
    match kind {
        LocalContentKind::Tasks => {
            let mutations = match crate::tasks::parse_task_mutations(&coll.xml) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(
                        collection_id = %collection_id,
                        class = class,
                        error = %e,
                        "Malformed {} Sync body",
                        class
                    );
                    return format!(
                        "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>4</Status></Collection>",
                        class,
                        xml_escape(incoming_key),
                        xml_escape(collection_id)
                    );
                }
            };
            if !mutations.is_empty() {
                match crate::tasks::apply_task_mutations(
                    state,
                    username,
                    password,
                    collection_id,
                    &mutations,
                )
                .await
                {
                    Ok(results) => {
                        mutation_responses = crate::tasks::render_mutation_responses(&results);
                    }
                    Err(e) => {
                        tracing::error!(
                            collection_id = %collection_id,
                            class = class,
                            error = %e,
                            "Failed to apply {} mutations",
                            class
                        );
                        return format!(
                            "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                            class,
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        );
                    }
                }
            }
        }
        LocalContentKind::Notes => {
            let mutations = match crate::tasks::parse_note_mutations(&coll.xml) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(
                        collection_id = %collection_id,
                        class = class,
                        error = %e,
                        "Malformed {} Sync body",
                        class
                    );
                    return format!(
                        "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>4</Status></Collection>",
                        class,
                        xml_escape(incoming_key),
                        xml_escape(collection_id)
                    );
                }
            };
            if !mutations.is_empty() {
                match crate::tasks::apply_note_mutations(
                    state,
                    username,
                    password,
                    collection_id,
                    &mutations,
                )
                .await
                {
                    Ok(results) => {
                        mutation_responses = crate::tasks::render_mutation_responses(&results);
                    }
                    Err(e) => {
                        tracing::error!(
                            collection_id = %collection_id,
                            class = class,
                            error = %e,
                            "Failed to apply {} mutations",
                            class
                        );
                        return format!(
                            "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                            class,
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        );
                    }
                }
            }
        }
    }

    // Reconcile the mirror against the Stalwart CalDAV collection BEFORE the
    // change-journal is read, so backend edits (from any CalDAV client) land
    // in this response and the delivered watermark covers them. Reconcile
    // failures and timeout expiry degrade to the mirror's current state — the
    // collection still syncs, just without this round's remote deltas. The
    // aggregate timeout matters because a reconcile issues one HTTP request
    // per row sequentially; the per-request 30s timeout alone would let N
    // hung requests stall Sync for minutes, well past any client patience.
    if !state.cfg.caldav_base.is_empty() {
        let reconcile_fut = async {
            match kind {
                LocalContentKind::Tasks => {
                    crate::tasks::reconcile_tasks(state, username, password).await
                }
                LocalContentKind::Notes => {
                    crate::tasks::reconcile_notes(state, username, password).await
                }
            }
        };
        match timeout(CALDAV_TIMEOUT, reconcile_fut).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(class = class, error = %e, "{} CalDAV reconcile failed", class);
            }
            Err(_) => {
                tracing::warn!(class = class, "{} CalDAV reconcile exceeded budget", class);
            }
        }
    }

    let latest_seq = state.storage.get_latest_change_seq().await.unwrap_or(0);
    let new_sync_key = Uuid::new_v4().simple().to_string();

    // GetChanges=0 means the client only wants its mutations acknowledged; the
    // key is still rotated so the next Sync yields any new server changes.
    if !coll.get_changes {
        // Nothing is delivered, so nothing may be consumed from the journal
        // either (MS-ASCMD §2.2.3.72): the client still expects every change
        // on its next GetChanges=1 Sync. Carrying the previous `seq:` token
        // forward keeps the stored watermark — and the journal pruner, which
        // floors on these watermarks — from erasing undelivered rows.
        // With no previous token (a prime acknowledged before any state was
        // delivered), `seq:0` forces the next Sync to replay the whole
        // journal, reconstructing the initial state through it.
        let carried_token = state
            .storage
            .get_sync_key(username, state_collection_id)
            .await
            .ok()
            .flatten()
            .and_then(|(_, token)| token)
            .unwrap_or_else(|| "seq:0".to_string());
        if let Err(e) = state
            .storage
            .set_sync_key(
                username,
                state_collection_id,
                &new_sync_key,
                Some(&carried_token),
            )
            .await
        {
            tracing::warn!(error = %e, "Failed to set {} sync key", class);
        }
        return format!(
            "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status>{}</Collection>",
            class,
            xml_escape(&new_sync_key),
            xml_escape(collection_id),
            mutation_responses
        );
    }

    // ---- Windowed server-change delivery (MS-ASCMD §2.2.3.199) ----------
    // The effective window is the collection WindowSize clamped by the
    // remaining global WindowSize budget (§2.2.3.199 "repurposed to also
    // impose a global limit on the number of changes that are returned").
    let window = effective_sync_window(coll.window_size, global_budget).max(1);

    let mut commands_xml = String::new();
    let mut more_available = false;
    // Consumed journal position: the highest journal id whose change this
    // response delivers. When the window clips, this is where the next
    // delta Sync resumes (stored as the `seq:<id>` token) — undelivered
    // journal rows stay above it and Ping keeps reporting the collection.
    // Both branches below assign it: the initial flow to its base position,
    // the delta flow to the highest delivered journal row.
    let mut consumed_seq: i64;

    if incoming_key == "0" || pending_cursor.is_some() {
        // Initial sync, or continuation of a windowed initial sync: deliver
        // the live set in stable server_id ASC order, resuming strictly
        // after the keyset cursor.
        //
        // `base_seq` is the journal head captured when the SyncKey "0"
        // window STARTED. Continuation windows must keep anchoring to it —
        // not to the current head — because the keyset continuation only
        // lists live rows after the cursor: mutations of already-delivered
        // items recorded while paginating would otherwise fall below the
        // stored watermark and never be delivered (and the journal pruner
        // would then erase them for good). The first delta after the cursor
        // drains re-walks from `base_seq` and delivers exactly those.
        let (after, base_seq) = if incoming_key == "0" {
            let _ = state
                .storage
                .clear_local_sync_cursor(username, state_collection_id)
                .await;
            (None, latest_seq)
        } else {
            match pending_cursor.as_ref() {
                Some((last_key, cursor_base)) => (Some(last_key.as_str()), *cursor_base),
                None => (None, latest_seq),
            }
        };
        consumed_seq = base_seq;

        // Fetch at most window + 1 rows: the extra row exists only to decide
        // <MoreAvailable/> (MS-ASCMD §2.2.3.116); rendering stays bounded
        // to the delivered window instead of the whole remaining set.
        let fetch_limit = (window as u64) + 1;
        let more;
        let last_delivered: Option<String>;
        match kind {
            LocalContentKind::Tasks => {
                let rows = match state
                    .storage
                    .list_tasks_after(username, after, fetch_limit)
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) => {
                        tracing::error!(class = class, error = %e, "Tasks list failed");
                        return format!(
                            "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                            class,
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        );
                    }
                };
                more = rows.len() > window;
                let deliver = &rows[..rows.len().min(window)];
                last_delivered = deliver.last().map(|r| r.server_id.clone());
                for row in deliver {
                    commands_xml.push_str(&crate::tasks::render_eas_task_add(&row.server_id, row));
                }
            }
            LocalContentKind::Notes => {
                let rows = match state
                    .storage
                    .list_notes_after(username, after, fetch_limit)
                    .await
                {
                    Ok(rows) => rows,
                    Err(e) => {
                        tracing::error!(class = class, error = %e, "Notes list failed");
                        return format!(
                            "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                            class,
                            xml_escape(incoming_key),
                            xml_escape(collection_id)
                        );
                    }
                };
                more = rows.len() > window;
                let deliver = &rows[..rows.len().min(window)];
                last_delivered = deliver.last().map(|r| r.server_id.clone());
                for row in deliver {
                    commands_xml.push_str(&crate::tasks::render_eas_note_add(&row.server_id, row));
                }
            }
        }
        if more {
            // Window clipped with live content remaining: persist the keyset
            // cursor at the last delivered server_id, together with the
            // base journal position, and require the client to sync again
            // (MS-ASCMD §2.2.3.116 MoreAvailable).
            if let Some(last_key) = last_delivered.as_deref()
                && let Err(e) = state
                    .storage
                    .set_local_sync_cursor(username, state_collection_id, last_key, base_seq)
                    .await
            {
                tracing::warn!(error = %e, "Failed to persist {} sync cursor", class);
            }
            more_available = true;
        } else {
            // Live set fully delivered: drop the cursor.
            let _ = state
                .storage
                .clear_local_sync_cursor(username, state_collection_id)
                .await;
        }
    } else {
        // Delta sync: resumable change-journal walk from the stored seq token.
        let stored = state
            .storage
            .get_sync_key(username, state_collection_id)
            .await;
        let since = stored
            .ok()
            .flatten()
            .and_then(|(_, token)| token)
            .and_then(|t| t.strip_prefix("seq:").map(|n| n.to_string()))
            .and_then(|n| n.parse::<i64>().ok())
            .unwrap_or(0);
        let journal_rows = match state
            .storage
            .list_local_content_changes_since_seq(username, kind.resource_href(), since)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(
                    collection_id = %collection_id,
                    class = class,
                    error = %e,
                    "{} journal query failed",
                    class
                );
                return format!(
                    "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>6</Status></Collection>",
                    class,
                    xml_escape(incoming_key),
                    xml_escape(collection_id)
                );
            }
        };
        // Collapse to the last op per server_id, preserving journal order of
        // the surviving (last) op — the exact resumable delivery sequence.
        let mut last_op: std::collections::HashMap<String, (i64, String)> =
            std::collections::HashMap::with_capacity(journal_rows.len());
        for row in &journal_rows {
            last_op.insert(row.server_id.clone(), (row.id, row.op.clone()));
        }
        let mut ordered: Vec<(String, i64, String)> = last_op
            .into_iter()
            .map(|(server_id, (id, op))| (server_id, id, op))
            .collect();
        ordered.sort_by_key(|(_, id, _)| *id);

        consumed_seq = since;
        let mut items_included = 0usize;
        for (server_id, journal_id, op) in &ordered {
            if items_included >= window {
                more_available = true;
                break;
            }
            if op == "delete" {
                let _ = write!(
                    commands_xml,
                    "<Delete><ServerId>{}</ServerId></Delete>",
                    xml_escape(server_id)
                );
                items_included += 1;
            } else {
                let add = match kind {
                    LocalContentKind::Tasks => {
                        match state.storage.get_task(username, server_id).await {
                            Ok(Some(row)) => {
                                Some(crate::tasks::render_eas_task_add(&row.server_id, &row))
                            }
                            _ => None,
                        }
                    }
                    LocalContentKind::Notes => {
                        match state.storage.get_note(username, server_id).await {
                            Ok(Some(row)) => {
                                Some(crate::tasks::render_eas_note_add(&row.server_id, &row))
                            }
                            _ => None,
                        }
                    }
                };
                if let Some(add) = add {
                    commands_xml.push_str(&add);
                    // The window counts delivered items (MS-ASCMD §2.2.3.199);
                    // a journal entry whose row vanished before delivery emits
                    // nothing and consumes no window slot.
                    items_included += 1;
                }
            }
            consumed_seq = (*journal_id).max(consumed_seq);
        }
    }

    // Persist the new key with the consumed journal position. On a clip this
    // token is the exact resume point (MS-ASCMD §2.2.3.199: "the client MUST
    // synchronize again to continue getting items from the server").
    //
    // §16: a journal pruned EMPTY reports head 0, so a prime would acknowledge
    // `seq:0` — below the owner's prune floor — and every following delta would
    // be rejected as stale, an endless re-prime loop for this class. The
    // acknowledged position is therefore clamped to the floor the rows were
    // removed up to (rows above it are still present, so the resume is exact).
    let floor = state.storage.pruned_through(username).await.unwrap_or(0);
    let consumed_seq = consumed_seq.max(floor);
    if let Err(e) = state
        .storage
        .set_sync_key(
            username,
            state_collection_id,
            &new_sync_key,
            Some(&format!("seq:{}", consumed_seq)),
        )
        .await
    {
        tracing::warn!(error = %e, "Failed to set {} sync key", class);
    }
    if let Err(e) = state
        .storage
        .set_journal_watermark(username, state_collection_id, consumed_seq)
        .await
    {
        tracing::warn!(error = %e, "Failed to set {} journal watermark", class);
    }

    let more_tag = if more_available {
        "<MoreAvailable/>"
    } else {
        ""
    };
    let commands = if commands_xml.is_empty() {
        "<Commands></Commands>".to_string()
    } else {
        format!("<Commands>{}</Commands>", commands_xml)
    };

    format!(
        "<Collection><Class>{}</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status>{}{}{}</Collection>",
        class,
        xml_escape(&new_sync_key),
        xml_escape(collection_id),
        more_tag,
        mutation_responses,
        commands
    )
}

/// Effective EAS Sync `WindowSize` for a collection (MS-ASCMD §2.2.3.199).
///
/// The client value is interpreted exactly per spec: values of 0 and above
/// 512 are treated as 512, and an absent value behaves as 100. When a
/// caller also passes a remaining global budget (the `WindowSize` child of
/// the `Sync` element — §2.2.3.199 "repurposed to also impose a global limit
/// on the number of changes that are returned"), the per-collection window
/// is capped by that budget so the whole response never exceeds the client's
/// global window.
fn effective_sync_window(requested: Option<usize>, global_budget: Option<usize>) -> usize {
    let per_collection = match requested {
        None => 100,
        Some(0) => 512,
        Some(v) => v.min(512),
    };
    match global_budget {
        Some(0) => 0,
        Some(b) => per_collection.min(b),
        None => per_collection,
    }
}

/// Count the `<Add>`/`<Change>`/`<Delete>` commands a rendered EAS Sync
/// collection response contains, for global WindowSize budget accounting.
///
/// Per MS-ASCMD §2.2.3.199 the WindowSize bounds "a maximum number of
/// changed items in a collection" that the server *returns* — the
/// server→client commands in `<Commands>`. The `<Responses>` echoes of the
/// client's own mutations (§2.2.3.154) are acknowledgments, not changed
/// items, and must not consume the budget. Only the `<Commands>` section is
/// counted. The gateway generates these responses itself, so marker
/// counting inside that section is exact.
fn count_sync_commands(collection_xml: &str) -> usize {
    let Some(start) = collection_xml.find("<Commands>") else {
        return 0;
    };
    let rest = &collection_xml[start..];
    let section = rest.find("</Commands>").map_or(rest, |i| &rest[..i]);
    section.matches("<Add>").count()
        + section.matches("<Change>").count()
        + section.matches("<Delete>").count()
}

/// One queued delta operation for the email overflow continuation.
///
/// Shared with the EWS email delta so the in-place property `<Change>`
/// detection reuses one representation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingEmailOp {
    /// `"add"`, `"change"` or `"delete"`.
    pub(crate) op: String,
    /// JMAP Email id.
    pub(crate) id: String,
}

impl PendingEmailOp {
    pub(crate) fn add(id: String) -> Self {
        PendingEmailOp {
            op: "add".to_string(),
            id,
        }
    }

    pub(crate) fn change(id: String) -> Self {
        PendingEmailOp {
            op: "change".to_string(),
            id,
        }
    }

    pub(crate) fn delete(id: String) -> Self {
        PendingEmailOp {
            op: "delete".to_string(),
            id,
        }
    }

    pub(crate) fn is_delete(&self) -> bool {
        self.op == "delete"
    }
}

/// Collapse the accumulated operation list to one operation per email id.
///
/// JMAP guarantees the created/updated/destroyed lists are disjoint within a
/// single `Email/changes` response (RFC 8621 §4.4.5), but across a chained
/// `hasMoreChanges` sequence the same id can recur: created in batch 1 and
/// destroyed in batch 2 would otherwise queue an add (skipped, the message
/// is gone) followed by a `<Delete>` for a ServerId the client never
/// received. Repeated updates would fetch and re-render the same message
/// several times. Rules:
///
/// * an id first seen as `add` (it did not exist at the diff base) and last
///   seen as `delete` never existed for the client: emit nothing.
/// * otherwise the LAST operation wins — except that an id first seen as
///   `add` stays an `add` even after later changes, because the client never
///   received that ServerId and a `<Change>` for it would be a client-side
///   error. Repeated changes collapse to one, and change-then-delete becomes
///   a single delete.
///
/// Each surviving id keeps the position of its FIRST occurrence so the
/// window consumes the earliest possible slots.
fn collapse_email_ops(ops: Vec<PendingEmailOp>) -> Vec<PendingEmailOp> {
    // id -> (index of first occurrence, first op, last op)
    let mut seen: std::collections::HashMap<String, (usize, String, PendingEmailOp)> =
        std::collections::HashMap::with_capacity(ops.len());
    for (idx, op) in ops.into_iter().enumerate() {
        match seen.get_mut(&op.id) {
            Some((_, _, last)) => *last = op,
            None => {
                let first_op = op.op.clone();
                seen.insert(op.id.clone(), (idx, first_op, op));
            }
        }
    }
    let mut collapsed: Vec<(usize, PendingEmailOp)> = seen
        .into_values()
        .filter_map(|(idx, first_op, last)| {
            if first_op == "add" && last.op == "delete" {
                // Created and destroyed within the diff window: a no-op for
                // the client, and a delete would reference a ServerId it
                // never received.
                return None;
            }
            let op = if first_op == "add" {
                "add".to_string()
            } else {
                last.op
            };
            Some((idx, PendingEmailOp { op, id: last.id }))
        })
        .collect();
    collapsed.sort_by_key(|(idx, _)| *idx);
    collapsed.into_iter().map(|(_, op)| op).collect()
}

/// Upper bound on `Email/changes` accumulation while draining
/// `hasMoreChanges` chains, so a pathological backend cannot loop forever.
/// Anything past this bound stays behind `base_state` and is picked up by the
/// next Sync's diff, so nothing is lost.
const MAX_EMAIL_CHANGE_ACCUMULATION: usize = 5000;

/// Per-delta bound on the flag (keyword) baseline scan.
///
/// `Email/queryChanges` cannot report a flag-only edit (mark read/flagged, ...),
/// so the delta diffs the live mailbox's keywords against a persisted baseline.
/// A full-mailbox sweep on every delta would cost O(mailbox size) in JMAP calls
/// even when nothing changed, so the scan is bounded: each delta examines at
/// most `KEYWORD_SCAN_MAX_PAGES` pages from a rotating position (persisted per
/// collection) and the next delta resumes where it stopped, wrapping to the top
/// once it reaches the end. Every message is therefore re-examined once per
/// sweep, and a sweep's cost is amortized across deltas instead of paid in one.
const KEYWORD_SCAN_MAX_PAGES: u32 = 8;
/// Page size of one flag-scan `Email/query` + `Email/get` round trip.
const KEYWORD_SCAN_PAGE: u64 = 500;

/// Classify one `Email/queryChanges` page into EAS operations.
///
/// An `added` id is an `<Add>` ONLY when this collection has not delivered it
/// yet. An id this device already holds is an in-place `<Change>`: it may have
/// left and re-entered the mailbox across two `queryChanges` pages (a
/// per-page classifier cannot see the other page), or merely re-sorted within
/// the mailbox (Stalwart reports a keyword edit as an add, and often also as a
/// remove). Re-sending `<Add>` for a delivered item makes the client treat an
/// update as a new arrival in strict implementations.
///
/// `removed` ids are `<Delete>` (left this mailbox) unless the id is also
/// `added` — that pair is the in-place update described above.
///
/// `updated` ids are messages whose position within the fixed
/// `inMailbox`/`receivedAt` query changed without leaving it — e.g. a draft's
/// subject or body was edited — and are delivered as `<Change>` when previously
/// delivered, or `<Add>` when not yet delivered to this device.
fn classify_query_change_ops(
    added: &[String],
    removed: &[String],
    updated: &[String],
    delivered: &HashSet<String>,
) -> Vec<PendingEmailOp> {
    let added_set: HashSet<&str> = added.iter().map(String::as_str).collect();
    let mut ops = Vec::with_capacity(added.len() + removed.len() + updated.len());
    for id in added {
        if delivered.contains(id.as_str()) {
            ops.push(PendingEmailOp::change(id.clone()));
        } else {
            ops.push(PendingEmailOp::add(id.clone()));
        }
    }
    for id in updated {
        if !added_set.contains(id.as_str()) {
            // In-place property change (no membership change): a `<Change>`
            // only when this device already holds it; otherwise an `<Add>`.
            if delivered.contains(id.as_str()) {
                ops.push(PendingEmailOp::change(id.clone()));
            } else {
                ops.push(PendingEmailOp::add(id.clone()));
            }
        }
    }
    for id in removed {
        if !added_set.contains(id.as_str()) {
            ops.push(PendingEmailOp::delete(id.clone()));
        }
    }
    ops
}

/// Request-scoped inputs for [`accumulate_email_changes`]. Grouped so the
/// function stays under clippy's argument-count threshold.
struct AccumulateEmailChangesCtx<'a> {
    state: &'a Arc<AppState>,
    jmap: &'a Arc<JmapClient>,
    account_id: &'a str,
    mailbox_id: &'a str,
    state_collection_id: &'a str,
    username: &'a str,
    password: &'a SecretString,
    old_state: &'a str,
    collection_id: &'a str,
    owner: &'a str,
}

/// Accumulate every email change between `old_state` and the backend's
/// current state for ONE mailbox, by paging `Email/queryChanges` (RFC 8620
/// §5.6) until it stops reporting additions/removals.
///
/// `Email/changes` reports changes account-wide; driving a single EAS
/// collection with it would leak every other folder's mail into the
/// collection. `Email/queryChanges` with an `inMailbox` filter (immutable per
/// RFC 8620 §5.6) reports only the ids that entered or left *this* mailbox:
///
/// * an id in `added` is an EAS `<Add>` when this collection never delivered
///   it, and an in-place `<Change>` when it did (the message re-entered the
///   mailbox, possibly across two pages, or re-sorted inside it).
/// * an id in `removed` is an EAS `<Delete>` — the message left this mailbox
///   (deleted, or moved elsewhere) — unless it is also in `added`, which is the
///   in-place update above.
///
/// Returns the ordered operation list plus the query state that follows the
/// last delivered page (`base_state`). Callers that do not advance their
/// stored token past `base_state` never lose or duplicate a change.
///
/// `Email/queryChanges` carries no standard `hasMoreChanges` flag (RFC 8620
/// §5.6); the server caps each page at `maxChanges`, so a page that returns
/// exactly at the cap is treated as clipped (`has_more_changes`) and drained
/// from the returned state until a short page goes quiet.
/// `MAX_EMAIL_CHANGE_ACCUMULATION` bounds a pathological backend so it cannot
/// loop forever.
async fn accumulate_email_changes(
    ctx: &AccumulateEmailChangesCtx<'_>,
) -> anyhow::Result<(Vec<PendingEmailOp>, String, KeywordScanOutcome)> {
    let AccumulateEmailChangesCtx {
        state,
        jmap,
        account_id,
        mailbox_id,
        state_collection_id,
        username,
        password,
        old_state,
        collection_id,
        owner,
    } = *ctx;
    // 1) Drain the `Email/queryChanges` chain: the membership changes
    //    (messages that entered or left this mailbox).
    let mut ops: Vec<PendingEmailOp> = Vec::new();
    // Loaded once per delta: ids this collection has already delivered to the
    // client, so overlap ids (in both created and destroyed) are classified as
    // in-place `<Change>` only when previously delivered — otherwise a message
    // newly moved into this mailbox is an `<Add>`.
    let delivered = match state
        .storage
        .list_email_delivered_membership(owner, state_collection_id)
        .await
    {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(
                error = %e,
                owner = %owner,
                collection = %collection_id,
                "Failed to load email delivered membership; treating all overlap as new arrivals"
            );
            HashSet::new()
        }
    };
    let mut since = old_state.to_string();
    loop {
        let batch = jmap
            .query_email_changes(account_id, mailbox_id, &since, username, password, None)
            .await?;
        ops.extend(classify_query_change_ops(
            &batch.created,
            &batch.destroyed,
            &batch.updated,
            &delivered,
        ));
        since = batch.new_state;
        // `Email/queryChanges` reports no `hasMoreChanges` flag; the server caps
        // each page at `maxChanges` and `has_more_changes` is set when the page
        // came back at the cap, so keep draining until a short page. The
        // accumulation bound is a backstop against a pathological backend.
        if !batch.has_more_changes || ops.len() >= MAX_EMAIL_CHANGE_ACCUMULATION {
            break;
        }
    }
    let mut ops = collapse_email_ops(ops);

    // 2) Bounded scan of the live mailbox's keyword (flag) baseline.
    //    `Email/queryChanges` reports only query-set membership, so a flag edit
    //    that leaves a message in the mailbox (mark read/flagged, …) never
    //    appears in its `added`/`removed` lists; the baseline diff recovers
    //    those as `<Change>` operations. The scan is bounded per delta and
    //    resumes from a rotating position (see `scan_email_keyword_changes`);
    //    the baseline writes and the next position are returned for the caller
    //    to persist AFTER it commits the delivered change set, so a crash
    //    cannot advance the baseline past updates the client never received.
    let queued: HashSet<String> = ops.iter().map(|o| o.id.clone()).collect();
    // Unbounded here: the EAS delta renders whatever the scan finds and its
    // overflow queue carries any excess past the response window (see
    // `render_delta_collection_xml`), so a bulk flag change is windowed rather
    // than deferred across deltas.
    let scan = scan_email_keyword_changes(
        &KeywordScanCtx {
            state,
            jmap,
            account_id,
            mailbox_id,
            username,
            password,
            state_collection_id,
        },
        &queued,
        &mut ops,
        None,
    )
    .await;
    Ok((ops, since, scan))
}

/// The result of one bounded flag (keyword) scan: the baseline rows the caller
/// must persist (upserts for observed messages, deletes for messages that left
/// the mailbox) and the rotating position to resume the next sweep from. All of
/// it is applied only after the delta's change set is delivered.
///
/// Shared with the EWS email delta so both email deltas recover the in-place
/// flag edits a membership-only `Email/queryChanges` feed cannot report.
pub(crate) struct KeywordScanOutcome {
    pub(crate) upserts: Vec<(String, Vec<String>)>,
    pub(crate) deletes: Vec<String>,
    pub(crate) position: u64,
    /// True when the scan stopped early with its rotating position HELD because
    /// the caller's `max_ops` change budget was spent (see
    /// [`scan_email_keyword_changes`]). The deferred flag `<Change>`s remain
    /// discoverable from the held position, so a caller with no overflow queue of
    /// its own (the EWS email delta) reports `IncludesLastItemInRange=false` and
    /// tells the client to sync again.
    pub(crate) deferred: bool,
}

/// Persist a completed flag scan: the observed baseline rows, the rows for
/// messages that left the mailbox, and the rotating position. Called only
/// AFTER the delta's token write has been durably committed, so the flag
/// baseline is never advanced past a window whose token was not stored (a later
/// `Email/queryChanges` from the stale token would NOT re-report a flag-only
/// `<Change>`, so the client would never learn about that edit).
///
/// The rotating position advances ONLY when every baseline row was written: a
/// failed write leaves the position where it was, so the next sweep re-examines
/// the same window and re-reports the affected flag change instead of skipping
/// it forever. This is best-effort by design — the `<Change>` was already
/// emitted in the response being built, so a later re-scan only re-reports a
/// duplicate the client resolves by ServerId; the caller must NOT fail the
/// delta on a baseline write failure, because the partially-written rows would
/// otherwise blind the retry's scan to the very change it must re-report.
///
/// `seeded` holds the ids of delivered `<Add>`/`<Change>` ops whose flag
/// baseline was seeded with the message's CURRENT keywords (staged while
/// rendering and written ATOMICALLY with the window's acknowledgement — see
/// `render_pending_email_op` and the storage `*_with_seeds` helpers). That seed
/// is fresher than the scan snapshot (captured earlier), so the scan upsert for
/// those ids is skipped — otherwise the stale snapshot would overwrite the seed
/// and force a duplicate flag `<Change>` on the next delta.
///
/// Shared with the EWS email delta so both email deltas recover the in-place
/// flag edits a membership-only `Email/queryChanges` feed cannot report.
pub(crate) async fn persist_keyword_scan(
    state: &Arc<AppState>,
    owner: &str,
    collection_id: &str,
    outcome: &KeywordScanOutcome,
    seeded: &HashSet<String>,
    undelivered: &HashSet<String>,
) -> anyhow::Result<()> {
    let mut all_written = true;
    for (id, keywords) in &outcome.upserts {
        if seeded.contains(id) {
            continue;
        }
        // A delivered op that rendered NO command (the message vanished, or the
        // op was filtered) never reached the client, so its scan baseline must
        // not be seeded: a later flag edit would otherwise emit a `<Change>` for
        // an item the client does not hold.
        if undelivered.contains(id) {
            continue;
        }
        if let Err(e) = state
            .storage
            .upsert_email_keyword(owner, collection_id, id, keywords)
            .await
        {
            tracing::warn!(error = %e, "Failed to persist email keyword baseline row");
            all_written = false;
        }
    }
    for id in &outcome.deletes {
        if let Err(e) = state
            .storage
            .delete_email_keyword(owner, collection_id, id)
            .await
        {
            tracing::warn!(error = %e, "Failed to prune email keyword baseline row");
            all_written = false;
        }
    }
    if !all_written {
        // Hold the cursor: a later delta re-scans this window so no baseline
        // row is left stale relative to the position the sweep advanced past.
        return Err(anyhow::anyhow!(
            "failed to persist email keyword baseline for collection {collection_id}"
        ));
    }
    if let Err(e) = state
        .storage
        .set_email_keyword_scan_position(owner, collection_id, outcome.position)
        .await
    {
        tracing::warn!(error = %e, "Failed to persist email keyword scan position");
        return Err(anyhow::anyhow!(
            "failed to persist email keyword scan position for collection {collection_id}"
        ));
    }
    Ok(())
}

/// Request-scoped inputs for [`scan_email_keyword_changes`]. Grouped so the
/// scanner's argument count stays within the clippy limit.
///
/// Shared with the EWS email delta so both email deltas recover the in-place
/// flag edits a membership-only `Email/queryChanges` feed cannot report.
pub(crate) struct KeywordScanCtx<'a> {
    pub(crate) state: &'a Arc<AppState>,
    pub(crate) jmap: &'a Arc<JmapClient>,
    pub(crate) account_id: &'a str,
    pub(crate) mailbox_id: &'a str,
    pub(crate) username: &'a str,
    pub(crate) password: &'a SecretString,
    pub(crate) state_collection_id: &'a str,
}

/// Run one bounded page of the flag (keyword) baseline scan for a collection.
///
/// Walks at most `KEYWORD_SCAN_MAX_PAGES` pages from the collection's persisted
/// rotating `position`, comparing each observed message's keyword set against
/// its baseline row and emitting a `<Change>` op for every id whose flags
/// changed (and which the query feed did not already queue). The observed rows
/// and the next position are RETURNED (not persisted) so the caller applies them
/// only after the delta's change set is delivered — a crash then re-scans the
/// same window instead of swallowing a flag change.
///
/// Best-effort: a backend hiccup stops the scan where it is; the caller still
/// serves the query-feed changes.
///
/// Shared with the EWS email delta so both email deltas recover the in-place
/// flag edits a membership-only `Email/queryChanges` feed cannot report.
pub(crate) async fn scan_email_keyword_changes(
    ctx: &KeywordScanCtx<'_>,
    queued: &HashSet<String>,
    ops: &mut Vec<PendingEmailOp>,
    max_ops: Option<usize>,
) -> KeywordScanOutcome {
    let KeywordScanCtx {
        state,
        jmap,
        account_id,
        mailbox_id,
        username,
        password,
        state_collection_id,
    } = *ctx;
    let mut outcome = KeywordScanOutcome {
        upserts: Vec::new(),
        // A message the feed reported as leaving the mailbox can never be seen
        // by a later scan page (it is out of the query result), so its baseline
        // row is pruned now instead of leaking forever. A re-sorted id (in BOTH
        // `added` and `removed`) collapsed to a `<Change>` op, not a delete, so
        // it is correctly excluded.
        deletes: ops
            .iter()
            .filter(|o| o.is_delete())
            .map(|o| o.id.clone())
            .collect(),
        position: 0,
        deferred: false,
    };
    // `<Change>` ops THIS scan has appended, bounded by `max_ops` (the caller's
    // remaining change budget) independently of any delete ops already in `ops`,
    // so a bulk flag change cannot emit an unbounded batch in one response.
    let mut emitted = 0usize;
    // Whether the sweep reached the END of the mailbox (an empty page or a page
    // that reported no more entries). If the page budget is exhausted while more
    // entries remain, the sweep is INCOMPLETE: flag edits on the unvisited tail
    // stay undiscovered until the next delta, so the outcome is marked deferred
    // (the EWS caller then reports `IncludesLastItemInRange=false`).
    let mut complete = false;
    let mut position = match state
        .storage
        .get_email_keyword_scan_position(username, state_collection_id)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "Failed to read email keyword scan position");
            0
        }
    };
    for _ in 0..KEYWORD_SCAN_MAX_PAGES {
        let page = match jmap
            .list_email_ids_with_keywords_page(
                account_id,
                mailbox_id,
                position,
                KEYWORD_SCAN_PAGE,
                username,
                password,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "Email keyword baseline scan failed; serving query-feed changes only");
                outcome.position = position;
                outcome.deferred = true;
                return outcome;
            }
        };
        let entries = page.entries;
        let more = page.more;
        if entries.is_empty() {
            // Reached the end of the mailbox. If we started from a saved
            // position > 0, the prefix (0..saved_position) was never scanned
            // in this delta — continue from position 0 so flag edits in the
            // prefix are discovered this sweep instead of waiting for the
            // next delta. The page budget bounds how far we get.
            if position > 0 && !complete {
                position = 0;
                continue;
            }
            position = 0;
            complete = true;
            break;
        }
        // ONE batched baseline read per page instead of one query per id: the
        // page is `KEYWORD_SCAN_PAGE` messages, so the per-id form made a delta
        // pay a query per message it swept.
        let page_ids: Vec<String> = entries.iter().map(|(id, _)| id.clone()).collect();
        let previous_rows = match state
            .storage
            .get_email_keywords(username, state_collection_id, &page_ids)
            .await
        {
            Ok(m) => m,
            Err(e) => {
                // A failed baseline read must NOT be treated as a missing
                // row: that would record the new keywords as a fresh
                // capture and silently swallow the flag change. Hold the
                // cursor at this page's start so the next sweep re-reads
                // every id in it, and stop here.
                tracing::warn!(
                    error = %e,
                    "Failed to read email keyword baseline rows; holding scan position"
                );
                outcome.position = position;
                outcome.deferred = true;
                return outcome;
            }
        };
        for (id, keywords) in entries {
            let previous = previous_rows.get(&id);
            // A row is written only when the baseline is missing or the live
            // keywords differ: re-upserting an unchanged row on every sweep
            // would issue up to `KEYWORD_SCAN_MAX_PAGES * KEYWORD_SCAN_PAGE`
            // pointless writes per delta.
            let differs = previous != Some(&keywords);
            if !differs {
                continue;
            }
            // A `<Change>` is emitted only when a baseline row already existed
            // and its keywords differ: that is a flag edit the `queryChanges`
            // feed cannot report. A MISSING row is a first observation (the
            // bounded scan had not yet reached a message delivered before this
            // collection's baseline was seeded) — record it without reporting a
            // change, since a delivered `<Add>` seeds its own row and a message
            // observed before delivery is covered by the `<Add>` this delta or
            // the overflow queue already carries. A queued id is delivered by
            // this delta and already carries its current flags.
            let changed_since_baseline = previous.is_some();
            if changed_since_baseline && !queued.contains(id.as_str()) {
                if max_ops.is_some_and(|limit| emitted >= limit) {
                    // The caller's change budget is spent. Hold the cursor at
                    // this page's start so the next delta re-observes this id —
                    // its baseline row is deliberately NOT recorded below, so
                    // the next sweep still sees a difference and emits the
                    // deferred flag `<Change>` then. Ids already handled in this
                    // page kept their rows, so the re-scan skips them.
                    outcome.position = position;
                    outcome.deferred = true;
                    return outcome;
                }
                ops.push(PendingEmailOp::change(id.clone()));
                emitted += 1;
            }
            outcome.upserts.push((id, keywords));
        }
        position = page.next_position;
        if !more {
            position = 0;
            complete = true;
            break;
        }
    }
    outcome.position = position;
    // Deferred when the page budget was exhausted while entries remained: flag
    // edits on the unvisited tail stay undiscovered until the next delta, so the
    // range is incomplete. A sweep that reached the mailbox end (empty page or a
    // page with `more == false`) is complete. (A mid-sweep backend error returns
    // early above, before this assignment.)
    outcome.deferred = !complete;
    outcome
}

/// Snapshot the whole mailbox's keyword (flag) state into the per-collection
/// baseline, so a later delta can detect flag-only edits that
/// `Email/queryChanges` cannot report.
///
/// The capture is MANDATORY: `Email/queryChanges` never reports a flag-only
/// edit, and the delta's bounded scan records a first observation without a
/// `<Change>`, so an absent baseline would silently drop a flag edit made
/// before the scan first reaches the message. A page-fetch or write failure
/// therefore propagates so the initial prime fails closed (retryable) instead
/// of proceeding without a baseline. The capture is idempotent (it replaces the
/// whole baseline), so a retry re-captures cleanly.
///
/// Shared with the EWS email delta so both email deltas recover the in-place
/// flag edits a membership-only `Email/queryChanges` feed cannot report.
pub(crate) async fn capture_email_keyword_baseline(
    state: &Arc<AppState>,
    jmap: &Arc<JmapClient>,
    account_id: &str,
    mailbox_id: &str,
    username: &str,
    password: &SecretString,
    state_collection_id: &str,
) -> anyhow::Result<()> {
    // Offset paging is only sound while the mailbox's query state is stable: an
    // insert or removal shifts every later offset and would silently skip
    // messages, saving an INCOMPLETE baseline as complete (their flag edits
    // would then never be reported). Recapture once on a state change, then
    // fail closed so the caller retries the whole prime.
    let mut entries: Vec<(String, Vec<String>)> = Vec::new();
    let mut stable = false;
    for _attempt in 0..2 {
        entries.clear();
        let mut position: u64 = 0;
        let mut state_seen: Option<String> = None;
        let mut changed = false;
        loop {
            let page = match jmap
                .list_email_ids_with_keywords_page(
                    account_id,
                    mailbox_id,
                    position,
                    KEYWORD_SCAN_PAGE,
                    username,
                    password,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "failed to capture email keyword baseline: {e}"
                    ));
                }
            };
            if let Some(first) = state_seen.as_deref() {
                if !page.query_state.is_empty() && page.query_state != first {
                    changed = true;
                    break;
                }
            } else {
                state_seen = Some(page.query_state.clone());
            }
            let more = page.more;
            position = page.next_position;
            entries.extend(page.entries);
            if !more {
                break;
            }
        }
        if !changed {
            stable = true;
            break;
        }
    }
    if !stable {
        return Err(anyhow::anyhow!(
            "mailbox changed while capturing the email keyword baseline; retrying"
        ));
    }
    let map: std::collections::BTreeMap<String, Vec<String>> = entries.into_iter().collect();
    let json = serde_json::to_string(&map)
        .map_err(|e| anyhow::anyhow!("failed to serialize email keyword baseline: {e}"))?;
    state
        .storage
        .set_email_keyword_baseline(username, state_collection_id, &json)
        .await
        .map_err(|e| anyhow::anyhow!("failed to persist email keyword baseline: {e}"))?;
    Ok(())
}

/// Render the EAS `<ApplicationData>` payload for a queued email op.
///
/// Fetches the current JMAP Email and renders the same `<Add>`/`<Change>`
/// body the direct delta path produces. Destroyed emails need no fetch.
///
/// Returns the rendered XML and, for a delivered `<Add>`/`<Change>`, the
/// message's CURRENT (rendered) keywords STAGED as a `(id, keywords)` seed. The
/// caller writes that seed ATOMICALLY with the window's acknowledgement (see
/// [`persist_keyword_scan`] and the storage `*_with_seeds` helpers) — never
/// here: an eager write would advance the baseline for a `<Change>` whose window
/// a LATER op's failure rolls back, and the retry's scan would then find the
/// baseline equal to the live keywords and suppress the very `<Change>` it must
/// re-deliver. Staging the seed keeps it tied to the acknowledged window.
///
/// Fail-closed: a transient `Email/get` error is returned as an error so the
/// caller does NOT acknowledge the window or consume the op — treating a fetch
/// error as a vanished item would silently drop a created/changed message the
/// client never sees.
async fn render_pending_email_op(
    ctx: &EmailSyncCtx<'_>,
    op: &PendingEmailOp,
) -> anyhow::Result<(String, Option<(String, Vec<String>)>)> {
    let EmailSyncCtx {
        jmap,
        account_id,
        username,
        password,
        collection_id,
        options,
        conversation_mode,
        ..
    } = *ctx;
    if op.is_delete() {
        let server_id = crate::email::email_server_id_from_jmap_id(&op.id);
        return Ok((
            format!(
                "<Delete><ServerId>{}</ServerId></Delete>",
                xml_escape(&server_id)
            ),
            None,
        ));
    }
    let emails = jmap
        .get_emails(
            account_id,
            std::slice::from_ref(&op.id),
            None,
            username,
            password,
            true,
        )
        .await
        .map_err(|e| {
            tracing::warn!(
                target: "eas",
                error = %e,
                email_id = %op.id,
                "Failed to fetch queued email for EAS sync continuation"
            );
            anyhow::anyhow!(
                "failed to fetch queued email {} for EAS sync continuation",
                op.id
            )
        })?;
    let Some(email) = emails.into_iter().next() else {
        // The message genuinely vanished between the change report and this
        // fetch (e.g. moved/destroyed). Emitting nothing loses nothing: a later
        // diff reports the destruction, and re-adding a vanished id is a
        // client-side error. Skip silently — same policy as the direct delta
        // path's created/updated filter. (A backend *error* is handled above
        // and never reaches this branch.)
        return Ok((String::new(), None));
    };

    // Only render messages whose mailboxIds still include this collection's
    // mailbox id. A message that moved out of the folder between the change
    // report and this fetch is not an `<Add>`/`<Change>` here — the direct
    // delta's diff filter already excluded it, and a later diff reports any
    // relevant destruction or new arrival.
    if let Some(delta_mailbox_id) = ctx.delta_mailbox_id {
        let in_mailbox = email
            .mailbox_ids
            .as_ref()
            .is_some_and(|ids| ids.contains_key(delta_mailbox_id));
        if !in_mailbox {
            return Ok((String::new(), None));
        }
    }

    let jmap_id = email.id.as_deref().unwrap_or_default();
    let server_id = crate::email::email_server_id_from_jmap_id(jmap_id);
    // Stage the flag baseline with the message's CURRENT (rendered) keywords for
    // a delivered `<Add>` AND `<Change>`. The bounded rotating scan may not reach
    // this message before the user edits its flags, and without a baseline row
    // `scan_email_keyword_changes` would treat the first observation as a fresh
    // capture (recording the new keywords) instead of reporting the edit — the
    // `queryChanges` feed cannot report it either, so the client's flag would
    // stay stale until the next full sweep. Seeding the RENDERED keywords (not
    // the earlier scan snapshot) is essential for a `<Change>`: the scan may have
    // observed an older flag state, and storing that stale snapshot would
    // suppress the very `<Change>` a later edit requires. The seed is RETURNED,
    // not written: the caller persists it only once the delivered window is
    // acknowledged, so a fail-closed retry re-derives the `<Change>` instead of
    // finding its baseline already advanced.
    let keywords = email.sorted_active_keywords();
    let seeded = Some((jmap_id.to_string(), keywords));
    let app_data = crate::email::render_jmap_email_as_eas_application_data_with_options(
        &email,
        &server_id,
        collection_id,
        options,
        conversation_mode,
        true,
    );
    let xml = if op.op == "add" {
        format!(
            "<Add><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Add>",
            xml_escape(&server_id),
            app_data
        )
    } else {
        format!(
            "<Change><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Change>",
            xml_escape(&server_id),
            app_data
        )
    };
    Ok((xml, seeded))
}

/// How an email-collection Sync request must be served.
///
/// The decision depends on the incoming SyncKey *and* the persisted
/// initial-sync cursor: a windowed initial sync that clipped returned
/// `<MoreAvailable/>` with a new SyncKey, and the client's follow-up Sync
/// carries that non-zero key — so routing on the key alone would wrongly
/// send a still-draining initial sync to the delta path and permanently
/// truncate the mailbox. Cursor presence (not the key value) marks a
/// continuation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EmailSyncRoute {
    /// SyncKey "0": full prime of the collection from position 0. Any state
    /// left by a previous, abandoned sync must be discarded first.
    Initial,
    /// Non-zero key with a persisted initial-sync cursor: resume the
    /// windowed initial sync from the cursor.
    InitialContinuation,
    /// Non-zero key with no cursor: diff changes from the stored state token
    /// (draining any persisted overflow queue first).
    Delta,
}

fn route_email_sync(incoming_sync_key: &str, cursor_present: bool) -> EmailSyncRoute {
    if incoming_sync_key == "0" {
        EmailSyncRoute::Initial
    } else if cursor_present {
        EmailSyncRoute::InitialContinuation
    } else {
        EmailSyncRoute::Delta
    }
}

/// Handle EAS Email Sync class by routing to JMAP.
///
/// Per MS-ASEMAIL, the Email sync class synchronizes email messages.
/// The gateway translates JMAP Email/get and Email/changes to EAS Sync responses.
///
/// ## WindowSize / MoreAvailable (MS-ASCMD §2.2.3.199, §2.2.3.116)
///
/// `window` is the effective response window already clamped by the caller
/// (`effective_sync_window`: per-collection WindowSize vs. the global
/// WindowSize budget). Both the initial sync and the delta path honor it and
/// emit `<MoreAvailable/>` when the mailbox/change set does not fit, with a
/// persisted continuation so the client's follow-up Sync (spec: "the client
/// MUST synchronize again to continue getting items from the server") picks
/// up exactly where this window stopped:
///
/// * **Initial sync** pages JMAP `Email/query` by `position`; the resume
///   position and the query state captured at the start are persisted in
///   `email_sync_cursor`. A follow-up Sync whose key was issued by a clipped
///   initial window is routed back to the initial path by cursor presence,
///   and a fresh SyncKey "0" prime clears the cursor and the overflow queue
///   so a re-provisioned device restarts from zero.
/// * **Delta sync** accumulates the mailbox-scoped `Email/queryChanges` feed
///   (RFC 8620 §5.6, filtered to this collection's mailbox);
///   when the accumulated ops exceed the window, the remainder is persisted
///   in `email_sync_pending` together with the query state that follows the
///   full change set. The stored sync-state token is not advanced while the
///   queue is non-empty, so nothing is re-delivered and nothing is lost.
///
/// Outlook Android adds third-party accounts through Microsoft's cloud sync
/// connector, and Android's own Exchange account wizard talks EAS directly;
/// both request large window sizes during the first sync of a big mailbox,
/// so without this windowing the first page would be the *only* page ever
/// delivered. Classic Outlook for Windows uses MAPI/HTTP, EWS, NSPI, and
/// OAB rather than EAS, so it never reaches this path.
/// Apply the Email-class client mutations carried by one `<Collection>`
/// ([MS-ASEMAIL] 3.2.5.4.2 flag/read changes, [MS-ASCMD] 2.2.3.42.2
/// Delete) and render their `<Responses>` block.
///
/// Runs before the delta is rendered so the client's own change is visible in
/// the same round-trip, and so a client-side read/flag that the gateway would
/// otherwise echo back as a server delta is not re-delivered. A failure here
/// is non-fatal: the mutation responses are simply omitted and the Sync still
/// succeeds (the next delta re-reports any change the client can retry).
async fn apply_email_client_mutations(
    state: &Arc<AppState>,
    username: &str,
    password: &SecretString,
    collection_id: &str,
    collection_xml: &str,
    deletes_as_moves: bool,
) -> anyhow::Result<String> {
    if !state.can_read_email() {
        return Ok(String::new());
    }
    let Some(jmap) = state.jmap_client.as_ref() else {
        return Ok(String::new());
    };
    let account_id = jmap.get_account_id(username, password).await?;

    // Resolve the EAS source collection to a JMAP mailbox before checking
    // membership. A raw EAS CollectionId such as "2" (Inbox) must be compared
    // against the backend mailbox id (e.g. "inbox1") returned by Email/get,
    // not the raw EAS id.
    //
    // A lookup failure is fail-closed: returning Status 6 for the affected
    // Delete rather than falling back to the raw EAS id (which could hit
    // Status 8 on a message that exists under its true JMAP mailbox id). An
    // UNRESOLVED collection therefore stays `None` and never supplies the raw
    // EAS id to the Delete membership check; `Change` commands do not use the
    // source mailbox, so a flag-only batch still applies.
    // Only a Delete needs the source mailbox (membership check / move-out);
    // a Change-only batch applies without the lookup. The literal-tag test is
    // the SAME shape `parse_eas_email_mutations` matches (`<Delete>` or a
    // prefixed `<Email:Delete>`; never the `</Delete>` close tag).
    let has_delete = collection_xml.contains("<Delete>") || collection_xml.contains(":Delete>");
    let resolved_mailbox_id = if has_delete {
        match resolve_email_mailbox_id(state, jmap, &account_id, username, password, collection_id)
            .await
        {
            Ok(m) => m,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "failed to resolve source mailbox id for collection {collection_id}: {e}"
                ));
            }
        }
    } else {
        None
    };

    let results = crate::email::apply_eas_email_mutations(
        jmap,
        &account_id,
        username,
        password,
        resolved_mailbox_id.as_deref(),
        collection_xml,
        deletes_as_moves,
    )
    .await?;
    if results.is_empty() {
        return Ok(String::new());
    }
    tracing::info!(
        user = %username,
        collection_id = %collection_id,
        resolved_mailbox = resolved_mailbox_id.as_deref().unwrap_or("<unresolved>"),
        applied = results.len(),
        "Applied EAS email client mutations"
    );
    Ok(crate::email::render_eas_email_mutation_responses(&results))
}

/// Request-scoped inputs for one email-collection Sync
/// ([MS-ASCMD] §2.2.2.1). Grouped so the entry point stays under clippy's
/// argument-count threshold; it resolves the collection's mailbox and then
/// hands the [`EmailSyncCtx`] to the initial/delta handlers.
struct EmailSyncRequestCtx<'a> {
    state: &'a Arc<AppState>,
    username: &'a str,
    password: &'a SecretString,
    collection_id: &'a str,
    state_collection_id: &'a str,
    incoming_sync_key: &'a str,
    window: usize,
    options: Option<&'a crate::eas_sync_options::EasSyncCollectionOptions>,
    conversation_mode: bool,
    /// `<GetChanges>` ([MS-ASCMD] §2.2.3.72). `false` means the client only
    /// wants its own mutations acknowledged: nothing may be delivered OR
    /// consumed, or the queued changes would never reach it.
    get_changes: bool,
}

async fn handle_email_sync(ctx: &EmailSyncRequestCtx<'_>) -> anyhow::Result<String> {
    let EmailSyncRequestCtx {
        state,
        username,
        password,
        collection_id,
        state_collection_id,
        incoming_sync_key,
        window,
        options,
        conversation_mode,
        get_changes,
    } = *ctx;
    // Sticky <Options> ([MS-ASCMD] §2.2.3.125.6) resolve in
    // handle_sync_collections before dispatch; an absent block falls back
    // to the negotiation defaults (native body, untruncated).
    let default_options = crate::eas_sync_options::EasSyncCollectionOptions::default();
    let resolved_collection_options = options.unwrap_or(&default_options);
    // Map CollectionId to JMAP mailbox role.
    // Previously hardcoded "inbox" and "2", meaning syncing any other folder
    // (Sent Items, Drafts, etc.) would incorrectly fetch Inbox emails and
    // return them under CollectionId "2", violating the ActiveSync protocol.
    // Use the raw collection_id (e.g. "2"), NOT the scoped state_collection_id
    // (e.g. "2::deviceid") — the scoped form would never match any role.
    //
    // A user-created mail folder ([MS-ASCMD] §2.2.1.3) has no JMAP role; its
    // EAS ServerId IS the JMAP mailbox id, so it is queried directly.
    let mut explicit_mailbox_id: Option<String> = None;
    let mailbox_role = match crate::email::eas_collection_id_to_mailbox_role(collection_id) {
        Some(role) => role,
        None => {
            // Not a system email CollectionId. It may be a user-created mail
            // folder persisted by FolderCreate, or a folder with no JMAP
            // mailbox at all (e.g. Outbox "6").
            match state.storage.get_folder(username, collection_id).await {
                Ok(Some(row)) if row.backend_kind == "jmap" => {
                    explicit_mailbox_id = Some(row.backend_id.clone());
                    "user"
                }
                // A transient storage read failure must NOT be conflated with
                // an unmapped collection: answering Status 1 with no cursor
                // and no query state would make every later non-zero Sync take
                // the empty-state path and skip the folder's existing mail
                // until a manual re-prime. Propagate so the caller answers a
                // retryable Status 5.
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "failed to read folder mapping for collection {collection_id}: {e}"
                    ));
                }
                _ => {
                    // CollectionId has no JMAP mailbox (e.g. Outbox "6").
                    // Return empty sync response — no emails to sync. The key must
                    // be durably stored before it is handed out: an unpersisted
                    // key makes the next non-zero Sync look stale (Status 3) and
                    // the client re-primes forever while storage is failing.
                    let new_sync_key = Uuid::new_v4().simple().to_string();
                    state
                        .storage
                        .set_sync_key(username, state_collection_id, &new_sync_key, None)
                        .await
                        .map_err(|e| {
                            anyhow::anyhow!(
                                "failed to persist the empty-collection sync key for {collection_id}: {e}"
                            )
                        })?;
                    return Ok(format!(
                        "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status></Collection>",
                        new_sync_key, collection_id
                    ));
                }
            }
        }
    };

    let jmap = match &state.jmap_client {
        Some(j) => j.clone(),
        None => {
            // JMAP not configured — return empty sync. The key must be persisted
            // first (see the empty-collection branch above): an unpersisted key
            // makes the next non-zero Sync look stale.
            let new_sync_key = Uuid::new_v4().simple().to_string();
            state
                .storage
                .set_sync_key(username, state_collection_id, &new_sync_key, None)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "failed to persist the sync key for collection {collection_id}: {e}"
                    )
                })?;
            return Ok(format!(
                "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status></Collection>",
                new_sync_key, collection_id
            ));
        }
    };

    // Validate a non-zero SyncKey against the key this collection last issued,
    // BEFORE any backend work. [MS-ASCMD] §2.2.3.181.4: a non-zero key MUST match
    // the key the collection last issued, else the client's view is stale and it
    // must re-prime (Status 3). This covers BOTH a delta retry and a prime
    // CONTINUATION:
    //   - A delta retry after a lost response carries the client's LAST RECEIVED
    //     key; without this check it would be diffed against the NEWER stored
    //     token/baseline — the membership feed reports nothing and the advanced
    //     flag baseline suppresses the flag-only `<Change>` the lost response
    //     carried, so the edit is never delivered.
    //   - A prime continuation commits its cursor and SyncKey in ONE transaction
    //     (`set_email_sync_cursor_and_key`), so the echoed key identifies the exact
    //     page boundary; a retry after a LOST continuation response carries the
    //     PREVIOUS key, and resuming from the advanced cursor would start AFTER
    //     the lost page — those messages are already inside the initial query
    //     state, so no later delta recovers them.
    // Rejecting the stale key forces a re-prime that re-delivers from the head.
    if incoming_sync_key != "0" {
        let valid = match state
            .storage
            .get_sync_key(username, state_collection_id)
            .await
        {
            Ok(Some((stored, _))) => stored == incoming_sync_key,
            Ok(None) => false,
            // A storage READ failure is not a stale key: answering Status 3
            // would discard a window the client legitimately holds. Propagate
            // so the caller answers a retryable Status 5 with the incoming key.
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Failed to read the stored email sync key; deferring"
                );
                return Err(anyhow::anyhow!(
                    "failed to read the email sync key for collection {state_collection_id}: {e}"
                ));
            }
        };
        if !valid {
            return Ok(format!(
                "<Collection><Class>Email</Class><SyncKey>0</SyncKey><CollectionId>{}</CollectionId><Status>3</Status></Collection>",
                xml_escape(collection_id)
            ));
        }
    }

    // [MS-ASCMD] §2.2.3.72: GetChanges=0 asks only for the client's own
    // mutations to be acknowledged. Nothing is delivered, so nothing may be
    // consumed either: the queue, the prime cursor and the query token must all
    // survive, or the changes queued between two Syncs would never reach the
    // client (the next GetChanges=1 Sync would start from the advanced state).
    // The key still rotates (the client requires a fresh one) while carrying the
    // previous token forward unchanged.
    //
    // A `SyncKey` of 0 is EXEMPT: §2.2.3.181.4 states that key 0 "initializes
    // the synchronization state on the server and causes a full synchronization
    // of the collection", so there is no window to acknowledge and nothing to
    // carry forward. Taking the ack-only path there would hand the client a key
    // with no cursor and no query state, and its first GetChanges=1 request
    // would then have to be answered Status 3 + SyncKey 0 (a wasted round trip
    // that re-primes anyway).
    if !get_changes && incoming_sync_key != "0" {
        let carried_token = match state
            .storage
            .get_sync_key(username, state_collection_id)
            .await
        {
            Ok(Some((_, token))) => token,
            Ok(None) => None,
            // Fail closed: acknowledging without knowing the watermark could
            // drop the pending changes.
            Err(e) => {
                tracing::warn!(error = %e, "Failed to read the email sync token; deferring");
                return Err(anyhow::anyhow!(
                    "failed to read the email sync key for collection {state_collection_id}: {e}"
                ));
            }
        };
        let new_sync_key = Uuid::new_v4().simple().to_string();
        state
            .storage
            .set_sync_key(
                username,
                state_collection_id,
                &new_sync_key,
                carried_token.as_deref(),
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "failed to persist the acknowledged sync key for collection {collection_id}: {e}"
                )
            })?;
        return Ok(format!(
            "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status></Collection>",
            new_sync_key,
            xml_escape(collection_id)
        ));
    }

    let account_id = match jmap.get_account_id(username, password).await {
        Ok(id) => id,
        Err(e) => {
            // The account id is the prerequisite for BOTH the initial prime and
            // the delta path. A transient session/round-trip failure here must
            // NOT be acknowledged with a fresh key: the key is not stored, so
            // the client's next non-zero Sync would enter the delta path with no
            // state and answer repeated empty-success windows — the mailbox is
            // then never primed until the client manually resets. Fail closed
            // with the incoming key so the client retries the same Sync.
            tracing::warn!(error = %e, "Failed to get JMAP account ID for email sync; deferring");
            return Err(anyhow::anyhow!(
                "failed to resolve JMAP mail account for collection {state_collection_id}: {e}"
            ));
        }
    };

    // Resolve the concrete JMAP mailbox id backing this collection. The delta
    // path drives it through the mailbox-scoped `Email/queryChanges` feed
    // (RFC 8620 §5.6); the account-wide `Email/changes` would leak mail from
    // every other folder into this collection. A user-created folder carries
    // the id directly (its EAS ServerId *is* the mailbox id); a system role
    // resolves through its JMAP role. `None` (a role that genuinely has no
    // mailbox) scopes to nothing, so the delta answers empty rather than
    // leaking; a resolution *failure* is a retryable error (Status 5), never a
    // silent empty window — see the error arm below.
    let resolved_mailbox_id: Option<String> = match explicit_mailbox_id.as_deref() {
        Some(id) => Some(id.to_string()),
        None => match jmap
            .get_mailbox_ids_for_role(&account_id, mailbox_role, username, password)
            .await
        {
            Ok(ids) => ids.into_iter().next(),
            Err(e) => {
                // A transient role-resolution failure must NOT be flattened to
                // "no mailbox": the delta path would then treat the collection
                // as having no mailbox, clear the stored query state and answer
                // an empty success window — losing every change made during the
                // outage until a full re-prime. Fail closed (Status 5) with the
                // stored token untouched so the next Sync retries the same
                // resolution and the change set is delivered once the backend
                // recovers. A genuinely mailbox-less role is `Ok(empty)`, not an
                // error, and still scopes to nothing.
                tracing::warn!(
                    error = %e,
                    role = %mailbox_role,
                    "Failed to resolve JMAP mailbox id for collection; deferring sync"
                );
                return Err(anyhow::anyhow!(
                    "failed to resolve mailbox for collection {state_collection_id}: {e}"
                ));
            }
        },
    };

    // For initial sync (sync_key="0"), fetch all emails and store JMAP state token.
    // Routing keys off cursor presence: a clipped initial sync returns a new
    // SyncKey plus <MoreAvailable/>, so the client's follow-up request carries
    // a non-zero key that must RESUME the initial sync, not diff deltas. That
    // routing decision hinges on the cursor, so a transient cursor-read failure
    // must NOT be flattened to "no cursor": the request would then be routed to
    // the delta path from the first page's query state (which already covers the
    // not-yet-delivered tail), permanently skipping those messages. Fail closed
    // (Status 5) so the next Sync retries the same read.
    let cursor_present = match state
        .storage
        .get_email_sync_cursor(username, state_collection_id)
        .await
    {
        Ok(cursor) => cursor.is_some(),
        Err(e) => {
            tracing::warn!(error = %e, "Failed to read email sync cursor; deferring sync");
            return Err(anyhow::anyhow!(
                "failed to read email sync cursor for collection {state_collection_id}: {e}"
            ));
        }
    };
    // Route by the incoming key and the persisted cursor (the key itself was
    // validated above).
    let route = route_email_sync(incoming_sync_key, cursor_present);
    match route {
        EmailSyncRoute::Initial => {
            // A fresh prime must never inherit a previous sync's continuation:
            // after a Status 3 re-priming, re-provisioning or an account reset
            // the client restarts from SyncKey "0" and must see the first
            // messages again, not the tail of the abandoned cursor. A stale
            // overflow queue from the previous sync state is equally invalid.
            if let Err(e) = state
                .storage
                .clear_email_sync_cursor(username, state_collection_id)
                .await
            {
                tracing::warn!(error = %e, "Failed to clear email sync cursor on re-prime");
            }
            if let Err(e) = state
                .storage
                .clear_email_sync_pending(username, state_collection_id)
                .await
            {
                tracing::warn!(error = %e, "Failed to clear email sync queue on re-prime");
            }
            return handle_email_initial_sync(
                &EmailSyncCtx {
                    state,
                    jmap: &jmap,
                    account_id: &account_id,
                    username,
                    password,
                    collection_id,
                    state_collection_id,
                    window,
                    options: resolved_collection_options,
                    conversation_mode,
                    mailbox_id: explicit_mailbox_id.as_deref(),
                    delta_mailbox_id: resolved_mailbox_id.as_deref(),
                },
                mailbox_role,
            )
            .await;
        }
        EmailSyncRoute::InitialContinuation => {
            handle_email_initial_sync(
                &EmailSyncCtx {
                    state,
                    jmap: &jmap,
                    account_id: &account_id,
                    username,
                    password,
                    collection_id,
                    state_collection_id,
                    window,
                    options: resolved_collection_options,
                    conversation_mode,
                    mailbox_id: explicit_mailbox_id.as_deref(),
                    delta_mailbox_id: resolved_mailbox_id.as_deref(),
                },
                mailbox_role,
            )
            .await
        }
        EmailSyncRoute::Delta => {
            handle_email_delta_sync(&EmailSyncCtx {
                state,
                jmap: &jmap,
                account_id: &account_id,
                username,
                password,
                collection_id,
                state_collection_id,
                window,
                options: resolved_collection_options,
                conversation_mode,
                mailbox_id: explicit_mailbox_id.as_deref(),
                delta_mailbox_id: resolved_mailbox_id.as_deref(),
            })
            .await
        }
    }
}

/// Request-scoped context for one email collection Sync, mirroring `SyncCtx`
/// so the handlers stay under clippy's argument-count threshold.
#[derive(Clone, Copy)]
struct EmailSyncCtx<'a> {
    state: &'a Arc<AppState>,
    jmap: &'a Arc<JmapClient>,
    account_id: &'a str,
    username: &'a str,
    password: &'a SecretString,
    collection_id: &'a str,
    state_collection_id: &'a str,
    window: usize,
    /// The sticky-resolved per-collection `<Options>` block
    /// ([MS-ASCMD] §2.2.3.125.6) that shapes every rendered body.
    options: &'a crate::eas_sync_options::EasSyncCollectionOptions,
    /// `<airsync:ConversationMode>` for this collection ([MS-ASCMD] §2.2.3.36.2).
    conversation_mode: bool,
    /// Concrete JMAP mailbox id for a user-created mail folder, whose EAS
    /// ServerId *is* the mailbox id (such folders have no JMAP role). When
    /// `Some`, the mailbox is queried directly instead of by role.
    mailbox_id: Option<&'a str>,
    /// Concrete JMAP mailbox id resolved for the *delta* path's mailbox-scoped
    /// `Email/queryChanges` feed, for BOTH a user-created folder (its ServerId)
    /// and a system role (resolved from the role). `None` when the collection
    /// has no mailbox at all, in which case the delta answers empty rather than
    /// diffing the account-wide `Email/changes` (which would leak every other
    /// folder's mail into this collection).
    delta_mailbox_id: Option<&'a str>,
}

/// Initial email sync (EAS SyncKey "0"): page the mailbox by `position`,
/// honoring the response window with `<MoreAvailable/>` + a persisted
/// resume cursor (MS-ASCMD §2.2.3.199).
async fn handle_email_initial_sync(
    ctx: &EmailSyncCtx<'_>,
    mailbox_role: &str,
) -> anyhow::Result<String> {
    let EmailSyncCtx {
        state,
        jmap,
        account_id,
        username,
        password,
        collection_id,
        state_collection_id,
        window,
        options,
        conversation_mode,
        mailbox_id,
        delta_mailbox_id,
    } = *ctx;
    // The ONE concrete mailbox this collection resolves to: a user-created
    // folder's ServerId IS its mailbox id, otherwise the caller's single
    // `Mailbox/query` result. The page fetch, the keyword baseline and the
    // membership filter all use it, so a role that moves mid-sync cannot make
    // one of them read a different mailbox than another.
    let collection_mailbox_id = mailbox_id.or(delta_mailbox_id);
    // A previous initial sync may have left a resume cursor (window filled
    // before the mailbox drained). Spec-wise the client follows up with the
    // new SyncKey, and this is the request that must continue, not restart.
    //
    // Paging note: `Email/query` sorts `receivedAt` descending (newest
    // first). The continuation is pinned to the LAST message the first window
    // delivered via an RFC 8620 §5.5 `anchor` (`anchorOffset: 1` starts the
    // window immediately after it), because numeric `position` paging skips a
    // message whenever a concurrent deletion shifts the tail below the stored
    // offset. A deleted anchor is reported as `anchorNotFound` and falls back
    // to the numeric position (which, with the anchor gone, is the best
    // remaining estimate). Mail that arrives during paging sorts before the
    // anchor and is re-reported by the delta from the first window's state.
    let (start_position, cursor_state, cursor_anchor) = match state
        .storage
        .get_email_sync_cursor(username, state_collection_id)
        .await
    {
        Ok(cursor) => cursor.unwrap_or((0, None, None)),
        Err(e) => {
            // A transient cursor READ failure must not be flattened to "no
            // cursor" (start from position 0 with no anchor or base state):
            // that would restart the walk from the beginning, re-capturing the
            // keyword baseline and re-deriving every page. Fail closed
            // (retryable) so the next Sync re-reads the same cursor — matching
            // the routing guard in `handle_email_sync`.
            tracing::warn!(error = %e, "Failed to read email sync cursor; deferring sync");
            return Err(anyhow::anyhow!(
                "failed to read email sync cursor for collection {state_collection_id}: {e}"
            ));
        }
    };

    // Capture the keyword (flag) baseline at the START of the initial sync,
    // BEFORE the first window is fetched. `Email/queryChanges` cannot report a
    // flag-only edit, so the baseline diff is the only signal for it. Capturing
    // it only after the mailbox drained would fold a flag edit that happened
    // during pagination into the baseline as "already synchronized" and the
    // edit would never be sent as a `<Change>`. A continuation page
    // (`start_position > 0`) keeps the baseline the first page captured.
    if start_position == 0
        && let Some(mailbox_id) = collection_mailbox_id
    {
        capture_email_keyword_baseline(
            state,
            jmap,
            account_id,
            mailbox_id,
            username,
            password,
            state_collection_id,
        )
        .await?;
    }

    // Fetch emails from JMAP for the requested mailbox, one window at a time.
    let fetch_limit = window.max(1) as u64;
    let anchor: Option<&str> = cursor_anchor.as_deref();
    let mut result = crate::email::fetch_emails_jmap(
        state,
        &crate::email::FetchEmailsParams {
            account_id,
            mailbox_role,
            position: start_position,
            limit: fetch_limit,
            anchor,
            anchor_offset: 1,
            username,
            password,
            search_filter: None,
            mailbox_id: collection_mailbox_id,
        },
    )
    .await;
    // A vanished anchor is recoverable (RFC 8620 §5.5 `anchorNotFound`): the
    // pinned continuation cannot resume from it. Restart the page from the HEAD
    // (position 0, no anchor) rather than from any stored numeric offset. The
    // stored `start_position` is the index PAST the previous window; when the
    // anchor is deleted it is NOT safe to resume at `start_position` or even
    // `start_position - 1`: more than the anchor may have been deleted above the
    // stored offset, so a numeric resume can skip an undelivered message — and
    // that message is already inside the first window's query state, so no later
    // delta would ever re-report it. Restarting from the head re-delivers the
    // prefix (already-delivered messages are re-sent as `<Add>`; EAS keys items
    // by ServerId, so the client deduplicates them), guaranteeing no message is
    // skipped. The keyword baseline is NOT re-captured (that guard keys on the
    // original `start_position`, not this fallback).
    if anchor.is_some() && matches!(&result, Ok(r) if r.anchor_not_found) {
        tracing::info!(
            user = %username,
            collection_id,
            "Initial email sync anchor no longer exists; restarting the page from the head"
        );
        result = crate::email::fetch_emails_jmap(
            state,
            &crate::email::FetchEmailsParams {
                account_id,
                mailbox_role,
                position: 0,
                limit: fetch_limit,
                anchor: None,
                anchor_offset: 0,
                username,
                password,
                search_filter: None,
                mailbox_id: collection_mailbox_id,
            },
        )
        .await;
    }
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            // A transient `Email/query` failure must NOT be acknowledged with a
            // fresh SyncKey: that stores a key for a mailbox we never primed, so
            // the client's next non-zero Sync enters the delta path with no base
            // state and the folder is never populated until a manual re-prime.
            // Propagate so `handle_email_sync`'s caller answers a retryable
            // Status 5 with the incoming key untouched, and the next Sync retries
            // the same prime.
            tracing::warn!(error = %e, "Failed to fetch emails from JMAP for initial sync");
            return Err(anyhow::anyhow!(
                "failed to fetch emails for initial sync of collection {state_collection_id}: {e}"
            ));
        }
    };

    let new_sync_key = Uuid::new_v4().simple().to_string();

    // More content remains when the mailbox holds more than we have delivered
    // so far. Progress is measured from RFC 8620 §5.5's authoritative response
    // `position` — the absolute index of the first returned id — NOT a locally
    // accumulated numeric offset: with an `anchor` continuation the offset is
    // only a fallback estimate, and a concurrent deletion before the anchor
    // shifts every later index, so a stale offset would OVERSTATE progress and
    // could clear the cursor (or stop reporting `<MoreAvailable/>`) while items
    // remain undelivered. A page that delivered NOTHING is the end of the walk:
    // with the anchor continuation a zero-item page means the anchor was the
    // oldest match, so `total` growing (mail arriving mid-sync) must not spin a
    // fresh empty window forever — the delta from the first window's state
    // delivers anything that arrived during pagination.
    let delivered = result.emails.len() as u64;
    let remaining = if delivered > 0 {
        result
            .total
            .saturating_sub(result.query_position.saturating_add(delivered))
    } else {
        0
    };

    // The query state captured at the START of the initial sync is the delta
    // base: `Email/queryChanges` resumes from a `queryState`, and a base taken
    // from the FIRST window makes the delta re-report anything that arrived
    // while the initial sync paginated (a duplicate Add the client resolves by
    // ServerId). A base taken from a LATER window would silently skip a message
    // that arrived mid-sync and was never delivered. Keep the first window's
    // state across continuation pages; `fetch_emails_jmap` only fills
    // `query_state` for roles backed by a JMAP mailbox, so a page that could not
    // supply one keeps whatever the cursor already holds.
    let base_state_token: Option<String> = match cursor_state.clone() {
        Some(s) => Some(s),
        None if !result.query_state.is_empty() => Some(result.query_state.clone()),
        None => None,
    };

    let mut commands_xml = String::new();
    for email in &result.emails {
        let jmap_id = email.id.as_deref().unwrap_or("unknown");
        // `Email/query` and `Email/get` are separate calls: a message can leave
        // this mailbox between them. Its departure is reported by
        // `Email/queryChanges` from the base state captured by the SAME query
        // that returned its id, so delivering it as an `<Add>` would leave a
        // ghost item the client must be told to delete — and a Delete for an id
        // the client never received is a no-op. Membership comes from the
        // already-fetched `mailboxIds` (no extra round trip); a row without a
        // usable map is delivered (never silently dropped).
        if let Some(mailbox_id) = collection_mailbox_id
            && let Some(mids) = email.mailbox_ids.as_ref()
            && !mids.get(mailbox_id).copied().unwrap_or(false)
        {
            tracing::debug!(
                user = %username,
                collection_id,
                email_id = %jmap_id,
                "Skipping an initial-sync message that left the mailbox before it was read"
            );
            continue;
        }
        let server_id = crate::email::email_server_id_from_jmap_id(jmap_id);
        // Seed the flag baseline for a delivered `<Add>` (same rationale as the
        // delta path's `render_pending_email_op`): a message that arrived during
        // pagination is absent from the baseline captured at the start of the
        // sync, and the bounded rotating scan records a first observation
        // WITHOUT a `<Change>`, so a flag edit made before the scan reaches the
        // message would be silently dropped. Recording the delivered keywords
        // makes the next scan report any change from the client-visible state. A
        // failed write fails the prime closed (retryable); the upsert is
        // idempotent, so a retry re-seeds cleanly.
        state
            .storage
            .upsert_email_keyword(
                username,
                state_collection_id,
                jmap_id,
                &email.sorted_active_keywords(),
            )
            .await
            .map_err(|e| {
                tracing::warn!(
                    error = %e,
                    email_id = %jmap_id,
                    "Failed to seed email keyword baseline for initial-sync Add"
                );
                anyhow::anyhow!(
                    "failed to seed email keyword baseline for initial-sync Add {jmap_id}"
                )
            })?;
        let app_data = crate::email::render_jmap_email_as_eas_application_data_with_options(
            email,
            &server_id,
            collection_id,
            options,
            conversation_mode,
            true,
        );
        let _ = write!(
            commands_xml,
            "<Add><ServerId>{}</ServerId><ApplicationData>{}</ApplicationData></Add>",
            server_id, app_data,
        );
    }

    tracing::info!(
        user = %username,
        collection_id,
        position = start_position,
        delivered = delivered,
        total = result.total,
        remaining,
        email_count = result.emails.len(),
        sync_type = "initial",
        "Building EAS email sync response"
    );

    if remaining > 0 {
        // The continuation is pinned to the last delivered message (RFC 8620
        // §5.5 anchor), with the numeric position kept as the fallback for a
        // deleted anchor. The stored `position` is the response's AUTHORITATIVE
        // absolute index advanced past this window (`query_position +
        // delivered`), not a locally accumulated offset — the two differ once
        // an anchor is in play or a concurrent deletion shifted the tail, and
        // only the authoritative value keeps the fallback (and the progress
        // estimate) correct.
        // The authoritative continuation anchor is query_last_id (from the
        // ordered Email/query ids), not the last Email/get item — the get
        // response may reorder results, in which case emails.last() would
        // advance the window by only one message per page. RFC 8620 §5.5.
        let last_delivered_id = result.query_last_id.clone();

        // Persist the resume cursor AND the response SyncKey in ONE transaction.
        // A clipped prime acknowledges its window only when both are durable
        // together: a stored cursor with the SyncKey still at the previous value
        // (or the reverse) would let a continuation or retry resume from a state
        // the client was never told about. On failure neither write commits, so
        // the client re-sends SyncKey 0, the re-prime restarts from position 0,
        // and the first window is re-delivered (clients resolve the duplicate
        // Adds by ServerId).
        if let Err(e) = state
            .storage
            .set_email_sync_cursor_and_key(
                username,
                state_collection_id,
                result.query_position.saturating_add(delivered),
                base_state_token.as_deref(),
                last_delivered_id.as_deref(),
                &new_sync_key,
            )
            .await
        {
            tracing::warn!(error = %e, "Failed to persist email initial-sync cursor and key; refusing to acknowledge clipped window");
            return Err(anyhow::anyhow!(
                "failed to persist email initial-sync cursor for collection {state_collection_id}"
            ));
        }
        let response = format!(
            "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status><MoreAvailable/><Commands>{}</Commands></Collection>",
            new_sync_key, collection_id, commands_xml
        );
        tracing::info!(
            user = %username,
            collection_id,
            sync_type = "initial",
            window_clipped = true,
            "EAS email sync response built"
        );
        return Ok(response);
    }

    // Mailbox drained: persist the SyncKey + query state for the delta path
    // FIRST, then drop the resume cursor. The SyncKey write is MANDATORY here:
    // the client is told to continue from this key and its next non-zero Sync
    // routes to the DELTA path. If the key/token were not stored, that delta
    // would start from an empty state — for a role-scoped collection the delta
    // then answers an empty success window indefinitely and the mailbox stays
    // unprimed until a manual re-prime. Fail closed (retryable) instead: the
    // client re-sends SyncKey 0 (a fresh prime), or, with the cursor still
    // present, re-runs this initial path; re-delivered `<Add>`s are
    // deduplicated by the client's ServerId keying.
    // The cursor is now redundant: the key/token is the delta base, and a
    // leftover cursor would re-route EVERY later Sync to this initial path —
    // empty pages and fresh keys, never a delta, so new mail would stop being
    // delivered. Commit the key/token AND the cursor deletion in ONE
    // transaction so that state is unreachable.
    if let Err(e) = state
        .storage
        .set_sync_key_and_clear_email_cursor(
            username,
            state_collection_id,
            &new_sync_key,
            base_state_token.as_deref(),
        )
        .await
    {
        tracing::warn!(
            error = %e,
            "Failed to persist initial email sync key and clear the cursor; refusing to acknowledge the drained prime"
        );
        return Err(anyhow::anyhow!(
            "failed to persist initial email sync key for collection {state_collection_id}"
        ));
    }

    let response = format!(
        "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status><Commands>{}</Commands></Collection>",
        new_sync_key, collection_id, commands_xml
    );
    tracing::info!(
        user = %username,
        collection_id,
        sync_type = "initial",
        email_count = result.emails.len(),
        "EAS email sync response built"
    );
    Ok(response)
}

/// Delta email sync (EAS SyncKey != "0"): drain a persisted overflow queue
/// first, then diff the mailbox-scoped `Email/queryChanges` feed from the
/// stored query state, honoring the
/// response window with `<MoreAvailable/>` (MS-ASCMD §2.2.3.199).
/// The collection's JMAP state token is missing while its mailbox exists, so a
/// delta cannot be computed. The caller answers Status 3 + SyncKey 0, which
/// makes the client perform a fresh initial sync (and capture a new token).
#[derive(Debug)]
struct EmailPrimeRequired;

impl std::fmt::Display for EmailPrimeRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("email delta requires a re-prime: no JMAP state token")
    }
}

impl std::error::Error for EmailPrimeRequired {}

async fn handle_email_delta_sync(ctx: &EmailSyncCtx<'_>) -> anyhow::Result<String> {
    let EmailSyncCtx {
        state,
        jmap,
        account_id,
        username,
        password,
        collection_id,
        state_collection_id,
        window,
        delta_mailbox_id,
        ..
    } = *ctx;
    let owner = crate::ews::owner_from_username(username);
    let new_sync_key = Uuid::new_v4().simple().to_string();

    // Stored (sync key, JMAP state token).
    let previous_state = state
        .storage
        .get_sync_key(username, state_collection_id)
        .await?;
    let jmap_state_token = previous_state.as_ref().and_then(|(_, token)| token.clone());

    // ---- 1) Drain a previously persisted overflow queue first. ----------
    // Its ops precede (in delivery order) anything a fresh diff would
    // return, and its `base_state` is the only point the stored token may
    // advance to without re-delivering queued ops.
    if let Some((ops_json, base_state)) = state
        .storage
        .get_email_sync_pending(username, state_collection_id)
        .await?
    {
        let queue: Vec<PendingEmailOp> = serde_json::from_str(&ops_json).unwrap_or_default();
        let take = queue.len().min(window.max(1));
        let (deliver, leftover) = queue.split_at(take);

        let mut commands_xml = String::new();
        let mut seeds: Vec<(String, Vec<String>)> = Vec::new();
        for op in deliver {
            // A transient fetch failure aborts the drain before any state is
            // committed: the caller answers Status 5 and the queue (and the
            // stored token) stay intact, so the next Sync retries the same ops
            // instead of dropping a change the client never received.
            let (xml, seed) = render_pending_email_op(ctx, op).await?;
            commands_xml.push_str(&xml);
            if let Some(seed) = seed {
                seeds.push(seed);
            }
        }

        if !leftover.is_empty() {
            // Still more behind this window: keep the queue (and the stored
            // token exactly where it is) and tell the client to sync again. The
            // queue replacement and the delivered window's rendered seeds are
            // written in ONE transaction via `set_email_sync_pending_and_key`
            // so the queue remainder and sync key advance are atomic — a partial
            // failure leaves neither written and the next Sync retries from the
            // pre-window state instead of re-delivering or losing ops.
            // FAIL CLOSED: a failed serialization or write must not acknowledge
            // the window or hand out an unpersisted key. Propagating leaves the
            // queue and stored token untouched, so the caller answers a
            // retryable Status 5 carrying the incoming key and the next Sync
            // retries the same window.
            let leftover_json = serde_json::to_string(&leftover)
                .context("serializing the email delta queue remainder")?;
            state
                .storage
                .set_email_sync_pending_and_key(
                    username,
                    state_collection_id,
                    &leftover_json,
                    &base_state,
                    &new_sync_key,
                    jmap_state_token.as_deref(),
                    &seeds,
                )
                .await
                .context("persisting the email delta queue remainder and key")?;
            tracing::info!(
                user = %username,
                collection_id,
                delivered = take,
                queued = leftover.len(),
                sync_type = "delta-queue",
                window_clipped = true,
                "Building EAS email delta sync response from overflow queue"
            );
            return Ok(format!(
                "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status><MoreAvailable/><Commands>{}</Commands></Collection>",
                new_sync_key, collection_id, commands_xml
            ));
        }

        // Queue drained within this window: drop the queue AND advance the
        // stored token to the queue's base state in ONE transaction. The next
        // Sync diffs from there and picks up everything that happened since —
        // no re-delivery, no loss. The two writes MUST be atomic: if the queue
        // were cleared but the key advance failed, the stored token would still
        // sit at the pre-drain value while the queue was gone, so the next delta
        // would recompute the WHOLE change set and replay the already-delivered
        // commands; if the key advanced but the clear failed, the same ops would
        // be re-delivered from the stale queue. Either way the client sees
        // duplicates. On failure the delivered window is NOT acknowledged: the
        // caller answers a retryable Status 5 carrying the incoming key, the
        // queue and stored token are left untouched (the transaction rolled
        // back), and the same drain is retried once storage recovers.
        //
        // The drain CLAIMS the queue (storage `rows_affected == 1`): if two
        // overlapping Sync requests rendered the same ops, only the claimer
        // advances the token. A loser (`Ok(false)`) must NOT acknowledge its
        // window — answering success would re-deliver the ops the winner is
        // already committing — so it also fails closed (retryable Status 5),
        // and its next Sync finds the queue gone and diffs from the winner's
        // advanced token instead of replaying.
        match state
            .storage
            .drain_email_sync_queue(
                username,
                state_collection_id,
                &ops_json,
                &new_sync_key,
                &base_state,
                &seeds,
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    user = %username,
                    collection_id,
                    "Email delta queue was claimed by a concurrent Sync; not acknowledging"
                );
                return Err(anyhow::anyhow!(
                    "email delta queue for collection {state_collection_id} was already drained by a concurrent Sync"
                ));
            }
            Err(e) => {
                tracing::warn!(
                    user = %username,
                    collection_id,
                    error = %e,
                    "Failed to atomically drain email delta queue; refusing to acknowledge"
                );
                return Err(anyhow::anyhow!(
                    "failed to drain email delta queue for collection {state_collection_id}"
                ));
            }
        }
        tracing::info!(
            user = %username,
            collection_id,
            delivered = take,
            sync_type = "delta-queue",
            queue_drained = true,
            "Building EAS email delta sync response from overflow queue"
        );
        return Ok(format!(
            "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status><Commands>{}</Commands></Collection>",
            new_sync_key, collection_id, commands_xml
        ));
    }

    // ---- 2) Fresh diff from the stored JMAP state token. ---------------
    // A mailbox that RESOLVES but has no stored JMAP state token cannot be
    // diffed: answering an empty success would silently stop delivering mail
    // for this collection forever. The client must re-prime instead (the
    // caller answers Status 3 + SyncKey 0, exactly like an invalid SyncKey).
    if delta_mailbox_id.is_some() && jmap_state_token.is_none() {
        tracing::warn!(
            user = %username,
            collection_id,
            "Email delta has a resolved mailbox but no JMAP state token; forcing a re-prime"
        );
        return Err(anyhow::Error::new(EmailPrimeRequired));
    }
    let Some(old_state) = jmap_state_token
        .clone()
        .filter(|_| delta_mailbox_id.is_some())
    else {
        // The collection has no JMAP mailbox at all (e.g. the role was never
        // provisioned). Keep the client's progress valid and let the next
        // initial sync establish a base.
        if let Err(e) = state
            .storage
            .set_sync_key(username, state_collection_id, &new_sync_key, None)
            .await
        {
            // The key is the durable record that this window was acknowledged,
            // so it must be persisted BEFORE it is handed to the client:
            // answering a key the gateway never stored would make the client's
            // next Sync present an unknown key. Fail closed (retryable).
            tracing::warn!(
                error = %e,
                user = %username,
                collection_id,
                "Failed to update email sync key; refusing to acknowledge"
            );
            return Err(anyhow::anyhow!(
                "failed to update email sync key for collection {state_collection_id}"
            ));
        }
        return Ok(format!(
            "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status></Collection>",
            new_sync_key, collection_id
        ));
    };
    // The branch above only reaches here when a mailbox was resolved; treat a
    // contradiction defensively as "re-prime required" rather than panicking.
    let Some(mailbox_id) = delta_mailbox_id else {
        return Err(anyhow::Error::new(EmailPrimeRequired));
    };

    let (ops, final_state, keyword_scan) = match accumulate_email_changes(
        &AccumulateEmailChangesCtx {
            state,
            jmap,
            account_id,
            mailbox_id,
            state_collection_id,
            username,
            password,
            old_state: &old_state,
            collection_id,
            owner,
        },
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            // The stored query state is no longer valid on the backend (the
            // change log was trimmed, or the mailbox was recreated): force the
            // client to re-prime with SyncKey 0, which re-establishes a base.
            // This is not a transient hiccup, so it is not answered with an
            // empty success window.
            if e.downcast_ref::<crate::jmap::CannotCalculateChanges>()
                .is_some()
            {
                tracing::info!(
                    user = %username,
                    collection_id,
                    error = %e,
                    "Email delta state no longer calculable; forcing re-prime"
                );
                if let Err(e) = state
                    .storage
                    .set_sync_key(username, state_collection_id, "0", None)
                    .await
                {
                    tracing::warn!(error = %e, "Failed to reset email sync key for re-prime");
                }
                return Ok(format!(
                    "<Collection><Class>Email</Class><SyncKey>0</SyncKey><CollectionId>{}</CollectionId><Status>3</Status></Collection>",
                    collection_id
                ));
            }
            // Any other failure is transient (backend outage, transport): it
            // must NOT be acknowledged. Answering an empty Status 1 window
            // would tell the client it is up to date, and rewriting the stored
            // key/token would advance past changes that were never delivered.
            // Propagate so the caller answers a retryable Status 5 with the
            // incoming key and the stored query state untouched.
            tracing::warn!(error = %e, "JMAP Email/queryChanges failed; failing the delta retryably");
            return Err(e);
        }
    };

    // ---- 3) Window the accumulated ops. ---------------------------------
    let take = ops.len().min(window.max(1));
    let (deliver, leftover) = ops.split_at(take);

    let mut commands_xml = String::new();
    // Staged rendered keyword seeds for this delivered window: each `<Add>`/
    // `<Change>` contributes the message's CURRENT keywords. They are written
    // ATOMICALLY with the window's acknowledgement (never eagerly), so a failed
    // window leaves no advanced baseline behind.
    let mut seeds: Vec<(String, Vec<String>)> = Vec::new();
    // Ids whose op rendered NO command: the client never receives them, so the
    // flag scan must not record a baseline row for them.
    let mut undelivered: HashSet<String> = HashSet::new();
    for op in deliver {
        // A transient fetch failure aborts BEFORE any state is committed (no
        // token advance, no overflow queue, no seed write): the caller answers
        // Status 5 carrying the incoming key, so the next Sync re-derives the
        // same change set instead of dropping the op.
        let (xml, seed) = render_pending_email_op(ctx, op).await?;
        if xml.is_empty() {
            undelivered.insert(op.id.clone());
        }
        commands_xml.push_str(&xml);
        if let Some(seed) = seed {
            seeds.push(seed);
        }
    }

    if !leftover.is_empty() {
        // Overflow: stash the remainder plus the state that follows the full
        // change set, and DO NOT advance the stored token (the next diff
        // must not re-report the queued ops).
        // Persist the overflow queue AND the response SyncKey in ONE
        // transaction. The two writes MUST be atomic: saving the queue while the
        // key write fails (or the process stops between the two) would leave the
        // client holding the OLD key while the queue's `base_state` sits AHEAD of
        // it — a retry drains the queued remainder and advances past THIS
        // window's `deliver` ops (which are not in the queue), losing them. On
        // failure the caller answers a retryable Status 5 and the same delta is
        // recomputed from the unchanged token.
        let queued_ok = match serde_json::to_string(leftover) {
            Ok(leftover_json) => match state
                .storage
                .set_email_sync_pending_and_key(
                    username,
                    state_collection_id,
                    &leftover_json,
                    &final_state,
                    &new_sync_key,
                    Some(&old_state),
                    &seeds,
                )
                .await
            {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to atomically persist email delta overflow queue and sync key");
                    false
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "Failed to serialize email delta overflow queue");
                false
            }
        };
        if !queued_ok {
            // The undelivered remainder could not be made durable together with
            // the response key. Fail closed with a retryable server error: the
            // caller answers Status 5 carrying the incoming key and NO commands,
            // the stored token is left untouched, and the same delta drains
            // cleanly once storage recovers. The flag baseline is likewise NOT
            // advanced, so a re-diff still re-derives the flag-only `<Change>`
            // ops that were in the discarded remainder.
            tracing::warn!(
                user = %username,
                collection_id,
                delivered = take,
                queued = leftover.len(),
                sync_type = "delta",
                window_clipped = true,
                "Failed to persist email delta overflow queue; refusing to acknowledge"
            );
            return Err(anyhow::anyhow!(
                "failed to persist email delta overflow queue for collection {state_collection_id}"
            ));
        }
        // The queue, the response key, and this window's rendered seeds are now
        // durable together, so the delivered window IS acknowledged. Advance the
        // remaining flag-scan baseline rows + rotating position (the seeded ids
        // were already written atomically above, so they are skipped).
        let seeded: HashSet<String> = seeds.iter().map(|(id, _)| id.clone()).collect();
        if let Err(e) = persist_keyword_scan(
            state,
            username,
            state_collection_id,
            &keyword_scan,
            &seeded,
            &undelivered,
        )
        .await
        {
            // Best effort: the window, its queue and its key are already
            // committed, so failing here would answer an error whose retry
            // presents the OLD key and forces a full re-prime. A held scan
            // position only makes the next delta re-derive (and re-deliver, which
            // EAS treats idempotently) the flag `<Change>`s it had not recorded.
            tracing::error!(
                error = %e,
                user = %username,
                collection_id,
                "Failed to persist email keyword baseline after overflow; the next delta re-scans"
            );
        }
        tracing::info!(
            user = %username,
            collection_id,
            changed_count = ops.len(),
            delivered = take,
            queued = leftover.len(),
            queued_ok,
            sync_type = "delta",
            window_clipped = true,
            "Building EAS email delta sync response"
        );
        return Ok(format!(
            "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status><MoreAvailable/><Commands>{}</Commands></Collection>",
            new_sync_key, collection_id, commands_xml
        ));
    }

    // Everything fits: advance to the state that follows the delivered set
    // and finish the window. The window's rendered seeds are written in the SAME
    // transaction as the token: the window is acknowledged only once both are
    // durable, so a failed write rolls both back and the retry re-derives the
    // flag-only `<Change>`s rather than suppressing them against an advanced
    // baseline.
    if let Err(e) = state
        .storage
        .set_sync_key_with_seeds(
            username,
            state_collection_id,
            &new_sync_key,
            Some(&final_state),
            &seeds,
        )
        .await
    {
        // The token write is the durable record that this window was
        // acknowledged, and it is the ONLY thing gating the flag-scan baseline
        // below. Fail closed (retryable) rather than proceeding: if the baseline
        // advanced while the stored token still sat at the pre-delta state, a
        // later `Email/queryChanges` from that stale token would re-derive the
        // membership set but NOT re-report a flag-only `<Change>` (the feed
        // reports membership only), so the client would never learn about that
        // edit. This branch holds NO overflow queue, so a retry re-derives the
        // WHOLE change set from the unchanged token and re-delivers it — no loss.
        tracing::warn!(
            error = %e,
            user = %username,
            collection_id,
            "Failed to update email sync key with JMAP state; refusing to acknowledge"
        );
        return Err(anyhow::anyhow!(
            "failed to update email sync key for collection {state_collection_id}"
        ));
    }
    // The whole change set (membership + keyword updates) has now been
    // delivered and its token committed, so the flag-scan baseline rows and
    // rotating position may advance. The seeded ids were written atomically with
    // the token above, so they are skipped here. Persisting the rest only here
    // guarantees a crash before this point re-scans the same window rather than
    // swallowing the updates.
    let seeded: HashSet<String> = seeds.iter().map(|(id, _)| id.clone()).collect();
    if let Err(e) = persist_keyword_scan(
        state,
        username,
        state_collection_id,
        &keyword_scan,
        &seeded,
        &undelivered,
    )
    .await
    {
        // Best effort, for the same reason as the overflow branch above: the
        // token that acknowledges this window is already committed, so an error
        // here would only make the client retry with the old key.
        tracing::error!(
            error = %e,
            user = %username,
            collection_id,
            "Failed to persist email keyword baseline after token commit; the next delta re-scans"
        );
    }

    tracing::info!(
        user = %username,
        collection_id,
        changed_count = ops.len(),
        sync_type = "delta",
        "Building EAS email delta sync response"
    );
    // A flag scan that exhausted its page budget while messages remained left
    // undelivered `<Change>`s behind its HELD position. The token advanced to the
    // state that follows the delivered membership set, but the scan's held
    // position still re-discovers those edits on the next delta — so the client
    // must Sync again now rather than sleep until an unrelated change wakes it.
    // `<MoreAvailable/>` is exactly that signal ([MS-ASCMD] §2.2.3.102.3). The
    // non-deferred completion path is unchanged (no `<MoreAvailable/>`).
    let more_available_tag = if keyword_scan.deferred {
        "<MoreAvailable/>"
    } else {
        ""
    };
    Ok(format!(
        "<Collection><Class>Email</Class><SyncKey>{}</SyncKey><CollectionId>{}</CollectionId><Status>1</Status>{}<Commands>{}</Commands></Collection>",
        new_sync_key, collection_id, more_available_tag, commands_xml
    ))
}

pub async fn handle(
    State(state): State<Arc<AppState>>,
    method: Method,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = make_request_id();
    if !state.cfg.forwarded_https_ok(&headers) {
        return bad_request_response(
            &request_id,
            &format!("{} must be https", state.cfg.trusted_proxy_header),
        );
    }
    if method == Method::OPTIONS {
        return options_response(&request_id);
    }
    if body.len() > MAX_BODY_SIZE {
        // Keep the 1 MiB ceiling for every command except the
        // MIMEData-carrying sends, which are admitted under the derived
        // ceiling (`max_attachment_bytes` * 4/3 + 1 MiB envelope, AUDIT.md
        // §18). The command is resolved from the query/header without
        // decoding the whole body again; the full `parse_request` runs later
        // and remains authoritative.
        let mime_command = value_from_query(&query, "Cmd")
            .map(|c| c.to_ascii_lowercase())
            .map(|c| matches!(c.as_str(), "sendmail" | "smartreply" | "smartforward"))
            .unwrap_or(false);
        let ceiling = if mime_command {
            state.cfg.max_mime_data_bytes()
        } else {
            MAX_BODY_SIZE
        };
        if body.len() > ceiling {
            return bad_request_response(&request_id, "Request body too large");
        }
    }
    let Some((raw_username, password)) = parse_basic_auth(&headers) else {
        return unauth_response(&request_id);
    };
    let username = canonicalize_username(&raw_username, &state.cfg.mail_domain);
    if username != raw_username {
        tracing::info!(
            raw_username = %raw_username,
            canonical_username = %username,
            "Username domain canonicalized to GATEWAY_MAIL_DOMAIN"
        );
    }
    // Verify credentials early to avoid unnecessary processing. A backend
    // outage is answered with 503 (retry) rather than 401 (which would make
    // the client re-prompt for a password) — AUDIT.md §17.
    match state
        .auth_verifier
        .verify_outcome(&username, password.expose_secret())
        .await
    {
        AuthOutcome::Verified => {}
        AuthOutcome::InvalidCredentials => {
            tracing::debug!(request_id = %request_id, user = %username, "Authentication failed");
            return unauth_response(&request_id);
        }
        AuthOutcome::BackendUnavailable => {
            tracing::warn!(
                request_id = %request_id,
                user = %username,
                "Authentication backend unavailable; returning 503"
            );
            // The credential gate runs before `parse_request`, so read the
            // protocol version straight from the header/query to decide whether
            // the (14.0+) `Status` 111 element is legal.
            let protocol_version = headers
                .get("MS-ASProtocolVersion")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .or_else(|| value_from_query(&query, "ProtVer"));
            return service_unavailable_response(
                &request_id,
                AUTH_BACKEND_RETRY_AFTER_SECS,
                protocol_version.as_deref(),
            );
        }
    }
    let wbxml = Wbxml::new();
    // `Bytes` is already a cheap refcounted handle and `Wbxml::decode` takes a
    // slice, so the body is borrowed, not copied: this used to memcpy up to
    // `MAX_BODY_SIZE` (40 MiB) on EVERY EAS request, for a buffer that is only
    // ever read.
    let payload: &[u8] = body.as_ref();
    let wants_wbxml = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase().contains("wbxml"))
        // A bodyless request has no byte to sniff. GetHierarchy is the only
        // bodyless command (its clients are the legacy WBXML ones — 14.0+
        // uses FolderSync), so an absent Content-Type there means WBXML.
        // GetAttachment's response is raw bytes either way.
        .unwrap_or_else(|| {
            payload.first().map(|b| *b != b'<').unwrap_or_else(|| {
                value_from_query(&query, "Cmd")
                    .is_some_and(|cmd| cmd.eq_ignore_ascii_case("GetHierarchy"))
            })
        });
    let xml = if payload.is_empty() {
        String::new()
    } else {
        match wbxml.decode(payload) {
            Ok(s) => s,
            Err(e) => return bad_request_response(&request_id, &format!("Invalid body: {}", e)),
        }
    };
    let req = parse_request(&query, &xml, &headers);
    if req.command.is_empty() {
        return bad_request_response(&request_id, "Cannot determine EAS command");
    }
    // GetHierarchy has no request body; GetAttachment can supply AttachmentName
    // in the URI without XML. Allow an empty body for these commands only —
    // a NON-empty body still goes through `validate_payload`, so a malformed
    // document cannot slip past validation just because the command is one of
    // these two.
    let legacy_bodyless = xml.trim().is_empty()
        && (req.command.eq_ignore_ascii_case("GetHierarchy")
            || req.command.eq_ignore_ascii_case("GetAttachment"));
    if !legacy_bodyless && let Err(e) = validate_payload(&req.command, &xml) {
        return bad_request_response(&request_id, e);
    }
    let device_id = req
        .device_id
        .clone()
        .unwrap_or_else(|| "unknown-device".to_string());

    // Optional PolicyKey enforcement ([MS-ASPROV] §4.1.1). Disabled by default
    // (see eas_require_policy_key): the advertised policy is a no-op, so
    // refusing a client for a stale key only adds friction. When enabled, any
    // command other than `Provision`/`OPTIONS` whose `X-MS-PolicyKey` does not
    // match the stored key is answered with HTTP 200 + global Status 142.
    if !policy_key_accepted(
        &state,
        &username,
        &device_id,
        &req.command,
        req.policy_key.as_deref(),
    )
    .await
    {
        return success_status_response(
            &wbxml,
            wants_wbxml,
            "Provision",
            "Provision:",
            "142",
            "",
            &request_id,
        );
    }

    let folder_ctx = FolderCmdCtx {
        state: &state,
        owner: &username,
        password: &password,
        device_id: &device_id,
        xml: &xml,
        wbxml: &wbxml,
        as_wbxml: wants_wbxml,
        request_id: &request_id,
    };

    match req.command.as_str() {
        "FolderSync" => {
            handle_folder_sync(
                &state,
                &username,
                &password,
                &req,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        "Provision" => {
            handle_provision(
                &state,
                &username,
                &req,
                &xml,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        "Sync" => {
            // Parse all Collection elements from the Sync request.
            // Per MS-ASCMD §2.2.3.31.2, a Sync request can contain
            // multiple Collection elements. Android clients (including
            // Gmail's Exchange account) send multi-collection Sync
            // requests to synchronize calendar and email in one round-trip.
            let sync_collections = parse_sync_collections(&xml);
            let sync_ctx = SyncCtx {
                state: &state,
                username: &username,
                password: &password,
                wbxml: &wbxml,
                as_wbxml: wants_wbxml,
                request_id: &request_id,
                device_id: &device_id,
                global_window_size: if sync_collections.is_empty() {
                    // Legacy single-collection requests carry their window as
                    // a direct child of Sync: it is the collection's own
                    // window, not a global budget (a budget of one collection
                    // would be redundant and could over-clip the response).
                    None
                } else {
                    parse_global_window_size(&xml)
                },
            };
            if sync_collections.is_empty() {
                // Fallback: use the single-collection fields from EasRequest
                // (backward compat for clients that don't nest Collection elements)
                let collection_id = req.collection_id.as_deref().unwrap_or("1");
                let incoming_key = req.sync_key.as_deref().unwrap_or("0");
                let class = req.class.as_deref().unwrap_or("Calendar");
                let parsed_legacy = crate::eas_sync_options::parse_collection_options(&xml);
                let sc = SyncCollection {
                    sync_key: Some(incoming_key.to_string()),
                    collection_id: Some(collection_id.to_string()),
                    class: Some(class.to_string()),
                    window_size: req.window_size,
                    // EasRequest.get_changes defaults to true when absent
                    get_changes: req.get_changes,
                    filter_type: req.filter_type,
                    conversation_mode: parsed_legacy.controls.conversation_mode.unwrap_or(false),
                    deletes_as_moves: parsed_legacy.controls.deletes_as_moves.unwrap_or(true),
                    options: if parsed_legacy.options.explicitly_set {
                        Some(parsed_legacy.options)
                    } else {
                        None
                    },
                    // Use the full xml for single-collection requests so
                    // mutation checks and apply_client_sync_mutations work
                    // correctly (no cross-collection leakage possible).
                    xml: xml.clone(),
                };
                handle_sync_collections(&sync_ctx, &[sc]).await
            } else {
                handle_sync_collections(&sync_ctx, &sync_collections).await
            }
        }
        "Ping" => {
            handle_ping(
                &state,
                &PingInvocation {
                    owner: &username,
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: &request_id,
                },
                &wbxml,
                wants_wbxml,
            )
            .await
        }
        "Settings" => {
            handle_settings(
                &state,
                &username,
                &password,
                &wbxml,
                wants_wbxml,
                &request_id,
                &xml,
            )
            .await
        }
        "ItemOperations" => {
            handle_item_operations(&ItemOperationsCtx {
                state: &state,
                username: &username,
                password: &password,
                xml: &xml,
                wbxml: &wbxml,
                as_wbxml: wants_wbxml,
                request_id: &request_id,
                device_id: &device_id,
                multipart: multipart_requested(&headers),
            })
            .await
        }
        "Search" => {
            handle_search(
                &state,
                &username,
                password,
                &xml,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        "MeetingResponse" => {
            handle_meeting_response(
                &state,
                &username,
                &password,
                &xml,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        "ResolveRecipients" => {
            handle_resolve_recipients(
                &state,
                &username,
                password,
                &xml,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        "ValidateCert" => success_status_response(
            &wbxml,
            wants_wbxml,
            "ValidateCert",
            "ValidateCert:",
            "1",
            "",
            &request_id,
        ),
        "GetItemEstimate" => {
            handle_get_item_estimate(&state, &username, &req, &wbxml, wants_wbxml, &request_id)
                .await
        }
        "MoveItems" => {
            handle_move_items(
                &state,
                &username,
                &password,
                &xml,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        "SendMail" | "SmartReply" | "SmartForward" => {
            handle_send_mail(
                &state,
                &username,
                &password,
                &xml,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        "FolderCreate" => handle_folder_create(&folder_ctx).await,
        "FolderDelete" => handle_folder_delete(&folder_ctx).await,
        "FolderUpdate" => handle_folder_update(&folder_ctx).await,
        "GetHierarchy" => handle_get_hierarchy(&folder_ctx).await,
        "GetAttachment" => {
            handle_get_attachment(&GetAttachmentCtx {
                state: &state,
                owner: &username,
                password: &password,
                xml: &xml,
                attachment_name: value_from_query(&query, "AttachmentName").as_deref(),
                wbxml: &wbxml,
                as_wbxml: wants_wbxml,
                request_id: &request_id,
            })
            .await
        }
        "Find" => {
            handle_find(
                &state,
                &username,
                &password,
                &xml,
                &wbxml,
                wants_wbxml,
                &request_id,
            )
            .await
        }
        _ => unsupported_command_response(&req.command, &wbxml, wants_wbxml, &request_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::WWW_AUTHENTICATE;

    #[test]
    fn test_unauth_response_includes_bearer_and_basic() {
        let resp = unauth_response("test-req-1");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let www_auth_values: Vec<&str> = resp
            .headers()
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .map(|v| v.to_str().unwrap_or(""))
            .collect();

        let has_basic = www_auth_values.iter().any(|v| v.starts_with("Basic "));
        let has_bearer = www_auth_values.iter().any(|v| v.starts_with("Bearer "));

        assert!(has_basic, "WWW-Authenticate must include Basic scheme");
        assert!(
            has_bearer,
            "WWW-Authenticate must include Bearer scheme for AutoDetect compatibility"
        );
    }

    /// quick-xml emits a separate text event around every character reference,
    /// so trimming PER EVENT would delete the spaces that surround an entity.
    /// Only the finished value's boundaries may be trimmed.
    #[test]
    fn extract_first_tag_text_keeps_spaces_around_entities() {
        let xml = "<SyncKey>  abc &amp; def  </SyncKey>";
        assert_eq!(
            extract_first_tag_text(xml, b"SyncKey").as_deref(),
            Some("abc & def")
        );
        // Interior whitespace and line breaks survive; the edges are trimmed.
        let multiline = "<Body>\n  line one\n  line two\n</Body>";
        assert_eq!(
            extract_first_tag_text(multiline, b"Body").as_deref(),
            Some("line one\n  line two")
        );
    }

    /// C6: `extract_all_tag_blocks` keeps its exact (non-nesting-aware,
    /// inner-text, lossy-UTF-8) semantics after the `memchr::memmem` rewrite.
    #[test]
    fn extract_all_tag_blocks_keeps_inner_text_and_first_close() {
        // Inner text only, one entry per block, in document order.
        let xml = "<OofMessage><Enabled>1</Enabled></OofMessage>\
                   <OofMessage><Enabled>0</Enabled></OofMessage>";
        assert_eq!(
            extract_all_tag_blocks(xml, b"OofMessage"),
            vec![
                "<Enabled>1</Enabled>".to_string(),
                "<Enabled>0</Enabled>".to_string()
            ]
        );
        // NOT nesting-aware: the first `</R>` closes the block, so the nested
        // open tag is part of the returned text.
        let nested = "<R><R>x</R>y</R>";
        assert_eq!(
            extract_all_tag_blocks(nested, b"R"),
            vec!["<R>x".to_string()]
        );
        // A block with no close tag ends the scan; earlier blocks survive.
        let unclosed = "<R>a</R><R>b";
        assert_eq!(
            extract_all_tag_blocks(unclosed, b"R"),
            vec!["a".to_string()]
        );
        // Verbatim bytes, entities NOT resolved (unlike the text helpers).
        assert_eq!(
            extract_all_tag_blocks("<R>a &amp; b</R>", b"R"),
            vec!["a &amp; b".to_string()]
        );
        // Invalid UTF-8 is replaced, not dropped.
        assert_eq!(
            extract_all_tag_blocks("<R>\u{FFFD}</R>", b"R"),
            vec!["\u{FFFD}".to_string()]
        );
        assert!(extract_all_tag_blocks("<R/>", b"R").is_empty());
        assert!(extract_all_tag_blocks("", b"R").is_empty());
        // A long body with many blocks: every block is found, in order.
        let body: String = (0..200).map(|i| format!("<R>{i}</R>")).collect();
        let blocks = extract_all_tag_blocks(&body, b"R");
        assert_eq!(blocks.len(), 200);
        assert_eq!(blocks[0], "0");
        assert_eq!(blocks[199], "199");
    }

    #[test]
    fn test_unauth_response_bearer_contains_exchange_client_id() {
        let resp = unauth_response("test-req-2");

        let bearer_value = resp
            .headers()
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .find_map(|v| {
                let s = v.to_str().ok()?;
                if s.starts_with("Bearer ") {
                    Some(s.to_string())
                } else {
                    None
                }
            });

        let bearer = bearer_value.expect("Bearer WWW-Authenticate header must be present");
        assert!(
            bearer.contains(EXCHANGE_ACTIVESYNC_CLIENT_ID),
            "Bearer header must contain Exchange ActiveSync client_id, got: {}",
            bearer
        );
    }

    #[test]
    fn test_unauth_response_basic_realm() {
        let resp = unauth_response("test-req-3");

        let basic_value = resp
            .headers()
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .find_map(|v| {
                let s = v.to_str().ok()?;
                if s.starts_with("Basic ") {
                    Some(s.to_string())
                } else {
                    None
                }
            });

        let basic = basic_value.expect("Basic WWW-Authenticate header must be present");
        assert!(
            basic.contains("realm=\"Microsoft-Server-ActiveSync\""),
            "Basic header must contain correct realm, got: {}",
            basic
        );
    }

    #[test]
    fn test_unauth_response_includes_ms_server_activesync_header() {
        let resp = unauth_response("test-req-4");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let ms_header = resp
            .headers()
            .get("MS-Server-ActiveSync")
            .expect("MS-Server-ActiveSync header must be present");
        assert_eq!(ms_header, "16.1");
    }

    #[test]
    fn test_bearer_challenge_constants_are_well_known() {
        // Per MS-XOAUTH §4.1, these values must never change — they
        // are the identifiers that Exchange Server and AutoDetect expect.
        assert_eq!(
            EXCHANGE_ACTIVESYNC_CLIENT_ID,
            "00000002-0000-0ff1-ce00-000000000000"
        );
        assert_eq!(TRUSTED_ISSUERS, "00000001-0001-0000-c000-000000000000@*");
        assert_eq!(
            AUTHORIZATION_URI,
            "https://login.microsoftonline.com/common/oauth2/authorize"
        );
    }

    #[test]
    fn test_parse_basic_auth_rejects_bearer() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static(
                "Bearer eyJ0eXAiOiJKV1QiLCJhbGciOiJSUzI1NiIsIng1dCI6Ik1rcE...",
            ),
        );
        assert!(
            parse_basic_auth(&headers).is_none(),
            "parse_basic_auth must reject Bearer auth — the gateway only supports Basic"
        );
    }

    #[test]
    fn test_parse_basic_auth_accepts_basic() {
        let mut headers = HeaderMap::new();
        // Base64("user:pass") = "dXNlcjpwYXNz"
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        let result = parse_basic_auth(&headers);
        assert!(result.is_some(), "parse_basic_auth must accept Basic auth");
        let (user, _) = result.unwrap();
        assert_eq!(user, "user");
    }

    #[tokio::test]
    async fn test_options_response_includes_protocol_headers() {
        let resp = options_response("test-req-5");
        assert_eq!(resp.status(), StatusCode::OK);

        let allow = resp
            .headers()
            .get("Allow")
            .expect("Allow header must be present");
        assert!(allow.to_str().unwrap().contains("OPTIONS"));
        assert!(allow.to_str().unwrap().contains("POST"));

        let versions = resp
            .headers()
            .get("MS-ASProtocolVersions")
            .expect("MS-ASProtocolVersions must be present");
        let versions_str = versions.to_str().unwrap();
        assert!(versions_str.contains("16.1"));

        let commands = resp
            .headers()
            .get("MS-ASProtocolCommands")
            .expect("MS-ASProtocolCommands must be present");
        let commands_str = commands.to_str().unwrap();
        assert!(commands_str.contains("Sync"));
        assert!(commands_str.contains("FolderSync"));
        assert!(commands_str.contains("Provision"));
    }

    #[test]
    fn test_forwarded_https_enforced_absent_header_passes() {
        let headers = HeaderMap::new();
        assert!(
            crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
            "Missing x-forwarded-proto must pass (direct HTTP access)"
        );
    }

    #[test]
    fn test_forwarded_https_enforced_https_passes() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert!(
            crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
            "x-forwarded-proto: https must pass"
        );
    }

    #[test]
    fn test_forwarded_https_enforced_http_fails() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
        assert!(
            !crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
            "x-forwarded-proto: http must fail"
        );
    }

    #[test]
    fn test_forwarded_https_cf_visitor_https_passes() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "cf-visitor",
            HeaderValue::from_static(r#"{"scheme":"https"}"#),
        );
        assert!(
            crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
            "cf-visitor https must pass"
        );
    }

    #[test]
    fn test_forwarded_https_cf_visitor_http_fails() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "cf-visitor",
            HeaderValue::from_static(r#"{"scheme":"http"}"#),
        );
        assert!(
            !crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
            "cf-visitor http must fail"
        );
    }

    #[test]
    fn test_forwarded_https_cf_visitor_malformed_fails() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-visitor", HeaderValue::from_static("not-json"));
        assert!(
            !crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
            "malformed cf-visitor must fail"
        );
    }

    #[test]
    fn test_forwarded_https_x_forwarded_proto_whitespace_passes() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-proto",
            HeaderValue::from_str("  https  ").expect("valid header"),
        );
        assert!(
            crate::util::forwarded_https_enforced_with(&headers, true, "X-Forwarded-Proto"),
            "x-forwarded-proto with surrounding whitespace must pass"
        );
    }

    #[test]
    fn test_scoped_collection_id_is_deterministic() {
        let a = scoped_collection_id("1", "device-abc");
        let b = scoped_collection_id("1", "device-abc");
        assert_eq!(a, b, "Same inputs must produce same scoped collection ID");

        let c = scoped_collection_id("1", "device-xyz");
        assert_ne!(
            a, c,
            "Different device IDs must produce different scoped IDs"
        );
    }

    #[test]
    fn test_active_user_emails_plain_username() {
        let emails = active_user_emails("alice", "mail.example.com");
        assert_eq!(emails, vec!["alice@mail.example.com"]);
    }

    #[test]
    fn test_active_user_emails_email_username() {
        // Always uses mail_domain, not the username\'s domain
        let emails = active_user_emails("bob@example.org", "mail.example.com");
        assert_eq!(emails, vec!["bob@mail.example.com"]);
    }

    #[test]
    fn test_active_user_emails_trailing_at() {
        let emails = active_user_emails("carol@", "mail.example.com");
        assert_eq!(emails, vec!["carol@mail.example.com"]);
    }

    #[test]
    fn test_active_user_emails_non_canonical_domain() {
        // Key use-case: user authenticated with wrong domain
        let emails = active_user_emails("contact@exchange.com", "example.com");
        assert_eq!(emails, vec!["contact@example.com"]);
    }

    #[test]
    fn test_parse_sync_collections_multi() {
        // Simulate Android multi-collection Sync: one Calendar, one Email
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:">
  <Collections>
    <Collection>
      <SyncKey>0</SyncKey>
      <CollectionId>1</CollectionId>
      <Class>Calendar</Class>
      <GetChanges>1</GetChanges>
      <WindowSize>25</WindowSize>
      <FilterType>5</FilterType>
    </Collection>
    <Collection>
      <SyncKey>0</SyncKey>
      <CollectionId>2</CollectionId>
      <Class>Email</Class>
      <GetChanges>1</GetChanges>
      <WindowSize>50</WindowSize>
    </Collection>
  </Collections>
</Sync>"#;

        let collections = parse_sync_collections(xml);
        assert_eq!(collections.len(), 2, "Should parse 2 collections");

        assert_eq!(collections[0].class.as_deref(), Some("Calendar"));
        assert_eq!(collections[0].collection_id.as_deref(), Some("1"));
        assert_eq!(collections[0].sync_key.as_deref(), Some("0"));
        assert_eq!(collections[0].window_size, Some(25));
        assert_eq!(collections[0].filter_type, Some(5));
        assert!(collections[0].get_changes);
        // Verify raw XML captured — must only contain Calendar collection content
        assert!(
            collections[0].xml.contains("<Class>Calendar</Class>"),
            "Calendar collection xml should contain Calendar class"
        );
        assert!(
            !collections[0].xml.contains("<Class>Email</Class>"),
            "Calendar collection xml should NOT contain Email class (cross-collection leakage)"
        );

        assert_eq!(collections[1].class.as_deref(), Some("Email"));
        assert_eq!(collections[1].collection_id.as_deref(), Some("2"));
        assert_eq!(collections[1].sync_key.as_deref(), Some("0"));
        assert_eq!(collections[1].window_size, Some(50));
        assert!(collections[1].get_changes);
        // Verify raw XML captured — must only contain Email collection content
        assert!(
            collections[1].xml.contains("<Class>Email</Class>"),
            "Email collection xml should contain Email class"
        );
        assert!(
            !collections[1].xml.contains("<Class>Calendar</Class>"),
            "Email collection xml should NOT contain Calendar class (cross-collection leakage)"
        );
    }

    #[test]
    fn test_parse_sync_collections_single() {
        // Single-collection Sync (older clients)
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Sync xmlns="AirSync:">
  <Collections>
    <Collection>
      <SyncKey>abc123</SyncKey>
      <CollectionId>1</CollectionId>
      <Class>Calendar</Class>
    </Collection>
  </Collections>
</Sync>"#;

        let collections = parse_sync_collections(xml);
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].class.as_deref(), Some("Calendar"));
        assert_eq!(collections[0].sync_key.as_deref(), Some("abc123"));
        // GetChanges defaults to true when absent per MS-ASCMD §2.2.3.72
        assert!(
            collections[0].get_changes,
            "GetChanges should default to true when absent"
        );
        // Verify raw XML captured
        assert!(
            collections[0].xml.contains("<SyncKey>abc123</SyncKey>"),
            "Single collection xml should contain its SyncKey"
        );
    }

    #[test]
    fn test_parse_sync_collections_get_changes_default() {
        // When <GetChanges> is absent, it defaults to true per MS-ASCMD §2.2.3.72
        let xml = r#"<Collection><SyncKey>0</SyncKey><CollectionId>1</CollectionId></Collection>"#;
        let collections = parse_sync_collections(xml);
        assert_eq!(collections.len(), 1);
        assert!(
            collections[0].get_changes,
            "GetChanges must default to true"
        );

        // Explicit <GetChanges>0</GetChanges> should set it to false
        let xml_zero = r#"<Collection><SyncKey>0</SyncKey><CollectionId>1</CollectionId><GetChanges>0</GetChanges></Collection>"#;
        let colls = parse_sync_collections(xml_zero);
        assert!(!colls[0].get_changes, "GetChanges=0 must be false");
    }

    #[test]
    fn test_parse_sync_collections_preserves_entity_split_collection_id() {
        // A Type 13 folder named `R&D` has a CalDAV href containing `&`;
        // FolderSync escapes it as `&amp;` on the wire, so quick-xml delivers
        // the value as Text + GeneralRef + Text. The parser must rebuild the
        // COMPLETE decoded id — assigning per event kept only the last segment
        // and the follow-up Sync missed the stored collection (Status 4).
        let server_id = "/cal/user/R&D/";
        let wire = xml_escape(server_id);
        assert!(
            wire.contains("&amp;"),
            "fixture must exercise an entity: {wire}"
        );
        let xml = format!(
            "<Collection><SyncKey>0</SyncKey><CollectionId>{wire}</CollectionId><Class>Calendar</Class></Collection>"
        );
        let collections = parse_sync_collections(&xml);
        assert_eq!(collections.len(), 1);
        assert_eq!(
            collections[0].collection_id.as_deref(),
            Some(server_id),
            "the entity-split id must be reassembled exactly"
        );
        assert_eq!(collections[0].class.as_deref(), Some("Calendar"));
        assert_eq!(collections[0].sync_key.as_deref(), Some("0"));
    }

    #[test]
    fn test_extract_inner_collection() {
        let resp_xml = r#"<?xml version="1.0" encoding="utf-8"?><Sync xmlns="AirSync:"><Collections><Collection><Class>Calendar</Class><SyncKey>new</SyncKey><CollectionId>1</CollectionId><Status>1</Status></Collection></Collections></Sync>"#;
        let inner = extract_inner_collection(resp_xml);
        assert!(inner.contains("<Class>Calendar</Class>"));
        assert!(inner.contains("<SyncKey>new</SyncKey>"));
        assert!(inner.starts_with("<Collection"));
        assert!(inner.ends_with("</Collection>"));
        assert!(
            !inner.contains("<Sync xmlns"),
            "Should not contain outer Sync wrapper"
        );
    }

    #[test]
    fn test_eas_email_collection_id_mapping() {
        use crate::email::eas_collection_id_to_mailbox_role;

        assert_eq!(eas_collection_id_to_mailbox_role("2"), Some("inbox"));
        assert_eq!(eas_collection_id_to_mailbox_role("3"), Some("drafts"));
        assert_eq!(eas_collection_id_to_mailbox_role("4"), Some("trash"));
        assert_eq!(eas_collection_id_to_mailbox_role("5"), Some("sent"));
        assert_eq!(eas_collection_id_to_mailbox_role("6"), None);
        assert_eq!(eas_collection_id_to_mailbox_role("12"), Some("junk"));
        assert_eq!(eas_collection_id_to_mailbox_role("1"), None);
        assert_eq!(eas_collection_id_to_mailbox_role("99"), None);
    }

    #[test]
    fn test_classification_logic_with_class_and_id() {
        use crate::email::is_eas_email_collection_id;

        let test_cases = [
            (Some("Email"), "2", true, false),
            (Some("Email"), "5", true, false),
            (Some("Mail"), "5", true, false),
            (Some("Mail"), "2", true, false),
            (None, "3", true, false),
            (None, "4", true, false),
            (None, "12", true, false),
            (Some("Unknown"), "3", true, false),
            (Some("Calendar"), "1", false, true),
            (None, "1", false, true),
            (Some("Contacts"), "9", false, false),
            (Some("Tasks"), "7", false, false),
        ];

        for (class, collection_id, expect_email, expect_calendar) in test_cases {
            let is_email = match class {
                Some(c) if c.eq_ignore_ascii_case("Email") => true,
                _ => is_eas_email_collection_id(collection_id),
            };
            let is_calendar = match class {
                Some(c) if c.eq_ignore_ascii_case("Calendar") => true,
                _ => collection_id == "1",
            };
            assert_eq!(
                is_email, expect_email,
                "Class={:?}, CollectionId={}",
                class, collection_id
            );
            assert_eq!(
                is_calendar, expect_calendar,
                "Class={:?}, CollectionId={}",
                class, collection_id
            );
        }
    }

    #[test]
    fn test_ping_folder_kind_classification() {
        use super::ping_folder_kind;

        let cases = [
            ("1", "Calendar", Some(PingFolderKind::Calendar)),
            ("2", "Email", Some(PingFolderKind::Email)),
            ("3", "Email", Some(PingFolderKind::Email)),
            ("5", "Email", Some(PingFolderKind::Email)),
            ("6", "Email", Some(PingFolderKind::Email)),
            ("12", "Email", Some(PingFolderKind::Email)),
            ("8", "Contacts", Some(PingFolderKind::Contacts)),
            ("7", "Tasks", Some(PingFolderKind::Tasks)),
            ("10", "Notes", Some(PingFolderKind::Notes)),
            // Unknown id falls back to the class name.
            ("99", "Tasks", Some(PingFolderKind::Tasks)),
            ("99", "notes", Some(PingFolderKind::Notes)),
            // Fully unknown id + class yields None (Status 7).
            ("99", "CalendarX", None),
            ("99", "Bogus", None),
        ];

        for (id, class, expected) in cases {
            let folder = PingFolder {
                id: id.to_string(),
                class_name: class.to_string(),
            };
            assert_eq!(
                ping_folder_kind(&folder),
                expected,
                "id={} class={}",
                id,
                class
            );
        }
    }

    #[tokio::test]
    async fn test_ping_email_folder_wakes_on_push_event() {
        let state = test_ping_state().await;
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Ping xmlns="Ping:"><HeartbeatInterval>120</HeartbeatInterval>
<Folders><Folder><Id>4</Id><Class>Email</Class></Folder></Folders></Ping>"#;
        let wbxml = Wbxml::new();
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("push-test-device".to_string()),
            ..Default::default()
        };

        let mgr = state.subscription_manager.clone();
        let publisher = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            mgr.publish(crate::notifications::NotificationEvent::NewMail {
                owner: "user@example.com".to_string(),
                folder_id: "mb-inbox".to_string(),
                item_id: "email-1".to_string(),
                change_key: "s-1".to_string(),
            });
        });

        let password = SecretString::from("pw");
        let resp = handle_ping(
            &state,
            &PingInvocation {
                owner: "user@example.com",
                password: &password,
                req: &req,
                xml,
                request_id: "req-push-wake",
            },
            &wbxml,
            false,
        )
        .await;
        publisher.abort();

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("response body");
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("<Status>2</Status>"),
            "push event must wake Ping with Status 2, got: {text}"
        );
        assert!(
            text.contains("<Folder>4</Folder>"),
            "changed folder must be listed, got: {text}"
        );
        assert_eq!(
            state.push_registry.monitor_count(),
            0,
            "Ping exit must release its push-monitor sink"
        );
    }

    /// Test AppState identically shaped to the live-push test above: JMAP
    /// pointed at unroutable loopback so monitors idle and probes fail fast.
    /// Fresh per test so push-registry counts and storage are exact.
    async fn test_ping_state() -> Arc<AppState> {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }

    fn ping_xml(heartbeat: u64, folders: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Ping xmlns="Ping:"><HeartbeatInterval>{heartbeat}</HeartbeatInterval>
<Folders>{folders}</Folders></Ping>"#
        )
    }

    async fn response_text(resp: Response) -> String {
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("response body");
        String::from_utf8_lossy(&body).into_owned()
    }

    #[test]
    fn test_effective_ping_heartbeat_clamping() {
        use crate::config::DEFAULT_CLOUDFLARE_PING_CAP_SECS;

        // A configured cap applies to every Ping, Cloudflare or not.
        assert_eq!(effective_ping_heartbeat(3540, Some(80), false), 80);
        assert_eq!(effective_ping_heartbeat(3540, Some(80), true), 80);
        assert_eq!(effective_ping_heartbeat(60, Some(80), false), 60);
        // Without a configured cap, only Cloudflare-proxied requests clamp.
        assert_eq!(
            effective_ping_heartbeat(3540, None, true),
            DEFAULT_CLOUDFLARE_PING_CAP_SECS
        );
        assert_eq!(effective_ping_heartbeat(3540, None, false), 3540);
        assert_eq!(effective_ping_heartbeat(60, None, true), 60);
        assert_eq!(
            DEFAULT_CLOUDFLARE_PING_CAP_SECS, 80,
            "cap must stay below Cloudflare's 125s Proxy Read Timeout"
        );
    }

    #[test]
    fn test_parse_request_detects_cloudflare_via_cf_ray() {
        let xml = ping_xml(300, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);
        let query = HashMap::new();

        let mut headers = HeaderMap::new();
        let req = parse_request(&query, &xml, &headers);
        assert!(
            !req.via_cloudflare,
            "direct request must not be flagged as Cloudflare-proxied"
        );

        headers.insert("CF-RAY", HeaderValue::from_static("8f3b2a1c0d9e4f56-FRA"));
        let req = parse_request(&query, &xml, &headers);
        assert!(
            req.via_cloudflare,
            "CF-RAY header must flag the request as Cloudflare-proxied"
        );
    }

    #[tokio::test]
    async fn test_policy_key_accepted_gate_matrix() {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let storage = Arc::new(storage);

        // Enforcement OFF (default): every command is accepted regardless of key.
        let permissive = Arc::new(AppState::new(
            crate::config::Config {
                jmap_base: "http://127.0.0.1:1".to_string(),
                email_enabled: true,
                mail_domain: "example.com".to_string(),
                hmac_secret: SecretString::from("a".repeat(32)),
                eas_require_policy_key: false,
                ..Default::default()
            },
            storage.clone(),
        ));
        assert!(
            policy_key_accepted(&permissive, "u@example.com", "d", "Sync", None).await,
            "enforcement off must accept an absent key"
        );

        // Enforcement ON.
        let strict = Arc::new(AppState::new(
            crate::config::Config {
                jmap_base: "http://127.0.0.1:1".to_string(),
                email_enabled: true,
                mail_domain: "example.com".to_string(),
                hmac_secret: SecretString::from("a".repeat(32)),
                eas_require_policy_key: true,
                ..Default::default()
            },
            storage.clone(),
        ));
        // Bootstrap commands are always allowed so a client can re-provision.
        assert!(policy_key_accepted(&strict, "u@example.com", "d", "Provision", None).await);
        assert!(policy_key_accepted(&strict, "u@example.com", "d", "OPTIONS", None).await);
        // No stored key yet -> a non-bootstrap command is refused.
        assert!(!policy_key_accepted(&strict, "u@example.com", "d", "Sync", Some("0")).await);

        storage
            .set_provision_policy("u@example.com", "d", "abc123", "acknowledged")
            .await
            .expect("store policy");
        assert!(policy_key_accepted(&strict, "u@example.com", "d", "Sync", Some("abc123")).await);
        assert!(!policy_key_accepted(&strict, "u@example.com", "d", "Sync", Some("wrong")).await);
        // A missing key defaults to "0", which does not match.
        assert!(!policy_key_accepted(&strict, "u@example.com", "d", "Sync", None).await);
    }

    #[tokio::test]
    async fn test_ping_honors_configured_heartbeat_cap() {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            max_ping_heartbeat_secs: Some(2),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(cfg, Arc::new(storage)));

        let xml = ping_xml(600, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);
        let wbxml = Wbxml::new();
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("cap-device".to_string()),
            // The configured cap applies regardless of Cloudflare detection.
            via_cloudflare: false,
            ..Default::default()
        };
        let password = SecretString::from("pw");

        let started = Instant::now();
        let resp = timeout(
            StdDuration::from_secs(10),
            handle_ping(
                &state,
                &PingInvocation {
                    owner: "cap-user@example.com",
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-ping-cap",
                },
                &wbxml,
                false,
            ),
        )
        .await
        .expect("Ping must not wait the full 600s heartbeat");
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>1</Status>"),
            "capped Ping must end with Status 1, got: {text}"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= StdDuration::from_secs(2),
            "Ping returned before the configured cap elapsed ({elapsed:?})"
        );
        assert!(
            elapsed < StdDuration::from_secs(10),
            "Ping must stop at the 2s cap, not the 600s heartbeat ({elapsed:?})"
        );
    }

    /// A Ping holding a Tasks folder with an unreachable CalDAV backend must
    /// probe once, disable, and still serve journal-based detection: the Ping
    /// ends at the heartbeat cap with Status 1, and a client-side journal
    /// change (seeded task) fires Status 2 for the Tasks folder.
    #[tokio::test]
    async fn test_ping_tasks_folder_survives_backend_outage_and_fires_on_local_change() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            caldav_base: "http://127.0.0.1:1".to_string(),
            email_enabled: false,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            max_ping_heartbeat_secs: Some(2),
            ..Default::default()
        };
        let state = Arc::new(crate::models::AppState::new(cfg, Arc::new(storage)));

        let password = SecretString::from("pw");
        let wbxml = Wbxml::new();

        // Phase 1: no journal activity at all — the ping must end cleanly at
        // the cap (probe failed -> disabled -> journal detection runs alone).
        let xml = ping_xml(600, r#"<Folder><Id>7</Id><Class>Tasks</Class></Folder>"#);
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("probe-device".to_string()),
            via_cloudflare: false,
            ..Default::default()
        };
        let started = Instant::now();
        let resp = timeout(
            StdDuration::from_secs(10),
            handle_ping(
                &state,
                &PingInvocation {
                    owner: "probe-user@example.com",
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-ping-probe-1",
                },
                &wbxml,
                false,
            ),
        )
        .await
        .expect("Ping must not hang on an unreachable backend");
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>1</Status>"),
            "outage Ping must end with Status 1, got: {text}"
        );
        assert!(
            started.elapsed() < StdDuration::from_secs(10),
            "Ping must stop at the cap, not wait the 600s heartbeat"
        );

        // Phase 2: journal detection must survive the probe failure. Complete
        // one Tasks Sync for this device (persists the journal watermark past
        // the seed), journal a NEW task, then ping: the first pass must fire
        // Status 2 naming the Tasks folder — the probe disable must have
        // silenced only the backend poll, not the journal check.
        let owner = "probe-user@example.com";
        let device = "probe-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        state
            .storage
            .upsert_task(
                owner,
                "seed-1",
                &crate::storage::TaskFields {
                    subject: Some("Probe seed"),
                    ..Default::default()
                },
            )
            .await
            .expect("seed task");
        let coll = tasks_collection("0", Some(50));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: owner,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(
            xml.contains("<Status>1</Status>"),
            "seed sync must succeed: {xml}"
        );
        // A journal change the ping must see on its first pass.
        state
            .storage
            .upsert_task(
                owner,
                "seed-2",
                &crate::storage::TaskFields {
                    subject: Some("Probe seed 2"),
                    ..Default::default()
                },
            )
            .await
            .expect("second seed task");

        let xml = ping_xml(600, r#"<Folder><Id>7</Id><Class>Tasks</Class></Folder>"#);
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("probe-device".to_string()),
            via_cloudflare: false,
            ..Default::default()
        };
        let resp = timeout(
            StdDuration::from_secs(15),
            handle_ping(
                &state,
                &PingInvocation {
                    owner,
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-ping-probe-2",
                },
                &wbxml,
                false,
            ),
        )
        .await
        .expect("Ping must not hang on an unreachable backend");
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>2</Status>"),
            "journal change must fire Status 2 despite backend outage, got: {text}"
        );
        assert!(
            text.contains("<Folder>7</Folder>"),
            "the Tasks folder must be named, got: {text}"
        );
    }

    #[tokio::test]
    async fn test_ping_cache_entry_expires_after_ttl() {
        let owner = "ttl-user@example.com";
        let key = format!("{}:ttl-device", owner);
        ping_cache_store(
            owner,
            key.clone(),
            PingCacheEntry {
                heartbeat: 300,
                folders: vec![PingFolder {
                    id: "4".to_string(),
                    class_name: "Email".to_string(),
                }],
                last_seen: Instant::now(),
            },
        )
        .await;
        assert!(
            ping_cache_lookup(&key).await.is_some(),
            "fresh entry must be visible"
        );

        // Age the entry beyond the TTL and confirm it vanishes rather than
        // steering a future bare Ping with stale folders/heartbeat.
        {
            let mut cache = PING_CACHE.lock().await;
            if let Some(entry) = cache.get_mut(&key) {
                entry.last_seen = Instant::now()
                    .checked_sub(PING_CACHE_TTL + StdDuration::from_secs(5))
                    .expect("TTL fits within Instant history");
            }
        }
        assert!(
            ping_cache_lookup(&key).await.is_none(),
            "stale entry must be expired"
        );
        let cache = PING_CACHE.lock().await;
        assert!(
            cache.peek(&key).is_none(),
            "expired entry must be evicted, not just hidden"
        );
    }

    #[tokio::test]
    async fn test_ping_cache_caps_devices_per_owner() {
        let owner = "cap-owner@example.com";
        let total = MAX_PING_DEVICES_PER_OWNER + 3;
        for i in 0..total {
            ping_cache_store(
                owner,
                format!("{}:device-{}", owner, i),
                PingCacheEntry {
                    heartbeat: 300,
                    folders: Vec::new(),
                    last_seen: Instant::now(),
                },
            )
            .await;
            // Distinct last_seen so eviction order is deterministic.
            tokio::task::yield_now().await;
        }
        let cache = PING_CACHE.lock().await;
        let prefix = format!("{}:", owner);
        let kept = cache.iter().filter(|(k, _)| k.starts_with(&prefix)).count();
        assert_eq!(
            kept, MAX_PING_DEVICES_PER_OWNER,
            "re-provision churn must not exceed the per-owner device cap"
        );
        // Newest entries survive; the oldest is evicted.
        assert!(
            cache
                .peek(&format!("{}:device-{}", owner, total - 1))
                .is_some()
        );
        assert!(cache.peek(&format!("{}:device-{}", owner, 0)).is_none());
    }

    #[tokio::test]
    async fn test_ping_cache_key_truncates_long_device_id() {
        let long_id = "x".repeat(500);
        assert_eq!(ping_device_key_part(&long_id).len(), MAX_PING_DEVICE_ID_LEN);
    }

    #[tokio::test]
    async fn test_ping_superseded_by_newer_ping_same_device() {
        let state = test_ping_state().await;
        let owner = "supersede-user@example.com";
        let password = SecretString::from("pw");
        let wbxml = Wbxml::new();
        let xml = ping_xml(300, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);

        let req_old = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("supersede-device".to_string()),
            ..Default::default()
        };
        let state_old = state.clone();
        let wbxml_old = Wbxml::new();
        let xml_old = xml.clone();
        let pw_old = SecretString::from("pw");
        let old_ping = tokio::spawn(async move {
            handle_ping(
                &state_old,
                &PingInvocation {
                    owner,
                    password: &pw_old,
                    req: &req_old,
                    xml: &xml_old,
                    request_id: "req-ping-old",
                },
                &wbxml_old,
                false,
            )
            .await
        });

        // Let the old Ping fully register before the newer one arrives.
        tokio::time::sleep(StdDuration::from_millis(150)).await;
        assert!(
            PING_IN_FLIGHT.contains_key("supersede-user@example.com:supersede-device"),
            "old Ping must be in flight"
        );

        let req_new = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("supersede-device".to_string()),
            ..Default::default()
        };
        let state_new = state.clone();
        let new_ping = tokio::spawn(async move {
            handle_ping(
                &state_new,
                &PingInvocation {
                    owner,
                    password: &password,
                    req: &req_new,
                    xml: &xml,
                    request_id: "req-ping-new",
                },
                &wbxml,
                false,
            )
            .await
        });

        let old_text = response_text(
            timeout(StdDuration::from_secs(10), old_ping)
                .await
                .expect("superseded Ping must answer promptly")
                .expect("spawned Ping must not panic"),
        )
        .await;
        assert!(
            old_text.contains("<Status>1</Status>"),
            "superseded Ping must answer Status 1, got: {old_text}"
        );
        assert!(
            !old_text.contains("<Status>2</Status>"),
            "superseded Ping must not report changes, got: {old_text}"
        );
        assert!(
            PING_IN_FLIGHT.contains_key("supersede-user@example.com:supersede-device"),
            "the newer Ping's entry survives the old Ping's cleanup"
        );

        // The surviving Ping is still live: wake it with a push event and
        // confirm it answers Status 2 and cleans up the in-flight map.
        state
            .subscription_manager
            .publish(crate::notifications::NotificationEvent::NewMail {
                owner: owner.to_string(),
                folder_id: "mb-inbox".to_string(),
                item_id: "email-9".to_string(),
                change_key: "s-1".to_string(),
            });
        let new_text = response_text(
            timeout(StdDuration::from_secs(10), new_ping)
                .await
                .expect("surviving Ping must answer on change")
                .expect("spawned Ping must not panic"),
        )
        .await;
        assert!(
            new_text.contains("<Status>2</Status>"),
            "surviving Ping must wake on change, got: {new_text}"
        );
        assert!(
            !PING_IN_FLIGHT.contains_key("supersede-user@example.com:supersede-device"),
            "supersede test device entry must be removed after both Pings end"
        );
        assert_eq!(state.push_registry.monitor_count(), 0);
    }

    #[tokio::test]
    async fn test_ping_multiple_devices_share_monitor_and_both_wake() {
        let state = test_ping_state().await;
        let owner = "multi-device@example.com";
        let xml = ping_xml(300, r#"<Folder><Id>2</Id><Class>Email</Class></Folder>"#);

        let mut handles = Vec::new();
        for (device, req_id) in [("android-phone", "r1"), ("tablet", "r2")] {
            let st = state.clone();
            let xml = xml.clone();
            let handle = tokio::spawn(async move {
                let req = EasRequest {
                    command: "Ping".to_string(),
                    device_id: Some(device.to_string()),
                    ..Default::default()
                };
                let pw = SecretString::from("pw");
                let wbxml = Wbxml::new();
                handle_ping(
                    &st,
                    &PingInvocation {
                        owner,
                        password: &pw,
                        req: &req,
                        xml: &xml,
                        request_id: req_id,
                    },
                    &wbxml,
                    false,
                )
                .await
            });
            handles.push(handle);
        }

        tokio::time::sleep(StdDuration::from_millis(150)).await;
        assert_eq!(
            state.push_registry.monitor_count(),
            1,
            "two devices of one mailbox share a single push monitor"
        );
        assert!(
            PING_IN_FLIGHT.contains_key("multi-device@example.com:android-phone")
                && PING_IN_FLIGHT.contains_key("multi-device@example.com:tablet"),
            "each device has its own Ping"
        );

        state
            .subscription_manager
            .publish(crate::notifications::NotificationEvent::NewMail {
                owner: owner.to_string(),
                folder_id: "mb-inbox".to_string(),
                item_id: "email-7".to_string(),
                change_key: "s-2".to_string(),
            });

        for h in handles {
            let text = response_text(
                timeout(StdDuration::from_secs(10), h)
                    .await
                    .expect("both device Pings must wake")
                    .expect("spawned Ping must not panic"),
            )
            .await;
            assert!(
                text.contains("<Status>2</Status>"),
                "each device wakes on the shared monitor's event, got: {text}"
            );
        }
        assert_eq!(
            state.push_registry.monitor_count(),
            0,
            "monitor torn down once the last device's Ping ends"
        );
        assert!(
            !PING_IN_FLIGHT.contains_key("multi-device@example.com:android-phone")
                && !PING_IN_FLIGHT.contains_key("multi-device@example.com:tablet")
        );
    }

    #[tokio::test]
    async fn test_ping_journal_history_does_not_storm_email_folder() {
        let state = test_ping_state().await;
        let owner = "storm-user@example.com";

        // Simulate journal history (e.g. surviving a container restart):
        // calendar upserts + a deletion, plus an email folder whose sync
        // state is a JMAP token — never a `seq:` watermark.
        state
            .storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        state
            .storage
            .add_delete_tombstone(owner, "cal-2")
            .await
            .expect("journal delete");
        state
            .storage
            .set_sync_key(owner, "4::storm-device", "synckey", Some("s-42"))
            .await
            .expect("store JMAP state token");

        let password = SecretString::from("pw");
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("storm-device".to_string()),
            ..Default::default()
        };
        let xml = ping_xml(60, r#"<Folder><Id>4</Id><Class>Email</Class></Folder>"#);
        let wbxml = Wbxml::new();

        // Before the fix, this returned Status 2 immediately (and forever):
        // since=0 matched every journaled row. It must now stay asleep.
        let result = timeout(
            StdDuration::from_millis(600),
            handle_ping(
                &state,
                &PingInvocation {
                    owner,
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-storm",
                },
                &wbxml,
                false,
            ),
        )
        .await;
        assert!(
            result.is_err(),
            "email Ping must not answer Status 2 from unrelated journal history"
        );
        assert_eq!(state.push_registry.monitor_count(), 0);
        assert!(!PING_IN_FLIGHT.contains_key("storm-user@example.com:storm-device"));
    }

    #[tokio::test]
    async fn test_ping_unsynced_calendar_folder_uses_baseline_not_zero() {
        let state = test_ping_state().await;
        let owner = "baseline-user@example.com";

        // Journal history predating this device's first calendar sync.
        state
            .storage
            .upsert_item_map(owner, "http://cal/a", "calendar/", "cal-a", "uid-a", "ea")
            .await
            .expect("journal upsert");
        state
            .storage
            .upsert_item_map(owner, "http://cal/b", "calendar/", "cal-b", "uid-b", "eb")
            .await
            .expect("journal upsert");

        let password = SecretString::from("pw");
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("baseline-device".to_string()),
            ..Default::default()
        };
        let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);
        let wbxml = Wbxml::new();

        let ping = tokio::spawn(async move {
            handle_ping(
                &state,
                &PingInvocation {
                    owner,
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-baseline",
                },
                &wbxml,
                false,
            )
            .await
        });

        // Pre-Ping history must not fire; the Ping sleeps at its baseline.
        tokio::time::sleep(StdDuration::from_millis(300)).await;
        assert!(
            !ping.is_finished(),
            "pre-existing journal history must not wake the new-device Ping"
        );
        ping.abort();
        let _ = ping.await; // join so the guard's Drop runs before we assert
        assert!(!PING_IN_FLIGHT.contains_key("baseline-user@example.com:baseline-device"));
    }

    #[tokio::test]
    async fn test_ping_uses_journal_seq_column_when_token_is_provider_state() {
        let state = test_ping_state().await;
        let owner = "colwm-user@example.com";

        // History the client already consumed; the (JMAP calendar path) token
        // is a provider state, with the journal watermark in the column.
        state
            .storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        let head = state
            .storage
            .get_latest_change_seq()
            .await
            .expect("journal head");
        state
            .storage
            .set_sync_key(
                owner,
                "1::colwm-device",
                "synckey",
                Some("Some(query-state)"),
            )
            .await
            .expect("store provider token");
        state
            .storage
            .set_journal_watermark(owner, "1::colwm-device", head)
            .await
            .expect("store watermark");

        let password = SecretString::from("pw");
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("colwm-device".to_string()),
            ..Default::default()
        };
        let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);

        let st = state.clone();
        let ping = tokio::spawn(async move {
            let wbxml = Wbxml::new();
            handle_ping(
                &st,
                &PingInvocation {
                    owner,
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-colwm",
                },
                &wbxml,
                false,
            )
            .await
        });

        tokio::time::sleep(StdDuration::from_millis(300)).await;
        assert!(
            !ping.is_finished(),
            "consumed history below the column watermark must not wake the Ping"
        );

        // A change past the watermark is still detected on the next tick.
        state
            .storage
            .upsert_item_map(owner, "http://cal/2", "calendar/", "cal-2", "uid-2", "e2")
            .await
            .expect("journal upsert");
        let resp = timeout(StdDuration::from_secs(20), ping)
            .await
            .expect("change past the column watermark must wake the Ping")
            .expect("spawned Ping must not panic");
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>2</Status>") && text.contains("<Folder>1</Folder>"),
            "change past the column watermark must report the folder, got: {text}"
        );
    }

    #[tokio::test]
    async fn test_get_item_estimate_counts_only_after_journal_watermark() {
        let state = test_ping_state().await;
        let owner = "estimate-user@example.com";

        // Two consumed rows, then one new row after the sync.
        state
            .storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        state
            .storage
            .upsert_item_map(owner, "http://cal/2", "calendar/", "cal-2", "uid-2", "e2")
            .await
            .expect("journal upsert");
        let head = state
            .storage
            .get_latest_change_seq()
            .await
            .expect("journal head");
        state
            .storage
            .set_sync_key(
                owner,
                "1::est-device",
                "keystored",
                Some("non-seq-query-state"),
            )
            .await
            .expect("store provider token");
        state
            .storage
            .set_journal_watermark(owner, "1::est-device", head)
            .await
            .expect("store watermark");
        state
            .storage
            .upsert_item_map(owner, "http://cal/3", "calendar/", "cal-3", "uid-3", "e3")
            .await
            .expect("journal upsert");

        let req = EasRequest {
            command: "GetItemEstimate".to_string(),
            sync_key: Some("keystored".to_string()),
            collection_id: Some("1".to_string()),
            device_id: Some("est-device".to_string()),
            ..Default::default()
        };
        let resp =
            handle_get_item_estimate(&state, owner, &req, &Wbxml::new(), false, "req-estimate")
                .await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Estimate>1</Estimate>"),
            "estimate must count only rows after the column watermark, got: {text}"
        );
    }

    #[tokio::test]
    async fn test_ping_seq_watermark_change_wakes_calendar_folder() {
        let state = test_ping_state().await;
        let owner = "delta-user@example.com";

        // Device already delta-synced the calendar up to the current head…
        state
            .storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        let head = state
            .storage
            .get_latest_change_seq()
            .await
            .expect("journal head");
        state
            .storage
            .set_sync_key(
                owner,
                "1::delta-device",
                "synckey",
                Some(&format!("seq:{head}")),
            )
            .await
            .expect("store seq watermark");

        let password = SecretString::from("pw");
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("delta-device".to_string()),
            ..Default::default()
        };
        let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);

        let st = state.clone();
        let ping = tokio::spawn(async move {
            let wbxml = Wbxml::new();
            handle_ping(
                &st,
                &PingInvocation {
                    owner,
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-delta",
                },
                &wbxml,
                false,
            )
            .await
        });

        tokio::time::sleep(StdDuration::from_millis(300)).await;
        assert!(
            !ping.is_finished(),
            "no changes yet — Ping must stay asleep"
        );

        // …then a change lands past the watermark: Tick wake within 15s.
        state
            .storage
            .upsert_item_map(owner, "http://cal/2", "calendar/", "cal-2", "uid-2", "e2")
            .await
            .expect("journal upsert");

        let resp = timeout(StdDuration::from_secs(20), ping)
            .await
            .expect("calendar change past the watermark must wake the Ping")
            .expect("spawned Ping must not panic");
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>2</Status>") && text.contains("<Folder>1</Folder>"),
            "calendar change past the watermark must report the calendar folder, got: {text}"
        );
        assert!(!PING_IN_FLIGHT.contains_key("delta-user@example.com:delta-device"));
    }

    /// §16: a Ping holding a folder whose watermark is below the pruned journal
    /// floor must wake immediately (Status 2) so the client's follow-up Sync
    /// can force the full resync. Without this delivery half a long-offline
    /// device would sleep through its own re-prime.
    #[tokio::test]
    async fn test_ping_stale_watermark_wakes_folder_immediately() {
        let state = test_ping_state().await;
        let owner = "stale-ping@example.com";

        // Journal history + a device whose watermark the floor scan cannot read
        // (a provider-state token, as a calendar collection's JMAP
        // `query_state` is) sitting below a floor produced by another device's
        // higher, readable watermark.
        state
            .storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        state
            .storage
            .set_sync_key(owner, "1::stale-device", "k", Some("opaque-provider-state"))
            .await
            .expect("stale watermark");
        state
            .storage
            .set_sync_key(owner, "1::other", "k2", Some("seq:50"))
            .await
            .expect("higher watermark");
        assert!(state.storage.prune_change_journal(owner).await.unwrap() > 0);
        assert!(
            state
                .storage
                .journal_window_stale(owner, 0)
                .await
                .expect("stale check"),
            "precondition: the device watermark is below the floor"
        );

        let password = SecretString::from("pw");
        let req = EasRequest {
            command: "Ping".to_string(),
            device_id: Some("stale-device".to_string()),
            ..Default::default()
        };
        let xml = ping_xml(60, r#"<Folder><Id>1</Id><Class>Calendar</Class></Folder>"#);
        let resp = timeout(
            StdDuration::from_secs(5),
            handle_ping(
                &state,
                &PingInvocation {
                    owner,
                    password: &password,
                    req: &req,
                    xml: &xml,
                    request_id: "req-stale",
                },
                &Wbxml::new(),
                false,
            ),
        )
        .await
        .expect("a stale watermark must wake the Ping at once, not sleep");
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>2</Status>") && text.contains("<Folder>1</Folder>"),
            "stale watermark must report the folder, got: {text}"
        );
    }

    /// [MS-ASCMD] §2.2.3.25: the children of `Changes` are ordered Count, then
    /// all Update, then Delete, then Add. A schema-driven client parser is
    /// entitled to rely on it.
    #[tokio::test]
    async fn test_folder_sync_changes_children_follow_the_schema_order() {
        let state = test_sync_state().await;
        let owner = "hierarchy-order@example.com";
        let device = "device-order";

        // Two folders the device already knows, then one added after its prime.
        for (id, name) in [("mbx-keep", "Keep"), ("mbx-drop", "Drop")] {
            state
                .storage
                .upsert_folder_journaled(
                    crate::storage::FolderUpsertParams {
                        owner,
                        server_id: id,
                        parent_id: "0",
                        display_name: name,
                        folder_type: 12,
                        backend_kind: "jmap",
                        backend_id: id,
                    },
                    "folder-add",
                )
                .await
                .expect("persist folder");
        }
        let wbxml = Wbxml::new();
        let prime_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some("0".to_string()),
            ..Default::default()
        };
        let prime_text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &prime_req,
                &wbxml,
                false,
                "prime",
            )
            .await,
        )
        .await;
        let key = extract_first_tag_text(&prime_text, b"SyncKey")
            .expect("prime must return a SyncKey")
            .to_string();

        // Now: an Update (rename), a Delete, and an Add — journaled in the
        // reverse of the wire order to prove the renderer re-buckets.
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-new",
                    parent_id: "0",
                    display_name: "New",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-new",
                },
                "folder-add",
            )
            .await
            .expect("journal add");
        state
            .storage
            .delete_folders_journaled(owner, &["mbx-drop".to_string()])
            .await
            .expect("journal delete");
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-keep",
                    parent_id: "0",
                    display_name: "Kept",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-keep",
                },
                "folder-update",
            )
            .await
            .expect("journal update");

        let delta_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some(key),
            ..Default::default()
        };
        let delta_text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &delta_req,
                &wbxml,
                false,
                "delta",
            )
            .await,
        )
        .await;

        let count_at = delta_text.find("<Count>").expect("Count element");
        let update_at = delta_text.find("<Update>").expect("Update element");
        let delete_at = delta_text.find("<Delete>").expect("Delete element");
        let add_at = delta_text.find("<Add>").expect("Add element");
        assert!(
            count_at < update_at && update_at < delete_at && delete_at < add_at,
            "Changes children must be Count, Update, Delete, Add (got: {delta_text})"
        );
        assert!(
            delta_text.contains("<Count>3</Count>"),
            "one op per folder (got: {delta_text})"
        );
    }

    /// AUDIT5 §2 / PR #2046: incremental FolderSync must compact each
    /// ServerId's journal entries relative to the CLIENT's starting state. A
    /// folder created and then renamed before a second device's first
    /// incremental FolderSync must reach that device as an `<Add>` carrying the
    /// latest DisplayName — never an `<Update>` for a folder it never received.
    #[tokio::test]
    async fn test_folder_sync_create_then_rename_reaches_new_device_as_add() {
        let state = test_sync_state().await;
        let owner = "hierarchy-two-device@example.com";
        let device = "device-b";

        // A folder that already existed when the device primed.
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-pre",
                    parent_id: "0",
                    display_name: "Pre-existing",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-pre",
                },
                "folder-add",
            )
            .await
            .expect("persist pre-existing folder");

        // Device B primes the hierarchy (SyncKey 0) — this stores its watermark
        // at the current head and returns the key its next call must carry.
        let wbxml = Wbxml::new();
        let prime_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some("0".to_string()),
            ..Default::default()
        };
        let prime_text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &prime_req,
                &wbxml,
                false,
                "prime",
            )
            .await,
        )
        .await;
        assert!(
            prime_text.contains("<Status>1</Status>"),
            "prime must succeed, got: {prime_text}"
        );
        assert!(
            prime_text.contains("<ServerId>mbx-pre</ServerId>"),
            "prime must list the pre-existing folder, got: {prime_text}"
        );
        let key = extract_first_tag_text(&prime_text, b"SyncKey")
            .expect("prime must return a SyncKey")
            .to_string();

        // Create-then-rename between device B's syncs: the same ServerId gets a
        // `folder-add` followed by a `folder-update`.
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-1",
                    parent_id: "0",
                    display_name: "Original",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-1",
                },
                "folder-add",
            )
            .await
            .expect("persist created folder");
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-1",
                    parent_id: "0",
                    display_name: "Renamed",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-1",
                },
                "folder-update",
            )
            .await
            .expect("rename created folder");

        let delta_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some(key),
            ..Default::default()
        };
        let text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &delta_req,
                &wbxml,
                false,
                "delta",
            )
            .await,
        )
        .await;
        assert!(
            text.contains("<Status>1</Status>"),
            "incremental FolderSync must succeed, got: {text}"
        );
        assert!(
            text.contains(
                "<Add><ServerId>mbx-1</ServerId><ParentId>0</ParentId><DisplayName>Renamed</DisplayName><Type>12</Type></Add>"
            ),
            "create-then-rename must reach a new device as an Add with the latest name, got: {text}"
        );
        assert!(
            !text.contains("<Update><ServerId>mbx-1</ServerId>"),
            "a folder the device never received must not be an Update, got: {text}"
        );
    }

    /// AUDIT5 §2 / PR #2046: a folder deletion whose backend destroy already
    /// succeeded but whose `folder_map` prune failed must still reach the client.
    /// The destroyed id is recorded in `pending_folder_prune`; the next
    /// FolderSync replays the prune, journals the `folder-delete`, and delivers
    /// the `<Delete>` inside that same window (a retry can no longer re-derive
    /// the id from the live backend).
    #[tokio::test]
    async fn test_folder_sync_replays_deferred_prune_as_delete() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        // The LIVE hierarchy holds only `mbx-other`: the destroyed `mbx-1` is
        // confirmed gone, so the deferred prune must be replayed.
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-other"],"total":1}),
                    "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                        {"id":"mbx-other","name":"Other"}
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "deferred-prune@example.com";
        let device = "device-a";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-1",
                    parent_id: "0",
                    display_name: "Doomed",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-1",
                },
                "folder-add",
            )
            .await
            .expect("persist folder");

        let wbxml = Wbxml::new();
        let prime_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some("0".to_string()),
            ..Default::default()
        };
        let prime_text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &prime_req,
                &wbxml,
                false,
                "prime",
            )
            .await,
        )
        .await;
        assert!(
            prime_text.contains("<ServerId>mbx-1</ServerId>"),
            "prime must list the folder, got: {prime_text}"
        );
        let key = extract_first_tag_text(&prime_text, b"SyncKey")
            .expect("prime must return a SyncKey")
            .to_string();

        // The backend mailbox was destroyed but the mirror failed: the id is
        // recorded as a deferred prune and the mapping row survives.
        state
            .storage
            .record_pending_folder_prunes(owner, &["mbx-1".to_string()])
            .await
            .expect("record deferred prune");
        assert!(
            state
                .storage
                .get_folder(owner, "mbx-1")
                .await
                .unwrap()
                .is_some(),
            "the mapping must still be present before the replay"
        );

        // The next FolderSync replays the prune and delivers the Delete.
        let delta_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some(key),
            ..Default::default()
        };
        let delta_text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &delta_req,
                &wbxml,
                false,
                "delta",
            )
            .await,
        )
        .await;
        assert!(
            delta_text.contains("<Delete><ServerId>mbx-1</ServerId></Delete>"),
            "the deferred prune must be delivered as a Delete, got: {delta_text}"
        );
        assert!(
            state
                .storage
                .get_folder(owner, "mbx-1")
                .await
                .unwrap()
                .is_none(),
            "the replayed prune must remove the mapping"
        );
    }

    /// A pending folder-map prune whose backend mailbox is STILL PRESENT must be
    /// RETAINED for the initiating destroy operation, not replayed: a destroy
    /// that was refused (or is still in flight) recorded an intent before the
    /// attempt, and pruning blindly would strand a LIVE folder's mapping — EAS
    /// would stop advertising a folder that still exists. The intent is kept so
    /// the destroy's own retry can still reconcile its outcome.
    #[tokio::test]
    async fn test_folder_sync_retains_prune_for_live_folder() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct Ctl {
            base: String,
            /// Number of `Mailbox/query` calls the reconcile made: proves the
            /// delta actually consulted the live hierarchy (a test that never
            /// hit the backend could pass for the wrong reason).
            mailbox_queries: StdArc<AtomicUsize>,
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

        // The LIVE hierarchy still holds `mbx-1`, so the intent must be retained
        // and the mapping kept.
        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => {
                        ctl.mailbox_queries.fetch_add(1, Ordering::SeqCst);
                        json!({"accountId":"a","ids":["mbx-1"],"total":1})
                    }
                    "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                        {"id":"mbx-1","name":"Still Here"}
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
        let mailbox_queries = StdArc::new(AtomicUsize::new(0));
        let ctl = Ctl {
            base: base.clone(),
            mailbox_queries: mailbox_queries.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "live-folder@example.com";
        let device = "device-a";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-1",
                    parent_id: "0",
                    display_name: "Still Here",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-1",
                },
                "folder-add",
            )
            .await
            .expect("persist folder");

        let wbxml = Wbxml::new();
        let prime_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some("0".to_string()),
            ..Default::default()
        };
        let prime_text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &prime_req,
                &wbxml,
                false,
                "prime",
            )
            .await,
        )
        .await;
        let key = extract_first_tag_text(&prime_text, b"SyncKey")
            .expect("prime must return a SyncKey")
            .to_string();

        // A destroy intent was recorded, but the backend mailbox is still live.
        // The intent is RETAINED (not withdrawn): the initiating destroy
        // operation owns clearing it — on refusal, or by pruning after a
        // confirmed destroy — and a process stop between the backend destroy and
        // its direct prune would otherwise lose the only recovery record for a
        // mailbox already gone from the live hierarchy. A retained intent for a
        // live folder is harmless: it is re-evaluated on the next reconcile and
        // never prunes a live row.
        state
            .storage
            .record_pending_folder_prunes(owner, &["mbx-1".to_string()])
            .await
            .expect("record deferred prune");

        let delta_req = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some(key),
            ..Default::default()
        };
        let delta_text = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &delta_req,
                &wbxml,
                false,
                "delta",
            )
            .await,
        )
        .await;
        assert!(
            delta_text.contains("<Status>1</Status>"),
            "the delta must SUCCEED while keeping the live folder, got: {delta_text}"
        );
        assert!(
            !delta_text.contains("<Delete>"),
            "a live folder must NOT be deleted, got: {delta_text}"
        );
        assert!(
            mailbox_queries.load(Ordering::SeqCst) > 0,
            "the delta must reconcile the intent against the LIVE hierarchy"
        );
        assert!(
            state
                .storage
                .get_folder(owner, "mbx-1")
                .await
                .unwrap()
                .is_some(),
            "a live folder's mapping must survive the reconcile"
        );
        assert_eq!(
            state
                .storage
                .list_pending_folder_prunes(owner)
                .await
                .unwrap(),
            vec!["mbx-1".to_string()],
            "a live folder's intent must be RETAINED for the initiating destroy operation"
        );
    }

    /// A folder mutation by one device must NOT advance that device's
    /// folder-hierarchy watermark past changes journaled by ANOTHER device.
    /// Rotating the key preserves the mutating device's own acknowledged
    /// position, so its next FolderSync still receives the earlier unseen
    /// change instead of skipping it.
    #[tokio::test]
    async fn test_folder_mutation_rotation_preserves_unseen_earlier_change() {
        let state = test_sync_state().await;
        let owner = "hierarchy-rotate@example.com";
        let device_a = "device-a";
        let device_b = "device-b";
        let wbxml = Wbxml::new();

        // Both devices prime the hierarchy (watermark at the current head).
        let prime = |device: &str| EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device.to_string()),
            sync_key: Some("0".to_string()),
            ..Default::default()
        };
        let text_a = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &prime(device_a),
                &wbxml,
                false,
                "p-a",
            )
            .await,
        )
        .await;
        let key_a = extract_first_tag_text(&text_a, b"SyncKey")
            .expect("device-a prime SyncKey")
            .to_string();
        let text_b = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &prime(device_b),
                &wbxml,
                false,
                "p-b",
            )
            .await,
        )
        .await;
        let key_b = extract_first_tag_text(&text_b, b"SyncKey")
            .expect("device-b prime SyncKey")
            .to_string();

        // ANOTHER device adds a folder — journaled BELOW the global head the
        // mutating device's key rotation would otherwise jump to.
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-other",
                    parent_id: "0",
                    display_name: "FromOtherDevice",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-other",
                },
                "folder-add",
            )
            .await
            .expect("journal the other device's add");

        // Device A performs a successful mutation, rotating its key.
        let new_key_a =
            crate::eas_folders::rotate_hierarchy_sync_key(&state, owner, device_a, &key_a).await;
        assert!(
            !new_key_a.is_empty() && new_key_a != "0",
            "a rotation must issue a real key, not force a re-prime: {new_key_a}"
        );
        assert_ne!(new_key_a, key_a, "the mutating device's key must rotate");

        // Device A's next FolderSync (with the rotated key) must STILL see the
        // other device's earlier Add — not skip it.
        let delta_a = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device_a.to_string()),
            sync_key: Some(new_key_a),
            ..Default::default()
        };
        let resp_a2 = handle_folder_sync(
            &state,
            owner,
            &SecretString::from("pw"),
            &delta_a,
            &wbxml,
            false,
            "d-a",
        )
        .await;
        // `X-MS-RP` marks a PRIME response only, so its absence proves this was
        // served as an incremental delta (not a silent re-prime that would make
        // the `<Add>` assertion pass trivially).
        assert!(
            !resp_a2.headers().contains_key("X-MS-RP"),
            "the rotated key must be served as an incremental FolderSync"
        );
        let text_a2 = response_text(resp_a2).await;
        assert!(text_a2.contains("<Status>1</Status>"), "delta-a: {text_a2}");
        assert!(
            text_a2.contains("<ServerId>mbx-other</ServerId>"),
            "the mutating device must still receive the earlier unseen change: {text_a2}"
        );

        // Device B (never mutated) still receives it too.
        let delta_b = EasRequest {
            command: "FolderSync".to_string(),
            device_id: Some(device_b.to_string()),
            sync_key: Some(key_b),
            ..Default::default()
        };
        let text_b2 = response_text(
            handle_folder_sync(
                &state,
                owner,
                &SecretString::from("pw"),
                &delta_b,
                &wbxml,
                false,
                "d-b",
            )
            .await,
        )
        .await;
        assert!(
            text_b2.contains("<ServerId>mbx-other</ServerId>"),
            "the unaffected device receives the change: {text_b2}"
        );
    }

    /// GetHierarchy must FAIL CLOSED when the user-created folder list cannot be
    /// read: a hierarchy that silently omits those folders would be taken by
    /// the client as the complete set.
    #[tokio::test]
    async fn test_get_hierarchy_fails_closed_when_folder_list_read_fails() {
        let state = test_ping_state().await;
        let owner = "hierarchy-failclosed@example.com";
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mbx-1",
                    parent_id: "0",
                    display_name: "User Folder",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mbx-1",
                },
                "folder-add",
            )
            .await
            .expect("persist a user folder");
        // Close the pool so `list_folders` fails during the handler.
        state.storage.pool().close().await;

        let wbxml = Wbxml::new();
        let ctx = FolderCmdCtx {
            state: &state,
            owner,
            password: &SecretString::from("pw"),
            device_id: "dev",
            xml: "",
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "gh-failclosed",
        };
        let resp = handle_get_hierarchy(&ctx).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "a folder-list read failure must surface as HTTP 500, not a partial hierarchy"
        );
    }

    /// §2.2.1.8: GetHierarchy returns ONLY email folders, and §2.2.3.186.4
    /// allows only Types 1–6. A persisted CalDAV calendar folder (Type 13) must
    /// be EXCLUDED, and a user mail folder (FolderSync Type 12) must be rendered
    /// as the GetHierarchy-legal Type 1.
    #[tokio::test]
    async fn test_get_hierarchy_email_only_and_type_one() {
        let state = test_ping_state().await;
        let owner = "hierarchy-types@example.com";
        for (server_id, folder_type, backend_kind) in
            [("mb-mail", 12, "jmap"), ("cal-folder", 13, "caldav")]
        {
            state
                .storage
                .upsert_folder_journaled(
                    crate::storage::FolderUpsertParams {
                        owner,
                        server_id,
                        parent_id: "0",
                        display_name: server_id,
                        folder_type,
                        backend_kind,
                        backend_id: server_id,
                    },
                    "folder-add",
                )
                .await
                .expect("persist folder");
        }
        let wbxml = Wbxml::new();
        let ctx = FolderCmdCtx {
            state: &state,
            owner,
            password: &SecretString::from("pw"),
            device_id: "dev",
            xml: "",
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "gh-types",
        };
        let text = response_text(handle_get_hierarchy(&ctx).await).await;
        assert!(
            text.contains("<ServerId>mb-mail</ServerId>"),
            "a mail folder must be listed: {text}"
        );
        // Each assertion is scoped to its OWN <Folder> element so one folder's
        // value can never satisfy another folder's expectation.
        fn folder_block<'a>(text: &'a str, server_id: &str) -> &'a str {
            let needle = format!("<ServerId>{server_id}</ServerId>");
            let at = text.find(&needle).expect("folder must be present");
            let start = text[..at].rfind("<Folder>").expect("folder start");
            let end = text[at..].find("</Folder>").expect("folder end") + at;
            &text[start..end]
        }
        assert!(
            folder_block(&text, "mb-mail").contains("<Type>1</Type>"),
            "a user mail folder must render as GetHierarchy Type 1: {text}"
        );
        for (server_id, legacy_type) in [
            ("2", "2"),
            ("3", "3"),
            ("4", "4"),
            ("5", "5"),
            ("6", "6"),
            ("12", "1"),
        ] {
            assert!(
                folder_block(&text, server_id).contains(&format!("<Type>{legacy_type}</Type>")),
                "folder {server_id} must render Type {legacy_type} in its own element: {text}"
            );
        }
        assert!(
            !text.contains("<Type>12</Type>") && !text.contains("<Type>13</Type>"),
            "GetHierarchy must not emit a Type outside 1–6: {text}"
        );
        assert!(
            !text.contains("cal-folder"),
            "a CalDAV calendar folder must be excluded from GetHierarchy: {text}"
        );
        // [MS-ASCMD] §2.2.1.8/§6.19: the response root is `<Folders>`; a
        // `GetHierarchy` wrapper is not part of the response.
        assert!(
            text.contains("<Folders") && !text.contains("<GetHierarchy"),
            "the response root must be Folders: {text}"
        );
    }

    /// An EMPTY successful GetHierarchy still answers a `<Folders/>` root — an
    /// empty body would leave the client with no hierarchy at all.
    #[tokio::test]
    async fn test_get_hierarchy_empty_response_root_is_folders() {
        // Email (and CardDAV) disabled: GetHierarchy then answers the EMPTY
        // branch, which is the branch this test exists to pin.
        let state = test_sync_state().await;
        let owner = "hierarchy-empty@example.com";
        let wbxml = Wbxml::new();
        let ctx = FolderCmdCtx {
            state: &state,
            owner,
            password: &SecretString::from("pw"),
            device_id: "dev",
            xml: "",
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "gh-empty",
        };
        let text = response_text(handle_get_hierarchy(&ctx).await).await;
        assert!(
            text.contains("<Folders") && !text.contains("<GetHierarchy"),
            "an empty response root must be Folders: {text}"
        );
        assert!(
            !text.contains("<Folder>"),
            "the empty branch must carry no folder children: {text}"
        );
    }

    /// FolderCreate must reject a missing or non-numeric `<Type>` as malformed
    /// (Status 10) without creating a mailbox. The Type child is REQUIRED
    /// ([MS-ASCMD] §2.2.3.186.2); defaulting an absent value to a mail folder
    /// would create a mailbox the client never asked for.
    #[tokio::test]
    async fn test_folder_create_rejects_missing_or_malformed_type() {
        let state = test_ping_state().await;
        let owner = "fc-malformed@example.com";
        let wbxml = Wbxml::new();
        for xml in [
            // No <Type> child at all.
            r#"<?xml version="1.0" encoding="utf-8"?><FolderCreate xmlns="FolderHierarchy:"><SyncKey>0</SyncKey><ParentId>0</ParentId><DisplayName>My Folder</DisplayName></FolderCreate>"#,
            // Non-numeric <Type>.
            r#"<?xml version="1.0" encoding="utf-8"?><FolderCreate xmlns="FolderHierarchy:"><SyncKey>0</SyncKey><ParentId>0</ParentId><DisplayName>My Folder</DisplayName><Type>abc</Type></FolderCreate>"#,
        ] {
            let ctx = FolderCmdCtx {
                state: &state,
                owner,
                password: &SecretString::from("pw"),
                device_id: "dev",
                xml,
                wbxml: &wbxml,
                as_wbxml: false,
                request_id: "fc-malformed",
            };
            let text = response_text(handle_folder_create(&ctx).await).await;
            assert!(
                text.contains("<Status>10</Status>"),
                "a malformed Type must be Status 10, got: {text}"
            );
            assert!(
                state.storage.list_folders(owner).await.unwrap().is_empty(),
                "a malformed Type create must persist no folder row"
            );
        }
    }

    /// §16: GetItemEstimate against a stale watermark reports the invalid-key
    /// status (4) rather than a wrong count the client would resume from.
    #[tokio::test]
    async fn test_get_item_estimate_stale_watermark_reports_invalid_key() {
        let state = test_ping_state().await;
        let owner = "stale-estimate@example.com";

        state
            .storage
            .upsert_item_map(owner, "http://cal/1", "calendar/", "cal-1", "uid-1", "e1")
            .await
            .expect("journal upsert");
        state
            .storage
            .set_sync_key(
                owner,
                "1::est-device",
                "keystored",
                Some("opaque-provider-state"),
            )
            .await
            .expect("stale watermark");
        state
            .storage
            .set_sync_key(owner, "1::other", "k2", Some("seq:50"))
            .await
            .expect("higher watermark");
        assert!(state.storage.prune_change_journal(owner).await.unwrap() > 0);

        let req = EasRequest {
            command: "GetItemEstimate".to_string(),
            sync_key: Some("keystored".to_string()),
            collection_id: Some("1".to_string()),
            device_id: Some("est-device".to_string()),
            ..Default::default()
        };
        let resp =
            handle_get_item_estimate(&state, owner, &req, &Wbxml::new(), false, "req-stale-est")
                .await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>4</Status>"),
            "a stale watermark must report the invalid-key status, got: {text}"
        );
    }

    // ===================== Sync WindowSize (MS-ASCMD §2.2.3.199) ===========

    /// Extract the first `<SyncKey>` value from a rendered collection XML.
    fn first_sync_key(coll_xml: &str) -> String {
        let start = coll_xml
            .find("<SyncKey>")
            .expect("collection response must contain a SyncKey")
            + "<SyncKey>".len();
        let end = coll_xml[start..]
            .find("</SyncKey>")
            .expect("SyncKey must be closed")
            + start;
        coll_xml[start..end].to_string()
    }

    /// Same shape as `test_sync_state` but with the CalDAV backend
    /// configured at an unroutable address, so the Tasks/Notes reconcile
    /// path exercises its outage behavior (warn and serve the mirror).
    async fn backend_outage_sync_state() -> Arc<AppState> {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            caldav_base: "http://127.0.0.1:1".to_string(),
            email_enabled: false,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }

    /// A Tasks Sync must survive a CalDAV backend outage: the reconcile is
    /// skipped with a warning and the response still delivers the mirror
    /// state, so an outage degrades to the pre-§15 behavior instead of
    /// failing the collection.
    #[tokio::test]
    async fn test_local_content_sync_survives_backend_outage() {
        let state = backend_outage_sync_state().await;
        let user = "outage-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 2).await;

        let coll = tasks_collection("0", Some(50));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(
            xml.contains("<Status>1</Status>"),
            "collection must stay healthy during a backend outage: {xml}"
        );
        assert_eq!(
            xml.matches("<Add>").count(),
            2,
            "mirror state served: {xml}"
        );
    }

    /// In-memory AppState with JMAP pointed at unroutable loopback, for
    /// exercising the gateway-local Tasks/Notes sync paths.
    async fn test_sync_state() -> Arc<AppState> {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: false,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }

    /// Seed `count` tasks owned by `owner` with server ids task-000…
    async fn seed_tasks(state: &AppState, owner: &str, count: usize) {
        for i in 0..count {
            state
                .storage
                .upsert_task(
                    owner,
                    &format!("task-{i:03}"),
                    &crate::storage::TaskFields {
                        subject: Some(&format!("Task {i}")),
                        importance: Some(1),
                        sensitivity: Some(0),
                        start_date: None,
                        due_date: None,
                        utc_start_date: None,
                        utc_due_date: None,
                        complete: 0,
                        date_completed: None,
                        reminder_set: 0,
                        reminder_time: None,
                        categories: None,
                        body: Some("seed"),
                        caldav_href: None,
                        etag: None,
                        uid: None,
                    },
                )
                .await
                .expect("seed task");
        }
    }

    fn tasks_collection(sync_key: &str, window: Option<usize>) -> SyncCollection {
        SyncCollection {
            sync_key: Some(sync_key.to_string()),
            collection_id: Some(crate::tasks::TASKS_COLLECTION_ID.to_string()),
            class: Some("Tasks".to_string()),
            window_size: window,
            get_changes: true,
            filter_type: None,
            conversation_mode: false,
            deletes_as_moves: true,
            options: None,
            xml: String::new(),
        }
    }

    #[test]
    fn test_parse_global_window_size_only_direct_child_of_sync_root() {
        // Present at depth 1 (direct child of Sync) → parsed and clamped.
        assert_eq!(
            parse_global_window_size(
                r#"<Sync xmlns="AirSync:"><WindowSize>25</WindowSize><Collections/></Sync>"#
            ),
            Some(25)
        );
        // Absent → None.
        assert_eq!(
            parse_global_window_size(r#"<Sync xmlns="AirSync:"><Collections/></Sync>"#),
            None
        );
        // Per-collection WindowSize only → NOT a global limit.
        assert_eq!(
            parse_global_window_size(
                r#"<Sync xmlns="AirSync:"><Collections><Collection><WindowSize>25</WindowSize></Collection></Collections></Sync>"#
            ),
            None,
            "per-collection WindowSize must not be mistaken for the global limit"
        );
        // Spec clamps: 0 and >512 are interpreted as 512 (MS-ASCMD §2.2.3.199).
        assert_eq!(
            parse_global_window_size(r#"<Sync xmlns="AirSync:"><WindowSize>0</WindowSize></Sync>"#),
            Some(512)
        );
        assert_eq!(
            parse_global_window_size(
                r#"<Sync xmlns="AirSync:"><WindowSize>600</WindowSize></Sync>"#
            ),
            Some(512)
        );
        // Empty element → treated as absent.
        assert_eq!(
            parse_global_window_size(r#"<Sync xmlns="AirSync:"><WindowSize/></Sync>"#),
            None
        );
    }

    #[test]
    fn test_effective_sync_window_spec_table() {
        // No global budget: per-collection rules only (absent → 100, 0 → 512,
        // >512 → 512, else verbatim).
        assert_eq!(effective_sync_window(None, None), 100);
        assert_eq!(effective_sync_window(Some(0), None), 512);
        assert_eq!(effective_sync_window(Some(513), None), 512);
        assert_eq!(effective_sync_window(Some(25), None), 25);
        // Global budget clamps the per-collection value.
        assert_eq!(effective_sync_window(Some(25), Some(10)), 10);
        assert_eq!(effective_sync_window(None, Some(10)), 10);
        assert_eq!(effective_sync_window(Some(0), Some(10)), 10);
        assert_eq!(effective_sync_window(Some(200), Some(300)), 200);
        // A global budget of 0 exhausts the window before any collection runs.
        assert_eq!(effective_sync_window(Some(50), Some(0)), 0);
    }

    #[test]
    fn test_count_sync_commands_counts_all_command_kinds() {
        assert_eq!(
            count_sync_commands(
                "<Commands><Add>1</Add><Change>2</Change><Delete>3</Delete></Commands><Status>1</Status>"
            ),
            3
        );
        assert_eq!(count_sync_commands("<Status>1</Status>"), 0);
    }

    #[test]
    fn test_collapse_email_ops_across_chained_batches() {
        // RFC 8621 §4.4.5 keeps created/updated/destroyed disjoint within one
        // Email/changes response, but chained hasMoreChanges batches can
        // repeat an id. One surviving op per id, first-occurrence order.
        use PendingEmailOp as P;
        let id = |s: &str| s.to_string();

        // add then delete: the message did not exist at the diff base and no
        // longer exists — nothing to tell the client.
        assert!(collapse_email_ops(vec![P::add(id("m1")), P::delete(id("m1")),]).is_empty());

        // add then change: still one add, rendered from current state.
        assert_eq!(
            collapse_email_ops(vec![P::add(id("m1")), P::change(id("m1"))]),
            vec![P::add(id("m1"))]
        );

        // repeated changes: one change.
        assert_eq!(
            collapse_email_ops(vec![P::change(id("m1")), P::change(id("m1"))]),
            vec![P::change(id("m1"))]
        );

        // change then delete: existed at the base, gone now — a delete.
        assert_eq!(
            collapse_email_ops(vec![P::change(id("m1")), P::delete(id("m1"))]),
            vec![P::delete(id("m1"))]
        );

        // delete then add cannot occur (JMAP ids are never reused), but the
        // last op must win deterministically if a backend misbehaves.
        assert_eq!(
            collapse_email_ops(vec![P::delete(id("m1")), P::add(id("m1"))]),
            vec![P::add(id("m1"))]
        );

        // Independent ids keep their first-occurrence order.
        assert_eq!(
            collapse_email_ops(vec![
                P::change(id("a")),
                P::add(id("b")),
                P::change(id("b")),
                P::add(id("c")),
                P::delete(id("c")),
                P::delete(id("d")),
            ]),
            vec![
                P::change(id("a")),
                P::add(id("b")),
                // c: first op is add, last is delete — dropped.
                P::delete(id("d")),
            ]
        );
    }

    /// A previously delivered message that left the mailbox on one
    /// `queryChanges` page and re-entered it on a LATER page must reach the
    /// client as an in-place `<Change>`, never a second `<Add>`: the per-page
    /// classifier cannot see the other page, so the decision is made on the
    /// delivered ledger alone.
    #[test]
    fn test_classify_query_change_ops_cross_page_readd_is_change() {
        use PendingEmailOp as P;
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let delivered = HashSet::from([String::from("m9")]);

        let page_one = classify_query_change_ops(&[], &s(&["m9"]), &[], &delivered);
        assert_eq!(page_one, vec![P::delete("m9".into())]);
        let page_two = classify_query_change_ops(&s(&["m9"]), &[], &[], &delivered);
        assert_eq!(
            page_two,
            vec![P::change("m9".into())],
            "a re-added delivered id is an in-place update"
        );
        let mut both = page_one;
        both.extend(page_two);
        assert_eq!(
            collapse_email_ops(both),
            vec![P::change("m9".into())],
            "the collapsed window reports one Change, not Delete+Add"
        );

        // A message the collection never delivered stays an `<Add>` even when
        // the server reports it as both added and removed.
        assert_eq!(
            classify_query_change_ops(&s(&["new"]), &s(&["new"]), &[], &delivered),
            vec![P::add("new".into())]
        );
    }

    #[test]
    fn test_classify_query_change_ops_maps_add_remove_and_in_place() {
        use PendingEmailOp as P;
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // A pure arrival is an Add; a pure departure is a Delete.
        assert_eq!(
            classify_query_change_ops(&s(&["m1"]), &[], &[], &HashSet::new()),
            vec![P::add("m1".into())]
        );
        assert_eq!(
            classify_query_change_ops(&[], &s(&["m2"]), &[], &HashSet::new()),
            vec![P::delete("m2".into())]
        );

        // An id in BOTH lists with NO prior delivery: this mailbox newly
        // matches (message moved in), so it's an `<Add>`, not a `<Change>`.
        assert_eq!(
            classify_query_change_ops(&s(&["m3"]), &s(&["m3"]), &[], &HashSet::new()),
            vec![P::add("m3".into())]
        );
        assert_eq!(
            collapse_email_ops(classify_query_change_ops(
                &s(&["m3"]),
                &s(&["m3"]),
                &[],
                &HashSet::new()
            ),),
            vec![P::add("m3".into())]
        );

        // An overlap id previously delivered by this collection is an in-place
        // `<Change>`.
        assert_eq!(
            classify_query_change_ops(
                &s(&["m3"]),
                &s(&["m3"]),
                &[],
                &HashSet::from([String::from("m3")]),
            ),
            vec![P::change("m3".into())]
        );

        // Mixed page: adds then deletes, each id classified independently,
        // an overlapping id not previously delivered is an `<Add>`.
        assert_eq!(
            classify_query_change_ops(&s(&["a", "b"]), &s(&["b", "c"]), &[], &HashSet::new()),
            vec![
                P::add("a".into()),
                P::add("b".into()),
                P::delete("c".into()),
            ]
        );
        // Mixed page with b previously delivered: overlap is a `<Change>`.
        assert_eq!(
            classify_query_change_ops(
                &s(&["a", "b"]),
                &s(&["b", "c"]),
                &[],
                &HashSet::from([String::from("b")]),
            ),
            vec![
                P::add("a".into()),
                P::change("b".into()),
                P::delete("c".into()),
            ]
        );

        // `updated` ids previously delivered are in-place `<Change>` ops;
        // ids not yet delivered are `<Add>`.
        assert_eq!(
            classify_query_change_ops(
                &[],
                &[],
                &s(&["m1", "m2"]),
                &HashSet::from([String::from("m1")]),
            ),
            vec![P::change("m1".into()), P::add("m2".into())]
        );
        // `updated` id also in `added` takes the `added` classification.
        assert_eq!(
            classify_query_change_ops(&s(&["m1"]), &[], &s(&["m1"]), &HashSet::new(),),
            vec![P::add("m1".into())]
        );
    }

    #[tokio::test]
    async fn test_email_delta_sync_uses_mailbox_scoped_query_changes() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;
        use tokio::sync::Mutex as TokioMutex;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            calls: StdArc<TokioMutex<Vec<Value>>>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                ctl.calls
                    .lock()
                    .await
                    .push(json!({"method": name, "args": args.clone()}));
                let result = match name {
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m1", "index": 0}],
                        "removed": ["m2"],
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [{
                            "id": "m1",
                            "blobId": "b1",
                            "threadId": "t1",
                            "mailboxIds": {"mbx-inbox": true},
                            "keywords": {},
                            "subject": "hello",
                            "from": [{"name": "S", "email": "s@example.com"}],
                            "to": [{"name": "R", "email": "r@example.com"}],
                            "receivedAt": "2026-11-10T12:00:00Z",
                            "sentAt": "2026-11-10T12:00:00Z",
                            "size": 10,
                            "preview": "hi",
                            "hasAttachment": false
                        }],
                    }),
                    _ => json!({"accountId": "a"}),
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
        let calls: StdArc<TokioMutex<Vec<Value>>> = StdArc::new(TokioMutex::new(Vec::new()));
        let ctl = Ctl {
            base: base.clone(),
            calls: calls.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_delta_sync(&EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        })
        .await
        .unwrap();

        let recorded = calls.lock().await.clone();
        let qc = recorded
            .iter()
            .find(|c| c.get("method").and_then(|m| m.as_str()) == Some("Email/queryChanges"))
            .expect("delta must issue Email/queryChanges");
        assert_eq!(
            qc["args"]["filter"]["inMailbox"], "mbx-inbox",
            "delta must scope the feed to the collection's own mailbox"
        );
        assert!(
            recorded
                .iter()
                .all(|c| c.get("method").and_then(|m| m.as_str()) != Some("Email/changes")),
            "the account-wide Email/changes must never drive a single collection"
        );
        assert!(
            xml.contains("<Add><ServerId>") && xml.contains("<Delete><ServerId>"),
            "an arrival renders as Add and a departure as Delete: {xml}"
        );
    }

    /// A transient mailbox-role resolution failure must FAIL CLOSED: the whole
    /// email Sync returns an error (the caller answers Status 5) with the stored
    /// query state untouched. Flattening the error to "no mailbox" would make
    /// the delta clear its stored token and answer an empty success window,
    /// losing every change made during the outage until a full re-prime.
    #[tokio::test]
    async fn test_email_sync_mailbox_resolution_failure_preserves_token() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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
            // A transient backend failure on the role-resolution query.
            let has_query = req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .map(|calls| {
                    calls
                        .iter()
                        .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Mailbox/query"))
                })
                .unwrap_or(false);
            if has_query {
                return axum::response::Response::builder()
                    .status(500)
                    .body(axum::body::Body::from("backend down"))
                    .unwrap();
            }
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({"methodResponses": [], "sessionState": "s"}))
                        .unwrap(),
                ))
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "oldkey",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;

        assert!(
            result.is_err(),
            "a mailbox-resolution failure must fail the Sync closed, not answer empty: {result:?}"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "the stored query state must be preserved so the delta can resume"
        );
    }

    /// [MS-ASCMD] §2.2.3.181.4: a non-zero incoming `SyncKey` on the DELTA path
    /// MUST match the key this collection last issued. A stale key (the client
    /// retrying its last received key after a lost response) must answer Status 3
    /// + SyncKey 0 so the client re-primes, rather than being diffed against the
    /// NEWER stored token/baseline (which would silently swallow a flag-only
    /// `<Change>` the lost response carried). A never-issued key is equally
    /// rejected.
    #[tokio::test]
    async fn test_email_delta_rejects_stale_key_with_status_3() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(body: String) -> axum::Json<Value> {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    _ => json!({"accountId":"a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            axum::Json(json!({"methodResponses": responses, "sessionState": "s"}))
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // A completed prime stored `key-1`; no cursor is present, so a non-zero
        // key routes to the DELTA path where the key is validated.
        state
            .storage
            .set_sync_key(owner, &scoped, "key-1", Some("QS0"))
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        // The client retries its LAST RECEIVED key `key-0` — never issued.
        let xml = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "key-0",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("a stale key must answer a Status 3 body, not an error");
        assert!(
            xml.contains("<Status>3</Status>"),
            "a stale non-zero key must force a re-prime: {xml}"
        );
        assert!(
            xml.contains("<SyncKey>0</SyncKey>"),
            "Status 3 must carry SyncKey 0: {xml}"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("key-1".to_string(), Some("QS0".to_string()))),
            "the stored key/state must be untouched by a rejected stale Sync"
        );
    }

    /// A delta whose undelivered remainder cannot be made durable must FAIL
    /// CLOSED: it may not acknowledge the delivered window with Status 1 +
    /// `<MoreAvailable/>` while the stored JMAP token still sits at the old
    /// state (the next delta would then re-diff and replay the already-delivered
    /// commands as duplicate Adds/Deletes, and the client could never drain the
    /// delta while storage stays broken). It must return a retryable error, leave
    /// the stored token untouched, and leave no queue behind — then drain
    /// cleanly once storage recovers.
    #[tokio::test]
    async fn test_email_delta_overflow_queue_persist_failure_fails_closed() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::Json<Value> {
            let base = ctl.base;
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", base),
                "uploadUrl": format!("{}/upload/{{accountId}}", base),
                "eventSourceUrl": format!("{}/eventsource", base),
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
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    // Two arrivals so a window of 1 leaves a non-empty remainder.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m1", "index": 0}, {"id": "m2", "index": 1}],
                        "removed": [],
                    }),
                    // Render bodies for the explicitly requested ids; the
                    // keyword scan's back-referenced `#ids` is empty here.
                    "Email/get" => {
                        let ids = args
                            .get("ids")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let list: Vec<Value> = ids
                            .iter()
                            .filter_map(|id| id.as_str())
                            .map(|id| {
                                json!({
                                    "id": id,
                                    "blobId": format!("b-{id}"),
                                    "threadId": format!("t-{id}"),
                                    "mailboxIds": {"mbx-inbox": true},
                                    "keywords": {},
                                    "subject": "hello",
                                    "from": [],
                                    "to": [],
                                    "receivedAt": "2026-11-10T12:00:00Z",
                                    "sentAt": "2026-11-10T12:00:00Z",
                                    "size": 10,
                                    "preview": "hi",
                                    "hasAttachment": false
                                })
                            })
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    // Empty live mailbox → the keyword scan finds nothing.
                    "Email/query" => {
                        json!({"accountId": "a", "queryState": "S1", "ids": [], "total": 0, "position": 0})
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();

        // Poison the overflow-queue write so `set_email_sync_pending` fails.
        sqlx::query(
            "CREATE TRIGGER poison_pending BEFORE INSERT ON email_sync_pending \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let ctx = EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 1,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        };

        let result = handle_email_delta_sync(&ctx).await;
        assert!(
            result.is_err(),
            "an unpersistable overflow queue must not be acknowledged: {result:?}"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "the stored sync key/token must be untouched on the fail-closed path"
        );
        assert!(
            state
                .storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "no queue may be left behind when the persist failed"
        );

        // Storage recovers: the same delta now drains cleanly — the delivered
        // window is acknowledged and the remainder is durably queued.
        sqlx::query("DROP TRIGGER poison_pending")
            .execute(state.storage.pool())
            .await
            .unwrap();
        let xml = handle_email_delta_sync(&ctx)
            .await
            .expect("delta must succeed once storage recovers");
        assert!(
            xml.contains("<Status>1</Status>") && xml.contains("<MoreAvailable/>"),
            "the recovered delta acknowledges the clipped window: {xml}"
        );
        assert!(
            state
                .storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap()
                .is_some(),
            "the recovered delta durably queues its remainder"
        );
    }

    /// Draining a persisted overflow queue must commit the queue removal AND
    /// the stored key/token advance TOGETHER. If the queue were removed but the
    /// key write failed (or vice versa), the next delta would recompute the
    /// whole change set — or re-deliver the stale queue — and the client would
    /// see duplicate Adds/Changes/Deletes. The drain therefore runs in one
    /// transaction and FAILS CLOSED (retryable) on any write error, leaving the
    /// queue and token untouched.
    #[tokio::test]
    async fn test_email_delta_queue_drain_is_atomic_and_fails_closed() {
        use crate::models::AppState;
        use std::sync::Arc as StdArc;

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            // No JMAP call is made for a queued delete, so an unroutable base
            // is fine and keeps the test hermetic.
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        // A single-op queue that fits the window, so the drain branch runs and
        // the delivered op (a delete) needs no JMAP round-trip.
        state
            .storage
            .set_email_sync_pending(
                owner,
                &scoped,
                r#"[{"op":"delete","id":"m1"}]"#,
                "Sbase",
                &[],
            )
            .await
            .unwrap();

        // Poison the key advance so the transaction's second write aborts.
        sqlx::query(
            "CREATE TRIGGER poison_sync_key BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let ctx = EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        };

        let result = handle_email_delta_sync(&ctx).await;
        assert!(
            result.is_err(),
            "a drain whose key advance fails must not be acknowledged: {result:?}"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "the stored sync key/token must be untouched on the drain-failure path"
        );
        assert!(
            state
                .storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap()
                .is_some(),
            "the queue must survive a failed drain (the DELETE rolls back with the key write)"
        );

        // Storage recovers: the same drain commits both writes atomically.
        sqlx::query("DROP TRIGGER poison_sync_key")
            .execute(state.storage.pool())
            .await
            .unwrap();
        let xml = handle_email_delta_sync(&ctx)
            .await
            .expect("the drain must succeed once storage recovers");
        assert!(
            xml.contains("<Delete><ServerId>") && !xml.contains("<MoreAvailable/>"),
            "the recovered drain delivers the queued delete and completes: {xml}"
        );
        assert!(
            state
                .storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "the drained queue must be removed"
        );
        assert_eq!(
            state
                .storage
                .get_sync_key(owner, &scoped)
                .await
                .unwrap()
                .map(|(_, token)| token),
            Some(Some("Sbase".to_string())),
            "the stored token must advance to the queue's base state"
        );
    }

    /// A drain must CLAIM the queue: two overlapping Sync requests can both
    /// read and render the same queued operations, and without a claim the
    /// second `DELETE` would remove zero rows yet still advance the token and
    /// acknowledge a window it did not own. `drain_email_sync_queue` therefore
    /// gates on the `DELETE`'s `rows_affected`: the first caller gets `true`,
    /// every later caller gets `false` with the stored token left untouched.
    #[tokio::test]
    async fn test_email_delta_queue_drain_claims_and_loser_does_not_advance() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");

        storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        let ops1 = r#"[{"op":"delete","id":"m1"}]"#;
        storage
            .set_email_sync_pending(owner, &scoped, ops1, "Sbase", &[])
            .await
            .unwrap();

        // The first drain claims the queue and advances the token.
        let won = storage
            .drain_email_sync_queue(owner, &scoped, ops1, "newkey", "Sbase", &[])
            .await
            .unwrap();
        assert!(won, "the first drain must claim the queue");

        // A second drain (the losing overlapping Sync) deletes zero rows and
        // must NOT advance the token: the stored key/token stay at the
        // winner's values, and the call reports the claim loss.
        let lost = storage
            .drain_email_sync_queue(owner, &scoped, ops1, "loserkey", "Sloser", &[])
            .await
            .unwrap();
        assert!(
            !lost,
            "a second drain must report the queue already claimed"
        );
        assert_eq!(
            storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("newkey".to_string(), Some("Sbase".to_string()))),
            "the losing drain must not overwrite the winner's key/token"
        );
    }

    /// A drain is bound to the EXACT queue row it rendered (`ops_json` AND
    /// `base_state`). If an overlapping Sync REPLACED the queue between the
    /// read and the drain, the stale drain must delete zero rows, report
    /// `Ok(false)`, leave the stored token untouched, and leave the
    /// replacement queue intact for the next Sync to drain — otherwise its
    /// flag-only operations would be advanced past without being rendered.
    #[tokio::test]
    async fn test_email_delta_queue_drain_binds_to_rendered_payload() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");

        storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        let rendered = r#"[{"op":"delete","id":"m1"}]"#;
        storage
            .set_email_sync_pending(owner, &scoped, rendered, "Sbase", &[])
            .await
            .unwrap();
        // A concurrent Sync replaces the queue with a NEW payload.
        let replacement = r#"[{"op":"change","id":"m2"}]"#;
        storage
            .set_email_sync_pending(owner, &scoped, replacement, "Sbase2", &[])
            .await
            .unwrap();

        // The stale drain (rendered payload) must lose the claim.
        let claimed = storage
            .drain_email_sync_queue(owner, &scoped, rendered, "newkey", "Sbase", &[])
            .await
            .unwrap();
        assert!(
            !claimed,
            "a drain must not claim a queue row it did not render"
        );
        assert_eq!(
            storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "a stale drain must not advance the stored token"
        );
        assert_eq!(
            storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap(),
            Some((replacement.to_string(), "Sbase2".to_string())),
            "the replacement queue must survive for the next Sync to drain"
        );
    }

    /// A transient `folder_map` read failure during a Class-omitted Sync must
    /// fail the collection closed (retryable Status 6), NOT fall through to the
    /// unsupported-collection Status 4: a custom folder would otherwise never
    /// sync until a manual re-prime.
    #[tokio::test]
    async fn test_sync_collection_class_omitted_folder_read_failure_fails_closed() {
        let state = test_sync_state().await;
        let owner = "user@example.com";
        let device = "device-failclosed";
        // Poison the folder_map read the Class-omitted routing performs.
        sqlx::query("DROP TABLE folder_map")
            .execute(state.storage.pool())
            .await
            .unwrap();

        let coll = SyncCollection {
            sync_key: Some("0".to_string()),
            collection_id: Some("custom-mail-folder".to_string()),
            class: None,
            ..Default::default()
        };
        let ctx = SyncCtx {
            state: &state,
            username: owner,
            password: &SecretString::from("pw"),
            wbxml: &Wbxml::new(),
            as_wbxml: false,
            request_id: "test-req",
            device_id: device,
            global_window_size: None,
        };
        let resp = handle_sync_collections(&ctx, &[coll]).await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>5</Status>"),
            "a folder-map read failure must fail the collection closed: {text}"
        );
        assert!(
            !text.contains("<Status>4</Status>"),
            "it must not be misreported as an unsupported collection: {text}"
        );
    }

    /// A SYSTEM collection's class is inferable from its id alone, so a
    /// Class-omitted Sync of one must NOT touch `folder_map` and must instead
    /// reach the LIVE email handler: with the mapping table unavailable and a
    /// backend that resolves the role to an empty mailbox, the collection still
    /// succeeds with Status 1.
    #[tokio::test]
    async fn test_sync_collection_class_omitted_system_folder_ignores_folder_map() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        // The Junk role resolves to NO mailbox and the mailbox query is empty:
        // the delta scopes to nothing and succeeds with an empty window.
        async fn api(body: String) -> axum::Json<Value> {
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
                    "Mailbox/query" => {
                        json!({"accountId":"a","ids":[],"total":0,"queryState":"q0"})
                    }
                    "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[]}),
                    "Email/queryChanges" => json!({
                        "accountId": "a", "oldQueryState": "q0", "newQueryState": "q1",
                        "added": [], "removed": []
                    }),
                    _ => json!({"accountId":"a"}),
                };
                responses.push(json!([name, result, cid]));
            }
            axum::Json(json!({"methodResponses": responses, "sessionState": "s"}))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(Ctl { base: base.clone() }));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
        let owner = "user@example.com";
        let device = "device-system";
        sqlx::query("DROP TABLE folder_map")
            .execute(state.storage.pool())
            .await
            .unwrap();

        // Collection "12" is the system Junk Email folder: no Class needed.
        let coll = SyncCollection {
            sync_key: Some("0".to_string()),
            collection_id: Some("12".to_string()),
            class: None,
            ..Default::default()
        };
        let ctx = SyncCtx {
            state: &state,
            username: owner,
            password: &SecretString::from("pw"),
            wbxml: &Wbxml::new(),
            as_wbxml: false,
            request_id: "test-req",
            device_id: device,
            global_window_size: None,
        };
        let resp = handle_sync_collections(&ctx, &[coll]).await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Class>Email</Class>"),
            "a system folder must route by id, never via folder_map: {text}"
        );
        assert!(
            text.contains("<Status>1</Status>"),
            "the live email handler must answer the empty window with Status 1: {text}"
        );
    }

    /// The email delta must surface a flag (`keywords`) change that
    /// `Email/queryChanges` cannot report — it tracks only query-set
    /// membership — by diffing the live mailbox against the stored keyword
    /// baseline.
    #[tokio::test]
    async fn test_email_delta_reports_keyword_change_from_baseline() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                let email = json!({
                    "id": "m1",
                    "blobId": "b1",
                    "threadId": "t1",
                    "mailboxIds": {"mbx-inbox": true},
                    "keywords": {"$seen": true},
                    "subject": "hello",
                    "from": [{"name": "S", "email": "s@example.com"}],
                    "to": [{"name": "R", "email": "r@example.com"}],
                    "receivedAt": "2026-11-10T12:00:00Z",
                    "sentAt": "2026-11-10T12:00:00Z",
                    "size": 10,
                    "preview": "hi",
                    "hasAttachment": false
                });
                let result = match name {
                    // The membership feed is QUIET: the flag edit did not
                    // change the query set.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": [],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": ["m1"],
                        "total": 1,
                        "position": 0,
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [email],
                    }),
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        // Baseline: m1 was UNREAD. The live mailbox now reports `$seen`, so the
        // delta must emit a Change even though the query feed is silent.
        state
            .storage
            .set_email_keyword_baseline(owner, &scoped, "{\"m1\":[]}")
            .await
            .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_delta_sync(&EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        })
        .await
        .unwrap();

        assert!(
            xml.contains("<Change><ServerId>"),
            "a flag change invisible to Email/queryChanges must render a Change: {xml}"
        );
        assert!(
            !xml.contains("<Add><ServerId>"),
            "the message did not enter the mailbox, so it must not be an Add: {xml}"
        );
        // The baseline advanced to the observed keywords.
        let baseline = state
            .storage
            .get_email_keyword_baseline(owner, &scoped)
            .await
            .unwrap()
            .expect("baseline persisted after a delivered change");
        assert!(
            baseline.contains("\"$seen\""),
            "baseline must record the new keyword set: {baseline}"
        );
    }

    /// With no stored baseline, the first delta captures one WITHOUT reporting
    /// every message as an update (the client already has them from the prime).
    #[tokio::test]
    async fn test_email_delta_captures_baseline_without_reporting_updates() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": [],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": ["m1"],
                        "total": 1,
                        "position": 0,
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [{
                            "id": "m1",
                            "mailboxIds": {"mbx-inbox": true},
                            "keywords": {"$seen": true},
                        }],
                    }),
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_delta_sync(&EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        })
        .await
        .unwrap();

        assert!(
            !xml.contains("<Change><ServerId>") && !xml.contains("<Add><ServerId>"),
            "no prior baseline: the first delta must not report every message: {xml}"
        );
        let baseline = state
            .storage
            .get_email_keyword_baseline(owner, &scoped)
            .await
            .unwrap()
            .expect("the first delta captures the baseline");
        assert!(
            baseline.contains("\"m1\""),
            "baseline keyed by email id: {baseline}"
        );
    }

    /// A delivered `<Add>` must seed the flag baseline for the new message, so a
    /// flag edit before the rotating scan reaches it is still reported (the
    /// `queryChanges` feed cannot report it, and without a baseline row the
    /// first observation would be recorded as a fresh capture).
    #[tokio::test]
    async fn test_email_delta_seeds_baseline_for_delivered_add() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                let email = json!({
                    "id": "m2",
                    "blobId": "b2",
                    "threadId": "t2",
                    "mailboxIds": {"mbx-inbox": true},
                    "keywords": {"$seen": true},
                    "subject": "fresh",
                    "from": [{"name": "S", "email": "s@example.com"}],
                    "to": [{"name": "R", "email": "r@example.com"}],
                    "receivedAt": "2026-11-10T12:00:00Z",
                    "sentAt": "2026-11-10T12:00:00Z",
                    "size": 10,
                    "preview": "hi",
                    "hasAttachment": false
                });
                let result = match name {
                    // The new message entered the mailbox: it is an Add.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m2", "index": 0}],
                        "removed": [],
                    }),
                    // The rotating scan window starts past the new message, so
                    // it is never observed by the scan in this delta.
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": [],
                        "total": 0,
                        "position": 0,
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [email],
                    }),
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        // An empty baseline exists, but no row for the new message m2.
        state
            .storage
            .set_email_keyword_baseline(owner, &scoped, "{}")
            .await
            .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_delta_sync(&EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        })
        .await
        .unwrap();

        assert!(
            xml.contains("<Add><ServerId>"),
            "m2 must be delivered: {xml}"
        );
        let row = state
            .storage
            .get_email_keyword(owner, &scoped, "m2")
            .await
            .unwrap();
        assert_eq!(
            row,
            Some(vec!["$seen".to_string()]),
            "a delivered Add must seed the flag baseline for the new message"
        );
    }

    /// The seed written for a delivered `<Add>` must WIN over the older scan
    /// snapshot: the scan captures its page's keywords before the response is
    /// rendered, so a message that is BOTH in the scan window and delivered as
    /// an Add would otherwise have its fresh seed overwritten by the stale
    /// snapshot, forcing a duplicate flag `<Change>` on the next delta.
    #[tokio::test]
    async fn test_email_delta_add_seed_wins_over_stale_scan_snapshot() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    // The new message entered the mailbox: it is an Add.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m2", "index": 0}],
                        "removed": [],
                    }),
                    // The rotating scan window ALSO observes m2.
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": ["m2"],
                        "total": 1,
                        "position": 0,
                    }),
                    "Email/get" => {
                        // The scan uses a `#ids` back-reference; the Add render
                        // uses an explicit `ids` array. The scan snapshot reports
                        // m2 as flag-less (captured before the fresh flags),
                        // while the render sees the current `$seen`.
                        let is_scan = args.get("#ids").is_some();
                        let keywords = if is_scan {
                            json!({})
                        } else {
                            json!({"$seen": true})
                        };
                        json!({
                            "accountId": "a",
                            "state": "S1",
                            "list": [{
                                "id": "m2",
                                "blobId": "b2",
                                "threadId": "t2",
                                "mailboxIds": {"mbx-inbox": true},
                                "keywords": keywords,
                                "subject": "fresh",
                                "from": [{"name": "S", "email": "s@example.com"}],
                                "to": [{"name": "R", "email": "r@example.com"}],
                                "receivedAt": "2026-11-10T12:00:00Z",
                                "sentAt": "2026-11-10T12:00:00Z",
                                "size": 10,
                                "preview": "hi",
                                "hasAttachment": false
                            }],
                        })
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        // A baseline exists for m2 that DIFFERS from the scan's snapshot (so the
        // scan produces an upsert that would clobber the fresh seed).
        state
            .storage
            .upsert_email_keyword(owner, &scoped, "m2", &["$flagged".to_string()])
            .await
            .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_delta_sync(&EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        })
        .await
        .unwrap();

        assert!(
            xml.contains("<Add><ServerId>"),
            "m2 must be delivered as an Add: {xml}"
        );
        // The delivered Add's fresh seed must survive the stale scan snapshot.
        let row = state
            .storage
            .get_email_keyword(owner, &scoped, "m2")
            .await
            .unwrap();
        assert_eq!(
            row,
            Some(vec!["$seen".to_string()]),
            "the delivered Add's seed must win over the older scan snapshot"
        );
    }

    /// A failed baseline SEED for a delivered `<Add>` must fail the whole delta
    /// closed (Status 5) with the stored token untouched and no overflow queue,
    /// so the next Sync re-derives and re-delivers the same Add. Acknowledging
    /// the Add without its baseline would let the rotating scan record the
    /// message's keywords as a first observation (no `<Change>`), leaving the
    /// client's flags stale.
    #[tokio::test]
    async fn test_email_delta_add_seed_failure_fails_closed() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    // The new message entered the mailbox: it is an Add.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m2", "index": 0}],
                        "removed": [],
                    }),
                    // Empty live mailbox → the rotating scan finds nothing.
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": [],
                        "total": 0,
                        "position": 0,
                    }),
                    "Email/get" => json!({
                        "accountId": "a",
                        "state": "S1",
                        "list": [{
                            "id": "m2",
                            "blobId": "b2",
                            "threadId": "t2",
                            "mailboxIds": {"mbx-inbox": true},
                            "keywords": {"$seen": true},
                            "subject": "fresh",
                            "from": [],
                            "to": [],
                            "receivedAt": "2026-11-10T12:00:00Z",
                            "sentAt": "2026-11-10T12:00:00Z",
                            "size": 10,
                            "preview": "hi",
                            "hasAttachment": false
                        }],
                    }),
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        // Poison the baseline seed write so the delivered Add's seed fails.
        sqlx::query(
            "CREATE TRIGGER poison_kw BEFORE INSERT ON email_keyword_baseline \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let ctx = EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        };

        let result = handle_email_delta_sync(&ctx).await;
        assert!(
            result.is_err(),
            "an Add whose baseline seed failed must not be acknowledged: {result:?}"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "the stored sync key/token must be untouched on the seed-failure path"
        );
        assert!(
            state
                .storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "no queue may be left behind when the seed failed"
        );

        // Storage recovers: the same delta now delivers the Add AND seeds it.
        sqlx::query("DROP TRIGGER poison_kw")
            .execute(state.storage.pool())
            .await
            .unwrap();
        let xml = handle_email_delta_sync(&ctx).await.unwrap();
        assert!(
            xml.contains("<Add><ServerId>"),
            "m2 must be delivered: {xml}"
        );
        assert_eq!(
            state
                .storage
                .get_email_keyword(owner, &scoped, "m2")
                .await
                .unwrap(),
            Some(vec!["$seen".to_string()]),
            "the retry must seed the baseline for the delivered Add"
        );
    }

    /// A transient `Email/get` failure for a queued created/changed op must fail
    /// the delta closed (Status 5) with the stored token untouched — NOT be
    /// treated as a vanished item that is silently dropped. Otherwise a
    /// transient backend error loses the email change permanently.
    #[tokio::test]
    async fn test_email_delta_fetch_error_fails_closed_not_vanished() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            // A transient backend error on the Email/get (the fetch that renders
            // the queued op). Return a 500 so `get_emails` errors.
            let has_get = req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .map(|calls| {
                    calls
                        .iter()
                        .any(|c| c.get(0).and_then(|v| v.as_str()) == Some("Email/get"))
                })
                .unwrap_or(false);
            if has_get {
                return axum::response::Response::builder()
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
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m2", "index": 0}],
                        "removed": [],
                    }),
                    "Email/query" => json!({
                        "accountId": "a",
                        "queryState": "S1",
                        "ids": [],
                        "total": 0,
                        "position": 0,
                    }),
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let ctx = EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        };

        let result = handle_email_delta_sync(&ctx).await;
        assert!(
            result.is_err(),
            "a transient Email/get failure must not be treated as a vanished item: {result:?}"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "the stored sync key/token must be untouched on the fetch-failure path"
        );
        assert!(
            state
                .storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "no queue may be left behind when the fetch failed"
        );
    }

    /// A FAILED baseline read must not be treated as a missing row: doing so
    /// would record the new keywords as a fresh capture and swallow the flag
    /// change. The scan must stop and HOLD its rotating position so the next
    /// sweep re-reads the same window.
    #[tokio::test]
    async fn test_email_keyword_scan_holds_position_on_baseline_read_error() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    // Quiet membership feed: the only change source is the scan.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": [],
                    }),
                    // One id per page, far more pages than the scan bound.
                    "Email/query" => {
                        let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                        last_query_ids = vec![format!("m{position}")];
                        json!({
                            "accountId": "a",
                            "queryState": "S1",
                            "ids": last_query_ids,
                            "total": 100_000,
                            "position": position,
                        })
                    }
                    "Email/get" => {
                        let list: Vec<Value> = last_query_ids
                            .iter()
                            .map(|id| json!({"id": id, "keywords": {}}))
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();
        // Seed the FIRST scan page's row with a BLOB value. SQLite keeps BLOBs
        // as BLOBs even in a TEXT-affinity column, so the typed `String` decode
        // in `get_email_keyword` FAILS — exercising the read-error path — while
        // writes to any other row still succeed.
        sqlx::query(
            "INSERT INTO email_keyword_baseline (owner, collection_id, email_id, keywords_json) \
             VALUES (?1, ?2, 'm0', x'00ff')",
        )
        .bind(owner)
        .bind(&scoped)
        .execute(state.storage.pool())
        .await
        .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let _ = handle_email_delta_sync(&EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        })
        .await
        .unwrap();

        // The failed read holds the position at the start of the affected page
        // (0) instead of sweeping the whole bounded window past it.
        let position = state
            .storage
            .get_email_keyword_scan_position(owner, &scoped)
            .await
            .unwrap();
        assert_eq!(
            position, 0,
            "a failed baseline read must hold the rotating scan position"
        );
    }

    /// A FAILED sync-token write must fail the delta closed AND must not advance
    /// the flag baseline. If the token write failed silently while the baseline
    /// advanced, a later `Email/queryChanges` from the stale stored token would
    /// not re-report a flag-only `<Change>` (the feed reports membership only),
    /// so the client would never learn about that edit. The delta must return an
    /// error with the stored token untouched, and the baseline row (observed by
    /// the scan) must NOT have been persisted.
    #[tokio::test]
    async fn test_email_delta_token_write_failure_does_not_advance_baseline() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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
            let mut last_query_ids: Vec<String> = Vec::new();
            for call in req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    // Quiet membership feed: the only change source is the scan.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": [],
                    }),
                    // A single live message so the scan observes (and would
                    // persist) a baseline row.
                    "Email/query" => {
                        last_query_ids = vec!["m0".to_string()];
                        json!({
                            "accountId": "a",
                            "queryState": "S1",
                            "ids": last_query_ids,
                            "total": 1,
                            "position": 0,
                        })
                    }
                    "Email/get" => {
                        let list: Vec<Value> = last_query_ids
                            .iter()
                            .map(|id| json!({"id": id, "keywords": {"$seen": true}}))
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();

        // Poison the sync-token write so the token commit fails.
        sqlx::query(
            "CREATE TRIGGER poison_sync_key BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let ctx = EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 512,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        };

        let result = handle_email_delta_sync(&ctx).await;
        assert!(
            result.is_err(),
            "a failed token write must not be acknowledged: {result:?}"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "the stored sync key/token must be untouched on the token-failure path"
        );
        assert!(
            state
                .storage
                .get_email_keyword(owner, &scoped, "m0")
                .await
                .unwrap()
                .is_none(),
            "the flag baseline must NOT advance when the token write failed"
        );

        // Storage recovers: the same delta commits the token AND the baseline.
        sqlx::query("DROP TRIGGER poison_sync_key")
            .execute(state.storage.pool())
            .await
            .unwrap();
        let xml = handle_email_delta_sync(&ctx)
            .await
            .expect("the delta must succeed once storage recovers");
        assert!(
            xml.contains("<Status>1</Status>"),
            "the recovered delta acknowledges the window: {xml}"
        );
        assert_eq!(
            state
                .storage
                .get_email_keyword(owner, &scoped, "m0")
                .await
                .unwrap(),
            Some(vec!["$seen".to_string()]),
            "the recovered delta persists the baseline row"
        );
    }

    /// A CLIPPED delta window (one that queues a remainder) commits the
    /// overflow queue AND the response key in ONE transaction. If that write
    /// fails, BOTH roll back and the delta refuses to acknowledge the window
    /// (retryable error): the stored key stays at the pre-delta state, so a
    /// retry re-derives the delivered ops from the unchanged token rather than
    /// draining a queue whose `base_state` already sits past them (losing the
    /// window's `deliver` ops, which are not queued).
    #[tokio::test]
    async fn test_email_delta_clipped_write_failure_rolls_back_queue_and_key() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    // Two arrivals so a window of 1 leaves a non-empty remainder
                    // and drives the CLIPPED branch.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [{"id": "m1", "index": 0}, {"id": "m2", "index": 1}],
                        "removed": [],
                    }),
                    // The scan's page: one live message m0 (never delivered by
                    // the membership feed), so the scan produces an upsert the
                    // clipped branch would otherwise persist.
                    "Email/query" => {
                        json!({"accountId": "a", "queryState": "S1", "ids": ["m0"], "total": 1, "position": 0})
                    }
                    "Email/get" => {
                        if args.get("#ids").is_some() {
                            // Back-referenced scan get: return the keyword row.
                            json!({"accountId": "a", "state": "S1", "list": [{"id": "m0", "keywords": {"$seen": true}}]})
                        } else {
                            let ids = args
                                .get("ids")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let list: Vec<Value> = ids
                                .iter()
                                .filter_map(|id| id.as_str())
                                .map(|id| {
                                    json!({
                                        "id": id,
                                        "blobId": format!("b-{id}"),
                                        "threadId": format!("t-{id}"),
                                        "mailboxIds": {"mbx-inbox": true},
                                        "keywords": {},
                                        "subject": "hello",
                                        "from": [],
                                        "to": [],
                                        "receivedAt": "2026-11-10T12:00:00Z",
                                        "sentAt": "2026-11-10T12:00:00Z",
                                        "size": 10,
                                        "preview": "hi",
                                        "hasAttachment": false
                                    })
                                })
                                .collect();
                            json!({"accountId": "a", "state": "S1", "list": list})
                        }
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_sync_key(owner, &scoped, "oldkey", Some("S0"))
            .await
            .unwrap();

        // Poison ONLY the sync-token write. The overflow-queue write (a
        // different table) must still succeed so the branch is reached with a
        // durable remainder.
        sqlx::query(
            "CREATE TRIGGER poison_sync_key BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let ctx = EmailSyncCtx {
            state: &state,
            jmap: &jmap,
            account_id: "a",
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            window: 1,
            options: &options,
            conversation_mode: false,
            mailbox_id: None,
            delta_mailbox_id: Some("mbx-inbox"),
        };

        let result = handle_email_delta_sync(&ctx).await;
        assert!(
            result.is_err(),
            "a failed atomic queue+key write must refuse to acknowledge the clipped window"
        );
        assert_eq!(
            state.storage.get_sync_key(owner, &scoped).await.unwrap(),
            Some(("oldkey".to_string(), Some("S0".to_string()))),
            "the stored token must be untouched when its write failed"
        );
        assert!(
            state
                .storage
                .get_email_sync_pending(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "the queue write must roll back together with the failed key write"
        );
        assert!(
            state
                .storage
                .get_email_keyword(owner, &scoped, "m0")
                .await
                .unwrap()
                .is_none(),
            "the flag baseline must NOT advance when the window was not acknowledged"
        );
        // The delivered `<Add>` (m1) staged a rendered keyword seed; it is written
        // in the SAME transaction as the queue+key, so the failed write must roll
        // it back too. Were it written eagerly, the retry's scan would find the
        // baseline already at the live keywords and suppress the `<Change>` the
        // client still needs.
        assert!(
            state
                .storage
                .get_email_keyword(owner, &scoped, "m1")
                .await
                .unwrap()
                .is_none(),
            "a delivered op's rendered keyword seed must roll back with the failed window"
        );
    }

    /// The per-delta flag scan must be BOUNDED: it walks at most
    /// `KEYWORD_SCAN_MAX_PAGES` pages per delta from a rotating position and
    /// persists where it stopped, so a delta never pays O(mailbox) in JMAP
    /// calls even on a huge mailbox.
    #[tokio::test]
    async fn test_email_keyword_scan_is_bounded_and_rotates_position() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            positions: std::sync::Arc<tokio::sync::Mutex<Vec<u64>>>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut responses = Vec::new();
            // The scan issues `Email/get` with a `#ids` back-reference to the
            // preceding `Email/query`; the stub resolves it by remembering the
            // ids that query returned.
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
                    // Quiet membership feed EXCEPT a departure, so the test can
                    // assert the departing id's baseline row is pruned.
                    "Email/queryChanges" => json!({
                        "accountId": "a",
                        "oldQueryState": "S0",
                        "newQueryState": "S1",
                        "added": [],
                        "removed": ["gone-1"],
                    }),
                    "Email/query" => {
                        // Only the flag scan issues Email/query here (the delta
                        // never renders bodies for a change). Record the
                        // requested position so the test can assert the sweep
                        // advances in bounded steps.
                        let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                        ctl.positions.lock().await.push(position);
                        last_query_ids = (0..500).map(|i| format!("m{}", position + i)).collect();
                        json!({
                            "accountId": "a",
                            "queryState": "S1",
                            "ids": last_query_ids,
                            "total": 100_000,
                            "position": position,
                        })
                    }
                    "Email/get" => {
                        let list: Vec<Value> = last_query_ids
                            .iter()
                            .map(|id| json!({"id": id, "keywords": {}}))
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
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

        let positions = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl {
            base: base.clone(),
            positions: positions.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();

        // Seed a baseline row for a message that has since left the mailbox; a
        // delta that reports it as `removed` must prune the row.
        state
            .storage
            .upsert_email_keyword(owner, &scoped, "gone-1", &["$seen".to_string()])
            .await
            .unwrap();

        async fn run_delta(
            state: &Arc<AppState>,
            jmap: &Arc<JmapClient>,
            scoped: &str,
            key: &str,
            owner: &str,
            password: &SecretString,
            options: &crate::eas_sync_options::EasSyncCollectionOptions,
        ) {
            state
                .storage
                .set_sync_key(owner, scoped, key, Some("S0"))
                .await
                .unwrap();
            handle_email_delta_sync(&EmailSyncCtx {
                state,
                jmap,
                account_id: "a",
                username: owner,
                password,
                collection_id: "2",
                state_collection_id: scoped,
                window: 512,
                options,
                conversation_mode: false,
                mailbox_id: None,
                delta_mailbox_id: Some("mbx-inbox"),
            })
            .await
            .unwrap();
        }

        run_delta(&state, &jmap, &scoped, "key-1", owner, &password, &options).await;
        let first = positions.lock().await.clone();
        assert_eq!(
            first.len() as u32,
            KEYWORD_SCAN_MAX_PAGES,
            "one delta must issue exactly the bounded number of scan pages: {first:?}"
        );
        assert_eq!(
            first.first().copied(),
            Some(0),
            "the first delta starts the sweep at the top: {first:?}"
        );
        // The sweep advanced by one page per query and stopped at the bound.
        for (i, p) in first.iter().enumerate() {
            assert_eq!(
                *p,
                (i as u64) * KEYWORD_SCAN_PAGE,
                "contiguous paging: {first:?}"
            );
        }
        let stopped = state
            .storage
            .get_email_keyword_scan_position(owner, &scoped)
            .await
            .unwrap();
        assert_eq!(
            stopped,
            KEYWORD_SCAN_MAX_PAGES as u64 * KEYWORD_SCAN_PAGE,
            "the next sweep resumes where this one stopped"
        );

        // The next delta resumes from the stored position instead of restarting.
        positions.lock().await.clear();
        run_delta(&state, &jmap, &scoped, "key-2", owner, &password, &options).await;
        let second = positions.lock().await.clone();
        assert_eq!(
            second.first().copied(),
            Some(stopped),
            "the second delta resumes the rotating sweep: {second:?}"
        );
        assert_eq!(
            second.len() as u32,
            KEYWORD_SCAN_MAX_PAGES,
            "each delta stays bounded: {second:?}"
        );

        // A message the feed reported as leaving the mailbox has its baseline
        // row pruned (it can never be observed by a later scan page).
        assert!(
            state
                .storage
                .get_email_keyword(owner, &scoped, "gone-1")
                .await
                .unwrap()
                .is_none(),
            "a departing message's baseline row must be pruned"
        );
    }

    /// When the sweep exhausts `KEYWORD_SCAN_MAX_PAGES` with more entries still
    /// pending, it stopped before the mailbox end, so the outcome must be marked
    /// `deferred` — otherwise the EWS caller reports `IncludesLastItemInRange=true`
    /// and the client never re-syncs to learn of a flag edit on the unvisited
    /// tail (the update is only delayed until a later delta, never lost).
    #[tokio::test]
    async fn test_email_keyword_scan_marks_page_cap_exit_deferred() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        // Every page reports a FULL page (`more == true`) with a large `total`,
        // so the sweep always exits by exhausting the page budget.
        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Email/query" => {
                        let position = args.get("position").and_then(|v| v.as_u64()).unwrap_or(0);
                        last_query_ids = (0..KEYWORD_SCAN_PAGE)
                            .map(|i| format!("m{}", position + i))
                            .collect();
                        json!({
                            "accountId": "a",
                            "queryState": "S1",
                            "ids": last_query_ids,
                            "total": 100_000,
                            "position": position,
                        })
                    }
                    "Email/get" => {
                        let list: Vec<Value> = last_query_ids
                            .iter()
                            .map(|id| json!({"id": id, "keywords": {}}))
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let mut ops: Vec<PendingEmailOp> = Vec::new();
        let outcome = scan_email_keyword_changes(
            &KeywordScanCtx {
                state: &state,
                jmap: &jmap,
                account_id: "a",
                mailbox_id: "mbx-inbox",
                username: owner,
                password: &password,
                state_collection_id: &scoped,
            },
            &HashSet::new(),
            &mut ops,
            None,
        )
        .await;
        assert!(
            outcome.deferred,
            "a sweep that exhausts the page budget with entries pending must be deferred"
        );
        assert_eq!(
            outcome.position,
            u64::from(KEYWORD_SCAN_MAX_PAGES) * KEYWORD_SCAN_PAGE,
            "the rotating position must advance to the page-cap boundary for the next sweep"
        );
    }

    /// A caller-supplied change budget (`max_ops`, the EWS `MaxChangesReturned`
    /// remainder) must cap the flag scan's `<Change>` emission and HOLD the
    /// rotating position so the deferred edits remain discoverable, setting
    /// `deferred` so the caller can tell the client to sync again. The scan's own
    /// `KEYWORD_SCAN_MAX_PAGES` bound does not apply to a budget that trips first.
    #[tokio::test]
    async fn test_email_keyword_scan_defers_excess_changes_and_holds_position() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "Email/query" => {
                        // Three messages, all with a CHANGED flag set (baseline
                        // seeded empty below), so every one would emit a `<Change>`
                        // without a budget.
                        last_query_ids = vec!["m1".into(), "m2".into(), "m3".into()];
                        json!({
                            "accountId": "a",
                            "queryState": "S1",
                            "ids": last_query_ids,
                            "total": 3,
                            "position": 0,
                        })
                    }
                    "Email/get" => {
                        let list: Vec<Value> = last_query_ids
                            .iter()
                            .map(|id| json!({"id": id, "keywords": {"$seen": true}}))
                            .collect();
                        json!({"accountId": "a", "state": "S1", "list": list})
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        // Seed empty baselines so all three ids are "changed" (they are `$seen`
        // live).
        for id in ["m1", "m2", "m3"] {
            state
                .storage
                .upsert_email_keyword(owner, &scoped, id, &[])
                .await
                .unwrap();
        }

        // Budget of 1: only the first changed id may be emitted; the cursor holds
        // at the page start (0) so the rest stay discoverable.
        let mut ops: Vec<PendingEmailOp> = Vec::new();
        let outcome = scan_email_keyword_changes(
            &KeywordScanCtx {
                state: &state,
                jmap: &jmap,
                account_id: "a",
                mailbox_id: "mbx-inbox",
                username: owner,
                password: &password,
                state_collection_id: &scoped,
            },
            &HashSet::new(),
            &mut ops,
            Some(1),
        )
        .await;
        let changes = ops.iter().filter(|o| !o.is_delete()).count();
        assert_eq!(changes, 1, "the budget must cap emitted flag changes");
        assert!(
            outcome.deferred,
            "a spent budget must mark the scan deferred"
        );
        assert_eq!(
            outcome.position, 0,
            "the held cursor must stay at the page start so the deferred edits re-emit"
        );
        // Only the emitted id's baseline may advance; the deferred ids must NOT be
        // recorded, or their change would be swallowed on the next sweep (the scan
        // returns the rows for the caller to persist only after delivery).
        assert_eq!(
            outcome.upserts.len(),
            1,
            "only the emitted id's baseline may advance: {:?}",
            outcome.upserts
        );
        assert_eq!(outcome.upserts[0].0, "m1");
        assert!(
            outcome.upserts[0].1.contains(&"$seen".to_string()),
            "the emitted id's baseline must record the new keywords"
        );
    }

    #[test]
    fn test_route_email_sync_keys_off_cursor_presence() {
        // SyncKey "0" always primes from scratch, even with a leftover cursor.
        assert_eq!(route_email_sync("0", false), EmailSyncRoute::Initial);
        assert_eq!(route_email_sync("0", true), EmailSyncRoute::Initial);
        // A non-zero key issued by a clipped initial window must RESUME the
        // initial sync — routing it to the delta path would permanently
        // truncate the mailbox at one window.
        assert_eq!(
            route_email_sync("key-1", true),
            EmailSyncRoute::InitialContinuation
        );
        // No cursor: a non-zero key is a steady-state delta Sync.
        assert_eq!(route_email_sync("key-1", false), EmailSyncRoute::Delta);
    }

    #[test]
    fn test_count_sync_commands_ignores_response_echoes() {
        // MS-ASCMD §2.2.3.199: the window bounds changed items the server
        // returns; the <Responses> echoes of the client's own mutations
        // (§2.2.3.154) are acknowledgments and must not consume budget.
        assert_eq!(
            count_sync_commands(
                "<Collection><Status>1</Status><Responses><Add><ClientId>c1</ClientId><ServerId>s1</ServerId><Status>1</Status></Add><Change><ServerId>s2</ServerId><Status>1</Status></Change></Responses><Commands><Add>x</Add></Commands></Collection>"
            ),
            1
        );
        // Responses without any Commands section contribute nothing.
        assert_eq!(
            count_sync_commands(
                "<Collection><Status>1</Status><Responses><Delete><ServerId>s3</ServerId><Status>1</Status></Delete></Responses></Collection>"
            ),
            0
        );
    }

    #[test]
    fn test_parse_request_window_size_clamps_legacy_path() {
        // The legacy single-collection fallback path shares the spec rule:
        // 0 and >512 are interpreted as 512 (MS-ASCMD §2.2.3.199).
        let mut query = HashMap::new();
        query.insert("Cmd".to_string(), "Sync".to_string());
        let headers = HeaderMap::new();

        let req = parse_request(
            &query,
            r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class><WindowSize>0</WindowSize></Collection></Collections></Sync>"#,
            &headers,
        );
        assert_eq!(req.window_size, Some(512), "0 must be interpreted as 512");

        let req = parse_request(
            &query,
            r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class><WindowSize>600</WindowSize></Collection></Collections></Sync>"#,
            &headers,
        );
        assert_eq!(
            req.window_size,
            Some(512),
            ">512 must be interpreted as 512"
        );

        let req = parse_request(
            &query,
            r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class><WindowSize>25</WindowSize></Collection></Collections></Sync>"#,
            &headers,
        );
        assert_eq!(req.window_size, Some(25), "in-range values pass through");

        let req = parse_request(
            &query,
            r#"<Sync xmlns="AirSync:"><Collections><Collection><SyncKey>0</SyncKey><CollectionId>7</CollectionId><Class>Tasks</Class></Collection></Collections></Sync>"#,
            &headers,
        );
        assert_eq!(req.window_size, None, "absent WindowSize stays absent");
    }

    #[tokio::test]
    async fn test_local_content_sync_initial_windows_across_requests() {
        let state = test_sync_state().await;
        let user = "window-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 250).await;

        // Window 100 over 250 tasks: 100 Adds + MoreAvailable.
        let coll = tasks_collection("0", Some(100));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "first window: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 100, "first window: {xml}");
        assert!(xml.contains("<MoreAvailable/>"), "first window: {xml}");
        assert!(
            xml.contains("<Commands>"),
            "server changes must be wrapped in <Commands>: {xml}"
        );
        let key1 = first_sync_key(&xml);

        // Follow-up: the cursor resumes at task-100, delivering the next 100.
        let coll = tasks_collection(&key1, Some(100));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key1,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "second window: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 100, "second window: {xml}");
        assert!(xml.contains("<MoreAvailable/>"), "second window: {xml}");
        assert!(
            !xml.contains("task-099<"),
            "second window must not redeliver first-window items: {xml}"
        );
        let key2 = first_sync_key(&xml);

        // Third window: the remaining 50, no MoreAvailable.
        let coll = tasks_collection(&key2, Some(100));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key2,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "third window: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 50, "third window: {xml}");
        assert!(
            !xml.contains("<MoreAvailable/>"),
            "third window must close the sync: {xml}"
        );
        let key3 = first_sync_key(&xml);

        // Fourth: a steady-state delta with nothing new — empty Commands.
        let coll = tasks_collection(&key3, Some(100));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key3,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "steady state: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 0, "steady state: {xml}");
        assert!(!xml.contains("<MoreAvailable/>"), "steady state: {xml}");
    }

    #[tokio::test]
    async fn test_local_content_sync_continuation_preserves_journal_changes() {
        // The exact regression under review: while a windowed initial sync
        // paginates, mutations of ALREADY-DELIVERED items land in the journal
        // above the sync's base position. Continuation windows must keep the
        // stored watermark at that base (not jump it to the current head) so
        // the delta after the cursor drains delivers the modify/delete —
        // otherwise the journal pruner erases those rows for good and the
        // client keeps a deleted task forever.
        let state = test_sync_state().await;
        let user = "continuation-journal@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 5).await;

        // Window 1 of 2: delivers task-000 and task-001, clips.
        let coll = tasks_collection("0", Some(2));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "window 1: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 2, "window 1: {xml}");
        assert!(xml.contains("<MoreAvailable/>"), "window 1: {xml}");
        let key1 = first_sync_key(&xml);

        // Mid-pagination mutations, all journaled above the sync's base:
        // * task-001 was DELIVERED in window 1 and is now deleted — the
        //   client must see a <Delete> eventually.
        // * task-002 is modified before its window delivers it — the client
        //   must see the new subject in window 2.
        // * task-000a sorts before the keyset cursor, so no continuation
        //   window can ever deliver it; only the journal delta can.
        state
            .storage
            .delete_task(user, "task-001")
            .await
            .expect("delete task-001");
        state
            .storage
            .upsert_task(
                user,
                "task-002",
                &crate::storage::TaskFields {
                    subject: Some("Task 2 MODIFIED MID-SYNC"),
                    importance: Some(1),
                    caldav_href: None,
                    etag: None,
                    uid: None,
                    ..Default::default()
                },
            )
            .await
            .expect("modify task-002");
        state
            .storage
            .upsert_task(
                user,
                "task-000a",
                &crate::storage::TaskFields {
                    subject: Some("Created mid-sync"),
                    importance: Some(1),
                    caldav_href: None,
                    etag: None,
                    uid: None,
                    ..Default::default()
                },
            )
            .await
            .expect("create task-000a");

        // Window 2: continues the keyset live set strictly after task-001.
        // task-001 is gone from the live set and task-000a sorts before the
        // cursor, so this window delivers exactly task-002 and task-003.
        let coll = tasks_collection(&key1, Some(2));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key1,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "window 2: {xml}");
        assert!(
            !xml.contains("task-001<"),
            "deleted task-001 must not be re-delivered: {xml}"
        );
        assert!(
            !xml.contains("task-000a"),
            "item below the keyset cursor must wait for the delta: {xml}"
        );
        let key2 = first_sync_key(&xml);
        assert_eq!(
            state
                .storage
                .get_local_sync_cursor(user, &state_coll)
                .await
                .expect("cursor read"),
            Some(("task-003".to_string(), 5)),
            "cursor must advance to the last delivered key and carry the base seq"
        );

        // Window 3: the last live item, closing the initial sync.
        let coll = tasks_collection(&key2, Some(2));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key2,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "window 3: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 1, "window 3: {xml}");
        assert!(!xml.contains("<MoreAvailable/>"), "window 3: {xml}");
        let key3 = first_sync_key(&xml);
        assert_eq!(
            state
                .storage
                .get_local_sync_cursor(user, &state_coll)
                .await
                .expect("cursor read"),
            None,
            "the initial sync must drop its cursor when the live set drains"
        );

        // The first delta after the drain walks from base_seq. It must
        // deliver the mid-pagination delete (task-001 was already shown to
        // the client) and the creation below the keyset cursor; the
        // modified task-002 was already delivered by window 2's live-set
        // read and is re-delivered as a harmless duplicate Add.
        let coll = tasks_collection(&key3, None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key3,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "delta: {xml}");
        assert!(
            xml.contains("<Delete><ServerId>task-001</ServerId></Delete>"),
            "the mid-pagination delete must be delta-delivered: {xml}"
        );
        assert!(
            xml.contains("MODIFIED MID-SYNC"),
            "the mid-pagination modify must be delta-delivered: {xml}"
        );
        assert!(
            xml.contains("task-000a"),
            "an item created below the keyset cursor must be delta-delivered: {xml}"
        );
        assert_eq!(
            xml.matches("<Add>").count(),
            2,
            "exactly the two live additions (modified task-002 and task-000a) may appear: {xml}"
        );
    }

    #[tokio::test]
    async fn test_local_content_sync_reprime_with_key_zero_restarts_from_beginning() {
        // A client that re-primes with SyncKey "0" (Status 3 recovery,
        // re-provisioning, account reset) must never inherit the cursor of
        // the sync it abandoned: it restarts from the first item, not from
        // the old resume position.
        let state = test_sync_state().await;
        let user = "reprime-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 4).await;

        // Window 1 of 2 clips and leaves a cursor at task-001.
        let coll = tasks_collection("0", Some(2));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert_eq!(xml.matches("<Add>").count(), 2, "window 1: {xml}");
        assert!(
            state
                .storage
                .get_local_sync_cursor(user, &state_coll)
                .await
                .expect("cursor read")
                .is_some(),
            "clipped window must leave a cursor"
        );

        // Re-prime: the SAME key "0" must discard the cursor and start over.
        let coll = tasks_collection("0", Some(2));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("task-000"), "re-prime restarts at zero: {xml}");
        assert!(
            xml.contains("task-001"),
            "re-prime must not skip already-delivered items: {xml}"
        );
        let key = first_sync_key(&xml);
        assert_eq!(
            state
                .storage
                .get_local_sync_cursor(user, &state_coll)
                .await
                .expect("cursor read"),
            Some(("task-001".to_string(), 4)),
            "the fresh initial sync owns the cursor again"
        );

        // The follow-up Sync with the re-issued key continues the new
        // initial sync (not a delta): the next two items.
        let coll = tasks_collection(&key, Some(2));
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("task-002"), "continuation: {xml}");
        assert!(xml.contains("task-003"), "continuation: {xml}");
        assert!(
            !xml.contains("task-000<"),
            "continuation must not re-deliver already-delivered items: {xml}"
        );
    }

    #[tokio::test]
    async fn test_local_content_sync_delta_delivers_journal_changes() {
        let state = test_sync_state().await;
        let user = "delta-window-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 2).await;

        let coll = tasks_collection("0", None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert_eq!(xml.matches("<Add>").count(), 2, "initial: {xml}");
        assert!(!xml.contains("<MoreAvailable/>"), "initial: {xml}");
        let key = first_sync_key(&xml);

        // A new task lands (journal 'upsert') and one is removed ('delete').
        state
            .storage
            .upsert_task(
                user,
                "task-new",
                &crate::storage::TaskFields {
                    subject: Some("New task"),
                    importance: Some(1),
                    sensitivity: Some(0),
                    start_date: None,
                    due_date: None,
                    utc_start_date: None,
                    utc_due_date: None,
                    complete: 0,
                    date_completed: None,
                    reminder_set: 0,
                    reminder_time: None,
                    categories: None,
                    body: None,
                    caldav_href: None,
                    etag: None,
                    uid: None,
                },
            )
            .await
            .expect("journal upsert");
        state
            .storage
            .delete_task(user, "task-001")
            .await
            .expect("journal delete");

        let coll = tasks_collection(&key, None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "delta: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 1, "delta adds: {xml}");
        assert_eq!(xml.matches("<Delete>").count(), 1, "delta deletes: {xml}");
        assert!(
            xml.contains("task-new"),
            "delta must deliver the new task: {xml}"
        );
        assert!(
            !xml.contains("task-000"),
            "delta must not redeliver unchanged items: {xml}"
        );
        assert!(!xml.contains("<MoreAvailable/>"), "delta: {xml}");
    }

    #[tokio::test]
    async fn test_local_content_sync_invalid_key_returns_status_3() {
        let state = test_sync_state().await;
        let user = "stale-key-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 1).await;

        let coll = tasks_collection("0", None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert_eq!(xml.matches("<Add>").count(), 1, "initial: {xml}");

        // A key that was never issued must force re-priming (Status 3).
        let coll = tasks_collection("bogus-key", None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "bogus-key",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(
            xml.contains("<Status>3</Status>"),
            "stale key must answer Status 3: {xml}"
        );
        assert!(xml.contains("<SyncKey>0</SyncKey>"), "Status 3: {xml}");
    }

    /// §16: a device resuming from a `seq:` watermark below the pruned journal
    /// floor can no longer reconstruct its delta. The SyncKey still matches
    /// (the device is not lying about its identity), but the stored window is
    /// gone — the collection must answer Status 3 with SyncKey 0 so the client
    /// does a clean full resync instead of silently accepting a re-keyed gap.
    ///
    /// The staleness is produced through the real storage path: the device's
    /// watermark is a provider-state token (opaque to the floor scan, as a
    /// calendar collection's JMAP `query_state` is), so another device's
    /// higher watermark lets pruning advance past it.
    #[tokio::test]
    async fn test_local_content_sync_stale_watermark_forces_status_3() {
        let state = test_sync_state().await;
        let user = "stale-wm-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 5).await;

        // The device primes and consumes the journal up to the current head,
        // but its token is a provider state the floor scan cannot read.
        let head = state.storage.get_latest_change_seq().await.unwrap_or(0);
        state
            .storage
            .set_sync_key(
                user,
                &state_coll,
                "stale-key",
                Some("opaque-provider-state"),
            )
            .await
            .expect("store opaque watermark");
        state
            .storage
            .set_journal_watermark(user, &state_coll, head)
            .await
            .expect("store column watermark");
        assert!(head > 0, "seeding must have journaled changes");

        // A second device whose watermark the scan can read at a high position
        // lets the pruner floor the journal above this device's token.
        state
            .storage
            .set_sync_key(user, "7::other-device", "other-key", Some("seq:999"))
            .await
            .expect("store higher watermark");
        state
            .storage
            .prune_change_journal(user)
            .await
            .expect("prune");
        assert!(
            state
                .storage
                .journal_window_stale(user, 0)
                .await
                .expect("stale check"),
            "the pruned floor must exceed the device's effective watermark"
        );

        // The key still matches, but the window is stale: Status 3, SyncKey 0.
        let coll = tasks_collection("stale-key", None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "stale-key",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(
            xml.contains("<Status>3</Status>"),
            "stale watermark must force a full resync: {xml}"
        );
        assert!(
            xml.contains("<SyncKey>0</SyncKey>"),
            "Status 3 must carry SyncKey 0: {xml}"
        );
        assert_eq!(
            xml.matches("<Add>").count(),
            0,
            "no delta may be delivered across the gap: {xml}"
        );

        // Re-priming with SyncKey 0 delivers the full live set cleanly.
        let coll = tasks_collection("0", None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "re-prime: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 5, "re-prime full set: {xml}");
    }

    /// §16: a stale-key Sync that also carries client mutations must be rejected
    /// BEFORE those mutations are applied — otherwise the client would never
    /// receive their `<Responses>` acknowledgement and could not reconcile the
    /// side effects it triggered. The guard runs before mutation parsing.
    #[tokio::test]
    async fn test_local_content_sync_stale_key_with_mutations_applies_nothing() {
        let state = test_sync_state().await;
        let user = "stale-mut-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 3).await;

        // Make the collection's window stale: a second device's watermark lets
        // the pruner floor the journal above this device's token.
        let head = state.storage.get_latest_change_seq().await.unwrap_or(0);
        assert!(head > 0, "seeding must have journaled changes");
        state
            .storage
            .set_sync_key(
                user,
                &state_coll,
                "stale-key",
                Some("opaque-provider-state"),
            )
            .await
            .expect("store opaque watermark");
        state
            .storage
            .set_sync_key(user, "9::other", "k", Some("seq:9999"))
            .await
            .expect("higher watermark");
        state
            .storage
            .prune_change_journal(user)
            .await
            .expect("prune");
        assert!(
            state
                .storage
                .journal_window_stale(user, 0)
                .await
                .expect("stale check"),
            "the pruned floor must exceed the device's effective watermark"
        );

        // A stale-key Sync carrying an Add mutation must not persist the task.
        let mut coll = tasks_collection("stale-key", None);
        coll.xml = r#"<Collection><Class>Tasks</Class><Add><ServerId></ServerId><ApplicationData><Subject>Should not persist</Subject></ApplicationData></Add></Collection>"#.to_string();
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "stale-key",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(
            xml.contains("<Status>3</Status>"),
            "stale key must force a resync: {xml}"
        );
        assert_eq!(
            xml.matches("<Responses>").count(),
            0,
            "a rejected stale-key request must carry no mutation acknowledgements: {xml}"
        );
        let tasks = state
            .storage
            .list_tasks_after(user, None, 100)
            .await
            .expect("list tasks");
        assert!(
            tasks
                .iter()
                .all(|t| t.subject.as_deref() != Some("Should not persist")),
            "the mutation must not have been applied"
        );
    }

    /// §16: a healthy delta sync — its watermark at or above the pruned floor —
    /// must NOT be forced to resync. Guards against the guard over-firing.
    #[tokio::test]
    async fn test_local_content_sync_watermark_at_pruned_floor_still_deltas() {
        let state = test_sync_state().await;
        let user = "floor-ok-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 2).await;

        // Initial sync consumes the journal and stores a readable `seq:` token.
        let coll = tasks_collection("0", None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "initial: {xml}");
        let key = first_sync_key(&xml);
        let floor = state.storage.get_latest_change_seq().await.unwrap_or(0);
        // A third device with a high watermark lets pruning run up to this
        // device's own watermark (the minimum), never above it.
        state
            .storage
            .set_sync_key(user, "7::other", "k", Some(&format!("seq:{floor}")))
            .await
            .expect("other watermark");
        state
            .storage
            .prune_change_journal(user)
            .await
            .expect("prune");
        assert!(
            !state
                .storage
                .journal_window_stale(user, floor)
                .await
                .expect("stale check"),
            "a watermark at the floor is intact"
        );

        // A change after the floor is delivered as a normal delta (Status 1).
        state
            .storage
            .upsert_task(
                user,
                "task-new",
                &crate::storage::TaskFields {
                    subject: Some("After prune"),
                    importance: Some(1),
                    ..Default::default()
                },
            )
            .await
            .expect("post-prune change");
        let coll = tasks_collection(&key, None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(
            xml.contains("<Status>1</Status>"),
            "healthy delta must not be forced to resync: {xml}"
        );
        assert!(
            xml.contains("task-new"),
            "the post-prune change must be delivered: {xml}"
        );
    }

    #[tokio::test]
    async fn test_local_content_sync_get_changes_zero_rotates_key_only() {
        let state = test_sync_state().await;
        let user = "getchanges-user@example.com";
        let device = "test-device";
        let state_coll = scoped_collection_id(crate::tasks::TASKS_COLLECTION_ID, device);
        seed_tasks(&state, user, 3).await;

        let coll = tasks_collection("0", None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: "0",
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        let key = first_sync_key(&xml);

        // GetChanges=0: the key must rotate but nothing may be resent, even
        // though the journal is non-empty at this point.
        let mut coll = tasks_collection(&key, None);
        coll.get_changes = false;
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(xml.contains("<Status>1</Status>"), "getchanges=0: {xml}");
        assert_eq!(xml.matches("<Add>").count(), 0, "getchanges=0: {xml}");
        let key2 = first_sync_key(&xml);
        assert_ne!(key, key2, "key must rotate even with no changes sent");

        // GetChanges=0 must not consume the journal: a change that already
        // landed before the acknowledge-only request still has to reach the
        // client on the next GetChanges=1 Sync (MS-ASCMD §2.2.3.72), and the
        // journal pruner must never floor above it. An acknowledge-only
        // rotation that stored the current head would drop (and then prune)
        // this row permanently.
        state
            .storage
            .upsert_task(
                user,
                "task-001",
                &crate::storage::TaskFields {
                    subject: Some("Changed before ack"),
                    importance: Some(1),
                    caldav_href: None,
                    etag: None,
                    uid: None,
                    ..Default::default()
                },
            )
            .await
            .expect("change lands before the GetChanges=0 request");
        let mut coll = tasks_collection(&key2, None);
        coll.get_changes = false;
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key2,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert_eq!(
            xml.matches("<Add>").count(),
            0,
            "second getchanges=0: {xml}"
        );
        let key3 = first_sync_key(&xml);

        // The next real Sync must still deliver the pre-ack change.
        let coll = tasks_collection(&key3, None);
        let xml = handle_local_content_sync(&LocalContentSyncCtx {
            state: &state,
            username: user,
            password: "",
            collection_id: crate::tasks::TASKS_COLLECTION_ID,
            state_collection_id: &state_coll,
            incoming_key: &key3,
            coll: &coll,
            kind: LocalContentKind::Tasks,
            global_budget: None,
        })
        .await;
        assert!(
            xml.contains("Changed before ack"),
            "GetChanges=0 must not consume journal changes: {xml}"
        );
    }

    #[tokio::test]
    async fn test_sync_collections_global_window_budget_stops_processing() {
        let state = test_sync_state().await;
        let user = "global-budget-user@example.com";
        let device = "budget-device";
        seed_tasks(&state, user, 7).await;

        let ctx = SyncCtx {
            state: &state,
            username: user,
            password: &SecretString::from("pw"),
            wbxml: &Wbxml::new(),
            as_wbxml: false,
            request_id: "test-req",
            device_id: device,
            global_window_size: Some(5),
        };

        // Two Tasks collections in one request with a global WindowSize of 5:
        // the first collection consumes the entire budget (5 of 7 tasks) and
        // the second must not be processed at all (MS-ASCMD §2.2.3.199).
        let collections = vec![
            tasks_collection("0", Some(10)),
            tasks_collection("0", Some(10)),
        ];
        let resp = handle_sync_collections(&ctx, &collections).await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>1</Status>"),
            "global-budget response: {text}"
        );
        assert_eq!(
            text.matches("<Add>").count(),
            5,
            "global WindowSize must cap the whole response: {text}"
        );
        assert!(text.contains("<MoreAvailable/>"), "global budget: {text}");
        assert_eq!(
            text.matches("<CollectionId>").count(),
            1,
            "budget-exhausted collections must be skipped entirely: {text}"
        );
    }

    /// A user-created calendar-family folder (a CalDAV collection, Type 13)
    /// whose `folder_map` row is `backend_kind = "caldav"` must route to the
    /// Calendar Sync path even when the client omits the protocol-optional
    /// `<Class>` ([MS-ASCMD] §2.2.3.30). Without the inference the collection
    /// falls through to the unsupported-collection Status 4 and the folder can
    /// never sync.
    #[tokio::test]
    async fn test_sync_collection_class_omitted_caldav_folder_routes_to_calendar() {
        let state = test_sync_state().await;
        let owner = "user@example.com";
        let device = "device-caldav";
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

        let coll = SyncCollection {
            sync_key: Some("0".to_string()),
            collection_id: Some(folder_href.to_string()),
            class: None,
            ..Default::default()
        };
        let ctx = SyncCtx {
            state: &state,
            username: owner,
            password: &SecretString::from("pw"),
            wbxml: &Wbxml::new(),
            as_wbxml: false,
            request_id: "test-req",
            device_id: device,
            global_window_size: None,
        };
        let resp = handle_sync_collections(&ctx, &[coll]).await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Class>Calendar</Class>"),
            "a mapped CalDAV folder with no Class must route to the Calendar path: {text}"
        );
        assert!(
            !text.contains("<Status>4</Status>"),
            "it must not fall through to the unsupported-collection status: {text}"
        );
    }

    /// The initial Provision response (PolicyKey 0 path) must be WBXML-
    /// encodable. The template mixes `Settings:`-prefixed elements with the
    /// Provision default namespace, so the `Settings` prefix must be declared
    /// in the exact case the elements use ([MS-ASPROV] §2.2.2.53;
    /// `xmlns:settings` would leave `Settings:DeviceInformation` undeclared
    /// and resolving against the Provision code page, where DeviceInformation
    /// has no token). The embedded EASProvisionDoc likewise declares the
    /// exact-case Provision namespace URI so its unqualified children map to
    /// code page 14 directly.
    #[test]
    fn test_initial_provision_response_is_wbxml_encodable() {
        let doc = eas_provision_doc_xml();
        let response = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Provision xmlns="Provision:" xmlns:Settings="Settings:">
  <Settings:DeviceInformation>
    <Settings:Status>1</Settings:Status>
  </Settings:DeviceInformation>
  <Status>1</Status>
  <Policies>
    <Policy>
      <PolicyType>MS-EAS-Provisioning-WBXML</PolicyType>
      <Status>1</Status>
      <PolicyKey>0</PolicyKey>
      <Data>
        {doc}
      </Data>
    </Policy>
  </Policies>
</Provision>"#,
        );
        Wbxml::new()
            .encode(&response)
            .expect("initial Provision response must encode without unknown tags");
    }

    /// [MS-ASPROV] §2.2.2.1.1 / [MS-ASCMD] §2.2.3.46: the advertised policy
    /// must impose NO device-password / encryption friction. Both target
    /// clients (the Android Exchange wizard and Outlook Android) consume
    /// this same EASProvisionDoc, so decode the real WBXML Provision response
    /// and pin the
    /// all-off matrix — a future edit that flips a bit would make Android or
    /// Outlook enforce (or refuse over) a local PIN.
    #[test]
    fn provision_policy_document_imposes_no_device_password_friction() {
        let response = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Provision xmlns="Provision:" xmlns:Settings="Settings:">
  <Settings:DeviceInformation>
    <Settings:Status>1</Settings:Status>
  </Settings:DeviceInformation>
  <Status>1</Status>
  <Policies>
    <Policy>
      <PolicyType>MS-EAS-Provisioning-WBXML</PolicyType>
      <Status>1</Status>
      <PolicyKey>0</PolicyKey>
      <Data>
        {doc}
      </Data>
    </Policy>
  </Policies>
</Provision>"#,
            doc = eas_provision_doc_xml()
        );
        let wbxml = Wbxml::new()
            .encode(&response)
            .expect("Provision response must encode");
        let decoded = Wbxml::new()
            .decode(&wbxml)
            .expect("Provision response must decode");

        for (tag, want) in [
            ("DevicePasswordEnabled", "0"),
            ("AlphanumericDevicePasswordRequired", "0"),
            ("PasswordRecoveryEnabled", "0"),
            ("RequireStorageCardEncryption", "0"),
            ("RequireDeviceEncryption", "0"),
            ("DevicePasswordHistory", "0"),
            ("RequireSignedSMIMEMessages", "0"),
            ("RequireEncryptedSMIMEMessages", "0"),
        ] {
            assert_eq!(
                extract_first_tag_text(&decoded, tag.as_bytes()).as_deref(),
                Some(want),
                "policy {tag} must be {want}: {decoded}"
            );
        }
        // Empty MinDevicePasswordLength means "no minimum"; any value would let
        // the client enforce a PIN length locally.
        let min_len = extract_first_tag_text(&decoded, b"MinDevicePasswordLength");
        assert!(
            min_len.as_deref().is_none_or(str::is_empty),
            "MinDevicePasswordLength must be empty, got {min_len:?}: {decoded}"
        );
    }

    /// [MS-ASCMD] §2.2.3.125.4: an ItemOperations Fetch without its own
    /// `<Options>` reuses the sticky block the previous Sync established
    /// for that collection. Sync persists under the device-scoped key
    /// `"{collection_id}::{device_id}"`, so the ItemOperations lookup must
    /// resolve the same scoped key — the plain CollectionId would never
    /// match the stored row and every Fetch would silently fall back to
    /// default options.
    #[tokio::test]
    async fn test_item_operations_sticky_options_use_sync_scoped_key() {
        use crate::eas_sync_options::{EasBodyPreference, EasSyncCollectionOptions};

        let state = test_sync_state().await;
        let user = "sticky-io@example.com";
        let device = "sticky-device";
        let collection_id = "2";

        let mut opts = EasSyncCollectionOptions {
            body_preferences: vec![EasBodyPreference {
                body_type: 1,
                truncation_size: Some(512),
                all_or_none: Some(true),
                preview: Some(64),
            }],
            explicitly_set: true,
            ..Default::default()
        };

        // What handle_sync_collections does: persist under the scoped key.
        let state_collection_id = scoped_collection_id(collection_id, device);
        state
            .storage
            .set_sync_collection_options(user, &state_collection_id, &opts)
            .await
            .expect("seed sticky options");

        // A Fetch with no Options block of its own must resolve to the
        // sticky block (same truncation, AllOrNone, and preview).
        let resolved =
            item_operations_sticky_options(&state, user, collection_id, device, None).await;
        assert_eq!(
            resolved.body_preferences, opts.body_preferences,
            "sticky block must be found via the device-scoped key"
        );
        assert!(resolved.body_preferences[0].all_or_none.is_some());

        // A Fetch that carries its own explicit Options overrides the
        // sticky block ([MS-ASCMD] §2.2.3.125.4).
        opts.body_preferences[0].truncation_size = Some(99);
        opts.body_preferences[0].all_or_none = None;
        let resolved =
            item_operations_sticky_options(&state, user, collection_id, device, Some(opts)).await;
        assert_eq!(resolved.body_preferences[0].truncation_size, Some(99));

        // A different device never sees another device's sticky block.
        let resolved =
            item_operations_sticky_options(&state, user, collection_id, "other-device", None).await;
        assert!(
            resolved.body_preferences.is_empty(),
            "sticky options are device-scoped: {:?}",
            resolved.body_preferences
        );
    }

    /// [MS-ASCMD] §2.2.3.143.2: the Range value is "m-n", zero-indexed,
    /// m ≤ n. Everything else is malformed and maps to status 8.
    #[test]
    fn parse_item_operations_byte_range_matrix() {
        assert_eq!(parse_item_operations_byte_range("0-9"), Some(0..10));
        assert_eq!(parse_item_operations_byte_range("5-5"), Some(5..6));
        assert_eq!(parse_item_operations_byte_range("3 - 9"), Some(3..10));
        assert_eq!(
            parse_item_operations_byte_range("0-18446744073709551614"),
            Some(0..18446744073709551615)
        );
        for bad in [
            "",
            "9-0",
            "abc",
            "5",
            "-5",
            "5-",
            "a-9",
            "9-a",
            "1-2-3",
            "0-18446744073709551615",
        ] {
            assert!(
                parse_item_operations_byte_range(bad).is_none(),
                "Range {bad:?} must be rejected as malformed"
            );
        }
    }

    /// A Fetch's `<Options><Range>` travels on the ItemOperations code page
    /// (the WBXML root namespace), so the streaming parser must capture it
    /// from both the plain-XML and the WBXML-decoded forms.
    #[test]
    fn parse_item_operations_fetches_extracts_range() {
        let xml = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            r#"<ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">"#,
            r#"<Fetch><Store>Mailbox</Store>"#,
            r#"<AirSyncBase:FileReference>blob-123</AirSyncBase:FileReference>"#,
            r#"<Options><Range>0-1023</Range></Options>"#,
            r#"</Fetch>"#,
            r#"</ItemOperations>"#,
        );
        let fetches = parse_item_operations_fetches(xml);
        assert_eq!(fetches.len(), 1);
        assert_eq!(fetches[0].store, "Mailbox");
        assert_eq!(
            fetches[0].file_reference.as_deref(),
            Some("blob-123"),
            "AirSyncBase-prefixed FileReference is still captured by local name"
        );
        assert_eq!(fetches[0].byte_range.as_deref(), Some("0-1023"));

        // WBXML round-trip: what a client sends on the wire decodes to the
        // same parse (root page 20 keeps Range unqualified).
        let wbxml = Wbxml::new();
        let encoded = wbxml.encode(xml).expect("request must encode");
        let decoded = wbxml.decode(&encoded).expect("request must decode");
        let fetches_rt = parse_item_operations_fetches(&decoded);
        assert_eq!(fetches_rt.len(), 1);
        assert_eq!(fetches_rt[0].byte_range.as_deref(), Some("0-1023"));
        assert_eq!(fetches_rt[0].file_reference.as_deref(), Some("blob-123"));
    }

    /// Chunked base64 must byte-match a single-shot encode for every size,
    /// including non-multiples of the chunk and of 3.
    #[test]
    fn push_base64_matches_single_shot_encode() {
        for len in [0usize, 1, 2, 3, 3071, 3072, 3073, 6144, 9215, 9216, 12_347] {
            let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut chunked = String::new();
            push_base64(&mut chunked, &bytes);
            assert_eq!(
                chunked,
                BASE64.encode(&bytes),
                "chunked encode must equal single-shot at len {len}"
            );
        }
    }

    /// The attachment `Properties` shape per [MS-ASCMD] §2.2.3.139.2 and the
    /// §4.10.4.4 example: ContentType + Total (+ Range when requested) with
    /// inline base64 `Data`, or `<Part>` for multipart delivery.
    #[test]
    fn render_attachment_properties_shapes() {
        let outcome = AttachmentFetchOutcome {
            data: b"hello".to_vec(),
            content_type: "application/pdf".to_string(),
            total_size: Some(5),
            window: (0, 5),
            complete: true,
        };
        let inline = render_attachment_properties(&outcome, false, None);
        assert_eq!(
            inline,
            "<Properties>\
             <AirSyncBase:ContentType>application/pdf</AirSyncBase:ContentType>\
             <Total>5</Total>\
             <Data>aGVsbG8=</Data>\
             </Properties>"
        );
        assert!(
            !inline.contains("<Range>"),
            "no Range in the request → none echoed"
        );

        // Ranged fetch: authoritative window echoes as inclusive "m-n".
        let ranged = render_attachment_properties(&outcome, true, None);
        assert!(ranged.contains("<Range>0-4</Range>"), "got: {ranged}");

        // Multipart: no inline Data, only the part index
        // ([MS-ASCMD] §2.2.3.130).
        let part = render_attachment_properties(&outcome, false, Some(1));
        assert!(part.contains("<Part>1</Part>"));
        assert!(!part.contains("<Data>"));

        // Unknown total ([MS-ASCMD] §2.2.3.184.2, 0...1): Total omitted.
        let unknown_total = AttachmentFetchOutcome {
            total_size: None,
            ..outcome
        };
        let no_total = render_attachment_properties(&unknown_total, false, None);
        assert!(!no_total.contains("<Total>"), "got: {no_total}");
    }

    /// The MultiPartResponse binary layout per [MS-ASCMD] §2.2.1.10.1.1:
    /// PartsCount + per-part Offset/Length metadata (little-endian u32,
    /// offsets from the first byte of the structure), then the parts —
    /// WBXML first, raw content after.
    #[tokio::test]
    async fn multipart_item_operations_response_binary_layout() {
        let xml = concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            r#"<ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">"#,
            r#"<Status>1</Status><Response><Fetch><Status>1</Status>"#,
            r#"<Properties><Part>1</Part></Properties></Fetch></Response>"#,
            r#"</ItemOperations>"#,
        );
        let content = b"raw attachment bytes".to_vec();
        let wbxml = Wbxml::new();
        let response = multipart_item_operations_response(
            &wbxml,
            xml,
            vec![content.clone()],
            "req-multipart-test",
        );
        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/vnd.ms-sync.multipart")
        );
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body must be collectable");
        assert!(body.len() > 4 + 8 * 2, "body must hold header + parts");

        let parts_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        assert_eq!(parts_count, 2, "WBXML part + one content part");
        let meta0_off = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
        let meta0_len = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
        let meta1_off = u32::from_le_bytes(body[12..16].try_into().unwrap()) as usize;
        let meta1_len = u32::from_le_bytes(body[16..20].try_into().unwrap()) as usize;
        assert_eq!(meta0_off, 20, "first part starts after all metadata");
        assert_eq!(meta1_off, meta0_off + meta0_len, "parts are contiguous");
        assert_eq!(meta1_len, content.len());

        // Part 0 is the WBXML and decodes back to the same document.
        let wbxml_part = &body[meta0_off..meta0_off + meta0_len];
        let decoded = wbxml.decode(wbxml_part).expect("part 0 must be WBXML");
        assert!(decoded.contains("<Part>1</Part>"), "got: {decoded}");
        // Part 1 carries the raw, unencoded content bytes.
        assert_eq!(&body[meta1_off..meta1_off + meta1_len], content.as_slice());
    }

    /// [MS-ASCMD] §2.2.3.130: in a multipart response the Part element
    /// replaces the Body's Data element; the binary part carries the
    /// *unescaped* body characters.
    #[test]
    fn extract_body_for_multipart_moves_data_to_part() {
        let properties = concat!(
            "<AirSyncBase:Body><AirSyncBase:Type>2</AirSyncBase:Type>",
            "<AirSyncBase:EstimatedDataSize>17</AirSyncBase:EstimatedDataSize>",
            "<AirSyncBase:Data><p>Hi &amp; bye</p></AirSyncBase:Data>",
            "</AirSyncBase:Body>",
        );
        let (xml, raw) = extract_body_for_multipart(properties, 1)
            .expect("inline body Data must be extractable");
        assert_eq!(raw, "<p>Hi & bye</p>", "XML character data is unescaped");
        // [MS-ASCMD] §4.10.5.2: the Part element replaces the Body's Data
        // element, sitting directly under airsyncbase:Body.
        assert!(
            xml.contains(
                "<AirSyncBase:EstimatedDataSize>17</AirSyncBase:EstimatedDataSize><Part>1</Part></AirSyncBase:Body>"
            ),
            "got: {xml}"
        );
        assert!(
            !xml.contains("AirSyncBase:Data") && !xml.contains("Hi"),
            "the body characters must not remain inline: {xml}"
        );

        // No inline body Data → properties pass through untouched.
        assert_eq!(
            extract_body_for_multipart(
                "<AirSyncBase:Body><AirSyncBase:Type>2</AirSyncBase:Type></AirSyncBase:Body>",
                1
            ),
            None
        );
    }

    /// `MS-ASAcceptMultiPart` parsing per [MS-ASHTTP] §2.2.1.1.2.5: only the
    /// literal "T" (case-insensitive, whitespace-tolerant) requests
    /// multipart; absent/F values mean inline.
    #[test]
    fn multipart_header_parsing() {
        let mut headers = HeaderMap::new();
        assert!(!multipart_requested(&headers), "absent header → inline");
        for value in ["F", "f", "false", "0", ""] {
            headers.insert(
                "MS-ASAcceptMultiPart",
                HeaderValue::from_str(value).unwrap(),
            );
            assert!(
                !multipart_requested(&headers),
                "{value:?} must not request multipart"
            );
        }
        for value in ["T", "t", " T "] {
            headers.insert(
                "MS-ASAcceptMultiPart",
                HeaderValue::from_str(value).unwrap(),
            );
            assert!(
                multipart_requested(&headers),
                "{value:?} must request multipart"
            );
        }
    }

    fn calendar_attachment(
        content_base64: &str,
        content_type: &str,
    ) -> crate::attachment::FileAttachment {
        crate::attachment::FileAttachment {
            id: "calatt-1".to_string(),
            parent_item_server_id: "EWS-evt-1".to_string(),
            owner: "owner@example.com".to_string(),
            name: "notes.txt".to_string(),
            content_type: content_type.to_string(),
            content_size: 0,
            content_base64: content_base64.to_string(),
            is_inline: false,
            content_id: None,
            content_location: None,
            last_modified_time: None,
        }
    }

    /// Window slicing over gateway-managed (calendar) attachments,
    /// including the clamped-window (status 17), past-EOF (8),
    /// oversized-window (8) and whole-item-over-budget (11) paths.
    #[test]
    fn calendar_attachment_outcome_window_matrix() {
        let payload = (0..1000u32).map(|i| (i % 256) as u8).collect::<Vec<u8>>();
        let b64 = BASE64.encode(&payload);
        let att = calendar_attachment(&b64, "application/octet-stream");

        // Whole item.
        let whole = calendar_attachment_outcome(&att, None, 4096).expect("whole item");
        assert_eq!(whole.data, payload);
        assert_eq!(whole.window, (0, 1000));
        assert_eq!(whole.total_size, Some(1000));
        assert!(whole.complete);

        // Window fully inside the content.
        let win = calendar_attachment_outcome(&att, Some(100..300), 4096).expect("window");
        assert_eq!(win.data, payload[100..300].to_vec());
        assert_eq!(win.window, (100, 300));
        assert!(win.complete);

        // Window clamped at EOF → status 17 payload (complete=false). The
        // declared span stays within the byte budget so the clamp, not the
        // budget check, is what shortens it.
        let clamped =
            calendar_attachment_outcome(&att, Some(900..2000), 4096).expect("clamped window");
        assert_eq!(clamped.data, payload[900..].to_vec());
        assert_eq!(clamped.window, (900, 1000));
        assert!(!clamped.complete, "short window signals status 17");

        // Errors.
        assert_eq!(
            calendar_attachment_outcome(&att, Some(1000..1500), 4096).unwrap_err(),
            8,
            "range starting at EOF → status 8"
        );
        assert_eq!(
            calendar_attachment_outcome(&att, Some(0..5000), 4096).unwrap_err(),
            8,
            "window over the budget → status 8"
        );
        assert_eq!(
            calendar_attachment_outcome(&att, Some(900..5000), 4096).unwrap_err(),
            8,
            "declared span past the budget → status 8"
        );
        assert_eq!(
            calendar_attachment_outcome(&att, None, 999).unwrap_err(),
            11,
            "whole item over the budget → status 11"
        );
        let corrupt = calendar_attachment("not!!valid!!base64!!", "application/octet-stream");
        assert_eq!(
            calendar_attachment_outcome(&corrupt, None, 4096).unwrap_err(),
            15,
            "undecodable stored content → status 15"
        );

        // Empty content, no range → the file is empty; a range over it → 8.
        let empty = calendar_attachment("", "text/plain");
        assert_eq!(
            calendar_attachment_outcome(&empty, None, 4096).unwrap_err(),
            10
        );
        assert_eq!(
            calendar_attachment_outcome(&empty, Some(0..1), 4096).unwrap_err(),
            8
        );
    }

    /// End-to-end ItemOperations attachment Fetch against the gateway's own
    /// calendar-attachment store: [MS-ASCMD] §4.10.4.4-shaped response with
    /// Content-Type/Total/Data, the ranged variant with Range + status
    /// 17 when the window runs past EOF, and the multipart variant where
    /// the bytes travel as a raw binary part referenced by `<Part>`.
    #[tokio::test]
    async fn handle_item_operations_calendar_attachment_fetch() {
        let state = test_sync_state().await;
        let owner = "calowner@example.com";
        let payload = (0..300u32).map(|i| (i % 256) as u8).collect::<Vec<u8>>();
        state
            .storage
            .upsert_item_map(
                owner,
                "cal-href",
                "res-href",
                "EWS-evt-1",
                "uid-1",
                "etag-1",
            )
            .await
            .expect("seed parent item");
        let created = state
            .attachment_manager
            .create_file_attachment(&crate::attachment::CreateAttachmentParams {
                owner,
                parent_item_server_id: "EWS-evt-1",
                name: "data.bin",
                content_type: "application/octet-stream",
                content_base64: &BASE64.encode(&payload),
                is_inline: false,
                content_id: None,
                content_location: None,
            })
            .await
            .expect("seed attachment");
        let attachment_id = created.id.clone();

        let wbxml = Wbxml::new();
        let request = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:"><Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{attachment_id}</AirSyncBase:FileReference></Fetch></ItemOperations>"#
        );
        let response = handle_item_operations(&ItemOperationsCtx {
            state: &state,
            username: owner,
            password: &SecretString::from("pw"),
            xml: &request,
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "req-cal-att",
            device_id: "test-device",
            multipart: false,
        })
        .await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("collect response");
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("<Status>1</Status>"), "got: {xml}");
        assert!(
            xml.contains(
                "<AirSyncBase:ContentType>application/octet-stream</AirSyncBase:ContentType>"
            ),
            "got: {xml}"
        );
        assert!(xml.contains("<Total>300</Total>"), "got: {xml}");
        assert!(
            xml.contains(&format!("<Data>{}</Data>", BASE64.encode(&payload))),
            "got: {xml}"
        );
        assert!(
            !xml.contains("<Range>"),
            "unranged fetch echoes no Range: {xml}"
        );

        // Ranged fetch past EOF: the authoritative short window and
        // status 17 ("Partial success").
        let request = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:"><Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{attachment_id}</AirSyncBase:FileReference><Options><Range>200-400</Range></Options></Fetch></ItemOperations>"#
        );
        let response = handle_item_operations(&ItemOperationsCtx {
            state: &state,
            username: owner,
            password: &SecretString::from("pw"),
            xml: &request,
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "req-cal-att-range",
            device_id: "test-device",
            multipart: false,
        })
        .await;
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("collect response");
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(xml.contains("<Status>17</Status>"), "got: {xml}");
        assert!(xml.contains("<Range>200-299</Range>"), "got: {xml}");
        assert!(xml.contains("<Total>300</Total>"), "got: {xml}");
        assert!(
            xml.contains(&format!("<Data>{}</Data>", BASE64.encode(&payload[200..]))),
            "got: {xml}"
        );

        // The WBXML-decoded form of a ranged request parses identically
        // (Range lives on the root ItemOperations code page).
        let encoded = wbxml.encode(&request).expect("encode request");
        let decoded = wbxml.decode(&encoded).expect("decode request");
        assert!(decoded.contains("<Range>200-400</Range>"), "got: {decoded}");

        // Multipart ([MS-ASHTTP] §2.2.1.1.2.5): the WBXML part references
        // the raw bytes via <Part>1</Part>, and part 1 carries the bytes.
        let request = format!(
            r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:"><Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{attachment_id}</AirSyncBase:FileReference></Fetch></ItemOperations>"#
        );
        let response = handle_item_operations(&ItemOperationsCtx {
            state: &state,
            username: owner,
            password: &SecretString::from("pw"),
            xml: &request,
            wbxml: &wbxml,
            as_wbxml: true,
            request_id: "req-cal-att-mp",
            device_id: "test-device",
            multipart: true,
        })
        .await;
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/vnd.ms-sync.multipart")
        );
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("collect response");
        let parts_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        assert_eq!(parts_count, 2, "WBXML part + one content part");
        let meta1_off = u32::from_le_bytes(body[12..16].try_into().unwrap()) as usize;
        let meta1_len = u32::from_le_bytes(body[16..20].try_into().unwrap()) as usize;
        assert_eq!(meta1_len, payload.len());
        assert_eq!(
            &body[meta1_off..meta1_off + meta1_len],
            payload.as_slice(),
            "part 1 carries the raw attachment bytes"
        );
        let meta0_off = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
        let meta0_len = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
        let decoded = wbxml
            .decode(&body[meta0_off..meta0_off + meta0_len])
            .expect("part 0 is the WBXML response");
        assert!(decoded.contains("<Part>1</Part>"), "got: {decoded}");
        assert!(
            !decoded.contains(&BASE64.encode(&payload)),
            "the payload must not travel inline in multipart mode: {decoded}"
        );
        assert!(decoded.contains("<Total>300</Total>"), "got: {decoded}");
    }

    /// Seed a gateway-managed file attachment and return its id.
    async fn seed_file_attachment(
        state: &AppState,
        owner: &str,
        parent_item_server_id: &str,
        name: &str,
        len: usize,
    ) -> String {
        let payload = vec![0x42u8; len];
        let b64 = BASE64.encode(&payload);
        let created = state
            .attachment_manager
            .create_file_attachment(&crate::attachment::CreateAttachmentParams {
                owner,
                parent_item_server_id,
                name,
                content_type: "application/octet-stream",
                content_base64: &b64,
                is_inline: false,
                content_id: None,
                content_location: None,
            })
            .await
            .expect("seed attachment");
        created.id
    }

    /// The configured attachment budget caps not only each single Fetch but
    /// the cumulative content one ItemOperations response carries
    /// ([MS-ASCMD] §2.2.3.67 allows "multiple fetch operations … within one
    /// ItemOperations request", and the request-body limit bounds only the
    /// Fetch addresses, not the data each materializes). A Fetch that would
    /// overflow the remainder is answered with [MS-ASCMD] §2.2.3.177.8
    /// status 11 ("The requested data size is too large", Item scope), the
    /// Fetches still execute in request order, and a single-Fetch request
    /// keeps succeeding — the budget is per request, and one Fetch can never
    /// trip it on its own.
    #[tokio::test]
    async fn handle_item_operations_attachment_cumulative_budget() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: false,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            max_attachment_bytes: 1024,
            ..Default::default()
        };
        let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
        let owner = "budget@example.com";
        state
            .storage
            .upsert_item_map(
                owner,
                "cal-href",
                "res-href",
                "EWS-evt-1",
                "uid-1",
                "etag-1",
            )
            .await
            .expect("seed parent item");
        let id_a = seed_file_attachment(&state, owner, "EWS-evt-1", "a.bin", 700).await;
        let id_b = seed_file_attachment(&state, owner, "EWS-evt-1", "b.bin", 700).await;

        async fn run(
            state: &Arc<AppState>,
            owner: &str,
            fetch_bodies: &[String],
            multipart: bool,
            as_wbxml: bool,
        ) -> axum::body::Bytes {
            let request = format!(
                r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">{}</ItemOperations>"#,
                fetch_bodies.join("")
            );
            let response = handle_item_operations(&ItemOperationsCtx {
                state,
                username: owner,
                password: &SecretString::from("pw"),
                xml: &request,
                wbxml: &Wbxml::new(),
                as_wbxml,
                request_id: "req-budget",
                device_id: "test-device",
                multipart,
            })
            .await;
            axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .expect("collect response")
        }
        let fetch_xml = |id: &str| {
            format!(
                r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>{id}</AirSyncBase:FileReference></Fetch>"#
            )
        };

        // Three Fetches whose combined content (2100 bytes) exceeds the
        // 1024-byte budget: the first is served, the rest are answered with
        // status 11 — each identified by its own FileReference, in request
        // order, without aborting the command.
        let body = run(
            &state,
            owner,
            &[fetch_xml(&id_a), fetch_xml(&id_a), fetch_xml(&id_b)],
            false,
            false,
        )
        .await;
        let xml = String::from_utf8(body.to_vec()).unwrap();
        let a_block = format!(
            "<Fetch><Status>1</Status><AirSyncBase:FileReference>{id_a}</AirSyncBase:FileReference><AirSync:Class>Calendar</AirSync:Class><Properties><AirSyncBase:ContentType>application/octet-stream</AirSyncBase:ContentType><Total>700</Total><Data>{}</Data></Properties></Fetch>",
            BASE64.encode([0x42u8; 700])
        );
        assert!(xml.contains(&a_block), "first Fetch is served: {xml}");
        assert!(
            xml.contains(&format!(
                "<Fetch><Status>11</Status><AirSyncBase:FileReference>{id_a}</AirSyncBase:FileReference></Fetch>"
            )),
            "second Fetch overflows the remainder: {xml}"
        );
        assert!(
            xml.contains(&format!(
                "<Fetch><Status>11</Status><AirSyncBase:FileReference>{id_b}</AirSyncBase:FileReference></Fetch>"
            )),
            "a different attachment counts against the same budget: {xml}"
        );

        // A single-Fetch request of the very same attachment still succeeds:
        // the budget is per request and one Fetch alone never trips it.
        let body = run(&state, owner, &[fetch_xml(&id_b)], false, false).await;
        let xml = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            xml.contains(&format!(
                "<Fetch><Status>1</Status><AirSyncBase:FileReference>{id_b}</AirSyncBase:FileReference>"
            )),
            "single Fetch is not budget-limited: {xml}"
        );

        // Multipart: the overflowing Fetch pushes no binary part, so the
        // parts metadata stays consistent with the <Part> references the
        // WBXML actually emits.
        let body = run(
            &state,
            owner,
            &[fetch_xml(&id_a), fetch_xml(&id_a)],
            true,
            true,
        )
        .await;
        let parts_count = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        assert_eq!(parts_count, 2, "WBXML part + exactly one content part");
        let meta0_off = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
        let meta0_len = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
        let decoded = Wbxml::new()
            .decode(&body[meta0_off..meta0_off + meta0_len])
            .expect("part 0 is the WBXML response");
        assert!(decoded.contains("<Part>1</Part>"), "got: {decoded}");
        assert!(
            decoded.contains(&format!(
                "<Fetch><Status>11</Status><AirSyncBase:FileReference>{id_a}</AirSyncBase:FileReference></Fetch>"
            )),
            "second Fetch is budget-rejected: {decoded}"
        );
    }

    /// Status-code mapping of the attachment Fetch paths per
    /// [MS-ASCMD] §2.2.3.177.8: unknown store → 9; FileReference with a
    /// non-Range Options child → 2; malformed Range → 8; unroutable email
    /// backend → 3.
    #[tokio::test]
    async fn handle_item_operations_attachment_status_mapping() {
        let state = test_sync_state().await;
        let owner = "statusmap@example.com";

        let make = |body: &str| {
            format!(
                r#"<?xml version="1.0" encoding="utf-8"?><ItemOperations xmlns="ItemOperations:" xmlns:AirSyncBase="AirSyncBase:">{body}</ItemOperations>"#
            )
        };
        async fn run(state: &Arc<crate::models::AppState>, owner: &str, request: &str) -> String {
            let response = handle_item_operations(&ItemOperationsCtx {
                state,
                username: owner,
                password: &SecretString::from("pw"),
                xml: request,
                wbxml: &Wbxml::new(),
                as_wbxml: false,
                request_id: "req-status-map",
                device_id: "test-device",
                multipart: false,
            })
            .await;
            let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .expect("collect response");
            String::from_utf8(body.to_vec()).unwrap()
        }

        // [MS-ASCMD] §2.2.3.178.2: only Mailbox (and the unsupported
        // Document Library) are valid stores.
        let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>DocumentLibrary</Store><AirSyncBase:FileReference>x</AirSyncBase:FileReference></Fetch>"#,
            ),
        )
        .await;
        assert!(
            xml.contains("<Status>9</Status>"),
            "unknown store → 9: {xml}"
        );

        // §2.2.3.143.2: with a FileReference, Range is the only legal
        // Options child.
        let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>x</AirSyncBase:FileReference><Options><AirSyncBase:BodyPreference><AirSyncBase:Type>1</AirSyncBase:Type></AirSyncBase:BodyPreference></Options></Fetch>"#,
            ),
        )
        .await;
        assert!(
            xml.contains("<Status>2</Status>"),
            "invalid option → 2: {xml}"
        );

        // Malformed Range.
        let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>x</AirSyncBase:FileReference><Options><Range>9-0</Range></Options></Fetch>"#,
            ),
        )
        .await;
        assert!(
            xml.contains("<Status>8</Status>"),
            "malformed range → 8: {xml}"
        );

        // A FileReference that is neither gateway-managed nor backed by a
        // reachable email backend: server error, not "attachment missing".
        let xml = run(
            &state,
            owner,
            &make(
                r#"<Fetch><Store>Mailbox</Store><AirSyncBase:FileReference>nosuchblob</AirSyncBase:FileReference></Fetch>"#,
            ),
        )
        .await;
        assert!(
            xml.contains("<Status>3</Status>"),
            "email backend disabled → 3: {xml}"
        );
        assert!(
            xml.contains("<AirSyncBase:FileReference>nosuchblob</AirSyncBase:FileReference>"),
            "the failing Fetch is identified by its FileReference: {xml}"
        );
    }

    /// The Oof Set audience matching must survive the WBXML wire form: the
    /// decoder renders valueless elements as `<AppliesToExternalKnown>
    /// </AppliesToExternalKnown>` (Start+End), not the `<Tag/>` self-closing
    /// form. A Settings request round-tripped through a real WBXML
    /// encode/decode must therefore still yield the per-audience replies and
    /// the ExternalAudience the client asked for ([MS-ASCMD] §2.2.3.122).
    #[test]
    fn test_oof_audience_matching_survives_wbxml_decode() {
        use crate::oof::ExternalAudience;

        let request_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:">
  <Oof>
    <Get/>
    <Set>
      <OofState>1</OofState>
      <OofMessage>
        <AppliesToInternal/>
        <Enabled>1</Enabled>
        <ReplyMessage>I am away (internal)</ReplyMessage>
      </OofMessage>
      <OofMessage>
        <AppliesToExternalKnown/>
        <Enabled>1</Enabled>
        <ReplyMessage>I am away (known external)</ReplyMessage>
      </OofMessage>
      <OofMessage>
        <AppliesToExternalUnknown/>
        <Enabled>1</Enabled>
        <ReplyMessage>I am away (unknown external)</ReplyMessage>
      </OofMessage>
    </Set>
  </Oof>
</Settings>"#;

        // The exact wire path a target client takes: WBXML encode, then the
        // gateway's decode, then the `<Oof>` inner-content extraction.
        let wbxml = Wbxml::new()
            .encode(request_xml)
            .expect("Settings request must encode");
        let decoded = Wbxml::new()
            .decode(&wbxml)
            .expect("Settings request must decode");
        let oof_inner = decoded
            .find("<Oof>")
            .map(|start| start + "<Oof>".len())
            .and_then(|start| {
                decoded[start..]
                    .find("</Oof>")
                    .map(|end| &decoded[start..start + end])
            })
            .expect("decoded request must carry an Oof block");
        assert!(
            oof_inner.contains("<AppliesToInternal></AppliesToInternal>"),
            "decoder must render valueless tags as Start+End pairs, got: {oof_inner}"
        );

        let wire = oof_audience_from_oof_messages(oof_inner);
        let (internal_reply, external_reply, audience) = (
            wire.internal_reply,
            wire.external_reply,
            wire.external_audience,
        );
        assert_eq!(internal_reply.as_deref(), Some("I am away (internal)"));
        assert_eq!(
            external_reply.as_deref(),
            Some("I am away (unknown external)"),
            "later OofMessage nodes overwrite the external reply"
        );
        assert_eq!(audience, ExternalAudience::All);

        // Known-only audience after WBXML round-trip.
        let known_only = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>1</OofState><OofMessage><AppliesToExternalKnown/><Enabled>1</Enabled><ReplyMessage>away known</ReplyMessage></OofMessage></Set></Oof></Settings>"#;
        let decoded = Wbxml::new()
            .decode(&Wbxml::new().encode(known_only).expect("encode"))
            .expect("decode");
        let oof_inner = decoded
            .find("<Oof>")
            .map(|start| start + "<Oof>".len())
            .and_then(|start| {
                decoded[start..]
                    .find("</Oof>")
                    .map(|end| &decoded[start..start + end])
            })
            .expect("Oof block");
        let wire = oof_audience_from_oof_messages(oof_inner);
        let (external_reply, audience) = (wire.external_reply, wire.external_audience);
        assert_eq!(external_reply.as_deref(), Some("away known"));
        assert_eq!(audience, ExternalAudience::KnownExternal);

        // Plain-XML self-closing form still matches (XML-mode clients). An
        // internal-only reply means NO external auto-reply — `None`, not
        // `All` ([MS-ASCMD] §2.2.3.127/§2.2.3.128/§2.2.3.129).
        let plain = "<Set><OofState>1</OofState><OofMessage><AppliesToInternal/><Enabled>1</Enabled><ReplyMessage>plain internal</ReplyMessage></OofMessage></Set>";
        let wire = oof_audience_from_oof_messages(plain);
        let (internal_reply, audience) = (wire.internal_reply, wire.external_audience);
        assert_eq!(internal_reply.as_deref(), Some("plain internal"));
        assert_eq!(audience, ExternalAudience::None);

        // Disabled OofMessage nodes are skipped entirely.
        let disabled = "<Set><OofState>1</OofState><OofMessage><AppliesToExternalUnknown/><Enabled>0</Enabled><ReplyMessage>ignored</ReplyMessage></OofMessage></Set>";
        let wire = oof_audience_from_oof_messages(disabled);
        let (internal_reply, external_reply, audience) = (
            wire.internal_reply,
            wire.external_reply,
            wire.external_audience,
        );
        assert_eq!(internal_reply, None);
        assert_eq!(external_reply, None);
        assert_eq!(audience, ExternalAudience::None);
    }

    /// [MS-ASCMD] §2.2.3.123: a rich-text auto-reply keeps `BodyType` 2 per
    /// audience through the parse, and an unknown value degrades to text.
    #[test]
    fn oof_message_body_type_is_captured_per_audience() {
        let inner = "<Set><OofState>1</OofState>\
             <OofMessage><AppliesToInternal/><Enabled>1</Enabled>\
             <ReplyMessage>&lt;b&gt;away&lt;/b&gt;</ReplyMessage><BodyType>2</BodyType></OofMessage>\
             <OofMessage><AppliesToExternalKnown/><AppliesToExternalUnknown/>\
             <Enabled>1</Enabled><ReplyMessage>away</ReplyMessage><BodyType>9</BodyType></OofMessage>\
             </Set>";
        let wire = oof_audience_from_oof_messages(inner);
        assert_eq!(wire.internal_body_type, 2);
        assert_eq!(wire.external_body_type, 1, "unknown values degrade to text");
        assert_eq!(wire.internal_reply.as_deref(), Some("<b>away</b>"));
        assert_eq!(wire.external_audience, crate::oof::ExternalAudience::All);
    }

    /// [MS-ASCMD] §2.2.3.122: the Oof section carries `<Get/>` or `<Set>`.
    /// Detecting the marker outside the Oof block made every request look like
    /// a Get, so a Settings Oof GET ran the SET path (absent OofState → 0) and
    /// silently DISABLED the user's auto-reply; a real SET was answered with
    /// the Get form instead of a bare Status. Both halves are pinned against a
    /// recording JMAP stub so the backend writes are observable.
    #[tokio::test]
    async fn settings_oof_get_never_writes_and_set_answers_bare_status() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            calls: StdArc<std::sync::Mutex<Vec<String>>>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                ctl.calls.lock().unwrap().push(name.to_string());
                let result = match name {
                    "VacationResponse/get" => json!({
                        "accountId": "a",
                        "state": "v1",
                        "list": [{"id": "singleton", "isEnabled": true, "textBody": "away"}]
                    }),
                    "VacationResponse/set" => {
                        json!({"accountId": "a", "updated": {"singleton": null}})
                    }
                    _ => json!({"accountId": "a"}),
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

        let calls = StdArc::new(std::sync::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let ctl = Ctl {
            base: base.clone(),
            calls: calls.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
        let pw = SecretString::from("pw");

        // GET: renders the stored settings and issues NO write.
        let get_body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Get/></Oof></Settings>"#;
        let text = response_text(
            handle_settings(
                &state,
                "user@example.com",
                &pw,
                &Wbxml::new(),
                false,
                "rid",
                get_body,
            )
            .await,
        )
        .await;
        assert!(text.contains("<Oof>"), "{text}");
        assert!(text.contains("<Get>"), "{text}");
        assert!(text.contains("<OofState>1</OofState>"), "{text}");
        assert!(
            !calls
                .lock()
                .unwrap()
                .iter()
                .any(|c| c == "VacationResponse/set"),
            "an Oof GET must never write settings"
        );

        // SET: writes once and answers a bare Status block (no Get form).
        let set_body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>1</OofState><OofMessage><AppliesToInternal/><Enabled>1</Enabled><ReplyMessage>away</ReplyMessage><BodyType>1</BodyType></OofMessage></Set></Oof></Settings>"#;
        let text = response_text(
            handle_settings(
                &state,
                "user@example.com",
                &pw,
                &Wbxml::new(),
                false,
                "rid",
                set_body,
            )
            .await,
        )
        .await;
        assert!(
            text.contains("<Oof><Status>1</Status></Oof>"),
            "a Set answers a bare Status: {text}"
        );
        assert!(
            !text.contains("<Get>"),
            "a Set must not render a Get: {text}"
        );
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| *c == "VacationResponse/set")
                .count(),
            1,
            "a Set writes exactly once"
        );
    }

    /// Stub JMAP backend for the OOF merge tests: serves `/session`, answers
    /// `VacationResponse/get` with `get_result`, `VacationResponse/set` with a
    /// success, and records every `POST /` body so the written arguments are
    /// observable.
    async fn spawn_oof_stub(
        get_result: serde_json::Value,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct OofStubCtl {
            get_result: Arc<Mutex<Value>>,
            recorded: Arc<Mutex<Vec<Value>>>,
        }

        async fn session(axum::Extension(base): axum::Extension<String>) -> axum::Json<Value> {
            axum::Json(json!({
                "apiUrl": base,
                "downloadUrl": format!("{}/download/{{accountId}}/{{blobId}}", base),
                "uploadUrl": format!("{}/upload/{{accountId}}", base),
                "eventSourceUrl": format!("{}/eventsource", base),
                "state": "s",
                "username": "u",
                "accounts": {"a": {"name": "u", "isPersonal": true, "isReadOnly": false, "accountCapabilities": {}}},
                "primaryAccounts": {"urn:ietf:params:jmap:mail": "a"},
                "capabilities": {"urn:ietf:params:jmap:core": {"maxObjectsInGet": 500}}
            }))
        }

        async fn api(
            axum::Extension(ctl): axum::Extension<OofStubCtl>,
            body: String,
        ) -> axum::response::Response {
            let request: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            ctl.recorded.lock().unwrap().push(request.clone());
            let mut responses = Vec::new();
            for call in request
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                let result = match name {
                    "VacationResponse/get" => ctl.get_result.lock().unwrap().clone(),
                    "VacationResponse/set" => {
                        json!({"accountId": "a", "updated": {"singleton": null}})
                    }
                    _ => json!({"accountId": "a"}),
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
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let ctl = OofStubCtl {
            get_result: Arc::new(Mutex::new(get_result)),
            recorded: recorded.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl))
            .layer(axum::Extension(base.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base, recorded)
    }

    async fn oof_state_with_jmap(base: String) -> std::sync::Arc<crate::models::AppState> {
        use secrecy::SecretString;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        std::sync::Arc::new(crate::models::AppState::new(
            cfg,
            std::sync::Arc::new(storage),
        ))
    }

    /// [MS-ASCMD] §2.2.3.123: `OofMessage` is OPTIONAL, and an omitted message
    /// means "leave the reply alone". A bare `<Set><OofState>0</OofState></Set>`
    /// (the shape Outlook sends to switch auto-reply off) must not erase the
    /// stored reply: the gateway merges the stored settings before writing.
    #[tokio::test]
    async fn settings_oof_set_without_messages_preserves_stored_reply() {
        let (base, recorded) = spawn_oof_stub(serde_json::json!({
            "accountId": "a",
            "state": "v1",
            "list": [{"id": "singleton", "isEnabled": true, "textBody": "away"}]
        }))
        .await;
        let state = oof_state_with_jmap(base).await;
        let pw = SecretString::from("pw");
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>0</OofState></Set></Oof></Settings>"#;
        let text = response_text(
            handle_settings(
                &state,
                "user@example.com",
                &pw,
                &Wbxml::new(),
                false,
                "rid",
                body,
            )
            .await,
        )
        .await;
        assert!(text.contains("<Oof><Status>1</Status></Oof>"), "{text}");
        let rec = recorded.lock().unwrap().clone();
        let set_args = rec
            .iter()
            .flat_map(|r| {
                r.get("methodCalls")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
            })
            .find(|c| c.get(0).and_then(|v| v.as_str()) == Some("VacationResponse/set"))
            .map(|c| c[1].clone())
            .expect("a Set must write");
        let update = &set_args["update"]["singleton"];
        assert_eq!(update["isEnabled"], serde_json::json!(false));
        assert_eq!(
            update["textBody"],
            serde_json::json!("away"),
            "the stored reply must survive a bare disable: {update}"
        );
    }

    /// A read failure during the merge must FAIL the Set (Status 6) rather than
    /// write an empty reply, which would silently erase the user's message.
    #[tokio::test]
    async fn settings_oof_set_without_messages_fails_closed_on_read_error() {
        let (base, recorded) =
            spawn_oof_stub(serde_json::json!({"type": "serverFail", "description": "boom"})).await;
        let state = oof_state_with_jmap(base).await;
        let pw = SecretString::from("pw");
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:"><Oof><Set><OofState>1</OofState></Set></Oof></Settings>"#;
        let text = response_text(
            handle_settings(
                &state,
                "user@example.com",
                &pw,
                &Wbxml::new(),
                false,
                "rid",
                body,
            )
            .await,
        )
        .await;
        assert!(text.contains("<Oof><Status>6</Status></Oof>"), "{text}");
        assert!(
            !recorded.lock().unwrap().iter().any(|r| {
                r.get("methodCalls")
                    .and_then(|v| v.as_array())
                    .is_some_and(|calls| {
                        calls.iter().any(|c| {
                            c.get(0).and_then(|v| v.as_str()) == Some("VacationResponse/set")
                        })
                    })
            }),
            "a failed merge must not write settings"
        );
    }

    /// [MS-ASCMD] §2.2.3.45 / §2.2.3.46: Settings echoes a `Status` for BOTH
    /// the `DeviceInformation` and `DevicePassword` sections, and a
    /// DeviceInformation-only request must not be answered with an unsolicited
    /// `UserInformation` block. No `WWW-Authenticate` challenge and no global
    /// `Status` 142 is ever emitted for the no-op policy.
    #[tokio::test]
    async fn settings_echoes_device_information_and_device_password_status_one() {
        let state = test_ping_state().await;
        let request = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:">
  <DeviceInformation>
    <Set>
      <FriendlyName>Phone</FriendlyName>
      <Model>Pixel</Model>
      <OS>Android</OS>
    </Set>
  </DeviceInformation>
  <DevicePassword>
    <Set>
      <Password>secret</Password>
    </Set>
  </DevicePassword>
</Settings>"#;
        let response = handle_settings(
            &state,
            "user@example.com",
            &SecretString::from("pw"),
            &Wbxml::new(),
            false,
            "rid",
            request,
        )
        .await;
        assert!(
            response.headers().get("www-authenticate").is_none(),
            "Settings must never challenge for a no-op policy"
        );
        let text = response_text(response).await;
        assert!(
            text.contains("<DeviceInformation><Status>1</Status></DeviceInformation>"),
            "DeviceInformation must be echoed with Status 1: {text}"
        );
        assert!(
            text.contains("<DevicePassword><Status>1</Status></DevicePassword>"),
            "DevicePassword must answer Status 1: {text}"
        );
        assert!(
            !text.contains("<UserInformation>"),
            "a DeviceInformation-only request must not gain a UserInformation block: {text}"
        );
        assert!(
            !text.contains(">142<"),
            "no global 142 for a no-op policy: {text}"
        );

        // DeviceInformation WITHOUT DevicePassword: the `!has_device_information`
        // half of the unsolicited-UserInformation condition is what suppresses
        // the fallback here, so it needs its own case.
        let only_device_information = r#"<?xml version="1.0" encoding="utf-8"?>
<Settings xmlns="Settings:">
  <DeviceInformation>
    <Set>
      <FriendlyName>Phone</FriendlyName>
      <Model>Pixel</Model>
      <OS>Android</OS>
    </Set>
  </DeviceInformation>
</Settings>"#;
        let response = handle_settings(
            &state,
            "user@example.com",
            &SecretString::from("pw"),
            &Wbxml::new(),
            false,
            "rid",
            only_device_information,
        )
        .await;
        let text = response_text(response).await;
        assert!(
            text.contains("<DeviceInformation><Status>1</Status></DeviceInformation>"),
            "DeviceInformation must be echoed with Status 1: {text}"
        );
        assert!(
            !text.contains("<UserInformation>"),
            "DeviceInformation alone must not gain a UserInformation block: {text}"
        );
        assert!(
            !text.contains("<DevicePassword>"),
            "no DevicePassword block was requested: {text}"
        );
    }

    /// [MS-ASCMD] §2.2.1.11 / §6.25: a MeetingResponse with no `<Request>`
    /// child cannot produce a spec-shaped Result and is rejected with 400.
    #[tokio::test]
    async fn meeting_response_without_request_element_is_bad_request() {
        let state = test_sync_state().await;
        let response = handle_meeting_response(
            &state,
            "user@example.com",
            &SecretString::from("pw"),
            r#"<?xml version="1.0" encoding="utf-8"?><MeetingResponse xmlns="MeetingResponse:"></MeetingResponse>"#,
            &Wbxml::new(),
            false,
            "rid",
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    fn make_meeting_response(body: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><MeetingResponse xmlns="MeetingResponse:">{body}</MeetingResponse>"#
        )
    }

    async fn run_meeting_response(state: &Arc<crate::models::AppState>, xml: &str) -> String {
        let response = handle_meeting_response(
            state,
            "user@example.com",
            &SecretString::from("pw"),
            xml,
            &Wbxml::new(),
            false,
            "rid",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        response_text(response).await
    }

    /// [MS-ASCMD] §2.2.3.92.1: an InstanceId that passes schema validation
    /// but is not a valid dateTime yields Status 104 — the raw wire value is
    /// echoed back untouched.
    #[tokio::test]
    async fn meeting_response_malformed_instance_id_yields_104() {
        let state = test_sync_state().await;
        let xml = make_meeting_response(
            r#"<Request><UserResponse>1</UserResponse><RequestId>em-abc</RequestId><InstanceId>not-a-date</InstanceId></Request>"#,
        );
        let body = run_meeting_response(&state, &xml).await;
        assert!(
            body.contains("<Status>104</Status>"),
            "expected status 104, body: {body}"
        );
        assert!(
            body.contains("<RequestId>em-abc</RequestId>"),
            "body: {body}"
        );
        assert!(
            body.contains("<InstanceId>not-a-date</InstanceId>"),
            "body: {body}"
        );
    }

    /// [MS-ASCMD] §2.2.3.151 / §2.2.3.98.2 / §2.2.3.194: an address must be
    /// exactly one of RequestId / search:LongId, and UserResponse must be
    /// 1/2/3 — each violation is Status 2 per §2.2.3.177.9.
    #[tokio::test]
    async fn meeting_response_address_and_user_response_validation() {
        let state = test_sync_state().await;
        let xml = make_meeting_response(
            &[
                r#"<Request><UserResponse>1</UserResponse><RequestId>em-a</RequestId><LongId>em-b</LongId></Request>"#,
                r#"<Request><UserResponse>1</UserResponse></Request>"#,
                r#"<Request><UserResponse>7</UserResponse><RequestId>em-c</RequestId></Request>"#,
            ]
            .concat(),
        );
        let body = run_meeting_response(&state, &xml).await;
        assert_eq!(body.matches("<Result>").count(), 3, "body: {body}");
        assert_eq!(
            body.matches("<Status>2</Status>").count(),
            3,
            "body: {body}"
        );
    }

    /// [MS-ASCMD] §2.2.3.140/§2.2.3.141: ProposedStartTime and ProposedEndTime
    /// are an all-or-nothing pair — one without the other is Status 2.
    #[tokio::test]
    async fn meeting_response_lone_proposed_time_is_invalid() {
        let state = test_sync_state().await;
        let xml = make_meeting_response(
            r#"<Request><UserResponse>2</UserResponse><RequestId>em-a</RequestId><SendResponse><ProposedStartTime>2026-07-10T09:00:00.000Z</ProposedStartTime></SendResponse></Request>"#,
        );
        let body = run_meeting_response(&state, &xml).await;
        assert!(
            body.contains("<Status>2</Status>"),
            "expected status 2, body: {body}"
        );
    }

    /// [MS-ASCMD] §2.2.3.177.9 Status 2: the request references an item
    /// other than a meeting request, email, or calendar item — an unknown
    /// calendar address never touches the backend.
    #[tokio::test]
    async fn meeting_response_unknown_calendar_address_is_invalid_item() {
        let state = test_sync_state().await;
        let xml = make_meeting_response(
            r#"<Request><UserResponse>1</UserResponse><RequestId>cal-does-not-exist</RequestId></Request>"#,
        );
        let body = run_meeting_response(&state, &xml).await;
        assert!(
            body.contains("<Status>2</Status>"),
            "expected status 2, body: {body}"
        );
    }

    /// [MS-ASCMD] §2.2.3.177.9 Status 3: a server/backend failure resolving
    /// the addressed item. The test JMAP endpoint is unroutable, so an em-
    /// address deterministically fails with a server error, not Status 2.
    #[tokio::test]
    async fn meeting_response_unresolvable_email_address_is_server_error() {
        let state = test_sync_state().await;
        let xml = make_meeting_response(
            r#"<Request><UserResponse>1</UserResponse><RequestId>em-unreachable</RequestId></Request>"#,
        );
        let body = run_meeting_response(&state, &xml).await;
        assert!(
            body.contains("<Status>3</Status>"),
            "expected status 3, body: {body}"
        );
    }

    /// [MS-ASWBXML] code page 8: the rendered response must survive a full
    /// WBXML round-trip through the actual binary response path (as_wbxml)
    /// — the deployed clients receive this form.
    #[tokio::test]
    async fn meeting_response_handler_roundtrips_through_wbxml() {
        let state = test_sync_state().await;
        let xml = make_meeting_response(
            r#"<Request><UserResponse>1</UserResponse><RequestId>cal-does-not-exist</RequestId><InstanceId>2026-07-10T09:00:00.000Z</InstanceId></Request>"#,
        );
        let response = handle_meeting_response(
            &state,
            "user@example.com",
            &SecretString::from("pw"),
            &xml,
            &Wbxml::new(),
            true,
            "rid",
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("wbxml body");
        let decoded = Wbxml::new()
            .decode(&bytes)
            .expect("MeetingResponse WBXML response must decode");
        assert!(decoded.contains("<MeetingResponse"), "{decoded}");
        assert!(decoded.contains("<Status>2</Status>"), "{decoded}");
        assert!(
            decoded.contains("<InstanceId>2026-07-10T09:00:00.000Z</InstanceId>"),
            "{decoded}"
        );
    }

    /// In-memory AppState pointing at an unreachable loopback JMAP endpoint so
    /// every credential probe fails as a backend outage.
    async fn auth_outage_state() -> Arc<AppState> {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            caldav_base: String::new(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        Arc::new(AppState::new(cfg, Arc::new(storage)))
    }

    fn basic_auth_header_value(user: &str, pass: &str) -> HeaderValue {
        let encoded = BASE64.encode(format!("{user}:{pass}"));
        HeaderValue::from_str(&format!("Basic {encoded}")).unwrap()
    }

    /// A backend outage on the EAS front door must answer 503 + Retry-After,
    /// never 401 (which makes Outlook re-prompt for a password) — AUDIT.md §17.
    #[tokio::test]
    async fn handle_returns_503_not_401_when_auth_backend_is_down() {
        let state = auth_outage_state().await;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            basic_auth_header_value("user@example.com", "pw"),
        );
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let body = Bytes::from_static(b"<?xml version=\"1.0\"?><FolderSync xmlns=\"AirSync:\"><SyncKey>0</SyncKey></FolderSync>");

        let resp = handle(
            State(state),
            Method::POST,
            Query(HashMap::new()),
            headers,
            body,
        )
        .await;

        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "a backend outage must be retryable, not 401"
        );
        assert!(resp.headers().contains_key(header::RETRY_AFTER));
        assert!(!resp.headers().contains_key(header::WWW_AUTHENTICATE));
    }

    /// A backend outage that RESOLVES on the next request is not cached into a
    /// sticky rejection: the first probe answers 503, the very next one with the
    /// same credentials must authenticate and serve the request.
    #[tokio::test]
    async fn handle_backend_outage_is_not_cached_and_recovers() {
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Clone)]
        struct Ctl {
            base: String,
            up: Arc<AtomicBool>,
        }

        async fn session(axum::Extension(ctl): axum::Extension<Ctl>) -> axum::response::Response {
            if !ctl.up.load(Ordering::SeqCst) {
                return axum::response::Response::builder()
                    .status(503)
                    .body(axum::body::Body::empty())
                    .unwrap();
            }
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({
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
                    .unwrap(),
                ))
                .unwrap()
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mb-inbox"],"total":1}),
                    "Mailbox/get" => json!({"accountId":"a","state":"m1","list":[
                        {"id":"mb-inbox","name":"Inbox","role":"inbox","parentId":null,
                         "sortOrder":0,"totalEmails":0,"unreadEmails":0,"totalThreads":0,
                         "unreadThreads":0,"myRights":{"mayRead":true,"mayAddItems":true,
                         "mayRemoveItems":true,"maySetSeen":true,"maySetKeywords":true,
                         "mayCreateChild":false,"mayRename":false,"mayDelete":false,
                         "maySubmit":false}}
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
        let up = Arc::new(AtomicBool::new(false));
        let ctl = Ctl {
            base: base.clone(),
            up: up.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base,
            caldav_base: String::new(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            // Keep the probe rate cap out of the way: this test measures cache
            // stickiness, not probe spacing.
            auth_probe_min_interval_ms: 0,
            ..Default::default()
        };
        let state = Arc::new(AppState::new(cfg, Arc::new(storage)));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            basic_auth_header_value("user@example.com", "pw"),
        );
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        // The front door decodes the body as WBXML unconditionally, so a real
        // encoded FolderSync prime is required to reach the handler.
        let body = Bytes::from(
            Wbxml::new()
                .encode(
                    r#"<?xml version="1.0" encoding="utf-8"?><FolderSync xmlns="FolderHierarchy:"><SyncKey>0</SyncKey></FolderSync>"#,
                )
                .expect("encode FolderSync prime"),
        );
        let mut query = HashMap::new();
        query.insert("Cmd".to_string(), "FolderSync".to_string());
        query.insert("DeviceId".to_string(), "dev-recover".to_string());
        query.insert("SyncKey".to_string(), "0".to_string());

        let first = handle(
            State(state.clone()),
            Method::POST,
            Query(query.clone()),
            headers.clone(),
            body.clone(),
        )
        .await;
        assert_eq!(
            first.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "the first probe must see the outage"
        );

        // The backend recovers; the SAME credentials must now authenticate.
        up.store(true, Ordering::SeqCst);
        let second = handle(State(state), Method::POST, Query(query), headers, body).await;
        assert_eq!(
            second.status(),
            StatusCode::OK,
            "the outage must not be cached: the second request must authenticate"
        );
        let second_is_wbxml = second
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("wbxml"));
        let text = if second_is_wbxml {
            let bytes = axum::body::to_bytes(second.into_body(), usize::MAX)
                .await
                .expect("response body");
            Wbxml::new()
                .decode(&bytes)
                .expect("decode FolderSync response")
        } else {
            response_text(second).await
        };
        assert!(
            text.contains("<FolderSync") && text.contains("<SyncKey>"),
            "the recovered request must serve the folder hierarchy, got: {text}"
        );
    }

    #[test]
    fn server_error_retry_status_gated_on_protocol_version() {
        // 111 is only valid for 14.0+ ([MS-ASCMD] §2.2.3.177.8); 2.5/12.0/12.1
        // must get a bare HTTP 503 with no status element.
        assert!(!eas_supports_server_error_retry("12.0"));
        assert!(!eas_supports_server_error_retry("12.1"));
        assert!(!eas_supports_server_error_retry("2.5"));
        assert!(eas_supports_server_error_retry("14.0"));
        assert!(eas_supports_server_error_retry("14.1"));
        assert!(eas_supports_server_error_retry("16.0"));
        assert!(eas_supports_server_error_retry("16.1"));
        // A bare major treats as the base version; garbage is unsupported.
        assert!(eas_supports_server_error_retry("16"));
        assert!(!eas_supports_server_error_retry("garbage"));
        assert!(!eas_supports_server_error_retry(""));
    }

    async fn outage_response_for_version(version: Option<&str>) -> Response {
        let state = auth_outage_state().await;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            basic_auth_header_value("user@example.com", "pw"),
        );
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        if let Some(v) = version {
            headers.insert(
                "MS-ASProtocolVersion",
                HeaderValue::from_str(v).expect("version header"),
            );
        }
        let body = Bytes::from_static(b"<?xml version=\"1.0\"?><FolderSync xmlns=\"AirSync:\"><SyncKey>0</SyncKey></FolderSync>");
        handle(
            State(state),
            Method::POST,
            Query(HashMap::new()),
            headers,
            body,
        )
        .await
    }

    #[tokio::test]
    async fn outage_omits_status_111_for_12_1() {
        let resp = outage_response_for_version(Some("12.1")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp.headers().contains_key(header::RETRY_AFTER));
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            body.is_empty(),
            "12.1 must get a bare 503 (no Status 111), got {:?}",
            String::from_utf8_lossy(&body)
        );
    }

    #[tokio::test]
    async fn outage_includes_status_111_for_16_1() {
        let resp = outage_response_for_version(Some("16.1")).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(">111<"),
            "16.1 must get Status 111, got {text}"
        );
    }

    #[tokio::test]
    async fn outage_without_version_header_is_bare_503() {
        let resp = outage_response_for_version(None).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            body.is_empty(),
            "an unknown protocol version must get the widest-compat bare 503"
        );
    }

    /// §11: Search `<Options>` parsing — Range echo from within `<Store>`.
    #[test]
    fn test_search_request_range_from_options() {
        let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>10-19</Range><MaxItems>5</MaxItems></Options></Store></Search>"#;
        let req = parse_search_request(xml);
        assert_eq!(req.store_name, "Mailbox");
        assert_eq!(req.query_text.as_deref(), Some("test"));
        assert_eq!(req.range_start, 10);
        assert_eq!(req.range_end, 19);
        assert_eq!(req.max_items, Some(5));
    }

    /// §11: Search `<Options>` — missing Range defaults to 0-99.
    #[test]
    fn test_search_request_default_range() {
        let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query></Store></Search>"#;
        let req = parse_search_request(xml);
        assert_eq!(req.range_start, 0);
        assert_eq!(req.range_end, 99);
        assert_eq!(req.max_items, None);
    }

    /// §11: Search `<Options>` — Range without MaxItems.
    #[test]
    fn test_search_request_range_no_max_items() {
        let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>20-39</Range></Options></Store></Search>"#;
        let req = parse_search_request(xml);
        assert_eq!(req.range_start, 20);
        assert_eq!(req.range_end, 39);
        assert_eq!(req.max_items, None);
    }

    /// §11: Search `<Options>` — GAL store with Range/MaxItems.
    #[test]
    fn test_search_request_gal_store_range() {
        let xml = r#"<Search xmlns="Search:"><Store><Name>GAL</Name><Query>smith</Query><Options><Range>0-49</Range><MaxItems>10</MaxItems></Options></Store></Search>"#;
        let req = parse_search_request(xml);
        assert_eq!(req.store_name, "GAL");
        assert_eq!(req.query_text.as_deref(), Some("smith"));
        assert_eq!(req.range_start, 0);
        assert_eq!(req.range_end, 49);
        assert_eq!(req.max_items, Some(10));
    }

    /// §11: `search_response_envelope` echoes Range and Total correctly.
    #[test]
    fn test_search_response_envelope_range_and_total() {
        let response = search_response_envelope(
            "1",
            Some("0-4"),
            Some(42),
            "<Result><AirSync:Class>Email</AirSync:Class><LongId>em-abc</LongId><AirSync:CollectionId>2</AirSync:CollectionId><Properties/></Result>",
            "",
        );
        assert!(response.contains("<Range>0-4</Range>"), "{response}");
        assert!(response.contains("<Total>42</Total>"), "{response}");
        assert!(response.contains("<Status>1</Status>"), "{response}");
    }

    /// §11: A Range whose end is `usize::MAX` is capped so `range_end + 1`
    /// (GAL bound) and `range_end - range_start + 1` (window length) never
    /// overflow (§11, CodeRabbit stability review on PR #2007).
    #[test]
    fn test_search_request_range_end_capped_below_usize_max() {
        let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>0-18446744073709551615</Range></Options></Store></Search>"#;
        let req = parse_search_request(xml);
        assert_eq!(req.range_end, usize::MAX - 1);
        assert_eq!(req.range_start, 0);
    }

    /// §11: A malformed Range where start > end clamps start to end (zero-width
    /// window) instead of underflowing.
    #[test]
    fn test_search_request_range_start_clamped_to_end() {
        let xml = r#"<Search xmlns="Search:"><Store><Name>Mailbox</Name><Query>test</Query><Options><Range>50-10</Range></Options></Store></Search>"#;
        let req = parse_search_request(xml);
        assert_eq!(req.range_start, 10);
        assert_eq!(req.range_end, 10);
    }

    /// §11: DocumentLibrary store → status 11 (not served).
    #[test]
    fn test_search_document_library_status_11() {
        let xml = r#"<?xml version="1.0"?>
<Search xmlns="Search:"><Store><Name>DocumentLibrary</Name><Query>test</Query></Store></Search>"#;
        let req = parse_search_request(xml);
        assert_eq!(req.store_name, "DocumentLibrary");
        // handle_search returns status 11 for non-Mailbox/GAL stores.
        assert_ne!(req.store_name, "Mailbox");
        assert!(!req.store_name.eq_ignore_ascii_case("GAL"));
    }

    /// §11: `handle_search` exercises the DocumentLibrary path and returns
    /// protocol status 11 ("FolderSync required") — not just a store-name
    /// check. A DocumentLibrary store is not served even with no backend
    /// configured.
    #[tokio::test]
    async fn test_search_document_library_handle_returns_status_11() {
        use crate::models::AppState;
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: "http://127.0.0.1:1".to_string(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
        let wbxml = Wbxml::new();
        let xml = r#"<Search xmlns="Search:"><Store><Name>DocumentLibrary</Name><Query>test</Query></Store></Search>"#;
        let resp = handle_search(
            &state,
            "user@example.com",
            SecretString::from("pw"),
            xml,
            &wbxml,
            false,
            "test-request",
        )
        .await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Status>11</Status>"),
            "DocumentLibrary search must return status 11, got: {text}"
        );
    }

    /// A clipped initial sync whose resume-cursor write fails must FAIL CLOSED:
    /// the next non-zero Sync would otherwise find no cursor, route to the
    /// DELTA path from the first page's query state, and never deliver the
    /// messages on the later pages.
    #[tokio::test]
    async fn test_email_initial_sync_fails_closed_when_cursor_persist_fails() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS0","ids":["m1","m2"],"total":3,"position":0})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D0","list":[
                        {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"},
                        {"id":"m2","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s2","receivedAt":"2026-01-01T00:00:00Z"}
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // Poison the cursor write so a clipped prime cannot persist its resume
        // point. The mailbox (total 3) exceeds the window (2), so the prime is
        // clipped and MUST persist the cursor before acknowledging.
        sqlx::query(
            "CREATE TRIGGER poison_cursor BEFORE INSERT ON email_sync_cursor \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "0",
            window: 2,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;

        assert!(
            result.is_err(),
            "a failed cursor write on a clipped prime must fail closed: {result:?}"
        );
        assert!(
            state
                .storage
                .get_email_sync_cursor(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "no cursor row may exist when the persist failed"
        );
    }

    /// A failed keyword-baseline capture must FAIL CLOSED the initial prime:
    /// `Email/queryChanges` cannot report a flag-only edit, so a prime that
    /// proceeds without a baseline would silently drop a flag edit made before
    /// the rotating scan first reaches the message.
    #[tokio::test]
    async fn test_email_initial_sync_fails_closed_when_baseline_capture_fails() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D0","list":[
                        {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"}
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        sqlx::query(
            "CREATE TRIGGER poison_kw BEFORE INSERT ON email_keyword_baseline \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "0",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;

        assert!(
            result.is_err(),
            "a failed keyword-baseline capture must fail the prime closed: {result:?}"
        );
        assert!(
            state
                .storage
                .get_email_sync_cursor(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "the prime must not acknowledge (no cursor) when the baseline capture failed"
        );
    }

    /// An initial prime must SEED the flag baseline for every message it
    /// delivers as an `<Add>`: a message that arrived during pagination is
    /// absent from the baseline captured at the start of the sync, and the
    /// bounded rotating scan records a first observation WITHOUT a `<Change>`,
    /// so a flag edit made before the scan reaches the message would be silently
    /// dropped. The delivered keywords must therefore be recorded.
    #[tokio::test]
    async fn test_email_initial_sync_seeds_keyword_baseline_for_delivered_adds() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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
                let args = call.get(1).cloned().unwrap_or(Value::Null);
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                    }
                    "Email/get" => {
                        // The baseline CAPTURE requests only `["keywords"]` and
                        // sees a STALE flag set; the delivery fetch requests the
                        // full property set and sees the CURRENT set. Only the
                        // delivered-Add seed can make the final baseline match
                        // the current set.
                        let only_keywords = args
                            .get("properties")
                            .and_then(|v| v.as_array())
                            .map(|a| a.len() == 1 && a[0].as_str() == Some("keywords"))
                            .unwrap_or(false);
                        if only_keywords {
                            json!({"accountId":"a","state":"D0","list":[
                                {"id":"m1","keywords":{"$seen":true}}
                            ]})
                        } else {
                            json!({"accountId":"a","state":"D0","list":[
                                {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{"$seen":true,"$flagged":true},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"}
                            ]})
                        }
                    }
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "0",
            window: 10,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;
        assert!(result.is_ok(), "initial prime must succeed: {result:?}");

        let seeded = state
            .storage
            .get_email_keyword(owner, &scoped, "m1")
            .await
            .unwrap();
        let mut expected = vec!["$flagged".to_string(), "$seen".to_string()];
        expected.sort();
        assert_eq!(
            seeded,
            Some(expected),
            "the delivered <Add>'s keywords must be seeded into the flag baseline"
        );
    }

    /// A DRAINED initial Sync whose `sync_state` write fails must FAIL CLOSED:
    /// the client is told to continue from a fresh SyncKey, and its next
    /// non-zero Sync routes to the DELTA path. If the query-state token was not
    /// stored, that delta starts from an empty state, answers an empty success
    /// window, and the mailbox stays unprimed until a manual re-prime.
    #[tokio::test]
    async fn test_email_initial_sync_fails_closed_when_state_write_fails() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D0","list":[
                        {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"}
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // Poison the SyncKey/state write. The mailbox (total 1) fits the window
        // (512), so the prime DRAINS and MUST persist the state token before
        // acknowledging.
        sqlx::query(
            "CREATE TRIGGER poison_state BEFORE INSERT ON sync_state \
             BEGIN SELECT RAISE(ABORT, 'poisoned'); END;",
        )
        .execute(state.storage.pool())
        .await
        .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "0",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;

        assert!(
            result.is_err(),
            "a failed state write on a drained prime must fail closed: {result:?}"
        );
    }

    /// [MS-ASCMD] §2.2.3.72: a Sync with `<GetChanges>0</GetChanges>` asks only
    /// for the client's own mutations to be acknowledged. Nothing may be
    /// delivered OR consumed — the previous query token must survive, so the
    /// queued change still reaches the client on its next GetChanges=1 Sync.
    #[tokio::test]
    async fn test_email_sync_get_changes_false_acknowledges_without_consuming_the_feed() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            seen: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            ctl.seen.lock().unwrap().push(req.clone());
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS0","ids":["m1"],"total":1,"position":0})
                    }
                    // One message arrived after the prime: the delta from QS0
                    // must report it.
                    "Email/queryChanges" => json!({
                        "accountId":"a","oldQueryState":"QS0","newQueryState":"QS1",
                        "added":[{"id":"m2","index":0}]
                    }),
                    "Email/get" => json!({"accountId":"a","state":"D0","list":[
                        {"id":"m1","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s1","receivedAt":"2026-01-01T00:00:00Z"},
                        {"id":"m2","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s2","receivedAt":"2026-01-02T00:00:00Z"}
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
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ctl = Ctl {
            base: base.clone(),
            seen: seen.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-gc");
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();

        // Prime: one message, drained, token QS0.
        let prime = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "0",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("prime must succeed");
        assert!(prime.contains("<Status>1</Status>"), "prime: {prime}");
        let prime_key = extract_first_tag_text(&prime, b"SyncKey")
            .expect("prime key")
            .to_string();
        let stored = state
            .storage
            .get_sync_key(owner, &scoped)
            .await
            .unwrap()
            .expect("stored key");
        assert_eq!(stored.1.as_deref(), Some("QS0"), "prime stores the token");

        // GetChanges=0 with the client's key: acknowledged, nothing delivered.
        let ack = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: &prime_key,
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: false,
        })
        .await
        .expect("acknowledgement must succeed");
        assert!(ack.contains("<Status>1</Status>"), "ack: {ack}");
        assert!(
            !ack.contains("<Commands>"),
            "GetChanges=0 must deliver nothing: {ack}"
        );
        let ack_key = extract_first_tag_text(&ack, b"SyncKey")
            .expect("ack key")
            .to_string();
        assert_ne!(ack_key, prime_key, "the key must still rotate");
        let after_ack = state
            .storage
            .get_sync_key(owner, &scoped)
            .await
            .unwrap()
            .expect("stored key after ack");
        assert_eq!(after_ack.0, ack_key, "the new key is persisted");
        assert_eq!(
            after_ack.1.as_deref(),
            Some("QS0"),
            "the query token must NOT be consumed by a GetChanges=0 Sync"
        );

        // The next GetChanges=1 Sync from the acknowledged key still diffs from
        // the PRE-ack query state, so the change that arrived in between is
        // requested (not skipped).
        let before = seen.lock().unwrap().len();
        let delta = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: &ack_key,
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("delta must succeed");
        assert!(delta.contains("<Status>1</Status>"), "delta: {delta}");
        let queried_from: Vec<String> = seen.lock().unwrap()[before..]
            .iter()
            .flat_map(|req| {
                req.get("methodCalls")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default()
            })
            .filter(|call| call.get(0).and_then(|v| v.as_str()) == Some("Email/queryChanges"))
            .filter_map(|call| {
                call.get(1)
                    .and_then(|args| args.get("sinceQueryState"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .collect();
        assert_eq!(
            queried_from,
            vec!["QS0".to_string()],
            "the delta must resume from the pre-ack state, not a consumed one (delta: {delta})"
        );
    }

    /// A transient JMAP account lookup failure on the FIRST email Sync must FAIL
    /// CLOSED, not be acknowledged with a fresh (unstored) SyncKey: the client's
    /// next non-zero Sync would then enter the delta path with no state and
    /// receive repeated empty-success windows, so the mailbox is never primed.
    #[tokio::test]
    async fn test_email_initial_sync_fails_closed_when_account_lookup_fails() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use std::sync::Arc as StdArc;

        // The session endpoint 500s, so `get_account_id` (which reads the
        // session) errors before any Email/query runs.
        async fn session() -> axum::response::Response {
            axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("backend down"))
                .unwrap()
        }

        async fn api(_body: String) -> axum::response::Response {
            axum::response::Response::builder()
                .status(500)
                .body(axum::body::Body::from("backend down"))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "0",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;

        assert!(
            result.is_err(),
            "a failed JMAP account lookup must fail the prime closed: {result:?}"
        );
    }

    /// A transient cursor READ failure must FAIL the routing decision closed:
    /// flattening it to "no cursor" would route a clipped-prime continuation to
    /// the delta path from the first page's query state (which already covers
    /// the not-yet-delivered tail), permanently skipping those messages.
    #[tokio::test]
    async fn test_email_sync_fails_closed_when_cursor_read_fails() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS0","ids":[],"total":0,"position":0})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D0","list":[]}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // A matching key so the routing key-validation passes and the cursor
        // read is actually reached.
        state
            .storage
            .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
            .await
            .unwrap();
        // Poison the cursor read so routing cannot decide.
        sqlx::query("DROP TABLE email_sync_cursor")
            .execute(state.storage.pool())
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "contkey",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;

        assert!(
            result.is_err(),
            "a failed cursor read must fail the sync closed: {result:?}"
        );
    }

    /// The initial-sync handler re-reads the resume cursor after the routing
    /// guard already did. That SECOND read must fail closed too: flattening it
    /// to "no cursor" would restart the walk from position 0 with no anchor or
    /// base state, re-deriving every already-delivered page and re-capturing
    /// the keyword baseline.
    #[tokio::test]
    async fn test_email_initial_sync_fails_closed_when_cursor_reread_fails() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            _body: String,
        ) -> axum::response::Response {
            let resp = json!({"methodResponses": [], "sessionState": "s"});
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // Poison the cursor read the handler itself performs.
        sqlx::query("DROP TABLE email_sync_cursor")
            .execute(state.storage.pool())
            .await
            .unwrap();

        let jmap = state.jmap_client.as_ref().unwrap().clone();
        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_initial_sync(
            &EmailSyncCtx {
                state: &state,
                jmap: &jmap,
                account_id: "a",
                username: owner,
                password: &password,
                collection_id: "2",
                state_collection_id: &scoped,
                window: 512,
                options: &options,
                conversation_mode: false,
                mailbox_id: None,
                delta_mailbox_id: Some("mbx-inbox"),
            },
            "inbox",
        )
        .await;

        assert!(
            result.is_err(),
            "the initial-sync cursor re-read must fail closed, not restart the walk: {result:?}"
        );
    }

    /// A continuation of a clipped initial sync must pin its page on the last
    /// delivered message with an RFC 8620 §5.5 `anchor` (+`anchorOffset: 1`),
    /// not a numeric `position` — a concurrent deletion would otherwise shift
    /// the tail below the stale offset and skip a message forever.
    #[tokio::test]
    async fn test_email_initial_sync_continuation_uses_anchor() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            queries: StdArc<std::sync::Mutex<Vec<Value>>>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                if name == "Email/query" {
                    ctl.queries
                        .lock()
                        .unwrap()
                        .push(call.get(1).cloned().unwrap_or(Value::Null));
                }
                let result = match name {
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS1","ids":["m3"],"total":5,"position":3})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D1","list":[
                        {"id":"m3","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s3","receivedAt":"2026-01-01T00:00:00Z"}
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
        let ctl = Ctl {
            base: base.clone(),
            queries: StdArc::new(std::sync::Mutex::new(Vec::new())),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // A clipped prime left a cursor pinned on m2 (the last delivered id),
        // committing the cursor AND the continuation SyncKey together.
        state
            .storage
            .set_email_sync_cursor(owner, &scoped, 2, Some("QS0"), Some("m2"))
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "contkey",
            window: 2,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("continuation sync");

        assert!(
            xml.contains("<Add><ServerId>em-m3</ServerId>"),
            "the continuation must deliver the next message: {xml}"
        );
        let queries = ctl.queries.lock().unwrap().clone();
        let anchored = queries.iter().any(|q| {
            q.get("anchor").and_then(|v| v.as_str()) == Some("m2")
                && q.get("anchorOffset").and_then(|v| v.as_i64()) == Some(1)
        });
        assert!(
            anchored,
            "the continuation must pin its page on the last delivered id via anchor/anchorOffset: {queries:?}"
        );
    }

    /// A non-zero SyncKey that does not match the key the collection last
    /// issued is REJECTED with Status 3 + SyncKey 0, and no JMAP work runs.
    /// This covers a prime CONTINUATION whose response was LOST: the clipped
    /// prime committed its cursor and key atomically, so a retry carrying the
    /// PREVIOUS key must NOT resume from the advanced cursor (that would skip the
    /// lost page, and those messages are already inside the initial query state,
    /// so no later delta recovers them).
    #[tokio::test]
    async fn test_email_sync_rejects_stale_sync_key_with_status_3() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            hits: StdArc<std::sync::atomic::AtomicUsize>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            _body: String,
        ) -> axum::response::Response {
            ctl.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            axum::response::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({"methodResponses": [], "sessionState": "s"}))
                        .unwrap(),
                ))
                .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let ctl = Ctl {
            base: base.clone(),
            hits: StdArc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // The clipped prime committed the cursor AND the key `K1`; the client
        // retries with the PREVIOUS key `K0`.
        state
            .storage
            .set_email_sync_cursor(owner, &scoped, 2, Some("QS0"), Some("m2"))
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, &scoped, "K1", Some("QS0"))
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "K0",
            window: 2,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("a stale key is answered, not errored");

        assert!(
            xml.contains("<Status>3</Status>") && xml.contains("<SyncKey>0</SyncKey>"),
            "a stale SyncKey must force a re-prime (Status 3 + SyncKey 0): {xml}"
        );
        assert_eq!(
            ctl.hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a rejected stale key must not touch the backend"
        );
    }

    /// When the anchor no longer exists the server answers `anchorNotFound`;
    /// the continuation must NOT resume from a numeric `position` — more than
    /// the anchor may have been deleted above the stored offset, so a numeric
    /// resume can skip an undelivered message (permanently, since it is already
    /// inside the initial query state). It restarts the page from the HEAD
    /// (position 0, no anchor) and re-delivers the prefix, which the client
    /// deduplicates by ServerId.
    #[tokio::test]
    async fn test_email_initial_sync_anchor_not_found_restarts_from_head() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

        #[derive(Clone)]
        struct Ctl {
            base: String,
            queries: StdArc<std::sync::Mutex<Vec<Value>>>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let calls = req
                .get("methodCalls")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            // Stalwart rejects the whole request when the anchor is gone: BOTH
            // the Email/query and the Email/get that back-references it carry
            // the `anchorNotFound` error (RFC 8620 §5.5/§3.7).
            let request_has_gone_anchor = calls.iter().any(|c| {
                c.get(1)
                    .and_then(|a| a.get("anchor"))
                    .and_then(|v| v.as_str())
                    == Some("gone")
            });
            let mut responses = Vec::new();
            for call in calls {
                let name = call.get(0).and_then(|v| v.as_str()).unwrap_or("");
                let cid = call.get(2).and_then(|v| v.as_str()).unwrap_or("c0");
                if name == "Email/query" {
                    ctl.queries
                        .lock()
                        .unwrap()
                        .push(call.get(1).cloned().unwrap_or(Value::Null));
                }
                let result = if request_has_gone_anchor {
                    json!({"type":"anchorNotFound"})
                } else {
                    match name {
                        "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                        "Email/query" => {
                            json!({"accountId":"a","queryState":"QS1","ids":["m3"],"total":5,"position":2})
                        }
                        "Email/get" => json!({"accountId":"a","state":"D1","list":[
                            {"id":"m3","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s3","receivedAt":"2026-01-01T00:00:00Z"}
                        ]}),
                        _ => json!({"accountId":"a"}),
                    }
                };
                let method = if request_has_gone_anchor {
                    "error".to_string()
                } else {
                    name.to_string()
                };
                responses.push(json!([method, result, cid]));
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
        let ctl = Ctl {
            base: base.clone(),
            queries: StdArc::new(std::sync::Mutex::new(Vec::new())),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl.clone()));
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // The pinned anchor (the last delivered id of the previous window) was
        // deleted from the mailbox meanwhile; the stored offset (2) is the
        // index PAST that window. The continuation SyncKey is committed with it.
        state
            .storage
            .set_email_sync_cursor(owner, &scoped, 2, Some("QS0"), Some("gone"))
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "contkey",
            window: 2,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("continuation sync");

        assert!(
            xml.contains("<Add><ServerId>em-m3</ServerId>"),
            "a vanished anchor must restart from the head and still deliver: {xml}"
        );
        // The anchored attempt is recorded, then the restart: the fallback
        // Email/query must carry `position == 0` (the head) and NO anchor, so it
        // cannot skip an undelivered message the deleted anchor's numeric
        // offset would have jumped over.
        let queries = ctl.queries.lock().unwrap().clone();
        let fallback = queries
            .iter()
            .find(|q| q.get("anchor").is_none())
            .expect("a fallback (anchor-less) Email/query must be issued");
        assert_eq!(
            fallback.get("position").and_then(|v| v.as_u64()),
            Some(0),
            "the fallback must restart from the head (position 0): {queries:?}"
        );
        assert!(
            queries
                .iter()
                .any(|q| q.get("anchor").and_then(|v| v.as_str()) == Some("gone")),
            "the first attempt must still pin the (now-gone) anchor: {queries:?}"
        );
    }

    /// An anchored continuation page that returns NO items terminates the walk
    /// even when `total` has grown (mail arriving mid-sync). Without this the
    /// `position + delivered < total` test would spin a fresh empty window
    /// forever; the messages that arrived are delivered by the delta from the
    /// first window's state instead.
    #[tokio::test]
    async fn test_email_initial_sync_empty_anchored_page_terminates() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    // The anchor was the oldest match: zero items, but `total`
                    // grew to 5 from mail that arrived during pagination.
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS1","ids":[],"total":5,"position":5})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D1","list":[]}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        state
            .storage
            .set_email_sync_cursor(owner, &scoped, 5, Some("QS0"), Some("m5"))
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "contkey",
            window: 2,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("continuation sync");

        assert!(xml.contains("<Status>1</Status>"), "sync succeeds: {xml}");
        assert!(
            !xml.contains("<MoreAvailable/>"),
            "an empty anchored page must terminate the walk, not spin forever: {xml}"
        );
        assert!(
            state
                .storage
                .get_email_sync_cursor(owner, &scoped)
                .await
                .unwrap()
                .is_none(),
            "the drained cursor must be cleared"
        );
    }

    /// The `remaining` decision (and the stored fallback cursor) must use the
    /// RFC 8620 §5.5 response `position`, not a locally accumulated numeric
    /// offset. When a message before the anchor is deleted, the anchor's live
    /// index drops BELOW the stored offset; a stale-offset subtraction would
    /// then report "drained" while items remain and drop them permanently
    /// (they are already covered by the first window's query state, so the
    /// delta never re-reports them).
    #[tokio::test]
    async fn test_email_initial_sync_uses_authoritative_query_position() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mbx-inbox"],"total":1}),
                    // The anchor now sits at index 4 (a message before it was
                    // deleted), so the AUTHORITATIVE position is 4 — below the
                    // stored offset of 5. Two items delivered from index 4 with
                    // total 7 leaves ONE item (index 6) undelivered.
                    "Email/query" => {
                        json!({"accountId":"a","queryState":"QS1","ids":["m6","m7"],"total":7,"position":4})
                    }
                    "Email/get" => json!({"accountId":"a","state":"D1","list":[
                        {"id":"m6","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s6","receivedAt":"2026-01-01T00:00:00Z"},
                        {"id":"m7","mailboxIds":{"mbx-inbox":true},"keywords":{},"subject":"s7","receivedAt":"2026-01-01T00:00:00Z"}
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        let scoped = scoped_collection_id("2", "dev-1");
        // A clipped prime left a cursor at numeric offset 5 pinned on m5,
        // committing the cursor and the continuation SyncKey together.
        state
            .storage
            .set_email_sync_cursor(owner, &scoped, 5, Some("QS0"), Some("m5"))
            .await
            .unwrap();
        state
            .storage
            .set_sync_key(owner, &scoped, "contkey", Some("QS0"))
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let xml = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "2",
            state_collection_id: &scoped,
            incoming_sync_key: "contkey",
            window: 2,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await
        .expect("continuation sync");

        assert!(
            xml.contains("<MoreAvailable/>"),
            "an undelivered tail must keep the walk open (authoritative position): {xml}"
        );
        // The stored fallback offset must be the authoritative 4 + 2 = 6, not
        // the stale 5 + 2 = 7.
        let (position, _, anchor) = state
            .storage
            .get_email_sync_cursor(owner, &scoped)
            .await
            .unwrap()
            .expect("cursor persists while a tail remains");
        assert_eq!(
            position, 6,
            "the stored fallback offset must be the authoritative position"
        );
        assert_eq!(
            anchor.as_deref(),
            Some("m7"),
            "anchor pins the last delivered"
        );
    }

    /// A transient `get_folder` failure while resolving a non-system
    /// CollectionId must FAIL CLOSED (Status 5), not be conflated with an
    /// unmapped collection — answering Status 1 with no cursor/query state
    /// would make every later non-zero Sync take the empty-state path and skip
    /// the folder's existing mail until a manual re-prime.
    #[tokio::test]
    async fn test_email_sync_fails_closed_when_folder_read_fails() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        async fn api(
            axum::Extension(_ctl): axum::Extension<Ctl>,
            _body: String,
        ) -> axum::response::Response {
            // The folder read fails before any JMAP call; answer generically.
            let resp = json!({"methodResponses": [], "sessionState": "s"});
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .unwrap();
        storage.init_schema().await.unwrap();
        let cfg = crate::config::Config {
            jmap_base: base.clone(),
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));

        let owner = "u@example.com";
        // A user-created folder CollectionId (not a system id) forces the
        // folder_map read; poison it so the read errors.
        let scoped = scoped_collection_id("f-user-1", "dev-1");
        sqlx::query("DROP TABLE folder_map")
            .execute(state.storage.pool())
            .await
            .unwrap();

        let password = SecretString::from("pw");
        let options = crate::eas_sync_options::EasSyncCollectionOptions::default();
        let result = handle_email_sync(&EmailSyncRequestCtx {
            state: &state,
            username: owner,
            password: &password,
            collection_id: "f-user-1",
            state_collection_id: &scoped,
            incoming_sync_key: "0",
            window: 512,
            options: Some(&options),
            conversation_mode: false,
            get_changes: true,
        })
        .await;

        assert!(
            result.is_err(),
            "a folder-read failure must fail the Sync closed, not answer empty: {result:?}"
        );
    }

    /// [MS-ASCMD] §2.2.3.177.10 MoveItems per-item status matrix, end to end
    /// against a JMAP stub: 3 success, 1 invalid source item (absent or not in
    /// SrcFldId), 2 invalid destination (Outbox, unmapped folder), 4 same
    /// source and destination, 7 retryable backend failure; plus the root
    /// Status 5 for a request carrying no `<Move>` at all.
    #[tokio::test]
    async fn test_move_items_status_matrix_and_source_membership() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;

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

        // One stub answers every JMAP call the move path makes: role lookup
        // (Mailbox/query), membership + source read (Email/get) and the move
        // itself (Email/set). `m-fail` is refused by Email/set so the move
        // reports a retryable failure.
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
                            "inbox" => json!(["mb-inbox"]),
                            "sent" => json!(["mb-sent"]),
                            _ => json!([]),
                        };
                        json!({"accountId": "a", "ids": ids})
                    }
                    "Email/get" => {
                        let ids = args
                            .get("ids")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let id = ids
                            .first()
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if id == "m-gone" {
                            json!({"accountId": "a", "list": [], "notFound": ["m-gone"]})
                        } else {
                            json!({
                                "accountId": "a",
                                "state": "e1",
                                "list": [{
                                    "id": id,
                                    "threadId": "t1",
                                    "mailboxIds": {"mb-inbox": true},
                                    "keywords": {},
                                    "size": 1,
                                    "receivedAt": "2026-01-01T00:00:00Z",
                                }],
                            })
                        }
                    }
                    "Email/set" => {
                        let update = args
                            .get("update")
                            .and_then(|v| v.as_object())
                            .cloned()
                            .unwrap_or_default();
                        let mut updated = serde_json::Map::new();
                        let mut not_updated = serde_json::Map::new();
                        for id in update.keys() {
                            if id == "m-fail" {
                                not_updated.insert(id.clone(), json!({"type": "forbiddenToSend"}));
                            } else {
                                updated.insert(id.clone(), Value::Null);
                            }
                        }
                        json!({
                            "accountId": "a",
                            "updated": Value::Object(updated),
                            "notUpdated": Value::Object(not_updated),
                        })
                    }
                    _ => json!({"accountId": "a"}),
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

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
        let owner = "move-items@example.com";
        // A user-created mail folder is addressable as a move destination.
        state
            .storage
            .upsert_folder_journaled(
                crate::storage::FolderUpsertParams {
                    owner,
                    server_id: "mb-custom",
                    parent_id: "0",
                    display_name: "Custom",
                    folder_type: 12,
                    backend_kind: "jmap",
                    backend_id: "mb-custom",
                },
                "folder-add",
            )
            .await
            .expect("persist folder");

        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<MoveItems xmlns="Move:">
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>2</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>6</DstFldId></Move>
  <Move><SrcMsgId>em-m-gone</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m-fail</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>mb-unmapped</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>mb-custom</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>1</SrcFldId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>calendar</SrcFldId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>2</SrcFldId><DstFldId>1</DstFldId></Move>
  <Move><SrcMsgId>cal-1</SrcMsgId><SrcFldId>1</SrcFldId><DstFldId>5</DstFldId></Move>
  <Move><SrcMsgId>em-m1</SrcMsgId><DstFldId>5</DstFldId></Move>
</MoveItems>"#;
        let password = SecretString::from("pw");
        let text = response_text(
            handle_move_items(&state, owner, &password, xml, &Wbxml::new(), false, "move").await,
        )
        .await;

        // The per-item `<Response>` elements are emitted in request order, so
        // the status sequence pins each decision independently.
        let statuses: Vec<String> = text
            .split("<Response>")
            .skip(1)
            .filter_map(|r| extract_first_tag_text(r, b"Status"))
            .collect();
        assert_eq!(
            // `cal-1` moves to collection 1 without naming a source, so it is a
            // same-collection calendar move: status 4, never a fabricated
            // success. An email `Move` with no `SrcFldId` is an invalid request
            // (5) — rejected before any write, because the source membership
            // could not be named.
            // The four `cal-1` rows that follow pin the calendar matrix: the
            // same collection under both spellings (4), a source outside the
            // calendar (1), and a destination outside it (2).
            statuses,
            vec![
                "3", "4", "2", "1", "7", "2", "3", "4", "4", "4", "1", "2", "5"
            ],
            "unexpected MoveItems status matrix: {text}"
        );
        assert!(
            text.contains("<DstMsgId>em-m1</DstMsgId>"),
            "a successful move must echo a DstMsgId: {text}"
        );

        // No <Move> at all: the root Status is 5 (invalid request).
        let empty = response_text(
            handle_move_items(
                &state,
                owner,
                &password,
                r#"<MoveItems xmlns="Move:"></MoveItems>"#,
                &Wbxml::new(),
                false,
                "empty",
            )
            .await,
        )
        .await;
        assert!(
            empty.contains("<Status>5</Status>"),
            "a MoveItems request with no <Move> must answer root Status 5: {empty}"
        );
    }

    #[test]
    fn parse_item_operations_moves_reads_both_request_shapes() {
        let conversation = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <Move><ConversationId>QUJD</ConversationId><airsync:DstFldId>mb-dst</airsync:DstFldId></Move>
        </ItemOperations>"#;
        let moves = parse_item_operations_moves(conversation);
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].conversation_id.as_deref(), Some("QUJD"));
        assert_eq!(moves[0].dst_fld_id, "mb-dst");
        assert!(moves[0].src_msg_id.is_none());

        let message = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <Move><airsync:SrcMsgId>em-src</airsync:SrcMsgId>
              <airsync:SrcFldId>2</airsync:SrcFldId>
              <airsync:DstFldId>4</airsync:DstFldId></Move>
            <Move><airsync:SrcMsgId>em-two</airsync:SrcMsgId><airsync:DstFldId>5</airsync:DstFldId></Move>
        </ItemOperations>"#;
        let moves = parse_item_operations_moves(message);
        assert_eq!(moves.len(), 2);
        assert_eq!(moves[0].src_msg_id.as_deref(), Some("em-src"));
        assert_eq!(moves[0].src_fld_id.as_deref(), Some("2"));
        assert_eq!(moves[1].dst_fld_id, "5");
    }

    #[test]
    fn parse_item_operations_empty_folders_reads_delete_subfolders() {
        let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <EmptyFolderContents><airsync:CollectionId>15</airsync:CollectionId></EmptyFolderContents>
            <EmptyFolderContents><airsync:CollectionId>mb-x</airsync:CollectionId>
              <Options><DeleteSubFolders/></Options></EmptyFolderContents>
        </ItemOperations>"#;
        let ops = parse_item_operations_empty_folders(xml);
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].collection_id, "15");
        assert!(!ops[0].delete_subfolders);
        assert_eq!(ops[1].collection_id, "mb-x");
        assert!(
            ops[1].delete_subfolders,
            "DeleteSubFolders flag must be read"
        );
    }

    #[test]
    fn descendant_mailboxes_are_deepest_first() {
        use crate::jmap::JmapMailbox;
        let mb = |id: &str, parent: Option<&str>| JmapMailbox {
            id: Some(id.to_string()),
            name: None,
            parent_id: parent.map(str::to_string),
            role: None,
            sort_order: None,
            total_emails: None,
            unread_emails: None,
            total_threads: None,
            unread_threads: None,
            is_subscribed: None,
            share_with: None,
        };
        let list = vec![
            mb("root", None),
            mb("a", Some("root")),
            mb("a1", Some("a")),
            mb("b", Some("root")),
        ];
        let ids = descendant_mailboxes_deepest_first(&list, "root");
        assert_eq!(ids.len(), 3, "root itself is not a descendant: {ids:?}");
        assert!(
            ids.iter().position(|i| i == "a1").unwrap()
                < ids.iter().position(|i| i == "a").unwrap(),
            "a1 must precede its parent a: {ids:?}"
        );
    }

    /// §11: an ItemOperations request with no recognised operation must answer
    /// a WBXML/XML Status 2 instead of an HTTP 400.
    #[tokio::test]
    async fn item_operations_without_operation_answers_status_2() {
        let state = test_ping_state().await;
        let password = SecretString::from("pw");
        let wbxml = Wbxml::new();
        let xml = r#"<ItemOperations xmlns="ItemOperations:"></ItemOperations>"#;
        let resp = handle_item_operations(&ItemOperationsCtx {
            state: &state,
            username: "u@example.com",
            password: &password,
            xml,
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "r1",
            device_id: "dev",
            multipart: false,
        })
        .await;
        let text = response_text(resp).await;
        assert!(text.contains("<Status>2</Status>"), "{text}");
    }

    /// §11: a conversation-scoped `<Move>` cannot be reversed from the EAS
    /// ConversationId GUID, so it must report "action not supported" (156)
    /// rather than a false success or an HTTP 400.
    #[tokio::test]
    async fn item_operations_conversation_move_reports_not_supported() {
        let state = test_ping_state().await;
        let password = SecretString::from("pw");
        let wbxml = Wbxml::new();
        let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <Move><ConversationId>QUJD</ConversationId><airsync:DstFldId>2</airsync:DstFldId></Move>
        </ItemOperations>"#;
        let resp = handle_item_operations(&ItemOperationsCtx {
            state: &state,
            username: "u@example.com",
            password: &password,
            xml,
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "r2",
            device_id: "dev",
            multipart: false,
        })
        .await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<Move><ConversationId>QUJD</ConversationId><Status>156</Status></Move>"),
            "conversation move must be refused with 156 and echo the id: {text}"
        );
    }

    /// §11: EmptyFolderContents with no backend configured must report a
    /// server error (3), never a success that would make the client drop mail
    /// it believes is deleted.
    #[tokio::test]
    async fn item_operations_empty_folder_without_backend_reports_status_3() {
        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("in-memory storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            email_enabled: false,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = Arc::new(AppState::new(cfg, Arc::new(storage)));
        let password = SecretString::from("pw");
        let wbxml = Wbxml::new();
        let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <EmptyFolderContents><airsync:CollectionId>15</airsync:CollectionId></EmptyFolderContents>
        </ItemOperations>"#;
        let resp = handle_item_operations(&ItemOperationsCtx {
            state: &state,
            username: "u@example.com",
            password: &password,
            xml,
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "r3",
            device_id: "dev",
            multipart: false,
        })
        .await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<EmptyFolderContents><Status>3</Status><AirSync:CollectionId>15</AirSync:CollectionId></EmptyFolderContents>"),
            "empty folder without a backend must report Status 3: {text}"
        );
    }

    /// §11 end to end: EmptyFolderContents drains the JMAP mailbox and echoes
    /// Status 1 + the collection id. The stub answers two messages on the
    /// first Email/query page, then an empty page once they are destroyed.
    #[tokio::test]
    async fn item_operations_empty_folder_drains_mailbox_via_jmap() {
        use crate::models::AppState;
        use axum::routing::{get, post};
        use serde_json::{Value, json};
        use std::sync::Arc as StdArc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct Ctl {
            base: String,
            destroyed: StdArc<AtomicUsize>,
            queried: StdArc<AtomicUsize>,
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

        async fn api(
            axum::Extension(ctl): axum::Extension<Ctl>,
            body: String,
        ) -> axum::response::Response {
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
                    "Mailbox/query" => json!({"accountId":"a","ids":["mb-in"],"total":1}),
                    "Mailbox/get" => {
                        json!({"accountId":"a","state":"m1","list":[{"id":"mb-in","name":"Inbox","role":"inbox"}]})
                    }
                    "Email/query" => {
                        let n = ctl.queried.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            json!({"accountId":"a","ids":["e1","e2"]})
                        } else {
                            json!({"accountId":"a","ids":[]})
                        }
                    }
                    "Email/set" => {
                        let ids = call
                            .get(1)
                            .and_then(|a| a.get("destroy"))
                            .and_then(|d| d.as_array())
                            .cloned()
                            .unwrap_or_default();
                        ctl.destroyed.fetch_add(ids.len(), Ordering::SeqCst);
                        let destroyed: Vec<Value> = ids.into_iter().collect();
                        json!({"accountId":"a","destroyed":destroyed})
                    }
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
        let destroyed = StdArc::new(AtomicUsize::new(0));
        let queried = StdArc::new(AtomicUsize::new(0));
        let ctl = Ctl {
            base: base.clone(),
            destroyed: destroyed.clone(),
            queried: queried.clone(),
        };
        let app = axum::Router::new()
            .route("/session", get(session))
            .route("/", post(api))
            .layer(axum::Extension(ctl));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let storage = crate::storage::Storage::new("sqlite::memory:")
            .await
            .expect("storage");
        storage.init_schema().await.expect("schema init");
        let cfg = crate::config::Config {
            jmap_base: base,
            email_enabled: true,
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let state = StdArc::new(AppState::new(cfg, StdArc::new(storage)));
        let password = SecretString::from("pw");
        let wbxml = Wbxml::new();
        let xml = r#"<ItemOperations xmlns="ItemOperations:" xmlns:airsync="AirSync:">
            <EmptyFolderContents><airsync:CollectionId>2</airsync:CollectionId></EmptyFolderContents>
        </ItemOperations>"#;
        let resp = handle_item_operations(&ItemOperationsCtx {
            state: &state,
            username: "u@example.com",
            password: &password,
            xml,
            wbxml: &wbxml,
            as_wbxml: false,
            request_id: "r4",
            device_id: "dev",
            multipart: false,
        })
        .await;
        let text = response_text(resp).await;
        assert!(
            text.contains("<EmptyFolderContents><Status>1</Status><AirSync:CollectionId>2</AirSync:CollectionId></EmptyFolderContents>"),
            "empty folder must succeed: {text}"
        );
        assert_eq!(
            destroyed.load(Ordering::SeqCst),
            2,
            "both messages must be destroyed"
        );
        assert!(
            queried.load(Ordering::SeqCst) >= 2,
            "paging must re-query until empty"
        );
    }
}
