# Exchange Gateway Full Roadmap

**Roadmap revision:** `b06fe688aaa1b4124a6a930e738e174c7e9789b5`<br>
**Roadmap date:** 2026-12-05<br>
**Backend target:** Stalwart Mailserver v1.1.0<br>
**Rust target:** 1.100.1

## Never crash
People trust a mail server with years of correspondence; a crash loses their work and their trust. **This outranks anything**: never ship a feature through a panic path, and fix a crash before building on top of it.
- **No panics in non-test code:** no `unwrap()`, `expect()`, `panic!`, `unreachable!`, `todo!`, `unimplemented!`; no `unsafe` (`unsafe_code = "forbid"`).
- **Errors are `Result<T, E>`** for example, through the crate's error type and `?`. An unfinished feature returns an error or is disabled; it never panics.
- **Everything from outside is hostile:** for example: message files, server responses, command and MCP/control params, saved mailboxes. `get()` instead of `[i]`, slice strings only at char boundaries, checked/saturating arithmetic, clamp sizes, cap allocations, bound recursion and loops. A mail server or a message can be written by an attacker.
- **Last-resort guard:** `Session::run` turns an escaped panic into an error and restores the mailbox/previous state/etc.; a command that returns an error leaves the mailbox as it was. It's a safety net, not a licence.
- **Tests live in files of their own** (`tests.rs`, `<name>_tests.rs`, `tests/`; `#[cfg(test)] mod <name>_tests;`), never an inline `mod tests {}` in a source file.
- Every crash fix lands with a regression test. One or more (fuzz) test(s) run(s) every command with junkparams; keep it green.

### Requirement-by-requirement

Audited 2026-12-06 against the rules above. Method: production code only
(`cargo clippy --lib --bins -- -D clippy::unwrap_used -D clippy::expect_used
-D clippy::panic -D clippy::unreachable -D clippy::todo -D clippy::unimplemented`,
which excludes `#[cfg(test)]` modules) plus source greps.

| Requirement | Send-correctness code (P0 #2) | Whole repository |
| --- | --- | --- |
| No `unwrap`/`expect`/`panic!`/`unreachable!`/`todo!`/`unimplemented!` in non-test code | **Met** — none in the added code | **Met** — 0 diagnostics; all 36 production sites converted to typed errors / `let ... else` (2026-12-07) |
| No `unsafe` (`unsafe_code = "forbid"`) | Met | Code is unsafe-free; the lint was missing and is now configured in `Cargo.toml` |
| Errors are `Result`; unfinished features error, never panic | Met (`RopErrorCode`, `anyhow::Result`, `?`) | Met — the former panic sites now return typed errors or safe fallbacks |
| Hostile input: `get()` not `[i]`, char boundaries, checked/saturating arithmetic, bounded loops | Met — `Buf::take_*() -> Result`; no indexing or slicing in the added code | Mostly met; the release profile sets `overflow-checks = false` |
| Last-resort guard (`CatchPanicLayer` catches an escaped panic; the hook logs it) | n/a | **Met** — `CatchPanicLayer` is the outermost router layer (500, not a dropped connection) and `install_panic_hook` logs the message + location; documented as a net, not a licence, and it cannot restore session state |
| Tests in their own files, never an inline `mod tests {}` | **Met** — the send-correctness tests moved out with the P2 sweep | **Met** — 0 inline test modules and 75 file-backed `#[cfg(test)] mod …;` declarations (2026-12-08; at the 2026-12-06 audit this read "Not met — 66 files with inline `#[cfg(test)] mod tests`") |
| Every crash fix has a regression test; fuzz/junk-params test per command | **Met for the send surface** — `every_rop_id_survives_junk_params` (all 256 ROP ids × 7 junk bodies) | **Partially met** — fuzz targets cover WBXML/iCalendar/MAPI-ROP-decode/TNEF, not every command |

Production panic sites (2026-12-06 audit): `eas.rs` 7, `timezone.rs` 4,
`ews.rs` 3, two each in `sync.rs`, `models.rs`, `mapi/handler.rs`,
`mapi/data.rs`, `jmap.rs`, `carddav.rs`, and one each in `version.rs`,
`protocol_fixtures.rs`, `oidc.rs`, `oab.rs`, `notifications.rs`,
`meeting/rsvp.rs`, `mapi/tnef.rs`, `mapi/rops.rs`, `ews_folder_ops.rs`,
`calendar.rs` (36 sites). **All 36 are resolved (2026-12-07):** each is a
typed error, a `let ... else` guard, or a documented safe fallback (e.g.
`month_days` uses `saturating_add`; `generate_server_id` falls back to a
domain-separated SHA-256; `CarddavClient::from_caldav_base` and
`TokenVerifier::new` are fallible). The exact panic-lint command above reports
**0** diagnostics and there is no `#[allow]` suppression. Directly testable
defensive branches gained regression tests (`mapi::data`/`mapi::tnef`
multivalue type rejection, `timezone` out-of-range years, `oab` extreme
timestamps, `protocol_fixtures` address without `@`, `models` zero rate-limit
config, EWS `UpdateFolder` without a DisplayName); the rest are
unreachable-by-construction guards exercised by existing handler/property
tests.

Current gate after the send-correctness, never-crash and P2 changes: `cargo test`
**1,860 passed**, `cargo clippy --all-targets -- -D warnings` **0** (the only
manifest warning is the pre-existing unused `headers` dependency, item 22),
`cargo build --release` warning-free.

### Remaining gaps and remediation plan

| Priority | Gap | Remediation | Verification |
| --- | --- | --- | --- |
| **P0 — RESOLVED** | `metrics.rs` had 38 `unwrap()`s on Prometheus construction/registration; a duplicate or colliding metric aborted startup. **Delivered:** every metric constructor returns `Result<_, MetricsError>`; `register_metric` logs and skips `AlreadyReg` and same-name descriptor collisions instead of panicking; `init_metrics()` is called from `main` and propagates only genuinely malformed descriptors; `app_metrics()` degrades to a no-op handle rather than panicking. | Reused `prometheus` and `thiserror` (**E**); no new dependency. | `metrics::metrics_tests` covers an exhaustive per-metric collision matrix, duplicate pre-registration, double and concurrent construction, normal registration of all 19 metrics, recording wiring, degraded no-ops, typed constructor errors, and idempotent init; `http_wire_tests::pre_registered_metric_does_not_block_startup_or_readiness` proves `/health/ready` and `/metrics` still answer 200. |
| **P1 — RESOLVED** | ~20 request-path panics (`jmap.rs`, `mapi/handler.rs`, `mapi/rops.rs`, `eas.rs`, `sync.rs`, `carddav.rs`, `mapi/data.rs`, `mapi/tnef.rs`, `meeting/rsvp.rs`, ...). **Delivered (2026-12-07):** all 36 production sites converted to typed errors, `let ... else` guards, or documented safe fallbacks (e.g. `month_days` uses `saturating_add`; `generate_server_id` falls back to a domain-separated SHA-256; `CarddavClient::from_caldav_base` and `TokenVerifier::new` are fallible). No `#[allow]` suppression. | Convert each to a typed error or `let ... else`; keep the ROP/HTTP error response shape. | The clippy panic-lint command above reports **0** diagnostics; regression tests cover the directly testable sites and existing handler/property tests cover the unreachable-by-construction guards. |
| **P1 — RESOLVED** | No last-resort panic guard. **Delivered (2026-12-07):** `tower-http` `CatchPanicLayer` (feature `catch-panic`) is the outermost router layer, so an escaped handler panic becomes a 500 without tearing down the connection; `install_panic_hook` (called from `main`) logs the panic message + source location via `tracing`, then delegates to the previous hook so the default stderr/backtrace line is preserved. Documented in code as a net, not a licence, and it cannot restore session/mailbox state. | Add `tower-http` `CatchPanicLayer` (enable `catch-panic`) around the router plus a panic hook that logs; document that it is a net, not a licence, and cannot restore session state. | `panic_guard_tests` proves a real router handler panic returns **500** without killing the process and that the hook logs the payload message + location; the layer is wired into the production router shape. |
| **P2 — RESOLVED** | 66 source files used inline `#[cfg(test)] mod tests`. **Delivered (2026-12-07, commit `82347a4`):** every inline test module moved to its own file (`src/<module>/tests.rs` or `<name>_tests.rs`) declared by `#[cfg(test)] mod tests;`, in one dedicated reviewable commit (132 files). The sweep also caught `calendar.rs`'s inline `mod scheduling_tests` (1,539 lines, missed by the original `mod tests` count because of its name), now `src/calendar/scheduling_tests.rs`. | Extract each to `src/<module>/tests.rs` (or `<name>_tests.rs`) with `#[cfg(test)] mod tests;`; do it in dedicated commits so the diff stays reviewable. | `cargo test` unchanged (all moved tests still run); a source scan for ANY inline `#[cfg(test)] mod <name> { … }` (not just `mod tests`) finds **0** inline test modules and **75** `#[cfg(test)] mod …;` declarations, every one resolving to a file. The last inline one, `contacts::contact_test_support` (22 tests in a 1,172-line file, also holding the stub-JMAP helpers used by `ews::tests` and `contacts::tests`), was extracted to `src/contacts/contact_test_support.rs` on 2026-12-08 — the earlier `mod tests`-only scan had missed it because of its name, the same class of miss as `calendar.rs`'s `scheduling_tests`. |
| **P2 — RESOLVED** | Fuzz/junk coverage was not per command. **Delivered (2026-12-07):** (a) `fuzz/fuzz_targets/mapi_rop.rs` now drives **every** ROP request decoder the `Execute` dispatcher uses — 78 decoders, each at four body offsets (raw and behind a 2-4 byte header) — through the shared `mapi::rops::decode_every_rop_body` table; the table and the dispatcher are kept in sync by `mapi::rops::tests::mapi_rop_fuzz_target_covers_every_dispatched_decoder`, and `every_rop_request_decoder_survives_junk_bytes` runs the same table over empty/0xFF/pseudo-random/corpus inputs on the normal gate. (b) Per-command junk-parameter sweeps for the front doors: `src/eas/junk_tests.rs` (all 21 dispatched commands × 6 hostile bodies, root-element mismatch, hostile Find window), `src/ews/junk_tests.rs` (all 68 `EwsAction` variants × junk parameters + malformed/nested bodies), `src/jmap/junk_tests.rs` (31 JMAP methods × junk arguments, junk envelopes, transport failures). (c) The EAS sweep found and fixed a real overflow panic in `handle_find_mailbox` (`range_end - range_start + 1` on `usize::MAX`); the window is now saturating and capped at `MAX_FIND_WINDOW = 512`, with regression test `find_range_bounds_never_overflows_on_hostile_rows`. | Extend `fuzz/fuzz_targets/mapi_rop.rs` to `RopSubmitMessageRequest`/`RopTransportSendRequest`; add junk-params sweeps for the EAS/EWS/JMAP front doors. | Fuzz target type-checks (`cargo check --manifest-path fuzz/Cargo.toml --bin mapi_rop`); the shared table + per-command sweeps run green on `cargo test`; junk responses are typed (400/typed `Err`), never a panic. |
| **Note** | The release profile sets `overflow-checks = false`. | Do **not** flip it to `true` (that would create new panic paths); replace the arithmetic sites with `checked_*`/`saturating_*`. | Property tests over boundary values. |

## 1. Verdict

**The requested use-case is not ready for deployment.**

The original client-architecture blocker has been removed by selecting
**Classic Outlook for Windows Version 2408 Build 16.0.17932.21056 (64-bit)** as
the only supported Windows client and explicitly rejecting New Outlook for this
account. The repository now documents the actual POX Autodiscover →
MAPI/HTTP/EWS/NSPI/OAB path and provides a production acceptance matrix.
Independently, the gateway still contains confirmed data-loss, incomplete-write,
synchronization, resource-lifecycle, and deployment defects. A client switch
does not resolve those defects or constitute a real-client acceptance pass.

The initial Roadmap did not change production source, deployment
placeholders, redacted values, or the read-only `Performance.md` file. The
subsequent Classic Outlook migration changed only client guidance, comments,
acceptance procedures, and CI policy checks; it did not alter protocol
behavior or deployment placeholders. Findings are ordered by priority and
grouped by root cause where several symptoms share one repair. Optional Exchange features that
are not required by the target clients are not listed merely for completeness.

## 2. Verification evidence

| Check | Observed result |
| --- | --- |
| Rust toolchain | `rustc`/`cargo` **1.100.1** |
| `cargo test --locked --no-fail-fast` | **1,810 passed, 0 failed, 0 ignored** |
| `cargo clippy --locked --all-targets -- -D warnings` | No Rust-code lint failures; Cargo reports unused `headers` dependency |
| `cargo build --release --locked` | Successful, with the same Cargo manifest warning |
| `docker compose -f docker-compose.yml config --no-interpolate` | Valid Compose model |
| Live Stalwart tests | Nine tests returned early because no `STALWART_*` credentials were supplied |
| Real-client acceptance tests | None executed for Classic Outlook 2408 or Android 5.2645.1; `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` is the mandatory Windows matrix and starts NOT RUN |
| Repository CI | GitHub Actions runs the Rust/test/benchmark jobs plus the Classic client-support policy; the separate legacy CircleCI config remains a placeholder |

The passing suite establishes substantial internal consistency, not production
compatibility. The nine live-backend tests must not be counted as live
verification when their environment gate is absent.

## 3. Resolution conventions

Apply the requested implementation order to every gap:

1. **E — existing dependencies:** reuse code and crates already in the tree.
2. **N — new high-quality dependencies:** add a maintained, fit-for-purpose
   crate only where existing dependencies do not solve the problem.
3. **R — Rust 1.100.1 API:** use the standard library and zero-cost idioms.
4. **C — custom code:** reserve bespoke protocol or infrastructure code for
   what the preceding options cannot provide.

JMAP as implemented by Stalwart v1.1.0 remains the preferred backend protocol
wherever it can represent the required behavior. CalDAV remains appropriate
for Tasks/Notes and for explicitly verified fallback cases; CardDAV is a
contacts fallback. A fallback must not silently change object identity or
acknowledge a different outcome from the primary path.

## 4. Delivered client-architecture resolution

**Status (implemented; real-client acceptance evidence remains required).**

The P0 use-case blocker is resolved as follows:

- Classic Outlook for Windows Version 2408 Build 16.0.17932.21056 (64-bit)
  is the only supported Windows client. New Outlook is explicitly unsupported
  for this Stalwart/on-premises Exchange account.
- `DEPLOY_RUNBOOK.md` now describes the correct Classic Outlook POX
  Autodiscover/MAPI/HTTP/EWS/NSPI/OAB onboarding path instead of the invalid
  New Outlook mobile-EAS instructions.
- `README.md`, `CLOUDFLARED_SETUP.md`, `docker-compose.yml`, `AGENTS.md`, and
  production comments use the same client/protocol matrix.
- `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` defines mandatory cached/online,
  MAPI/NSPI/OAB, mail/calendar, offline/reconnect, and resource-lifecycle
  acceptance evidence. It deliberately starts **NOT RUN** and **NOT
  PRODUCTION-APPROVED** because this environment has no Windows/Outlook UI.
- `tests/client_support_policy.sh` runs in GitHub Actions and fails if the
  supported-client contract is removed or New Outlook is presented as a
  supported deployment path.

Verification after the migration: 1,810 tests passed, `cargo fmt --check`,
strict Clippy, client policy, shell syntax, local documentation links, Compose
rendering, and the release build passed. The pre-existing unused `headers`
manifest warning remains unchanged. No real Windows client was available.

The table below retains gap 1 as the historical finding and its resolution.
All other gaps remain independent release blockers until separately fixed.

## 5. Prioritized outstanding gaps

| # | Priority | Outstanding gap and evidence | Required resolution | Tests to add |
| ---: | --- | --- | --- | --- |
| **1** | **RESOLVED — use-case blocker** | **Original finding:** New Outlook could not provide the required native Stalwart/on-premises Exchange account workflow. **Resolution delivered:** Classic Outlook Version 2408 Build 16.0.17932.21056 (64-bit) is now the sole Windows target; New Outlook is explicitly rejected and the previous mobile-EAS Windows instructions are removed. | Delivered through the supported-client matrix, Classic POX/MAPI/HTTP/EWS/NSPI/OAB runbook, production comments, CI client-support policy, and `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md`. No protocol behavior was changed because the blocker was client architecture. | Mandatory matrix exists and is CI-linked. **Real Classic Outlook acceptance is still NOT RUN and must be supplied by the operator before production approval.** |
| **2** | **RESOLVED — send correctness** | Every send front door now acknowledges only a positive JMAP `EmailSubmission/set` acknowledgment (`created.s0`, RFC 8621 §7.5): MAPI `RopSubmitMessage`/`RopTransportSend`, structured EWS/EAS `Email/set`+`EmailSubmission/set`, and raw-MIME `Blob/upload`+`Email/import`+`EmailSubmission/set`. A definite rejection (`notCreated` or a non-partial method `error`) is `DiskError` (or a plain error on EWS/EAS) and safe to retry; an unknown outcome (missing/empty `created`, `serverPartialFail`, malformed 2xx, 5xx, timeout, disconnect-after-write) is `NetworkError`/`SubmissionUnconfirmed`, with the per-draft `email_submission_log` row left `pending` so a client retry cannot resubmit. A confirmed submission wins over any same-batch `Email/set` rejection/error (the implicit Sent filing), and an implicit `"created": null` cannot blank the created email id. `outcome_to_code` now requires the id in `updated`. | Reused the `submit_email` acknowledgment and `SubmissionUnconfirmed` machinery for all three send paths; added `JmapClient::email_submission_reconcile` (positive `EmailSubmission/query`+`EmailSubmission/get` verification; a non-matching page is ambiguous, never "not sent", and falls back to the Sent-membership check) and a `mapi-send:<email-id>` ledger (`src/mapi/handler.rs`). | `jmap::tests::submit_existing_email_requires_created_s0`, `submit_existing_email_timeout_is_unconfirmed`, `email_submission_reconcile_matrix`, `submission_ack_implicit_update_does_not_blank_the_created_id`, `submission_ack_confirmed_submission_beats_email_set_rejection`, `submission_ack_rejection_and_unknown_are_not_success`; `mapi::handler::tests::submit_message_confirms_and_retry_is_idempotent`, `submit_message_unconfirmed_is_retryable_without_resubmitting`, `submit_message_reconciles_a_delivered_retry`, `submit_message_resubmits_after_a_reconciled_non_delivery`, `submit_message_unreadable_reconcile_never_resubmits`, `submit_message_definite_rejection_is_not_success`, `transport_send_success_shape_and_retry_is_idempotent`, `transport_send_failure_uses_failure_shape`; assert no false success and no duplicate submission. |
| **3** | **RESOLVED — mail composition** | **Original finding:** MAPI attachment write-back was unfinished — `RopCreateAttachment`/`RopDeleteAttachment` answered `NoSupport`, and a dormant `RopSaveChangesAttachment` branch attempted an invalid top-level Email `blobId` update. **Resolution delivered:** composition is staged on the message handle (`src/mapi/compose.rs`) and committed with ONE JMAP `Email/import` of the complete RFC 5322 message, because RFC 8621 §4.6 has no way to patch stored `Email` content. `RopCreateMessage` seeds the stage from the stored email (or an empty draft); `RopSetProperties` stages `PidTagSubject`/`PidTagImportance` and `RopGetPropertiesSpecific` reads the whole stage back; the body is written through `RopOpenStream`/`RopWriteStream` and decoded by the tag's type (`PT_UNICODE` = UTF-16LE, `PT_BINARY`/`PT_STRING8` = UTF-8), while an inline `PidTagBody`/`PidTagHtml` VALUE still answers `NO_SUPPORT` so the client uses the stream path; `RopModifyRecipients`/`RopRemoveAllRecipients`/`RopReadRecipients` keep a `RowId`-keyed recipient table (one-off entry ids, `RecipientRow` wire shape [MS-OXCDATA] §2.8.3, display name recovered from `PidTagSmtpAddress`/`PidTagEmailAddress` fallbacks, ceiling `MAX_COMPOSE_RECIPIENTS` → `NotEnoughMemory`); `RopCreateAttachment`/`RopDeleteAttachment`/`RopSaveChangesAttachment` stage, remove and commit attachment bytes (`PidTagAttachDataBinary` stream OR inline property value, `MAX_COMPOSE_ATTACHMENTS` and the new `GATEWAY_MAPI_MAX_COMPOSE_BYTES` cumulative budget → `NotEnoughMemory`), and `RopGetAttachmentTable` lists the staged rows; `RopGetPropertiesSpecific` reads the staged state back before the first save. `RopSaveChangesMessage` serialises with lettre (text/HTML alternative, `multipart/related` for inline `Content-ID` parts referenced as `cid:`, `multipart/mixed` around them, RFC 2047/2231 encoded subjects and filenames, `Bcc` never emitted, a recipient-less draft still serialises), imports with `$draft` (+`$important` for `PidTagImportance` 2) and a generation-derived `Message-ID`, then VERIFIES the result with `Email/get` — the subject (trimmed), the To/Cc address SETS (case-insensitive, display-name and order normalisation tolerated), the attachment (name, base content type, size) multiset and the `cid` of every inline part the backend reports — and a mismatch deletes the import and answers `DiskError`, never a false success. `Bcc` recipients are kept OUTSIDE the message (`mapi_draft_bcc`, keyed `(owner, draft_id)`): RFC 5322 §3.6.3 forbids transmitting them, and the stored MIME is what the submission sends, so a `Bcc:` header there would disclose every Bcc address to every recipient. A save records them against the new draft id (and drops the superseded draft's row), reopening a draft seeds them back into the recipient table (so the user still sees them), and `RopSubmitMessage` merges them into the submission ENVELOPE (deduplicated against To/Cc) before the empty-recipient check — a draft whose only recipient is a Bcc address therefore sends instead of failing — then forgets the row once the backend confirms the send; a failure to read the row refuses the send (`DiskError`, draft intact) rather than silently dropping the Bcc recipients. An EWS `SendItem` of a MAPI-composed draft gets the same treatment: `send_draft_item` reads the row and threads it through `send_eas_mime_message`'s `extra_bcc` (`merge_envelope_bcc`, deduplicated) into BOTH submission branches — the lossless re-create and the raw-MIME relay — so a draft sent from another client still reaches its Bcc recipients; a failed read answers `ErrorServerBusy` before anything is sent, and the row is cleared after a confirmed send. Memory is bounded when the bytes ARRIVE, not when they are committed: `RopWriteStream` enforces the per-attachment ceiling AND the cumulative `GATEWAY_MAPI_MAX_COMPOSE_BYTES` budget on every write (so a client cannot grow one buffer request-by-request or pin the budget across many attachment streams), and `RopSetStreamSize` applies the same two limits before any allocation. Every compose ROP failure buffer is exactly 6 bytes (RopId · handle · ReturnValue) per [MS-OXCROPS] §2.2.6.2.2/§2.2.6.3.2 — no InputHandleIndex/AttachmentID/MessageId trailing fields on a non-success. A retry after a lost `Email/import` response adopts the already-created message by `Message-ID` instead of duplicating it, and a re-save supersedes the previous draft (the stale copy is destroyed); after a successful save the stage adopts the READ-BACK attachment parts (blob ids), so a later rebuild downloads each part from its stored blob instead of importing an empty one. Every failure path (no JMAP client, empty account id, expired credentials, backend error) leaves the staged composition intact so the client can retry; the stage is dropped with the handle. | Reused `JmapClient::upload_blob_bytes`/`import_email_checked`/`get_email`/`destroy_emails`, the existing `RopSaveChangesAttachment` decode, and lettre (**E**). | `src/mapi/compose_tests.rs` (36 stub-JMAP ROP-chain tests, whose `Email/get` echoes the headers of the MIME it was given so the read-back verification runs against a faithful server): create/edit/delete/open-attachment, recipient replace/remove/read-back, multiple attachments + inline CID, Unicode subject/filename, binary data, attachment table, both ceilings, import rejection, missing attachment read-back rollback, retry-after-lost-response adoption, re-save supersede (and the second save re-downloading each stored blob instead of importing an empty part), `PT_UNICODE`/UTF-8 body-stream decoding, read-back unavailable, recipient-less draft, important keyword, no-backend/no-credentials retryable failures, release drops the stage, the Bcc carrier (absent from the stored MIME, recorded per draft, restored on reopen), the envelope merge/dedupe, a backend that ALTERS the stored subject (rollback + `DiskError`), and the write-time per-stream/compose-budget caps (incl. `RopSetStreamSize`). `src/mapi/rops/tests.rs::compose_rop_failure_buffers_are_exactly_six_bytes` pins the failure layout. Live: `tests/stalwart_live_contract.rs::composed_draft_mime_roundtrip_via_import` (gated on `STALWART_JMAP_*`) imports a composed draft and asserts the read-back parts. |
| **4** | **RESOLVED — silent mutation loss** | **Original finding:** FastTransfer upload skipped untranslatable work — new messages were best-effort and per-item failures were logged and counted as skipped instead of aborting, so a synchronization upload could be acknowledged without fully reaching Stalwart. **Resolution delivered:** the upload apply now lives in `src/mapi/fxics_apply.rs` and is FAIL-CLOSED: `RopFastTransferDestinationPutBuffer` answers `Success` only when every mutation in the stream was confirmed by the backend. The existing FXICS tokenizer is parsed into a typed op model (`IncrSyncRead`/`IncrSyncDel`/`IncrSyncChg`, message bags, FAI and recipient/attachment sub-objects) and applied in stream order with the JMAP checked writes: read state → `Email/set` `keywords/$seen`; deletes → `Email/set` `destroy`; changes → one `Email/set` `update` with the translatable scalars (subject, read flag, follow-up flag, importance) plus the cross-folder `mailboxIds` move, resolved through the folder map. Anything the gateway cannot apply is an explicit `DiskError` (never a skipped item): a message that is not in the target collection (a new message — the gateway has no stable MAPI identity to hand back, so it is refused rather than silently lost or duplicated), a body/RTF/attachment or recipient change (JMAP `Email` content is immutable, RFC 8621 §4.6), a named-property write, a malformed/wrong-typed cell, an unresolvable move destination, a backend refusal/method error, or a failed collection enumeration (the failure that previously made every item look "absent"). Only two conditions are not failures: an item the server reports `notFound` (RFC 8620 §5.3 — the flag/delete/move postcondition is vacuous) and an identity-only echo cell; both are counted, not skipped. Per-item replay state: the handle is a four-state machine (`Staging`/`Applying`/`RetryPending`/`Applied`) — a failed apply keeps the exact stream staged, so a retried finaliser replays it verbatim, while a fresh non-empty chunk means the client restarted the transfer and drops the stale stream; a concurrent PutBuffer during an apply gets a retryable `NetworkError` instead of appending to a buffer the apply took; a duplicate finaliser after success is a no-op. Non-mail destinations, a session without JMAP, and the §3.3 `RopSynchronizationImport*` family (which identifies objects by ICS `SourceKey`/`ChangeKey`, an identity model the gateway does not implement) all answer typed errors instead of the previous false `Success`; the upload-STATE-stream ROPs are consumed for cursor alignment and acknowledged as the no-op they are (a watermark into a REPLID/GLOBSET space the gateway never publishes and never uses to compute a delta). Follow-up hardening delivered on the same surface: the SOURCE-STREAM roots (`messageList` for `CopyMessages`, `messageContent` for `CopyProperties`, `folderContent` for a Folder `CopyTo`) are selected from the configure's `SourceOperation` and parsed as message bags with recipient/attachment/embedded sub-objects flagged, so a source-stream `PR_FOLDER_ID`/`PR_PARENT_FOLDER_ID` is never mistaken for an ICS move directive (a `CopyFolder`/`topFolder` upload, which would create a folder, is refused at CONFIGURE time per §3.2.5.8.2.1 rather than after the client streams the subtree); the read flag is derived from `mfRead` only ([MS-OXCMSG] §2.2.1.6 — the other `PR_MESSAGE_FLAGS` bits are server-owned, so `mfUnsent`/`mfSubmitted` no longer flip `$seen`); IDSET-bearing meta-properties (`MetaTagIdsetRead/Unread/Deleted/Expired/NoLongerInScope`) are refused because a REPLID+GLOBSET id cannot name a gateway item, while `MetaTagDNPrefix`/`MetaTagEcWarning` are ignored per §2.2.4.1.5.6, `MetaTagNewFXFolder` (a folder create) is refused and `MetaTagFXDelProp` (a sub-object delete JMAP cannot express) fails the message; a folder-id cell that does not decode as a 64-bit id is a hard error instead of being read as no-move; and a RETRIED stream whose earlier attempt already moved a message out of the source collection is idempotent (the destination is enumerated and the move counted as applied) instead of failing forever on a message the retry can no longer find. Wire shapes: the classic `0x54` PutBuffer response keeps its 2-byte `InProgressCount`/`TotalStepCount` while the Extended `0x9D` widens BOTH to 4 bytes (§2.2.12.2.2 vs §2.2.12.3.2 — the shared encoder previously emitted the classic layout for both, shifting Reserved/BufferUsedSize); `RopSynchronizationConfigure` now decodes its real §2.2.13.1.1 body (`SynchronizationType`/`SendOptions`/`SynchronizationFlags`/restriction packet/extra flags/property tags) instead of the `RopFastTransferSourceCopy*` grammar, which left the restriction packet in the buffer and DESYNCHRONISED every following ROP in the same `Execute` chain, and it seeds an EMPTY destination buffer (§3.3 carries no inline sync state); each `RopSynchronizationImport*` body is parsed with its exact §2.2.13.2–§2.2.13.6 grammar before answering `NoSupport`, replacing a `take_remaining()` that silently swallowed the rest of the chain. | Reused the FXICS tokenizer (**E**), `JmapClient::{update_email_checked, destroy_emails_checked (new), list_email_ids_in_mailbox, query_all_mailboxes}`, and a new pure `parse_email_destroy_outcome`. | `src/mapi/fxics_apply_tests.rs` (53 tests): cell decoders; parser spans/ordering, unbalanced-marker rejection, recipient sub-object and FAI classification, read-span mid retention; source-stream roots (`messageList`/`messageContent`/`folderContent`) incl. a folder-id cell that is NOT a move and an undecodable move cell; patch mapping (`mfRead`-only), wrong-type failure; content detection; move echo/redirect and the idempotent retried move (per-mailbox stub filtering); the destination state machine (replay, restart, cap, non-destination); stub-JMAP apply of read+delete+change (wire assertions), per-item refusal and method-level rejection (explicit failure, no false success), `notFound` as absent, new-message refusal (no write), body/recipient refusal, resolved/unknown move destination, enumeration failure, no-backend and non-mail refusals, FAI skip, identical replay; `mapi::handler::tests::put_buffer_fails_closed_and_keeps_the_stream_staged_for_retry` (ROP-level: DiskError with the 6-byte failure buffer, stream retained, verbatim replay, restart, success then no-op), `put_buffer_response_carries_the_full_progress_tail`, `put_buffer_extended_is_dispatched_like_the_classic_rop` (§2.2.12.3.2 widths), `synchronization_configure_consumes_its_whole_body_and_leaves_the_chain_aligned` and `synchronization_imports_consume_their_bodies_and_keep_the_chain_aligned` (five §2.2.13 grammars, `NoSupport` echo, following ROP still decodes). |
| **5** | **P0 — calendar data loss** | **EAS calendar attachments can fail while the mutation returns Status 1.** Add marks the ClientId complete **before** attachment writes and treats those writes as best-effort (`src/sync.rs:567-630`). Change also logs attachment add/delete failures and then returns success (`:754-820`). | Make event content and attachment changes one fail-closed logical mutation. Persist replay state only after all required parts are durable; use existing attachment/JMAP/CalDAV helpers (**E**), with deterministic rollback or resumable completion. | Add/Change/Delete attachment failure-injection tests; crash after every persistence step; assert no Status 1 for incomplete content and no duplicate attachment on retry. |
| **6** | **P0 — mailbox content loss** | **MAPI returns partial or empty folder tables as successful snapshots.** `fetch_email_rows` breaks on query failure and returns collected rows, then the caller reports success; results silently stop at `mapi_max_contents_rows` (`src/mapi/handler.rs:8498-8575`, `:1586-1637`). Hierarchy query errors similarly become an empty table (`:1537-1549`). | Return a typed backend failure instead of a partial success. Replace hard truncation with resumable server-side paging/windowing that does not silently omit messages (**E/R**). | Query failure on pages 1 and N; folders with 10,000, 10,001, and >100,000 messages; concurrent inserts/deletes during paging; prove complete counts and stable identities. |
| **7** | **P0 — protocol correctness** | **RTF is emitted with the wrong representation.** `PR_RTF_COMPRESSED` returns UTF-16LE HTML rather than MS-OXRTFCP-compressed RTF (`src/mapi/store.rs:621-637`). Dirty RTF streams are rejected during save, so classic rich-text compose is not reliable. | Implement the MS-OXRTFCP codec and MS-OXBBODY best-value selection. Prefer a maintained codec dependency (**N**) over a handwritten compressor; round-trip original rich content instead of returning HTML under an RTF property tag. | MS-OXRTFCP vectors, literal and compressed runs, malformed streams, Unicode/HTML/RTF best-value tests, and real classic Outlook compose/read-back. |
| **8** | **P0 — resource exhaustion** | **OAB responses leak header strings permanently.** Full responses leak `Content-Length`; ranged responses additionally leak `Content-Range` (`src/oab.rs:324-330`, `:380-397`). Every authenticated OAB poll adds process-lifetime allocations. | Construct `Response` with owned `HeaderValue`s or valid static header names plus dynamic values; no `Box::leak` (**R/E**). | Repeated full and range downloads under a memory sampler or ASan; assert bounded RSS and correct headers for empty, normal, suffix, and unsatisfiable ranges. |
| **9** | **P0 — background-task leak** | **Abandoned MAPI sessions leak JMAP EventSource monitors and credentials.** Individual `RopRelease` decrements the registry reference, but `SessionManager::remove` and `sweep_idle` only clear sinks (`src/mapi/session.rs:590-630`; `src/mapi/handler.rs:1455-1467`). Disconnect has the same omission. | Drain removed sinks and release each matching push-monitor reference on Disconnect and idle expiry. Use an RAII session/subscription owner so cancellation cannot bypass cleanup (**E/R**). | Disconnect, crash, cancellation, and idle-expiry lifecycle tests; assert monitor count, open connections, task count, and credential retention return to baseline. |
| **10** | **P0 — GAL corruption risk** | **A directory outage is converted into a valid empty OAB.** Search failures return an empty header-only address book (`src/oab.rs:437-463`), allowing Outlook to replace a good cached GAL with an outage artifact. Directory data is also capped at 5,000 entries. | Return retryable failure, preserve the last known-good OAB, and change its version only after a complete directory snapshot (**E**). Add explicit support for directories above the cap or reject them visibly. | Backend outage during manifest/data download; empty versus failed directory; >5,000 entries; ETag/version stability and last-known-good behavior. |
| **11** | **P1 — MAPI feature completeness** | **Core ROP families remain unimplemented or falsely acknowledged.** Examples include `ROP_SYNCHRONIZATION_OPEN_COLLECTOR` and `ROP_SYNCHRONIZATION_GET_TRANSFER_STATE` returning `NoSupport`, recipient modification returning `NoSupport`, and search criteria being acknowledged without persistence (`src/mapi/handler.rs:6646-6671`, `:7133-7140`, `:7836-7856`). Other recipient, stream, long-term-ID, and table ROPs are also rejected. | Derive the required ROP inventory from **captured classic Outlook 2408 traces**, then implement every exercised operation with exact response shapes. Reuse existing session/table/property machinery (**E**). | Golden request/response ROP-chain tests from the real client; online and cached-mode logon, sync, search, compose, reconnect, and offline resume. |
| **12** | **P1 — EAS surface completeness** | **EAS does not exhaustively implement the protocol surface.** Examples: `ValidateCert` always returns success without validating a certificate; `Find` remains a compatibility implementation; commands outside the dispatcher return unsupported. | Build a command/element/status matrix against the EAS 16.1 specifications and actual Android traces. Implement certificate-chain validation using a maintained X.509/CMS stack (**E/N**), and implement or explicitly scope each command without fake success. | Positive/negative certificate-chain tests; every EAS command with WBXML and XML, malformed payloads, namespace errors, required fields, and exact status tables. |
| **13** | **P1 — EWS fidelity and false success** | **EWS still has lossy or stub behavior.** `IncludeMimeContent` is explicitly ignored (`src/ews.rs:233-249`), streaming `UploadItems`/`ExportItems` is rejected (`src/ews_folder_ops.rs:2419-2437`), and `InstallApp`/`UninstallApp` return success without changing anything (`src/ews.rs:12974-12999`). | Honor MIME shape requests where clients depend on them; implement required streaming/migration operations; return truthful unsupported errors for add-in operations instead of success. | MIME round-trip including attachments and S/MIME; Upload/Export partial failures; schema tests proving no state-free operation reports mutation success. |
| **14** | **P1 — synchronization scalability** | **Per-user state is not consistently reclaimed.** `ews_delta_locks` entries are intentionally left forever (`src/models.rs:80-87`; insertion at `src/ews.rs:5717-5722`). JMAP `session_cache` and `identity_cache` check TTL but retain stale `DashMap` entries indefinitely (`src/jmap.rs:1649-1689`, `:5706-5744`). | Reuse the same safe lock-guard cleanup pattern as `folder_locks`, or use bounded Moka caches with expiry/capacity (**E**). | High-cardinality user/folder churn tests; inspect entry counts after expiry; concurrent lock-identity and cancellation tests to ensure cleanup never creates a second mutex. |
| **15** | **P1 — deployment connectivity** | **The Compose binding conflicts with the stated cloudflared targets.** Compose publishes only `127.0.0.1:8134:8134` (`docker-compose.yml:319-324`), while the stated routes target port 8134 on the Ubuntu server's **LAN IP**. The runbook instead assumes `http://localhost:8134` (`DEPLOY_RUNBOOK.md:100-110`). | Preferred: change both existing Cloudflare service URLs to `http://localhost:8134`. Alternative: publish to the **specific host LAN IP**, not `0.0.0.0`, and keep the routes on that address. No new hostname or root-domain route is needed. | Docker-level connectivity test through the exact host address cloudflared uses; external HTTPS test for both hosts; assert no wildcard host exposure. |
| **16** | **P1 — production backend qualification** | **Stalwart v1.1.0 is not actually exercised by the green suite.** The nine live tests skip without credentials. Calendar/contact/send tests primarily use stubs, so backend acceptance, version drift, permissions, and real MIME/JSCalendar behavior remain unproven. The supplied Stalwart Compose also uses `:latest`. | Pin Stalwart to the **v1.1.0 digest** and add an isolated live-backend test deployment. Test JMAP first; CalDAV/CardDAV only for Tasks/Notes and measured fallback cases. | Live mail/calendar/contact CRUD, recurrence exceptions, attachments, identities, submission, ETag/state changes, >500 objects, permissions, restarts, and fault recovery. |
| **17** | **P1 — deployment defaults do not meet full behavior** | Compose leaves `GATEWAY_ADMIN_USERNAME/PASSWORD` empty (`docker-compose.yml:301-311`), intentionally degrading GAL/NSPI/OAB. `GATEWAY_CALENDAR_CAPABILITY_CHECK=warn` can skip startup verification without those credentials. | Provision a least-privilege Stalwart admin identity for directory JMAP calls, set both values, and require capability verification in preproduction. Use Docker secrets if Portainer supports them in the deployment; inline Compose remains supported where required. | Readiness must fail or clearly block acceptance when required GAL/calendar capabilities are absent; verify only intended directory permissions are granted. |
| **18** | **P1 — request/backend resource bounds** | General JMAP and DAV responses are read with `.text()`/`.json()` without an explicit response-size ceiling, unlike the bounded attachment downloader. MAPI/FXICS processing can also materialize large in-memory buffers. | Add bounded response readers with content-length prechecks and mid-stream aborts (**E**), separate limits for JSON, XML, MIME, and blobs, plus backpressure instead of whole-document buffering where practical. | Oversized declared/chunked responses, infinite streams, truncated JSON/XML, memory ceilings under concurrent large mailboxes and attachments. |
| **19** | **P1 — settings correctness** | Some configuration values are fabricated rather than mailbox-owned. `WorkHours` is hard-coded to Monday–Friday 08:00–17:00 UTC (`src/ews.rs:14085-14107`); the master category list samples at most 200 messages and turns backend failures into an empty list. | Persist settings as user-owned state or report them as unavailable, never as authoritative defaults. Enumerate complete category state using JMAP metadata where supported (**E**). | Non-UTC/DST working hours, cross-client persistence, categories beyond the first 200 messages, and backend-error-versus-empty distinction. |
| **20** | **RESOLVED — documentation and compatibility claims** | The outdated Windows client, contradictory New Outlook guidance, and incorrect Android MAPI/HTTP comments have been replaced. New Outlook now appears only as explicit unsupported-client guidance or in this Roadmap. `Performance.md` remains unchanged as required. | Delivered across README, runbook, Cloudflare guide, Compose comments, production comments, and the acceptance matrix; placeholders were preserved. | `tests/client_support_policy.sh` enforces the supported-client matrix and rejects New Outlook as a supported path. |
| **21** | **P2 — security/operations surface** | `/metrics` is publicly reachable on the same wildcard routes as Outlook and is unauthenticated and unmetered (`src/main.rs:1312`, `:1748-1768`). This unnecessarily exposes operational metadata. | Bind metrics/health administration separately or restrict it at the origin; do not rely on Cloudflare Access breaking native Basic/MAPI authentication. | Public-route tests asserting metrics are not exposed, while liveness/readiness and protocol authentication still work. |
| **22** | **P2 — build/performance gate** | `Performance.md` records many delivered optimizations, but there is no current allocation/RSS/load gate. Release output is not warning-free because `headers` is unused. CircleCI runs no Rust or deployment tests. | Remove the unused dependency (**E**); add CI for tests, Clippy, release, Compose validation, benchmarks, RSS, and live-client acceptance. Reuse existing Criterion/proptest/Loom infrastructure before adding custom tooling. | Comparative benchmarks with retained result tables, latency/throughput/RSS budgets, concurrent Ping/Sync/MAPI load, dependency checks, and container smoke tests. |

## 6. Required Cloudflare changes

1. Change the two existing service URLs to:
   - `calendar.example.com/*` → `http://localhost:8134`
   - `autodiscover.example.com/*` → `http://localhost:8134`

   This matches the Compose loopback publication. Alternatively, retain the
   LAN-IP routes but change the Compose publication to that **specific LAN IP**.

2. No additional route is required for EWS, MAPI, OAB, or ECP; all are served
   on the canonical `calendar` host.

3. Do not create a root-domain tunnel route.

4. Ensure `calendar` and `autodiscover` resolve through the tunnel and are
   proxied. Do not place browser-oriented Cloudflare Access authentication in
   front of native Exchange clients.

5. Keep HTTP on the gateway and TLS termination at Cloudflare, as requested.

Every hostname above follows the repository placeholder convention and must be
replaced only in the operator's own deployment copy.

## 7. Required Stalwart and host changes

1. Replace `stalwartlabs/stalwart:latest` with the **v1.1.0 image pinned by
   digest**; `latest` can silently move to another release.
2. Ensure the HTTP listener provides `/jmap`, `/dav/cal`, and `/dav/card` on
   the shared bridge network.
3. Configure a least-privilege admin identity with the required
   account/mailing-list directory JMAP permissions and populate the gateway
   admin variables.
4. Verify JMAP upload/request/message limits against the gateway's 25 MiB
   attachment policy and SMTP submission TLS certificate for the real MX
   hostname.
5. If Stalwart was upgraded to v1.1.0, follow its release-note requirement to
   add the new passkey permissions to existing default roles—manually or with
   the documented one-time `STALWART_UPDATE_ROLE_PERMISSIONS=true` restart.
   Remove that variable afterward.
6. Prepare the host directory with:
   ```bash
   mkdir -p /armblock/exchange-gateway-data
   chown 10001:10001 /armblock/exchange-gateway-data
   ```
7. In the **operator copy only**, replace the registry image reference, HMAC
   placeholder, domain placeholders, and required credentials. Do not alter the
   repository placeholders or redacted content. No `.env` file exists in the
   Roadmap tree, and none is needed.

## 8. Minimum acceptance gate

Do not treat the gateway as production-ready until:

- the Windows client architecture is now corrected and locked to Classic Outlook;
- gaps **2–10** are closed and covered by regression tests;
- Classic Outlook Version 2408 Build 16.0.17932.21056 (64-bit) passes every
  required row in `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md`, including POX account
  setup, MAPI/HTTP cached/online sync, NSPI/OAB, mail/calendar CRUD,
  attachments, send/retry, offline operation, and reconnect without data loss;
- Outlook Android 5.2645.1 and the native Android “Exchange” account flow are
  tested separately;
- the exact Stalwart v1.1.0 container and Cloudflare route shape pass live
  tests;
- repeated restarts, abandoned sessions, backend outages, and large-mailbox
  tests show no lost changes or unbounded resource growth.

## 9. External compatibility references

- [Microsoft: Feature comparison between New Outlook and classic Outlook](https://support.microsoft.com/en-us/outlook/getstarted/feature-comparison-between-new-outlook-and-classic-outlook)
- [Microsoft: Supported accounts in New Outlook for Windows](https://learn.microsoft.com/en-us/microsoft-365-apps/outlook/get-started/supported-account-types)
- [Microsoft: Sync your account in Outlook to the Microsoft Cloud](https://support.microsoft.com/en-us/outlook/getstarted/sync-your-account-in-outlook-to-the-microsoft-cloud)
- [Microsoft: Set up email in Outlook for Android](https://support.microsoft.com/en-us/outlook/install-mobile/set-up-email-in-the-outlook-for-android-app)
- [Microsoft: Add an email account to Classic Outlook](https://support.microsoft.com/en-us/office/add-an-email-account-to-outlook-6e27792a-9267-4aa4-8bb6-c84ef146101b)
- [Microsoft: MAPI over HTTP supportability](https://learn.microsoft.com/en-us/exchange/clients/mapi-over-http/mapi-over-http)
- [Stalwart: JMAP capabilities](https://stalw.art/docs/http/jmap/capabilities)
- [Stalwart: JMAP message and mailbox limits](https://stalw.art/docs/email/settings/jmap)
- [Stalwart: Upgrade guidance](https://stalw.art/docs/install/upgrade)

**Bottom line:** the code has a substantial protocol and test base, but the
current green suite masks several explicit best-effort and placeholder paths.
The client product has been corrected to Classic Outlook. The remaining
protocol, robustness, and production-acceptance work above is unchanged.
