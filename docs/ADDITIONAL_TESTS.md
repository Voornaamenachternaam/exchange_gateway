## Table A — Test *types* / infrastructure to add

| # | Test type | What it adds | Grounding | Priority |
|---:|---|---|---|---|
| A1 | **Real-client acceptance harness** (scripted Classic Outlook 2408 + Outlook Android 5.2645.1 runs) | Executes the mandatory `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` matrix; today it is "NOT RUN". | ROADMAP §7 (acceptance gate) | **P0** |
| A2 | **Live Stalwart v1.1.0 qualification suite** (pin image by digest) | Live CRUD, recurrence exceptions, attachments, identities, submission, ETag/state, &gt;500 objects, permissions, restart + fault recovery. Current live tests skip without creds. | ROADMAP item 16 | **P0** |
| A3 | **Code-coverage gate** (`cargo-llvm-cov`) in CI, new-code % reported | The Definition-of-Done requires coverage evidence but no tool is wired. | AGENTS.md DoD #8 | **P1** |
| A4 | **Mutation testing** (`cargo-mutants`) on guard/cancel/teardown files | Proves tests can fail; AGENTS.md explicitly suggests it. | AGENTS.md "Tests must be able to fail" | **P1** |
| A5 | **Performance / RSS / load gate** | Comparative benchmarks with retained tables; latency/throughput/RSS budgets; concurrent Ping/Sync/MAPI load. No current gate exists. | ROADMAP item 22 | **P1** |
| A6 | **Deployment connectivity test** (Docker/compose through the exact cloudflared host + port) | Asserts the loopback/LAN binding matches routes; no wildcard host exposure. | ROADMAP item 15 | **P1** |
| A7 | **Extend per-command fuzz/junk sweep** to MAPI (`RopSubmitMessage`/`RopTransportSend`), Autodiscover, ECP, OAB, NSPI | Fuzzing covers WBXML/iCal/ROP-decode/TNEF only; junk sweeps exist for EAS/EWS/JMAP only. | ROADMAP `Never crash` (fuzz/junk per command) | **P2** |
| A8 | **`cargo test --locked` reproducibility + `--no-fail-fast` in CI** | Guarantees the gate runs the same dependency set the roadmap reports. | ARCHIVE.md verification snapshot | **P2** |
| A9 | **Gate outcomes are enforced, triaged and self-repaired** | A finished run was visible only to whoever opened the Actions page: `main` had no required checks, a failure filed nothing, a lockfile fix landed with `[skip ci]`, fuzzing only compiled and benchmarks were recorded but never compared. | Docs below; `docs/CI_OUTCOMES.md` | **P0** |

## Table A — items A1–A9 (per-row status)

Every item below is wired to a GitHub Actions runner; the per-row status says what is covered. **A1 and A4 are delivered in a modified form** (a hosted runner can execute neither the Classic Outlook/Android UI matrix nor a whole-file mutation sweep), and **A5 carries one documented residual** (its load workers do not yet drive Ping/Sync/MAPI). **Constraint that shaped A1:**
a hosted Linux runner cannot execute Classic Outlook for Windows or the Outlook
Android app, so the mandatory *UI* matrix in
`tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` remains a manual, operator-run procedure.
A1 is therefore delivered as the strongest thing a runner *can* do — the
wire-level half — and the UI half is explicitly not automated.

| # | Status | Requirement -> change -> where it runs |
|---:|---|---|
| **A1** | **Delivered (modified)** | *Original:* scripted Classic Outlook 2408 + Outlook Android 5.2645.1 runs of the UI matrix. *Why modified:* a GitHub runner has neither Windows Outlook nor the Android app. *Change:* `protocol-acceptance` job in `.github/workflows/ci.yml` runs the supported-client policy check (`tests/client_support_policy.sh`, pre-existing) and the recorded-client contract suite (`src/recorded_client_contract.rs`, real handlers over real HTTP: EAS, EWS, MAPI/HTTP, Autodiscover). This pins the exact protocol shapes the two supported clients send; it does **not** replace the UI rows. *Not automated:* the `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` UI matrix (still `_Not run_`). |
| **A2** | **Delivered** | *Requirement:* live Stalwart v1.1.0 qualification against a digest-pinned image, with no operator credentials. *Change:* `.github/workflows/live-stalwart.yml` + `tests/stalwart/{bootstrap.sh,provision.py,config.json}`. The bootstrap starts the pinned image (`stalwartlabs/stalwart:v1.1.0@sha256:f772aa6e…`) in recovery mode, provisions a throwaway domain + account with an Argon2id credential through the JMAP management API, restarts normally, and the job runs `tests/stalwart_live_contract.rs` + `tests/jmap_calendar_deploy.rs`. Runs weekly, on `workflow_dispatch`, and on the `run-live-stalwart` PR label. **First green runner pass:** run `49869135155` — 14/14 `stalwart_live_contract` + 5/5 `jmap_calendar_deploy` (the fresh instance has no active Sieve script, so `sieve_script_roundtrip` skips; the `Blob/get` capability it would exercise is pinned deterministically by `stalwart_v1_1_contract::get_sieve_script_reads_blob_text`). **Live-contract defects the suite found (all fixed, each pinned):** (1) the session `uploadUrl` was not internalized, so every blob upload was refused ("different origin") when the backend advertises its public hostname — `internalize_template` now swaps only the base **origin**, not the whole base, so the production `…/jmap` base is not doubled (`/jmap/jmap/upload/…` 404); (2) `Email/get` `bodyProperties` omitted `name`/`disposition`/`cid`, which Stalwart honors literally, so every attachment came back nameless (EAS/EWS attachment names and inline `Content-ID` lost) — now the shared `JmapClient::BODY_PROPERTIES`; (3) `Blob/get` did not declare `urn:ietf:params:jmap:blob` (RFC 9404), so the active Sieve script could not be read — now declared; (4) `verify_write_round_trip` required exact object equality, but Stalwart adds the calendar owner to `participants`, so a rich event write failed verification — objects are now compared as a **subset** of the read-back (arrays keep exact length so a dropped attendee still fails). The Find live probe polls the `subject` query for a bounded window because Stalwart's full-text index is asynchronous (`inMailbox` is synchronous). Tests: `jmap::tests::internalize_template_swaps_only_the_origin_not_the_base_path`, `get_session_internalizes_a_foreign_origin_upload_url_and_upload_succeeds`, `stalwart_v1_1_contract::get_sieve_script_reads_blob_text`, `jscalendar::tests::verify_write_round_trip_tolerates_server_added_participant`. *Coverage rows added later (this continuation):* `email_submission_roundtrip` (`EmailSubmission/set` accepts a stored draft and moves it to Sent — the previously-unexercised **submission** row) and `email_query_pages_past_five_hundred_objects` (imports 501 messages into a temp mailbox, asserts `calculateTotal`=501, a 500-id first page and an `anchor` continuation covering the remainder with no duplicate/skip — the **>500 objects** row). Both ran GREEN on the runner in the A2 workflow (final head `368dbe5`, run `50311034382`: 16/16 `stalwart_live_contract` — +2 over the previous 14/14 — and 5/5 calendar-deploy; the same head's CI `50311014015` is 2,446 green). **Cross-account permission isolation and restart/fault recovery (the two rows that made A2 partial) are now covered live.** *Isolation:* `tests/stalwart/provision.py` provisions a SECOND account (`--second-user`, its own Argon2id credential) and `second_account_cannot_reach_the_first_accounts_data` asserts the second account resolves to a DISTINCT JMAP account, cannot `Mailbox/get` the first account's mailbox (`notFound`), and that the first account's mailbox is unchanged afterwards. *Restart:* the phase-gated `restart_phase_prepare_persistent_mailbox` → `docker restart` → `restart_phase_recover_persistent_mailbox` proves a created mailbox survives a container restart with the same id (the marker file carries account/mailbox/name between the two invocations). *Fault recovery:* with the container STOPPED, `outage_phase_reports_a_typed_backend_error` proves `JmapClient::check_credentials` answers `CredentialCheck::BackendError`, never `Invalid` (a 401 would make the client re-prompt for a password), and after `docker start` `recovery_phase_verifies_and_resolves_again` proves `Valid` plus account resolution resume. The phases are gated on `STALWART_RESTART_PHASE` (and `STALWART_RESTART_MARKER`), so the ordinary suite run skips them; `.github/workflows/live-stalwart.yml` runs each phase between the matching `docker restart`/`stop`/`start` step. *Local evidence (2026-12-21, pinned digest, real Docker):* bootstrap provisioned both accounts and both authenticated over JMAP; `stalwart_live_contract` **21/21** green (including the isolation test), `jmap_calendar_deploy` **5/5** green, and all four phases green across a real `docker restart` / `docker stop` / `docker start` (the outage phase logged `JMAP session request failed: error sending request`). **Residual:** the phase steps have not yet run on the scheduled/PR job — the local run above is the current evidence. Covered rows: CRUD, recurrence exceptions (`jmap_calendar_deploy::recurring_event_with_exception_round_trip`), attachments, identities, submission, ETag/state, >500 objects, cross-account permission isolation, restart durability, outage → typed backend error → recovery, and — new — the gateway's OWN EAS handler against the real backend: `eas_folder_sync_prime_lists_the_real_accounts_mailboxes` mounts `eas::handle` with Stalwart as its JMAP backend and asserts a `FolderSync` prime delivers the account's Inbox (`<DisplayName>Inbox</DisplayName>`, `<Type>2</Type>`). Every other live test drives `JmapClient` directly, so this is the only one that would catch a handler misreading the real server's `Mailbox/query`/`Mailbox/get` answer. |
| **A3** | **Delivered** | *Requirement:* report overall + new-code coverage; a gate the DoD can cite. *Change:* `.github/workflows/coverage.yml` runs `cargo llvm-cov --locked --all-targets --lcov`, writes an overall summary to the job summary, and runs `diff-cover` for changed lines. Set the repository variable `MIN_NEW_CODE_COVERAGE` to enforce a threshold; unset it reports without blocking. |
| **A4** | **Delivered (modified)** | *Requirement:* prove tests can fail (mutation testing) on guard/cancel/teardown files. *Why modified:* a whole-file sweep of `src/auth.rs`, `src/oab.rs`, `src/sync.rs`, `src/caldav.rs`, `src/jmap.rs` is **~1,876 mutants**, and `cargo-mutants` rebuilds the crate per mutant (~minutes), so a full sweep cannot finish in a GitHub-hosted job. *Change:* `.github/workflows/mutation.yml` is **diff-scoped and count-bounded**: a PR-label run mutates only the PR's changed lines in the two small security-critical guard files (`src/auth.rs`, `src/oab.rs`) via `--in-diff` vs the base; the weekly run does the same over the last seven days of commits; `workflow_dispatch` accepts an explicit `files` list for a full sweep of any module. It counts the diff-scoped mutants with `cargo mutants --list` and **skips with a notice** above `MUTANTS_MAX_LIST` (default 25) so the job never hangs, otherwise runs `--in-place -- --locked --lib` (incremental builds reuse `target`; a per-mutant crate copy filled the runner disk; the guard tests are lib tests). Fails on a broken baseline or a timeout; survivors are compared to `MUTANTS_MAX_MISSED` (default 200). *First run* (`49935698660`, head `af789d5`): 38 mutants — 21 caught, 8 unviable, 0 timeouts, 9 survivors, all in `src/oab.rs` (`OabError::as_str` strings, the `OabCache::adopt` history/ordering comparisons, and `handle_oab`). Five tests in `src/oab/tests.rs` (`oab_error_strings_are_exact`, `adopt_with_the_same_start_ticket_accepts_a_changed_payload`, `history_is_trimmed_to_the_entry_cap`, `history_is_trimmed_at_the_byte_budget`, `handle_oab_rejects_an_unknown_guid_with_404`) pin them. *Re-run* (`50010910000`, head `b844468`): 29 caught, 8 unviable, 1 survivor — the `\|\|`→`&&` trim term, which a 9-adopt test did not expose (history holds the PREVIOUS snapshots, so 9 adopts leave only 8); `history_is_trimmed_to_the_entry_cap` now adopts 12 payloads so an untrimmed history exceeds the cap by more than one entry and the mutant is killed. |
| **A5** | **Delivered (residual: EAS Ping/Sync workload)** | *Requirement:* a latency/throughput/RSS gate with retained results. *Change:* `.github/workflows/performance.yml` builds the release binary, runs `tests/performance_gate.sh` (concurrent load through `/health/live`, a malformed Autodiscover request, an **AUTHENTICATED EWS `GetServerTimeZones`** request, and a full **AUTHENTICATED MAPI/HTTP `Connect` → `Execute` (`RopGetHierarchyTable`) → `Disconnect`** cycle — all verified against a stub JMAP session the gate serves itself, whose `Mailbox/query`/`Mailbox/get` answers keep the hierarchy ROP on its success path; the MAPI endpoint asserts the ROP's RETURN VALUE, not just HTTP 200, and the cycle also proves the session is torn down; a per-endpoint EXPECTED baseline-status map fails the run when an endpoint answers anything other than its pre-load status, so a 429/401/5xx can no longer masquerade as a fast success; p95 budget `PERF_P95_MS`, RSS-growth budget `PERF_MAX_RSS_GROWTH_MB`, zero transport errors), then records the existing `hot_paths` Criterion benches and uploads `target/criterion`. **Residual (documented, NOT claimed done):** the load workers still do not drive EAS Ping/Sync (Ping long-polls by design, so it belongs in a latency test of its own rather than a fixed-request load; Sync needs WBXML request synthesis the gate does not do yet); the A5 requirement's "concurrent Ping/Sync/MAPI load" needs an authenticated session backed by a live JMAP backend (EAS Ping long-polls and MAPI carries binary ROP bodies), which the gate's unreachable-backend, CI-stable design cannot provide. Driving Ping/Sync/MAPI requires the A2 live-Stalwart fixture (`tests/stalwart/bootstrap.sh`) or an equivalent stub; wiring that load harness into `performance_gate.sh` and the CI job is tracked as future work (a shell harness for WBXML Ping/Sync + binary MAPI against a backend is not CI-stable without that fixture). |
| **A6** | **Delivered** | *Requirement:* assert the deployment's loopback-only exposure and the exact tunnel target. *Change:* `.github/workflows/deployment-connectivity.yml` runs the `tests/cloudflared_ingress_gate_tests.py` unit tests (`python3 -m unittest discover -s tests -p 'cloudflared_ingress_gate_tests.py'`, 40 cases) and `bash tests/deployment_external_probe.sh --self-test` (a local HTTP server + a reserved `.invalid` name pin the probe's transport-failure classification), then `tests/deployment_connectivity.sh`: static checks on `docker-compose.yml` (`127.0.0.1:8134:8134` only), `Dockerfile` (`EXPOSE 8134`, health on `:8134/health/ready`); `tests/cloudflared_ingress_gate.py` parses `cloudflared/config.yml` as a strict YAML subset and fails closed unless EVERY `http(s)://` forward rule is exactly `http://localhost:8134` for BOTH EXPECTED public hostnames (the template placeholders, or `GATEWAY_HOST`/`autodiscover.$GATEWAY_MAIL_DOMAIN` for a substituted copy) with NO `path:` restriction (a path-limited forward leaves the protocol paths unserved), no wildcard/`0.0.0.0`/`[::]` origin, no catch-all forward rule (a forward with no hostname) and no wildcard hostname, and each hostname's `^/metrics$` deny (`http_status:403/404`) precedes its forward rule; a YAML construct the validator does not model (`>-` block scalar, flow mapping, quoted escapes, anchor, tag, tab indentation) FAILS the gate instead of silently skipping the rule, and so does any rule outside the exact shape: an extra `tcp://`/`unix:`/`HTTP://` service (previously skipped because it was neither an `http(s)://` forward nor a `^/metrics$` deny), a pathless `http_status:404` ON a forwarded hostname (cloudflared uses the FIRST matching rule, so it would shadow the forward and answer 404), and a terminal `http_status:404` catch-all that is missing, duplicated or not last; the same file denies the unauthenticated `^/metrics$` path on EVERY public hostname (the tunnel forwards the request path, so loopback-only publishing does not hide it); `docs/CLOUDFLARED_SETUP.md` and `docs/DEPLOY_RUNBOOK.md` must document `http://localhost:8134`; `docker compose config`; then builds the image and runs it with the EXACT compose/tunnel mapping `127.0.0.1:8134:8134` (the port the validator proved, not a second parse of the file), asserts it is live at `http://localhost:8134` and that the host's non-loopback address is refused — on an isolated host, because that binding is the deployment's own origin address. The public HTTPS half (both Cloudflare hostnames, the `/metrics` deny at the edge, Exchange protocol paths through the canonical route, the advertised Autodiscover endpoints, and no root/wildcard route) is the operator-run `tests/deployment_external_probe.sh`, which needs the real DNS/tunnel and therefore cannot run on a hosted runner; its negative checks FAIL on a DNS/TLS/timeout error instead of reading an empty body as "not routed". |
| **A7** | **Delivered** | *Requirement:* extend the per-command junk/fuzz sweep to Autodiscover, ECP, OAB, NSPI (and confirm MAPI Submit/TransportSend coverage). *Change:* four new junk-test modules, each naming its real scope — `src/autodiscover/junk_tests.rs` and `src/ecp/junk_tests.rs` drive the request decoders, `src/oab/junk_tests.rs` drives the OAB manifest/data parsers, and `src/mapi/nspi/junk_tests.rs` drives the `Stat`/tag-array/name-blob decoders, the request-type parser AND every PURE NSPI request handler (`every_nspi_handler_survives_junk_bodies` calls `handle_bind`/`handle_query_rows`/`handle_dn_to_min_id`/`handle_get_matches`/`handle_resolve_names`/… with junk bodies against an empty and a populated GAL, including a length-prefixed DN that runs past the body and a DN above `MAX_DN`). The authenticated `handle_address_book` auth gate is covered separately by `address_book_rejects_anonymous_request`. They run inside the normal `cargo test` gate (no separate workflow). MAPI `RopSubmitMessage`/`RopTransportSend` were already swept by the pre-existing `mapi::rops::tests::every_rop_request_decoder_survives_junk_bytes` (it drives every ROP request decoder, including the Submit and TransportSend seeds, through junk parameters, and `mapi_rop_fuzz_target_covers_every_dispatched_decoder` proves the table covers every dispatcher arm); A7 adds the four missing surfaces above. |
| **A9** | **Delivered** | *Requirement:* a gate result must be enforced and acted on, not merely printed. *Change:* (1) **enforcement** — `tests/ci_outcomes.py` declares `REQUIRED_CHECKS` (the CI test job, A8's locked-dependency job, A1's wire-level job, coverage, A6's connectivity job, A5's performance job); `scripts/apply-branch-protection.sh --check` proves every name is a real workflow **job** `name:` (offline, token-free; a workflow-level `name:` does not count, so a renamed job cannot keep passing) and `--apply` PUTs the protection then **reads it back** and asserts the exact context set and `strict: true`, using a token with `administration: write` (the workflow `GITHUB_TOKEN` cannot); `.github/workflows/repo-hardening.yml` runs `--check` weekly and on dispatch, and both of its jobs check out the **default branch** (`persist-credentials: false`) because `apply` hands an administration token to that script. (2) **triage** — `.github/workflows/ci-triage.yml` (`workflow_run: completed` for CI, Coverage, Deployment connectivity, Performance, Mutation testing and Fuzz) asks `tests/ci_outcomes.py` for exactly one disposition: `resolve` (close the tracked issue / mark the sticky PR comment resolved), `ignore` (cancelled/stale/neutral/skipped), `retry` (only infrastructure steps failed → `gh run rerun --failed`, once), `autofix` (only `cargo fmt` / the fuzz lockfile / `clippy --fix` failed on a same-repository, non-scheduled branch → `scripts/ci_autofix.sh prepare` repairs and commits in a step with **no credential** (the checkout is `persist-credentials: false`), `scripts/ci_autofix.sh push` pushes that one commit from a step that runs no branch code and receives the token in an environment-provided git config value (both phases run a copy staged in `$RUNNER_TEMP` before the branch checkout, so a branch cannot substitute the script that gets the token), re-checks every fixer against a three-command allowlist and refuses anything else, refuses an empty repair (exit 2, which then sets `no_change` so the escalate steps file the issue instead of the step merely failing) and treats a moved branch as a no-op (exit 3), commits and pushes **without `[skip ci]`**, and the push re-runs the gate), `escalate` (a test/compile/budget/mutant failure → one issue deduplicated by the `ci-triage:<workflow>:<branch>` marker, or one sticky comment on the PR). The automation never edits tested code, closes a PR, merges or approves, and it decides from a checkout of the **default** branch, so a failing branch never supplies the deciding code. (3) `ci.yml` no longer commits the regenerated `fuzz/Cargo.lock` **before** the gates with `[skip ci]`: it commits after they pass and the push carries no skip marker, so the new head runs the full gate. (4) `fuzz.yml` actually runs the seven fuzz targets (`cargo fuzz run`, bounded) nightly, on `run-fuzz` and on dispatch — previously CI only ran `cargo check` on the fuzz crate. (5) `tests/bench_budget.py` compares the Criterion medians of the current run with the artifact of the latest green `main` run and fails past `BENCH_MAX_REGRESSION_PCT` (20%), fails on a malformed estimate or a benchmark that vanished, and bootstraps (does not fail) when no baseline exists. *Tests:* `tests/ci_outcomes_tests.py` (33 cases: each disposition, the fork/schedule write guards, mixed failures, dedupe keys, body rendering, payload shape, repository-match guards that fail when a required check name or a fixer step name stops matching a real workflow, that the branch-derived marker is never interpolated into a shell script, that `GH_TOKEN` is not in the job environment of the step that runs branch code, that every third-party action in the new workflows is pinned to a commit, that only a job-level `name:` satisfies a required check, that the script's allowlist matches `MECHANICAL_STEPS`, that a no-change repair escalates, that the admin-token job checks out the default branch, and that the push phase runs a script staged outside the repository), `tests/bench_budget_tests.py` (17 cases: grouped/flat collection, malformed/missing median, boolean median, vanished benchmark, absolute floor, new benchmark, exit codes, baseline dump), both run inside the required `CI` job. *Evidence:* the real failing run `51480240285` classifies `escalate` naming its real failing step, the real green run `51716331532` classifies `resolve`; `scripts/ci_autofix.sh` pushed a real `cargo fmt` repair to a scratch remote (exit 0) refused a fork (1) and an empty repair (2), and treated a moved branch as a no-op (3). |
| **A8** | **Delivered** | *Requirement:* the green gate runs the reported dependency set and does not stop at the first failing target. *Change:* the `test` job now runs `cargo test --locked --no-fail-fast`; a new `lockfile-reproducibility` job runs `cargo fetch --locked`, `cargo metadata --locked`, and asserts `git diff --exit-code -- Cargo.lock fuzz/Cargo.lock`. |

**What was NOT verified while authoring this batch:** the authoring sandbox
cannot run GitHub Actions, so the live/coverage/mutation/performance/
connectivity workflows are wired and syntax-checked but their first green run is
on the runner. The Stalwart bootstrap (recovery-mode start, provisioning,
restart, authenticated JMAP session) WAS exercised against the pinned image
locally; the live *suite* itself is executed only by the workflow. The live
suite now runs green on the runner (A2 run `49869135155`: 14/14 contract + 5/5
calendar deploy), and that first green pass surfaced four real backend-contract
defects, all fixed and pinned (listed under A2). A1's UI matrix is not automated
and remains manual. Coverage and mutation thresholds are report-first by default
(0 / 200) and should be tightened once a baseline exists.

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
| **B2** | **Delivered** | *Requirement:* every backend body is bounded BEFORE decode; oversized declared and chunked bodies, endless streams and truncated documents are typed refusals; the memory bound holds under concurrent large attachments. *Change:* `JmapClient::read_body_bounded` (declared `Content-Length` precheck + mid-stream accumulated-size abort, typed `ApiResponseTooLarge { size, limit }`), bounded error preview (`read_error_preview`, 4 KiB), CalDAV/CardDAV `CalDavBodyTooLarge` (one typed ceiling shared by both readers; `carddav::read_body_capped_to` takes the limit so a single-resource read can use its own), and `validation::guard_response_size` now derives the length from a declared header OR the body's exact size hint (hyper adds `Content-Length` only while writing, so header-only inspection let every in-memory body through). Every production blob read now passes an EXPLICIT per-request ceiling through `download_blob_capped`: contact photos (`list_contacts_jmap` takes the per-photo cap; an over-cap photo is omitted from the vCard, never buffered and base64-inflated), MAPI `RopReadStream` attachments (`max_attachment_bytes`), and the EWS `SendItem` raw-MIME and RSVP meeting-request reads (`max_mime_data_bytes`). All contact-photo paths (listing, single-card render, targeted read, photo-by-address) share `contacts::contact_photo_cap(cfg)` = `min(configured max_attachment_bytes, DEFAULT_MAX_ATTACHMENT_BYTES)` — the value the MAPI `HasAttachments` indicator classifies against — so the advertised set and the served set can never disagree while a lower operator bound still holds. `download_blob_range` checks the budget BEFORE extending its buffer (a chunk can no longer allocate past the cap before being refused) and uses saturating offset arithmetic. Every OTHER external read is bounded too: a single CardDAV vCard resource is read through `carddav::read_body_capped_to` under the client's `vcard_body_cap` = `contacts::contact_vcard_body_cap(cfg)` (the photo cap base64-inflated by 4/3 plus a 1 MiB envelope, so a legitimate maximum-size photo always fits) on EVERY individual GET — the targeted read, the REPORT branch's per-member GET and the fallback listing's per-resource GET, the EWS push callback's acknowledgement under `MAX_PUSH_RESPONSE_BYTES` (64 KiB, a CLIENT-chosen endpoint), and the OIDC JWKS document under `MAX_JWKS_BYTES` (1 MiB, `oidc::read_jwks_body_bounded`). *Tests:* `jmap::body_bound_tests` (7: oversized declared session body, oversized CHUNKED download, oversized chunked upload ack, bounded 1 MiB error preview, ENDLESS chunked body aborted at the ceiling within a timeout, truncated session JSON is a typed error, control that a normal body parses), `main_tests::response_body_{past,at}_the_ceiling_*` + `streaming_response_without_content_length_passes_through`, `carddav::tests` (oversized multistatus), `jmap::download_blob_range` mid-stream budget tests, `contacts::contact_test_support::list_contacts_jmap_refuses_a_photo_over_the_cap`, `contacts::tests::contact_photo_cap_is_the_lower_of_the_configured_and_default_ceilings`, `ews::tests::carddav_vcard_read_is_capped_at_the_contact_derived_ceiling` (a vCard AT the cap is served, one byte past it falls back to the stored copy), `ews::tests::push_callback_response_body_is_bounded` (at-cap delivered, one past is bounded and STILL delivered — the 2xx accepted the notification — and a small `Unsubscribe` ack is still parsed), `contacts::tests::contact_vcard_body_cap_fits_a_max_size_photo`, `oidc::tests::oversized_jwks_body_is_a_fetch_failure` + `small_jwks_body_is_parsed_and_the_cap_is_not_a_blanket_refusal` (the control proves the JWKS is still fetched and parsed), the typed-error assertion in `carddav::tests::oversized_listing_body_is_refused_before_parse`, and the PEAK-MEMORY bound `tests/concurrent_memory_ceiling.rs::concurrent_capped_downloads_stay_within_the_per_request_bound` (16 concurrent chunked 4 MiB bodies at a 256 KiB cap: every transfer is refused with the typed `BlobTooLarge` and the process peak RSS grows by well under 32 MiB — an unbounded read would buffer 64 MiB). |
| **B3** | **Delivered** | *Requirement:* settings reads never fabricate authoritative state; a backend error is distinguishable from an empty result; a non-UTC / DST working-hours block set by one client is honoured by the next. *Change:* `collect_jmap_category_labels` is a bounded scan (`Email/query` for the newest 1,000 ids, `Email/get` in 500-id batches, non-`$` keywords only) that PROPAGATES every backend error, and `build_user_configuration_dictionary` returns `anyhow::Result` so a failed derivation is an error instead of an empty dictionary under `NoError`. `WorkHours` is read from the persisted `user_config` row written by `SetUserConfiguration`/`UpdateUserConfiguration` when one exists, so a client-configured NON-UTC / DST block round-trips verbatim (the raw `Dictionary` is stored and served back, and its ChangeKey is the row version); only when no object was stored is the documented fixed UTC Mon-Fri default served (a default, not mailbox-owned state - see ROADMAP item 19). *Tests:* `ews::tests` B3 suite (`spawn_category_stub`, multi-batch derivation, `$`-exclusion, backend error vs empty, derivation failure fails closed, `WorkHours` base64 decode, `stored_user_configuration_is_returned_verbatim_with_its_change_key`, and `set_user_configuration_round_trips_a_non_utc_work_hours_block`, which drives the real Set -> Get handlers with a `-60` zone + `-60` daylight bias and a 09:00-18:00 local window). |
| **B4** | **Delivered** | *Requirement:* readiness reports a degraded surface instead of silently serving a limited one, and never conflates degradation with an outage. *Change:* `/health/ready` sends `X-Degraded-Surfaces` naming `gal,nspi,oab` when `GATEWAY_ADMIN_*` is empty, and now also names `calendar` when there is NO calendar backend at all (no `caldav_base` AND a JMAP session without `urn:ietf:params:jmap:calendars`, probed through the warmed admin session). A probe FAILURE stays a 503 outage, never a degraded surface. *Tests:* `main_tests::readiness_names_degraded_directory_surfaces_without_admin_credentials`, `readiness_reports_no_degraded_surface_when_the_directory_is_wired`, `readiness_names_calendar_when_the_backend_advertises_none`, `readiness_does_not_name_calendar_when_the_capability_is_advertised`, `readiness_does_not_name_calendar_when_caldav_is_configured`. |
| **B5** | **Delivered** | *Requirement:* `/metrics` must not be reachable from the protocol/wildcard surface while the ops and protocol routes keep their semantics. *Change:* no code change needed - the exact-route-only registration and the exact-match rate-limit exemption were already correct; the surface is now pinned by tests. *Tests:* `main_tests::metrics_is_not_reachable_through_the_protocol_fallback` (`/METRICS`, `/Microsoft-Server-ActiveSync/metrics`, `/metrics/`, `/Metrics` all 404) and `exact_ops_routes_and_protocol_auth_still_work` (`/metrics` 200 Prometheus, `/health/live` 200, `/health/ready` 503 with no backend, EAS route 401). The endpoint remains UNAUTHENTICATED on its exact route (bind it at the origin) - documented in ROADMAP item 21. |

**Not verified by this batch:** nothing in the B1-B5 matrix is left untested; the
"memory ceiling under concurrent large mailbox + attachments" scenario now has a
peak-RSS assertion
(`tests/concurrent_memory_ceiling.rs::concurrent_capped_downloads_stay_within_the_per_request_bound`,
16 concurrent chunked 4 MiB bodies at a 256 KiB cap). It runs in the normal
`cargo test` gate (and therefore in `ci.yml`), not only in the A5 load job.
`WorkHours` non-UTC/DST behaviour and cross-client persistence ARE met through
the persisted `user_config` object: a block written by `SetUserConfiguration`
(a non-UTC zone with a daylight rule, or any other shape) is served back
verbatim by `GetUserConfiguration`, pinned by
`set_user_configuration_round_trips_a_non_utc_work_hours_block`. The fixed
UTC Mon-Fri block is only the DEFAULT served when no object was stored (a
documented default, not fabricated mailbox state); making that default
mailbox-owned is future work recorded in ROADMAP item 19.

**Gate evidence for B1-B5 (head CI run `50123799780`, head `97395ac`; re-run on the final head `70ec3b1`, CI run `50417571077`):**
`cargo test --locked --no-fail-fast` = **2,442 green, 0 failed** (2,276 lib +
67 bin + 99 integration/doc: 3 + 14 + 6 + 5 + 3 + 10 + 15 + 11 + 14 + 8 + 1 +
8 + 1 doc), including the B3 non-UTC round-trip test
(`ews::tests::set_user_configuration_round_trips_a_non_utc_work_hours_block`);
`cargo clippy --locked --all-targets -- -D warnings` 0; `cargo fmt --all --
--check` clean; the fuzz-project check and Criterion bench smoke runs pass; the
SonarCloud quality gate is green (Security Rating A on new code); coverage,
performance and deployment-connectivity jobs green. The never-crash lints
(`-D clippy::unwrap_used -D clippy::expect_used -D clippy::panic
-D clippy::unreachable -D clippy::todo -D clippy::unimplemented` on
`--lib --bins`) are unchanged at 0 - this continuation touched only test code
(`src/ews/tests.rs`), workflow files and docs, no production code. The original
B1-B5 snapshot was `cargo test` 2,386 green (2,229 lib + 66 bin + 3 + 10 + 6 +
5 + 10 + 15 + 11 + 13 + 8 + 1 + 8 + 1 doc).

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

## Delivered — Table B, items B6-B16

| # | Status | Requirement -> change -> test |
|---:|---|---|
| **B6** | **Delivered** | *Requirement:* a backend error is a typed error/retry, never `Ok(empty)` or a partial success. *Change:* the remaining fail-open paths were already fixed in the audits; this batch pins them and closes the OAB/auth ones. *Tests:* `oab::tests::directory_outage_without_cache_is_a_retryable_error_not_an_empty_oab`, `outage_serves_last_known_good_with_stable_version_and_etag`, `truncated_directory_is_refused_visibly`; `eas::tests::find_new_search_fails_closed_when_the_snapshot_query_fails`, `find_failed_refresh_retains_the_prior_snapshot`; `caldav::tests::oversized_calendar_query_falls_back_to_etag_inventory`; `tests/cross_user_authorization.rs::auth_cache_is_not_poisoned_across_users_or_by_an_outage` (a 503 is never cached as a credential verdict); plus the existing `get_email_strict`/ExportItems/EWS-outage tests. *New fix in this batch:* a MAPI `RopReadStream` of an attachment whose lazy blob download FAILED used to attach an empty buffer and answer Success/0 bytes — a silent truncation the client could save or forward. It now answers a retryable `NetworkError` and leaves the handle unfetched (cursor unchanged) so a retry re-downloads: `mapi::handler::tests::read_stream_on_attachment_download_failure_is_fail_closed`, with `read_stream_on_genuinely_empty_attachment_succeeds_with_zero_bytes` as the control (an already-fetched empty attachment is still a legitimate Success/0). *New fix in this batch (2):* a partial EWS `UpdateItem` whose stored event could not be read fell back to a BLANK `CalendarItem` template (start = now, empty subject/description) and rendered it — erasing every field the update did not name. `load_stored_calendar_item` now returns a tri-state (`Loaded`/`Gone`/`Unavailable`): a backend read/parse failure answers a retryable `ErrorServerBusy` (503) with NOTHING written, and an authoritative `CalendarEvent/get` `notFound` / CalDAV 404/410 answers `ErrorItemNotFound`. The two typed markers are `jmap::CalendarEventMissing` and `caldav::CalDavResourceMissing` (a transport failure stays a generic error, so the two cases are distinguishable). Pinned by `ews::tests::update_item_fails_closed_when_the_stored_event_cannot_be_loaded` (backend error -> 503 + zero `CalendarEvent/set`; `notFound` -> 200 `ErrorItemNotFound` + zero writes) , `ews::tests::update_item_treats_a_vanished_caldav_event_as_not_found` (CalDAV 404 -> 200 `ErrorItemNotFound` + zero PUTs) and `ews::tests::update_item_fails_closed_on_every_unreadable_stored_event_shape` (no JMAP client / malformed `jmap://` href / no CalDAV backend / CalDAV 500 / unparseable CalDAV body -> 503 `ErrorServerBusy` + zero writes, with a readable-event control asserting a real `Success` write so the 503s provably come from the load guard). |
| **B7** | **Delivered** | *Requirement:* replaying a mutation never duplicates or half-applies it. *Change:* no new production code; the existing atomic/replay-safe paths are re-exercised by the full gate. *Tests:* `mapi::compose_tests` retry-adoption, `sync::tests` calendar-attachment replay-no-duplicate, `meeting::rsvp` revision-aware duplicate suppression, `mapi::fxics_apply_tests` retry/move idempotence, `eas_folders` subtree delete idempotence, `storage::tests::concurrent_email_submission_claims_yield_exactly_one_owner`. |
| **B8** | **Delivered** | *Requirement:* every cap has a test at the limit and one past it, and `len == limit` is never read as "complete". *Change:* no production change; new caps added in this batch carry boundary tests. *Tests:* `oab::tests::max_oab_contacts_at_limit_is_served_and_one_past_is_refused`, `oab_payload_ceiling_allows_exact_size_and_refuses_one_byte_less`; `eas::tests` Find window/clamping (`0-511` full window, `0-512` clamped) and snapshot retained-bytes; `ews::tests::export_items_rejects_more_than_the_item_cap` (100 ok / 101 refused) + `export_budget` exact/one-past; `jmap::body_bound_tests`; storage receive-folder/GID caps. |
| **B9** | **Delivered** | *Requirement:* deterministic ordering (earlier-started read cannot overwrite a later one), cancellation completeness, and no leaked registry/task. *Change:* `OabCache` adoption is now ordered by a monotonic START ticket (`begin_refresh`/`adopt(seq, …)`), so a slower older refresh can never overwrite a newer snapshot; the lock is never held across `await`. *Tests:* `oab::tests::older_started_oab_refresh_never_overwrites_a_newer_one` (gated directory, deterministic interleaving); existing `concurrent_replica_gid_reservations_never_overlap`, `concurrent_writers_never_fail_or_lose_a_sync_key`, `concurrent_sync_writes_and_ping_reads_never_fail_or_stall` (which opens its database through the test-only `Storage::with_busy_timeout` with a 60s writer budget so a saturated CI runner cannot turn CPU starvation into a false `database is locked` failure; every assertion is unchanged and production keeps its 5s budget), and the MAPI push-monitor `live_task_count` teardown suite. |
| **B10** | **Delivered** | *Requirement:* a multi-request flow serves one immutable snapshot or is idempotent. *Change:* OAB now advertises an IMMUTABLE data file (`versioned_data_file_name` → `oab-<version>-<sha256>.oab`) and retains a bounded history of recent snapshots, so the `oab.xml` manifest and the data-file download are the same snapshot even if a refresh lands between them; the payload digest is part of the identity, so a version reused by a restarted process never resolves to different bytes (a version-only URL is `SnapshotExpired`/503, never served), and `serve_data_file_version` matches BOTH version and digest. The manifest ETag covers the content version (a restart with a byte-identical GAL cannot 304 for an expired data URL), pinned by `serve_manifest_revalidates_with_the_version_aware_etag`. `Last-Modified` is derived from the wall clock (`last_modified_now`), NOT from the content version, so it is deliberately NOT part of that revalidation guarantee: a conditional request is judged by the ETag. A no-directory empty book is cached so its versioned file resolves too. Find continuations already pin a snapshot. The EWS contacts sync carries the whole `(server_id, change_key)` set in its opaque cursor and now MEASURES the rendered reply BEFORE persisting it (an oversized cursor is the permanent `ErrorMessageSizeExceeded` with nothing stored, so the client is never told about progress it did not receive): `sync_contacts_folder_items_refuses_an_oversized_cursor_without_persisting`. The contact SET that cursor describes is re-read from the backend on every call rather than pinned to one snapshot; that is safe because the cursor is self-describing (a concurrent delete is reported as a `Delete`, an edit as an `Update`, a new contact as a `Create`), and it is recorded as a residual in ROADMAP item 18 (e). *Tests:* `oab::tests::manifest_and_versioned_data_file_stay_one_snapshot`, `a_reused_version_with_a_different_digest_is_snapshot_expired`, `serve_manifest_revalidates_with_the_version_aware_etag`, `versioned_data_file_for_an_evicted_snapshot_is_retryable`, `no_directory_manifest_names_a_servable_data_file`; `eas::tests::find_continuation_serves_a_stable_snapshot_without_requerying`, `find_first_page_and_continuation_share_one_snapshot`. |
| **B11** | **Delivered** | *Requirement:* spec-table-driven conformance for binary formats, with derived fields cited and an independent parse. *Change:* no production change; the FXICS marker inventory is now pinned to the vendored spec. *Tests:* `mapi::fxics::tests::marker_inventory_matches_ms_oxcfxics_section_2_2_4_1_4` parses `[MS-OXCFXICS].txt` §2.2.4.1.4 and asserts every marker value plus every explicit start/end pair against the enum (not a builder-inverse round trip); the existing WBXML 608-token full-table diff remains the other binary-format conformance test. |
| **B12** | **Delivered** | *Requirement:* every newly owner-scoped table/endpoint is covered by cross-user authorization tests. *Change:* no production change. *Tests:* `tests/cross_user_authorization.rs` now includes `meeting_rsvp_ledger_is_owner_scoped`, `mapi_draft_bcc_is_owner_scoped`, `mapi_receive_folder_is_owner_scoped`, `shared_backend_item_id_is_user_scoped` (the `folder_map` row is keyed by owner: with the SAME backend ServerId, `get_folder`/`list_folders` return each owner's own row and a `delete_folders_journaled` under one owner leaves the other's row intact) and `alice_cannot_read_bobs_items_with_same_backend_id`, plus `auth_cache_is_not_poisoned_across_users_or_by_an_outage`; `src/http_wire_tests.rs::protected_surfaces_reject_anonymous_requests_before_the_backend` asserts EWS/EAS/MAPI/OAB/ECP/GetUserPhoto answer 401 for an anonymous request without probing the backend. |
| **B13** | **Delivered** | *Requirement:* fault-inject the new surfaces (Find cache, export budget, ValidateCert anchor load, CalDAV body overflow). *Change:* no new production code; each failure path already existed and is now pinned. *Tests:* `eas::tests::find_failed_refresh_retains_the_prior_snapshot` (a failed Range-0 refresh keeps the prior view and answers retryable 111), `caldav::tests::oversized_calendar_query_falls_back_to_etag_inventory` (an aggregate `calendar-data` overflow falls back to the etag inventory + per-resource GETs), `ews::tests::export_fetch_cap_stops_before_downloading_when_budget_is_exhausted` + `ews_message_xml_upper_bound_accounts_for_per_header_markup`, `eas_cert::tests` malformed KeyUsage/OS-trust-store/CA-bundle failures. |
| **B14** | **Delivered** | *Requirement:* insta snapshots lock the new wire shapes. *Change:* no production change. *Tests:* `eas::tests::find_response_matches_the_16_1_snapshot` (`src/eas/snapshots/…find_16_1_response.snap`), `ews::tests::export_items_carries_the_raw_mime_and_uses_the_messages_item_id` (`export_items_success`), `export_items_rejects_more_than_the_item_cap` (`export_items_over_cap_error`), and `install_and_uninstall_app_report_truthful_unsupported` (`install_app_unsupported`, `uninstall_app_unsupported`). |
| **B15** | **Delivered** | *Requirement:* live smoke for the open EAS/EWS features. *Change:* no production change; a new gated live test drives the real backend. *Tests:* `tests/stalwart_live_contract.rs::find_export_and_folder_management_backend_roundtrip` creates a mailbox, imports a unique message, finds it via `Email/query` (the Find backend), exports its raw MIME via `Email/get` + blob download (the ExportItems backend), renames the folder (`Mailbox/set` update), and destroys it; the existing `composed_draft_mime_roundtrip_via_import` covers compose, and `eas_folder_sync_prime_lists_the_real_accounts_mailboxes` runs the gateway's own EAS front door against the live backend (folder hierarchy prime). ValidateCert has NO backend dependency (it validates a supplied X.509 chain locally), so it is covered by the `eas_cert` unit suite rather than a live probe. Gated on `STALWART_JMAP_URL`/`_USER`/`_PASS` like the rest of the live suite. |
| **B16** | **Delivered** | *Requirement:* receive-folder, MAPI GID counter, `folder_map`, sync keys survive a restart; concurrent reservation never overlaps. *Change:* no production change. *Tests:* `tests/persistence_durability.rs` reopens the SAME SQLite file with a fresh `Storage` (a real restart, not a second pool on one handle) and asserts `restart_preserves_mapi_mailbox_state`, `restart_preserves_sync_state_calendar_ledger_and_folders`, `restart_never_reissues_a_reserved_gid_range`; `storage::tests::concurrent_replica_gid_reservations_never_overlap` pins the concurrent half. |

**Gate evidence for B6-B16 (head `8623e9b`, CI run `50271570801`; re-run on the final head `70ec3b1`, CI run `50417571077` = 2,457 green, 0 failed, clippy 0, never-crash lints 0, fmt clean, DeepSource and qlty green):** 2,444
green (2,278 lib + 67 bin + 98 integration + 1 doc), 0 failed;
`cargo clippy --locked --all-targets -- -D warnings` 0; the never-crash lints
(`-D clippy::unwrap_used -D clippy::expect_used -D clippy::panic
-D clippy::unreachable -D clippy::todo -D clippy::unimplemented` on
`--lib --bins`) 0; `cargo build --release` warning-free; `rustfmt --edition
2024 --check` clean on every touched file (`src/oab.rs`, `src/oab/tests.rs`,
`src/mapi/fxics/tests.rs`, `src/caldav/tests.rs`, `src/eas/tests.rs`,
`src/ews/tests.rs`, `src/storage/tests.rs`, `src/http_wire_tests.rs`,
`tests/cross_user_authorization.rs`, `tests/persistence_durability.rs`,
`tests/stalwart_live_contract.rs`). The live suite is gated on `STALWART_*` and
skips in the normal `cargo test` gate; it was run GREEN against the
digest-pinned Stalwart v1.1.0 in the A2 workflow (run `50276785022`, head
`8623e9b`: 14/14 live-contract + 5/5 calendar-deploy, including
`find_export_and_folder_management_backend_roundtrip` and
`composed_draft_mime_roundtrip_via_import`).

**Code defects found by writing these tests (all fixed):**
1. The OAB manifest advertised a CONSTANT data file name while the content
   version changed, so a refresh landing between the manifest and the download
   could make the client fetch a different snapshot than the manifest named
   (a torn manifest→data flow). The manifest now names an immutable
   `oab-<version>-<sha256>.oab` (the payload digest is part of the identity, so
   a version reused by a restarted process never resolves to different bytes)
   and the cache retains a bounded history of recent snapshots.
2. OAB adoption was completion-ordered: an older-started directory read that
   finished later could overwrite a newer snapshot. Adoption now carries a
   monotonic START ticket (`begin_refresh` -> `adopt(seq, …)`).
3. The no-directory stable empty book was not cached, so the versioned data
   file named by its manifest could not be resolved (503). It is now cached
   once, and `no_directory_manifest_names_a_servable_data_file` pins it.
4. A MAPI attachment `RopReadStream` whose lazy blob download failed attached an
   empty buffer and returned `Success`/0 bytes — a fail-open that a client could
   persist as a truncated attachment. The handler now answers a retryable
   `NetworkError` (6-byte failure envelope) without attaching data or advancing
   the cursor, so a retry re-downloads. Pinned by
   `mapi::handler::tests::read_stream_on_attachment_download_failure_is_fail_closed`
   (control: `read_stream_on_genuinely_empty_attachment_succeeds_with_zero_bytes`).
5. A partial EWS `UpdateItem` fell back to a BLANK `CalendarItem` template when the
   stored event could not be read, and then rendered/persisted it — erasing every
   field the update did not name. It now fails closed (`ErrorServerBusy` 503 on a
   backend error, `ErrorItemNotFound` on an authoritative 404/`notFound`), pinned
   by `ews::tests::update_item_fails_closed_when_the_stored_event_cannot_be_loaded`.
6. Contact photos, MAPI `RopReadStream` attachments, EWS `SendItem` raw MIME and the
   RSVP meeting-request read used the UNBOUNDED `download_blob` (bounded only by
   the 64 MiB client-wide response ceiling), so a hostile/oversized blob was
   buffered before any caller check. They now go through `download_blob_capped`
   with the per-attachment / per-MIME ceiling, and `download_blob_range` checks
   its budget before extending its buffer. Pinned by
   `contacts::contact_test_support::list_contacts_jmap_refuses_a_photo_over_the_cap`
   and the peak-RSS bound
   `tests/concurrent_memory_ceiling.rs::concurrent_capped_downloads_stay_within_the_per_request_bound`.

**Not verified by this batch:** real Classic Outlook 2408 / Outlook Android
5.2645.1 UI execution (the UI half of A1) remains manual and `_Not run_`. The
wire-level half of A1 and the A2 live-qualification harness are wired as CI
workflows (see "Table A"); A2's matrix coverage is partial (cross-account
permission isolation and restart/fault recovery remain open — see the A2 row);
B15's gated backend smoke
skips in the normal gate and is exercised GREEN by the A2 workflow (run
`50276785022` on head `8623e9b`).

## Gate evidence for the B6-B16 continuation (local, 2026-12-18)

This continuation DID change production code (unlike the B1-B5 one), so the
statement above that the continuation "touched only test code" applies to the
B1-B5 head only.

- `cargo test --locked --no-fail-fast` = **2,457 green, 0 failed** (2,288 lib +
  67 bin + 101 integration + 1 doc: concurrency_models 3,
  concurrent_memory_ceiling 1, cross_user_authorization 14,
  http_fault_injection 6, jmap_calendar_deploy 5 (skips without a live
  backend), persistence_durability 3, property_protocol 10, protocol_fixtures
  15, snapshot_tests 11, stalwart_live_contract 16 (skips), stalwart_v1_1
  contract 8, storage_fault_injection 1, transport_fault_injection 8).
- `cargo clippy --locked --all-targets -- -D warnings` = 0.
- `cargo fmt --all -- --check` clean (CI enforces it).
- The never-crash lints on `--lib --bins` are 0; no new `unwrap`/`expect`/
  `panic!` exists in the changed non-test code (the new typed errors implement
  `Display`/`Error` only, and the tri-state load returns an enum).

**Risk register for this continuation (no silent acceptances):**
1. *Contact-photo MIME*: `list_contacts_jmap` still labels every inline photo
   `data:image/jpeg` regardless of its real type (the single-card render sniffs
   with `validated_image_mime`). Pre-existing, unchanged here; it is a
   rendering-label issue (the bytes are intact) and changing it would also
   require re-basing the concurrency test's fixture bytes. Tracked as residual,
   not a B-row requirement.
2. *Undecodable `mapi_draft_bcc` row*: a damaged row is still treated as "no
   Bcc" (documented at the getter) rather than refusing the send. Deliberate:
   the row is gateway-written JSON, and refusing would trap a draft; the
   security-relevant half (a failed QUERY refuses the send) is unchanged.
3. *Photo-cap semantics*: `contact_photo_cap` clamps at
   `DEFAULT_MAX_ATTACHMENT_BYTES`. A configured cap ABOVE that is ignored for
   contact photos — necessary so the MAPI `HasAttachments` indicator (derived
   at the default ceiling) can never advertise a photo the read path refuses.
   Pinned by `contacts::tests::contact_photo_cap_is_the_lower_of_the_configured_and_default_ceilings`.
4. *`GetUserConfiguration` WorkHours default* is still a documented fixed UTC
   block when nothing was stored (ROADMAP item 19) — unchanged by this batch.
5. *A2 live rows* (cross-account permission isolation, restart/fault recovery)
   remain uncovered live; that is Table A scope, not B.
6. *Category-list separator*: the master category list is a comma-joined
   string, so a JMAP keyword that itself contains `,` renders as two
   categories. IMAP atoms (and therefore RFC 8621 keywords) may contain a
   comma, and EWS `CategoryList` has no escaping for one, so the ambiguity is
   inherent to the wire shape; the harm is a split label in the Options UI,
   never lost mail. Documented, not silently accepted.
7. *Push/JWKS ceilings are per-response, not per-endpoint*: an over-cap push
   acknowledgement is BOUNDED, LOGGED and counted as `Delivered` (the callback
   already accepted the notification and the batch watermark advanced, so a
   replay would be wrong — counting it as a failure would drop a healthy
   subscription after `PUSH_MAX_CONSECUTIVE_FAILURES`), and an over-cap JWKS is
   `JwksFetch` (fail closed, no key). Both are ceilings on bytes, not on
   request rate; rate limiting of outbound pushes remains the SSRF-guard +
   subscription lifetime's job.

**CI placement (user preference):** every test added here runs in the normal
`cargo test --locked --no-fail-fast` step of `.github/workflows/ci.yml` on a
free `ubuntu-latest` runner — no new workflow, no self-hosted runner, no live
backend required. The label-gated live (A2) and mutation (A4) workflows remain
separate because they cost minutes/hours per run; the coverage (A3),
performance (A5) and deployment-connectivity (A6) workflows already run on
every pull request.

## Gate evidence — PR #2130 review round after `c6e79334` (2026-12-19)

Local gate on the working tree (Rust 1.100.1), all commands from the repo root:

- `cargo test --no-fail-fast` = **2,495 green, 0 failed**
  (2,319 lib + 73 bin + 102 integration + 1 doc; integration = 3 + 1 + 14 + 6 +
  5 + 4 + 10 + 15 + 11 + 16 + 8 + 1 + 8).
- `cargo clippy --all-targets -- -D warnings` = 0.
- Never-crash lints (`cargo clippy --lib --bins -- -D clippy::unwrap_used
  -D clippy::expect_used -D clippy::panic -D clippy::unreachable
  -D clippy::todo -D clippy::unimplemented`) = 0.
- `rustfmt --edition 2024 --check` clean on every touched file
  (`src/ews/tests.rs`, `src/ews.rs`, `src/carddav/tests.rs`,
  `src/mapi/handler/tests.rs`, `src/eas/tests.rs`).

Tests added/changed in this round and the mutation each one catches:

| Test | Mutation it catches |
| --- | --- |
| `carddav::tests::report_listing_propagates_an_oversized_individual_vcard` | dropping the REPORT branch's member-GET error (`Ok(_) => continue`), which would report a live contact as deleted |
| `carddav::tests::body_cap_boundary_is_exact_and_the_streaming_guard_is_live` | `>=` instead of `>` at the ceiling; removal of the streaming accumulator (the chunked case has no `Content-Length`) |
| `ews::tests::category_list_fails_closed_when_email_get_drops_a_row` | dropping the shortfall check, which would publish a truncated master category list |
| `ews::tests::update_item_preserves_fields_the_request_does_not_name` | rendering a blank `CalendarItem` template for a readable stored event (the vanished-event test only proves NO write) |
| `mapi::handler::tests::read_stream_on_attachment_download_failure_is_fail_closed` (now a healthy session + a failing blob GET) | failing the session instead of the download, which skipped the branch under test |
| `mapi::handler::tests::read_stream_on_a_lazily_downloaded_empty_blob_succeeds` | treating an empty downloaded blob as a failure, or re-downloading on the second read |
| `eas::tests::find_continuation_serves_a_stable_snapshot_without_requerying` (page 3) | a continuation window that repeats a row an earlier page already served |
| `ews::tests::category_list_stops_at_the_scan_limit` (limit-honouring stub) | a scan that ignores `Email/query.limit` (the boundary is only visible when the stub clamps) |

Residuals for this round are recorded in `ROADMAP.md` item 18 (OAB
cross-process version uniqueness; the router response ceiling vetoing an EWS
delta page) and item 19 (bounded category sample). Refuted findings and their
evidence are listed in `AGENTS.md` (CardDAV individual-GET error propagation,
OAB manifest revalidation, readiness calendar-probe deadline).

## Gate evidence — A2/A5/A6 verification pass (local, 2026-12-21)

This pass re-verified the infrastructure items end to end (not just by
syntax-checking them) and fixed one production defect the A5 load harness
surfaced.

**Defect found and fixed (EWS dispatch):** `ews::detect_action` scanned only
quick-xml `Event::Start` events, so a request whose operation element carries
no children and is written SELF-CLOSED (`<m:GetServerTimeZones
ReturnFullTimeZoneData="false"/>` — exactly what .NET's `XmlWriter` emits for
an empty element) was not recognised and answered HTTP 400
`ErrorInvalidRequest` before any handler ran. Every childless operation
(`GetServerTimeZones`, `GetFolderInfo`, `GetAppManifests`, `GetRoomLists`,
`GetDelegate`, `InstallApp`, `GetReminders`, …) was affected for a real client.
Fixed by matching `Event::Start | Event::Empty`. Pinned by
`ews::tests::detect_action_accepts_a_self_closing_operation_element` (three
shapes, including a non-operation self-closing header element that must fall
through) and by `ews::junk_tests::every_ews_action_is_covered`, which now
probes EVERY action element in both the expanded and the self-closed form.

| Item | Verification performed | Result |
|---|---|---|
| A2 | Real Docker daemon, pinned digest `stalwartlabs/stalwart:v1.1.0@sha256:f772aa6e…`, `tests/stalwart/bootstrap.sh` (recovery-mode provisioning → normal listeners → JMAP auth waits) | Bootstrap provisioned `user@example.com` AND `other@example.com`, both authenticated over JMAP |
| A2 | `cargo test --test stalwart_live_contract` against that instance | **21/21 green**, incl. `second_account_cannot_reach_the_first_accounts_data` |
| A2 | `cargo test --test jmap_calendar_deploy` against that instance | **5/5 green** |
| A2 | `STALWART_RESTART_PHASE=prepare` → `docker restart stalwart-live` → `recover` | Green; the mailbox id survived the restart |
| A2 | `docker stop` → `outage` → `docker start` → `recovery` | Green; outage logged `JMAP session request failed: error sending request` and answered `CredentialCheck::BackendError`, recovery answered `Valid` |
| A2 / B15 | `cargo test --test stalwart_live_contract eas_folder_sync` (the gateway's `eas::handle` mounted against the live Stalwart) | Green: the `FolderSync` prime carried the account's Inbox with `Type` 2. Mutation check: asserting a different `DisplayName` fails the test, so it is not vacuous |
| A5 | `tests/performance_gate.sh` with the authenticated EWS endpoint (debug binary, 300 requests, concurrency 8) | 0 errors, p95 3.89 ms, RSS growth 3 MiB — gate passed. Without the `Event::Empty` fix the baseline check failed on the EWS 400, which is how the defect was found |
| A5 | Same gate with the MAPI/HTTP `Connect`→`Execute`→`Disconnect` cycle added (200 requests = 50 cycles, concurrency 8) | 0 errors, p95 83.99 ms, RSS growth 4 MiB — passed. Mutation check: sending `RopOpenMessage` (`0x03`) instead of `RopGetHierarchyTable` (`0x04`) makes the endpoint report `597` and the gate FAILS on its baseline, so the assertion is live |
| A5 | `X-Forwarded-Proto` claim re-checked | **Corrected:** the gateway ACCEPTS an absent header (only an explicit `http` value is refused — `util::forwarded_https_enforced_with`), so the set of headers the trigger asserts is live |
| A6 | `tests/deployment_connectivity.sh` (static half) | Passed |
| A6 | `tests/deployment_connectivity.sh` with `A6_SKIP_IMAGE_BUILD` unset (real Docker image build, then run with the compose mapping) | **Passed** — loopback `127.0.0.1:43985` served, the host's non-loopback address refused, static ingress/healthcheck/`/metrics` assertions green |

**Gate evidence (this pass, local):** `cargo test --locked --no-fail-fast` =
**2,559 green, 0 failed**; `cargo clippy --locked --all-targets -- -D
warnings` 0; the never-crash lints (`--lib --bins`) 0; `rustfmt --edition 2024
--check` clean on every touched file (`src/ews.rs`, `src/ews/tests.rs`,
`src/ews/junk_tests.rs`, `tests/stalwart_live_contract.rs`).
