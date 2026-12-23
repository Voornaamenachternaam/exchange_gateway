// src/models.rs
use crate::attachment::AttachmentManager;
use crate::auth::AuthVerifier;
use crate::caldav::CaldavClient;
use crate::carddav::CarddavClient;
use crate::config::Config;
use crate::directory::{self, DirectoryLookup};
use crate::ews::EwsPushNotifier;
use crate::jmap::JmapClient;
use crate::mapi::handler::MapiState;
use crate::metrics::AppMetrics;
use crate::notifications::{PushNotifier, SubscriptionManager};
use crate::oof::{self, OofManager};
use crate::room::RoomManager;
use crate::smtp::SmtpClient;
use crate::storage::Storage;
use governor::{Quota, RateLimiter, clock::DefaultClock, state::keyed::DefaultKeyedStateStore};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

/// Trust-anchor cache for EAS `ValidateCert`: the last SUCCESSFUL load plus the
/// time of the last failed attempt (for bounded retry backoff). A failed load is
/// never cached as a success, so a transient bundle-mount outage recovers on a
/// later request instead of pinning the gateway to the fallback for its lifetime.
#[derive(Default)]
struct SmimeAnchorCache {
    loaded: Option<Arc<Vec<rustls_pki_types::CertificateDer<'static>>>>,
    /// When `loaded` came from a PARTIAL OS store load (some roots loaded, some
    /// files failed), the instant it was loaded. After `PARTIAL_RETRY` the store
    /// is reloaded so a recovered file can supply the missing root without a
    /// process restart; a permanently unparsable file keeps the usable subset.
    partial_since: Option<std::time::Instant>,
    last_failure: Option<std::time::Instant>,
}

/// Whether a failed trust-anchor load is still inside its retry backoff window.
fn smime_backoff_active(
    last_failure: Option<std::time::Instant>,
    now: std::time::Instant,
    backoff: Duration,
) -> bool {
    last_failure.is_some_and(|t| now.saturating_duration_since(t) < backoff)
}

/// Whether a PARTIAL trust-anchor load has aged past its reload deadline.
fn smime_partial_stale(
    partial_since: Option<std::time::Instant>,
    now: std::time::Instant,
    retry: Duration,
) -> bool {
    partial_since.is_some_and(|t| now.saturating_duration_since(t) >= retry)
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: Config,
    pub storage: Arc<Storage>,
    pub attachment_manager: Arc<AttachmentManager>,
    pub room_manager: Arc<RoomManager>,
    pub auth_verifier: Arc<AuthVerifier>,
    /// Directory service for GAL/ResolveNames (None if not configured)
    pub directory: Option<Arc<dyn DirectoryLookup>>,
    /// Last-known-good Offline Address Book snapshot (ROADMAP item 10). A
    /// complete GAL is cached so a directory outage keeps serving it instead of
    /// publishing an empty book that would overwrite Outlook's good cache. See
    /// [`crate::oab::OabCache`].
    pub oab_cache: Arc<crate::oab::OabCache>,
    /// OOF manager for Out of Office settings (None if not configured)
    pub oof_manager: Option<Arc<dyn OofManager>>,
    /// Notification subscription manager for streaming notifications
    pub subscription_manager: Arc<SubscriptionManager>,
    /// SMTP client for sending email (None if email is disabled or SMTP not configured)
    pub smtp_client: Option<Arc<SmtpClient>>,
    /// JMAP client for reading/syncing email (None if email is disabled or JMAP not configured)
    pub jmap_client: Option<Arc<JmapClient>>,
    /// CardDAV client for contacts sync (None if CardDAV not configured)
    pub carddav_client: Option<Arc<CarddavClient>>,
    /// CalDAV client shared by every calendar/task/notes path: EAS and EWS
    /// calendar sync, the Tasks/Notes mirror, the MAPI calendar contents table
    /// and the readiness probe. Each of those used to build its own
    /// `CaldavClient` per request, so every calendar Sync paid a fresh TCP+TLS
    /// handshake to Stalwart and threw its connection pool away afterwards.
    /// `None` when the client could not be built at startup (see
    /// [`AppState::caldav`]).
    pub caldav_client: Option<Arc<CaldavClient>>,
    /// Why `caldav_client` is `None`. Only set when the startup construction
    /// failed, so the per-request call sites can log the original cause instead
    /// of a generic "unavailable".
    caldav_client_error: Option<Arc<str>>,
    /// Application metrics collector.
    pub metrics: Arc<AppMetrics>,
    /// Per-client rate limiter, keyed by the edge-reported client IP
    /// (`CF-Connecting-IP`, `Forwarded`, then first `X-Forwarded-For`),
    /// with a shared global fallback bucket. Keying is deliberate: a single
    /// global bucket would let the target clients throttle each other
    /// behind Cloudflare/Microsoft datacenter IPs, while a username key
    /// cannot be used here because the middleware runs pre-authentication
    /// and the raw Basic header is attacker-controlled. None if disabled.
    ///
    /// Stale keys are evicted by a periodic `retain_recent` sweep spawned at
    /// construction, so the keyed store cannot grow without bound.
    pub rate_limiter:
        Option<Arc<RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock>>>,
    /// MAPI/HTTP (MS-OXCMAPIHTTP) session state. None if `mapi_enabled` is false.
    pub mapi: Option<Arc<MapiState>>,
    /// Shared registry of live JMAP EventSource push monitors (RFC 8620 §7.3),
    /// deduplicated per mailbox. The MAPI notification path and the EAS Ping
    /// loop both register here so one SSE stream feeds every consumer.
    pub push_registry: Arc<crate::jmap_push::PushMonitorRegistry>,
    /// Runtime gate for JMAP calendar *writes*. The deploy-time capability
    /// verification (`verify_calendar_capability_at_startup`) clears this when
    /// the backend provably discards `iCalendar` payloads, so create/update
    /// traffic falls back to CalDAV instead of silently losing event data.
    pub jmap_calendar_write_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Per-(owner, folder) async locks serializing the EWS email delta for one
    /// folder from its replay-cache lookup through its replay-cache write. Two
    /// concurrent `SyncFolderItems` requests carrying the SAME incoming cursor
    /// would otherwise both miss the replay cache, both run the keyword scan,
    /// and the second would overwrite the first's cached response — dropping a
    /// flag-only `<t:Update>` if the first response was lost.
    ///
    /// Acquire it through [`AppState::lock_ews_delta`], whose guard prunes the
    /// entry once no holder or waiter references its mutex, so the map is
    /// bounded by the number of deltas actually in flight rather than by every
    /// `(user, folder)` pair the gateway ever served.
    pub ews_delta_locks: Arc<dashmap::DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Lazily-loaded trusted CA certificates for EAS `ValidateCert`
    /// ([MS-ASCMD] §2.2.1.22). Loaded on the first `ValidateCert` request so
    /// startup — and the many tests that never exercise the command — do not pay
    /// to parse the OS trust store. Loaded from `GATEWAY_SMIME_CA_BUNDLE` when
    /// set, otherwise from the operating system store. Only a SUCCESSFUL load is
    /// cached; a failure is retried after a bounded backoff.
    smime_trust_anchors: Arc<parking_lot::Mutex<SmimeAnchorCache>>,
    /// Active EAS `Find` searches keyed by `owner + U+001F + SearchId`, used to
    /// validate pagination: a non-zero `<Range>` start is a continuation and is
    /// legal only for a `<SearchId>` the client already used ([MS-ASCMD]
    /// §2.2.3.160). Capacity- and TTL-bounded so it cannot grow without limit.
    pub find_searches: moka::sync::Cache<String, crate::eas::FindSnapshot>,
    /// Per-key high-water mark of the newest Find snapshot ticket ever PUBLISHED.
    /// It outlives an invalidated/evicted `find_searches` entry so a request that
    /// STARTED earlier can never publish after a later one whose entry is gone.
    /// The map is bounded by ACTIVE operations, not by an arbitrary capacity: an
    /// entry is removed only when the last in-flight Find for its key finishes
    /// (see `find_active_searches`), so capacity pressure can never evict the
    /// ordering record an older in-flight request still needs.
    pub find_publish_floor: dashmap::DashMap<String, u64>,
    /// Number of in-flight NEW Find searches per key. A key's publish floor is
    /// retained while this is non-zero, so an older-started request can never
    /// lose the high-water mark it must be compared against (moka capacity
    /// eviction previously could drop it). Removed when the count returns to 0,
    /// which bounds the maps by concurrent Find operations.
    pub find_active_searches: dashmap::DashMap<String, usize>,
}

/// Weight budget for `AppState::find_searches` (64 MiB of retained snapshots,
/// charged by each entry's `FindSnapshot::retained_bytes`).
const FIND_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

impl AppState {
    pub fn new(cfg: Config, storage: Arc<Storage>) -> Self {
        let max_attachment_bytes = cfg.max_attachment_bytes();
        let attachment_manager = Arc::new(AttachmentManager::new(
            storage.clone(),
            max_attachment_bytes,
        ));
        let room_manager = Arc::new(RoomManager::new(storage.clone()));

        // JMAP client is constructed before the AuthVerifier so the verifier can
        // share it: credential probes then reuse the client's session-auth cache
        // and connection pool instead of building a throwaway client per probe
        // (AUDIT.md §18).
        //
        // The verifier authenticates through JMAP whenever `jmap_base` is set,
        // regardless of `email_enabled` (an operator can disable the email
        // feature while still authenticating users against Stalwart). Build the
        // shared client whenever `jmap_base` is configured; expose it as the
        // email client only when email is enabled so `can_read_email()` and the
        // FolderSync email-folder gate keep their configured semantics.
        //
        // The client's credential-probe cache TTLs are derived from the
        // auth-cache knobs so it can never extend the documented
        // `GATEWAY_AUTH_CACHE_TTL_SECS` contract, and its capacity is bounded by
        // `GATEWAY_AUTH_CACHE_MAX_ENTRIES` (AUDIT.md §18).
        let auth_jmap_client = if cfg.jmap_base.is_empty() {
            None
        } else {
            let positive_ttl = Duration::from_secs(cfg.auth_cache_ttl_secs.max(30));
            let negative_ttl = Duration::from_secs(cfg.auth_cache_negative_ttl_secs);
            let max_entries = cfg.auth_cache_max_entries.max(1) as u64;
            match JmapClient::with_session_auth(
                &cfg.jmap_base,
                positive_ttl,
                negative_ttl,
                max_entries,
            ) {
                Ok(c) => Some(Arc::new(
                    c.with_concurrency_limit(cfg.jmap_max_concurrent_requests),
                )),
                Err(e) => {
                    tracing::warn!(
                        target: "models",
                        jmap_base = %cfg.jmap_base,
                        error = %e,
                        "Failed to create JMAP client; email sync and JMAP auth will be unavailable"
                    );
                    None
                }
            }
        };
        let jmap_client = if cfg.email_enabled {
            auth_jmap_client.clone()
        } else {
            None
        };

        let auth_verifier = Arc::new(AuthVerifier::new_from_topology(
            &cfg,
            auth_jmap_client.clone(),
        ));

        // The directory service (GAL / ResolveNames / OAB / NSPI) reads the
        // Stalwart directory over JMAP (`urn:stalwart:jmap` `x:Account/*` /
        // `x:MailingList/*`) using the administrator account credentials. It is
        // configured when a JMAP endpoint and admin credentials are both present;
        // the deprecated REST admin API is no longer used.
        // The administrator credentials authenticate the server-wide directory
        // and Sieve (OOF) JMAP calls via HTTP Basic. Warn (but do not hard-fail)
        // when that endpoint is cleartext `http://`: the gateway commonly sits on
        // an internal Docker network adjacent to Stalwart where TLS terminates at
        // the edge, but over a non-trusted network this would transmit the admin
        // password unencrypted (CWE-319). Requiring HTTPS unconditionally would
        // break that internal-container topology.
        if !cfg.jmap_base.is_empty()
            && !cfg.admin_username.is_empty()
            && !cfg.admin_password.is_empty()
            && cfg.jmap_base.trim_start().starts_with("http://")
        {
            tracing::warn!(
                target: "directory",
                "JMAP admin credentials may be sent over a cleartext (http://) endpoint; \
                 `jmap_base` should use HTTPS unless Stalwart is on a trusted internal network"
            );
        }

        let directory = if !cfg.jmap_base.is_empty()
            && !cfg.admin_username.is_empty()
            && !cfg.admin_password.is_empty()
        {
            Some(directory::create_directory(
                Some(&cfg.jmap_base),
                Some(&cfg.admin_username),
                Some(&cfg.admin_password),
            ))
        } else {
            None
        };

        // OOF runs on the user's own JMAP `VacationResponse` with that user's
        // credentials, so it needs only the JMAP endpoint — never the admin
        // account (AUDIT.md §3).
        let oof_manager = if !cfg.jmap_base.is_empty() {
            Some(oof::create_oof_manager(
                Some(&cfg.jmap_base),
                &cfg.mail_domain,
            ))
        } else {
            None
        };

        // Push notifications deliver EWS `SendNotification` SOAP to a client
        // callback URL over HTTP. Build a dedicated client (30s timeout, system
        // TLS, redirects disabled) and install it as the subscription manager's
        // push transport. Disabling redirects is part of the SSRF defence: a
        // redirect target is never followed, so destination validation done at
        // Subscribe time cannot be bypassed. If the client cannot be built, push
        // is left disabled (no notifier) so Subscribe returns a clean
        // "unavailable" response rather than a subtly-broken timeout-less client.
        let subscription_manager = Arc::new(
            match reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()
            {
                Ok(client) => {
                    let notifier: Arc<dyn PushNotifier> = Arc::new(EwsPushNotifier::new(client));
                    SubscriptionManager::new().with_push_notifier(notifier)
                }
                Err(e) => {
                    tracing::warn!(
                        target: "models",
                        error = %e,
                        "Failed to create push-notification HTTP client; push subscriptions will be disabled"
                    );
                    SubscriptionManager::new()
                }
            },
        );

        let smtp_client = if cfg.email_enabled && !cfg.smtp_host.is_empty() {
            // The TCP target stays the bridge host, but TLS verifies against
            // the public MX name so Stalwart's ACME certificate matches
            // (AUDIT.md §2). An explicit override wins over `mail_host`.
            let tls_name = if !cfg.smtp_tls_server_name.trim().is_empty() {
                cfg.smtp_tls_server_name.as_str()
            } else {
                cfg.mail_host.as_str()
            };
            // A bridge/container name cannot appear on a public certificate, so
            // verifying against it fails the handshake on every send. Name the
            // exact risk at startup rather than at the first attachment
            // (AUDIT.md §2).
            if !tls_name.contains('.') || tls_name == cfg.smtp_host {
                tracing::warn!(
                    target: "models",
                    smtp_host = %cfg.smtp_host,
                    tls_name = %tls_name,
                    "SMTP TLS verification name is not a dotted public hostname; set GATEWAY_SMTP_TLS_SERVER_NAME (or GATEWAY_MAIL_HOST) to the certificate's name or attachment/S-MIME sends will fail the TLS handshake"
                );
            }
            Some(Arc::new(SmtpClient::new(
                &cfg.smtp_host,
                cfg.smtp_port,
                Some(tls_name),
            )))
        } else {
            None
        };

        let carddav_client = if !cfg.carddav_base.is_empty() {
            match CarddavClient::new(&cfg) {
                Ok(c) => Some(Arc::new(c)),
                Err(e) => {
                    tracing::warn!(
                        target: "models",
                        carddav_base = %cfg.carddav_base,
                        error = %e,
                        "Failed to create CardDAV client; contacts sync will be unavailable"
                    );
                    None
                }
            }
        } else {
            None
        };

        // One CalDAV client for the whole process. Every calendar/task/notes
        // path used to construct its own, so each calendar Sync opened a fresh
        // TCP+TLS connection to Stalwart and dropped the pool afterwards. The
        // client is stateless apart from that pool (the base URL is fixed at
        // startup and credentials travel per request), so sharing it is safe.
        // It is built even when `caldav_base` is empty, because that is exactly
        // what the old per-request construction did: call sites that need to
        // distinguish "CalDAV not configured" still test `cfg.caldav_base`.
        let (caldav_client, caldav_client_error) = match CaldavClient::new(&cfg) {
            Ok(c) => (Some(Arc::new(c)), None),
            Err(e) => {
                tracing::warn!(
                    target: "models",
                    caldav_base = %cfg.caldav_base,
                    error = %e,
                    "Failed to create CalDAV client; calendar sync will be unavailable"
                );
                (None, Some(Arc::<str>::from(e.to_string())))
            }
        };

        if cfg.email_enabled {
            tracing::info!(
                target: "models",
                smtp_configured = smtp_client.is_some(),
                jmap_configured = jmap_client.is_some(),
                "Email subsystem initialized"
            );
        }

        tracing::info!(
            target: "models",
            directory_available = directory.as_ref().map(|d| d.is_available()).unwrap_or(false),
            "Directory service initialized"
        );

        let metrics = crate::metrics::app_metrics();

        // Initialize rate limiter if enabled
        let rate_limiter = if cfg.rate_limit_enabled {
            let rps = cfg.rate_limit_requests_per_minute as f64 / 60.0;
            let rps_u32 = rps.max(1.0).round() as u32;
            let burst = NonZeroU32::new(cfg.rate_limit_max_concurrent.max(1) as u32)
                .unwrap_or(NonZeroU32::MIN);
            let quota = Quota::per_second(NonZeroU32::new(rps_u32).unwrap_or(NonZeroU32::MIN))
                .allow_burst(burst);
            let limiter = Arc::new(RateLimiter::keyed(quota));
            // The keyed store keeps an entry per distinct client-IP key.
            // Sweep stale entries periodically so rotating source IPs (e.g.
            // from an attacker burning through addresses) cannot grow the
            // map without bound. `retain_recent` drops exactly those keys
            // whose GCRA state is indistinguishable from a fresh bucket, so
            // evicting them cannot alter limiter decisions for future
            // requests; `shrink_to_fit` then returns their capacity.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let limiter = limiter.clone();
                runtime.spawn(async move {
                    const SWEEP_INTERVAL: Duration = Duration::from_secs(15 * 60);
                    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
                    ticker.tick().await; // skip the immediate first tick
                    loop {
                        ticker.tick().await;
                        limiter.retain_recent();
                        limiter.shrink_to_fit();
                    }
                });
            }
            Some(limiter)
        } else {
            None
        };

        // One shared JMAP push-monitor registry for every surface that wants
        // live new-mail events (MAPI RopRegisterNotification, EAS Ping), so a
        // single EventSource stream per mailbox feeds all of them.
        let push_registry = Arc::new(crate::jmap_push::PushMonitorRegistry::new());

        // MAPI/HTTP (MS-OXCMAPIHTTP) surface. Constructed only when
        // `mapi_enabled`; the session/logon runtime is in `crate::mapi`.
        // We clone the Config and the shared AuthVerifier — the Config is a
        // cheap Clone (mostly small Strings), and AuthVerifier is `Arc`-shared.
        // The same `Arc<SubscriptionManager>` the EWS path uses is wired in
        // so MAPI property-write ROPs publish `ItemModified` events to the
        // shared feed, closing the EWS-only notification gap (audit §2e).
        let mapi = if cfg.mapi_enabled {
            let mut mapi_state = MapiState::with_subscription_manager(
                cfg.clone(),
                auth_verifier.clone(),
                subscription_manager.clone(),
            )
            .with_attachment_manager(attachment_manager.clone())
            .with_push_registry(push_registry.clone())
            .with_storage(storage.clone());
            // Share the process-wide JMAP client with the MAPI surface.
            // `Execute` carries every MAPI operation, and it used to build a
            // fresh `JmapClient` per RPC, discarding the connection pool, the
            // per-username session cache and the credential-probe cache each
            // time. The ungated client is used (not `jmap_client`) because MAPI
            // only needs JMAP when `jmap_base` is configured, regardless of the
            // `email_enabled` feature flag — the same condition the old
            // per-request construction applied.
            if let Some(client) = &auth_jmap_client {
                mapi_state = mapi_state.with_jmap(client.clone());
            }
            // Share the CalDAV client with the MAPI calendar contents table.
            if let Some(client) = &caldav_client {
                mapi_state = mapi_state.with_caldav(client.clone());
            }
            // Share the CardDAV client with the MAPI contacts contents table.
            if let Some(client) = &carddav_client {
                mapi_state = mapi_state.with_carddav(client.clone());
            }
            // Wire the operator-configured directory so the NSPI address-book
            // surface (`/mapi/nspi`) serves a real GAL rather than the
            // caller-only minimal stub (audit gap §2d). When no JMAP-backed
            // directory is configured `directory` is `None` and the NSPI
            // dispatcher itself falls back to the authenticated-self stub.
            if let Some(dir) = &directory {
                mapi_state = mapi_state.with_directory(dir.clone());
            }
            Some(Arc::new(mapi_state))
        } else {
            None
        };

        Self {
            cfg,
            storage,
            attachment_manager,
            room_manager,
            auth_verifier,
            directory,
            oab_cache: Arc::new(crate::oab::OabCache::new()),
            oof_manager,
            subscription_manager,
            smtp_client,
            jmap_client,
            carddav_client,
            caldav_client,
            caldav_client_error,
            metrics,
            rate_limiter,
            mapi,
            push_registry,
            jmap_calendar_write_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            ews_delta_locks: Arc::new(dashmap::DashMap::new()),
            smime_trust_anchors: Arc::new(parking_lot::Mutex::new(SmimeAnchorCache::default())),
            find_searches: moka::sync::Cache::builder()
                // Bound the cache by RETAINED BYTES, not entry count: each
                // snapshot holds up to 2048 ids or 256 pre-rendered GAL rows, so
                // a count cap alone (256 entries) would pin tens of MiB the
                // count cannot see. The weigher charges the key, the snapshot's
                // retained bytes and a per-entry overhead against a 64 MiB
                // budget.
                .max_capacity(FIND_CACHE_MAX_BYTES)
                .weigher(|key: &String, value: &crate::eas::FindSnapshot| -> u32 {
                    let bytes = key
                        .len()
                        .saturating_add(value.retained_bytes())
                        .saturating_add(128);
                    u32::try_from(bytes).unwrap_or(u32::MAX)
                })
                .time_to_live(Duration::from_secs(3600))
                .build(),
            find_publish_floor: dashmap::DashMap::new(),
            find_active_searches: dashmap::DashMap::new(),
        }
    }

    /// The trusted CA certificates used by EAS `ValidateCert`, loaded lazily and
    /// cached only after a SUCCESSFUL load. A configured-but-unreadable bundle is
    /// a typed error (the caller answers ValidateCert global `Status 17`), never
    /// a silent OS-store fallback; a failed load is retried only after
    /// `RETRY_BACKOFF` so a dead mount is not hammered on every request. An empty
    /// anchor set means no chain can be trusted (fail-closed).
    pub fn smime_trust_anchors(
        &self,
    ) -> anyhow::Result<Arc<Vec<rustls_pki_types::CertificateDer<'static>>>> {
        const RETRY_BACKOFF: Duration = Duration::from_secs(30);
        // A partial OS store load (some roots, some failed files) is reloaded
        // after this deadline so a recovered store can supply the missing root
        // without a restart. A complete load (bundle, or an error-free OS store)
        // is cached for the process lifetime.
        const PARTIAL_RETRY: Duration = Duration::from_secs(300);
        let now = std::time::Instant::now();
        let mut cache = self.smime_trust_anchors.lock();
        let loaded_fresh =
            cache.loaded.is_some() && !smime_partial_stale(cache.partial_since, now, PARTIAL_RETRY);
        if loaded_fresh && let Some(anchors) = &cache.loaded {
            return Ok(Arc::clone(anchors));
        }
        if smime_backoff_active(cache.last_failure, now, RETRY_BACKOFF) {
            anyhow::bail!("S/MIME trust anchors unavailable; retry after the backoff window");
        }
        match crate::eas_cert::load_trust_anchors(&self.cfg.smime_ca_bundle) {
            Ok(loaded) => {
                let anchors = Arc::new(loaded.anchors);
                cache.loaded = Some(Arc::clone(&anchors));
                cache.partial_since = loaded.partial.then_some(now);
                cache.last_failure = None;
                Ok(anchors)
            }
            Err(e) => {
                cache.last_failure = Some(now);
                Err(anyhow::anyhow!(
                    "failed to load the S/MIME trust anchors: {e}"
                ))
            }
        }
    }

    /// Whether event create/update traffic may use the JMAP calendar write
    /// path. False only after deploy-time verification proved the backend
    /// discards `iCalendar` payloads (see `GATEWAY_CALENDAR_CAPABILITY_CHECK`).
    pub fn jmap_calendar_writes_enabled(&self) -> bool {
        self.jmap_calendar_write_enabled
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Permanently disable JMAP calendar writes for this process lifetime.
    pub fn disable_jmap_calendar_writes(&self) {
        self.jmap_calendar_write_enabled
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn gateway_host(&self) -> &str {
        &self.cfg.gateway_host
    }

    pub fn caldav_base(&self) -> &str {
        &self.cfg.caldav_base
    }

    /// The process-wide CalDAV client, shared by every calendar/task/notes
    /// path so they reuse one connection pool and one TLS session cache.
    ///
    /// `Err` carries the reason it is unavailable (the startup construction
    /// failure), so call sites can log the cause instead of a generic message.
    /// Note the client exists even when `caldav_base` is empty — the previous
    /// per-request construction behaved the same way, and call sites that need
    /// to distinguish "not configured" test [`AppState::caldav_base`].
    pub fn caldav(&self) -> Result<&Arc<CaldavClient>, &str> {
        match (&self.caldav_client, &self.caldav_client_error) {
            (Some(client), _) => Ok(client),
            (None, Some(reason)) => Err(reason),
            (None, None) => Err("CalDAV client is not available"),
        }
    }

    /// Whether email functionality is available (enabled and configured)
    pub fn email_available(&self) -> bool {
        self.cfg.email_enabled && (self.smtp_client.is_some() || self.jmap_client.is_some())
    }

    /// Whether email sending is available (JMAP submission or SMTP)
    pub fn can_send_email(&self) -> bool {
        self.jmap_client.is_some() || self.smtp_client.is_some()
    }

    /// Whether email reading/syncing is available
    pub fn can_read_email(&self) -> bool {
        self.jmap_client.is_some()
    }

    /// Returns true if contacts can be synced. JMAP Contacts (RFC 9610) is the
    /// primary backend; CardDAV is the fallback, so either client being
    /// configured is sufficient. Tasks and Notes are gateway-local and
    /// therefore always available.
    pub fn can_read_contacts(&self) -> bool {
        self.jmap_client.is_some() || self.carddav_client.is_some()
    }

    /// Serialize the EWS email delta for one `(owner, folder)` from its
    /// replay-cache lookup through its replay-cache write.
    ///
    /// Two concurrent `SyncFolderItems` requests carrying the SAME incoming
    /// cursor would otherwise both miss the replay cache, both run the keyword
    /// scan, and the second would overwrite the first's cached response —
    /// dropping a flag-only `<t:Update>` if the first response was lost.
    ///
    /// The returned guard is created BEFORE the lock is awaited and removes the
    /// map entry when it is released with no other holder or waiter, so a
    /// high-cardinality folder churn cannot grow the map without bound while
    /// concurrent callers on the SAME live folder still share one mutex. A
    /// cancelled waiter drops its clone and therefore cannot pin an entry
    /// (ROADMAP item 14).
    pub async fn lock_ews_delta(&self, owner: &str, folder_id: &str) -> EwsDeltaLockGuard {
        let key = format!("{owner}:{folder_id}");
        let mutex = self.ews_delta_mutex(&key);
        let mut guard = EwsDeltaLockGuard {
            key,
            locks: self.ews_delta_locks.clone(),
            mutex: Some(mutex.clone()),
            guard: None,
        };
        guard.guard = Some(mutex.lock_owned().await);
        guard
    }

    /// The ONE mutex for `key`, created atomically if absent.
    ///
    /// `DashMap::entry` is a single shard-locked get-or-insert, so two callers
    /// that both find the key absent cannot each install their own mutex (a
    /// lookup-then-insert would let them, and the two deltas would then run
    /// concurrently on one folder). Split out of [`Self::lock_ews_delta`] so the
    /// atomicity can be asserted WITHOUT the async lock: a guard is pruned as
    /// soon as its last reference drops, so a test that acquired and released
    /// guards in turn could legitimately observe a fresh mutex for a later
    /// acquisition.
    fn ews_delta_mutex(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        match self.ews_delta_locks.entry(key.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(entry) => entry.get().clone(),
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                let mutex = Arc::new(tokio::sync::Mutex::new(()));
                entry.insert(mutex.clone());
                mutex
            }
        }
    }
}

/// RAII guard for [`AppState::lock_ews_delta`].
///
/// Holds one reference to the per-`(owner, folder)` mutex for its whole
/// lifetime — including while still WAITING — so the prune on release can never
/// remove an entry another waiter still needs, and cancellation of a waiter
/// drops that reference instead of leaking the entry.
pub struct EwsDeltaLockGuard {
    key: String,
    locks: Arc<dashmap::DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    mutex: Option<Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl EwsDeltaLockGuard {
    /// Identity of the mutex this guard holds.
    ///
    /// A raw address rather than an `Arc` clone on purpose: the prune below is
    /// reference-counted, so handing out a clone would let a caller pin the map
    /// entry for as long as it keeps the clone — and nothing would ever prune
    /// it again, because the prune only runs when a guard is dropped.
    pub fn mutex_ptr(&self) -> Option<usize> {
        self.mutex.as_ref().map(|m| Arc::as_ptr(m) as usize)
    }
}

impl Drop for EwsDeltaLockGuard {
    fn drop(&mut self) {
        // Drop the mutex guard and this guard's reference FIRST: the strong
        // count checked below must reflect only OTHER holders and waiters.
        self.guard.take();
        self.mutex.take();
        if let dashmap::mapref::entry::Entry::Occupied(entry) = self.locks.entry(self.key.clone())
            && Arc::strong_count(entry.get()) == 1
        {
            entry.remove();
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RequestContext {
    pub request_id: String,
    pub user_email: String,
    pub device_id: Option<String>,
    pub protocol_version: Option<String>,
}

impl RequestContext {
    pub fn new(request_id: String, user_email: String) -> Self {
        Self {
            request_id,
            user_email,
            device_id: None,
            protocol_version: None,
        }
    }

    pub fn with_device_id(mut self, device_id: impl Into<String>) -> Self {
        self.device_id = Some(device_id.into());
        self
    }

    pub fn with_protocol_version(mut self, version: impl Into<String>) -> Self {
        self.protocol_version = Some(version.into());
        self
    }
}

#[cfg(test)]
mod tests;
