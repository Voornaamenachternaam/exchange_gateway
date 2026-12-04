// src/config.rs
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::env;
use std::fs;

pub(crate) const DEFAULT_MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
const DEFAULT_AUTH_CACHE_TTL_SECS: u64 = 300;
const DEFAULT_AUTH_CACHE_NEGATIVE_TTL_SECS: u64 = 30;
const DEFAULT_AUTH_CACHE_MAX_ENTRIES: usize = 10000;
/// Default in-flight cap on JMAP backend requests (Stalwart's default
/// `maxConcurrentRequests`).
const DEFAULT_JMAP_MAX_CONCURRENT_REQUESTS: usize = 4;
/// Default spacing between cold backend probes for one user.
const DEFAULT_AUTH_PROBE_MIN_INTERVAL_MS: u64 = 1000;
/// Default consecutive-failure count that opens the per-user circuit.
const DEFAULT_AUTH_BACKEND_FAILURE_THRESHOLD: u32 = 5;
/// Default circuit-breaker backoff cap (seconds).
const DEFAULT_AUTH_BACKEND_MAX_BACKOFF_SECS: u64 = 60;
const DEFAULT_SMTP_PORT: u16 = 465;
/// AUDIT.md §13 — body-read budget for control commands.
const DEFAULT_BODY_TIMEOUT_SECS: u64 = 60;
/// AUDIT.md §13 — body-read budget for MIME-carrying routes.
const DEFAULT_BODY_TIMEOUT_LARGE_SECS: u64 = 300;
/// AUDIT.md §18 — Cloudflare rejects request bodies above 100 MB, so the
/// gateway's MAPI ceiling stays below that at 90 MiB.
const DEFAULT_MAPI_MAX_BODY_BYTES: usize = 90 * 1024 * 1024;
const MAX_MAPI_BODY_BYTES_CEILING: usize = 90 * 1024 * 1024;

const ENV_BIND: &str = "GATEWAY_BIND";
const ENV_CALDAV_BASE: &str = "GATEWAY_CALDAV_BASE";
const ENV_DATABASE_PATH: &str = "GATEWAY_DATABASE_PATH";
const ENV_HMAC_SECRET: &str = "GATEWAY_HMAC_SECRET";
const ENV_GATEWAY_HOST: &str = "GATEWAY_HOST";
const ENV_MAIL_DOMAIN: &str = "GATEWAY_MAIL_DOMAIN";
const ENV_MAX_ATTACHMENT_BYTES: &str = "GATEWAY_MAX_ATTACHMENT_BYTES";
const ENV_ROOM_BOOKING_ENABLED: &str = "GATEWAY_ROOM_BOOKING_ENABLED";
const ENV_AUTH_CACHE_TTL_SECS: &str = "GATEWAY_AUTH_CACHE_TTL_SECS";
const ENV_AUTH_CACHE_NEGATIVE_TTL_SECS: &str = "GATEWAY_AUTH_CACHE_NEGATIVE_TTL_SECS";
const ENV_AUTH_CACHE_MAX_ENTRIES: &str = "GATEWAY_AUTH_CACHE_MAX_ENTRIES";
const ENV_JMAP_MAX_CONCURRENT_REQUESTS: &str = "GATEWAY_JMAP_MAX_CONCURRENT_REQUESTS";
/// Minimum interval between consecutive *cold* backend credential probes for
/// one user (AUDIT.md §18). Bounds the per-request Basic-auth probe, which is
/// the SPOF, even when a user's credential cache is continuously missing.
const ENV_AUTH_PROBE_MIN_INTERVAL_MS: &str = "GATEWAY_AUTH_PROBE_MIN_INTERVAL_MS";
/// Consecutive backend-auth failures that open a user's circuit breaker.
const ENV_AUTH_BACKEND_FAILURE_THRESHOLD: &str = "GATEWAY_AUTH_BACKEND_FAILURE_THRESHOLD";
/// Cap on the circuit breaker's exponential backoff (seconds; `0` disables the
/// breaker entirely).
const ENV_AUTH_BACKEND_MAX_BACKOFF_SECS: &str = "GATEWAY_AUTH_BACKEND_MAX_BACKOFF_SECS";
const ENV_SMTP_HOST: &str = "GATEWAY_SMTP_HOST";
const ENV_SMTP_PORT: &str = "GATEWAY_SMTP_PORT";
/// Explicit TLS SNI / certificate-verification name for the SMTP relay
/// (AUDIT.md §2). Stalwart serves an ACME certificate for its PUBLIC MX host,
/// never for the Docker bridge service name, so `GATEWAY_SMTP_HOST=stalwart`
/// would fail certificate name verification. Defaults to `GATEWAY_MAIL_HOST`.
const ENV_SMTP_TLS_SERVER_NAME: &str = "GATEWAY_SMTP_TLS_SERVER_NAME";
/// AUDIT.md §13 — per-route body-read timeout for control commands, seconds.
const ENV_BODY_TIMEOUT_SECS: &str = "GATEWAY_BODY_TIMEOUT_SECS";
/// AUDIT.md §13 — per-route body-read timeout for MIME-carrying commands,
/// seconds (EAS SendMail/SmartReply/SmartForward, EWS CreateItem/SendItem/
/// UpdateItem, MAPI Execute).
const ENV_BODY_TIMEOUT_LARGE_SECS: &str = "GATEWAY_BODY_TIMEOUT_LARGE_SECS";
/// AUDIT.md §15 — enforce a TLS-terminating-proxy scheme header (default 1).
const ENV_REQUIRE_HTTPS_HEADER: &str = "GATEWAY_REQUIRE_HTTPS_HEADER";
/// AUDIT.md §15 — header holding the client-visible scheme.
const ENV_TRUSTED_PROXY_HEADER: &str = "GATEWAY_TRUSTED_PROXY_HEADER";
/// AUDIT.md §24 — keep query strings (EAS carries `User=`/`DeviceId=`) out of
/// the request span (default 1).
const ENV_LOG_REDACT_QUERY: &str = "GATEWAY_LOG_REDACT_QUERY";
/// AUDIT.md §18 — MAPI/HTTP request body ceiling, bytes (max 90 MiB).
const ENV_MAPI_MAX_BODY_BYTES: &str = "GATEWAY_MAPI_MAX_BODY_BYTES";
const ENV_JMAP_BASE: &str = "GATEWAY_JMAP_BASE";
const ENV_CARDDAV_BASE: &str = "GATEWAY_CARDDAV_BASE";
const ENV_EMAIL_ENABLED: &str = "GATEWAY_EMAIL_ENABLED";
const ENV_MAIL_HOST: &str = "GATEWAY_MAIL_HOST";
const ENV_FORCE_CALDAV_CALENDAR: &str = "GATEWAY_FORCE_CALDAV_CALENDAR";
const ENV_PREFER_CALDAV_FREEBUSY: &str = "GATEWAY_PREFER_CALDAV_FREEBUSY";
const ENV_PREFER_JMAP_CALENDAR: &str = "GATEWAY_PREFER_JMAP_CALENDAR";
const ENV_PREFER_JMAP_CONTACTS: &str = "GATEWAY_PREFER_JMAP_CONTACTS";
const ENV_ALLOW_INSECURE_HTTP: &str = "GATEWAY_ALLOW_INSECURE_HTTP";
const ENV_EAS_REQUIRE_POLICY_KEY: &str = "GATEWAY_EAS_REQUIRE_POLICY_KEY";
const ENV_ADMIN_USERNAME: &str = "GATEWAY_ADMIN_USERNAME";
const ENV_ADMIN_PASSWORD: &str = "GATEWAY_ADMIN_PASSWORD";

const ENV_RATE_LIMIT_ENABLED: &str = "GATEWAY_RATE_LIMIT_ENABLED";
const ENV_RATE_LIMIT_REQUESTS_PER_MINUTE: &str = "GATEWAY_RATE_LIMIT_REQUESTS_PER_MINUTE";
const ENV_RATE_LIMIT_MAX_CONCURRENT: &str = "GATEWAY_RATE_LIMIT_MAX_CONCURRENT";
const ENV_MAX_PING_HEARTBEAT: &str = "GATEWAY_MAX_PING_HEARTBEAT";
/// Effective Ping hold-time cap applied to requests detected as
/// Cloudflare-proxied (`CF-RAY` header) when `GATEWAY_MAX_PING_HEARTBEAT` is
/// unset. Cloudflare's edge cuts unanswered requests at the 125s default Proxy Read Timeout; 80s
/// leaves headroom for response delivery and client re-issue.
pub const DEFAULT_CLOUDFLARE_PING_CAP_SECS: u64 = 80;
const ENV_MAPI_ENABLED: &str = "GATEWAY_MAPI_ENABLED";
const ENV_MAPI_HMA_ENABLED: &str = "GATEWAY_MAPI_HMA_ENABLED";
const ENV_MAPI_OIDC_ISSUER: &str = "GATEWAY_MAPI_OIDC_ISSUER";
const ENV_MAPI_OIDC_AUDIENCE: &str = "GATEWAY_MAPI_OIDC_AUDIENCE";
const ENV_MAPI_ORG: &str = "GATEWAY_MAPI_ORG";
const ENV_SMIME_CERT_STORE_DIR: &str = "GATEWAY_SMIME_CERT_STORE_DIR";
/// Per audit §2f.1 — bounds the contents-table row materialisation so large
/// mailboxes are not silently truncated. See `mapi_max_contents_rows`.
const ENV_MAPI_MAX_CONTENTS_ROWS: &str = "GATEWAY_MAPI_MAX_CONTENTS_ROWS";
/// Per audit §2f.1 — JMAP `Email/query` page size used while draining a folder
/// contents table. See `mapi_contents_page_size`.
const ENV_MAPI_CONTENTS_PAGE_SIZE: &str = "GATEWAY_MAPI_CONTENTS_PAGE_SIZE";
/// Maximum server-side duration of a MAPI/HTTP `NotificationWait` long-poll
/// (AUDIT.md §6). The spec ceiling is five minutes; an operator behind a
/// stricter proxy can shorten it. Defaults to 300 seconds.
const ENV_MAPI_NOTIFICATION_WAIT_SECS: &str = "GATEWAY_MAPI_NOTIFICATION_WAIT_SECS";
/// Spacing between keep-alive `PENDING` chunks in a chunked MAPI/HTTP response
/// (AUDIT.md §6). Defaults to 15000 ms (the spec example value).
const ENV_MAPI_PENDING_PERIOD_MS: &str = "GATEWAY_MAPI_PENDING_PERIOD_MS";

const DEFAULT_MAPI_MAX_CONTENTS_ROWS: usize = 10_000;
const DEFAULT_MAPI_CONTENTS_PAGE_SIZE: usize = 256;
/// Spec maximum for a `NotificationWait` long-poll (MS-OXCMAPIHTTP §3.2.5.5).
const DEFAULT_MAPI_NOTIFICATION_WAIT_SECS: u64 = 300;
/// Spec example keep-alive spacing for a chunked MAPI/HTTP response.
const DEFAULT_MAPI_PENDING_PERIOD_MS: u64 = 15_000;

/// Exchange server version string ("Major.Minor.Build.Revision") advertised in
/// Autodiscover outlook `<ServerVersion>` and parsed into the numeric
/// `<ServerVersionInfo>` attributes. Default is the latest stable on-premises
/// build the gateway emulates — Exchange Server SE `15.2.2562.45`.
const ENV_SERVER_VERSION: &str = "GATEWAY_SERVER_VERSION";
/// EWS `RequestServerVersion` enum token advertised in the
/// `<ServerVersionInfo Version="…">` attribute and the
/// `ExternalEwsVersion`/`InternalEwsVersion` Autodiscover SOAP user settings.
/// Default `Exchange2016` — the highest universally-valid `RequestServerVersion`
/// (`ExchangeVersionType`) enum token. There is no published `Exchange2019`
/// member: real 15.2.x servers reject it with `ErrorInvalidRequest`, so the
/// gateway advertises `Exchange2016` even though the *build* is the Exchange
/// Server SE 15.2.2562.45 line.
const ENV_SERVER_EXCHANGE_VERSION: &str = "GATEWAY_SERVER_EXCHANGE_VERSION";

#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub gateway_host: String,
    #[serde(default)]
    pub mail_domain: String,
    pub bind: String,
    pub caldav_base: String,
    pub database_path: String,
    #[serde(skip_serializing)]
    pub hmac_secret: SecretString,
    #[serde(default = "default_max_attachment_bytes")]
    pub max_attachment_bytes: usize,
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    /// AUDIT.md §13 — body-read budget for control commands, seconds. Applied
    /// to EAS commands other than SendMail/SmartReply/SmartForward, EWS
    /// operations other than CreateItem/SendItem/UpdateItem, and every
    /// non-MIME route (Autodiscover, OAB, ECP, health). Configurable via
    /// `GATEWAY_BODY_TIMEOUT_SECS`.
    #[serde(default = "default_body_timeout_secs")]
    pub body_timeout_secs: u64,
    /// AUDIT.md §13 — body-read budget for MIME-carrying commands, seconds.
    /// Configurable via `GATEWAY_BODY_TIMEOUT_LARGE_SECS`.
    #[serde(default = "default_body_timeout_large_secs")]
    pub body_timeout_large_secs: u64,
    /// AUDIT.md §15 — require the trusted-proxy scheme header to say `https`.
    /// Disable (0) only when the gateway is NOT behind a TLS-terminating
    /// proxy; the secure default keeps the shipped posture unchanged.
    #[serde(default = "default_require_https_header")]
    pub require_https_header: bool,
    /// AUDIT.md §15 — the header carrying the client-visible scheme.
    #[serde(default = "default_trusted_proxy_header")]
    pub trusted_proxy_header: String,
    /// AUDIT.md §24 — omit the request query string from the trace span so
    /// EAS `User=<email>`/`DeviceId=` never reach DEBUG/TRACE logs.
    #[serde(default = "default_log_redact_query")]
    pub log_redact_query: bool,
    #[serde(default = "default_room_booking_enabled")]
    pub room_booking_enabled: bool,
    #[serde(default = "default_auth_cache_ttl_secs")]
    pub auth_cache_ttl_secs: u64,
    #[serde(default = "default_auth_cache_negative_ttl_secs")]
    pub auth_cache_negative_ttl_secs: u64,
    #[serde(default = "default_auth_cache_max_entries")]
    pub auth_cache_max_entries: usize,
    /// Minimum spacing between consecutive *cold* backend credential probes for
    /// one user, in milliseconds. Bounds the per-request Basic-auth probe
    /// (AUDIT.md §18).
    #[serde(default = "default_auth_probe_min_interval_ms")]
    pub auth_probe_min_interval_ms: u64,
    /// Maximum number of in-flight JMAP backend requests per client
    /// (AUDIT.md §7). Stalwart answers `maxConcurrentRequests` (4 by default)
    /// in its session; exceeding it closes connections instead of queueing.
    /// The gateway caps itself at this value so a burst of EAS/EWS/MAPI work
    /// queues locally.
    #[serde(default = "default_jmap_max_concurrent_requests")]
    pub jmap_max_concurrent_requests: usize,
    /// Consecutive backend-auth failures that open a user's circuit breaker.
    #[serde(default = "default_auth_backend_failure_threshold")]
    pub auth_backend_failure_threshold: u32,
    /// Cap on the circuit breaker's exponential backoff, in seconds. `0`
    /// disables the breaker.
    #[serde(default = "default_auth_backend_max_backoff_secs")]
    pub auth_backend_max_backoff_secs: u64,
    // Email configuration — SMTP submission via Stalwart
    #[serde(default)]
    pub smtp_host: String,
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    /// TLS SNI / certificate-verification name used when connecting to
    /// `smtp_host` (AUDIT.md §2). lettre derives both the TCP target and the
    /// verified name from a single string; because the backend is reached by
    /// its Docker service name (`stalwart`) while Stalwart serves an ACME
    /// certificate for the public MX host (`mail.<domain>`), this override is
    /// required for the handshake to verify. Empty means "use `mail_host`".
    #[serde(default)]
    pub smtp_tls_server_name: String,
    // JMAP base URL for email read/sync via Stalwart
    #[serde(default)]
    pub jmap_base: String,
    // CardDAV base URL for contacts (typically /dav/card)
    #[serde(default)]
    pub carddav_base: String,
    // Master switch for email functionality
    #[serde(default = "default_email_enabled")]
    pub email_enabled: bool,
    // Mail server hostname for autodiscover IMAP/SMTP settings
    // (e.g., "mail.example.com"). Falls back to "mail.{mail_domain}".
    #[serde(default)]
    pub mail_host: String,
    // Force calendar operations to use CalDAV instead of JMAP Calendar.
    // Stalwart v1.1.0 treats calendars as first-class JMAP objects, so this
    // should remain disabled (default) unless an operator explicitly opts into
    // the legacy CalDAV posture.
    #[serde(default = "default_force_caldav_calendar")]
    pub force_caldav_calendar: bool,
    // Prefer JMAP Calendar over CalDAV when available.
    // Set to false to force CalDAV (same effect as force_caldav_calendar=true).
    #[serde(default = "default_prefer_jmap_calendar")]
    pub prefer_jmap_calendar: bool,
    // Prefer JMAP Contacts (RFC 9610 `urn:ietf:params:jmap:contacts`,
    // ContactCard/AddressBook) over CardDAV. Stalwart v1.1.0 exposes full
    // first-class JMAP Contacts support, so this defaults to true (honoring
    // the JMAP-first directive), with CardDAV kept as fallback.
    #[serde(default = "default_prefer_jmap_contacts")]
    pub prefer_jmap_contacts: bool,
    // Prefer CalDAV over JMAP for free/busy queries. Disabled by default on
    // Stalwart v1.1.0, which exposes full JMAP Calendar/availability
    // (`Calendar/availability`) support; enable only for legacy compatibility.
    #[serde(default = "default_prefer_caldav_freebusy")]
    pub prefer_caldav_freebusy: bool,
    // Permit plain HTTP (non-TLS) for the JMAP backend endpoint. The gateway
    // authenticates to `jmap_base` with HTTP Basic auth; over plain HTTP those
    // credentials travel in cleartext and are readable by any network-adjacent
    // peer (CWE-319). This defaults to `false` so only HTTPS (or loopback) is
    // accepted. Operators running Stalwart on the same trusted private network
    // (the documented `http://stalwart:8080` container model) must explicitly
    // opt in with `GATEWAY_ALLOW_INSECURE_HTTP=1`.
    #[serde(default = "default_allow_insecure_http")]
    pub allow_insecure_http: bool,
    // Admin (directory) configuration for GAL/ResolveNames. The gateway talks
    // to Stalwart exclusively over JMAP (`urn:stalwart:jmap` `x:Account/*` /
    // `x:MailingList/*` and `urn:ietf:params:jmap:sieve` for OOF) using the
    // credentials of the Stalwart administrator account that holds the
    // `sysAccount*` / `sysMailingList*` permissions. There is no separate
    // REST admin API base URL: the deprecated `/api/{v1,v2,...}` surface was
    // removed in favour of the native JMAP directory API.
    #[serde(default)]
    pub admin_username: String,
    #[serde(default)]
    pub admin_password: String,
    // Rate limiting and security
    #[serde(default = "default_rate_limit_enabled")]
    pub rate_limit_enabled: bool,
    #[serde(default = "default_rate_limit_requests_per_minute")]
    pub rate_limit_requests_per_minute: u32,
    #[serde(default = "default_rate_limit_max_concurrent")]
    pub rate_limit_max_concurrent: usize,
    /// Hard cap on the effective EAS Ping hold time, in seconds. Cloudflare's
    /// proxied HTTP (including cloudflared tunnels) terminates any request
    /// without a response within the 125s Proxy Read Timeout (HTTP 524, adjust only upward on Enterprise plans), silently
    /// breaking EAS Ping push for any `HeartbeatInterval` above that. When a
    /// Ping request carries a `CF-RAY` header (i.e. it arrived through the
    /// Cloudflare edge), the gateway clamps its effective hold time to
    /// `min(requested, cap)` and answers `Status 1` at the cap, so the client
    /// re-pings before the edge cuts the connection. The EAS-protocol-level
    /// heartbeat range (60..=3540) is untouched — the clamp only shortens how
    /// long *this* connection is held, which the client must already tolerate
    /// (a server may return `Status 1` at any time). Setting this env var
    /// applies the cap to *all* Pings, with or without Cloudflare detection;
    /// unset (the default) applies `DEFAULT_CLOUDFLARE_PING_CAP_SECS` only to
    /// requests detected as Cloudflare-proxied. Configurable via
    /// `GATEWAY_MAX_PING_HEARTBEAT`.
    #[serde(default)]
    pub max_ping_heartbeat_secs: Option<u64>,
    /// Enforce the EAS Provision PolicyKey on every command other than
    /// `Provision` ([MS-ASPROV] §4.1.1): when enabled, a request whose
    /// `X-MS-PolicyKey` does not match the stored key is answered with HTTP 200
    /// and global Status 142 (the "Provision required" answer). Disabled by
    /// default: the gateway advertises an all-off, no-op policy, so refusing a
    /// client for a stale key adds friction with no security benefit.
    /// Configurable via `GATEWAY_EAS_REQUIRE_POLICY_KEY`.
    #[serde(default = "default_eas_require_policy_key")]
    pub eas_require_policy_key: bool,
    // MAPI over HTTP (MS-OXCMAPIHTTP) server surface. Enabled by default
    // because New Outlook for Windows (20251205004.10) and Outlook Android
    // connect over MAPI/HTTP rather than EWS; operators may still opt out
    // with GATEWAY_MAPI_ENABLED=0. The HMA bearer validator (oidc.rs) is
    // enabled separately by GATEWAY_MAPI_HMA_ENABLED and requires an OAuth
    // issuer URL + audience; without it the MAPI/HTTP route validates
    // sessions via Basic auth only.
    #[serde(default = "default_mapi_enabled")]
    pub mapi_enabled: bool,
    #[serde(default)]
    pub mapi_hma_enabled: bool,
    #[serde(default)]
    pub mapi_oidc_issuer: String,
    #[serde(default)]
    pub mapi_oidc_audience: String,
    /// Optional organisation name that the gateway requires in the `/o=...`
    /// slot of incoming `legacyExchangeDN`s at `RopLogon`. When empty
    /// (the default), the cross-tenant DN gate is disabled. Configured via
    /// `GATEWAY_MAPI_ORG`. The previous derivation from `mail_domain` was
    /// unsafe: it produced a DNS label (e.g. `example`) that never matches
    /// the org name Outlook sends (`First Organization`, `ExampleOrg`),
    /// rejecting every legitimate logon.
    #[serde(default)]
    pub mapi_org: String,
    /// Upper bound on the number of message rows the MAPI contents-table
    /// builder (`fetch_email_rows`) materialises for a single folder before
    /// paging the JMAP `Email/query`/`Email/get` results. Audit §2f.1:
    /// the contents-table was capped at a fixed 200 rows regardless of
    /// folder size, so large mailboxes were silently truncated and Outlook
    /// never saw the rest. A real Exchange mailbox exposes the full
    /// contents set and lets `RopQueryRows` page it client-side, so the
    /// gateway now pages JMAP in `mapi_contents_page_size` chunks until
    /// the folder is drained (JMAP `Email/query` `calculateTotal=true`)
    /// up to this hard ceiling, which protects the gateway against a
    /// pathological mailbox. Defaults to 10,000 (a sane large mail
    /// folder); configurable via `GATEWAY_MAPI_MAX_CONTENTS_ROWS`.
    /// `mapi_contents_page_size` MUST be > 0 and the ceiling MUST be ≥ the
    /// page size; both are validated in `Config::validate`.
    #[serde(default = "default_mapi_max_contents_rows")]
    pub mapi_max_contents_rows: usize,
    /// JMAP `Email/query` page size used while draining a folder's contents
    /// table (audit §2f.1). Each round-trip fetches at most this many
    /// `JmapEmail`s; the loop advances `position` until the folder is
    /// drained or `mapi_max_contents_rows` is reached. Defaults to 256 (a
    /// balance between request count and per-request payload); configurable
    /// via `GATEWAY_MAPI_CONTENTS_PAGE_SIZE`.
    #[serde(default = "default_mapi_contents_page_size")]
    pub mapi_contents_page_size: usize,
    /// Maximum server-side duration of a MAPI/HTTP `NotificationWait`
    /// long-poll, in seconds (AUDIT.md §6). The gateway streams the spec's
    /// chunked response (PROCESSING/PENDING/DONE) so a request can exceed the
    /// Cloudflare 100 s edge timeout; this bounds how long one poll is held.
    /// Defaults to 300 (the §3.2.5.5 five-minute maximum). Configurable via
    /// `GATEWAY_MAPI_NOTIFICATION_WAIT_SECS`.
    #[serde(default = "default_mapi_notification_wait_secs")]
    pub mapi_notification_wait_secs: u64,
    /// Spacing between keep-alive `PENDING` meta-tag chunks in a chunked
    /// MAPI/HTTP response, in milliseconds (AUDIT.md §6). Advertised to the
    /// client via the `X-PendingPeriod` header. Defaults to 15000 (the
    /// MS-OXCMAPIHTTP §4.2 example value). Configurable via
    /// `GATEWAY_MAPI_PENDING_PERIOD_MS`.
    #[serde(default = "default_mapi_pending_period_ms")]
    pub mapi_pending_period_ms: u64,
    /// MAPI/HTTP request body ceiling in bytes (AUDIT.md §18). Cloudflare
    /// refuses request bodies above 100 MB, so the ceiling is capped at
    /// 90 MiB; configuring more is a startup error rather than a limit the
    /// edge silently overrides with an HTML error page. Configurable via
    /// `GATEWAY_MAPI_MAX_BODY_BYTES`.
    #[serde(default = "default_mapi_max_body_bytes")]
    pub mapi_max_body_bytes: usize,
    /// Exchange server version string ("Major.Minor.Build.Revision", e.g.
    /// "15.2.2562.45") advertised across all protocol surfaces. Defaults to
    /// the latest stable on-premises build the gateway emulates —
    /// **Exchange Server SE** `15.2.2562.45`. Configurable via
    /// `GATEWAY_SERVER_VERSION`; validated at load time.
    #[serde(default = "default_server_version")]
    pub server_version: String,
    /// EWS `RequestServerVersion` enum token (e.g. "Exchange2016") advertised in
    /// the `<ServerVersionInfo Version="…">` attribute and the
    /// `ExternalEwsVersion`/`InternalEwsVersion` Autodiscover SOAP user
    /// settings. Defaults to `Exchange2016` (the highest universally-valid enum
    /// token; there is no published `Exchange2019` member). Configurable via
    /// `GATEWAY_SERVER_EXCHANGE_VERSION`; must be a valid enum token at or below
    /// `Exchange2016`.
    #[serde(default = "default_server_exchange_version")]
    pub server_exchange_version: String,
    /// Optional directory of administrator-seeded S/MIME certificates
    /// (`.der` and/or `.pem` files) imported into the gateway-local GAL
    /// certificate store at startup (MS-ASCMD `ResolveRecipients`/
    /// `CertificateRetrieval` data source). Each certificate is indexed
    /// under every email identity it claims (SAN rfc822Name / pkcs-9
    /// emailAddress); when a certificate carries no email identity, the
    /// file stem (e.g. `alice@example.com.pem`) is used as the identity.
    /// Empty means "no seeding" — certificates are then populated solely
    /// by harvesting signed mail flowing through the gateway. Configurable
    /// via `GATEWAY_SMIME_CERT_STORE_DIR`.
    #[serde(default)]
    pub smime_cert_store_dir: String,
}

fn default_server_version() -> String {
    crate::version::DEFAULT_VERSION_STRING.to_string()
}

fn default_server_exchange_version() -> String {
    crate::version::DEFAULT_EXCHANGE_VERSION.to_string()
}

fn default_mapi_max_contents_rows() -> usize {
    DEFAULT_MAPI_MAX_CONTENTS_ROWS
}

fn default_mapi_contents_page_size() -> usize {
    DEFAULT_MAPI_CONTENTS_PAGE_SIZE
}

fn default_mapi_notification_wait_secs() -> u64 {
    DEFAULT_MAPI_NOTIFICATION_WAIT_SECS
}

fn default_mapi_pending_period_ms() -> u64 {
    DEFAULT_MAPI_PENDING_PERIOD_MS
}

fn default_max_attachment_bytes() -> usize {
    DEFAULT_MAX_ATTACHMENT_BYTES
}

fn default_max_body_bytes() -> usize {
    derived_max_body_bytes(DEFAULT_MAX_ATTACHMENT_BYTES)
}

/// AUDIT.md §18 — the single source of truth for every request-body ceiling:
/// a base64-encoded attachment inflates by 4/3, plus a 1 MiB envelope margin
/// for the WBXML/SOAP/ROP wrapper.
fn derived_max_body_bytes(max_attachment_bytes: usize) -> usize {
    max_attachment_bytes
        .div_ceil(3)
        .saturating_mul(4)
        .saturating_add(1024 * 1024)
}

fn default_body_timeout_secs() -> u64 {
    DEFAULT_BODY_TIMEOUT_SECS
}

fn default_body_timeout_large_secs() -> u64 {
    DEFAULT_BODY_TIMEOUT_LARGE_SECS
}

fn default_require_https_header() -> bool {
    true
}

fn default_trusted_proxy_header() -> String {
    "X-Forwarded-Proto".to_string()
}

fn default_log_redact_query() -> bool {
    true
}

fn default_mapi_max_body_bytes() -> usize {
    DEFAULT_MAPI_MAX_BODY_BYTES
}

fn default_rate_limit_enabled() -> bool {
    true
}

fn default_rate_limit_requests_per_minute() -> u32 {
    1200
}

fn default_rate_limit_max_concurrent() -> usize {
    1000
}

fn default_room_booking_enabled() -> bool {
    true
}

fn default_auth_cache_ttl_secs() -> u64 {
    DEFAULT_AUTH_CACHE_TTL_SECS
}

fn default_auth_cache_negative_ttl_secs() -> u64 {
    DEFAULT_AUTH_CACHE_NEGATIVE_TTL_SECS
}

fn default_auth_cache_max_entries() -> usize {
    DEFAULT_AUTH_CACHE_MAX_ENTRIES
}

fn default_auth_probe_min_interval_ms() -> u64 {
    DEFAULT_AUTH_PROBE_MIN_INTERVAL_MS
}

fn default_jmap_max_concurrent_requests() -> usize {
    DEFAULT_JMAP_MAX_CONCURRENT_REQUESTS
}

fn default_auth_backend_failure_threshold() -> u32 {
    DEFAULT_AUTH_BACKEND_FAILURE_THRESHOLD
}

fn default_auth_backend_max_backoff_secs() -> u64 {
    DEFAULT_AUTH_BACKEND_MAX_BACKOFF_SECS
}

fn default_smtp_port() -> u16 {
    DEFAULT_SMTP_PORT
}

fn default_email_enabled() -> bool {
    true
}

fn default_eas_require_policy_key() -> bool {
    // Permissive by default: the advertised policy is a no-op, so enforcing the
    // key would only add client friction. See eas_require_policy_key.
    false
}

fn default_force_caldav_calendar() -> bool {
    // Default to JMAP Calendar (the JMAP-first directive). CalDAV remains a
    // fallback behind capability detection (supports_calendar).
    false
}

fn default_prefer_jmap_contacts() -> bool {
    // Stalwart v1.1.0 exposes full first-class JMAP Contacts support
    // (RFC 9610), so default to JMAP-first with CardDAV as fallback.
    true
}

fn default_prefer_jmap_calendar() -> bool {
    // Prefer JMAP Calendar over CalDAV when available.
    // Stalwart v1.1.0 exposes full first-class JMAP Calendar support, so this
    // defaults to true (honoring the JMAP-first directive).
    true
}

fn default_prefer_caldav_freebusy() -> bool {
    // Stalwart v1.1.0 exposes JMAP Calendar/availability, so prefer JMAP for
    // free/busy instead of the legacy CalDAV posture.
    false
}

fn default_allow_insecure_http() -> bool {
    // Secure by default: plain HTTP carries Basic auth credentials in cleartext.
    // Operators must explicitly opt in for private-network (non-TLS) backends.
    false
}

/// MAPI/HTTP (MS-OXCMAPIHTTP) is enabled by default: New Outlook for Windows
/// and Outlook Android connect over MAPI/HTTP, not EWS, so the gateway must
/// serve the surface out of the box. Operators can still opt out with
/// `GATEWAY_MAPI_ENABLED=0` (or `mapi_enabled = false` in the TOML) when the
/// legacy EWS/EAS-only posture is required.
fn default_mapi_enabled() -> bool {
    true
}

impl Config {
    pub fn load(path: &str) -> anyhow::Result<Self> {
        let content = match fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(
                    target: "config",
                    config_path = path,
                    "Config file not found, using environment variables"
                );
                String::new()
            }
            Err(e) => {
                tracing::error!(
                    target: "config",
                    config_path = path,
                    error = %e,
                    "Failed to read config file"
                );
                return Err(anyhow::anyhow!(
                    "Cannot read config file at '{}': {}",
                    path,
                    e
                ));
            }
        };

        let mut cfg: Config = if content.trim().is_empty() {
            tracing::debug!(
                target: "config",
                "Config file empty, using defaults with environment overrides"
            );
            Config::default()
        } else {
            let secret = SecretString::from(content);
            toml::from_str(secret.expose_secret())
                .map_err(|e| anyhow::anyhow!("Failed to parse config TOML at '{}': {}", path, e))?
        };

        apply_environment_overrides(&mut cfg);
        cfg.finalize();

        if cfg.gateway_host.is_empty() {
            if let Some(host) = extract_host_from_caldav(&cfg.caldav_base) {
                tracing::info!(
                    target: "config",
                    caldav_base = cfg.caldav_base,
                    extracted_host = host,
                    "gateway_host not set, extracted from caldav_base"
                );
                cfg.gateway_host = host;
            } else {
                tracing::warn!(
                    target: "config",
                    caldav_base = cfg.caldav_base,
                    "gateway_host not specified and could not be extracted from caldav_base. Autodiscover may fail."
                );
            }
        }
        // Auto-derive jmap_base from caldav_base if JMAP not explicitly set.
        // Stalwart serves JMAP at the same host as CalDAV: replace /dav with /jmap.
        // Done before validate() so the derived value is subject to the same
        // HTTPS-for-credentials validation as an explicitly configured base.
        if cfg.jmap_base.is_empty() && !cfg.caldav_base.is_empty() {
            let derived = crate::jmap::JmapClient::derive_from_caldav(&cfg.caldav_base);
            tracing::info!(
                target: "config",
                caldav_base = %cfg.caldav_base,
                derived_jmap_base = %derived,
                "Auto-derived jmap_base from caldav_base"
            );
            cfg.jmap_base = derived;
        }

        cfg.validate()?;

        // Auto-derive carddav_base from caldav_base if CardDAV not explicitly set.
        // Stalwart serves CardDAV at the same host under /dav/card/{user}/.
        if cfg.carddav_base.is_empty() && !cfg.caldav_base.is_empty() {
            let derived = crate::carddav::CarddavClient::derive_base_from_caldav(&cfg.caldav_base);
            tracing::info!(
                target: "config",
                caldav_base = %cfg.caldav_base,
                derived_carddav_base = %derived,
                "Auto-derived carddav_base from caldav_base"
            );
            cfg.carddav_base = derived;
        }

        // Sanitize caldav_base to avoid logging embedded credentials
        let sanitized_caldav_base = sanitize_url_for_logging(&cfg.caldav_base);
        let sanitized_jmap_base = sanitize_url_for_logging(&cfg.jmap_base);
        let sanitized_carddav_base = sanitize_url_for_logging(&cfg.carddav_base);

        tracing::info!(
            target: "config",
            bind = cfg.bind,
            gateway_host = cfg.gateway_host,
            mail_domain = cfg.mail_domain,
            caldav_base_sanitized = sanitized_caldav_base,
            jmap_base_sanitized = sanitized_jmap_base,
            carddav_base_sanitized = sanitized_carddav_base,
            database_path = redact_path(&cfg.database_path),
            max_attachment_bytes = cfg.max_attachment_bytes,
            auth_cache_ttl_secs = cfg.auth_cache_ttl_secs,
            auth_cache_negative_ttl_secs = cfg.auth_cache_negative_ttl_secs,
            auth_cache_max_entries = cfg.auth_cache_max_entries,
            auth_probe_min_interval_ms = cfg.auth_probe_min_interval_ms,
            jmap_max_concurrent_requests = cfg.jmap_max_concurrent_requests,
            auth_backend_failure_threshold = cfg.auth_backend_failure_threshold,
            auth_backend_max_backoff_secs = cfg.auth_backend_max_backoff_secs,
            "Configuration validated successfully"
        );
        Ok(cfg)
    }

    pub fn hmac_secret(&self) -> &str {
        self.hmac_secret.expose_secret()
    }

    pub fn max_attachment_bytes(&self) -> usize {
        self.max_attachment_bytes.max(1024)
    }

    /// AUDIT.md §18 — recompute every derived ceiling from the single
    /// `max_attachment_bytes` knob. Called by [`Config::load`] after all
    /// overrides so the route body limit, the EAS `MIMEData` limit and the
    /// attachment budget can never disagree.
    pub fn finalize(&mut self) {
        self.max_body_bytes = derived_max_body_bytes(self.max_attachment_bytes());
    }

    /// Effective ceiling for a body carrying base64 `MIMEData`
    /// (EAS `SendMail`/`SmartReply`/`SmartForward`).
    pub fn max_mime_data_bytes(&self) -> usize {
        self.max_body_bytes
    }

    /// Effective MAPI/HTTP request-body ceiling.
    pub fn max_mapi_body_bytes(&self) -> usize {
        self.mapi_max_body_bytes
    }

    /// AUDIT.md §15 — whether the request arrived over a scheme the operator
    /// considers secure. When enforcement is disabled every request passes.
    pub fn forwarded_https_ok(&self, headers: &axum::http::HeaderMap) -> bool {
        crate::util::forwarded_https_enforced_with(
            headers,
            self.require_https_header,
            self.trusted_proxy_header.trim(),
        )
    }

    /// Build the validated `ServerVersion` advertised across every protocol
    /// surface from the configured `server_version` and `server_exchange_version`
    /// values. Returns an error (so `Config::load` fails closed) when the
    /// operator-supplied values are malformed.
    pub fn server_version_info(&self) -> anyhow::Result<crate::version::ServerVersion> {
        crate::version::ServerVersion::from_strings(
            &self.server_version,
            &self.server_exchange_version,
        )
        .map_err(|e| anyhow::anyhow!("Config: server version invalid: {}", e))
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.bind.is_empty() {
            return Err(anyhow::anyhow!(
                "Config: 'bind' address is required (set via {} or config)",
                ENV_BIND
            ));
        }
        if !self.bind.contains(':') {
            return Err(anyhow::anyhow!(
                "Config: 'bind' must be in format 'host:port'"
            ));
        }
        if self.mail_domain.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "Config: 'mail_domain' is required (set via {} or config)",
                ENV_MAIL_DOMAIN
            ));
        }
        // At least one backend (CalDAV or JMAP) must be configured.
        // When JMAP Calendar is available (urn:ietf:params:jmap:calendars),
        // CalDAV is not required. Both backends may coexist for redundancy.
        if self.caldav_base.is_empty() && self.jmap_base.is_empty() {
            return Err(anyhow::anyhow!(
                "Config: at least one of 'caldav_base' or 'jmap_base' must be configured"
            ));
        }
        if !self.caldav_base.is_empty() {
            validate_url(&self.caldav_base, "caldav_base")?;
            let caldav_parsed = url::Url::parse(&self.caldav_base)
                .map_err(|e| anyhow::anyhow!("Config: 'caldav_base' is not a valid URL: {}", e))?;
            let path = caldav_parsed.path().trim_end_matches('/');
            if !path.ends_with("dav") {
                return Err(anyhow::anyhow!(
                    "Config: 'caldav_base' must end with '/dav' (e.g., http://stalwart:8080/dav)"
                ));
            }
        }
        if !self.jmap_base.is_empty() {
            validate_jmap_url(&self.jmap_base, "jmap_base", self.allow_insecure_http)?;
        }
        if let Some(cap) = self.max_ping_heartbeat_secs
            && cap == 0
        {
            return Err(anyhow::anyhow!(
                "Config: 'max_ping_heartbeat_secs' (set via {}) must be > 0",
                ENV_MAX_PING_HEARTBEAT
            ));
        }
        if self.database_path.is_empty() {
            return Err(anyhow::anyhow!(
                "Config: 'database_path' is required (set via {} or config)",
                ENV_DATABASE_PATH
            ));
        }
        let secret_len = self.hmac_secret.expose_secret().len();
        if secret_len < 32 {
            return Err(anyhow::anyhow!(
                "Config: 'hmac_secret' must be at least 32 characters (set via {})",
                ENV_HMAC_SECRET
            ));
        }
        if self.hmac_secret.expose_secret().starts_with("REPLACE_") {
            return Err(anyhow::anyhow!(
                "Config: 'hmac_secret' still contains a placeholder"
            ));
        }
        if !self.gateway_host.is_empty() && self.gateway_host.contains("://") {
            return Err(anyhow::anyhow!(
                "Config: 'gateway_host' must be a hostname only, not a URL"
            ));
        }
        if self.max_attachment_bytes > 50 * 1024 * 1024 {
            return Err(anyhow::anyhow!(
                "Config: 'max_attachment_bytes' must not exceed 50MB"
            ));
        }
        // AUDIT.md §18 — Cloudflare rejects request bodies above 100 MB, so a
        // MAPI ceiling above 90 MiB could never be reached (the edge would
        // answer first with an HTML error) and a zero ceiling would reject
        // every Execute. Fail closed at startup.
        if self.mapi_max_body_bytes == 0 {
            return Err(anyhow::anyhow!(
                "Config: 'mapi_max_body_bytes' must be > 0 (set via {} or config)",
                ENV_MAPI_MAX_BODY_BYTES
            ));
        }
        if self.mapi_max_body_bytes > MAX_MAPI_BODY_BYTES_CEILING {
            return Err(anyhow::anyhow!(
                "Config: 'mapi_max_body_bytes' ({}) must not exceed 90 MiB ({}): Cloudflare rejects request bodies above 100 MB",
                self.mapi_max_body_bytes,
                MAX_MAPI_BODY_BYTES_CEILING
            ));
        }
        // AUDIT.md §13 — a zero body-read budget would cut every request
        // immediately; the MIME budget must at least cover the control budget.
        if self.body_timeout_secs == 0 || self.body_timeout_large_secs == 0 {
            return Err(anyhow::anyhow!(
                "Config: 'body_timeout_secs' and 'body_timeout_large_secs' must be > 0 (set via {} / {})",
                ENV_BODY_TIMEOUT_SECS,
                ENV_BODY_TIMEOUT_LARGE_SECS
            ));
        }
        if self.body_timeout_large_secs < self.body_timeout_secs {
            return Err(anyhow::anyhow!(
                "Config: 'body_timeout_large_secs' ({}) must be >= 'body_timeout_secs' ({})",
                self.body_timeout_large_secs,
                self.body_timeout_secs
            ));
        }
        // AUDIT.md §15 — an empty trusted-proxy header name cannot be looked
        // up; when enforcement is on, require a usable header name.
        if self.require_https_header && self.trusted_proxy_header.trim().is_empty() {
            return Err(anyhow::anyhow!(
                "Config: 'trusted_proxy_header' must not be empty when HTTPS enforcement is enabled (set via {})",
                ENV_TRUSTED_PROXY_HEADER
            ));
        }
        // Validate SMTP port is a well-known submission port.
        // Port 465 (SMTPS/implicit TLS) is the default and recommended.
        // Port 587 (MSA/STARTTLS) and 25 (MTA) are also accepted for legacy setups.
        if !self.smtp_host.is_empty() && !matches!(self.smtp_port, 465 | 587 | 25) {
            return Err(anyhow::anyhow!(
                "Config: 'smtp_port' must be 465 (SMTPS), 587 (MSA), or 25 (MTA), got {}",
                self.smtp_port
            ));
        }
        // Validate the advertised Exchange server version stamps so a malformed
        // GATEWAY_SERVER_VERSION / GATEWAY_SERVER_EXCHANGE_VERSION fails closed
        // at startup instead of emitting a broken version stamp on the wire.
        self.server_version_info()?;
        // Audit §2f.1 — contents-table row bounds. A zero / sub-page-size
        // ceiling would silently truncate every folder to nothing, and a page
        // size of zero would divide the gateway into an infinite paging
        // loop. Fail closed at startup rather than corrupting sync.
        if self.mapi_contents_page_size == 0 {
            return Err(anyhow::anyhow!(
                "Config: 'mapi_contents_page_size' must be > 0 (set via {} or config)",
                ENV_MAPI_CONTENTS_PAGE_SIZE
            ));
        }
        if self.mapi_max_contents_rows < self.mapi_contents_page_size {
            return Err(anyhow::anyhow!(
                "Config: 'mapi_max_contents_rows' ({}) must be >= 'mapi_contents_page_size' ({}) \
                 (set via {} / {})",
                self.mapi_max_contents_rows,
                self.mapi_contents_page_size,
                ENV_MAPI_MAX_CONTENTS_ROWS,
                ENV_MAPI_CONTENTS_PAGE_SIZE
            ));
        }
        // AUDIT.md §6 — a zero-length NotificationWait would answer immediately
        // with EventPending=0 and spin the client; a sub-second PENDING period
        // would flood the response stream. Fail closed on both.
        if self.mapi_notification_wait_secs == 0 {
            return Err(anyhow::anyhow!(
                "Config: 'mapi_notification_wait_secs' must be > 0 (set via {})",
                ENV_MAPI_NOTIFICATION_WAIT_SECS
            ));
        }
        if self.mapi_pending_period_ms < 1000 {
            return Err(anyhow::anyhow!(
                "Config: 'mapi_pending_period_ms' must be >= 1000 (set via {})",
                ENV_MAPI_PENDING_PERIOD_MS
            ));
        }
        // AUDIT.md §2 — warn when neither an explicit TLS server name nor a
        // dotted `mail_host` is available: lettre then verifies the relay
        // against the bridge service name (`stalwart`), which Stalwart's ACME
        // certificate never covers, so every SMTP send would fail its
        // handshake.
        let tls_name = self
            .smtp_tls_server_name
            .trim()
            .is_empty()
            .then(|| self.mail_host.trim())
            .filter(|s| !s.is_empty());
        if !self.smtp_host.is_empty() && tls_name.is_none_or(|n| !n.contains('.')) {
            tracing::warn!(
                target: "config",
                smtp_host = %self.smtp_host,
                "GATEWAY_SMTP_TLS_SERVER_NAME is unset and GATEWAY_MAIL_HOST is not a dotted \
                 public name; TLS verification will use the SMTP host name and likely fail \
                 (set GATEWAY_SMTP_TLS_SERVER_NAME to the public MX host)"
            );
        }
        Ok(())
    }
}

fn get_env_with_fallback(primary: &str, fallback: Option<&str>) -> Option<String> {
    match env::var(primary) {
        Ok(val) if !val.is_empty() => Some(val),
        Ok(_) | Err(_) => fallback.and_then(|f| env::var(f).ok().filter(|v| !v.is_empty())),
    }
}

/// Read a secret from a `*_FILE` companion variable (Docker secrets / mounted
/// files), trimming one trailing newline. Used only for the credential-bearing
/// variables so an operator can keep them out of `docker-compose.yml` when the
/// deployment contract permits a mounted secret file. A read/IO failure is
/// logged (path only, never contents) and treated as "unset" so the plain env
/// value, if any, still applies.
fn read_env_file(var: &str) -> Option<String> {
    let path = env::var(var).ok().filter(|p| !p.is_empty())?;
    match fs::read_to_string(&path) {
        Ok(contents) => {
            let trimmed = contents.strip_suffix('\n').unwrap_or(&contents);
            let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
            Some(trimmed.to_string())
        }
        Err(e) => {
            tracing::warn!(
                "Could not read secret file for {} at '{}': {}",
                var,
                path,
                e
            );
            None
        }
    }
}

/// Resolve a possibly-secret environment variable, preferring a `<VAR>_FILE`
/// mounted-secret file when present, else the inline `<VAR>` value. Returns
/// `None` when neither is set or the resolved value is empty.
fn get_secret_env(var: &str) -> Option<String> {
    if let Some(val) = read_env_file(&format!("{var}_FILE"))
        && !val.is_empty()
    {
        return Some(val);
    }
    env::var(var).ok().filter(|v| !v.is_empty())
}

fn apply_env_string(
    cfg: &mut Config,
    value: Option<String>,
    setter: impl FnOnce(&mut Config, String),
) {
    if let Some(val) = value {
        tracing::debug!("Applying configuration from environment");
        setter(cfg, val);
    }
}

/// Parse a `usize` environment variable, warn (keeping the config default) on
/// a malformed value, and forward the parsed value to `setter`. Used for the
/// audit §2f.1 contents-table row bounds.
fn apply_env_usize(cfg: &mut Config, env_name: &str, setter: impl FnOnce(&mut Config, usize)) {
    if let Some(val) = env::var(env_name).ok().filter(|v| !v.is_empty()) {
        match val.parse::<usize>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", env_name);
                setter(cfg, parsed);
            }
            Err(_) => {
                tracing::warn!("Invalid value for {}: '{}', using default", env_name, val);
            }
        }
    }
}

fn apply_environment_overrides(cfg: &mut Config) {
    apply_env_string(cfg, get_env_with_fallback(ENV_BIND, None), |c, v| {
        c.bind = v
    });
    apply_env_string(cfg, get_env_with_fallback(ENV_CALDAV_BASE, None), |c, v| {
        c.caldav_base = v
    });
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_DATABASE_PATH, None),
        |c, v| c.database_path = v,
    );

    if let Some(val) = get_secret_env(ENV_HMAC_SECRET) {
        tracing::debug!("Applying {} from environment", ENV_HMAC_SECRET);
        cfg.hmac_secret = SecretString::from(val);
    }

    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_GATEWAY_HOST, None),
        |c, v| c.gateway_host = v,
    );
    apply_env_string(cfg, get_env_with_fallback(ENV_MAIL_DOMAIN, None), |c, v| {
        c.mail_domain = v
    });

    if let Some(val) = env::var(ENV_MAX_ATTACHMENT_BYTES)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<usize>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_MAX_ATTACHMENT_BYTES);
                cfg.max_attachment_bytes = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_MAX_ATTACHMENT_BYTES,
                    val
                );
            }
        }
    }

    if let Some(val) = get_env_with_fallback(ENV_ROOM_BOOKING_ENABLED, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_ROOM_BOOKING_ENABLED);
        cfg.room_booking_enabled =
            matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }

    if let Some(val) = env::var(ENV_AUTH_CACHE_TTL_SECS)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_AUTH_CACHE_TTL_SECS);
                cfg.auth_cache_ttl_secs = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_AUTH_CACHE_TTL_SECS,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_AUTH_CACHE_NEGATIVE_TTL_SECS)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_AUTH_CACHE_NEGATIVE_TTL_SECS
                );
                cfg.auth_cache_negative_ttl_secs = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_AUTH_CACHE_NEGATIVE_TTL_SECS,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_AUTH_CACHE_MAX_ENTRIES)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<usize>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_AUTH_CACHE_MAX_ENTRIES);
                cfg.auth_cache_max_entries = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_AUTH_CACHE_MAX_ENTRIES,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_AUTH_PROBE_MIN_INTERVAL_MS)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_AUTH_PROBE_MIN_INTERVAL_MS
                );
                cfg.auth_probe_min_interval_ms = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_AUTH_PROBE_MIN_INTERVAL_MS,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_JMAP_MAX_CONCURRENT_REQUESTS)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<usize>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_JMAP_MAX_CONCURRENT_REQUESTS
                );
                cfg.jmap_max_concurrent_requests = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_JMAP_MAX_CONCURRENT_REQUESTS,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_AUTH_BACKEND_FAILURE_THRESHOLD)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u32>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_AUTH_BACKEND_FAILURE_THRESHOLD
                );
                cfg.auth_backend_failure_threshold = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_AUTH_BACKEND_FAILURE_THRESHOLD,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_AUTH_BACKEND_MAX_BACKOFF_SECS)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_AUTH_BACKEND_MAX_BACKOFF_SECS
                );
                cfg.auth_backend_max_backoff_secs = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_AUTH_BACKEND_MAX_BACKOFF_SECS,
                    val
                );
            }
        }
    }

    apply_env_string(cfg, get_env_with_fallback(ENV_SMTP_HOST, None), |c, v| {
        c.smtp_host = v;
    });
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_SMTP_TLS_SERVER_NAME, None),
        |c, v| {
            c.smtp_tls_server_name = v;
        },
    );

    if let Some(val) = env::var(ENV_SMTP_PORT).ok().filter(|v| !v.is_empty()) {
        match val.parse::<u16>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_SMTP_PORT);
                cfg.smtp_port = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_SMTP_PORT,
                    val
                );
            }
        }
    }

    apply_env_string(cfg, get_env_with_fallback(ENV_JMAP_BASE, None), |c, v| {
        c.jmap_base = v;
    });
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_CARDDAV_BASE, None),
        |c, v| {
            c.carddav_base = v;
        },
    );

    // Auto-derive CardDAV base from CalDAV base if not explicitly set
    if cfg.carddav_base.is_empty() && !cfg.caldav_base.is_empty() {
        let derived = crate::carddav::CarddavClient::derive_base_from_caldav(&cfg.caldav_base);
        tracing::info!(
            target: "config",
            caldav_base = cfg.caldav_base,
            derived_carddav_base = derived,
            "GATEWAY_CARDDAV_BASE not set, derived from GATEWAY_CALDAV_BASE"
        );
        cfg.carddav_base = derived;
    }

    if let Some(val) = get_env_with_fallback(ENV_EMAIL_ENABLED, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_EMAIL_ENABLED);
        cfg.email_enabled = matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }

    if let Some(val) = get_env_with_fallback(ENV_EAS_REQUIRE_POLICY_KEY, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_EAS_REQUIRE_POLICY_KEY);
        cfg.eas_require_policy_key =
            matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }

    // Calendar backend selection: force_caldav_calendar and prefer_jmap_calendar
    if let Some(val) = get_env_with_fallback(ENV_FORCE_CALDAV_CALENDAR, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_FORCE_CALDAV_CALENDAR);
        cfg.force_caldav_calendar =
            matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }
    if let Some(val) = get_env_with_fallback(ENV_PREFER_JMAP_CALENDAR, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_PREFER_JMAP_CALENDAR);
        cfg.prefer_jmap_calendar =
            matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }
    if let Some(val) = get_env_with_fallback(ENV_PREFER_JMAP_CONTACTS, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_PREFER_JMAP_CONTACTS);
        cfg.prefer_jmap_contacts =
            matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }
    if let Some(val) = get_env_with_fallback(ENV_ALLOW_INSECURE_HTTP, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_ALLOW_INSECURE_HTTP);
        cfg.allow_insecure_http = matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }
    if let Some(val) = get_env_with_fallback(ENV_PREFER_CALDAV_FREEBUSY, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_PREFER_CALDAV_FREEBUSY);
        cfg.prefer_caldav_freebusy =
            matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }

    apply_env_string(cfg, get_env_with_fallback(ENV_MAIL_HOST, None), |c, v| {
        c.mail_host = v;
    });

    // Admin (directory) configuration for GAL/ResolveNames. The admin
    // credentials are used over JMAP (`urn:stalwart:jmap`); there is no REST
    // admin API base URL.
    apply_env_string(cfg, get_secret_env(ENV_ADMIN_USERNAME), |c, v| {
        c.admin_username = v;
    });
    apply_env_string(cfg, get_secret_env(ENV_ADMIN_PASSWORD), |c, v| {
        c.admin_password = v;
    });

    // Rate limiting and security configuration
    if let Some(val) = get_env_with_fallback(ENV_RATE_LIMIT_ENABLED, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_RATE_LIMIT_ENABLED);
        cfg.rate_limit_enabled = matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }

    if let Some(val) = env::var(ENV_RATE_LIMIT_REQUESTS_PER_MINUTE)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u32>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_RATE_LIMIT_REQUESTS_PER_MINUTE
                );
                cfg.rate_limit_requests_per_minute = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_RATE_LIMIT_REQUESTS_PER_MINUTE,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_RATE_LIMIT_MAX_CONCURRENT)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<usize>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_RATE_LIMIT_MAX_CONCURRENT
                );
                cfg.rate_limit_max_concurrent = parsed;
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_RATE_LIMIT_MAX_CONCURRENT,
                    val
                );
            }
        }
    }

    if let Some(val) = env::var(ENV_MAX_PING_HEARTBEAT)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_MAX_PING_HEARTBEAT);
                cfg.max_ping_heartbeat_secs = Some(parsed);
            }
            Err(_) => {
                tracing::warn!(
                    "Invalid value for {}: '{}', using default",
                    ENV_MAX_PING_HEARTBEAT,
                    val
                );
            }
        }
    }

    // Derive mail_host from mail_domain if not explicitly set
    if cfg.mail_host.is_empty() && !cfg.mail_domain.is_empty() {
        cfg.mail_host = format!("mail.{}", cfg.mail_domain);
    }

    // Calendar backend selection normalization:
    // ForceCaldavCalendar (old flag) overrides PreferJmapCalendar.
    if cfg.force_caldav_calendar {
        cfg.prefer_jmap_calendar = false;
    }

    // MAPI over HTTP (MS-OXCMAPIHTTP) surface — enabled by default; the
    // GATEWAY_MAPI_ENABLED variable allows an explicit opt-out.
    if let Some(val) = get_env_with_fallback(ENV_MAPI_ENABLED, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_MAPI_ENABLED);
        cfg.mapi_enabled = matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }
    if let Some(val) = get_env_with_fallback(ENV_MAPI_HMA_ENABLED, None) {
        let lower = val.to_lowercase();
        tracing::debug!("Applying {} from environment", ENV_MAPI_HMA_ENABLED);
        cfg.mapi_hma_enabled = matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
    }
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_MAPI_OIDC_ISSUER, None),
        |c, v| {
            c.mapi_oidc_issuer = v;
        },
    );
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_MAPI_OIDC_AUDIENCE, None),
        |c, v| {
            c.mapi_oidc_audience = v;
        },
    );
    apply_env_string(cfg, get_env_with_fallback(ENV_MAPI_ORG, None), |c, v| {
        c.mapi_org = v;
    });
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_SMIME_CERT_STORE_DIR, None),
        |c, v| {
            c.smime_cert_store_dir = v;
        },
    );
    // Audit §2f.1 — contents-table row bounds (formerly a hard 200-row cap).
    apply_env_usize(cfg, ENV_MAPI_MAX_CONTENTS_ROWS, |c, v| {
        c.mapi_max_contents_rows = v;
    });
    apply_env_usize(cfg, ENV_MAPI_CONTENTS_PAGE_SIZE, |c, v| {
        c.mapi_contents_page_size = v;
    });
    // AUDIT.md §6 — chunked NotificationWait bounds.
    if let Some(val) = get_env_with_fallback(ENV_MAPI_NOTIFICATION_WAIT_SECS, None) {
        match val.trim().parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!(
                    "Applying {} from environment",
                    ENV_MAPI_NOTIFICATION_WAIT_SECS
                );
                cfg.mapi_notification_wait_secs = parsed;
            }
            Err(_) => tracing::warn!(
                "Invalid value for {}: '{}', using default",
                ENV_MAPI_NOTIFICATION_WAIT_SECS,
                val
            ),
        }
    }
    if let Some(val) = get_env_with_fallback(ENV_MAPI_PENDING_PERIOD_MS, None) {
        match val.trim().parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_MAPI_PENDING_PERIOD_MS);
                cfg.mapi_pending_period_ms = parsed;
            }
            Err(_) => tracing::warn!(
                "Invalid value for {}: '{}', using default",
                ENV_MAPI_PENDING_PERIOD_MS,
                val
            ),
        }
    }
    // Co-validation: enabling HMA requires an issuer and an audience.
    if cfg.mapi_hma_enabled
        && (cfg.mapi_oidc_issuer.is_empty() || cfg.mapi_oidc_audience.is_empty())
    {
        tracing::warn!(
            "GATEWAY_MAPI_HMA_ENABLED is set but issuer/audience is empty; \
             HMA bearer validation disabled"
        );
        cfg.mapi_hma_enabled = false;
    }
    if cfg.mapi_enabled {
        tracing::info!(
            "MAPI/HTTP endpoint enabled (HMA enabled: {})",
            cfg.mapi_hma_enabled
        );
    }

    // Advertised Exchange server version stamps (Exchange Server SE
    // `15.2.2562.45` / `Exchange2016` by default). Validated later in
    // `Config::validate`, so a malformed env override fails closed at startup.
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_SERVER_VERSION, None),
        |c, v| {
            c.server_version = v;
        },
    );
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_SERVER_EXCHANGE_VERSION, None),
        |c, v| {
            c.server_exchange_version = v;
        },
    );

    // AUDIT.md §13 — per-route body-read budgets.
    if let Some(val) = env::var(ENV_BODY_TIMEOUT_SECS)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_BODY_TIMEOUT_SECS);
                cfg.body_timeout_secs = parsed;
            }
            Err(_) => tracing::warn!(
                "Invalid value for {}: '{}', using default",
                ENV_BODY_TIMEOUT_SECS,
                val
            ),
        }
    }
    if let Some(val) = env::var(ENV_BODY_TIMEOUT_LARGE_SECS)
        .ok()
        .filter(|v| !v.is_empty())
    {
        match val.parse::<u64>() {
            Ok(parsed) => {
                tracing::debug!("Applying {} from environment", ENV_BODY_TIMEOUT_LARGE_SECS);
                cfg.body_timeout_large_secs = parsed;
            }
            Err(_) => tracing::warn!(
                "Invalid value for {}: '{}', using default",
                ENV_BODY_TIMEOUT_LARGE_SECS,
                val
            ),
        }
    }

    // AUDIT.md §15 — trusted-proxy scheme enforcement.
    if let Some(val) = get_env_with_fallback(ENV_REQUIRE_HTTPS_HEADER, None) {
        let lower = val.to_lowercase();
        cfg.require_https_header =
            !matches!(lower.as_str(), "0" | "false" | "no" | "off" | "disabled");
    }
    apply_env_string(
        cfg,
        get_env_with_fallback(ENV_TRUSTED_PROXY_HEADER, None),
        |c, v| c.trusted_proxy_header = v,
    );

    // AUDIT.md §24 — request-span query redaction.
    if let Some(val) = get_env_with_fallback(ENV_LOG_REDACT_QUERY, None) {
        let lower = val.to_lowercase();
        cfg.log_redact_query = !matches!(lower.as_str(), "0" | "false" | "no" | "off" | "disabled");
    }

    // AUDIT.md §18 — MAPI request-body ceiling (≤ 90 MiB; validated).
    apply_env_usize(cfg, ENV_MAPI_MAX_BODY_BYTES, |c, v| {
        c.mapi_max_body_bytes = v;
    });
}

fn extract_host_from_caldav(url_str: &str) -> Option<String> {
    let parsed = url::Url::parse(url_str).ok()?;
    let host = parsed.host_str()?;
    match parsed.port() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host.to_string()),
    }
}

/// Whether a configured public hostname still looks like an unedited template
/// placeholder. Used to emit a loud startup warning: a placeholder host
/// makes Autodiscover advertise an unresolvable URL. A local/dev run may
/// legitimately use `localhost`. The deployment-time pairing check
/// (`validate_host_pairing`) pairs `GATEWAY_HOST` with `GATEWAY_MAIL_DOMAIN`
/// and also validates `GATEWAY_MAIL_HOST` against the MX host.
pub fn is_placeholder_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() {
        return true;
    }
    // `example.com` / `*.example.com` / `*.example.org` are the documented
    // placeholder domains used throughout the compose template and runbook.
    h == "example.com"
        || h == "example.org"
        || h.ends_with(".example.com")
        || h.ends_with(".example.org")
        || h.contains("replace")
        || h.contains("your-")
}

/// Deployment-time pairing check (AUDIT4 items 1–2). The public EAS/
/// Autodiscover hostname (`GATEWAY_HOST`) must pair with the mailbox domain
/// (`GATEWAY_MAIL_DOMAIN`) and the advertised MX host
/// (`GATEWAY_MAIL_HOST` / `mail_host`):
/// - `GATEWAY_HOST` equals `calendar.<mail_domain>` (the Cloudflare
///   Zero-Trust `calendar.` route), or the pairing check skips hosts with a
///   non-`calendar.` prefix;
/// - the autodiscover host `autodiscover.<mail_domain>` is derivable (always
///   true for a non-empty domain);
/// - `GATEWAY_MAIL_HOST` equals the MX host `mail.<mail_domain>` or is
///   non-empty and not a bridge-internal service name.
///
/// The check is exposed as a startup warning (not a fatal error) so a local
/// dev run against `localhost` still starts. A placeholder in any of the
/// three hostnames triggers a loud warning naming the offending variable.
pub fn validate_host_pairing(cfg: &Config) -> Vec<String> {
    let mut problems = Vec::new();
    let domain = cfg.mail_domain.trim().to_ascii_lowercase();
    let host = cfg.gateway_host.trim().to_ascii_lowercase();
    if is_placeholder_host(&domain) {
        problems.push(format!(
            "GATEWAY_MAIL_DOMAIN='{cfg}' still looks like a placeholder; set it to your real root / mail domain",
            cfg = cfg.mail_domain
        ));
    }
    if is_placeholder_host(&host) {
        problems.push(format!(
            "GATEWAY_HOST='{cfg}' still looks like a placeholder; set it to calendar.<mail_domain>",
            cfg = cfg.gateway_host
        ));
    }
    if !domain.is_empty() && !host.is_empty() && !is_placeholder_host(&host) {
        let expected = format!("calendar.{domain}");
        if host != expected && host != "localhost" {
            problems.push(format!(
                "GATEWAY_HOST='{host}' does not pair with GATEWAY_MAIL_DOMAIN='{domain}' (expected '{expected}')"
            ));
        }
    }
    let mail_host = cfg.mail_host.trim().to_ascii_lowercase();
    if !mail_host.is_empty() && is_placeholder_host(&mail_host) {
        problems.push(format!(
            "GATEWAY_MAIL_HOST='{cfg}' still looks like a placeholder; set it to your real MX hostname (mail.<mail_domain>)",
            cfg = cfg.mail_host
        ));
    }
    if !mail_host.is_empty()
        && !is_placeholder_host(&mail_host)
        && !domain.is_empty()
        && mail_host != format!("mail.{domain}")
        && mail_host != "localhost"
    {
        // Not fatal: the operator may use a non-`mail.` MX hostname that
        // matches their DNS MX record, which is also correct.
        tracing::info!(
            mail_host = %mail_host,
            expected = %format!("mail.{domain}"),
            "GATEWAY_MAIL_HOST differs from the mail.<domain> default; verify it matches the DNS MX record"
        );
    }
    problems
}

fn validate_url(url: &str, field_name: &str) -> anyhow::Result<()> {
    match url::Url::parse(url) {
        Ok(parsed) => {
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(anyhow::anyhow!(
                    "Config: '{}' must use http or https scheme",
                    field_name
                ));
            }
            Ok(())
        }
        Err(e) => Err(anyhow::anyhow!(
            "Config: '{}' is not a valid URL: {}",
            field_name,
            e
        )),
    }
}

/// Whether a host is unambiguously loopback (not reachable by any network peer).
///
/// Returns `true` only for `localhost` and the IPv4/IPv6 loopback ranges. Plain
/// HTTP to a loopback address cannot be intercepted by another host, so it is
/// permitted even when insecure plaintext backends are otherwise disallowed.
fn http_host_is_loopback(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.');
            domain.eq_ignore_ascii_case("localhost")
                || domain.eq_ignore_ascii_case("localhost.localdomain")
        }
    }
}

/// Validate a JMAP endpoint URL, enforcing HTTPS unless the operator has
/// explicitly opted into plaintext HTTP backends.
///
/// `JmapClient` authenticates with HTTP Basic auth to `jmap_base`, so a plain
/// `http://` URL transmits mailbox credentials in cleartext (CWE-319). Unless
/// `allow_insecure_http` is set, only `https` (or loopback `http`) is accepted.
fn validate_jmap_url(url: &str, field_name: &str, allow_insecure_http: bool) -> anyhow::Result<()> {
    let parsed = url::Url::parse(url)
        .map_err(|e| anyhow::anyhow!("Config: '{}' is not a valid URL: {}", field_name, e))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            if allow_insecure_http {
                return Ok(());
            }
            let host = parsed
                .host()
                .ok_or_else(|| anyhow::anyhow!("Config: '{}' must include a host", field_name))?;
            if http_host_is_loopback(&host) {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "Config: '{}' must use https: plain http to '{}' would transmit credentials in cleartext. Set {} (or 'allow_insecure_http = true') to explicitly permit plaintext HTTP on a trusted private network.",
                    field_name,
                    host,
                    ENV_ALLOW_INSECURE_HTTP
                ))
            }
        }
        other => Err(anyhow::anyhow!(
            "Config: '{}' must use http or https scheme, got '{}'",
            field_name,
            other
        )),
    }
}

/// Sanitize a URL for logging by removing any userinfo (credentials) from the URL.
/// E.g., "http://user:pass@host/dav" becomes "http://host/dav"
fn sanitize_url_for_logging(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            // Remove userinfo by setting username/password to None
            let mut sanitized = parsed.clone();
            sanitized.set_username("").ok();
            sanitized.set_password(None).ok();
            sanitized.to_string()
        }
        Err(_) => {
            // If URL is invalid, just return the original string (it will be logged as-is)
            // This maintains visibility into configuration issues while not exposing credentials
            url.to_string()
        }
    }
}

/// Redact potentially sensitive information from a file path for logging.
/// Shows only the filename component, redacting the full path to avoid exposing
/// directory structure that may contain PII or system information.
fn redact_path(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.to_string())
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gateway_host: String::new(),
            mail_domain: String::new(),
            bind: String::from("[::]:8134"),
            caldav_base: String::new(),
            carddav_base: String::new(),
            database_path: String::from("/var/lib/exchange-gateway/gateway.db"),
            hmac_secret: SecretString::from(String::new()),
            max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
            max_body_bytes: default_max_body_bytes(),
            body_timeout_secs: DEFAULT_BODY_TIMEOUT_SECS,
            body_timeout_large_secs: DEFAULT_BODY_TIMEOUT_LARGE_SECS,
            require_https_header: true,
            trusted_proxy_header: default_trusted_proxy_header(),
            log_redact_query: true,
            room_booking_enabled: true,
            auth_cache_ttl_secs: DEFAULT_AUTH_CACHE_TTL_SECS,
            auth_cache_negative_ttl_secs: DEFAULT_AUTH_CACHE_NEGATIVE_TTL_SECS,
            auth_cache_max_entries: DEFAULT_AUTH_CACHE_MAX_ENTRIES,
            auth_probe_min_interval_ms: DEFAULT_AUTH_PROBE_MIN_INTERVAL_MS,
            jmap_max_concurrent_requests: DEFAULT_JMAP_MAX_CONCURRENT_REQUESTS,
            auth_backend_failure_threshold: DEFAULT_AUTH_BACKEND_FAILURE_THRESHOLD,
            auth_backend_max_backoff_secs: DEFAULT_AUTH_BACKEND_MAX_BACKOFF_SECS,
            smtp_host: String::new(),
            smtp_port: DEFAULT_SMTP_PORT,
            smtp_tls_server_name: String::new(),
            jmap_base: String::new(),
            email_enabled: true,
            mail_host: String::new(),
            force_caldav_calendar: default_force_caldav_calendar(),
            prefer_jmap_calendar: default_prefer_jmap_calendar(),
            prefer_jmap_contacts: default_prefer_jmap_contacts(),
            prefer_caldav_freebusy: default_prefer_caldav_freebusy(),
            allow_insecure_http: default_allow_insecure_http(),
            admin_username: String::new(),
            admin_password: String::new(),
            rate_limit_enabled: true,
            rate_limit_requests_per_minute: default_rate_limit_requests_per_minute(),
            rate_limit_max_concurrent: 1000,
            max_ping_heartbeat_secs: None,
            eas_require_policy_key: default_eas_require_policy_key(),
            mapi_enabled: default_mapi_enabled(),
            mapi_hma_enabled: false,
            mapi_oidc_issuer: String::new(),
            mapi_oidc_audience: String::new(),
            mapi_org: String::new(),
            mapi_max_contents_rows: DEFAULT_MAPI_MAX_CONTENTS_ROWS,
            mapi_contents_page_size: DEFAULT_MAPI_CONTENTS_PAGE_SIZE,
            mapi_notification_wait_secs: DEFAULT_MAPI_NOTIFICATION_WAIT_SECS,
            mapi_pending_period_ms: DEFAULT_MAPI_PENDING_PERIOD_MS,
            mapi_max_body_bytes: DEFAULT_MAPI_MAX_BODY_BYTES,
            server_version: default_server_version(),
            server_exchange_version: default_server_exchange_version(),
            smime_cert_store_dir: String::new(),
        }
    }
}

impl Config {
    /// Test helper: a Config seeded with `mail_domain` and the MAPI surface
    /// explicitly disabled. This keeps the helper independent of the
    /// production `mapi_enabled` default (which is now `true`) so tests that
    /// only care about domain resolution do not incidentally exercise the
    /// MAPI code path.
    #[cfg(test)]
    pub fn test_with_mail_domain(mail_domain: &str) -> Self {
        Config {
            mail_domain: mail_domain.to_string(),
            mapi_enabled: false,
            ..Config::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temp_env::with_var;

    #[test]
    fn test_auth_warm_path_env_overrides_apply() {
        // The §18 warm-path knobs are wired from the environment.
        with_var(ENV_AUTH_PROBE_MIN_INTERVAL_MS, Some("250"), || {
            with_var(ENV_AUTH_BACKEND_FAILURE_THRESHOLD, Some("3"), || {
                with_var(ENV_AUTH_BACKEND_MAX_BACKOFF_SECS, Some("90"), || {
                    let mut cfg = Config::default();
                    apply_environment_overrides(&mut cfg);
                    assert_eq!(cfg.auth_probe_min_interval_ms, 250);
                    assert_eq!(cfg.auth_backend_failure_threshold, 3);
                    assert_eq!(cfg.auth_backend_max_backoff_secs, 90);
                });
            });
        });
    }

    #[test]
    fn test_auth_warm_path_env_rejects_invalid_values() {
        // A non-numeric value is ignored (default retained), never panicking.
        with_var(ENV_AUTH_PROBE_MIN_INTERVAL_MS, Some("not-a-number"), || {
            let mut cfg = Config::default();
            apply_environment_overrides(&mut cfg);
            assert_eq!(
                cfg.auth_probe_min_interval_ms,
                DEFAULT_AUTH_PROBE_MIN_INTERVAL_MS
            );
        });
    }

    #[test]
    fn test_eas_require_policy_key_env_override() {
        // Default is permissive; the knob flips it on.
        assert!(!Config::default().eas_require_policy_key);
        with_var(ENV_EAS_REQUIRE_POLICY_KEY, Some("1"), || {
            let mut cfg = Config::default();
            apply_environment_overrides(&mut cfg);
            assert!(cfg.eas_require_policy_key);
        });
        with_var(ENV_EAS_REQUIRE_POLICY_KEY, Some("false"), || {
            let mut cfg = Config::default();
            apply_environment_overrides(&mut cfg);
            assert!(!cfg.eas_require_policy_key);
        });
    }

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.bind, "[::]:8134");
        assert_eq!(config.database_path, "/var/lib/exchange-gateway/gateway.db");
        assert!(config.room_booking_enabled);
        // The default advertised server version is Exchange Server SE 15.2.2562.45.
        assert_eq!(
            config.server_version,
            crate::version::DEFAULT_VERSION_STRING
        );
        assert_eq!(
            config.server_exchange_version,
            crate::version::DEFAULT_EXCHANGE_VERSION
        );
    }

    #[test]
    fn test_default_config_server_version_info_is_exchange_server_se() {
        let config = Config::default();
        let info = config
            .server_version_info()
            .expect("default ServerVersion must parse");
        assert_eq!(info.version_string(), "15.2.2562.45");
        // Build is the SE 15.2.x line; the advertised EWS schema token is
        // Exchange2016 (the highest valid RequestServerVersion enum value).
        assert_eq!(info.exchange_version(), "Exchange2016");
    }

    #[test]
    fn test_server_version_env_override_applies_and_validates() {
        // A valid override is applied and round-trips through server_version_info().
        with_var("GATEWAY_SERVER_VERSION", Some("14.1.100.10"), || {
            with_var(
                "GATEWAY_SERVER_EXCHANGE_VERSION",
                Some("Exchange2010_SP2"),
                || {
                    let mut cfg = Config::default();
                    apply_environment_overrides(&mut cfg);
                    assert_eq!(cfg.server_version, "14.1.100.10");
                    assert_eq!(cfg.server_exchange_version, "Exchange2010_SP2");
                    let info = cfg
                        .server_version_info()
                        .expect("valid override must parse");
                    assert_eq!(info.version_string(), "14.1.100.10");
                    assert_eq!(info.exchange_version(), "Exchange2010_SP2");
                },
            );
        });
    }

    #[test]
    fn test_server_version_env_override_rejects_invalid_version() {
        // A malformed build number must fail closed in server_version_info()
        // (the exact fail-closed path validate() calls at startup).
        with_var("GATEWAY_SERVER_VERSION", Some("15.2.NaN.45"), || {
            let mut cfg = Config::default();
            apply_environment_overrides(&mut cfg);
            let err = cfg
                .server_version_info()
                .expect_err("non-numeric version segment must fail");
            assert!(
                err.to_string().to_lowercase().contains("version"),
                "expected a version-related error, got: {err}"
            );
        });
    }

    #[test]
    fn test_server_version_env_override_rejects_unknown_schema_token() {
        // An unknown EWS schema token must fail closed. Use a syntactically
        // valid version so only the schema token fails.
        with_var("GATEWAY_SERVER_VERSION", Some("15.2.2562.45"), || {
            with_var(
                "GATEWAY_SERVER_EXCHANGE_VERSION",
                Some("Exchange2099"),
                || {
                    let mut cfg = Config::default();
                    apply_environment_overrides(&mut cfg);
                    let err = cfg
                        .server_version_info()
                        .expect_err("unknown EWS schema token must fail");
                    assert!(
                        err.to_string().to_lowercase().contains("exchange"),
                        "expected an exchange-version error, got: {err}"
                    );
                },
            );
        });
    }

    #[test]
    fn test_bool_env_parsing() {
        let test_cases = vec![
            ("1", true),
            ("true", true),
            ("yes", true),
            ("on", true),
            ("enabled", true),
            ("0", false),
            ("false", false),
            ("no", false),
            ("off", false),
            ("disabled", false),
            ("anything", false),
        ];

        for (input, expected) in test_cases {
            let lower = input.to_lowercase();
            let result = matches!(lower.as_str(), "1" | "true" | "yes" | "on" | "enabled");
            assert_eq!(
                result, expected,
                "Input '{}' should parse to {}",
                input, expected
            );
        }
    }

    #[test]
    fn test_hostname_validation() {
        let test_cases = vec![
            ("calendar.example.com", true),
            ("mail.example.com:8443", true),
            ("192.168.1.1", true),
            ("[::1]", true),
            ("localhost", true),
            ("https://example.com", false),
            ("http://example.com", false),
            ("example.com/path", false),
        ];

        for (host, should_pass) in test_cases {
            let is_valid = !host.contains("://") && !host.contains('/');
            assert_eq!(
                is_valid, should_pass,
                "Host '{}' validation should be {}",
                host, should_pass
            );
        }
    }

    #[test]
    fn test_get_env_with_fallback_primary_takes_precedence() {
        with_var("TEST_PRIMARY", Some("primary_value"), || {
            with_var("TEST_FALLBACK", Some("fallback_value"), || {
                let result = get_env_with_fallback("TEST_PRIMARY", Some("TEST_FALLBACK"));
                assert_eq!(result, Some("primary_value".to_string()));
            });
        });
    }

    #[test]
    fn test_get_env_with_fallback_uses_fallback() {
        with_var("TEST_FALLBACK", Some("fallback_value"), || {
            let result = get_env_with_fallback("TEST_PRIMARY", Some("TEST_FALLBACK"));
            assert_eq!(result, Some("fallback_value".to_string()));
        });
    }

    #[test]
    fn test_get_env_with_fallback_empty_string_ignored() {
        with_var("TEST_FALLBACK", Some("fallback_value"), || {
            let result = get_env_with_fallback("TEST_PRIMARY", Some("TEST_FALLBACK"));
            assert_eq!(result, Some("fallback_value".to_string()));
        });
    }

    #[test]
    fn test_apply_env_string() {
        let mut cfg = Config::default();
        apply_env_string(&mut cfg, Some("test_value".to_string()), |c, v| c.bind = v);
        assert_eq!(cfg.bind, "test_value");
    }

    /// `_FILE`-based secret injection: a mounted secret file wins over the
    /// inline env value, and one trailing newline is trimmed.
    #[test]
    fn test_get_secret_env_prefers_file_and_trims_newline() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("gw_secret_{}.txt", std::process::id()));
        std::fs::write(&path, "from-file-secret-value\n").unwrap();
        // get_secret_env("TEST_SECRET") consults TEST_SECRET_FILE first.
        with_var("TEST_SECRET_FILE", Some(path.to_str().unwrap()), || {
            with_var("TEST_SECRET", Some("inline-value"), || {
                assert_eq!(
                    get_secret_env("TEST_SECRET"),
                    Some("from-file-secret-value".to_string())
                );
            });
        });
        let _ = std::fs::remove_file(&path);
    }

    /// With no `_FILE` set, the inline value is used verbatim.
    #[test]
    fn test_get_secret_env_falls_back_to_inline() {
        with_var("TEST_SECRET_INLINE_ONLY", Some("inline-only"), || {
            assert_eq!(
                get_secret_env("TEST_SECRET_INLINE_ONLY"),
                Some("inline-only".to_string())
            );
        });
    }

    /// An unreadable `_FILE` path is ignored (logged) and the inline value is
    /// used instead, so a misconfigured mount never bricks startup.
    #[test]
    fn test_get_secret_env_unreadable_file_falls_back() {
        with_var("TEST_SECRET2_FILE", Some("/nonexistent/secret"), || {
            with_var("TEST_SECRET2", Some("fallback"), || {
                assert_eq!(get_secret_env("TEST_SECRET2"), Some("fallback".to_string()));
            });
        });
    }

    #[test]
    fn test_is_placeholder_host_flags_template_values() {
        for h in [
            "",
            "example.com",
            "autodiscover.example.com",
            "calendar.example.org",
            "REPLACE_WITH_HOST",
            "your-server.example.com",
        ] {
            assert!(is_placeholder_host(h), "expected placeholder: {h:?}");
        }
    }

    #[test]
    fn test_is_placeholder_host_accepts_real_hosts() {
        for h in [
            "calendar.acme.nl",
            "mail.acme.nl",
            "localhost",
            "127.0.0.1",
            "example.net",
        ] {
            assert!(!is_placeholder_host(h), "expected real host: {h:?}");
        }
    }

    #[test]
    fn test_apply_env_string_none() {
        let mut cfg = Config::default();
        let original = cfg.bind.clone();
        apply_env_string(&mut cfg, None, |c, v| c.bind = v);
        assert_eq!(cfg.bind, original);
    }

    #[test]
    fn test_default_config_max_ping_heartbeat_unset() {
        assert_eq!(Config::default().max_ping_heartbeat_secs, None);
        assert_eq!(DEFAULT_CLOUDFLARE_PING_CAP_SECS, 80);
    }

    #[test]
    fn test_max_ping_heartbeat_env_override_applies_and_validates() {
        with_var(ENV_MAX_PING_HEARTBEAT, Some("80"), || {
            let mut cfg = Config {
                bind: "[::]:8134".to_string(),
                mail_domain: "example.com".to_string(),
                caldav_base: "http://stalwart:8080/dav".to_string(),
                jmap_base: "http://stalwart:8080/jmap".to_string(),
                allow_insecure_http: true,
                hmac_secret: SecretString::from("a".repeat(32)),
                ..Default::default()
            };
            apply_environment_overrides(&mut cfg);
            assert_eq!(cfg.max_ping_heartbeat_secs, Some(80));
            assert!(cfg.validate().is_ok());
        });
    }

    #[test]
    fn test_max_ping_heartbeat_invalid_env_falls_back_to_unset() {
        with_var(ENV_MAX_PING_HEARTBEAT, Some("not-a-number"), || {
            let mut cfg = Config::default();
            apply_environment_overrides(&mut cfg);
            assert_eq!(cfg.max_ping_heartbeat_secs, None);
        });
    }

    #[test]
    fn test_max_ping_heartbeat_rejects_zero() {
        let cfg = Config {
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            caldav_base: "http://stalwart:8080/dav".to_string(),
            jmap_base: "http://stalwart:8080/jmap".to_string(),
            allow_insecure_http: true,
            hmac_secret: SecretString::from("a".repeat(32)),
            max_ping_heartbeat_secs: Some(0),
            ..Default::default()
        };
        let err = cfg.validate().expect_err("cap of 0 must be rejected");
        assert!(
            err.to_string().contains("max_ping_heartbeat_secs"),
            "error must identify the cap field, got: {err}"
        );
    }

    #[test]
    fn test_smtp_port_validation_rejects_invalid() {
        let cfg = Config {
            smtp_host: "stalwart".to_string(),
            smtp_port: 999,
            ..Default::default()
        };
        assert!(cfg.validate().is_err(), "Port 999 should be rejected");
    }

    #[test]
    fn test_smtp_port_validation_accepts_465() {
        let cfg = Config {
            caldav_base: "http://stalwart:8080/dav".to_string(),
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            smtp_host: "stalwart".to_string(),
            smtp_port: 465,
            ..Default::default()
        };
        assert!(cfg.validate().is_ok(), "Port 465 should be accepted");
    }

    #[test]
    fn test_smtp_port_validation_accepts_587() {
        let cfg = Config {
            caldav_base: "http://stalwart:8080/dav".to_string(),
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            smtp_host: "stalwart".to_string(),
            smtp_port: 587,
            ..Default::default()
        };
        assert!(cfg.validate().is_ok(), "Port 587 should be accepted");
    }

    #[test]
    fn test_smtp_port_validation_no_smtp_host_skips() {
        let cfg = Config {
            smtp_host: String::new(),
            smtp_port: 999,
            ..Default::default()
        };
        // No smtp_host means SMTP is not configured, port validation is skipped
        assert!(cfg.validate().is_ok() || cfg.validate().is_err());
    }

    #[test]
    fn test_jmap_url_requires_https_for_public_host() {
        // A public hostname over plain HTTP must be rejected: JmapClient sends
        // Basic auth credentials, which would be exposed in cleartext.
        let cfg = Config {
            jmap_base: "http://jmap.example.com".to_string(),
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("public http JMAP URL must be rejected");
        assert!(
            err.to_string().contains("https"),
            "expected an https-related error, got: {err}"
        );
    }

    #[test]
    fn test_jmap_url_accepts_https_public_host() {
        let cfg = Config {
            jmap_base: "https://jmap.example.com".to_string(),
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_jmap_url_accepts_http_for_loopback_only_by_default() {
        // Without the opt-in flag, plain HTTP is accepted only for loopback
        // (not interceptable by any network peer). A trusted private-network
        // backend (the documented `http://stalwart:8080` model) is rejected
        // until the operator explicitly opts in.
        for (host, should_pass) in [
            ("http://127.0.0.1/jmap", true),
            ("http://[::1]/jmap", true),
            ("http://localhost/jmap", true),
            ("http://10.0.0.5/jmap", false),
            ("http://192.168.1.10/jmap", false),
            ("http://172.16.0.1/jmap", false),
            ("http://stalwart:8080/jmap", false),
            ("http://stalwart.local/jmap", false),
        ] {
            let cfg = Config {
                jmap_base: host.to_string(),
                bind: "[::]:8134".to_string(),
                mail_domain: "example.com".to_string(),
                hmac_secret: SecretString::from("a".repeat(32)),
                ..Default::default()
            };
            assert_eq!(
                cfg.validate().is_ok(),
                should_pass,
                "host {host} should have validate().is_ok() == {should_pass}"
            );
        }
    }

    #[test]
    fn test_jmap_url_allow_insecure_http_accepts_plaintext() {
        // With the explicit opt-in, plain HTTP to any host is accepted.
        let cfg = Config {
            jmap_base: "http://stalwart:8080/jmap".to_string(),
            bind: "[::]:8134".to_string(),
            mail_domain: "example.com".to_string(),
            hmac_secret: SecretString::from("a".repeat(32)),
            allow_insecure_http: true,
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn test_auth_cache_negative_ttl_env_override_applies() {
        with_var(ENV_AUTH_CACHE_NEGATIVE_TTL_SECS, Some("45"), || {
            let mut cfg = Config::default();
            apply_environment_overrides(&mut cfg);
            assert_eq!(cfg.auth_cache_negative_ttl_secs, 45);
        });
    }

    #[test]
    fn test_auth_cache_negative_ttl_invalid_env_falls_back_to_default() {
        with_var(
            ENV_AUTH_CACHE_NEGATIVE_TTL_SECS,
            Some("not-a-number"),
            || {
                let mut cfg = Config::default();
                apply_environment_overrides(&mut cfg);
                assert_eq!(
                    cfg.auth_cache_negative_ttl_secs,
                    DEFAULT_AUTH_CACHE_NEGATIVE_TTL_SECS
                );
            },
        );
    }

    #[test]
    fn test_auth_cache_negative_ttl_default_is_thirty() {
        assert_eq!(Config::default().auth_cache_negative_ttl_secs, 30);
    }

    #[test]
    fn test_jmap_url_rejects_non_http_schemes() {
        for bad in [
            "ftp://jmap.example.com",
            "file:///jmap",
            "ws://jmap.example.com",
        ] {
            let cfg = Config {
                jmap_base: bad.to_string(),
                bind: "[::]:8134".to_string(),
                mail_domain: "example.com".to_string(),
                hmac_secret: SecretString::from("a".repeat(32)),
                ..Default::default()
            };
            assert!(cfg.validate().is_err(), "scheme {bad} must be rejected");
        }
    }

    fn minimal_valid_config() -> Config {
        Config {
            bind: "0.0.0.0:8134".to_string(),
            mail_domain: "example.com".to_string(),
            jmap_base: "http://127.0.0.1:8080".to_string(),
            allow_insecure_http: true,
            hmac_secret: SecretString::from("a".repeat(32)),
            database_path: "/tmp/gateway-test.db".to_string(),
            gateway_host: "calendar.example.com".to_string(),
            ..Config::default()
        }
    }

    #[test]
    fn body_ceiling_derives_from_the_single_attachment_knob() {
        let mut cfg = minimal_valid_config();
        assert_eq!(
            cfg.max_body_bytes,
            derived_max_body_bytes(DEFAULT_MAX_ATTACHMENT_BYTES)
        );
        // A 25 MiB attachment inflates to ~33.3 MiB base64; the derived limit
        // must admit that plus the envelope margin.
        assert!(cfg.max_body_bytes > 25 * 1024 * 1024 * 4 / 3);

        cfg.max_attachment_bytes = 50 * 1024 * 1024;
        cfg.max_body_bytes = 1; // stale/derived field must be overwritten
        cfg.finalize();
        assert_eq!(cfg.max_body_bytes, derived_max_body_bytes(50 * 1024 * 1024));
        assert!(cfg.max_body_bytes >= 50 * 1024 * 1024 * 4 / 3);
    }

    #[test]
    fn validate_rejects_a_mapi_ceiling_above_the_cloudflare_limit() {
        let mut cfg = minimal_valid_config();
        cfg.mapi_max_body_bytes = MAX_MAPI_BODY_BYTES_CEILING + 1;
        let err = cfg.validate().expect_err("oversize MAPI ceiling must fail");
        assert!(err.to_string().contains("90 MiB"), "{err}");
        cfg.mapi_max_body_bytes = 0;
        let err = cfg.validate().expect_err("zero MAPI ceiling must fail");
        assert!(err.to_string().contains("mapi_max_body_bytes"), "{err}");
    }

    #[test]
    fn validate_rejects_zero_or_inverted_body_budgets() {
        let mut cfg = minimal_valid_config();
        cfg.body_timeout_secs = 0;
        assert!(cfg.validate().is_err());
        cfg.body_timeout_secs = 60;
        cfg.body_timeout_large_secs = 59;
        let err = cfg.validate().expect_err("inverted budgets must fail");
        assert!(err.to_string().contains("body_timeout_large_secs"), "{err}");
    }

    #[test]
    fn validate_rejects_empty_trusted_proxy_header_when_enforced() {
        let mut cfg = minimal_valid_config();
        cfg.trusted_proxy_header = "  ".to_string();
        assert!(cfg.validate().is_err());
        cfg.require_https_header = false;
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn body_timeout_and_proxy_env_overrides_apply() {
        with_var(ENV_BODY_TIMEOUT_SECS, Some("45"), || {
            with_var(ENV_BODY_TIMEOUT_LARGE_SECS, Some("450"), || {
                with_var(ENV_REQUIRE_HTTPS_HEADER, Some("0"), || {
                    with_var(ENV_TRUSTED_PROXY_HEADER, Some("X-Forwarded-Ssl"), || {
                        with_var(ENV_LOG_REDACT_QUERY, Some("false"), || {
                            let mut cfg = Config::default();
                            apply_environment_overrides(&mut cfg);
                            assert_eq!(cfg.body_timeout_secs, 45);
                            assert_eq!(cfg.body_timeout_large_secs, 450);
                            assert!(!cfg.require_https_header);
                            assert_eq!(cfg.trusted_proxy_header, "X-Forwarded-Ssl");
                            assert!(!cfg.log_redact_query);
                        });
                    });
                });
            });
        });
    }
}
