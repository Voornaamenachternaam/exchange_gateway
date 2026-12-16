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
