# Performance Audit Findings — `exchange_gateway`

**Audited commit:** `main` @ `72be6c6`
**Audited tree:** Rust 1.100.1, edition 2024, ~5 MB of source (`eas.rs` 960 KB, `ews.rs` 900 KB, `jmap.rs` 590 KB, `storage.rs` 374 KB).
**Date:** 2026-12-06

## Summary

The repository ships an unusually thorough `Performance.md` (105 KB) that has already
driven a multi-round optimization effort — shared backend HTTP clients, JMAP
method-call batching, single-pass EAS request parsing, WBXML codec allocation
removal, SQLite index fixes, middleware path-allocation cleanup, and more, all
landed on `main` with measured before/after benchmarks.

This document records the findings of an **independent** audit performed on top
of that work. Every item Performance.md lists as "still open" (C12, C13,
P3-2/3/4/5/7, plus the `CarddavClient::new` and `AuthVerifier::new`
follow-ups) was verified against the current source and is **already fixed** in
`main`. What follows are the **new** opportunities the existing audit did not
surface, with exact `file:line` references against the audited commit.

Each finding carries a confidence label:
- **proven** — the cost follows from the code/API as written;
- **needs profiling** — the cost is real but its share of wall clock is not established;
- **structural** — a schema/ABI change with client-visible risk.

---

## A. Async runtime / blocking work on the tokio worker pool

| # | Location | Issue | Confidence |
|---|---|---|---|
| **A1** | `src/eas.rs:7117`, `src/email.rs:3154`, `:3385`, `:3362` → `src/smime.rs:216` | A single EAS `SendMail`/`SmartReply`/`SmartForward` runs `mail_parser::MessageParser` over the full decoded MIME body **up to 4 times** on the async worker thread (`mime_message_id` retry, `parse_mime_for_send`, save-in-sent message-id, S/MIME harvest). For a 40 MiB `MIMEData` (`MAX_BODY_SIZE`) this is ~160 MiB of parsing per request, with **none** of it on `spawn_blocking`. | proven |
| **A2** | `src/eas.rs:7049` | `base64::engine::general_purpose::STANDARD.decode(&value)` of ~53 MiB base64 text (the 40 MiB MIME) runs on the async worker, after first building a 53 MiB intermediate `String` via `split_whitespace().collect()`. No `spawn_blocking`. | proven |
| **A3** | `src/main.rs:1072` | `#[tokio::main]` uses the default runtime. No operator knob for `worker_threads` / `max_blocking_threads`. The codebase does heavy `spawn_blocking` (GAL/OAB/autodiscover/ews-resolve-names) — under a GAL burst the 512-default blocking cap is the only thing preventing thread explosion, and operators cannot tune it. | proven |
| **A4** | `src/main.rs:1249`, `:1274`, `src/ews.rs:8480`, `src/jmap_push.rs:216` | Periodic background tasks (`prune_change_journals`, MAPI idle-session sweeper, GetStreamingEvents driver, JMAP push reconnect) drop their `JoinHandle`. A panic in any of these kills the task silently and permanently — the pruner/sweeper have no external supervisor, so journal growth or MAPI session leak goes unnoticed. Wrap loop bodies in `catch_unwind` + restart. | proven |
| **A5** | `src/smtp.rs:116` (called from `send_email`/`send_raw_message` on every outbound) | `AsyncSmtpTransport::builder_dangerous(...).build()` is rebuilt **per send** — fresh TCP+TLS handshake to Stalwart on every `SendMail`/RSVP. lettre's `PoolConfig` is not enabled. The in-source comment ("transports are not Clone") acknowledges this; lettre's connection pool is the standard fix. | needs profiling |
| **A6** | `src/main.rs:1250` | `tokio::time::interval(Duration::from_secs(3600))` for the journal pruner does **not** consume the first immediate tick. The first `prune_change_journals()` query runs the instant the server boots, before any request has been served. The sibling session-sweeper at `:1278` correctly skips it — inconsistent. | proven |

### Suggested fixes

- **A1+A2:** collapse the 4 MIME parses to ≤1; replace `mime_message_id` with a
  cheap header-only byte scan (`\nMessage-Id:` case-insensitively up to the
  first blank line — no MIME parse); thread the parsed message / message-id
  through the call chain so parses #2/#3 collapse; wrap the single remaining
  full parse and the ~53 MiB base64 decode in `tokio::task::spawn_blocking`
  for large bodies.
- **A3:** build the runtime explicitly
  (`tokio::runtime::Builder::new_multi_thread().worker_threads(n).max_blocking_threads(m)`)
  driven from `Config`, or expose `TOKIO_WORKER_THREADS` via
  `#[tokio::main(worker_threads = ...)]`.
- **A4:** keep the `JoinHandle` and supervise (restart on
  `JoinError::is_panic`), or wrap each loop body in
  `std::panic::AssertUnwindSafe` + `catch_unwind` and log/restart.
- **A5:** enable lettre's `PoolConfig`
  (`.pool_config(PoolConfig::new().max_size(8))`) on `build_transport`, or hold
  a long-lived `AsyncSmtpTransport` per (username, password) in a small LRU.
- **A6:** add `interval.tick().await;` before the `loop`.

---

## B. SQLite / `storage.rs`

These are in addition to the items already covered in `Performance.md`
(P2-1 `idx_item_map_server`, C10 `CalendarIdentity` request-scoped cache, C11
`TZ_PARAMS_CACHE` Moka conversion, C2 EAS keyword-baseline `IN`-batching,
P2-2 `ORDER BY id` clause withdrawn, `commit_calendar_sync` transactional).

| # | Location | Issue | Confidence |
|---|---|---|---|
| **B1** | `src/storage.rs:734-747` | `SqliteConnectOptions` chain sets `journal_mode=Wal`, `synchronous=Full`, `busy_timeout=5s`, `foreign_keys=on`, but is **missing** `cache_size` (default 2 MiB/conn), `temp_store=MEMORY` (sorts spill to disk), and `mmap_size` (default 0 = no mmap). | proven |
| **B2** | `src/storage.rs:746` | `synchronous = Full` fsyncs on **every** `COMMIT`. For an EAS Sync burst of 8 collections each committing once, that's 8 sequential fsyncs. WAL + `synchronous = Normal` is crash-safe (process kill / OS panic never corrupts the DB) but trades power-loss safety; the EAS `SyncKey` invalidation mechanism already recovers lost transactions on the next sync. Operator decision; biggest write-latency lever available. | proven |
| **B3** | `src/storage.rs:721-749` | `SqlitePoolOptions::new().max_connections(10)` with **no** `min_connections`, **no** `acquire_timeout`, **no** `statement_cache_capacity`. With 8 concurrent sync transactions holding connections, only 2 readers fit. Default `acquire_timeout=30s` causes long stalls under burst. | needs profiling |
| **B4** | `src/storage.rs:3066-3086` (`set_email_keyword_baseline`); `:1395-1420` (`commit_ews_calendar_sync`); `:1531-1641` (`commit_calendar_sync`); `:3618-3671` (`set_ews_sync_state_with_seeds`) | Per-row INSERT/DELETE loops inside one transaction. `set_email_keyword_baseline` does `DELETE … WHERE owner=? AND collection_id=?` then a per-row INSERT loop — for a mailbox with thousands of messages, thousands of separate prepare-bind-step cycles. A single `QueryBuilder::push_values` multi-row INSERT cuts this to one statement. | proven |
| **B5** | `sqlite_schema.sql:375, 377, 392` | **3 indexes on the hottest write tables are unused.** `idx_item_map_resource(owner, resource_href)` is only queried by a `LIKE ?2 \|\| '%'` predicate (`storage.rs:1766`) which SQLite cannot seek (bind-concatenated prefix). `idx_item_map_instance(owner, instance_id)` has zero equality queries. `idx_change_journal_server(owner, server_id)` — `change_journal` is written on every item upsert/delete (8+ call sites) but `server_id` never appears in a WHERE clause. Every insert pays index maintenance for zero read benefit. | proven |
| **B6** | `sqlite_schema.sql` (~20 redundant indexes) | Many indexes duplicate UNIQUE/PK constraints (e.g. `idx_folder_map_owner` duplicates `UNIQUE(owner, server_id)` prefix; `idx_task_map_owner`, `idx_note_map_owner`, `idx_contact_map_owner`, `idx_attachment_id` duplicating `id TEXT PRIMARY KEY`, etc.). SQLite always prefers the UNIQUE/PK index for the same seek, so these are pure write amplification. Highest-value targets: `idx_ews_sync_lookup`, `idx_provision_lookup`, `idx_folder_map_owner`, `idx_task_map_owner`, `idx_note_map_owner`, `idx_contact_map_owner`, `idx_attachment_id`, `idx_room_email`, `idx_room_list_email`, `idx_delegate_delegator_email`. | proven |
| **B7** | `src/storage.rs:1626` (`DELETE FROM jmap_id_alias WHERE owner=?1 AND server_id=?2`) | `jmap_id_alias` only has `UNIQUE(owner, resource_href)`; deleting by `server_id` scans all of the owner's aliases. Runs once per deleted event inside `commit_calendar_sync`. Suggest `CREATE INDEX idx_jmap_id_alias_server ON jmap_id_alias(owner, server_id)`. | needs profiling |
| **B8** | `src/storage.rs:3403, 5668, 5713` | Three delta queries filter `WHERE owner=? AND id>? AND resource_href=?` but only `(owner, id)` is indexed (`idx_change_journal_owner`). The `resource_href=?` predicate is applied post-seek, throwing away rows. `CREATE INDEX idx_change_journal_href ON change_journal(owner, resource_href, id)` serves all three as seeks. | needs profiling |
| **B9** | `sqlite_schema.sql:234, 257, 59` | `email_keyword_baseline`, `email_delivered_membership`, `calendar_delivery_map` are pure KV tables with a composite natural key plus a redundant `INTEGER PRIMARY KEY AUTOINCREMENT id` that no query references. `WITHOUT ROWID` would make the UNIQUE constraint the clustered PK, eliminating the rowid b-tree. Halves index maintenance on the hot sync path. (Migration required.) | structural |
| **B10** | `src/storage.rs:2175-2186` | `prune_change_journals` opens a separate transaction (separate fsync under `synchronous=Full`) per owner. For T tenants that's T fsyncs in the periodic sweep. Batch all owners into one transaction. | needs profiling |

### Suggested fixes

- **B1:** add `.pragma("cache_size","-65536").pragma("temp_store","MEMORY").pragma("mmap_size","268435456")`
  to the `SqliteConnectOptions` chain (sqlx 0.8 exposes `.pragma(name, value)`).
- **B5 / B6:** `DROP INDEX` the unused and redundant indexes. Cannot change any
  query plan (SQLite always prefers the UNIQUE/PK index for the same seek).
- **B4:** replace per-row INSERT/DELETE loops with `QueryBuilder::push_values`
  multi-row statements.
- **B7 / B8:** `CREATE INDEX` the two missing composite indexes.
- **B9:** for new deployments: `CREATE TABLE … (…, PRIMARY KEY(...)) WITHOUT ROWID;`.
  Existing DBs require a migration (`CREATE TABLE _new … WITHOUT ROWID; INSERT;
  DROP; RENAME;`).

---

## C. HTTP client pooling / network

| # | Location | Issue | Confidence |
|---|---|---|---|
| **C1** | `src/oof.rs:505-512`, `src/directory.rs:226-228` | `JmapOofManager::create` and `JmapDirectory::create` each call `JmapClient::new(jmap_base)` — building a **third and fourth independent `reqwest::Client`** (separate pool, TLS cache, session cache) to the same Stalwart JMAP host as `AppState`'s shared `auth_jmap_client`. `JmapClient` derives `Clone` (cheap — shares the inner `Arc`s); pass the shared `Arc<JmapClient>` in and clone it. | proven |
| **C2** | `src/auth.rs:750-767` | `AuthVerifier::check_caldav` builds a **fresh `CaldavClient` per CalDAV-fallback auth probe** via `CaldavClient::new_from_base`. Performance.md's P0-2 fixed the calendar-path shared client; this auth-probe path is a separate, still-unfixed per-call construction. Inject the shared `Arc<CaldavClient>` into `AuthVerifier`. | proven |
| **C3** | `src/jmap_push.rs:282-288` | The SSE push monitor builds a fresh `reqwest::Client::builder().connect_timeout(10s).build()` on **every reconnect** (the reconnect loop is at `:242-264`). Same Stalwart host as the main JMAP client. No `tcp_keepalive`, no `pool_idle_timeout`. Build once in `PushMonitorRegistry`. | proven |
| **C4** | `src/jmap.rs:1901`, `src/caldav.rs:117/125`, `src/carddav.rs:35/47`, `src/oidc.rs:149`, `src/models.rs:210` | Every production `reqwest::Client::builder()` sets only `.timeout(...)`. Missing on all of them: `connect_timeout` (default unlimited — a hung TCP connect eats the whole 30 s budget), `tcp_keepalive` (default off — pooled idle conns go half-open silently after a Stalwart restart), `pool_idle_timeout` (default 90 s — too short for low-traffic gateway), `https_only(true)` (at least on the OIDC JWKS client and the EWS push notifier — both always-HTTPS / SSRF-relevant), `http2_keep_alive_interval`. Centralize a `build_http_client(timeout)` helper. | proven |
| **C5** | `src/jmap.rs:2022-2054` (`download_blob`) | The uncapped `download_blob` reads the entire backend response via `resp.bytes().await` with **no** `Content-Length` check and **no** streaming cap. The doc-comment even says "buffers the whole response via `resp.bytes()`". Capped siblings `download_blob_capped` (`:2070`) and `download_blob_range` (`:2152`) exist but are not used by: EWS `GetItem` body/attachment fetch (`ews.rs:9959`), MAPI attachment fetch (`mapi/handler.rs:8457`), contact photo/body fetch (`contacts.rs:1435`), iMIP meeting RSVP body (`meeting/rsvp.rs:241`). A malicious/misbehaving Stalwart returning 200 OK with a 100 MB body is fully buffered per request. | proven |
| **C6** | `src/caldav.rs:602, 729, 993, 248`; `src/carddav.rs:230, 379, 488, 592` | CalDAV/CardDAV **success-path** `resp.text().await` reads are unbounded. The calendar-query REPORT at `caldav.rs:602` can return a multi-MB multistatus for a calendar with thousands of events; it's fully buffered into a `String`. Error-path reads (`caldav.rs:299` etc.) were dismissed in Performance.md as "bounded" but actually `body_preview` truncation at 300 bytes happens **after** the full `resp.text().await.unwrap_or_default()` read — only the *logged* string is trimmed, not the buffered bytes. | proven |
| **C7** | `src/jmap.rs:1958-1966` | `basic_auth_header` re-encodes Base64 on every call, and `api_call_impl` calls both `get_session` (which builds the header) **and** builds its own header — so every JMAP method call Base64-encodes the credential **twice**. ~50 call sites funnel through this. Cache the encoded header keyed on `(username, sha256(password))` (the `session_auth` cache already uses that key namespace). | proven |
| **C8** | `src/jmap.rs:433-436`, `:2608-2611` | `JmapRequest.using: Vec<String>` is rebuilt per POST via `using.iter().map(|s| s.to_string()).collect()`. Capability URIs are all `const`s already (`JMAP_CAL_CAPABILITY` at `:921` etc.). Change to `&'static [&'static str]` (or `Cow<'static, [&'static str]>`) and serialize directly. Removes one `Vec` + N `String`s per JMAP round-trip. | proven |
| **C9** | `src/eas.rs:2490-3002` (`handle_ping`) | EAS `Ping` long-poll implements an internal wait loop and writes **zero bytes** to the HTTP response until it returns. `effective_ping_heartbeat` allows up to 59 minutes (`MAX_HEARTBEAT_SECS = 3540`). Behind Cloudflare Tunnel (the documented deployment), an idle Ping hits a 524 after ~100 s. Contrast with `mapi_notification_wait_chunked` (`main.rs:908-949`) which was specifically rewritten to stream `PROCESSING`/`PENDING`/`DONE` chunks to survive the same edge timeout. Clamp `effective_ping_heartbeat` to ~90 s when behind Cloudflare (detect via `cf-` request headers or `GATEWAY_BEHIND_CLOUDFLARE`), or document the bypass. | proven |
| **C10** | `src/main.rs:1432-1486` (`build_router`) | Tower applies layers in reverse insertion order, so `CompressionLayer` (last `.layer()` at `:1462`) is **outermost**, sitting outside `check_rate_limit` (`:1440`). `CompressionLayer::new()` enables request decompression by default. A burst of `Content-Encoding: gzip` requests is therefore **decompressed before the rate limiter rejects them** — CPU spent on requests that would be 429'd. Reorder so `check_rate_limit` is outermost-of-the-functional-middleware. | proven |

### Suggested fixes

- **C1 / C2 / C3:** thread the shared `Arc<JmapClient>` / `Arc<CaldavClient>`
  into `create_oof_manager`, `create_directory`, `AuthVerifier::check_caldav`,
  and `PushMonitorRegistry`. Mirrors the landed P0-1 / P0-2 pattern.
- **C4:** centralize `build_http_client(timeout: Duration) -> reqwest::Client`
  that sets `connect_timeout`, `pool_idle_timeout`, `tcp_keepalive`,
  `user_agent`, and (for HTTPS-only paths) `https_only(true)`. SSE variant
  omits the overall `timeout`.
- **C5:** route the four `download_blob` callers through
  `download_blob_capped` (or `download_blob_range`) with the gateway's
  `max_attachment_bytes` as the cap; deprecate the uncapped form.
- **C6:** check `Content-Length` against a configured cap and stream via
  `bytes_stream()` with an accumulator cap on the REPORT success paths,
  mirroring `download_blob_capped`.
- **C7:** cache the encoded `Authorization: Basic …` header on `JmapClient`
  keyed on `(username, sha256(password))`.
- **C9:** clamp `effective_ping_heartbeat` to ≤ 90 s when behind Cloudflare,
  or document that EAS Ping must bypass the tunnel.

---

## D. Allocations / hot paths

These are in addition to the items already covered in `Performance.md`
(P1-8 `write!` sweep, C7/C8 WBXML codec allocations, P1-7 `body.to_vec` removal,
C5 `RequestFields` single-pass parsing, C6 `extract_all_tag_blocks` memchr,
C10 `CalendarIdentity`, C11 `TZ_PARAMS_CACHE`, C12 `jscard` sort, C13 S/MIME
harvest gate, P2-5 middleware path allocations, P3-2 `normalize_email`,
P3-3 `MAIL_PROPERTIES` const, P3-4 `Arc<JmapSession>`, P0-1/P0-2 shared clients).

| # | Location | Issue | Confidence |
|---|---|---|---|
| **D1** | `src/jmap.rs:1314-1348` + `:1425` | `JmapCalendarEvent`'s custom `Deserialize` does a deep `raw.clone()` of the full JSON Value tree (`:1320`), and `parse_calendar_event_list` clones the Value again before `from_value` (`:1425`). For an N-event calendar that's **2N full-tree clones**. Replace `raw: Option<Value>` with `Box<serde_json::Value::RawValue>` (a borrowed view over the original response bytes, near-zero allocation). | proven |
| **D2** | `src/jmap.rs:3600-3611` | The JMAP `/changes` response parsing deep-clones each array to `from_value(v.clone())` for `Vec<String>` (`created`, `updated`, `destroyed`). Walk the array directly with `v.as_array().iter().filter_map(|x| x.as_str().map(String::from))`. | proven |
| **D3** | `src/jmap.rs:2702, 3359, 3432`, `src/ews.rs:5596` | `json!(Self::MAIL_PROPERTIES)` rebuilds a `Value::Array` of N owned `String`s from the `&[&str]` const on every call (the const itself was the P3-3 fix, but the call sites still reify it into a fresh `Value`). Cache as `LazyLock<Value>` once, or change the API to take `impl Serialize`. | needs profiling |
| **D4** | `src/jmap.rs:2599-2606` | `JmapMethodCall.name` and `.id` are `String`, built from overwhelmingly-`&'static str` inputs via `.to_string()` per method call. Make `Cow<'static, str>`. | needs profiling |
| **D5** | ~13 sites: `src/jmap.rs:2844, 3404, 3602, 3606, 3610, 3749, 3895, 3899, 3903, 5737, 5811, 6757, 6900, 7910` | `serde_json::from_value(v.clone())` — the clone is forced by `from_value` taking owned `Value`. The structural fix is to deserialize from the **original response bytes** (`from_slice`/`from_str` on the sub-slice) rather than walking a `Value` tree built once and re-cloned per item. | needs profiling |
| **D6** | `src/eas.rs:725`, `src/tasks.rs:411`, `src/email.rs:2365-2375` | `String::from_utf8_lossy(bytes).into_owned()` forces an allocation even when the input is valid UTF-8 (the `Cow::Borrowed` case). `eas.rs:725` is in `extract_all_tag_blocks` (the OofMessage/Request/SendResponse hot path). `tasks.rs:411` is on always-ASCII XML tag names. `email.rs:2365` builds `format!("<{}>", String::from_utf8_lossy(tag))` per call. Use `std::str::from_utf8(bytes).map(|s| s.to_string()).unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())`. | proven |
| **D7** | `src/calendar.rs:1602, 1628, 1803`; `src/meeting/attendee.rs:36, 98`; `src/meeting/scheduling.rs:93, 123`; `src/tasks.rs:1800, 1828`; `src/vcard.rs:438`; `src/ews.rs:11204`; `src/email.rs:2057` | 10 sites do `x.to_uppercase().as_str()` / `x.to_lowercase()` then `match` on the result, allocating Unicode case-mapping tables for input that is ASCII by the governing RFC (RFC 5545 PARTSTAT/ROLE, RFC 6350 vCard TYPE, MS-OXWOOF `ExternalAudience`, JMAP mailbox role). Replace the match idiom with `eq_ignore_ascii_case` chains (zero allocation) or use `to_ascii_uppercase`/`to_ascii_lowercase` (smaller table). | proven |
| **D8** | `src/eas.rs:6025`, `src/email.rs:3349`, `src/storage.rs:4969/4990`, `src/smime.rs:159/190/261/343`, `src/directory.rs:436/441/462/585` | 9 sites call raw `.to_lowercase()` on email addresses, **bypassing** `normalize_email`'s ASCII fast-path (`util.rs:149-154`, which borrows when there's no uppercase byte). Email local-part/domain are ASCII; IDN is punycode at this layer. Use `to_ascii_lowercase` (or call `normalize_email` once and use the `Cow`). | proven |
| **D9** | `src/directory.rs:393-398` | `query.to_lowercase()` is recomputed **twice per contact** inside the search loop (`contact.display_name.to_lowercase().contains(&query.to_lowercase())` AND `contact.email.to_lowercase().contains(&query.to_lowercase())`). For N contacts that's `2*(N-1)` redundant `String` allocations. Hoist `let query_lower = query.to_ascii_lowercase();` before the loop. | proven |
| **D10** | `src/mapi/nspi.rs:811` | `out.sort_by_key(|a| a.email.to_ascii_lowercase())` allocates one `String` per element — the **same anti-pattern** Performance.md's C12 flagged for `jscard.rs`, just in a different file. Use `out.sort_by(|a, b| a.email.cmp(&b.email))` after lowercasing in place, or lowercase the field once when building the row. | proven |

### Suggested fixes

- **D1:** store `Box<serde_json::Value::RawValue>` instead of `Option<Value>`
  in `JmapCalendarEvent`; derive `Deserialize` for the typed fields; populate
  `raw` from the source bytes. Removes both clones.
- **D2:** inline-array walk for the three `/changes` `Vec<String>` fields.
- **D6:** replace `from_utf8_lossy(…).into_owned()` with `str::from_utf8` on
  the valid-UTF-8 hot paths.
- **D7 / D8:** mechanical sweep — swap the 10 `to_uppercase`/`to_lowercase`
  match idioms to `eq_ignore_ascii_case` / `to_ascii_*`, and route the 9 raw
  email `.to_lowercase()` sites through `to_ascii_lowercase` or
  `normalize_email`.
- **D9:** hoist `query.to_ascii_lowercase()` out of the `directory.rs` search
  loop.
- **D10:** fix `mapi/nspi.rs:811` `sort_by_key` to mirror the C12 fix in
  `jscard.rs`.

---

## E. Build / Docker / CI

| # | Location | Issue | Confidence |
|---|---|---|---|
| **E1** | `Dockerfile:5` vs `Cargo.toml:6` | **Build-breaking mismatch**: Dockerfile pins `FROM rust:1.99.1-bookworm` but `Cargo.toml` requires `rust-version = "1.100.1"`. `cargo build --release --locked` will fail with "rustc 1.99.1 is not supported by this package". Pin Dockerfile to `rust:1.100.1-bookworm` or use floating `rust:1-bookworm`. | **proven — high** |
| **E2** | `Dockerfile:36` | No BuildKit cache mounts (`--mount=type=cache,target=/usr/local/cargo/registry` and `target=/app/target`). Every rebuild re-downloads/recompiles 505 crates when the layer cache invalidates. | proven |
| **E3** | `Dockerfile:14-20` | No `cargo chef`. The current `cargo fetch` layer only **downloads** deps, doesn't pre-compile them. Any source-only change recompiles all 505 dependency crates. `cargo chef` plucks deps, creates a dummy `lib.rs`, and pre-compiles into a reusable layer. | proven |
| **E4** | `Dockerfile:49, 88-89` | `curl` is `apt-get install`'d into the runtime image solely for `HEALTHCHECK CMD curl -f http://localhost:8134/health/ready`. Adds ~8–12 MB. Add a tiny `[[bin]] name = "health-check"` that uses the existing `reqwest` dep, or use shell `/dev/tcp`. | proven |
| **E5** | `Cargo.toml:10` | `reqwest` feature `"blocking"` is enabled but `grep -rn "reqwest::blocking"` returns **0 matches** across the whole tree. Drop it — removes the sync HTTP client module and its thread pool from the binary. (Also flagged by the async audit.) | proven |
| **E6** | `Cargo.toml:14` | `quick-xml` features `"async-tokio"` and `"encoding"` are enabled but unused. All XML parsing uses synchronous `quick_xml::Reader::from_str` (19 files, 95 occurrences); all XML declarations use `encoding="utf-8"`. Drop both features. | proven |
| **E7** | `Cargo.toml:34` | `tower-http` features `"decompression-full"`, `"cors"`, `"metrics"` are enabled but unused (verified by grep). Drop them; keep `"compression-full"`, `"set-header"`, `"sensitive-headers"`, `"trace"`, `"limit"`, `"timeout"`, `"request-id"`. | proven |
| **E8** | `Cargo.toml:39` | `tokio-util` features `"codec"`, `"io"`, `"compat"` are enabled but unused. Only `tokio_util::sync::CancellationToken` is used. Change to `features = ["rt"]`. | proven |
| **E9** | `Cargo.toml:98-103` `[profile.dev]` | Missing `split-debuginfo = "packed"` (faster incremental linking on Linux) and explicit `incremental = true` (default but documenting intent guards against profile inheritance surprises). | medium |
| **E10** | `.github/workflows/ci.yml` | No `cargo audit` step. With 505 crates in the lock file, vulnerabilities in transitive dependencies go undetected. Add `cargo install cargo-audit --locked && cargo audit` (or `rustsec/audit-check` action). | proven |
| **E11** | `.github/workflows/ci.yml:76-80` | Bench CI runs `cargo bench -- --save-baseline baseline` which **writes** a baseline but never **compares** against a previous one. Each run overwrites. No regression detection. Split into `--save-baseline main` on `main` + `--baseline main` on PRs with a threshold check. | proven |
| **E12** | `docker-compose.yml` | Security hardening is excellent (`read_only`, `cap_drop: ALL`, `no-new-privileges`, `tmpfs`), but **no `mem_limit`, `cpus`, or `ulimits`**. The gateway buffers 25 MiB attachments and parses untrusted WBXML/XML; a single busy or malicious client can OOM the host. Add `mem_limit: 512m`, `cpus: 2.0`, `ulimits.nofile: 1024`. | proven |
| **E13** | `.github/workflows/docker-image.yml:93` | Published Docker image is **ARM64-only** (`platforms: linux/arm64`). No `linux/amd64`. Users on Intel/AMD hosts (most cloud VMs, most developers) cannot pull the image. Add `linux/amd64,linux/arm64` (requires QEMU setup or an x86_64 runner leg). | proven |
| **E14** | `.circleci/config.yml` | CircleCI is configured but is a no-op placeholder (single `say-hello` job running `echo Hello, World!`). Either delete `.circleci/` entirely or add real jobs. | proven |
| **E15** | `.github/workflows/image` vs `.github/workflows/docker-image.yml` | Two workflows publish the Docker image on release. `image` (no extension) is the older QEMU-emulated version with stale action versions; `docker-image.yml` is newer with native ARM runners. Delete the stale `image` workflow. | proven |
| **E16** | `benches/hot_paths.rs` | Significant hot paths NOT benchmarked: WBXML decode of large bodies (only 64 tiny collections tested), EWS SOAP parsing of large SyncFolderItems responses, JMAP method-call round-trips, contact photo fetch concurrency (the C4 fix), SQLite transaction commit throughput, ICS→JSCalendar parsing (only the reverse direction is benchmarked). Without these, future regressions on those paths are invisible. | proven |
| **E17** | `Cargo.toml:92` `[profile.release]` | `panic = "abort"` was previously deferred pending a `catch_unwind`/`spawn_blocking` check. The check is now done: `tests/property_protocol.rs` uses `catch_unwind` (4 sites) and production `spawn_blocking` JoinError recovery exists (`main.rs:420-436`, `mapi/nspi.rs:714-765`). **`panic = "abort"` is confirmed NOT safe — do not enable it.** The default `panic = "unwind"` is correct. | proven |

### Suggested fixes

- **E1:** pin Dockerfile to `rust:1.100.1-bookworm` (or floating `rust:1-bookworm`).
- **E2 / E3:** add BuildKit cache mounts and adopt `cargo chef` for dep
  pre-compilation.
- **E4:** add a tiny `health-check` binary using `reqwest`, drop `curl` from
  the runtime image.
- **E5 / E6 / E7 / E8:** drop the 4 unused Cargo features.
- **E10 / E11:** add `cargo audit` to CI; split bench baseline save/compare
  for regression detection.
- **E12 / E13:** add `mem_limit`/`cpus`/`ulimits` to `docker-compose.yml`;
  add `linux/amd64` to the Docker platforms matrix.
- **E14 / E15:** delete `.circleci/` and the stale `image` workflow.
- **E16:** add benchmarks for the 6 missing hot paths.

---

## Recommended priority order

**Quick wins (low risk, high payoff, mechanical):**
1. **E1** — Fix Dockerfile Rust version mismatch (build-breaking).
2. **B5** — DROP the 3 unused indexes on `item_map`/`change_journal` (pure
   write-amplification win on the hottest tables).
3. **B6** — DROP the ~20 redundant indexes duplicating UNIQUE/PK constraints.
4. **E5 / E6 / E7 / E8** — Drop 4 unused Cargo features (binary bloat +
   compile-time).
5. **C1 / C2 / C3** — Inject shared `Arc<JmapClient>`/`Arc<CaldavClient>` into
   OOF, Directory, AuthVerifier CalDAV fallback, and JMAP push SSE (mirrors the
   landed P0-1/P0-2 pattern).
6. **D9 / D10** — Hoist `query.to_lowercase()` out of the directory search
   loop; fix `mapi/nspi.rs:811` `sort_by_key`.
7. **B1** — Add the 3 missing SQLite PRAGMAs (`cache_size`, `temp_store`,
   `mmap_size`).

**Medium effort, high payoff:**
8. **A1 / A2** — Collapse the 4× MIME parse of `SendMail` to ≤1, and move the
   single remaining parse + the ~53 MiB base64 decode onto `spawn_blocking`.
   Highest single-request latency win on the send path.
9. **C5 / C6** — Route `download_blob` callers and CalDAV/CardDAV REPORT
   success paths through the capped/streaming variants. Closes the
   unbounded-buffering memory hole.
10. **D1 / D2** — Replace `JmapCalendarEvent::raw: Option<Value>` with
    `Box<RawValue>`; inline-walk the `/changes` arrays. Removes 2N deep
    Value-tree clones per calendar sync.
11. **C4** — Centralize `build_http_client()` with `connect_timeout` /
    `tcp_keepalive` / `pool_idle_timeout` / `https_only` (one fix touches 8
    sites).
12. **A4** — Supervise the journal-pruner and session-sweeper
    (restart-on-panic); they currently fail silently forever.
13. **C9** — Clamp EAS Ping heartbeat behind Cloudflare or document the bypass
    (current behavior breaks EAS push notifications after ~100 s of idle).

**Larger refactors (architectural, defer until measured):**
14. **B4** — Batch the per-row INSERT/DELETE loops in
    `set_email_keyword_baseline`, `commit_calendar_sync`,
    `set_ews_sync_state_with_seeds`.
15. **D5** — Change JMAP response parsing to deserialize from original
    response bytes rather than `from_value(v.clone())` (~13 sites).
16. **B9** — `WITHOUT ROWID` migration for the 3 pure-KV tables.
17. **A3** — Make `worker_threads` / `max_blocking_threads`
    operator-configurable.

---

## A note on the existing `Performance.md`

It is unusually rigorous — every recommendation is ranked, every fix has
measured before/after benchmark numbers, and every protocol-visible invariant
was re-checked against the Microsoft protocol documents in
`exchange_protocols/`. If you maintain this repo, the highest-leverage process
change you can make is **closing the loop on E10 / E11**: add `cargo audit`
and a criterion regression-compare step to CI, then add the missing benchmarks
in E16. The codebase already has the discipline to act on what measurement
shows — it just doesn't currently measure enough of the hot paths.
