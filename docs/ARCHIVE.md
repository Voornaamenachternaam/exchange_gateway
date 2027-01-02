# Exchange Gateway Delivered Work

This file is the historical record for [`ROADMAP.md`](ROADMAP.md): which points
were delivered, and when. The roadmap itself lists only outstanding work.

Item numbers match the roadmap's gap register, so the numbers here stay stable
across the two files.

## Points and delivery status

| # | Priority | Point | Status |
| ---: | --- | --- | --- |
| **1** | P0 — use-case blocker | Windows client architecture locked to Classic Outlook 2408 (64-bit); New Outlook explicitly unsupported | **Delivered** — real-client acceptance still required (ROADMAP §7) |
| **2** | P0 — send correctness | Every send front door acknowledges only a positive JMAP `EmailSubmission/set` `created.s0`; unknown outcomes are `SubmissionUnconfirmed` and never resubmit | **Delivered** |
| **3** | P0 — mail composition | MAPI/HTTP draft composition staged on the message handle and committed with one `Email/import`, verified by read-back; Bcc carried outside the MIME and merged into the submission envelope | **Delivered** |
| **4** | P0 — silent mutation loss | FastTransfer (FXICS) upload is fail-closed: `Success` only when every mutation is confirmed by the backend; per-item replay state machine | **Delivered** |
| **5** | P0 — calendar data loss | EAS calendar attachments are part of one fail-closed mutation; attachments durable before the completion record; idempotent replay | **Delivered** |
| **6** | P0 — mailbox content loss | MAPI folder/content tables fail closed instead of returning partial or empty snapshots | **Delivered** |
| **7** | P0 — protocol correctness | `PR_RTF_COMPRESSED` is a genuine MS-OXRTFCP stream; dirty RTF save accepted | **Delivered** |
| **8** | P0 — resource exhaustion | OAB responses no longer `Box::leak` header strings | **Delivered** |
| **9** | P0 — background-task leak | Abandoned MAPI sessions release EventSource monitors, credentials, and registry entries | **Delivered** |
| **10** | P0 — GAL corruption risk | A directory outage is an error, never a valid empty OAB; entry cap raised | **Delivered** |
| **11** | P1 — MAPI feature completeness | Core ROP families implemented (synchronization collectors/transfer state, recipients, search criteria persistence, long-term ids, receive folder, collateral) | **Delivered** (2026-12-11) |
| **12** | P1 — EAS surface completeness | `ValidateCert` performs real X.509 chain validation; `Find` completed | **Delivered** |
| **13** | P1 — EWS fidelity and false success | `IncludeMimeContent` honored; `UploadItems`/`ExportItems` implemented; `InstallApp`/`UninstallApp` no longer false-success | **Delivered** |
| **14** | P1 — synchronization scalability | Reclaim per-user state (`ews_delta_locks`, JMAP `session_cache`/`identity_cache`) | **Delivered** (2026-12-23) — `ews_delta_locks` uses the same ref-counted lock guard as `folder_locks` (`AppState::lock_ews_delta` + `EwsDeltaLockGuard` prune on release, cancellation-safe); `session_cache`/`identity_cache` are bounded Moka caches (TTL + `max_capacity`). The auth credential-probe in-flight map now uses the same ref-counted guard (`AuthVerifier::lock_inflight` + `InflightGuard`), removing a release race where an old waiter's unconditional `remove(key)` could delete a NEWER acquirer's entry and let two cold probes run concurrently (never cached on `BackendUnavailable`). Tests: `models::tests::{ews_delta_locks_are_reclaimed_after_release, concurrent_high_cardinality_delta_lock_churn_reclaims_every_entry, concurrent_first_acquisitions_of_an_absent_key_share_one_mutex, concurrent_delta_locks_share_one_mutex_and_serialize, cancelled_delta_lock_waiter_never_pins_or_duplicates_the_mutex}`, `jmap::cache_tests::{session_cache_entries_are_reclaimed_after_expiry, session_cache_is_capacity_bounded, identity_cache_entries_are_reclaimed_after_expiry, identity_cache_is_capacity_bounded, live_session_is_still_shared_from_the_cache}`, `auth::tests::{inflight_slot_is_reclaimed_after_a_probe, a_holder_release_does_not_prune_an_entry_a_waiter_still_needs, concurrent_same_credential_burst_probes_backend_once}` |
| **15** | P1 — deployment connectivity | Align the Compose binding with the cloudflared target | **Delivered** (2026-12-23) — Compose publishes `127.0.0.1:8134:8134`; `cloudflared/config.yml` forwards BOTH public hostnames to exactly `http://localhost:8134` (no LAN/wildcard origin); runbook documents the same. `tests/deployment_connectivity.sh` fails closed on any other forward target, a catch-all forward, a wildcard hostname, or a `/metrics` deny that does not precede the forward, and proves the built image is reachable at that exact address and refused on the host's non-loopback IP; operator-run `tests/deployment_external_probe.sh` covers both public HTTPS hosts, the `/metrics` deny, and samples for a root/wildcard route (a sample cannot prove a route is absent — confirm route scope in the Zero Trust dashboard; the probe requires curl 8.4.0+ for its body bound, distinguishes an absent DNS record from a TLS/timeout failure instead of reading an empty body as "not routed", and verifies the advertised endpoints only with `GATEWAY_USER` set) |
| **16** | P1 — production backend qualification | Digest-pinned live Stalwart v1.1.0 suite | **Partial** — suite exists and has passed locally; phase steps not yet run on the scheduled job, skips without credentials (ROADMAP §3) |
| **17** | P1 — deployment defaults | Least-privilege admin identity and required capability verification in the shipped defaults | **Open** — ROADMAP §3 |
| **18** | P1 — request/backend resource bounds | Every backend response body bounded before decode/retain; per-surface response budgets before commit | **Delivered** — residuals in ROADMAP §4 |
| **19** | P1 — settings correctness | Bounded, fail-closed master category list; client-configured `WorkHours` persisted and served verbatim | **Partial** — the default `WorkHours` is still fixed (ROADMAP §3) |
| **20** | P2 — documentation and compatibility claims | Client/protocol documentation, comments, and CI policy aligned to Classic Outlook | **Delivered** |
| **21** | P2 — security/operations surface | `/metrics` served only on its exact route, exact-match rate-limit exemption, ingress deny rule | **Partial** — the endpoint is still unauthenticated on that route (ROADMAP §3) |
| **22** | P2 — build/performance gate | CI for tests/clippy/release/coverage/mutation/performance/connectivity; unused `headers` dependency removed | **Partial** — EAS Ping/Sync load not covered (ROADMAP §3) |

## Stalwart v1.3.2 reuse analysis (`docs/STALWART_EXCHANGE_REUSE.md`)

The proposal doc's rows are delivered independently of the ROADMAP numbers; the
status column there is authoritative, this table is the chronological record.

| Row | Point | Status |
| --- | --- | --- |
| A1 | Stricter per-file codec lints (`indexing_slicing` / `arithmetic_side_effects` / `cast_possible_truncation`) | **Delivered** — the codec set carries the `#![deny(...)]` set; `src/codec_lint_tests.rs` fails if a listed file loses it |
| A4 | HTML allow-list sanitiser + reconstruction budget (`ammonia`) | **Delivered** — `src/ews/html.rs`, `src/ews/html/budget.rs` |
| A2 | Bounded WBXML (`WbxmlLimits` / `Segments` / `NulPolicy`) | **Delivered** (2027-01-01) — `src/wbxml.rs`: `WbxmlLimits` caps nesting depth, element count, one string value, the header string table, one OPAQUE value and the total expanded XML (`decode_with`; `Wbxml::decode` = `DEFAULT`), the output ceiling is checked before each append so the buffer cannot grow past it; `NulPolicy::{Strip,Reject}` (`encode_with`) stops a resolved `&#0;` from silently truncating a NUL-terminated `STR_I`; `Segments`/`Part` keep every NUL-free value at or above `SHARED_MIN_LEN` (4096) as shared `Bytes` (a value with NULs shares only its runs that reach the threshold, so one-byte runs stay inline), and `eas::wbxml_body` streams such a document through an `http_body::Body` that yields one segment per frame while still reporting an exact length (so `Content-Length` framing and `validation::guard_response_size` keep working). `Wbxml::decode`/`Wbxml::encode` keep their signatures, so their call sites did not change; the EAS paths were moved to `eas::decode_request_body`/`encode_segments` because they need the body-derived limits and the streamed body. Follow-ups from the PR review: the encoder reuses ONE content buffer across the SMALL inline-text elements instead of dropping it per element (a value at or above `SHARED_MIN_LEN`, and every byte-array value, still gives the buffer up so a large payload is not kept resident), and strips base64 whitespace in place (`String::retain`) rather than copying the whole value (4.9300 ms → 2.0592 ms on a folded 1 MiB attachment); the request path decodes with `WbxmlLimits::for_request_body(body.len())` (`eas::decode_request_body`), because a `SendMail` body is admitted up to the derived attachment ceiling and a legitimate attachment is one OPAQUE value above the fixed 8 MiB default — the per-value ceilings and the output ceiling scale with the body (4/3 for base64; 5x for the escaped form of a text value, capped at 5x the per-value ceiling plus 1 MiB so a huge body cannot reserve 5x of itself), the element/depth ceilings never do |

## Never-crash remediation

| Priority | Point | Status |
| --- | --- | --- |
| P0 | `metrics.rs` metric construction/registration no longer panics (typed `MetricsError`, skip-and-log collisions) | **Delivered** |
| P1 | All 36 production panic sites converted to typed errors, `let ... else` guards, or documented safe fallbacks; no `#[allow]` suppression | **Delivered** (2026-12-07) |
| P1 | Last-resort panic guard: `CatchPanicLayer` outermost plus `install_panic_hook` logging message + location | **Delivered** (2026-12-07) |
| P2 | All inline `#[cfg(test)] mod tests` moved to their own files (132 files) | **Delivered** (2026-12-07) |
| P2 | Per-command fuzz/junk coverage: every MAPI ROP decoder, EAS/EWS/JMAP front doors, Autodiscover/ECP/OAB/NSPI | **Delivered** (2026-12-07) |
| — | Never-crash requirement audit: exact panic lint reports 0 diagnostics; 0 inline test modules | **Met** (2026-12-07/08) |

## Review rounds

| Round | Outcome |
| --- | --- |
| PR #2119 post-`4fce91b` hardening (2026-12-13) | **Delivered** — 37 findings audited; production fixes across MAPI ROPs, CalDAV parsing, receive-folder CAS, Sieve comments; 12 findings deferred to the risk register (ROADMAP §4) |
| PR #2130 review hardening (2026-12-20) | **Delivered** — CardDAV status classification, contacts receipt bounds, pre-commit response sizing, `item_mutation_ack`, CI correctness, live-provisioning honesty; residuals tracked in ROADMAP §4 |

## Verification snapshot (last recorded)

| Check | Result |
| --- | --- |
| Rust toolchain | `rustc`/`cargo` 1.100.1 |
| `cargo test --locked --no-fail-fast` | 1,810 passed, 0 failed, 0 ignored |
| `cargo clippy --locked --all-targets -- -D warnings` | No Rust-code lint failures |
| `cargo build --release --locked` | Successful |
| `docker compose config --no-interpolate` | Valid Compose model |
| Live Stalwart tests | Skipped without `STALWART_*` credentials |
| Real-client acceptance | None executed; `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` starts NOT RUN |
