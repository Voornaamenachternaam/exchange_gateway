## Table A — Test *types* / infrastructure to add

| # | Test type | What it adds | Grounding | Priority |
|---:|---|---|---|---|
| A1 | **Real-client acceptance harness** (scripted Classic Outlook 2408 + Outlook Android 5.2645.1 runs) | Executes the mandatory `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` matrix; today it is "NOT RUN". | ROADMAP §5 item 1, §8 | **P0** |
| A2 | **Live Stalwart v1.1.0 qualification suite** (pin image by digest) | Live CRUD, recurrence exceptions, attachments, identities, submission, ETag/state, &gt;500 objects, permissions, restart + fault recovery. Current live tests skip without creds. | ROADMAP item 16 | **P0** |
| A3 | **Code-coverage gate** (`cargo-llvm-cov`) in CI, new-code % reported | The Definition-of-Done requires coverage evidence but no tool is wired. | AGENTS.md DoD #8 | **P1** |
| A4 | **Mutation testing** (`cargo-mutants`) on guard/cancel/teardown files | Proves tests can fail; AGENTS.md explicitly suggests it. | AGENTS.md "Tests must be able to fail" | **P1** |
| A5 | **Performance / RSS / load gate** | Comparative benchmarks with retained tables; latency/throughput/RSS budgets; concurrent Ping/Sync/MAPI load. No current gate exists. | ROADMAP item 22 | **P1** |
| A6 | **Deployment connectivity test** (Docker/compose through the exact cloudflared host + port) | Asserts the loopback/LAN binding matches routes; no wildcard host exposure. | ROADMAP item 15 | **P1** |
| A7 | **Extend per-command fuzz/junk sweep** to MAPI (`RopSubmitMessage`/`RopTransportSend`), Autodiscover, ECP, OAB, NSPI | Fuzzing covers WBXML/iCal/ROP-decode/TNEF only; junk sweeps exist for EAS/EWS/JMAP only. | ROADMAP §"Remaining gaps" P2, "never crash" | **P2** |
| A8 | **`cargo test --locked` reproducibility + `--no-fail-fast` in CI** | Guarantees the gate runs the same dependency set the roadmap reports. | ROADMAP §2 | **P2** |

## Table B — Specific test cases to add

| # | Area / target | Test case(s) | Invariant it pins | Priority |
|---:|---|---|---|---|
| B1 | Sync scalability — `src/models.rs` (`ews_delta_locks`), `src/jmap.rs` (`session_cache`, `identity_cache`) | High-cardinality user/folder churn; assert entry counts drop after expiry; concurrent lock-identity + cancellation never creates a second mutex | Per-user state reclaimed, no unbounded growth | **P1** |
| B2 | Request/backend resource bounds — `src/jmap.rs`, `src/caldav.rs`, `src/carddav.rs`, MAPI/FXICS | Oversized declared + chunked responses; infinite stream; truncated JSON/XML; memory ceiling under concurrent large mailbox + attachments; mid-stream abort | Bounded read before parse/decode | **P1** |
| B3 | Settings correctness — `src/ews.rs` (`WorkHours`), master category list | Non-UTC/DST working hours; cross-client persistence; categories beyond first 200; backend-error-vs-empty distinction | No fabricated authoritative defaults | **P1** |
| B4 | Readiness/degraded surfaces — `src/main.rs` `/health/ready`, `GATEWAY_ADMIN_*` | Readiness fails/blocks when GAL/calendar capabilities absent; only intended directory permissions granted | Fail-closed readiness | **P1** |
| B5 | Metrics exposure — `src/main.rs` `/metrics` | Public-route test asserting metrics not reachable on the wildcard route while liveness/readiness + protocol auth still work | No unauthenticated ops surface | **P2** |
| B6 | Fail-closed discipline (all backend reads) | For each read path: a backend error becomes a typed error/retry, never `Ok(empty)`/partial success | Data-loss prevention | **P1** |
| B7 | Idempotency &amp; atomicity (multi-step writes) | Replay of each mutation (Sync, compose, folder delete, RSVP, FXICS) → no duplicate, no half-applied state | Retry safety | **P1** |
| B8 | Boundary + exact-limit tests | Every `MAX_*`/cap at limit and one past; `limit+1` request where `len == limit` signals truncation | Resource/edge correctness | **P1** |
| B9 | Concurrency ordering &amp; cancellation (any new cache/registry/task) | Deterministic interleaving (barrier/test hook or Loom, not stress loop); earlier-started read cannot overwrite later; every await cancellable; early-exit removes registry entry (`live_task_count` asserted) | Shared-state correctness | **P1** |
| B10 | Multi-request snapshot consistency | OAB manifest→data, Autodiscover→EWS, list→get, Find continuation serve the same immutable snapshot or are idempotent | No torn client flows | **P1** |
| B11 | Wire-format conformance (binary formats) | Spec-table-driven conformance per format: derived fields (serial/version/count/sort/offset/checksum) with cited `[MS-*]` section + independent spec-based parse (not builder inverse) | Protocol fidelity | **P1** |
| B12 | Cross-user authorization (extend existing `tests/cross_user_authorization.rs`) | Cover every newly added owner-scoped table/endpoint (receive-folder, meeting_rsvp, folder_map, draft_bcc) | Tenant isolation | **P1** |
| B13 | Fault injection on new surfaces | Apply `http_fault_injection`/`transport_fault_injection`/`storage_fault_injection` patterns to the Find cache, export budget, ValidateCert anchor load, CalDAV body-overflow fallback | Failure-path correctness | **P2** |
| B14 | Snapshot tests for new wire shapes | insta snapshots for Find 16.1 response, ExportItems, InstallApp error, ExportItems budget errors | Regression lock on wire output | **P2** |
| B15 | Live-backend smoke for the open EAS/EWS features | Live round-trip for Find, ExportItems, ValidateCert chain, folder management, compose draft | Stub-vs-real drift detection | **P2** |
| B16 | Restart / persistence durability | Receive-folder, MAPI GID counter, folder_map, sync keys survive gateway restart; concurrent reservation never overlaps | Durability | **P2** |

**Priority legend:** P0 = blocks production approval; P1 = required before merge of related work / known open ROADMAP gaps; P2 = hardening.

## Delivered — Table B, items B1-B5

Each row states the requirement, what changed, and the tests that pin it. The
gates for this batch are at the end.

| # | Status | Requirement -> change -> test |
|---:|---|---|
| **B1** | **Delivered** | *Requirement:* per-user state must be reclaimed and a live folder must map to exactly one mutex, including under cancellation. *Change:* `EwsDeltaLockGuard` now exposes `mutex_ptr()` instead of an `Arc` clone - the prune is reference-counted and only runs when a guard drops, so a handed-out clone would pin the map entry forever with nothing left to prune it. *Tests:* `models::tests::ews_delta_locks_are_reclaimed_after_release` (500 distinct `(owner, folder)` pairs, map back to 0), `concurrent_delta_locks_share_one_mutex_and_serialize` (four waiters share the holder's mutex address, the serialized counter never exceeds 1, the entry is pruned at the end), `cancelled_delta_lock_waiter_never_pins_or_duplicates_the_mutex` (an aborted waiter leaves the holder's entry locked and pruned once released, and a later acquisition registers/reclaims a fresh entry), `jmap::cache_tests` (session/identity cache expiry + capacity). |
| **B2** | **Delivered** | *Requirement:* every backend body is bounded BEFORE decode; oversized declared and chunked bodies, endless streams and truncated documents are typed refusals. *Change:* `JmapClient::read_body_capped` (declared `Content-Length` precheck + mid-stream accumulated-size abort, typed `ApiResponseTooLarge { size, limit }`), bounded error preview, CalDAV/CardDAV `CalDavBodyTooLarge`, and `validation::guard_response_size` now derives the length from a declared header OR the body's exact size hint (hyper adds `Content-Length` only while writing, so header-only inspection let every in-memory body through). *Tests:* `jmap::body_bound_tests` (7: oversized declared session body, oversized CHUNKED download, oversized chunked upload ack, bounded 1 MiB error preview, ENDLESS chunked body aborted at the ceiling within a timeout, truncated session JSON is a typed error, control that a normal body parses), `main_tests::response_body_{past,at}_the_ceiling_*` + `streaming_response_without_content_length_passes_through`, `carddav::tests` (oversized multistatus), `jmap::download_blob_range` mid-stream budget tests. |
| **B3** | **Delivered** | *Requirement:* settings reads never fabricate authoritative state; a backend error is distinguishable from an empty result. *Change:* `collect_jmap_category_labels` is a bounded scan (`Email/query` for the newest 1,000 ids, `Email/get` in 500-id batches, non-`$` keywords only) that PROPAGATES every backend error, and `build_user_configuration_dictionary` returns `anyhow::Result` so a failed derivation is an error instead of an empty dictionary under `NoError`. `WorkHours` stays the documented fixed UTC Mon-Fri block (served as the `ByteArray` form) - it is a documented default, not mailbox-owned state; see ROADMAP item 19. *Tests:* `ews::tests` B3 suite (`spawn_category_stub`, multi-batch derivation, `$`-exclusion, backend error vs empty, derivation failure fails closed, `WorkHours` base64 decode). |
| **B4** | **Delivered** | *Requirement:* readiness reports a degraded surface instead of silently serving a limited one, and never conflates degradation with an outage. *Change:* `/health/ready` sends `X-Degraded-Surfaces` naming `gal,nspi,oab` when `GATEWAY_ADMIN_*` is empty, and now also names `calendar` when there is NO calendar backend at all (no `caldav_base` AND a JMAP session without `urn:ietf:params:jmap:calendars`, probed through the warmed admin session). A probe FAILURE stays a 503 outage, never a degraded surface. *Tests:* `main_tests::readiness_names_degraded_directory_surfaces_without_admin_credentials`, `readiness_reports_no_degraded_surface_when_the_directory_is_wired`, `readiness_names_calendar_when_the_backend_advertises_none`, `readiness_does_not_name_calendar_when_the_capability_is_advertised`, `readiness_does_not_name_calendar_when_caldav_is_configured`. |
| **B5** | **Delivered** | *Requirement:* `/metrics` must not be reachable from the protocol/wildcard surface while the ops and protocol routes keep their semantics. *Change:* no code change needed - the exact-route-only registration and the exact-match rate-limit exemption were already correct; the surface is now pinned by tests. *Tests:* `main_tests::metrics_is_not_reachable_through_the_protocol_fallback` (`/METRICS`, `/Microsoft-Server-ActiveSync/metrics`, `/metrics/`, `/Metrics` all 404) and `exact_ops_routes_and_protocol_auth_still_work` (`/metrics` 200 Prometheus, `/health/live` 200, `/health/ready` 503 with no backend, EAS route 401). The endpoint remains UNAUTHENTICATED on its exact route (bind it at the origin) - documented in ROADMAP item 21. |

**Not verified by this batch:** the "memory ceiling under concurrent large
mailbox + attachments" scenario is covered per-request (per-body caps, the
MAPI compose budget, the Execute budget) but there is no RSS/peak-allocation
assertion across concurrent large mailboxes - that needs the load gate (A5).
`WorkHours` non-UTC/DST behaviour and cross-client persistence are NOT
implemented (the value is a fixed documented default), so B3's WorkHours
requirement is only partially met and is recorded as open in ROADMAP item 19.

**Gate evidence for B1-B5:** `cargo test` 2,386 green (2,229 lib + 66 bin
[main_tests] + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 13 + 8 + 1 + 8 + 1 doc), 0
failed; `cargo clippy --all-targets` 0 warnings; the never-crash lints
(`-D clippy::unwrap_used -D clippy::expect_used -D clippy::panic
-D clippy::unreachable -D clippy::todo -D clippy::unimplemented` on
`--lib --bins`) 0; `cargo build --release` warning-free; `rustfmt --edition
2024 --check` clean on every touched file (`src/main.rs`,
`src/main_tests.rs`, `src/validation.rs`, `src/directory.rs`,
`src/directory/tests.rs`, `src/models.rs`, `src/models/tests.rs`,
`src/jmap/body_bound_tests.rs`, `src/config.rs`, `src/config/tests.rs`,
`src/carddav/tests.rs`, `tests/stalwart_live_contract.rs`).

**Code defects found by writing these tests (all fixed):**
1. `validation::guard_response_size` only looked at a `Content-Length` HEADER,
   but hyper adds that header while WRITING the response, so at middleware
   level every in-memory body carried none and the ceiling was a no-op. The
   length is now a declared header OR the body's exact size hint.
2. `JmapDirectory` owned a `tokio::runtime::Runtime`, and `Runtime::drop`
   PANICS inside an async context — so dropping `AppState` at shutdown (or in
   any async test) panicked. It now shuts the runtime down in the background
   (`Drop`), pinned by
   `directory::tests::directory_drops_inside_an_async_context_without_panicking`.
3. `EwsDeltaLockGuard::mutex()` handed out an `Arc` clone while the prune is
   reference-counted and only runs on guard drop, so any held clone pinned the
   map entry forever. Replaced with `mutex_ptr()` (address identity, no clone).
