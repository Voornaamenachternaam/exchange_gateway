# exchange_gateway — agent memory

## Project
Rust gateway translating Microsoft Exchange/Outlook protocols (EAS via
WBXML, EWS, MAPI/HTTP, Autodiscover, SMTP) to a Stalwart Mailserver v1.1.0
backend (JMAP-first, CalDAV fallback for Tasks/Notes and measured calendar
fallbacks). Target clients ONLY:
Classic Outlook for Windows Version 2408 Build 16.0.17932.21056 (64-bit) and
Outlook Android 5.2645.1. Classic Outlook uses POX Autodiscover, MAPI/HTTP,
EWS, NSPI/OAB; it is NOT an EAS Windows client. New Outlook for Windows is NOT
a supported account path for this Stalwart/on-premises use-case. Keep its name
only in explicit unsupported-client guidance and historical audit/roadmap records.
Specs: `exchange_protocols/` (v20250520 .txt docs). Toolchain: Rust 1.101.0.
EAS specs v20250520 (16.1); older EAS compat NOT needed.

## Present build / test
- `cargo test` — lib + integration suites (`main.rs` bin tests, `protocol_fixtures`, `snapshots`, `jmap_calendar_deploy`, doc). All must pass. (Run it for the current count; exact numbers are not pinned here.)
- `cargo clippy --all-targets` — must be 0 warnings. `#[allow(clippy::too_many_arguments)]` is the accepted escape for irreducible request params (email.rs, jmap.rs, eas.rs handle_email_sync).
- `cargo clippy --lib --bins -- -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable -D clippy::todo -D clippy::unimplemented` — the never-crash lint gate; must be 0 with no `#[allow]`.
- Codec modules carry a stricter per-file lint set — `#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects, clippy::cast_possible_truncation)]` — enforced by the normal `cargo clippy --all-targets -- -D warnings` step; see "Codec modules — strict lint policy (A1)".
- `cargo build --release` — ~5min, must be warning-free.
- Precedence for gaps: existing deps → new high-quality deps → pinned-toolchain
  std / zero-cost idioms → custom code (canonical text: `ROADMAP.md` §2;
  performance rules: "Performance" below).

## Never crash
People trust a mail server with years of correspondence; a crash loses their work and their trust. **This outranks anything**: never ship a feature through a panic path, and fix a crash before building on top of it.
- **No panics in non-test code:** no `unwrap()`, `expect()`, `panic!`, `unreachable!`, `todo!`, `unimplemented!`; no `unsafe` (`unsafe_code = "forbid"`).
- **Errors are `Result<T, E>`** for example, through the crate's error type and `?`. An unfinished feature returns an error or is disabled; it never panics.
- **Everything from outside is hostile:** for example: message files, server responses, command and MCP/control params, saved mailboxes. `get()` instead of `[i]`, slice strings only at char boundaries, checked/saturating arithmetic, clamp sizes, cap allocations, bound recursion and loops. A mail server or a message can be written by an attacker.
- **Last-resort guard:** `Session::run` turns an escaped panic into an error and restores the mailbox/previous state/etc.; a command that returns an error leaves the mailbox as it was. It's a safety net, not a licence.
- **Tests live in files of their own** (`tests.rs`, `<name>_tests.rs`, `tests/`; `#[cfg(test)] mod <name>_tests;`), never an inline `mod tests {}` in a source file.
- Every crash fix lands with a regression test. One or more (fuzz) test(s) run(s) every command with junkparams; keep it green.

## Untrusted input & resource bounds (apply to every changed line)
These are cross-cutting invariants, not owned by any single roadmap item: they are checked against the whole diff, regardless of which item nominally owns the code.
- **"The backend is trusted" is false.** Every byte the gateway receives — including all content returned by Stalwart over JMAP/CalDAV/CardDAV/SMTP, and every email/calendar/contact body, name and header — is attacker-authored (a sender writes it; the backend only stores and relays it). Apply the same bounds on the READ/serve path as on the write path. "It came from the mail server" is not a trust boundary.
- **Bounded input ≠ bounded allocation.** For every function that transforms input into output (escaping, encoding, compression, formatting, expansion), state the worst-case output size as a function of the input size, and either cap the output during construction or prove `output ≤ f(max input)`. A length check on the input does not bound the output; a size check placed after a buffer is built does not bound that buffer. When you add a guard, state exactly what it bounds and prove the thing it is meant to protect is actually bounded. Lesson: `body_to_rtf` expands each non-ASCII scalar to a `\uN?` escape, so bounding the body at `MAX_RTF_BYTES` did not bound the built RTF (several times larger) before `compress()` rejected it.
- **Verify a guard runs before the expensive work.** When relying on an existing check (yours or a dependency's), trace the call order and confirm it executes before the allocation/slice/loop it protects. A check that exists is not evidence that it protects anything.
- **Audit dependencies on untrusted paths.** For any third-party crate that processes untrusted input, read the actual code path and enumerate its panics (indexing/slicing/`unwrap`/arithmetic), unbounded allocations and loops; if it cannot be proven safe within our bounds, wrap it, and cite the specific file/line/behaviour. Lesson: `compressed-rtf`'s UNCOMPRESSED branch slices `data[16..RAWSIZE+16]` unchecked — the wrapper must reject that before calling the codec.
- **Every bound gets a boundary test.** Every `MAX_*`/cap/limit has tests at the limit and one past, asserting the observable (typed error / `None` / documented truncation). Every allocation bound has a test that drives the worst-case input and asserts the produced size stays within the bound (assert `.len()`/peak), not merely that it does not crash.

## Codec modules — strict lint policy (A1)

The byte/text codecs that parse attacker-authored wire data carry a stricter
lint set than the rest of the crate, mirroring Stalwart v1.3.2
`exchange-proto` (`docs/STALWART_EXCHANGE_REUSE.md`, row A1). A codec module
file starts with:

```rust
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]
```

- **Scope is per file.** Codec files today: `src/wbxml.rs`,
  `src/mapi/{encoding,data,converters,namedprops,transport,restrict,fxics,fxics_apply,rtf,tnef,nspi,rules,store,logon}.rs`,
  `src/oab.rs`, `src/ews/html.rs` + `src/ews/html/budget.rs` (the A4 HTML
  sanitiser and reconstruction budget), and the shared escaping/string helpers
  in `src/util.rs`. Add a new byte/text codec here when it lands. Do NOT put
  the set in `Cargo.toml [lints.clippy]`: `src/ews.rs`, `src/eas.rs`,
  `src/mapi/handler.rs` and `src/mapi/rops.rs` are dispatch/business logic with
  thousands of hits and are not codecs. The source-invariant test
  `src/codec_lint_tests.rs` fails if a listed file loses the attribute or gains
  a production `#[allow]`.
- **Zero in production, no `#[allow]`.** Use `deny`, never `forbid`, so a child
  `#[cfg(test)]` module can lower the level. Tests stay in their own files
  ("Never crash"): when the codec file declares `mod tests;`, the only accepted
  opt-out is
  `#[cfg(test)] #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects, clippy::cast_possible_truncation)] mod tests;`.
  A test module declared in `src/mapi/mod.rs` is a sibling and needs no allow.
  `cargo clippy --lib --bins` does not compile `cfg(test)`, so the production
  gate still shows zero with no allow.
- **Refactor, do not suppress.** Index/slice → `get`, `split_at_checked`,
  `split_first_chunk`, `as_chunks`, or a slice-consuming reader. Arithmetic →
  `checked_*`/`saturating_*` with the failure mapped to the codec's typed
  error, iterators instead of index counters. Casts → `TryFrom`/`From`; for a
  spec-defined two's-complement reinterpretation use `u16::cast_signed()`; use
  `wrapping_*` only where the protocol defines modulo arithmetic (hash, CRC,
  sequence number), never to silence a length/offset bound.
- **Overflow is a typed error.** Replacing `pos + len > buf.len()` with a
  checked `get` must keep the same error for in-range input and turn overflow
  into that error — never clamp or wrap.
- **Boundary tests survive the rewrite.** Each codec keeps tests at the limit
  and one past, with the mutation they catch named (`checked_add` →
  `wrapping_add` must fail the test). Every byte-entering decoder keeps an
  arbitrary-byte `proptest` or libFuzzer target; add one when a new decoder is
  introduced (`cargo test` runs the proptests, `fuzz/` holds the fuzzers).
- **Gate.** `cargo clippy --all-targets -- -D warnings` enforces the
  attributes. Do not append the three lints to the never-crash command: `-D`
  on the command line is crate-wide and would fail on non-codec modules.

## Concurrency, lifecycle & multi-request invariants (apply to every changed line)
These are cross-cutting, not owned by any single roadmap item: they are checked against the whole diff, regardless of which item nominally owns the code.
- **Ordering of shared state.** Any cache/registry fed by an external read must serialize refreshes or gate adoption by a generation/timestamp: a completion that STARTED earlier must never overwrite a result that started later. The lock makes each swap atomic; it does not order reads. Test with a deterministic completion order (barrier/test hook/loom model), not a stress loop.
- **Cancellation completeness.** A spawned task that holds a credential must race EVERY await against its cancellation token — endpoint lookup, handshake, send, stream read, not only the initial lookups. A task that returns early on an error must remove or mark its registry entry so a later acquire starts a fresh task; otherwise the feature is dead until the last lease drops. `live_task_count` is asserted in every teardown test, and the fake must keep the task alive until cancellation (an unroutable URL is not a cancellation test).
- **Insert vs teardown.** Any registry insert keyed by an owner id must be validated against the owner's liveness under the same lock/ordering that teardown uses, or teardown must re-run after the insert. "Snapshot the owner, then insert" is a leak window.
- **Multi-request flows pin a snapshot.** If one client operation spans requests (OAB manifest→data, Autodiscover→EWS, list→get, list→fetch), both halves must serve the same immutable snapshot/version, or the second must be idempotent. Never re-read mutable state for the second half.
- **Exact-limit ambiguity.** When a limit is also the truncation signal, request `limit + 1` or require a reliable total; `len == limit` means "possibly truncated", not "complete". Test exactly at the limit with an unknown total.
- **Derived wire fields.** For every binary/wire format, enumerate every derived field (serial, version, count, sort key, offset, checksum) and cite the exact spec section. A constant serial, a wrong sort key, or a field-width mismatch is a spec bug even if the code's own inverse parser round-trips. Prefer a spec-table-driven conformance test (the WBXML full-table diff is the precedent) over a builder-inverse test.
- **Transport bounds before parse.** Every external response body (JMAP JSON, CalDAV/CardDAV XML, OAB, SMTP) is size-bounded before decode and before retaining fields. A domain-level output guard does not protect the decode; state the response-body bound.
- **Tests must be able to fail.** For every new guard/cancel/teardown test, state the mutation it catches (remove the guard, remove the cancel, bypass the handler) and assert the mechanism (handler path/resolver path/live count), not just the end state. Use a controllable fake (a listener that accepts and never answers) instead of an unroutable URL that lets the task exit on its own. Consider `cargo-mutants` on changed guard/cancel files.
- **Docs/constants in sync.** When a limit/name changes, grep the repo for the old value and update every comment/doc in the same PR.

## Performance — dependency-first, Rust-first, then measured speed
Sync latency is part of correctness (a delta must fit inside the client's
timeout), but speed never outranks "Never crash" or "Untrusted input & resource
bounds": an optimisation that removes a cap, a validation or a fail-closed
check is a defect, not a win.
- **E → N → R → C, in that order.** Reuse crates already in the tree (`memchr`, `bytes`, `smallvec`, `phf`, `const-hex`, `itertools`, `quick-xml`, `roxmltree`, `serde_json`, `dashmap`, `moka`); add a maintained crate only where those cannot do it; use the pinned toolchain's std and zero-cost idioms next; write bespoke byte-scanning, parsing or encoding code last. A PR that adds custom scanning/parsing must say why the existing crate could not.
- **Hot paths do not allocate per iteration.** Per-request middleware, per-item render (`sync_delta_application_data`), per-element WBXML codec and per-attendee normalisation are hot. Name the reused buffer, or state the upper bound on allocations. Safe in-place tools: `write!`/`writeln!` into an existing `String` with `let _ =` (never `.expect()` — never-crash lint), `String::into_bytes`, `str::from_utf8(bytes)?.to_owned()` (one copy, not `String::from_utf8(bytes.to_vec())`), `Vec::retain`/`drain`/`extract_if`, `Cow<'_, str>` to borrow when nothing changes, `SmallVec` for small bounded working sets, `Bytes`/`BytesMut` to slice without copying, and `Arc<T>` returns instead of cloning session/config structs. `as_mut_vec`, `from_utf8_unchecked` and `set_len` are `unsafe` → forbidden.
- **Zero-cost abstractions, not boxed ones.** Return `impl Iterator`/`&[T]`, take `&str`/`&[u8]` in internal signatures, do not `Box<dyn Iterator>` or `.clone()` inside closures, do not use `sort_by_key` where the key allocates (`sort_by` comparing borrowed fields), and hoist constants out of loops into `const`/`LazyLock`/`phf` instead of rebuilding `Vec`/`String`/`format!` per call.
- **SIMD/SWAR within the safety policy.** Hand-written SIMD is out of scope: `unsafe_code = "forbid"` blocks `core::arch` and `#[target_feature]`, and `std::simd` is not stable. What is expected: (a) byte/substring scans go through `memchr` (`memmem`, `memchr_iter`), which dispatches to SIMD at runtime — the EAS body walk (`src/eas.rs:733`) and restrict matcher (`src/mapi/restrict.rs:1135`) already do; (b) write scans as loops over slices/`chunks_exact(8)` that LLVM can auto-vectorise, with no per-byte `String`/`Vec` growth; (c) when `memchr` cannot express the scan (ASCII class testing, case folding, newline counting), use SWAR on `u64`/`u128` — safe arithmetic, portable, and often already vectorised. Never add `-C target-cpu=native`: the release image must run on any x86-64/arm64 host (runtime dispatch gives the same win portably).
- **Measure before claiming.** Every speedup lands with a `benches/hot_paths.rs` case (or an extension of one) and a retained table (baseline vs after, same machine, same profile, `black_box`-guarded) in the PR and, for anything structural, in `docs/Performance.md`. No timing claim from an unretained run — that is the standard `Performance.md` already sets. **Two hosted runners are not the same machine.** A regression budget that compares an artifact recorded by a *different* run is measuring the hardware lottery: the same commit failed the A5 bench budget at +118.9% and passed at -9.1% on the next attempt. The baseline revision must be measured on the same runner, in the same job, next to the candidate (two `--save-baseline` names in one Criterion directory, `bench_budget.py --current-name/--baseline-name`), and a baseline that cannot be measured must FAIL the gate, not pass unmeasured.
- **Do not fight the build profile.** `lto = "thin"`, `codegen-units = 1`, `opt-level = 3`, `overflow-checks = false` are chosen values. A change to any of them needs a measurement and a portability check; a local `#[inline]` sweep needs one too (binary bloat costs instruction cache).
- **A new dependency is an audit.** Record the verified-latest version, why the existing crates fail, and audit it on untrusted paths per "Untrusted input & resource bounds"; conversely, do not keep a direct dependency nothing calls (Hygiene). A dev-dependency that exists only to toggle a feature (`tokio-test` enabling `tokio/test-util`) is declared as that feature on the real crate, not kept as a dead crate.
- **Perf changes keep both gates green.** The never-crash lint set, the bound boundary tests and the bench smoke run must still pass; a micro-optimisation that deletes a boundary test or a `MAX_*` check is rejected.

## General review checklist (recurring review findings)
Run these against every changed function before submitting; they are the classes of defect reviews keep finding:
- **Fail closed.** A backend/storage error must become a typed error, never a partial success or an empty/`Ok(empty)` value. Do not swallow errors with `.ok()`, `unwrap_or_default()` or `if let Ok` on a path whose failure would lose or corrupt data.
- **A validator must model the reader, not just the writer's happy shape.** The A6 ingress gate accepted three files cloudflared itself refuses, because it parsed a *subset* of YAML rather than what `yaml.v3`/`net/url` accept: `hostname:calendar.test` (no space after the colon — ONE plain scalar to YAML, so no mapping), `originRequest: false` (a scalar where the connector decodes a struct, and the allowlist only ran when the key had no inline value), and `http://local\thost:8134` (Python's `urlsplit` deletes the tab, Go's `net/url` rejects it). A gate that validates a file another program will read must mirror that program's parser on the rejection side too, and a size limit stated in bytes must be enforced on bytes BEFORE decoding.
- **A check must be able to say "I don't know".** A validator that matches a few spellings silently approves everything it did not recognise, and a probe that keeps an empty body after a TLS/timeout error reports "not exposed". Lesson: `tests/deployment_connectivity.sh` parsed the cloudflared ingress with line regexes, so a rule written as a `service: >-` block scalar was SKIPPED and the wildcard hostname/catch-all it carried passed; and `tests/deployment_external_probe.sh` swallowed curl's exit status, so an unresolvable/TLS-failing host "proved" it was unrouted. A gate or probe must parse strictly and FAIL on any shape it does not model, and must treat "the measurement did not complete" as a failure — never as a pass. Cover it with a test that feeds the unparsable shape (and a refused connection) and asserts the refusal.
- **Idempotency & atomicity.** Multi-step writes are one transaction or explicitly ordered so a retry completes (never duplicates, never leaves a half-applied state). Replays of the same client operation must be safe.
- **Boundaries.** Empty/`None`/zero/duplicate/oversized inputs, first and last element, exactly-at-limit and one-past.
- **Concurrency & lifecycle.** Lock/ordering/reentrancy; a concurrent request must not corrupt shared state or starve a writer. Ask: can an older read overwrite a newer result; can a task be inserted after its owner was removed; is every await cancellable; does an early return remove the registry entry so a later acquire restarts?
- **Multi-request consistency.** Do both requests in one client flow (manifest→data, discovery→fetch, list→get) serve the same snapshot/version, or is the second idempotent?
- **Exact limit.** Does `len == limit` mean complete or truncated? If the limit is also the truncation signal, test exactly at the limit with an unknown total.
- **Derived wire fields.** Are serial/version/count/sort/offset/checksum derived and spec-cited? Does an independent spec-based parser accept the bytes (not just the builder's inverse)?
- **Transport bounds.** Is the external response body bounded BEFORE decode/retain? A domain output guard does not protect the decode.
- **Test validity.** What mutation makes this test fail? Does it assert the mechanism (handler/resolver/live count), not just the end state?
- **Spec fidelity.** Wire shapes, status codes and field types cite the exact `[MS-*]` section; do not guess. Every MUST clause the code deviates from is a risk-register row.
- **Hygiene.** No dead code, no unused dependencies/params, no stale comments or commented-out code; new deps are the highest-quality available and documented in the PR.
- **Hot-path cost.** Does the changed hot path allocate per iteration, rebuild a constant, clone a shared struct, or scan bytes without `memchr`? If a speedup is claimed, where is the measured before/after table?
- **A gate result must be enforced, not printed.** A test that runs and is never read is a log. Every gate needs (a) a required status check on `main` (`REQUIRED_CHECKS` in `tests/ci_outcomes.py` + `scripts/apply-branch-protection.sh`, applied by `repo-hardening.yml`), (b) a disposition when it fails (`.github/workflows/ci-triage.yml` + `ci_outcomes.classify`), and (c) a test that fails when the wiring rots (a renamed job, a new gate workflow missing from the triage list, a fixer step name that no longer exists). Lesson: `main` had `required_status_checks.enforcement_level: off`, no ruleset and no `CODEOWNERS`, so a red SonarCloud check decorated the PR and blocked nothing; the fuzz job only ran `cargo check`, so no fuzz target ever executed in CI; the benchmark artifact was uploaded and never compared; and CI pushed the regenerated `fuzz/Cargo.lock` with `[skip ci]`, so the fix landed on a head no workflow tested. Automation may repair only mechanical classes (rustfmt, the fuzz lockfile, `clippy --fix`) on a branch it owns, must refuse an empty repair, and must escalate everything else — never edit tested code, close a PR or merge. Only the checks that run for EVERY pull request may be required: `Fuzz` (nightly/label), `Mutation testing` (label) and `Live Stalwart qualification` (weekly) are deliberately NOT in `REQUIRED_CHECKS`, because requiring a label-gated check would leave an ordinary PR with no result to merge on. **A repair runs on THREE runners so the token and branch code never meet**: `repair` checks the failing branch out (`git checkout -B` REPLACES the whole tree, including the repair script itself) and runs the fixers with `persist-credentials: false`, `contents: read` and no `GH_TOKEN` in scope; it uploads a PATCH of the diff; `publish` (a fresh runner) fetches the authorized failed commit, applies that patch with git plumbing (no build script runs), refuses any change that is not a modification of an existing `*.rs` file or `fuzz/Cargo.lock`, compare-and-swaps the destination (it must still be at the failed commit; a deleted ref is NOT recreated) and only then pushes with the token. A branch build script can rewrite anything on its own runner, so step-level scoping is not isolation — a separate runner is. **And the step AFTER the branch checkout is still on that runner**: `publish` leaves the workspace holding the failed commit's tree, so any later step that runs something from the workspace (the dispatch list came from `tests/ci_outcomes.py`) executes branch code with the job's write token. Everything a post-publish step needs is staged in `$RUNNER_TEMP` before the checkout. A list read through `done < <(cmd)` also hides a failure of `cmd` (the loop simply runs zero times and the step passes), so read it with `mapfile` and fail on an empty result. The push is made with the workflow token, which triggers no workflow, so the triage job explicitly DISPATCHES **every required workflow** for the repaired head — the push invalidated all of them, not only the one that failed, and the list is derived from `REQUIRED_CHECKS` (`ci_outcomes.py --dispatch-workflows`) so a check that moves to another workflow cannot be left undispached; the same dispatch follows the lockfile commit `ci.yml` pushes. A head created by a token push has no check results until someone dispatches them, and "the PR stays blocked until a human notices" is exactly the failure mode this automation exists to remove. A run whose `pull_requests` list is empty (notably fork-origin `pull_request` runs) must have its PR resolved from the head commit (`GET /commits/{sha}/pulls`), or the failure gets no record at all. Exit 3 ("superseded, nothing to do") is only allowed when a lookup SUCCEEDED and proved the branch moved or is gone — a fetch/auth/network failure exits 1 and escalates — and the repair push carries an explicit `--force-with-lease=<ref>:<failed sha>` so a deletion between the check and the push is not undone. And the default branch is never a repair destination (a protected branch rejects a new commit without passing required checks, GH006). A write scope is declared on the JOB that uses it, never at workflow level: a workflow-level `permissions: {…: write}` is inherited by every job in the file (including one added later), and SonarCloud flags it — `ci.yml` now defaults to `permissions: {}` and its `test` job names the two writes it needs. Pinned by `ci_outcomes_tests.py::{test_the_token_is_scoped_to_the_steps_that_need_it, test_the_repair_runs_in_a_credential_free_job, test_the_publish_job_runs_no_branch_code, test_the_repair_script_is_staged_outside_the_repository, test_the_repair_script_holds_no_token_while_it_runs_branch_code, test_the_repair_only_touches_rust_sources_and_the_fuzz_lockfile, test_the_repair_push_is_a_compare_and_swap, test_the_repair_push_carries_an_expected_sha_lease, test_the_publish_job_dispatches_every_required_workflow, test_the_lockfile_push_dispatches_the_required_workflows, test_a_fork_run_with_no_pull_requests_resolves_the_pr_from_the_commit, test_the_repair_only_reports_supersession_after_a_successful_lookup, test_the_protection_snapshot_name_does_not_grow_with_the_branch, test_the_triage_workflow_has_no_concurrency_group, test_every_record_change_is_gated_on_the_newest_run, test_the_admin_token_job_checks_out_the_default_branch}`. **Do not put a `concurrency:` group on the triage workflow**: GitHub keeps ONE pending member per group, so a branch-wide group REPLACES a pending run and that completion never gets a disposition; exclusivity must be logical (only the newest run of a workflow on a branch+event changes a record) and the repair a compare-and-swap. See `docs/CI_OUTCOMES.md`.
- **Evidence is a pasted log, never a re-typed summary.** The compliance body's §10 once carried a mutation table that was transcribed from an earlier session instead of captured: it had ellipses, a line number from a scratch file that no longer existed, fabricated prompt lines (`$ autodiscover`), and a "Full transcript" with 53 lines filtered out — under a preamble promising verbatim output. Capture to a file (`... > /tmp/x.log 2>&1`), paste the file, and mark every truncation; if the file is gone, re-run the command instead of paraphrasing it.

## Definition of Done (self-review gate)
Do not declare a task done, commit, push, or open/update a PR until all of the following exist. Put the answers in the PR description (or a `REVIEW.md` on the branch).
1. **Requirement → change → test** mapping for EVERY bullet of the task, not just the headline.
2. **Risk register.** Every decision to accept a risk, or to mark something "pre-existing / out of scope / acceptable / already bounded", with its justification. No silent acceptances — if you decided it in your head, write it down.
3. **What was NOT verified**, explicitly.
4. **Gate evidence:** the exact commands and results (test counts, `clippy --all-targets`, the never-crash lints, release build, `rustfmt`); for any performance-touching change, also the `benches/hot_paths.rs` case and the retained baseline-vs-after table.
5. **No "exhaustive"/"complete"/"perfect"/"verified"** unless the covered matrix and the command/test evidence are listed right there. If a dimension is untested, say "untested".
6. **Concurrency/lifecycle evidence.** For every shared cache/registry/background task changed: an ordering rule, a cancellation path, an early-exit cleanup/restart path, and a deterministic interleaving test (a stress loop does not satisfy this).
7. **Wire-format evidence.** For every binary/wire format changed: a field-by-field table with exact spec sections, an independent spec-based parse test (not the builder's inverse), and every MUST-clause deviation in the risk register.
8. **CI & coverage evidence.** Head-commit CI is green (link) and new-code coverage is reported (tool + %), not only local gates. Check the *check runs* of the exact head (a passing workflow does not cover a failing check that is not required), and confirm no new `SonarCloud Code Analysis` annotation appeared — code-scanning threads auto-close, so enumerating review threads is the only way to see one.
9. **Review triage.** Every review finding is deduplicated by root cause and triaged as fixed / refuted with evidence / duplicate; each thread is resolved only after a reply. A bot summary that only says a human reviewer is needed is not itself a finding. Do not merge with unresolved findings.

Then re-read the **entire `git diff`** and, for each changed function, answer the questions in "Untrusted input & resource bounds", "Concurrency, lifecycle & multi-request invariants" and "General review checklist" above. Passing the test suite alone is not the bar: the adversarial self-review — externalising every "it's fine because …" and computing output-from-input for each transform — is the step that catches resource and correctness gaps.

## Present conventions
- **Every backend blob read passes an explicit cap.** `download_blob` is the
  unbounded primitive; production callers use `download_blob_capped(cap)` /
  `download_blob_range(cap)` and `download_blob_range` checks the budget BEFORE
  extending its buffer. Contact photos (listing, single-card render, targeted
  read, photo-by-address) all use `contacts::contact_photo_cap(cfg)` =
  min(configured `max_attachment_bytes`, `DEFAULT_MAX_ATTACHMENT_BYTES`) — the
  value the MAPI `HasAttachments` indicator classifies against, so the
  advertised and served sets cannot disagree. A single CardDAV vCard RESOURCE
  is read through `carddav::read_body_capped_to` under the client's
  `vcard_body_cap` = `contacts::contact_vcard_body_cap(cfg)` (photo cap × 4/3
  + 1 MiB, so a legitimate max-size photo fits) rather than the 32 MiB listing
  ceiling, on EVERY individual GET: the targeted read, the REPORT branch's
  per-member GET and the fallback listing's per-resource GET (all go through
  `CarddavClient::get_contact_optional`, which also resolves the href with
  `Url::join` per RFC 4918 §9.1 and rejects an off-origin result before
  attaching credentials); the EWS push callback's ack is bounded at
  `MAX_PUSH_RESPONSE_BYTES` (64 KiB) and the OIDC JWKS at `MAX_JWKS_BYTES`
  (1 MiB). CardDAV and CalDAV share ONE typed ceiling error
  (`caldav::CalDavBodyTooLarge`), so a caller can downcast either reader's
  refusal.
- **A body bound needs a boundary test AT the ceiling and one past it.** Every
  `read_body_capped*` / `read_*_bounded` guard is `>` (an exactly-at-ceiling body
  is served) and must be pinned that way — `session_body_at_the_ceiling_*`,
  `upload_ack_at_the_ceiling_*`, `download_body_at_the_ceiling_*`,
  `chunked_download_at_the_ceiling_*`, `carddav_reader_boundary_is_exact_*`,
  `jwks_body_at_the_ceiling_is_fetched`, `push_callback_response_body_is_bounded`
  — because a `>=` mutation silently refuses a legitimate maximum-size response
  and the `4 × ceiling` refusal tests cannot see it. A CHUNKED body needs its own
  at/one-past test (no `Content-Length`, so the streaming accumulator is the
  only guard).
- **`check_credentials` bounds the 2xx session body before decode.** A bare 2xx
  is not proof of valid credentials, and the probe fronts every EAS/EWS request,
  so `read_body_bounded` (typed `ApiResponseTooLarge`) runs BEFORE
  `serde_json::from_slice::<JmapSession>`; an unreadable body is a
  `BackendError` (retryable), never a cached positive.
- **The EWS push 2xx acknowledgement is DELIVERED even when its body is
  unreadable.** The callback already accepted the notification and the batch
  watermark advanced (no replay), so an over-ceiling/truncated ack body is
  bounded, logged and counted as `Delivered` — only an explicit
  `SubscriptionStatus=Unsubscribe` unsubscribes. Counting it as a failure would
  drop a healthy subscription after `PUSH_MAX_CONSECUTIVE_FAILURES`.
- **The CardDAV per-resource GET fallback fails closed.** `404`/`410` means the
  member vanished between PROPFIND and GET (skip, RFC 9110 §15.5.5); any other
  non-2xx or an unreadable body FAILS the listing (`.with_context`, so the typed
  `CalDavBodyTooLarge` stays downcastable) — a listing that silently omits a
  synced contact makes the EAS diff report it as deleted.
- **A response page budget reserves the EXACT envelope, never a percentage.**
  `eas::contacts_sync_reserved_bytes` computes the fixed bytes of the rest of
  the reply (the `Sync` wrapper, this collection's `<Collection>` skeleton with
  a 32-char SyncKey, the echoed mutation `<Responses>` and every collection
  already rendered) and `contacts::contacts_sync_budget` subtracts it. A
  percentage headroom is wrong in both directions: at the 1 KiB ceiling it
  under-reserves (the real envelope is ~452 bytes, so a committed page is then
  refused by the router with a 500 and the committed `contact_map` rows suppress
  the redelivery), at a large one it over-reserves and refuses a command that
  would have fit. Pinned by
  `contacts::contact_test_support::contacts_page_reserves_the_real_envelope_at_the_response_floor`
  (the refusal must come from the envelope: the contact alone fits the ceiling).
- **The Contacts Sync page is bounded by COUNT and BYTES.**
  `contacts::contacts_sync_budget(max_response_bytes, reserved_bytes)` subtracts
  the EXACT fixed envelope (`eas::contacts_sync_reserved_bytes`: the `Sync`
  wrapper, this collection's `<Collection>` skeleton with a 32-char SyncKey, the
  echoed mutation `<Responses>` and every collection already rendered) — never a
  percentage, see the "EXACT envelope" bullet above. The OPTIONAL
  `<MoreAvailable/>` tag is NOT part of that envelope: `diff_contacts` charges it
  only while a change remains UNDELIVERED, so a page that delivers everything is
  not refused for 16 bytes it will never emit
  (`the_more_available_tag_is_charged_only_while_changes_remain`). The fragment
  is plain XML and its WBXML encoding is never larger, so the final body stays
  inside `max_response_bytes`. The router REFUSES an over-ceiling body, and a
  refused reply is never delivered while the page's `contact_map` rows and
  SyncKey are already committed (the diff compares against the map, not the
  client's key) — hence a page that cannot hold even its first command is the
  typed `ContactsPageBudgetExceeded`, never an endless `<MoreAvailable/>`.
  The EAS handler does NOT turn that error into a bare Status 6 when the client
  sent mutations: their receipts were already rendered and the page committed
  nothing, so it answers Status 1 + `<MoreAvailable/>` + the receipts and echoes
  the UNCHANGED SyncKey
  (`contacts_sync_acknowledges_mutations_when_the_page_cannot_fit`) — a Status 6
  there would discard the only acknowledgement those writes ever get.
- **A Contacts mutation's receipt rides on EVERY answer, not just the budget
  one.** The mutations are applied BEFORE the delivery snapshot is read, so ANY
  later failure (a backend listing error, a CardDAV inventory that exceeds its
  read cap, a typed page-budget refusal) must still echo the receipts: a
  dropped `Add` receipt loses the minted ServerId (the retry creates a SECOND
  contact) and a dropped `Change`/`Delete` receipt is an unacknowledged write.
  `Responses` is present whenever the server processed client operations
  ([MS-ASCMD] §2.2.3.154), independent of the collection Status. Only the
  page-budget case promises progress (Status 1 + `<MoreAvailable/>`, key
  unchanged); every other failure is Status 6 + the receipts, the incoming key
  unchanged and NO `<MoreAvailable/>` (a failed page promises nothing)
  (`contacts_sync_acknowledges_mutations_when_the_listing_fails`). The receipts
  are charged against the ceiling first
  (`contacts_receipt_budget_refuses_the_batch_before_any_write`,
  `contacts_receipt_budget_reserves_the_incoming_sync_key`), so this branch is
  only taken when they fit.
- **A Tasks/Notes Sync page is bounded by BYTES before its key commits.**
  `handle_local_content_sync` sizes its `<Commands>` fragment from the EXACT
  envelope (`SYNC_RESPONSE_PREFIX`/`_SUFFIX` + every already-rendered collection
  + this collection's skeleton with the NEW SyncKey + the echoed
  `<Responses>`), and `push_page_item` charges each rendered item PLUS the
  `<MoreAvailable/>` tag while anything remains undelivered. A page that would
  exceed `max_response_bytes` is CLIPPED: the cursor/journal position stops at
  the last delivered row, so the next Sync resumes exactly there. Committing
  first and letting the router veto the body would answer the client's retry
  with Status 3 and force a full resync of a healthy collection
  (`local_content_sync_page_is_byte_bounded_before_it_commits`). A page whose
  FIRST item alone cannot fit commits nothing and answers a fitting Status 6
  with the incoming key — that item is undeliverable at this ceiling, and
  `<MoreAvailable/>` there would spin without progress.
- **A Sync reply refuses to START a collection that cannot fit.**
  `sync_reply_has_room_for_collection` compares the fixed
  `SYNC_RESPONSE_PREFIX`/`_SUFFIX` + every already-rendered fragment +
  `SYNC_COLLECTION_MIN_ENVELOPE_BYTES` (256) against `max_response_bytes`, and a
  collection that does not fit is skipped BEFORE it is processed (its state is
  untouched, so the next Sync re-offers it — [MS-ASCMD] §2.2.3.199 windowing).
  Without it a Contacts page sized against the ceiling could be followed by
  another collection and the router would veto the whole reply after the page
  committed. NOTE the 1 KiB `max_response_bytes()` floor: the envelope alone is
  ~600 bytes, so only a LATER collection can ever be refused.
  **RESIDUAL (documented, NOT fully solved):** the check reserves only a later
  collection's MIN envelope (256 bytes), not its ACTUAL rendered size, and the
  Contacts page is sized without reserving room for later collections. So a
  Contacts page that leaves >= 256 bytes, followed by a later collection whose
  real response exceeds the remaining space, can still push the reply over the
  ceiling AFTER Contacts committed — the router 500s and the client retries the
  same request (the committed `contact_map` rows suppress the Adds). A robust
  fix needs per-collection byte budgets (or a render-then-commit split) for
  EVERY collection type, which is a larger redesign; it is tracked as a residual
  in ROADMAP item 18 (d), not claimed solved.
- **Readiness answers inside ONE overall budget.** `/health/ready` (and the
  `/health` alias) runs several sequential network probes (SMTP TCP connect,
  status-only arbiter probe, calendar-capability lookup). Per-phase deadlines
  let their SUM exceed the shipped 5s healthcheck, so every phase is raced
  against one `READINESS_BUDGET` deadline (4s, headroom to write the answer);
  the capability lookup additionally keeps its own 2s cap via `min(remaining)`.
  Pinned by `main_tests::readiness_shares_one_deadline_across_both_probes` and
  `readiness_status_probe_is_bounded_by_the_overall_budget`.
- **`sqlite_schema.sql` carries ONLY `PRAGMA journal_mode`.** `busy_timeout` and
  `foreign_keys` are PER-CONNECTION: a value in the schema script applies only
  to the connection that executed it and OVERRIDES the configured value there
  (`Storage::connect` sets both through `SqliteConnectOptions` for every pooled
  connection). Do not add them back; pinned by
  `init_schema_does_not_override_the_configured_busy_timeout`.
- **The OAB data-file identity is (version, payload digest).** The manifest
  advertises `oab-<version>-<sha256>.oab` and `serve_data_file_version` requires
  BOTH to match a retained snapshot; a version-only URL would resolve to
  different bytes after a restart (the version is a process-wide counter that
  starts over) and the client would download a body whose `Hash`/`Size` it had
  already validated. Pinned by
  `a_reused_version_with_a_different_digest_is_snapshot_expired` and
  `manifest_and_versioned_data_file_stay_one_snapshot`.
- **`tests/performance_gate.sh` measures the handlers, not the rate limiter.**
  It disables rate limiting (`GATEWAY_RATE_LIMIT_ENABLED=false`) and requires
  every load response to match a PRE-LOAD baseline status per endpoint, so a
  429/401/5xx run fails instead of passing with limiter latencies.
- **A CardDAV listing NEVER omits a member the server could not answer for.**
  `carddav::classify_dav_response` is the ONE classifier for every multistatus
  parse (the primary `addressbook-query` REPORT, the secondary multiget, and
  the PROPFIND fallback inventory): only a RESOURCE-level 404/410 means the
  contact is gone ([MS-OXWSCMD]/RFC 4918 §13.1.2 — a propstat 404 only means the
  PROPERTY is missing), and ANY other non-2xx — including the collection-level
  507 a truncated multistatus carries (RFC 6352 §8.6.2) — fails the listing
  with a typed error. Dropping such a member from a SUCCESSFUL listing is
  indistinguishable from a deleted contact, and the EAS diff then deletes it on
  the device. Hrefs are compared by RESOLVED identity
  (`carddav::href_identity`, RFC 4918 §9.1 lets one resource be spelled
  `a.vcf` or `/dav/card/u/a.vcf`), so the multiget/PROPFIND reconciliation
  cannot list one contact twice under two ServerIds (the id is a hash of the
  href). Pinned by `fallback_listing_fails_closed_on_a_truncated_propfind`,
  `fallback_listing_skips_a_resource_level_gone_member`,
  `fallback_listing_matches_a_report_href_to_its_propfind_spelling`.
- **A Sync reply that CARRIES durable progress is measured BEFORE that progress
  commits.** The email delta, the calendar delta (delivery ledger + prime
  cursor via `commit_ews_calendar_sync`) and the contacts sync (the
  `(server_id, change_key)` cursor) all build the response, check
  `response_body_len` against `max_response_bytes`, and only then persist. A
  refused reply whose state advanced is a page the client never receives: the
  email/calendar retry reports `<t:Update>` for items the client never got (or
  resumes past a prime page), and the contacts cursor carries every contact so
  reducing `MaxChangesReturned` cannot shrink it (that refusal is the PERMANENT
  `ErrorMessageSizeExceeded`, not a retry loop). Pinned by
  `sync_email_folder_items_refuses_an_oversized_page_without_committing_state`,
  `sync_calendar_folder_items_refuses_an_oversized_page_without_committing_state`,
  `sync_contacts_folder_items_refuses_an_oversized_cursor_without_persisting`.
  The Contacts page SHRINKS instead of failing: `MaxChangesReturned` is an upper
  bound, so `build_contacts_sync_page` is retried with a smaller `page_limit`
  and the reply reports `IncludesLastItemInRange=false`; the PERMANENT
  `ErrorMessageSizeExceeded` is reserved for a CURSOR that cannot fit without
  changes (`sync_contacts_folder_items_shrinks_an_oversized_page_instead_of_failing`).
  The EMAIL delta's durable REPLAY is measured too: a replay stored under an
  earlier (larger) ceiling cannot be re-served, and recomputing from the same
  cursor would silently omit its flag-only `<t:Update>`s (the scan baseline
  already advanced), so the handler forces a FULL RESYNC
  (`ErrorInvalidSyncStateData`) and RETAINS the replay for a restored ceiling
  (`sync_email_folder_items_forces_a_resync_for_an_oversized_replay`).
- **A size-limit refusal must FIT the response floor on its own.**
  `validation::guard_response_size` replaces an over-ceiling body with a bare
  HTTP 500, and these refusals exist precisely on paths whose write already
  committed — a 500 there is non-diagnosable and indistinguishable from a
  crash. The SOAP envelope of an `ErrorMessageSizeExceeded` response is ~962
  bytes, so `ews::SIZE_LIMIT_MESSAGE` is a short constant and EVERY size error
  is pinned against the 1024-byte `max_response_bytes()` floor
  (`size_error_responses_fit_the_response_floor`).
- **A committed EWS item mutation is ALWAYS acknowledged.** `ews::item_mutation_ack`
  is the single CreateItem/UpdateItem success renderer for the email and
  calendar paths: it echoes the full item while it fits the response ceiling and
  otherwise the MINIMAL schema-valid item (`ItemId`+`ChangeKey` only — every
  `ItemType` child is `minOccurs="0"`, [MS-OXWSCORE] §2.2.4.24). The write is
  already durable, and a CalDAV `CreateItem` mints a fresh href per attempt, so
  a router-refused acknowledgement would make a retry create a SECOND item; when
  even the minimal item cannot fit the answer is the PERMANENT
  `ErrorMessageSizeExceeded`. Pinned by `item_ack_falls_back_to_the_minimal_item_over_the_ceiling`,
  `item_ack_returns_the_full_item_when_it_fits`,
  `item_ack_reports_a_permanent_size_error_when_even_the_minimal_item_overflows`.
- **A Contacts Sync receipt bound covers BOTH outcomes, and the page reserves
  the key it will ECHO.** `contacts::contacts_mutation_receipt_bound` takes, per
  mutation, the larger of the minted `contact-<32 hex>` id (an `Add` that
  succeeds) and the CLIENT-SUPPLIED id (an `Add` that fails echoes it, and the
  parser accepts it unbounded), because the renderer escapes each id
  independently. The EAS Contacts branch reserves
  `max(CONTACTS_SYNC_KEY_LEN, xml_escape(incoming_key).len())` as the SyncKey
  width: the receipts-only fallback echoes the client's INCOMING key, which the
  Contacts branch accepts far longer than the 32 bytes the gateway mints, so
  sizing the page against 32 bytes let the reply exceed the ceiling AFTER the
  writes committed. Pinned by
  `receipt_bound_covers_the_client_server_id_a_failed_add_echoes`,
  `receipt_bound_covers_the_minted_id_of_a_successful_add`,
  `contacts_receipt_budget_reserves_the_incoming_sync_key`.
- **`tests/performance_gate.sh` alternates its two endpoints by the GLOBAL
  request ordinal** (`index + i * concurrency`), not the worker-local index: with
  `PERF_REQUESTS == PERF_CONCURRENCY` every worker ran a single request at
  `i == 0`, so the whole load hit `/health/live` and Autodiscover saw only its
  baseline probe.
- **A partial EWS `UpdateItem` never renders a template.** The base event is
  loaded by `ews::load_stored_calendar_item`, a tri-state
  (`Loaded`/`Gone`/`Unavailable`): a backend read/parse failure is a retryable
  `ErrorServerBusy` with nothing written, an authoritative
  `jmap::CalendarEventMissing` / `caldav::CalDavResourceMissing` is
  `ErrorItemNotFound`. Rendering a blank `CalendarItem` would erase every field
  the update did not name.
- **WBXML decode namespace rule (src/wbxml.rs)**: a document's ROOT code page
  is its default namespace → tags on the root page expand UNQUALIFIED;
  SWITCH_PAGE-reached tags keep the `Prefix:` form (e.g. `<AirSyncBase:Body>`
  inside a Sync doc rooted on page 0). Regressions guarded by
  `sync_root_page_expands_unqualified_and_switched_pages_prefixed` and the
  ResolveRecipients round-trip tests. Code page 0 names are stored unqualified
  in TAG_TO_NAME; every other page is `Prefix:Local`.
- **WBXML encode prefix rule**: a `Prefix:Tag` element needs its prefix DECLARED
  (`xmlns:AirSyncBase="AirSyncBase:"`) — undeclared prefixes resolve to the
  ambient default namespace and can fail tag lookup. eas.rs response templates
  always declare all namespaces they use. §11 refinements: namespace URIs are
  accepted with OR without the trailing colon (`namespace_uri_to_code_page` —
  [MS-ASWBXML] §3 prints URIs bare); an undeclared CANONICAL prefix
  (`AirSyncBase:`) resolves to its own code page, and unqualified descendants
  fall back to the implicit ROOT code page — so decoded XML (no xmlns)
  re-encodes byte-identically instead of hash-resolving wrong-page
  same-local-name tokens (Body→Email:Body, LastName→GAL:LastName). Pinned by
  `ms_aswbxml_section3_example_roundtrips_byte_exact` (spec's 106-byte §3
  example, encode + decode→re-encode).
- **WBXML byte-array OPAQUE rule (§11, delivered)**: byte-array-typed elements
  ([MS-ASDTYPE] §2.7.1) travel as OPAQUE raw bytes (`0xC3` + mb_u_int32 len +
  bytes); base64 exists ONLY in the in-memory XML form. `is_byte_array_element`
  is the complete spec-declared inventory: (2,0x34) GlobalObjId [deliberate],
  (15,0x20) Search:ConversationId, (16,0x12) GAL:Data, (17,0x1F)
  AirSyncBase:Content, (20,0x18) ItemOperations:ConversationId, (21,0x10)
  ComposeMail:Mime, (22,0x09/0x0A) Email2:ConversationId/Index. String-typed
  base64 bearers (ItemOperations:Data, Contacts:Picture) stay STR_I;
  `wbxml_conformance_byte_array_inventory_matches_specs` grounds each entry in
  the in-repo spec text and asserts set equality.
- **WBXML decode fail-closed (§11, delivered)**: per [MS-ASWBXML] §2.1.3 the
  decoder rejects EXT_I/PI/LITERAL_C, EXT_T, LITERAL_A/EXT, LITERAL_AC tokens,
  tag tokens with the attribute bit, unknown (page, token) pairs, END
  underflow, data after root, truncated/unclosed documents. ENTITY (0x02) and
  STR_T (0x83) remain handled leniently (pre-existing; string table is always
  empty from Exchange). Encode now errors on PI/DOCTYPE (unrepresentable) and
  encodes CDATA content (previously dropped). Conformance suite also includes
  the full-table diff vs [MS-ASWBXML].txt (608/608 both directions,
  NAME_TO_TAG exact inverse) and the pinned 29-token non-16.1 legacy inventory.
- **WBXML encode fail-closed + content aggregation (§11, delivered)**: an
  element's only encodable attributes are namespace declarations — any other
  attribute, malformed/duplicate attributes, and a *used* namespace (prefix or
  default) bound to an unknown URI are hard errors (previously silently
  dropped / hash-fallback); character data outside the document element is
  rejected before and after the root. Element content is aggregated across
  quick-xml's Text/CData/GeneralRef events into exactly ONE token per element
  (STR_I, or one OPAQUE for byte-array elements with interior whitespace
  stripped from the base64, xsd:base64Binary semantics) — encoding per event
  emitted one token per segment and corrupted split byte-array values.
  Pinned by `encode_rejects_non_namespace_attributes`,
  `encode_rejects_declared_unknown_namespace_bindings`,
  `encode_rejects_character_data_outside_document_element`,
  `split_element_content_encodes_as_single_wbxml_token`.
- **WBXML resource bounds + NUL policy + segments (A2, delivered)**:
  `WbxmlLimits` is the whole allocation budget of the expander — nesting depth,
  element count, one string value, the header string table, one OPAQUE value,
  and the total expanded XML. `Wbxml::decode` = `decode_with(DEFAULT)`. The
  output ceiling is enforced BEFORE each copy — `XmlOutput::push_str` for a
  value, `XmlOutput::push_tag` for a whole `<name>`/`</name>` (its pieces are
  atomic, so one claim bounds them and the unchecked appends stay mergeable) —
  so the expanded document never exceeds the limit — and a value whose escaped
  or base64 form is larger than itself claims that exact length first
  (`XmlOutput::push_escaped`/`push_base64`), so no temporary outside the buffer
  is ever built for a value the document cannot hold;
  the input buffer is NOT a bound — 1 MiB of one-byte tag tokens expands to
  tens of MiB. Defaults are `max_depth` 64, `max_elements` 100_000,
  `max_string_len`/`max_opaque_len` 8 MiB, `max_string_table_len` 1 MiB,
  `max_output_bytes` 16 MiB, all far above the 1 MiB EAS ingress cap
  (`eas::MAX_BODY_SIZE`). The EAS request path does NOT use the fixed defaults:
  `eas::decode_request_body` calls `WbxmlLimits::for_request_body(body.len())`,
  because a `SendMail` body is admitted up to the derived attachment ceiling
  (25 MiB * 4/3 + 1 MiB) and a legitimate attachment is one OPAQUE value above
  the 8 MiB per-value default — a fixed limit there would reject a valid send.
  Only the per-value ceilings and the output ceiling are derived: the per-value
  ones rise to the body length, the output one to the larger of the base64 form
  of the body (4/3) and its escaped text form — 5x, CAPPED at 5x the default
  per-value ceiling plus 1 MiB, because a text value larger than that ceiling
  is an attachment, not text. A 34 MiB body of `&` therefore reserves tens of
  MiB, not the 172 MiB an uncapped 5x would allow. The structural ceilings —
  `max_elements`, `max_depth`, `max_string_table_len` — stay at their fixed
  defaults, so a body of one-byte tag tokens still hits the element cap. `NulPolicy` (Strip default, Reject via `encode_with`)
  handles a NUL in a text value, which used to be written verbatim into a
  `STR_I` whose value ends at the first NUL and silently truncate it; OPAQUE
  values are length-prefixed and keep their NULs. `Segments`/`Part` return every
  NUL-free value at or above `SHARED_MIN_LEN` (4096) as a shared `Bytes` instead
  of copying it into the inline buffer; a value WITH NULs shares only its runs
  that reach the threshold, so a long value made of one-byte runs stays inline. `eas::wbxml_body` streams such a document
  from an `http_body::Body` that yields one segment per frame
  (`eas::SegmentBody`), so the payload is never concatenated — and because that
  body still reports an EXACT length, `Content-Length` framing and the router's
  `validation::guard_response_size` ceiling keep working. An inline-only
  document keeps one buffer. The encoder reuses ONE content buffer across
  elements (`write_pending_content`): a value at or above `SHARED_MIN_LEN` gives
  that buffer up to its segment, a byte-array value gives it up too so an
  attachment's base64 text does not stay resident, and the whitespace strip
  before base64 decoding happens in place (`String::retain`) — on a fixture of
  1 MiB of base64 text (768 KiB of attachment bytes) folded at 76 columns with
  CRLF, the strip-and-copy it replaced costs more than half of the TOTAL encode
  (4.9300 ms → 2.0592 ms, §6C of the PR); the difference is the strip plus the
  copy plus the decoder's fast path, not the copy alone. Pinned by
  `decode_limits_bound_depth_elements_and_expansion` (an EMPTY tag counts as a
  level too — the cap is on nesting, not on content),
  `decode_limits_bound_strings_string_table_and_opaque_values`,
  `decode_limits_bound_the_plain_xml_passthrough`,
  `decode_rejects_a_truncated_body`,
  `decode_default_limits_stop_a_hostile_expanding_body`,
  `decode_default_limits_accept_a_maximal_send_mail_request`,
  `request_limits_accept_an_attachment_the_fixed_defaults_refuse`,
  `request_limits_never_tighten_the_defaults`,
  `default_limits_are_the_documented_constant`,
  `encode_strips_nul_from_inline_strings`, `encode_reject_policy_refuses_a_nul`,
  `nul_heavy_shared_values_coalesce_short_runs` (a NUL-separated run shorter
  than `SHARED_MIN_LEN` is copied inline, so a value alternating byte and NUL
  cannot become one segment — and one response frame — per byte),
  `escaped_values_match_the_xml_escaper` (`XmlOutput::push_escaped` must escape
  exactly like `util::xml_escape_text`),
  `request_limits_accept_a_text_body_that_escapes_past_the_default_ceiling`,
  `an_absurd_client_id_is_not_a_ledger_key` / `an_unledgerable_client_id_refuses_the_send`
  (a `ClientId` past `eas::MAX_CLIENT_ID_CHARS` — 40, the MS-ASCMD ComposeMail
  `xs:maxLength` — or past the `MAX_CLIENT_ID_BYTES` ledger backstop REFUSES the
  send with Status 2 rather than running it without an idempotency key),
  `byte_array_values_keep_their_nuls`,
  `large_values_encode_as_shared_segments`, `empty_segments_are_well_formed`,
  the `decode_output_never_exceeds_the_limit` proptest,
  `eas::tests::large_wbxml_responses_stream_their_shared_segments`, and
  `eas::tests::request_body_limits_still_refuse_a_tag_bomb`.
  Cost of the bound, measured A/B on one runner (same binary, same settings):
  `wbxml_codec/decode_64_collections` 15.6 µs -> 17.2 µs (+10%) — the price of
  the per-token ceiling check and the `memchr` scan of each `STR_I`. Do NOT
  put a check between the pieces of one tag: per-piece checking cost +31% on the
  same bench, because it stops the pieces merging into one copy.
- EAS request/response XML parsing uses quick-xml LOCAL names (prefix-agnostic);
  string helpers (`extract_all_tag_blocks`, `extract_first_tag_text`,
  `extract_all_tag_text`) match literal unqualified tag names — safe because
  decode output keeps unqualified names only where they're the document
  default namespace.
- **An EWS operation element is routinely SELF-CLOSED.** `.NET`'s `XmlWriter`
  emits `<m:GetServerTimeZones ReturnFullTimeZoneData="false"/>` for an
  operation with no children, which quick-xml reports as `Event::Empty`, not
  `Event::Start`. `ews::detect_action` matches BOTH (a Start-only scan answered
  400 `ErrorInvalidRequest` for every childless operation before any handler
  ran — found by the A5 load harness). Pinned by
  `ews::tests::detect_action_accepts_a_self_closing_operation_element` and by
  `ews::junk_tests::every_ews_action_is_covered`, which probes every action in
  both the expanded and the self-closed form. When adding an extractor that
  distinguishes "absent" from "present but empty", remember
  `extract_tag_texts` cannot see a self-closing element (`has_empty_element`
  exists for that).
- **A2 live qualification covers cross-account isolation, restart durability and
  outage/recovery.** `tests/stalwart/provision.py` provisions a SECOND account;
  `second_account_cannot_reach_the_first_accounts_data` pins permission
  isolation, and the `STALWART_RESTART_PHASE`-gated
  `restart_phase_*`/`outage_phase_*`/`recovery_phase_*` tests run between the
  workflow's `docker restart`/`stop`/`start` steps (a mailbox must survive a
  restart with the same id; an outage must answer `CredentialCheck::BackendError`,
  never `Invalid`). `tests/performance_gate.sh` drives FOUR endpoints under
  load — `/health/live`, Autodiscover, an authenticated EWS
  `GetServerTimeZones`, and a full authenticated MAPI/HTTP
  `Connect`→`Execute`(`RopGetHierarchyTable`)`→`Disconnect` cycle — and fails
  on any endpoint whose status differs from its pre-load baseline. Assert the
  ROP RETURN VALUE for MAPI work: a ROP-level failure is still HTTP 200. NOTE
  the gateway ACCEPTS an absent `X-Forwarded-Proto` (only an explicit `http`
  is refused), so the gate sends it for production fidelity, not because the
  request would otherwise be rejected. The live suite also mounts the gateway's
  OWN front door against the real backend
  (`eas_folder_sync_prime_lists_the_real_accounts_mailboxes`): every other live
  test drives `JmapClient` directly, so only a handler-level test can catch a
  handler misreading the server's real `Mailbox/query`/`Mailbox/get` answer.
- Context structs to dodge clippy arg limits: `SyncCtx`, `EmailSyncCtx` (state,
  jmap, account_id, username, password, collection_id, state_collection_id,
  window, options, conversation_mode — Copy, destructured with `*ctx`).
- **Body-value opt-in (jmap.rs)**: `get_emails`/`get_email` take a
  `fetch_bodies: bool` mapping to RFC 8621 §4.4.1
  `fetchTextBodyValues`/`fetchHTMLBodyValues` — pass `true` only from callers
  that render body text (Sync delta/ItemOperations Fetch, EWS GetItem/
  SyncFolderItems, MAPI body-stream + cell materialization); metadata-only
  callers (threading headers, push mailboxIds, attachment rosters, submit
  envelope) pass `false`. New callers must pick deliberately, not copy the
  nearest flag.
- **An oversized stored EWS delta replay forces a full resync; it is never
  dropped and recomputed.** The replay is the only exact copy of that page — its
  flag-only `<t:Update>`s came from a rotating keyword scan whose baseline has
  already advanced, so the membership-only `Email/queryChanges` feed cannot
  reproduce them. `handle_sync_email_folder_items` answers
  `ErrorInvalidSyncStateData` (HTTP 200) so the client re-primes with a null
  SyncState (the fresh prime clears the replay), and LEAVES the replay in place
  so a restored `GATEWAY_MAX_RESPONSE_BYTES` can still serve it verbatim.
  Pinned by `sync_email_folder_items_forces_a_resync_for_an_oversized_replay`.
- **The EWS contacts cursor precheck measures the DRAINED cursor.** The
  permanent `ErrorMessageSizeExceeded` is reserved for a cursor that cannot fit
  after every pending change is delivered — exactly the live `current` set
  (`build_contacts_sync_page`'s `next_state` when nothing is truncated).
  Measuring `current ∪ previous` charged the cursor for contacts the page
  DELETES and refused a deliverable page the client could never drain. Pinned by
  `sync_contacts_folder_items_delivers_a_pending_deletion_at_the_ceiling`.
- **A Tasks/Notes mutation batch is bounded by its RECEIPTS before any write.**
  `handle_local_content_sync` computes `task_/note_mutation_receipt_bound` (an
  Add charges the larger of the minted `{task,note}-<32 hex>` id and the
  client-supplied `<ServerId>`, each at its exact `xml_escape` width via
  `email::xml_escaped_len`, which counts a CR as `&#13;`) against the envelope's
  remaining bytes BEFORE applying a mutation; a batch whose receipts
  alone cannot fit is Status 6 with nothing written. Every post-mutation failure
  echoes the receipts through `local_content_failure` — a committed Add's minted
  ServerId and a Change/Delete acknowledgement are never dropped by a page that
  could not fit. Pinned by
  `local_content_sync_refuses_an_oversized_receipt_batch_before_any_write`,
  `local_content_sync_acknowledges_mutations_when_the_page_cannot_fit`,
  `local_content_sync_delta_acknowledges_mutations_when_the_page_cannot_fit`.
- **`email::xml_escaped_len` must mirror `quick_xml::escape::escape` EXACTLY.**
  It charges `&`→5, `<`/`>`→4, `"`/`'`→6 and a CR→`&#13;` (5); every other byte is
  1. Omitting CR under-counted a CR-only value by 5× and let the ExportItems
  pre-render guard admit an allocation past its bound. Pinned by
  `email::tests::xml_escaped_len_matches_xml_escape_output` (the input set
  includes `"a\rb"` and `"\r\r\r"`); re-check it if quick-xml's escape set
  changes.
- **The MAPI permission table walks the COMPLETE hierarchy.**
  `RopGetPermissionsTable` resolves its folder's mailbox through
  `JmapClient::query_all_mailboxes`, not the unpaged `query_mailboxes`: a server
  may clamp `limit` (RFC 8620 §5.5), so the unpaged prefix can omit a valid
  folder (e.g. one `RopCreateFolder` just made) and a miss would answer
  `DiskError` for a live, unshared mailbox. Pinned by
  `permission_table_finds_a_mailbox_outside_the_unpaged_query_prefix`.
- **`/metrics` is unauthenticated and must be denied at the PUBLIC ingress.**
  Loopback-only publishing does not hide it: the Cloudflare tunnel forwards the
  request path unchanged. `cloudflared/config.yml` denies `^/metrics$` for every
  public hostname before its forward rule (a dashboard-managed tunnel needs the
  equivalent path/WAF rule), and `tests/deployment_connectivity.sh` asserts it.

## Sticky Sync options (§10 work, delivered)
- Per-collection `<Options>` ([MS-ASCMD] §2.2.3.125.6) resolve sticky and
  persist per device-collection via storage `get/set_sync_collection_options`
  (scoped key `{collection_id}::{device_id}`), surviving gateway restarts.
- src/eas_sync_options.rs: `EasSyncCollectionOptions`, negotiate_body
  (AllOrNone fall-through, Type chain 2→1), UTF-8-safe truncation, preview;
  tests `parse_outlook_android_option_matrix` pin Outlook Android's recorded
  option matrix; `parse_collection_level_conversation_and_body_part_options`
  covers the spec's collection-level ConversationMode placement.
- Renderers: email `render_jmap_email_as_eas_application_data_with_options`
  (Body + BodyPart per [MS-ASCON]); calendar
  `render_calendar_app_data_with_options` (sync.rs, Body prefix per [MS-ASAIRS]).
- Status codes: Sync invalid key → 3 (re-prime SyncKey 0), FolderSync 9,
  GetItemEstimate 4; ItemOperations Fetch: 2/3/6/14/16/164 per [MS-ASCMD] §2.2.3.177.8.

## ItemOperations/Fetch (§12 work, delivered)
- **Response Fetch child shape** ([MS-ASCMD] §2.2.3.67.1): response `<Fetch>`
  has NO `<Store>` echo; `Status` leads, then the address elements the request
  used — `<AirSyncBase:FileReference>`, or `<AirSync:CollectionId>`+
  `<AirSync:ServerId>`, or `<AirSync:CollectionId>`+`<Search:LongId>` — then
  `<AirSync:Class>` (§2.2.3.27.3: airsync namespace, NOT page 20) and
  `<Properties>`. eas.rs ItemOperations response templates must declare
  xmlns:AirSync="AirSync:" and xmlns:Search="Search:". Bare `<Class>`/
  `<CollectionId>`/`<ServerId>` inside an ItemOperations-rooted (code page 20)
  document resolve to NO [MS-ASWBXML] token → WBXML encode failure → 500; this
  was a live bug for every as_wbxml item fetch until §12.
- `Range` request parse: inclusive `m-n` → half-open window; response echoes the
  AUTHORITATIVE window in `<Range>m-n</Range>` (only when the request had a
  Range) + `<Total>` (whole-item size). Statuses per §2.2.3.177.8: 9/2/8/11/10/
  15/16/3/6/14/17 (17 = window clamped at EOF = partial success).
- Multipart ([MS-ASHTTP] §2.2.1.1.2.5 `MS-ASAcceptMultiPart: T`):
  `multipart_item_operations_response` builds §2.2.1.10.1.1 layout (PartsCount
  u32 LE + PartMetaData{Offset,Length} + parts; part 0 = WBXML, parts 1.. =
  raw bytes). `<Part>n</Part>` replaces attachment `Data` (direct Properties
  child) and the email body's `AirSyncBase:Data` (direct AirSyncBase:Body
  child, per the §4.10.5.2 decoded example).
- `JmapClient::download_blob_range` (jmap.rs): streaming windowed blob fetch
  with typed `BlobFetchError` (InvalidBlobId/NotFound/AccessDenied/Server/
  TooLarge/RangeTooLarge/RangeStartsPastEof), Content-Length short-circuit,
  mid-stream budget abort. `calendar_attachment_outcome` (eas.rs) mirrors it
  for gateway-managed calendar attachments. Budget = `max_attachment_bytes`
  (default 5 MiB, floor 1024).

## Current Roadmap
- Root `ROADMAP.md` (2026-12-05) is the current prioritized gap register. Keep its
  findings and evidence accurate when touching the relevant code.
- Backend contract suites: `tests/stalwart_v1_1_contract.rs` (stub, asserts the
  REQUEST wire shape) and `tests/stalwart_live_contract.rs` (live, gated on
  `STALWART_JMAP_URL`/`_USER`/`_PASS`). `JmapClient::api_call_impl` now fetches
  the session first and enforces `maxMethodCalls` + `maxSizeRequest`
  (oversize → typed `MessageTooLarge`), and every API batch/upload holds a
  permit from `JmapClient::request_permits`
  (`GATEWAY_JMAP_MAX_CONCURRENT_REQUESTS`, default 4). Streaming blob
  DOWNLOADS are deliberately uncapped (a slow attachment download must not
  starve sync) — documented in code.
- OOF and Inbox rules are JMAP (`VacationResponse` singleton / `SieveScript` +
  `Blob`), always with the USER's credentials; `GATEWAY_ADMIN_*` is needed only
  for GAL (NSPI/OAB), where startup WARNs and `/health/ready` sends
  `X-Degraded-Surfaces` (`gal,nspi,oab`) when it is empty. Readiness also names
  `calendar` when there is no calendar backend at all: no `caldav_base` AND a
  JMAP session without `urn:ietf:params:jmap:calendars` (probed through the
  warmed admin session; a probe FAILURE is an outage the arbiter check already
  answers 503, so it is never reported as degradation).
- The `src/jscalendar.rs` bridge uses `calcard` for iCalendar⇄JSCalendar
  conversion and retains custom preservation logic for backend-specific data.

## Session notes
- ROADMAP P0 item 5 (calendar data loss) is COMPLETE and its row documents the
  delivered behavior. Design rule: an EAS calendar attachment is part of ONE
  fail-closed logical mutation. `AttachmentManager::prepare_eas_attachment`
  validates and base64-decodes every add BEFORE the event PUT (malformed/empty/
  oversized → Status 6, no event written), `persist_prepared_attachments`
  writes them BEFORE the item_map/delivery ledger/ClientId completion record
  (failure → retryable Status 5, never Status 1), and the row id is
  `SHA-256(owner, parent ServerId, attachment ClientId)` so a replayed Sync
  UPSERTS instead of duplicating. The Add completion record is written LAST, so
  a replayed Status 1 implies the attachments are durable. Change applies
  deletes then adds before item_map/delivery (both idempotent). Delete commits
  tombstone + journal + item_map + delivery + attachments in ONE transaction
  (`Storage::delete_calendar_item_cascade`; failure → Status 5, rolled back) and
  CalDAV DELETE treats 404 as success (RFC 9110 §9.3.5). The Sync parser now
  reads the spec `<Attachments><Add>`/`<Attachment>`/`<Delete>` shape
  ([MS-ASAIRS] §2.2.2.2/§2.2.2.21) instead of mistaking an attachment
  `Add`/`Delete` for the mutation of the same name; attachment `ClientId` and
  `Content` are parsed; an attachments block that PRECEDES the event fields no
  longer finalizes the mutation early (an attachment `Delete` used to hit the
  finalize path and drop every property parsed after the block). The Sync
  response ECHOES each added attachment
  (`Responses/Add|Change/ApplicationData/Attachments/Attachment{ClientId,
  FileReference}`, [MS-ASAIRS] §2.2.2.7/§2.2.2.14/§2.2.2.24.2) so the client
  learns the reference it needs to delete the attachment later; a completed
  replay recomputes the same `SHA-256(owner, ServerId, ClientId)` reference and
  an attachment-less mutation carries no `ApplicationData`. A server-side
  calendar delete delivered as `<Delete>` also drops the item's attachment rows
  in the `commit_calendar_sync` transaction (previously orphaned). Tests: 8 in
  `src/sync/tests.rs` (incl. failure-injection via dropping
  `calendar_attachment`, replay-no-duplicate, and the response echo) + 4 in
  `src/calendar/parser_tests.rs` + 1 in `src/wbxml/tests.rs` (echo WBXML
  round-trip) + the extended
  `src/storage/tests.rs::commit_calendar_sync_records_deliveries_and_sync_key_atomically`.
  Gate: 1,813 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10 + 8 + 1 + 8 + 1 =
  1,957 green, clippy 0 (`-D warnings`), never-crash lints 0, rustfmt clean on
  touched files, release warning-free.
- ROADMAP P0 item 3 (MAPI/HTTP draft composition) hardening, delivered. Three defects fixed
  on top of the existing staged-compose pipeline, each with regression tests:
  (1) **Bcc fidelity** — Classic Outlook stages Bcc rows, but the MIME must never carry them
  (RFC 5322 §3.6.3: the stored MIME is what the submission sends, so a `Bcc:` header would
  disclose every Bcc address). New `mapi_draft_bcc` table (schema, keyed
  `(owner, draft_id)`) + `Storage::{set,get,delete}_mapi_draft_bcc`; `persist_draft_bcc`
  records them after a confirmed save (best-effort — the save already happened; failing the
  ROP would duplicate the draft) and drops the superseded draft's row; `seed_draft_bcc`
  restores them into the recipient table when a draft is reopened; `RopSubmitMessage` merges
  them into the submission ENVELOPE via `merge_envelope_recipients` BEFORE the
  empty-recipient check (a Bcc-only draft sends) and forgets the row after a confirmed send.
  A failed row READ refuses the send (`DiskError`) instead of silently dropping the Bcc.
  EWS `SendItem` of a MAPI-composed draft does the same: `send_draft_item` reads the row and
  threads it through `send_eas_mime_message`'s new `extra_bcc` parameter
  (`email::merge_envelope_bcc`, deduped) into BOTH branches — the lossless `send_email`
  re-create (`bcc_recipients`) and the raw-MIME relay (`submit_raw_mime` + SMTP
  `all_recipients`) — so a draft sent from another client still reaches its Bcc; a failed
  read is `ErrorServerBusy` before anything is sent. `send_eas_mime_message` is now 8
  arguments and carries the repo's accepted `#[allow(clippy::too_many_arguments)]`.
  (2) **Read-back verification** — `verify_imported_message` now checks subject (trimmed),
  To/Cc ADDRESS SETS (case-insensitive; display names/order normalised), the attachment
  (name, base type, size) multiset and the `cid` of any inline part the backend reports; a
  mismatch destroys the import and answers `DiskError`. Deliberately conservative so a
  normalising backend never fails a legitimate save. The compose-test stub now PARSES the
  MIME it was handed (`mail_parser`) and echoes its subject/to/cc, so the verification is
  exercised against a faithful server instead of a fixed `"Hello"` subject.
  (3) **Write-time memory bounds** — `RopWriteStream` enforces the per-attachment ceiling AND
  the cumulative `GATEWAY_MAPI_MAX_COMPOSE_BYTES` budget on EVERY write (the old checks ran
  only at commit, after the memory was allocated), and `RopSetStreamSize` applies both before
  any allocation. `staged_compose_bytes` counts writable stream buffers + committed attachment
  bytes (`take_dirty_stream_bytes` clears the stream on commit, so nothing is double-counted).
  ROP failure buffers are exactly 6 bytes (§2.2.6.2.2/§2.2.6.3.2) — three older tests asserted
  trailing fields on a FAILURE response and were corrected.
  Tests: 6 new in `src/mapi/compose_tests.rs` (Bcc absent from MIME + recorded per draft,
  restored on reopen, envelope merge/dedupe, altered-subject rollback, write-time per-stream
  cap, session compose budget incl. `RopSetStreamSize`) + the 6-byte failure-buffer test in
  `src/mapi/rops/tests.rs` + `src/email/tests.rs::merge_envelope_bcc_dedupes_case_insensitively`.
  Suite: 1900 green (1756 lib + 56 + 15 + 11 + 10 + 10 + 8 + 8 + 6 + 5 + 3 + 1 + 1 + 10),
  clippy 0 (`-D warnings`), rustfmt clean on all touched files, no
  `unwrap`/`expect`/`panic!` in new non-test code.
- ROADMAP.md item 3 (P0 incomplete mail composition) is COMPLETE and its row
  now documents the delivered behavior. Design rule: JMAP `Email` content is
  immutable (RFC 8621 §4.6 has no patch for the MIME body), so MAPI compose
  STAGES everything on the message handle (`src/mapi/compose.rs`) and commits
  with ONE `Email/import` of the whole RFC 5322 message, then verifies it with
  `Email/get` before acknowledging. `RopCreateMessage` seeds the stage from the
  stored email or an empty draft; `RopSetProperties` stages `PidTagSubject` and
  `PidTagImportance` (an inline `PidTagBody`/`PidTagHtml` VALUE still reports
  NO_SUPPORT — the body is written through the `RopOpenStream`/
  `RopWriteStream` path, which decodes by the tag's type: `PT_UNICODE` streams
  are UTF-16LE, `PT_BINARY`/`PT_STRING8` are UTF-8);
  `RopModifyRecipients`/`RopRemoveAllRecipients`/`RopReadRecipients` keep a
  RowId-keyed recipient table; `RopCreateAttachment`/`RopDeleteAttachment`/`RopSaveChangesAttachment`
  stage/remove/commit attachment bytes (stream or inline property); the
  attachment table and `RopGetPropertiesSpecific` read the stage back; a
  recipient-less draft still serialises (lettre refuses an empty envelope, so a
  `.invalid` Bcc placeholder is added — `Bcc` is never written to the headers);
  inline parts with a `Content-ID` referenced as `cid:` become
  `multipart/related`, everything else `multipart/mixed`. Failure discipline:
  a read-back mismatch destroys the import and answers `DiskError`; a retry
  after a lost import response ADOPTS the existing message by the
  generation-derived `Message-ID` (never a duplicate); a re-save supersedes the
  previous draft; no JMAP client / empty account / expired credentials /
  backend error leave the stage intact (retryable), and the stage is dropped
  with the handle. Budgets: `MAX_COMPOSE_ATTACHMENTS`,
  `MAX_COMPOSE_RECIPIENTS` and the new cumulative
  `GATEWAY_MAPI_MAX_COMPOSE_BYTES` (default 64 MiB, floored at
  `GATEWAY_MAX_ATTACHMENT_BYTES`) all answer `NotEnoughMemory`. Tests:
  `src/mapi/compose_tests.rs` (29 stub-JMAP ROP-chain tests, incl. multiple
  attachments + inline CID, Unicode subject/filename, retry adoption, both
  ceilings, PT_UNICODE body-stream decoding, and a second save re-downloading
  the stored blobs instead of importing an empty part) + the gated live
  `tests/stalwart_live_contract.rs::composed_draft_mime_roundtrip_via_import`.
  NOTE the ROP wire bodies the tests use: `RopSaveChangesAttachment` is
  `RopId·LogonId·ResponseHandleIndex·InputHandleIndex·SaveFlags` (5 bytes,
  a 4-byte body decodes as `InvalidParameter`), `RopGetAttachmentTable` needs
  the trailing `TableFlags` byte, and `RopGetPropertiesSpecific` is
  `PropertySizeLimit(2)·WantUnicode(2)·TagCount(2)·Tags`.
- AUDIT5.MD §2 (EAS folder-management commands) is COMPLETE and its section
  documents the delivered behavior. New module `src/eas_folders.rs` (schema
  v11 `folder_map`) implements `FolderCreate`/`FolderDelete`/`FolderUpdate`
  against Stalwart as the system of record: mail folders → JMAP `Mailbox/set`
  (create/update/destroy, with `onDestroyRemoveEmails` and deepest-first
  subtree destruction), calendar folder (Type 13) →
  CalDAV `MKCALENDAR`/`DELETE`/`PROPPATCH` displayname, persisting the mapping
  in `folder_map` so user-created folders survive restarts and surface in
  `FolderSync`/`GetHierarchy`. Types 14–17 are rejected (Status 10): Type 14
  (Contacts) because CardDAV collection creation is unsupported, and Types
  15/16/17 (Tasks/Journal/Notes) because they map to the gateway's single
  gateway-local Tasks/Notes collections rather than a per-folder backend
  collection. The EAS ServerId of a mail folder is the JMAP mailbox id itself;
  a CalDAV folder's is its
  collection href (kept stable across a rename). An EWS `UpdateFolder` rename
  of an EAS-created mail folder is mirrored into `folder_map` and journaled as
  `folder-update` (no-op when no mapping row exists; a failed mirror write is a
  retryable error, never a silent success). The rename is held to the SAME name
  rules EAS `FolderUpdate` enforces (reserved system name / >64 chars /
  case-insensitive sibling collision) BEFORE the backend is touched, and
  `update_mailbox`'s bool is honoured (mirror only on `Ok(true)`; `Ok(false)` is
  a retryable error). `GetHierarchy` now appends
  user-created folders; the incremental `FolderSync` reports folder-hierarchy
  changes journaled in `change_journal` (`resource_href='folder'`, filtered out
  of the EWS item-delta feed) so a mutation reaches an already-primed client as
  Add/Update/Delete. `GetAttachment` streams the blob through
  `JmapClient::download_blob_range` as the response body + blob Content-Type
  (missing name → Status 2; missing/empty → HTTP 500). `Find` stays the legacy
  GAL/mailbox compatibility shape. Status codes per [MS-ASCMD]
  §2.2.3.177.8/§6.10–§6.19 (1/2/3/4/5/6/10). The EAS and EWS email deltas now
  drive the mailbox-scoped `Email/queryChanges` feed (`filter.inMailbox` +
  the prime's `receivedAt` sort), never the account-wide `Email/changes`, so a
  single collection never receives another folder's mail; a `queryChanges`
  membership feed misses in-place flag edits, so BOTH the EAS and EWS email
  deltas keep a per-collection keyword baseline and diff it as `<Change>`/
  `<t:Update>` — the diff is bounded per delta (a rotating per-collection scan
  position in `email_keyword_scan` walks at most `KEYWORD_SCAN_MAX_PAGES` pages,
  wrapping at the end), so a delta never pays O(mailbox) in JMAP calls. Tests: `src/eas_folders.rs` (a
  combined JMAP+CalDAV axum stub records the exact wire calls; session apiUrl
  must equal the base origin so the client POSTs to `/`, and CalDAV paths are
  percent-encoded by reqwest's Url::join) plus the `src/sync.rs` and `src/eas.rs`
  delta/scoping tests. clippy 0 (`-D warnings`), rustfmt clean on ALL touched
  files, release warning-free.
- AUDIT5.MD §2 PR-review hardening (delivered). `JmapClient::destroy_mailbox`
  returns a typed `MailboxDestroyOutcome` (`Destroyed`/`AlreadyGone`/`Refused`):
  a JMAP method-level `error` and a `Mailbox/set` result with no `destroyed`
  array are hard `Err`s, a `notDestroyed` `notFound` entry is `AlreadyGone`
  (RFC 8620 §5.3 — the desired end state, so an EAS FolderDelete/EWS/MAPI
  subtree retry after a partial delete resumes), and any other `notDestroyed`
  type is `Refused` (the mailbox still exists — the mirror must NOT be pruned,
  else the next reconcile resurrects it). Callers (eas_folders, ews_folder_ops,
  mapi handler) match the typed outcome. `query_all_mailboxes` pages
  `Mailbox/query` at `MAILBOX_QUERY_PAGE` (500) and stops on the requested
  `total` (calculateTotal), NOT a "short page means done" heuristic — a server
  that clamps `limit` below 500 would otherwise truncate the subtree walk.
  MAPI `RopDeleteFolder` ([MS-OXCFOLD] §2.2.1.3) now rejects any
  `DeleteFolderFlags` bit outside 0x01|0x04|0x10 (ecInvalidParam, store
  untouched), accepts 0x10 as a valid no-op bit, and reports
  `PartialCompletion` (new `RopDeleteFolderResponse`, MS-OXCROPS §2.2.4.3.2)
  when it succeeds for only a subset of the subtree. The EAS email delta's
  keyword baseline seeds a row for every delivered `<Add>` (`render_pending_email_op`)
  so a flag edit before the rotating scan reaches the message is still reported
  — a missing row on the scan's first observation is recorded WITHOUT a
  `<Change>` (the Add already carried the current flags; emitting a Change there
  fired for messages the client never received). A scoped folder's delta is the
  account-wide calendar feed, so an event moved OUT of that folder's calendar
  lingers on the device until a client resync; tombstoning the scoped-filtered
  ids is NOT done because `item_map` is owner-global (no collection column) and
  calendar-event hrefs are account-scoped
  (`jmap://calendar/{account}/{id}`), so tombstoning them would delete every
  OTHER calendar's events from the shared rows. The residual is bounded and
  cross-calendar-safe. The EAS `<Add>`/`<Change>` decision and the ETag-change
  filter ARE now scoped: a per-(device,collection) delivery ledger
  (`calendar_delivery_map`, `UNIQUE(owner, scope_id, server_id)`, scope_id = the
  device-scoped `state_collection_id`) records the ETag each SyncKey stream last
  delivered, so a fresh prime emits `<Add>` for every event it delivers even when
  the owner-global `item_map` already holds the row (another device, or another
  calendar holding the same event) and a per-collection edit is reported to every
  collection that holds the event. `item_map` remains the candidate set for the
  owner-level deletion sweep (a delete is an account-level fact). A fresh prime
  (SyncKey 0) clears the scope's ledger; a delta with an EMPTY ledger is NOT
  seeded from `item_map` — a shared ETag would make the scope skip a changed
  event another collection already delivered (the exact bug this ledger fixes),
  so instead every event in the stream's change set is delivered as `<Add>`
  (EAS keys items by ServerId, so an `<Add>` for an item the client already
  holds updates it in place) — the safe upgrade path. A SCOPED collection whose
  stream was never initialized (no `calendar_stream_init` marker — a custom
  calendar created before the ledger existed) answers a NON-ZERO SyncKey with
  Status 3 / SyncKey 0 instead of rendering the delta: with no record of what it
  delivered, a partial delta could never report a vanished event as `<Delete>`,
  so the one-time re-prime is required. An INITIALIZED stream with an empty
  ledger is accepted and continues (re-priming it endlessly would trap the
  client). The Sync response's durable side effects (`item_map` + `change_journal` `op='upsert'` rows, the
  per-scope ledger rows, the emitted `<Delete>`s' removals, the new
  SyncKey/token, the journal watermark) are written in ONE transaction
  (`Storage::commit_calendar_sync`) so the ledger can never advance ahead of the
  SyncKey the client is told — a partial failure rolls back and the retry
  re-delivers identically. The delivery MUST journal the same `op='upsert'` row
  `upsert_item_map` writes, or Ping/GetItemEstimate/EWS `SyncFolderItems` never
  see an event first delivered by another device's EAS Sync. Folder mutations
  journal atomically with the mapping:
  `Storage::upsert_folder_journaled` (folder-add/folder-update) and
  `delete_folders_journaled` write the `folder_map` row(s) AND the
  `change_journal` row(s) in ONE transaction, so a FolderSync success is
  returned only once an already-primed device can learn about the change (the
  old separate `record_hierarchy_change` calls could ack a create/delete whose
  journal row was never written). MAPI
  `RopHardDeleteMessagesAndSubfolders` ([MS-OXCFOLD] §2.2.1.10) removes the
  folder's messages AND its whole descendant subtree (the folder itself
  survives), walking it deepest-first with `onDestroyRemoveEmails` set on every
  child destroy (a child that still holds mail is otherwise refused). The EAS
  keyword baseline's rotating scan holds its position (does not advance past
  the window) when a baseline ROW READ fails — `Storage::get_email_keyword`
  propagates a decode error as `Err` rather than treating it as a missing row,
  so a flag change is never silently swallowed; and the per-delta scan's
  upserts SKIP ids delivered as an `<Add>` this delta, so the Add's fresh seed
  wins over the older scan snapshot (no duplicate flag `<Change>` next delta).
  The overflow branch persists the keyword baseline ONLY once the undelivered
  remainder is durably queued AND the SyncKey write has committed — queue,
  SyncKey, and rendered seeds are written ATOMICALLY in one transaction, so
  a failed write rolls everything back and leaves no seed behind.
  The completing branch's token write is fail-closed: a failed `set_sync_key`
  returns a retryable error and never advances the baseline.
  EWS side of the same discipline: a calendar prime cites
  `max(journal head, prune floor)` (a pruned-out journal reports head 0, below
  the floor, so every later delta would be rejected as stale forever) and fails
  retryably when either read fails; a delta NEVER turns a backend/storage
  failure into a `<t:Delete>` (unparseable CalDAV body after a 200, failed
  `item_map` upsert of the refreshed ETag whose value IS the ChangeKey, failed
  `item_map` lookup all answer `ErrorServerBusy` from the unchanged cursor);
  JMAP calendar update/delete address the account in the stored
  `jmap://calendar/{account}/{id}` href, never the session's primary account;
  and `SyncFolderHierarchy` renders the user-created Type-12 mail folders from
  `folder_map` at prime plus their journaled add/update/delete rows as
  Create/Update/Delete (Type 13 calendar collections are not EWS folders).
  `MarkAsJunk` answers one message per requested item and a rejected id carries
  no `MovedItemIds`.
- AUDIT.md §10 (EAS Sync wire-exactness) is COMPLETE and its section now
  documents the delivered behavior — keep it accurate when touching Sync.
- AUDIT.md §11 (WBXML conformance hardening) is COMPLETE (commit 7b7d242):
  full-table diff test parses exchange_protocols/[MS-ASWBXML].txt at test
  time (608 tokens, both directions, NAME_TO_TAG exact inverse); version
  matrix pins the 29 non-16.1 legacy tokens; byte-array→OPAQUE inventory
  completed + spec-grounded; §3 example byte-exact both directions; decode
  fail-closed per §2.1.3; encode fails on PI/DOCTYPE, encodes CDATA. Suite:
  901 tests green, clippy 0, release build warning-free.
- AUDIT.md §12 (ItemOperations/Fetch attachment correctness) is COMPLETE:
  Range byte-range fetch (both JMAP-blob and gateway-managed calendar
  stores), full §2.2.3.177.8 status table, MS-ASAcceptMultiPart multipart
  delivery, memory-bounded base64 (push_base64) + streaming budget abort,
  §2.2.3.67.1 response-Fetch shape fix (Store echo removed, Status first,
  AirSync-namespace Class/CollectionId/ServerId, Search:LongId echo), and two
  dead attachment.rs renderers removed. Suite: 928 tests green
  (lib 892 + fixtures 22 + snapshots 11 + jmap_calendar_deploy 2 + doc 1),
  clippy 0 warnings, release build warning-free.
- AUDIT.md §13 (MeetingResponse/iMIP integrity) is COMPLETE and its section
  documents the delivered behavior. One RSVP pipeline (meeting/rsvp.rs
  `apply_rsvp`) serves both front doors (EAS MeetingResponse [MS-ASCMD]
  §2.2.1.11 via eas.rs, EWS AcceptItem/TentativelyAcceptItem/DeclineItem via
  ews.rs `handle_meeting_response_object`): organizer self-response rejected
  pre-side-effect (status 2 / ErrorCalendarIsOrganizer*), instance scoping
  per §2.2.3.92.1 (series master vs exception, RECURRENCE-ID REPLY with the
  instance's own times), attendee copy PARTSTAT/ResponseType/X-MS-APPOINTMENT-
  REPLY-TIME write-through with SCHEDULE-AGENT=CLIENT pinning, SMTP delivery
  with the user's own identity, duplicate-RSVP idempotence via the
  `meeting_rsvp` store (schema v9).
- §13 code-review triage COMPLETE (5 substantive findings, all fixed):
  (1) idempotence is revision-aware — the stored row carries the REQUEST
  SEQUENCE it answered; `is_duplicate_rsvp` suppresses only an exact
  (decision, SEQUENCE) repeat, so an organizer reschedule (SEQUENCE bump,
  RFC 5546 §3.2.1.4) re-delivers the same decision; (2) REPLY and COUNTER are
  split SMTP senders (`ItipSendCtx` Copy-context + (ctx, invitation, req)
  signatures) with per-method addressing and a shared `reply_window` helper
  for instance times; the COUNTER is never recorded so a failed COUNTER
  retry re-proposes without a second REPLY; (3) recurrence expansion is
  DST-aware — the event's TZID (chrono-tz) anchors the wall clock (weekly
  09:00 Europe/Berlin → 08:00Z winter, 07:00Z summer; the summer instant is
  accepted), unparseable timezones fail OPEN, and the rrule-iterator scan
  terminates at the first occurrence past the target (rrule's `before()`
  does NOT apply to direct iteration — verified in the 0.14.0 source);
  (4) organizer-bound patching (Sourcery tampering concern) — the stored
  copy is re-read before patching and only patched when its organizer
  matches the REQUEST's (`same_meeting_organizer`, normalized: mailto:
  stripped, case-insensitive), so UID collisions/forged REQUESTs can't
  clobber unrelated events and the decision lands on the copy as it exists
  now; (5) EWS response-object XML is extracted nesting-aware
  (`extract_first_tag_block` in ews.rs) — reply Body and ProposedStart/End
  are read from the AcceptItem/TentativelyAcceptItem/DeclineItem block; the
  old whole-envelope scan matched the SOAP `s:Body` and leaked envelope text
  into the reply email. Storage: `MeetingRsvpRecord<'a>` params struct
  (MeetingStateParams convention) replaces the 8-arg upsert. Suite after
  fixes: 974 green (lib 938 + fixtures 22 + snapshots 11 +
  jmap_calendar_deploy 2 + doc 1), clippy 0, fmt clean on touched files
  (storage.rs, rsvp.rs, ews.rs), release warning-free.
- PR #1969 bot-review triage COMPLETE (commit resolving 31 inline findings:
  28 fixed, 3 refuted with [MS-ASWBXML]/[MS-ASCMD] evidence — HasAttachments
  has no code-page-2 token; per-Fetch `<Options>` parsing is depth-agnostic;
  MIMETruncation can't apply since Type 4 is unreachable). 10 issue comments
  were non-actionable (billing-blocked bots, CI acks, summaries).
- PR #1980 bot-review triage COMPLETE (all 13 comments audited: 10
  non-actionable bots/acks; 3 substantive CodeRabbit findings, all concurred
  with and fixed in commit 0657fb4 on eas-itemoperations-fetch-conformance):
  (1) CWE-770 cumulative per-request content budget in the ItemOperations
  loop — `max_attachment_bytes` now caps the SUM across Fetches (attachment
  windows both modes + multipart email body parts), overflowing Fetch gets
  Item-scoped status 11, remaining Fetches still execute in request order,
  single-Fetch behavior unchanged (per-fetch cap already guarantees it; the
  email-body arm needs the explicit `served > 0` guard since negotiated
  bodies have no per-fetch cap); (2) jmap.rs streamed-total bug — the
  `if total_size.is_none()` in-loop update froze the total at the FIRST
  chunk's end for no-Content-Length responses (wrong `<Total>`); fixed by
  carrying the declared total in `stop_after` and deriving the EOF total via
  `content_length.unwrap_or(position)`; (3) jmap.rs streamed past-EOF range —
  without Content-Length the EOF branch built an INVERTED window (garbage
  `<Range>500-299</Range>`, u64 underflow on empty bodies); fixed by
  rejecting `r.start >= position` with `RangeStartsPastEof` (status 8, same
  semantics as the Content-Length precheck). 3 new tests pin all three:
  `handle_item_operations_attachment_cumulative_budget`,
  `download_blob_range_reports_total_for_multichunk_stream`,
  `download_blob_range_rejects_range_past_eof_without_content_length`.
  Suite after fixes: 931 green (lib 895 + fixtures 22 + snapshots 11 +
  jmap_calendar_deploy 2 + doc 1), clippy 0, fmt clean on touched files,
  release warning-free. No comment replies (resolve via code/push only).
- §14 Timezone fidelity both directions is COMPLETE and its AUDIT.md section
  documents the delivered behavior. Design rule: `timezone.rs::zone_transitions`
  (chrono-tz sampling) is the SINGLE authoritative zone source — it feeds the
  EAS Calendar:Timezone TZI blob, the EWS StartTimeZone/EndTimeZone ids, and
  the synthesised VTIMEZONE. Delivered: 139-zone blob↔IANA→blob round-trip +
  chrono-tz no-offset-drift matrix; name→IANA tiers (registry id → display
  description → fixed-offset LAST; substring heuristic guards short UTC*/GMT*
  tokens); VTIMEZONE STRUCTURAL matching in resolve_ical_tzid (custom TZIDs
  resolve via their block's transitions, EU last-Sunday rules match exactly);
  gap/fold-tolerant naive localization (fold→earlier, gap→pre-transition offset)
  shared by iCalendar and EWS naive values, explicit Z always wins;
  EWS render pairs Id+Name from ONE variant (`windows_variant_for_iana` +
  `iana_to_windows_display_description` — Name is the "(UTC±hh:mm) …" display
  description, never the registry id twice); GetServerTimeZones full matrix
  ([MS-OXWSGTZ] §3.1.4.1.3.3): every variant served, names-only attribute
  form, Ids filter in request order, unknown ids dropped silently.
  Round-trip semantics: Windows zones are COARSER than IANA —
  Europe/Amsterdam renders W. Europe Standard Time and re-parses to
  Europe/Berlin (canonical representative), offset-identical at every
  quarterly sample; instants always preserved. Tests: 9 new (timezone 2,
  calendar 3, sync 1 EAS blob render round-trip, ews 2 render round-trip +
  1 GetServerTimeZones names-only/Ids fixed). Suite: 973 lib + 22 fixtures +
  11 snapshots + 2 deploy + 1 doc, clippy 0, fmt clean on touched files
  (calendar/timezone/sync/ews — eas.rs:2284 remains the pre-existing §10
  exception), release warning-free.
- PR #1985 (§14) review triage COMPLETE (commits 080d7a3 + 7ac61dc, all
  threads replied): 6 inline findings + 1 Zenable outside-diff finding.
  Fixed: (1) fail-closed unknown-zone naive values — parse half
  (`parse_datetime_with_tzid` → None) AND UpdateItem half: `EwsRequestZone`
  tri-state (Absent/Resolved/Unresolved) from `ews_update_request_zone`
  (calendar.rs); `Unresolved` + naive Start/End →
  `EwsUpdateError::TimezoneUnresolved` → ErrorInvalidRequest (200), no field
  applied; both `handle_update_item` branches share
  `parse_request_zone_datetime` (ews_update.rs, pub(crate)); Absent keeps
  Exchange's UTC default, explicit-offset values keep their instant in every
  state. (2) xs:boolean names-only parsing (`is_xs_boolean_false`: false|0
  after trim; roxmltree attribute + lenient literal fallback). (3) gap probe
  ladder 12h→48h (Pacific/Apia 24h date-line skip test). (4) per-property
  TZID via `resolve_property_zone` (flight-style DTSTART;TZID=A +
  DTEND;TZID=B; first-wins `resolved_zone` state removed). (5) EWS Id/Name
  pair from ONE variant (`iana_to_windows_timezone_pair`, both render sites,
  raw-value fallback). Refuted: timezone.rs "mojibake" — bytes are clean
  UTF-8 (E2 80 94 em-dash etc.); the artifact is the review tool decoding
  UTF-8 as cp437. Zone-change extraction fix riding along (7ac61dc): both
  Outlook wire shapes — `<t:StartTimeZone Id="…"/>` ATTRIBUTE form (incl.
  quick-xml Event::Empty for self-closing tags; unescape via
  `normalized_value(XmlVersion::Implicit1_0)`, NOT resolve_xml_reference
  which takes a GeneralRef entity NAME) and `<t:StartTimeZoneId>` element
  form — previously both silently dropped the timezone change.
  Suite after: 986 lib + 22 fixtures + 11 snapshots + 2 deploy + 1 doc,
  clippy 0, fmt clean on touched files, release warning-free.

- §15 Tasks/Notes CalDAV backend mirroring is COMPLETE and its AUDIT.md
  section documents the delivered behavior. Design: Stalwart is the system
  of record — EAS Tasks bridge to VTODO (RFC 5545 §3.6.2), Notes to
  VJOURNAL (§3.6.3), in per-user collections /{cal}/{user}/Tasks/ and
  /{cal}/{user}/Notes/ (MKCALENDAR-ensured). task_map/note_map are a
  mirror/journal cache with caldav_href/etag/uid (PRAGMA-probed ALTER TABLE
  migration for pre-§15 DBs; owner-scoped href/uid indexes;
  set_*_backend_ref bookkeeping writes NO journal event).
  Write-through in apply_task_mutation/apply_note_mutation (tasks.rs, take
  password; routed by backend Some/None + backend_configured): Add PUTs the
  VTODO/VJOURNAL first (ServerId = iCalendar UID, URL-safe filename or uuid)
  and mirrors only after success; Change re-reads the authoritative object,
  patch_component_ics rewrites ONLY the mapped property lines (foreign
  RRULE/ATTENDEE/URL/X-* survive verbatim; DTSTAMP bumped; VALARM rewritten
  as a unit; COMPLETED→NEEDS-ACTION reset on un-complete) and PUTs back with
  If-Match; mirrored Delete deletes the backing resource first. Configured-
  but-unreachable backend FAILS CLOSED (status 6, mirror untouched — no
  divergence, no resurrect/duplicate on reconcile); legacy no-href rows stay
  local and are pushed by reconcile. Reconcile runs on every Tasks/Notes
  Sync (eas.rs handle_local_content_sync, AFTER mutations, BEFORE the
  journal read; gated on !caldav_base.is_empty()): calendar-query REPORT
  (comp-filter, no time-range) imports new/changed (journal upsert), adopts
  moved hrefs by UID (keeps EAS ServerId), tombstones rows whose href
  vanished (remote delete → client-visible Remove), and pushes never-pushed
  rows. Reconcile failure DEGRADES to serving the mirror (warn + Status 1).
  PING backend wake (also §15, delivered): each Ping tick probes the CalDAV
  etag inventory (query_calendar_etags — getetag-only REPORT, no
  calendar-data, no MKCALENDAR) via tasks::backend_inventory_changed +
  inventory_differs (missing etag on either side = NO signal, not a diff —
  prevents a probe/reconcile loop on servers that omit getetag); on
  divergence the Ping runs the SAME reconcile (journals → the per-folder
  journal check in the SAME pass fires Status 2 within one tick). Probe or
  reconcile failure sets backend_probe_disabled for the REST of that Ping
  (journal detection unaffected) — a dead backend is never re-hit per tick
  and the Ping degrades to clean Status 1 at the heartbeat.
  Wire fidelity: X-SGW-* carry the exact EAS wire date strings while
  DTSTART/DUE carry absolute instants; Importance↔PRIORITY 9/5/1 bands;
  Sensitivity↔CLASS with X-PERSONAL; RFC 5545 §3.3.11 escaping both ways;
  75-octet UTF-8-safe folding; REPORT parser canonicalizes hrefs to the same
  path-only form put_event returns. Tests: 18 new tasks.rs (VTODO/VJOURNAL
  round-trips, foreign-property preservation, completed→reset, matrices,
  datetime conversions, escaping, folding, filenames, fail-closed routing
  matrix, legacy-row delete, unconfigured local mode) + 1 eas.rs outage
  resilience test (Sync Status 1 + mirror served with backend down) + Ping
  probe tests (inventory_diff matrix incl. missing-etag semantics ×1,
  backend_inventory_changed fail-closed ×2, eas.rs
  test_ping_tasks_folder_survives_backend_outage_and_fires_on_local_change
  — Phase 1: outage Ping ends Status 1 at the cap; Phase 2: journal change
  after a Sync-set watermark still fires Status 2 naming the Tasks folder).
  NOTE the Ping test pattern: mid-heartbeat writes are MISSED because the
  tick equals the remaining heartbeat (one journal pass per short-heartbeat
  Ping) — to test journal wake deterministically, Sync first (persists the
  watermark), journal the change, THEN ping: the first pass fires.
  Suite: 1009 lib + 22 fixtures + 11 snapshots + 2 deploy + 1 doc, clippy 0,
  fmt clean on touched files (tasks.rs, caldav.rs — eas.rs untouched by fmt
  per the §10 exception), release warning-free.
- §16 Watermark pruning vs. long-offline devices is COMPLETE and its AUDIT.md
  section documents the delivered behavior. Design: `prune_change_journal`
  records the deleted floor per owner in `journal_prune_state` (schema v10,
  monotonic MAX upsert) in the SAME transaction as the DELETE (a committed
  delete with an uncommitted floor would let stale resumes silently miss rows),
  exposed by `pruned_through(owner)`; `journal_window_stale(owner, since)`
  = `since < pruned_through` (a resumer from `since` needs every row `id > since`;
  pruning removed every row `id <= floor`; intact iff `since >= floor`). EVERY
  stale check is fail-closed (`unwrap_or(true)`). Forced resync at the EAS Sync
  front doors: `handle_local_content_sync` (Tasks/Notes) computes the exact
  resume position (continuation cursor `base_seq`, else the `seq:` token, else
  0 — the SAME default the delta branches use for an unreadable token) and,
  running BEFORE client mutations are parsed, returns Sync status 3 + SyncKey 0
  (+ conditionally clears the in-flight window cursor via the CAS
  `clear_local_sync_cursor_if`, matching the scanned `(last_key, base_seq)` so a
  concurrent `SyncKey 0` prime's cursor is never dropped) when stale;
  `incoming_key == "0"` is never rejected. Delivery half: the Ping per-folder
  check treats a stale watermark as a change (`stale || <normal>`) so a
  long-offline device is woken within a tick and its follow-up Sync re-primes.
  GetItemEstimate reports status 4 for a stale window; EWS SyncFolderItems
  returns ErrorInvalidSyncStateData for a CLIENT-SUPPLIED cursor below the
  floor, but a stale GATEWAY-PERSISTED cursor (`ews_sync_state` is outside the
  floor scan, which reads only `seq:`/`journal_seq` in `sync_state`) is NOT
  rejected — rejecting it would spin an unrecoverable re-prime loop — it is
  instead treated as a full SNAPSHOT PRIME that keyset-enumerates the live
  `item_map` (`list_changes_after_server_id`, `server_id` ASC, MaxChangesReturned
  bound) rather than walking the journal; the baseline head is frozen in
  `local_sync_cursor.base_seq` across pages so a mid-prime change is delivered by
  the first delta after the prime completes, a null SyncState mid-prime restarts
  the snapshot, and a supplied cursor continues its keyset window. The calendar
  `perform_sync` needs NO guard: its delta is the backend-snapshot diff vs
  `item_map` (etag), never the client watermark, and its token is often an
  opaque JMAP `query_state` that would make a naive guard fire forever
  (documented in place of a guard). Tests: storage.rs 4 (floor/stale boundary +
  monotonicity, watermark-less prune fabricates no floor, CAS cursor clear,
  keyset live-set enumeration); eas.rs 5 (forced Status 3 + clean re-prime,
  stale-key WITH mutations applies nothing + no `<Responses>`, healthy delta NOT
  forced, Ping stale-wake, GetItemEstimate status 4); ews.rs 1 (client-supplied
  pruned-cursor rejection, null SyncState not rejected, stale persisted cursor
  re-primes). Suite: 1027 lib + 22 fixtures + 11 snapshots + 2 deploy + 1 doc =
  1063 green, clippy 0, fmt clean on ALL touched files, release warning-free.
- §18 Auth-cache warm path + per-request Basic-auth probe SPOF is COMPLETE and
  its AUDIT.md section documents the delivered behavior. Design: the
  per-request Basic-auth probe to Stalwart is the SPOF fronting every EAS/EWS
  request; it is now protected by a four-layer funnel in `auth.rs::warm_verify`
  BEFORE the backend is touched: (1) per-user circuit breaker
  (`auth_backend_failure_threshold` default 5, `auth_backend_max_backoff_secs`
  default 60, `0` DISABLES the breaker — do NOT clamp the cap to ≥1) — after N
  consecutive `BackendUnavailable` a user's circuit opens for an exponentially
  growing capped window and probes are refused with `BackendUnavailable`
  without contacting Stalwart; any `Verified`/`InvalidCredentials` resets it
  (`update_breaker`); (2) in-flight dedup keyed by CREDENTIAL
  (`username:hash(password)`), NOT user — keying by user would suppress the
  §17 start-order race test, which needs two same-user/different-password
  probes genuinely concurrent; a waiter that acquires the mutex re-checks the
  credential cache under the lock; the slot is released on EVERY path
  (`release_inflight`); (3) per-user probe rate cap
  (`auth_probe_min_interval_ms` default 1000) spaces consecutive COLD probes
  only — a cached outcome is never gated; the post-sleep re-check makes the cap
  a dedup barrier, not a redundant-probe generator; (4) the probe itself goes
  through `JmapClient::probe_auth`, whose `session_auth` DashMap caches
  credential outcomes per `username:hash` (positive TTL 300s, negative 30s,
  BackendError NEVER cached; a successful probe evicts the user's other
  credentials via `invalidate_other_session_auth`). Client sharing:
  `AppState::new` builds the JMAP client BEFORE the verifier and passes it to
  `AuthVerifier::new_from_topology`, so probes reuse one HTTP pool + one
  session-auth cache; `AuthVerifier::new` (tests) leaves it None and builds a
  throwaway client per probe. CRITICAL: `AuthVerifier::invalidate_user` MUST
  also call `client.invalidate_user_session_auth(username)` — the verifier
  cache and the shared client cache are separate, and a stale client positive
  would shadow the invalidation for up to 300s. `main.rs::warm_backend_session`
  primes the admin session at startup (never fails startup). Metrics
  (PII-free, label `backend` = jmap/caldav/none):
  `auth_backend_unavailable_total`, `auth_circuit_open_total`. EWS
  `ews_backend_unavailable` now also sends `Retry-After`
  (`eas::AUTH_BACKEND_RETRY_AFTER_SECS`); EAS keeps 503 + Status 111 only for
  ≥14.0 (audit's "status 110" is not a defined retry code; 111 is the retry
  code — see AUDIT.md §18 note). Config knobs wired (env + default + startup
  log) and documented in docker-compose.yml, CLOUDFLARED_SETUP.md.
  Tests: 6 new in src/auth.rs (breaker opens/skips, breaker resets, zero-cap
  disables, concurrent same-credential burst = 1 probe, rate cap spacing,
  invalidate purges shared client cache) + 5 in src/jmap.rs (`probe_auth`
  positive TTL, negative + eviction, backend-error-not-cached, capacity bound,
  injected positive TTL governs expiry) + 3 in src/models.rs (shared client
  present whenever `jmap_base` set even with `email_enabled=false`, email
  accessors stay gated, absent without `jmap_base`) + 2 config env
  tests + EWS Retry-After assertion. Suite: 1079 lib + 2 + 22 + 11 + 1 doc =
  1115 green, clippy 0, rustfmt clean on touched files, release warning-free.
  PR #1996 review triage (Phase 2): `JmapClient::probe_auth`'s session-auth
  cache is now a capacity-bounded moka cache whose positive/negative TTLs are
  injected by `AppState` from `GATEWAY_AUTH_CACHE_TTL_SECS` /
  `..._NEGATIVE_TTL_SECS` / `..._MAX_ENTRIES` (new constructor
  `JmapClient::with_session_auth`), so it can never outlive or grow past the
  verifier cache contract; `AppState::new` builds the shared JMAP auth client
  whenever `jmap_base` is set regardless of `email_enabled` while keeping the
  email accessors gated; the per-user (not global) breaker/rate-cap scope is
  documented in code as a deliberate correctness trade-off.
- §19 SQLite concurrency is COMPLETE and its AUDIT.md section documents the
  delivered behavior. Key lesson: `PRAGMA busy_timeout`/`foreign_keys` in
  sqlite_schema.sql apply ONLY to the connection that ran the schema — they
  are per-connection; `journal_mode=WAL` is the only file-persistent one.
  `Storage::new` now builds the pool via `SqliteConnectOptions`
  (`.journal_mode(Wal)`, `.busy_timeout(5s)`, `.synchronous(Full)`,
  `.foreign_keys(true)`, explicit `POOL_SIZE=10`) so every pooled connection
  carries the semantics. Ping's tick loop is READ-ONLY against SQLite (the
  watermark/key writes live on the Sync completion path,
  `render_delta_collection_xml`), so WAL guarantees Ping never blocks on the
  writer lock — keep it that way when editing eas.rs. Load-test lesson:
  pacing writer loops (1ms/iter like real Sync round-trips) is required —
  a lock-free write busy-loop starves a writer past busy_timeout (SQLite
  grants no writer fairness).
  Tests: per-connection pragma assertion +
  `concurrent_sync_writes_and_ping_reads_never_fail_or_stall` load test
  (production-shaped read/write mix, read monotonicity + exact counts).
- §20 Health readiness vs liveness is COMPLETE and its AUDIT.md section
  documents the delivered behavior. Design: `/health/live` is process-only
  (no dependency touched — never a restart reason); `/health/ready` (+ the
  kept `/health` alias) checks SQLite + the configured auth backend and
  MIRRORS `verify_backend`'s arbiter rules (§17): JMAP configured → JMAP
  is the SOLE arbiter (its outage = 503 even if CalDAV answers — there is
  no "degraded" 200 branch; PR #2000 review caught the mismatch), CalDAV
  only → CalDAV arbiter, no backend → 503. Both endpoints + `/metrics`
  bypass rate limiting via exact-match `is_unmetered_path` (prefix
  collisions stay metered). The readiness JMAP probe reuses the auth
  verifier's shared client: `AuthVerifier::shared_jmap_client` is `pub`
  (was `#[cfg(test)]`) — pub(crate) on a LIB item is invisible to the bin
  crate (main.rs), which is a separate crate. Reuse is OBSERVABLE via
  `JmapClient::health_probe_count` (AtomicU64), or the regression test
  can't catch a fall back to throwaway clients. Dockerfile `HEALTHCHECK`
  and docker-compose.yml curl `/health/ready`; stock Compose only MARKS
  unhealthy (restart: unless-stopped does NOT restart unhealthy
  containers) — the compose file documents this and ships a commented-out
  willfarrell/autoheal block. Tests: 7 in main.rs (in-process 401-stub
  HTTP servers drive the arbiter matrix; bin-crate `mod tests` runs via
  cargo's bin target) + 1 in rate_limit.rs.
- Next likely audit items: §21 secrets hygiene, §22 surface gating.
- AUDIT3.MD (independent Stalwart-vs-gateway audit, live-probed against a real
  Stalwart instance) found THREE P0 contract mismatches that prior in-repo
  audits missed — all are Stalwart wire-contract errors, not logic errors:
  (1) JMAP `CalendarEvent/get`'s `iCalendar` is a **JSCalendar OBJECT**
  (`{"name":"vevent","convertedProperties":{...}}`), NOT an ICS string — any
  event with `convertedProperties`/`properties` returns a dict, and
  `JmapCalendarEvent.i_calendar: Option<String>` (jmap.rs:706) makes
  `serde_json::from_value::<Vec<_>>` fail for the WHOLE list → `.ok()
  .unwrap_or_default()` yields ZERO events. Kills every JMAP calendar read
  (EAS Sync, EWS Find/Get, free/busy, MAPI). Confirmed by live probe (8/17
  events return a dict) and a Rust 1.100.1 repro ("invalid type: map, expected
  a string"). (2) JMAP `CalendarEvent/set` with an ICS `iCalendar` string is
  ACCEPTED but the payload is DISCARDED (empty event stored) — the code's own
  WARNING documents this; the guard (`probe_write_paths`→`ics_round_trip_ok`)
  only runs with GATEWAY_ADMIN_USERNAME/PASSWORD set, which the compose ships
  EMPTY, and `jmap_calendar_write_enabled` defaults TRUE → lossy writes live.
  (3) Stalwart CardDAV lives at `/dav/card/{user}/`, but
  `CarddavClient::addressbook_home` (carddav.rs:68) appends `/carddav/{user}/`
  → every CardDAV op 404s; EWS contacts are CardDAV-ONLY (Find/Create/Update/
  Delete in ews.rs) even though JMAP `ContactCard` works. Also P1: explicit
  `Email/get` ids are capped at 500 (`maxObjectsInGet`, back-refs exempt);
  `CalendarEvent/changes` `hasMoreChanges` ignored in sync.rs; `@etag` is NOT
  a supported JMAP property on Stalwart (etags empty). Compose fixes applied:
  `GATEWAY_MAIL_HOST` must be the public MX host (was `stalwart`, leaked into
  Autodiscover IMAP/SMTP blocks); volume path aligned to
  `/armblock/exchange-gateway-data`; missing log/MAPI env vars documented;
  `.env.example` DELETED (repo contract is compose-inline only). NOTE
  `GATEWAY_CALDAV_USER`/`GATEWAY_CALDAV_PASSWORD` are PHANTOM — referenced
  only in a caldav.rs:44 warning, never read; `GATEWAY_RULE_PROVIDER` is a
  Rust const, not env.
- AUDIT3.MD §1 (JMAP calendar reads always zero events) is COMPLETE and its
  section documents the delivered behavior. Root cause: Stalwart's
  `CalendarEvent/get` `iCalendar` property is a JSCalendar OBJECT
  (`{"convertedProperties":…,"name":"vevent"}`), not an ICS string; the old
  `JmapCalendarEvent.i_calendar: Option<String>` made `from_value::<Vec<_>>`
  fail for the WHOLE list → `.ok().unwrap_or_default()` = zero events.
  Delivered: new dep `calcard = "0.3.14"` (Stalwart's own iCalendar⇄JSCalendar
  lib, Apache-2.0 OR MIT); new module `src/jscalendar.rs`
  (`jscalendar_event_to_ics`) wraps the whole event object as a JSCalendar
  `Group` and converts via calcard — the `iCalendar` fragment alone carries
  only the converted-property MAP, NOT the data, so the whole object must be
  reassembled; JMAP-only properties (`id`/`calendarIds`/`isDraft`/…) are
  stripped or calcard emits `JSPROP;JSPTR=…` junk; participants without a
  `calendarAddress` CANNOT become ATTENDEEs (calcard's exporter asserts in
  debug builds) and are instead pinned to a `PARTICIPANT` component so their
  name/properties survive — the ICS parser (`calendar.rs::parse_event_lines`)
  now skips ALL nested sub-component properties by depth, so a PARTICIPANT's
  `SUMMARY` can never overwrite the event's subject (verified bug, fixed).
  `i_calendar` is now `Option<Value>` + a `raw: Option<Value>` field +
  `to_ics()`; a manual `Deserialize` impl retains `raw` on the public serde
  path; `parse_calendar_event_list` decodes PER ELEMENT (skip+log a bad
  one, never drop the list) and returns the skip count, which
  `query_calendar_events` surfaces as `CalendarEventListResult.unparseable`.
  `CALENDAR_EVENT_PROPERTIES` fixes the requested
  names: `showWithoutTime` (NOT `isAllDay`), `duration` (NOT `end`),
  `locations` (NOT `location`), `recurrenceRule` (NOT `recurrenceRules`) —
  invalid names are silently dropped by Stalwart. All consumers
  (sync initial+delta, ews free/busy+Find/Get, eas free/busy,
  get_calendar_event(s)) call `event.to_ics()`, and conversion/deserialize
  failures PROPAGATE (getters → Err so CalDAV fallback runs; sync delta/initial
  declines to advance the state token, else the skipped event is lost on the
  next delta). Calendar deltas no longer tombstone unchanged events: a
  `CalendarEvent/changes` result is PARTIAL, so `calendar_event_deleted`
  (`sync.rs`) removes a stored event only when the delta is a full snapshot
  (initial sync / CalDAV fallback) or the id is explicitly in `destroyed`.
  Tests: 8 in src/jscalendar.rs
  (incl. an end-to-end `to_ics`→`parse_ics_event` chain test asserting UID/
  subject/description/location/RRULE/DTSTART+DTEND instants, and
  addressless-participant preservation asserting NO subject leakage) + 7 in
  src/jmap.rs (per-element skip + count, `to_ics()` reconstruction,
  `None` without raw, raw retention, single/batch conversion-failure
  propagation, `query_calendar_events` unparseable count) + 1 in src/sync.rs
  (tombstone decision matrix) + 1 in src/calendar.rs (nested sub-component
  properties ignored). Suite:
  1137 lib + 7 + 2 + 22 + 11 + 1 doc, clippy 0 (`-D warnings`), rustfmt clean
  on all touched files, release build warning-free.
  LESSON: the `iCalendar` fragment is NOT the event — it is a
  converted-property map; a faithful ICS needs the full requested property
  list AND the whole-object reassembly. calcard folds at 75 octets (unfold
  before asserting on long lines) and appends `;JSID=<id>` to LOCATION lines.
- AUDIT3.MD §3 (CardDAV base path wrong → EWS contacts dead) is COMPLETE and
  its section documents the delivered behavior. THREE defects, not one:
  (1) `CarddavClient` built `{base}/carddav/{user}/` while Stalwart serves
  CardDAV at `/dav/card/{user}/` — `addressbook_home` now appends just
  `/{user}/` and the base is `…/dav/card`; config derives it via the new pure
  `CarddavClient::derive_base_from_caldav` (PATH-aware: `/dav` → `/dav/card`,
  `/dav/cal` → `/dav/card`, a host literally named `dav…` is never matched);
  compose + CLOUDFLARED_SETUP.md updated to `GATEWAY_CARDDAV_BASE=
  http://stalwart:8080/dav/card`.
  (2) `upsert_contact` conflicted on `(owner, carddav_href)` but the schema's
  unique constraint is `UNIQUE(owner, server_id)` — every contact upsert
  errored, so contacts always returned 0; now `ON CONFLICT(owner, server_id)`
  in a transaction that first drops a stale href row when the deterministic
  ServerId changed (href move / id-scheme change), so exactly one row points
  at each href.
  (3) the EWS Get/Update/Delete dispatchers fell through to the "not in
  calendar item map → JMAP email" path before the `contact-` check, misrouting
  every contact read/update/delete to the email handler; the contact check now
  runs first, and `SyncFolderItems` gained a Contacts branch (it previously
  fell through to the CALENDAR path and returned calendar items) —
  `handle_sync_contacts_folder_items` is a full-snapshot sync keyed on the
  `(server_id, change_key)` pairs carried in an opaque base64 `SyncState`
  (`contact:` + sorted `id:ck` lines): unchanged set = no changes, edit =
  Update, new = Create, vanished = Delete; the returned state reflects exactly
  what was delivered so a truncated page re-delivers the remainder next call.
  JMAP-first contacts everywhere (RFC 9610 `ContactCard/get`/`set` via new
  `JmapClient::get_contact_card` + shared `contacts::{list_contacts_jmap,
  get_contact_vcard_jmap, create_contact_jmap, update_contact_jmap,
  jmap_contacts_available}`), CardDAV as fallback; `AppState::can_read_contacts`
  now true when EITHER client is configured. Contact ServerId is
  `contact-{sha256(href)}` (stable across FindItem calls); ChangeKey prefers
  the backend ETag and falls back to `sha256(vcard)` since Stalwart's JMAP
  exposes no `@etag`. Tests: 3 carddav derivation + 4 contacts stub-JMAP
  integration + 6 ews handlers (incl. SyncFolderItems prime/unchanged/add/
  remove, edit detection, SyncState round-trip). Suite: 1163 lib + 7 + 5 + 22
  + 11 + 1 doc = 1209 green, clippy 0 (`-D warnings`), rustfmt clean on all
  touched files, release build warning-free.
  PR #2033 review hardening (4 findings, all fixed + tested): (a) ONE ServerId
  derivation — `contact_ids` hashed the href but the JMAP/CardDAV create and
  EAS diff-add paths minted `contact-{uuid}`, which the stale-href delete then
  dropped on the first re-list; every producer now uses
  `contacts::contact_server_id`. (b) NO identity churn on backend fallback —
  `fetch_all_contacts` now uses the tri-state `ContactsBackend`
  (`jmap_contacts_backend` + `JmapClient::contacts_capability`, which
  distinguishes a genuine capability miss from a probe ERROR) and returns the
  retryable `ErrorServerBusy` (503) on a JMAP outage instead of publishing a
  CardDAV snapshot whose href-derived ids would Delete+Create the whole set;
  EAS contacts Sync likewise returns status 6. (c) canonical ChangeKey —
  CreateItem now returns `contacts::contact_change_key` like
  Find/Get/SyncFolderItems, and the JMAP create reads the card back and stores
  the SAME etag the read path reports (`jmap_contact_etag` native-or-hash), so
  one unchanged contact has one stable ChangeKey. (d) `update_contact_jmap`
  uses `JmapClient::get_contact_card` (single-id) instead of listing + scanning
  every card. Suite after: 1172 lib + 7 + 5 + 22 + 11 + 1 = 1218 green,
  clippy 0, rustfmt clean on touched files, release warning-free.
- §17 Auth negative-caching and cache-invalidation is COMPLETE and its AUDIT.md
  section documents the delivered behavior. Design: `AuthVerifier` now returns
  a tri-state `AuthOutcome` (Verified / InvalidCredentials / BackendUnavailable)
  instead of a bool — the whole point is that a *backend outage* must never be
  answered with a 401 (which makes Outlook re-prompt for a password).
  `JmapClient::check_credentials` and `CaldavClient::check_credentials` return a
  tri-state `CredentialCheck` (Valid / Invalid on an authoritative 401 /
  BackendError on any other status or transport failure; a CalDAV 403 is a
  non-auth failure, NOT Invalid — it means authenticated-but-forbidden and must
  not return/cache a 401 for a valid password). KEY RULES: (1) a JMAP *backend
  error* short-circuits to BackendUnavailable and does NOT consult CalDAV
  (previously any JMAP error hammered CalDAV for every EAS request — the
  amplification this item exists to kill); when JMAP is configured, CalDAV is
  consulted ONLY after JMAP authoritatively rejects, and a CalDAV backend error
  there cannot undo JMAP's negative; a CalDAV-only deployment (no JMAP) probes
  CalDAV directly as its sole arbiter. (2)
  Only Verified/InvalidCredentials are cached; BackendUnavailable is never
  cached, so the next request re-probes on recovery. A JMAP 2xx whose body is
  not a valid `JmapSession` is a BackendError, never a cached positive. (3)
  positive TTL = `GATEWAY_AUTH_CACHE_TTL_SECS` (floor 30s), negative TTL = NEW
  `GATEWAY_AUTH_CACHE_NEGATIVE_TTL_SECS` (default 30, 0 disables negatives) plus
  a deterministic per-key SHA-256 jitter of ≤25% (`jitter_for`), so a fixed
  password stops being locked out in seconds and concurrent negatives don't
  expire in lockstep. (4) a successful login evicts every other cached
  credential for the same username (`invalidate_other_passwords_for_user`), so
  a changed Stalwart password takes effect on first use; `invalidate_user` is
  the broader explicit form. RACE-SAFE ordering: concurrent verifications for a
  user are ordered by START time via a monotonic ticket (`ticket` atomic;
  `commit_result` / `record_committed_generation` record, per user, the newest
  ticket whose result was committed — a bounded `committed_generation` moka
  cache keyed by username, TTL 1h + capacity; a mutex serializes the
  check-and-commit so two finishers can't both write), so a slower in-flight
  old-password check cannot repopulate the cache after a newer login already
  evicted it. A cancelled verification never commits, so it cannot suppress
  later logins. Front doors: EAS answers a backend outage with
  503 + `Retry-After` (`AUTH_BACKEND_RETRY_AFTER_SECS=12`,
  `service_unavailable_response`) with a `Status` 111 body ONLY for protocol
  version ≥14.0 (`eas_supports_server_error_retry`; [MS-ASCMD] §2.2.3.177.8
  specifies a bare 503 for 2.5/12.0/12.1, which the gateway advertises), EWS
  with a 503 `ErrorServerBusy` SOAP fault (`ews_backend_unavailable`), whose
  faultcode is derived from status in `soap_fault` (5xx → `s:Server`, 4xx →
  `s:Client`) so a backend outage is server-side and does not read as the
  non-retryable `s:Client`; neither sends
  `WWW-Authenticate`. Surfaces that
  only need yes/no (OAB/ECP/NSPI/MAPI/autodiscover-directory, main.rs) keep
  `verify` → bool (BackendUnavailable = false). Config knob is wired in
  config.rs (env + default + startup log) and documented in docker-compose.yml,
  docker-compose.yml, CLOUDFLARED_SETUP.md. Tests: 18 in src/auth.rs (stub
  backend with mutable status + hit counters: positive/negative caching,
  negative expiry, TTL-0, backend-error-not-cached, no-CALDAV-on-5xx, CALDAV
  arbitration, CALDAV-only paths, empty-credential rejection, password-change
  eviction, invalidate_user scope, jitter determinism/spread) + `check_credentials`
  classification matrix in src/jmap.rs (status stub ×401/403/5xx/transport;
  403 is a BackendError, not Invalid) + EAS/EWS front-door 503-vs-401
  integration tests. Suite: 1054 lib + 2 + 22 +
  11 + 1 doc = 1090 green, clippy 0, rustfmt clean on touched files
  (auth/jmap/caldav/ews/eas), release warning-free.
- PR #1989 (§15) review triage COMPLETE: cubic 10 issues + CodeRabbit 3 +
  LlamaPReview 3 substantive, all fixed. Highlights: (1) P0 pre-§15 DB
  migration — the four `idx_{task,note}_map_{href,uid}` indexes are created in
  `init_schema` AFTER the PRAGMA-probed ALTERs (declaring them in
  sqlite_schema.sql aborted schema execution with "no such column" before the
  migration could run); migration test
  `init_schema_migrates_pre_backend_task_note_columns` opens a true pre-§15
  shape and asserts re-init idempotence + surviving legacy rows + indexes.
  (2) `calendar-query` REPORT now REQUIRES 207 (a 2xx-with-no-body parsed as an
  empty inventory would tombstone the whole mirror). (3) `ensure_calendar_collection`
  MKCALENDARs `/Tasks/` (trailing slash, same URI as tasks/notes_collection_href).
  (4) `parse_calendar_query_items` is fail-closed `Result` and decodes XML
  GeneralRefs inside `<href>` (`a&amp;b.ics`); malformed body → reconcile fails
  closed (serves mirror) instead of tombstoning from a truncated list.
  (5) `resolve_resource_url` treats a leading-`/` href as an absolute path on
  the same host (RFC 3986 §4.2) instead of re-joining it under the collection —
  fixes the EAS Change PUT doubling the path (`<collection>/dav/cal/u/Tasks/x.ics`);
  bare leaf filenames still join, absolute URLs pass through. (6) `fold_ical_document`
  no longer `trim_end()`s segments (RFC 5545 §3.1 unfolding restores only
  CRLF+space) — trailing-space values survive the round trip. (7) Ping probe
  per-class failure tracking (`BackendProbe{tasks,notes}_{changed,failed}`) so a
  404 Tasks collection never masks Notes, and the whole probe + each reconcile
  is bounded by the remaining heartbeat via `tokio::select!` on the supersede
  token (supersession cancels in-flight backend work). (8) Add retries
  idempotent by ClientId: the `(ClientId→ServerId)` record is written the
  instant the CalDAV PUT succeeds — BEFORE the mirror upsert — so a mirror
  failure still leaves a replayable identity and the retry does not PUT a
  second resource under a fresh ServerId; the next reconcile adopts the
  orphaned resource by UID (`used_server_ids.insert(uid)`). (9) VTODO
  un-complete preserves a foreign non-COMPLETED STATUS (IN-PROCESS) instead of
  dropping it. (10) AUDIT.md §15 claims narrowed to match code (indexes after
  migration, per-class probe disable, foreign STATUS preserved, missing etag
  suppresses only same-href comparison). Suite: 1017 lib + 22 fixtures + 11
  snapshots + 2 deploy + 1 doc, clippy 0, fmt clean on ALL touched files
  (eas.rs now fully rustfmt'd too), no comment replies (resolve via code/push).
- Toolchain note: rustup components clippy/rustfmt must be installed in a
  fresh container (`rustup component add clippy rustfmt`); project edition is
  2024 (rustfmt needs `--edition 2024` for let-chains). `cargo fmt --check`
  flags eas.rs in the committed tree (pre-existing §10 merge state) — fmt is
  NOT a repo gate; only fmt files you touch.

## §13 MeetingResponse/iMIP integrity (DELIVERED)
- One shared pipeline `meeting::rsvp::apply_rsvp` backs both doors: EAS
  `MeetingResponse` (eas.rs `handle_meeting_response`, 7 params incl.
  `&Wbxml` receiver pattern `Wbxml::new()` in tests) and EWS
  `AcceptItem`/`TentativelyAcceptItem`/`DeclineItem` (ews.rs
  `handle_meeting_response_object`, reached from the CreateItem dispatch by
  `body.contains("<t:AcceptItem")` etc.).
- Order of guards in apply_rsvp: lone-proposed-time → 2; resolve (Email→JMAP
  blob+`extract_meeting_request_ics` requires METHOD:REQUEST + organizer,
  CalendarItem→item_map row then JMAP `jmap://` href or CalDAV read);
  InstanceId-on-email → 2; no-RRULE-with-InstanceId → 146; organizer
  self-response → 2 (+`self_notify_suppressed`, EWS maps to
  ErrorCalendarIsOrganizer{Accept,Decline,Tentative}); instance existence →
  2; duplicate read; local copy update (failure → 3, fatal); iTIP delivery
  (send failed → 3, retry safe); RSVP recorded only AFTER successful send.
- Key helpers: `instance_key_for` (None→"" series, Some(dt)→
  `%Y%m%dT%H%M%SZ`), `instance_exists` (pre-start/EXDATE/deleted-exception
  rejection, `rrule` crate expansion, fail-open `unwrap_or(true)` on
  uninterpretable rules), `patch_instance_response` (exception created when
  absent with `start=Some(instance_id)`, roster inherited from master;
  master roster NEVER rewritten by instance responses),
  `apply_attendee_decision` (case-insensitive normalize_email match;
  unknown responder appended with SCHEDULE-AGENT CLIENT),
  `mark_scheduling_client_side` (RFC 6638 §7.1 pin on ALL attendees).
- Declines never create a copy (Exchange semantics) → `CalendarId` only for
  accept/tentative. COUNTER only when BOTH proposed times present; delivered
  as a second send_imip with `method: Some("COUNTER")`.
- Response WBXML: code page 8 (MeetingResponse root). eas.rs handler tests
  drive `handle_meeting_response` with `&Wbxml::new()` and
  `&SecretString::from(...)` (handler takes refs!). extract_first_tag_text is
  quick-xml LOCAL-name based, so `b"Data"` matches `<AirSyncBase:Data>`.
- EWS error mapping: NotFound→ErrorItemNotFound (200), InvalidItem→
  ErrorInvalidRequest (200), ServerError→ErrorInternalServerError (500),
  all as ResponseClass="Error" ResponseMessages (EWS does NOT use soap:Fault
  for operation errors).
- New tests this item: 7 eas.rs handler tests (incl. full as_wbxml round-trip
  decode of a real response), 4 ews.rs handler tests (needs meeting_test_state
  harness: `Config{jmap_base: "http://127.0.0.1:1", email_enabled: true,
  hmac_secret: 32×'a', ..Default}`, AppState::new(cfg, Arc(storage)) — jmap
  client is auto-created when email_enabled && jmap_base set), 1 storage.rs
  idempotence-store test. Suite: 964 green (928 lib + 22 fixtures + 11
  snapshots + 2 jmap_calendar_deploy + 1 doc), clippy 0, fmt clean on
  rsvp.rs/message.rs/ews.rs/storage.rs (eas.rs pre-existing exception).

- MAPI receive-folder writes are ONE statement each
  (`INSERT … SELECT … WHERE (SELECT COUNT(*) …) < cap ON CONFLICT …`), so the
  cap check and the write share a write lock: a deferred count-then-insert
  made concurrent seeding fail with `SQLITE_BUSY_SNAPSHOT`. The upload-state
  map is bounded by the `SyncState::VALID_TAGS` whitelist (the four
  [MS-OXCFXICS] §2.2.1.1.1–§2.2.1.1.4 state properties), so even a
  zero-length `Begin` (which inserts an EMPTY entry the byte budget cannot
  see) can add at most four nodes.
- MAPI LongTermID conversion is PURE ARITHMETIC, with no mapping table: an
  ObjectId is `REPLID(16) · GlobalCounter(48)` ([MS-OXCDATA] §2.2.1.3.1) and a
  LongTermId is `DatabaseGuid(16) · GlobalCounter(48) · Pad(2)`, so
  `RopLongTermIdFromId` keeps the counter and swaps in the mailbox's replica
  GUID, and `RopIdFromLongTermId` swaps in `store::REPLID`
  ([MS-OXCSTOR] §3.2.5.8/§3.2.5.9). `object_id_from_parts` puts the ReplicaId
  in the FIRST two wire bytes (little-endian) and the GlobalCounter big-endian
  after it; `gid_from_object_id` reads from byte 2. There is no
  `mapi_long_term_id` table (dropped in schema v19).

- PR #2046 (`eas-folder-management-and-mailbox-scoped-email-sync`) review
  triage COMPLETE: 4 substantive findings, all concurred with and fixed
  (no comment replies). (A/§2-l) `render_pending_email_op` is now
  `anyhow::Result<(String, Option<String>)>` and fail-closed: a transient
  `Email/get` error on a queued created/changed op and a failed
  keyword-baseline seed for a delivered `<Add>` both propagate, so the delta
  does NOT acknowledge the window or consume the op (no token advance, no
  overflow queue, no baseline write); the old code rendered empty on a fetch
  error (treated as a vanished item → silent loss) and only logged a failed
  seed (→ stale client flags). (B/§2-k) the email delta's mailbox-role
  resolution no longer flattens a `Mailbox/query` failure with `.ok()` to
  `None` (which cleared the stored query state and answered an empty success
  window, losing every change during the outage): the error propagates as
  Status 6 with the token untouched; a genuinely mailbox-less role is
  `Ok(empty)` and still scopes to nothing. (C/§2-j) `FolderCreate` rejects a
  missing/non-numeric `<Type>` (required, [MS-ASCMD] §2.2.3.186.2) as Status
  10 instead of defaulting to 12, and `is_creatable_folder_type` (1/12/13)
  gates `create_folder` so an unrecognised numeric Type no longer falls
  through `backend_for_type` to JMAP and creates a mail mailbox. Tests: 2
  eas_folders (`create_rejects_unrecognised_folder_types`,
  `creatable_folder_types_match_spec`) + 4 eas
  (`test_folder_create_rejects_missing_or_malformed_type`,
  `test_email_sync_mailbox_resolution_failure_preserves_token`,
  `test_email_delta_fetch_error_fails_closed_not_vanished`,
  `test_email_delta_add_seed_failure_fails_closed`). Suite: 1314 lib + 7 + 5
  + 22 + 11 + 1 doc = 1360 green, clippy 0, fmt clean on touched files.
  NOTE the §19 `storage::tests::concurrent_sync_writes_and_ping_reads_never_fail_or_stall`
  load test is timing-sensitive under a fully parallel `cargo test` (a
  "database is locked" panic is possible); it passes reliably in isolation
  and is unrelated to this change.

- PR #2046 round-6 review triage (comments posted after `80d00df1`) COMPLETE:
  10 comments audited = 8 distinct findings (7 substantive + 1 doc) + 2
  duplicate pairs (chatgpt-codex-connector re-reported two cubic findings).
  5 substantive findings concurred with and fixed, 2 refuted with evidence,
  1 doc finding fixed. No comment replies (resolve via code/push only).
  (F/I) EWS email delta now FAILS CLOSED when `set_ews_sync_state` fails
  (`ErrorServerBusy`, 503) instead of logging-and-continuing, so the
  flag-scan baseline/position are never advanced past a token that was not
  durably stored (a membership-only `Email/queryChanges` retry cannot
  rediscover a flag-only `<t:Update>`). (B/J) the flag `<t:Update>` loop is now
  bounded by `MaxChangesReturned`: the scan gets the remaining budget
  (`max_changes - membership_ops`) and, when spent, HOLDS its rotating position
  and sets the new `KeywordScanOutcome.deferred`, which makes the EWS response
  report `IncludesLastItemInRange=false` so the client syncs again (the EAS
  delta passes `None` — its overflow queue windows the excess instead).
  (D) an overlap Update (`created`+`destroyed`) now seeds its flag baseline so
  a bounded scan that never reaches the id cannot later re-emit the delivered
  flag change. (C) `mirror_ews_folder_rename` uses the NEW targeted
  `Storage::update_folder_journaled` (writes ONLY `display_name` on the
  EXISTING row, `Ok(false)` when the mapping vanished → fail-closed) so a
  concurrent `FolderDelete` is not resurrected and the pre-round-trip snapshot
  cannot revert a concurrent parent move. (G) `handle_move_folder` mirrors the
  reparent into `folder_map` via `eas_parent_id_for_mailbox` (system mailbox →
  distinguished id, user folder → its own mailbox id, unknown → leave
  untouched) so a later rename's sibling check validates the real parent; a
  backend `Mailbox/set` that reports no update is now a retryable error.
  REFUTED with evidence: (cubic #4560928440) the EWS flag baseline is NOT
  device-scoped — EWS `SyncFolderItems` carries no stream identifier on the
  wire and the pre-existing `ews_sync_state` cursor is already one-per-folder,
  so the baseline is no more shared than the cursor it advances (single-EWS-
  client-per-mailbox is the supported deployment; documented in AUDIT5);
  (cubic #4560928460) the initial-prime full baseline capture is an intentional
  one-time cost for flag-edit fidelity (a bounded capture would lose a flag
  edit made before the scan reaches the message; documented in AUDIT5).
  (cubic #4560928475) AUDIT5's clipped-window text clarified: only the
  scan-derived baseline/position are held; a delivered `<Add>`/`<Create>`
  seeds its own row at delivery time — staged and committed ATOMICALLY with
  the acknowledged window (queue + SyncKey + seeds in one transaction), so
  a failed token write rolls everything back and leaves no seed behind.
  (`eas::tests::test_email_keyword_scan_defers_excess_changes_and_holds_position`,
  `ews::tests::sync_email_folder_items_defers_flag_changes_beyond_max_changes`,
  `ews::tests::sync_email_folder_items_fails_closed_when_state_write_fails`,
  `ews_folder_ops::tests::move_folder_mirrors_parent_into_eas_folder_map`,
  `storage::tests::update_folder_journaled_is_targeted_and_never_resurrects`).
  Suite: 1347 lib + 7 + 5 + 22 + 11 + 1 doc = 1393 green, clippy 0, fmt clean
  on touched files, release warning-free.

- ROADMAP P0 item 4 (silent mutation loss — FastTransfer upload) is COMPLETE and
  its row documents the delivered behavior. Design rule: a MAPI upload must
  either apply EVERY mutation to Stalwart or fail BEFORE the ROP is
  acknowledged — `RopFastTransferDestinationPutBuffer` answers Success only
  after `mapi::fxics_apply::apply_fasttransfer_upload` confirmed each
  create/change/delete/move (and a failed message's last successful write is
  compensated back to the pre-upload value), a failure keeps the stream staged
  (`FxDestinationState::RetryPending`) for a verbatim replay, and an empty
  buffer finalises an empty stream cleanly (nothing to lose). The SOURCE-STREAM
  roots are chosen from the configure's `SourceOperation` (`messageList` =
  CopyMessages, `messageContent` = CopyProperties, `folderContent` = Folder
  CopyTo); `CopyFolder`/`topFolder` (a folder create) is refused at CONFIGURE
  time per §3.2.5.8.2.1. `PR_MESSAGE_FLAGS` maps `$seen` from `mfRead` ONLY
  ([MS-OXCMSG] §2.2.1.6) — never `mfUnsent`/`mfSubmitted`, which would flip an
  untouched draft to read. Refused rather than guessed: IDSET meta-properties
  (`MetaTagIdset*`), `MetaTagNewFXFolder`, `MetaTagFXDelProp`, an undecodable
  folder-id cell, an untranslatable body/recipient set, and a create without a
  gateway `PR_MID`. A retried stream whose first attempt already moved a
  message is idempotent (destination enumerated; move counted as applied).
  Wire discipline: the classic `0x54` PutBuffer response keeps 2-byte
  `InProgressCount`/`TotalStepCount` while the Extended `0x9D` widens BOTH to 4
  bytes (§2.2.12.2.2 vs §2.2.12.3.2); `RopSynchronizationConfigure` decodes the
  real §2.2.13.1.1 body (the `RopFastTransferSourceCopy*` grammar left the
  restriction packet in the cursor and desynchronised every FOLLOWING ROP in
  the Execute chain) and seeds an EMPTY destination buffer; each
  `RopSynchronizationImport*` body is parsed with its exact §2.2.13.2–§2.2.13.6
  grammar before answering `NoSupport` (the old `take_remaining()` swallowed
  the rest of the chain, silently dropping the mutations those ROPs carried).
  Tests: `src/mapi/fxics_apply_tests.rs` (53) +
  `mapi::handler::tests::{put_buffer_fails_closed_and_keeps_the_stream_staged_for_retry,
  put_buffer_response_carries_the_full_progress_tail,
  put_buffer_extended_is_dispatched_like_the_classic_rop,
  synchronization_configure_consumes_its_whole_body_and_leaves_the_chain_aligned,
  synchronization_imports_consume_their_bodies_and_keep_the_chain_aligned}`.
  Suite: 1800 lib + 56 + 15 + 11 + 10 + 10 + 10 + 8 + 8 + 6 + 5 + 3 + 1 + 1 doc
  = 1944 green, clippy 0 (`-D warnings`, only the pre-existing unused-`headers`
  manifest warning), rustfmt clean on touched files, no
  `unwrap`/`expect`/`panic!` in new non-test code.

- ROADMAP P0 item 6 (mailbox content loss) is COMPLETE and its row documents
  the delivered behavior. Design rule: the MAPI mail contents table is a
  LAZILY PAGED view over JMAP `Email/query`, never a bounded snapshot.
  `fetch_email_rows` is gone. `RopGetContentsTable` fetches only the first
  `GATEWAY_MAPI_CONTENTS_PAGE_SIZE` (default 256) page and exposes the
  authoritative `total` (JMAP `calculateTotal`) in the ROP response;
  `RopQueryRows` calls `ensure_table_window` for exactly the requested
  `[cursor, cursor+RowCount)` window, capping one request at
  `MAPI_QUERY_ROWS_MAX` (1,024) rows ([MS-OXCTABL] §2.2.5.4.1 makes
  `RowCount` a maximum, so serving fewer is legal and the client asks
  again). Sequential pages continue from the RFC 8620 §5.5
  `anchor`+`anchorOffset: 1` (the last delivered id), so a concurrent
  insert/delete above the window cannot shift a numeric offset and
  skip/duplicate a message; an `anchorNotFound` result falls back to the
  numeric frontier just before the deleted anchor and the window is
  de-duplicated by row id (`HashSet<u64>`). The window is bounded at
  `page_size*4+page_size`, so memory does not grow with the folder.
  FAIL-CLOSED: a hierarchy `Mailbox/query` failure, a first-page
  `Email/query` failure, or an inconsistent page (a `total: 0` with rows,
  or ids lost between `Email/query` and `Email/get`) answers `DiskError`
  (6-byte `RopErrorResponse`), never an empty/partial table; a page-N
  `RopQueryRows` failure answers the 6-byte `DiskError` envelope with no
  rows and the cursor UNCHANGED, so the retry resumes the same page. A
  non-table handle answers `NoSupport` for `RopSetColumns`/`RopQueryRows`. Full-table ROPs
  (`Restrict`, `SortTable`, `FindRow`, `ResetTable`, `CreateBookmark`,
  `QueryPosition`, `SeekRowBookmark`, the four `FastTransfer` sources)
  call `drain_table_source`; a backend failure is a typed error and a
  folder above `GATEWAY_MAPI_MAX_CONTENTS_ROWS` (default 10,000) answers
  `NotEnoughMemory`, never truncation. Lazy paging is NOT bounded by that
  ceiling. `drain_table_source` recomputes `total` via `filtered_indices`
  for the ACTIVE restriction; `RopResetTable` restores `rows.len()`;
  `SeekRowBookmark` matches the low 32 bits `CreateBookmark` stores.
  `RopQueryRows` borrows `column_set`/`parent_backend_id` in place (no
  per-request clone) on the hot path. Table ROP wire fidelity: `RopSeekRow`
  decodes `Origin`+`RowCount`+`WantRowMovedCount` and its success buffer
  carries `HasSoughtLess`+`RowsSought` (§2.2.5.8.2); `RopSeekRowBookmark`
  decodes the `BookmarkSize`-prefixed bookmark and `WantRowMovedCount` and
  emits `RowNoLongerVisible`+`HasSoughtLess`+`RowsSought` (§2.2.5.9.2);
  `RopFindRow` and `RopFreeBookmark` decode their `BookmarkSize`-prefixed
  tail. Previously a 4-byte bare bookmark / missing trailing byte
  desynchronised every following ROP in the Execute chain. Tests: 18 in
  `src/mapi/handler/tests.rs` (stub JMAP with mutable pages, per-call
  failure injection and insert/delete mutations): open failure is
  `DiskError`, page-N failure is the 6-byte `DiskError` envelope and the
  retry resumes, hierarchy failure is `DiskError`, inconsistent zero
  total is `DiskError`, 10,000/10,001/100,001-row folders page
  completely with the DEFAULT 10,000 drain ceiling (every row exactly
  once), concurrent insert+delete during paging delivers every
  pre-existing message exactly once, Restrict drain failure is typed,
  Restrict over the ceiling is `NotEnoughMemory`, QueryRows `Origin` is
  END on the final page and CURRENT before it, NoAdvance keeps the
  cursor, a non-table handle answers `NoSupport` for both QueryRows and
  SetColumns, a bookmark round-trips across a paged window
  (unknown -> `RowNoLongerVisible`), and a Calendar/Contacts contents
  table answers `DiskError` on a backend outage instead of an empty
  folder, and the attachment table answers `DiskError` when the account
  lookup fails (not "no attachments"); 4 in `src/mapi/rops/tests.rs` pin
  the four table wire bodies. The MAPI wire contract test now mounts real
  `Mailbox/query`+`Mailbox/get` mocks (it previously passed only because
  the swallowed error left the two synthetic Calendar/Contacts rows).
  Suite: 1832 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10 + 8 + 1 + 8
  + 1 doc = 1976 green, clippy 0 (`-D warnings`, only the pre-existing
  unused-`headers` manifest warning), never-crash lints 0, rustfmt clean
  on all touched files, no new crate dependency.

- ROADMAP P0 item 9 (background-task leak) is COMPLETE and its row documents
  the delivered behavior. Design rule: a notification sink that requests
  `NewMail` OWNS an RAII lease on the mailbox's JMAP EventSource monitor
  (`jmap_push::MonitorLease`), so dropping the sink releases exactly one
  registry reference — `RopRelease` (`unregister`), `Disconnect`
  (`SessionManager::remove` -> `NotificationRegistry::clear_session`), idle
  expiry (`sweep_idle`), and a replaced registration all release it, and panic
  unwinding cannot bypass cleanup. `PushMonitorRegistry::acquire` is the
  lease-returning form of `ensure_email_monitor`; `NotificationRegistry::unregister_returning`
  and the separate release in `RopRelease` were removed. `PushMonitorRegistry::live_task_count`
  (incremented at spawn, decremented after `run` returns) proves the task and
  its `SecretString` are gone, not merely cancelled. `release_email_monitor`
  decrements AND removes under one DashMap shard lock (`remove_if`), so a
  concurrent `ensure` cannot have its monitor removed by another sink's last
  release (the old fetch_sub-then-remove window silently stalled NewMail);
  `run`'s initial account/state resolution is cancellation-aware so a
  released task exits promptly on a slow backend. Tests: 4 in
  `src/mapi/session/tests.rs` (RopRelease/session-remove/idle-sweep/replaced
  sink; the first waits for `live_task_count == 0`) + 1 in
  `src/mapi/handler/tests.rs::disconnect_releases_push_monitor_and_credentials`
  (end-to-end `RopRegisterNotification` then `Disconnect`) + 1 concurrency
  stress in `src/jmap_push/tests.rs`. NOTE the monitor
  tests point at `http://127.0.0.1:1`; the registry entry is what leaks, so
  `monitor_count` is the assertion (the task itself exits fast on connection
  refused).
- ROADMAP P0 item 10 (GAL corruption risk) is COMPLETE and its row documents
  the delivered behavior. Design rule: a directory OUTAGE must never be
  serialised as a valid empty OAB. `oab::OabCache` (on `AppState`, global
  because the GAL is global) holds the last COMPLETE snapshot; a directory
  error, a self-reported unavailable directory, or a truncated read serves
  that snapshot unchanged (same `ContentVersion`/ETag) or, with no snapshot
  yet, answers `503` + `Retry-After: 300` with NO `WWW-Authenticate`. The
  version comes from a process-wide monotonic clock and advances only when an
  ADOPTED complete snapshot's bytes differ (deterministic smtp/rdn/display
  sort + constant header serial), so an unchanged GAL is byte-identical and
  Outlook gets a 304. `MAX_OAB_CONTACTS` is now 10,000 (the backend's
  `directory::MAX_ACCOUNTS`) AND enforced by the gateway itself (a directory
  that forgets `is_truncated` cannot bypass it); a truncated view is refused
  (`OabError::DirectoryTooLarge`, 503) instead of published. A bounded count
  does NOT bound the bytes, so an allocation-free pre-clone guard
  (`contacts_payload_size`) and a post-build check (`oab_payload_size`)
  enforce `MAX_OAB_BYTES` (64 MiB) with checked arithmetic BEFORE any payload
  allocation; an oversized snapshot serves last-known-good or 503. A `None`
  directory serves a stable empty book (or the last known-good book if one
  was ever adopted). `build_oab_payload` is gone; `resolve_from_directory` is
  the pure, testable core. Tests: 13 in `src/oab/tests.rs` (outage-without-cache,
  unavailable directory, empty vs failed, truncated refusal, 6,000-recipient
  support, last-known-good stable version/ETag through outage+truncation,
  version changes only on a changed set, no-directory stable empty, 10,000
  served / 10,001 refused, payload at the ceiling / one byte under, oversized
  field refused before build, pre-clone size accuracy, duplicate rows). Reused
  `parking_lot::Mutex`/`Bytes`; no new dependency.

- ROADMAP P1 item 11 (MAPI feature completeness) — final ROP sweep, delivered.
  A BINARY `ContentRestriction` compares bytes (`content_match` → linear-time
  `memchr::memmem::find` `bytes_contains`): [MS-OXCDATA] §2.12.4.1 says `FuzzyLevelLow` "applies to
  both binary and string properties", so FULLSTRING/PREFIX/SUBSTRING work on
  `PtypBinary` cells; the high-word modifiers stay string-only. Pinned by
  `content_restriction_matches_binary_values` +
  `binary_substring_scan_handles_overlaps_and_misses`.
  Post-HEAD audit (9e7a908) hardening: stream data is a shared
  `Arc<parking_lot::RwLock<Vec<u8>>>` so `RopCloneStream` satisfies
  [MS-OXCPRPT] §3.2.5.24 ("changes made to the stream in one Stream object MUST
  be immediately visible in the other") with per-handle cursors; bookmark and
  collapse-state row resolution go through the ACTIVE view
  (`table_cursor_row_index`: raw rows when unrestricted, filtered rows when a
  restriction is set) so a restricted table pins the visible message;
  `RopGetReceiveFolder` seeds the §3.2.3 Inbox defaults BEFORE the parent-class
  walk (after an exact-class hit), so `IPM.Note` cannot resolve to a client's
  `""` registration; `Storage::reserve_replica_gids` is an upsert
  (`ON CONFLICT … DO UPDATE`); the
  receive-folder cap is enforced on the seeding path too.
  `RopGetLocalReplicaIds` (0x7F) reserves a monotonic 6-byte GID range under the
  user's `ReplGuid` (batch cap `MAX_GID_BATCH` → `NotEnoughMemory`) so repeated
  calls never overlap; `RopSetLocalReplicaMidsetDeleted` (0x93) answers
  `NoSupport` because §3.2.5.9.4.8 requires the server to add the ranges to a
  deleted-item list the gateway does not maintain — acknowledging would be a
  false success (the "client GIDs are never reused" guarantee holds
  independently: ids are minted from JMAP);
  `RopOptionsData` (0x6F) answers the spec's EMPTY options block
  (`Reserved=0x01`, `OptionsInfoSize=0`, `HelpFileSize=0`) and consumes a
  NUL-terminated `AddressType` (bounded at 256 bytes) + `WantWin32`;
  `RopTellVersion` (0x86) consumes `Version(6)` and acks with the bare
  6-byte envelope. `RopGet/SetMessageStatus` (0x1F/0x20) enforce
  `ecNullObject` (new `RopErrorCode::NullObject` = 0x000004B9, a plain 32-bit
  code, NOT an HRESULT) when the input handle is not a Folder
  ([MS-OXCMSG] §3.2.5.8/§3.2.5.9); Set echoes the PRE-request flags
  (§2.2.3.8.2). `PidTagMessageStatus` (§2.2.1.8 in this revision) has only
  `msRemoteDownload`/`msInConflict`/`msRemoteDelete` — remote-store signals a
  store-owning gateway holds at 0; read/unread is PR_MESSAGE_FLAGS, never this
  ROP (the old comment claiming mask bit 0x0001 toggles `$seen` was wrong).
  `RopSetMessageReadFlag` success now emits the §2.2.6.11.2
  `LogonId`+`ClientData(24)` tail when `ReadStatusChanged != 0` (the tail is
  tied to the flag, not to the store type) and stops at `ReturnValue` on
  failure. Two spec-table conformance tests pin the inventory:
  `mapi::rops::tests::rop_ids_match_the_spec_table` parses the vendored
  [MS-OXCROPS] id table at test time (constant value + derived name both ways;
  0x9D accepted via its §2.2.12.3 section although the table says Reserved) and
  `every_client_rop_is_dispatched_by_its_own_nibble` asserts each dispatch arm
  lives in the dispatcher for its own high nibble and every client-to-server
  spec ROP is dispatched — it caught `RopOptionsData` initially wired into
  nibble 7. `RopCopyToStream` (0x3A) carries
  `ReadByteCount`/`WrittenByteCount` on every return except the
  null-destination (`0x00000503`) buffer, which is `DestHandleIndex(4)` + two
  zero counts — a six-byte envelope would leave the client reading the next
  ROP as the counts. Suite: 1955 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10
  + 8 + 1 + 8 + 1 doc = 2099 green, clippy 0 (`-D warnings`, only the
  pre-existing unused-`headers` manifest warning), never-crash lints 0,
  rustfmt clean on all touched files.

## Session notes — MAPI receive-folder durability + store-wide spooler locks (2026-12-11)
- The receive-folder table is now MAILBOX state, not session state:
  `mapi_receive_folder` (owner-scoped, case-folded class key, explicit class,
  folder id, FILETIME) is written before the ROP is acknowledged and loaded
  on every access, so a registration survives a reconnect AND a gateway
  restart. The §3.2.3 defaults ("" / "IPM" / "Report.IPM" → Inbox, "IPC" →
  Root) are seeded on demand; the table MUST carry all of them, so a failed
  read or an unresolvable Inbox is `DiskError`, never an incomplete table.
  `RopSetReceiveFolder` validates the class grammar (§2.2.1.2.1), refuses to
  re-point `IPM`/`Report.IPM` (`AccessDenied`), refuses ""+zero FID
  (`GenericError`), validates the FID against the mailbox's own folders
  (`NotFound`), and treats a zero FID as the §3.2.5.3 row DELETE. Every table
  row carries the three §2.2.1.4.2 values in order (`PidTagFolderId`,
  `PidTagMessageClass` PtypString8, `PidTagLastModificationTime`) — a missing
  third value makes the client read the next row's flag byte as the FILETIME.
  A row persisted by a build whose ObjectId layout put the `ReplicaId` in the
  HIGH half cannot resolve against this build's ids ([MS-OXCDATA] §2.2.1.3.1:
  `ReplicaId(2 LE) · GlobalCounter(6 BE)`), so the refresh DROPS it (warn) and
  the seed path REPLACES it with the §3.2.3 default — otherwise
  `RopGetReceiveFolder` would answer an id `RopOpenFolder` rejects
  (`is_current_folder_id_layout`, pinned by
  `stale_object_id_layout_receive_folder_row_is_dropped_and_reseeded`).
- `RopSpoolerLockMessage` (§3.3.5.6) is STORE-WIDE: `SessionManager` owns
  `message_id → owning session`; another client's `lstLock` answers
  `ecNotInQueue` (0x80040601, new `RopErrorCode::NotInQueue`), unlock/finished
  release only for the owner, and a lock is dropped when its session is
  removed (`Disconnect`) or swept for idleness.
- Review hardening (PR #2119): success-only response tails are gated on
  `ReturnValue == Success` in `RopOpenMessage`, `RopReloadCachedInformation`,
  `RopCreateFolder` and `RopGetLocalReplicaIds` (an error buffer that appends
  the tail makes the client read the next chained ROP as payload);
  `RopGetLocalReplicaIds` allocates from a DURABLE per-mailbox counter
  (`mapi_gid_counter`) in ONE `INSERT … ON CONFLICT(owner) DO UPDATE … RETURNING`
  statement (no read-then-CAS: a deferred read upgraded a stale WAL snapshot
  and surfaced `SQLITE_BUSY_SNAPSHOT` as `DiskError`), so neither a concurrent
  reservation nor a gateway restart can re-issue a range the client already
  holds; a storage-less deployment falls back to a process-local counter
  seeded from a random 48-bit epoch (overlap then only PROBABILISTIC — an
  absolute no-reuse guarantee needs the durable store, which production
  always wires); the `RopReadRecipients` regression test now parses the one-byte
  `RowCount` and each framed `ReadRecipientRow` (the old test locked in a
  two-byte count); the no-replicate delete test asserts the JMAP patch the
  delete actually issues on a SAVED message; the compose stub implements
  `Email/set` `update` (echoing `updated`, per RFC 8621 §5.3) so property
  deletes are exercised for real.
- Suite: 1943 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10 + 8 + 1 + 8 + 1
  doc = 2087 green, clippy 0 (`-D warnings`, only the pre-existing
  unused-`headers` manifest warning), never-crash lints 0, rustfmt clean on
  all touched files, release build warning-free.

## PR #2119 review triage — Execute budget + wire hardening (2026-12-12)
- An Execute chain is bounded at `MAX_EXECUTE_RESPONSE_BYTES` (8 MiB).
  `RopContext::budget` is checked BEFORE dispatching the next ROP and before
  encoding a property response; an over-budget property ROP answers
  `NotEnoughMemory`, and the chain-level stop uses the
  `RopBufferTooSmall` tail (`RopId · SizeNeeded(2)`, [MS-OXCROPS]
  §2.2.15.1.1). `SizeNeeded` is reported as the conservative upper bound
  `u16::MAX` (the exact deferred output size is unknowable without executing
  the deferred ROPs, and the 8 MiB budget exceeds a u16); `RequestBuffers` is
  the INTACT unexecuted input suffix (the chain reserves it up front and rejects
  a body too large to continue intact). The bound
  is per-CHAIN plus per-chunked-ROP (see the accepted risk below): one
  non-chunked table/state encoder can still exceed it in a single response.
- Property ROP responses are bounded BEFORE allocation:
  `PropertyValue::encoded_size` mirrors every encoder cap and
  `estimated_property_response_bytes` sums the tagged values;
  `RopGetPropertiesSpecific`/`All` refuse a response past the remaining
  budget. `RopGetPropertiesAll`'s `PropertyValueCount` is the number of
  values ACTUALLY encoded, not the requested tag count (a short cell vector
  desynchronised the client).
- `RopCopyToStream` refuses a same-handle copy (`src_idx == dest_idx`) with
  `InvalidParameter` before either cursor moves: the source read advances the
  same cursor the destination write would use, so the validated extent would
  not be the written extent. Copies between distinct handles (including
  clones with independent cursors) still work.
- The chain-level budget stop is pinned by
  `execute_chain_defers_the_unexecuted_suffix_at_the_budget`: `RopReadStream`
  advances the stream cursor, so the test proves the deferred ROP did NOT run
  (cursor == bytes served), that the tail carries exactly the unexecuted input
  bytes, and that replaying them continues at the served offset.
  `execute_chain_stops_at_the_aggregate_response_budget` parses the payload
  RESPONSE BY RESPONSE (one response per chained ROP, each exactly consumed).
- Accepted risk (documented, not silent): the aggregate bound stops the chain
  before the next ROP and the chunked ROPs (`ReadStream`/`GetBuffer`/
  `ReadRecipients`/`QueryRows`) and property ROPs clamp to the remaining
  budget, but a SINGLE table/state encoder that is not chunked (hierarchy
  rows, receive-folder table, transfer-state stream) can still encode more
  than 8 MiB in one response — it is bounded by the user's own folder/mailbox
  count, and fixing it needs per-encoder truncation semantics.
- `RopSetSearchCriteria` treats a STOP-only request (empty `RestrictionData`
  and `FolderIds` + the STOP flag) as a transition: with criteria already set
  it returns `Success` without touching the flags or the retained snapshot, so
  a completed dynamic population keeps its results ([MS-OXCFOLD] §3.2.5.4); a
  STOP that accompanies new criteria still cancels that initial population.
- `replace_receive_folders_if_unchanged` does NOT bump
  `receive_folders_generation` on adoption (only a client mutation does);
  ordering between concurrent refreshes and seed-adoptions is carried by a
  monotonic START ticket (`begin_receive_folder_refresh` ->
  `receive_folders_last_adopted_seq`): a read that STARTED earlier is refused
  even when it finishes later, so completion order cannot decide which
  snapshot wins. `set_receive_folder_if_unchanged` (the seed path) also adopts
  WITHOUT bumping the generation, so an earlier seed cannot invalidate a
  later-started refresh. A `SetReceiveFolder` mutation bumps the generation,
  so an in-flight refresh cannot resurrect the previous folder id.
- Restriction wire: `FuzzyLevel` is TWO 16-bit words (`FuzzyLevelLow`,
  `FuzzyLevelHigh`) and `PropertyRestriction`/`ContentRestriction` carry a
  `TaggedValue`; `RopGetSearchCriteria` honours `UseUnicode`
  (`encode_in_encoding`).
- `RopLongTermIdFromId` validates the ObjectId's REPLID (`store::REPLID` only;
  zero/foreign → `NotFound`) before encoding; `RopIdFromLongTermId` validates
  the GUID. Both directions are pure conversions with no mapping table.
- Suite on `118271f`: 1992 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10 + 8
  + 1 + 8 + 1 doc = 2136 green; clippy `--all-targets -D warnings` 0,
  never-crash lints 0, release warning-free, rustfmt clean. CI run 48992595850
  green.
- Post-`dba9262` doc/comment audit round: every claim in this section was
  re-checked against the code. Corrected: the receive-folder refresh rule (a
  monotonic START ticket, not "first completion wins"), the Execute budget
  wording (a per-chain bound plus chunked-ROP clamps, with the non-chunked
  single-encoder risk now in the accepted-risk list), the search-folder scope
  mapping (unknown FID dropped; recursive Root expands to every top-level
  mailbox), `SizeNeeded` (a conservative `u16::MAX` upper bound), and the stale
  `gid_seed` zero-pattern assertion (the seed starts at the 2^47 client-half
  base, never at 1). New regression test
  `execute_chain_defers_the_unexecuted_suffix_at_the_budget` proves the
  deferred ROP did not run and that the replayed suffix resumes at the served
  offset. Suite: 2016 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10 + 8 + 1
  + 8 + 1 doc = 2160 green; clippy `--all-targets -D warnings` 0, never-crash
  lints 0, release warning-free, rustfmt clean on touched files.
- Post-`09a226b` review round: ROADMAP item 11 corrected where it disagreed
  with the code — `TransportNewMail` answers `NoSupport` (it does not
  acknowledge the hint), `ExpandRow`/`CollapseRow` answer
  `NoSupport`/`NotFound` (not `Success` with zero rows), a session search
  folder is `NotFound` for `SetReceiveFolder`, the `state` `propValue` DOES
  carry a 4-byte length (§2.2.4.1.5 / §2.2.1.1.2 — `push_state_property`,
  unlike a download `propValue`), and
  `metadata_rops_answer_truthfully_and_stay_aligned` sends one probe per
  `Execute`. A receive-folder row persisted under the pre-`object_id_from_parts`
  layout is dropped and re-seeded (see the receive-folder bullet above). Suite:
  2017 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10 + 8 + 1 + 8 + 1 doc =
  2161 green; clippy `--all-targets -D warnings` 0, never-crash lints 0,
  release warning-free, rustfmt clean on touched files.
- PR #2119 review round after `459e94e` (2026-12-13) — 8 findings concurred
  and fixed, 2 refuted, plus the earlier round's hardening. Delivered:
  (1) `SRestriction::encode_in_encoding` now returns the typed
  `RestrictionEncodeError` (was `Result<(), ()>`, a `clippy::result_unit_err`
  warning) so `RopGetSearchCriteria` can map the ASCII-representability refusal
  to `InvalidParameter` without a unit error. (2) `take_dirty_stream_bytes`
  no longer TAKES the shared `Arc` buffer: it snapshots the bytes and clears
  `is_dirty` on EVERY handle sharing that `Arc`, so a `RopCloneStream` clone
  keeps the committed bytes ([MS-OXCPRPT] §3.2.5.24) and is not re-committed;
  the old `data.take()` detached one handle and emptied the shared buffer,
  leaving the clone with stale data a later write would commit as if the
  destination client authored it (`committing_a_dirty_stream_keeps_the_shared_buffer_for_clones`).
  (3) `prepare_attachments` bounds the SUM of the prepared base64 payloads at
  `max_body_bytes` (the HTTP request-body ceiling), not only each attachment
  (`prepared_attachment_batch_is_bounded_by_the_request_budget`). (4) The
  `GetProperties{All,Specific}` budget preflight and by-reference encoding of
  repeated tags, (5) the `QueryRows` Execute-budget row clamp, (6) the
  `row_id`-scoped calendar `PR_MID`/`PR_ENTRYID`, and (7) the linear-time
  `bytes_contains` are the earlier round's work (see the ROADMAP item 11
  "Review hardening" note). REFUTED with evidence: "search folders re-list and
  re-read each folder" — `run_search_folder` lists mailboxes ONCE per criteria
  generation and caches the match set in the per-session `SearchFolder`
  handle's `snapshot` (re-opens reuse it), and "two clients share one search
  folder so one client's STOP clears the other's results" — `Handle::SearchFolder`
  lives in the per-session handle table, so it cannot be shared across
  sessions. Gate: 2178 green (2034 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11
  + 10 + 8 + 1 + 8 + 1 doc), clippy `--all-targets -D warnings` 0, never-crash
  lints 0, rustfmt clean on all touched files.
- PR #2119 review round after `2b27a16` (2026-12-13) — every comment posted
  after that commit (44 inline threads, including outside-diff findings) was
  read against the source and deduplicated by root cause; 18 were concurred
  and fixed (most already landed in `2b27a16`), 2 deferred with a documented
  risk, 1 refuted, and the test-only hardening deferred with rationale.
  Delivered this round: (1) an `Execute` chain now reserves the WHOLE
  unexecuted input suffix up front and rejects a body too large to continue
  intact with transport code 9 BEFORE any ROP runs (a mid-ROP truncation could
  drop complete ROPs or end inside a write) —
  `execute_rejects_a_body_too_large_to_continue_intact`; (2) CalDAV gained
  `MAX_CALDAV_BODY_BYTES` + typed `CalDavBodyTooLarge`, and
  `query_calendar_components` falls back to the etag-only inventory +
  per-resource GETs when a `calendar-query` REPORT's aggregate `calendar-data`
  overflows the cap, so a large Tasks/Notes collection reconciles instead of
  failing forever (`caldav_body_too_large_is_a_typed_downcastable_error`,
  `etag_only_multistatus_parses_without_calendar_data`); (3) `absolute_url`
  refuses a href outside the configured base origin (scheme/host/port) BEFORE
  attaching the user's Basic credentials, and `query_events`/
  `report_calendar_query` route through it (`absolute_url_rejects_a_foreign_origin`
  + the updated `resolve_resource_url_treats_leading_slash_href_as_absolute_path`);
  (4) `RopDeleteFolder`/`RopHardDeleteMessagesAndSubfolders` prune every
  receive-folder registration that pointed into the deleted subtree
  (`Storage::delete_mapi_receive_folders_in`), so `RopGetReceiveFolder`
  normally returns no destination `RopOpenFolder` cannot resolve
  (`delete_mapi_receive_folders_in_drops_only_matching_targets`). RESIDUAL
  (documented, not "never"): the prune is atomic per delete but NOT globally
  retry-completable — if the mailbox destroy succeeds and the receive-folder
  prune then fails, an identical `RopDeleteFolder` retry resolves the target as
  `NotFound` BEFORE it reaches the prune, so the stale registration can survive
  until a later folder delete or a reseed touches it. Also
  strengthened `receive_folder_cap_refuses_one_past_the_limit` (the over-cap
  READ is a typed `DiskError`) and `open_folder_resolves_a_client_search_folder_fid`
  (two search folders, the requested one opened). DEFERRED (risk register):
  spooler-lock queue membership (the gateway has no spooler queue to validate
  against) and `GetOwningServers` ESSDN for a missing public FID (no
  public-folder replicas). REFUTED: `SetMessageStatus` "should apply the
  masked change" — §2.2.1.8 defines only remote-store bits, which a
  store-owning gateway holds at 0. Gate: 2189 green (2045 lib + 56 + 3 + 10
  + 6 + 5 + 10 + 15 + 11 + 10 + 8 + 1 + 8 + 1 doc), clippy `--all-targets
  -D warnings` 0, never-crash lints 0, release build 0 warnings, rustfmt clean
  on all touched files.

## PR #2119 review triage — post-`2b27a16` round 2 (2026-12-13)
- A categorized `RopSortTable` (`CategoryCount`/`ExpandedCount` != 0) is
  rejected `NoSupport` BEFORE `bump_table_generation`/`sort_rows`, so a sort
  the gateway cannot make expandable never reorders or dirties the table
  (`sort_table_rejects_a_categorized_sort`).
- `RopFastTransferSourceCopyMessages` rejects `MessageIdCount == 0` with
  `InvalidParameter` ([MS-OXCFXICS] §2.2.3.1.1.3.1: "MUST be greater than
  zero"); the old "empty = all messages in the view" was a spec violation and
  is gone (`fast_transfer_source_copy_messages_rejects_an_empty_selection`;
  the two existing tests now send a real MID).
- `RopPublicFolderIsGhosted` answers `NotFound` on a NON-private (public
  folder) logon — the FID is not in the (nonexistent) public container — and
  `IsGhosted=0` only on a private logon (`metadata_rops_answer_truthfully_and_stay_aligned`).
- `RecipientRow` strings truncate at an embedded NUL ([MS-OXCDATA] §2.8.3.2)
  (`recipient_row_strings_truncate_at_an_embedded_nul`).
- A MAPI `FL_IGNORECASE` predicate whose value is NON-ASCII becomes `ST_ERROR`
  (Sieve's `i;ascii-casemap` folds only ASCII, so it would select a different
  set); ASCII values still translate (`non_ascii_ignore_case_is_refused`).
- Seed adoption (`set_receive_folder_if_unchanged`) no longer bumps
  `receive_folders_generation`; the generation tracks CLIENT mutations only,
  so an earlier seed cannot invalidate a later-started refresh
  (`a_seed_adoption_does_not_invalidate_a_later_refresh`).
- A stored GID counter BELOW the client half (bit 47 clear) is corruption: the
  reservation is a storage error (not `Exhausted`) and the counter is left
  untouched (`corrupt_gid_counter_below_the_client_half_is_refused`).
- A Tasks/Notes reconcile targeted GET that FAILS (not 404) propagates, so a
  partial reconcile is never acknowledged and the row is not deleted
  (`reconcile_tasks_fails_closed_when_a_resource_get_fails`).
- A discovery href rejected for a FOREIGN origin is still counted as SEEN (so
  destructive reconciliation retains the folder) but never confirmed
  (`rejected_foreign_href_is_seen_but_not_confirmed`).
- A split `Email/get` retry whose `list` is missing/malformed is an error, not
  an empty batch (`email_get_list_decode_fails_closed`; decode moved into
  `decode_email_get_list`).
- `RopQueryRows` whose FIRST row alone exceeds the remaining Execute budget is
  `NotEnoughMemory` with the cursor UNCHANGED, never a truncated response that
  drops the ROP-continuation suffix (`query_rows_rejects_a_first_row_larger_than_the_budget`).
- `RopFastTransferSourceGetBuffer` reserves its FULL 15-byte fixed header, so a
  15-byte budget yields a 15-byte header and zero data
  (`get_buffer_reserves_its_full_fifteen_byte_header`).
- Doc corrections: `SizeNeeded` is reported as `u16::MAX` (not a computed
  saturated total) and `replace_receive_folders_if_unchanged` does NOT bump the
  generation on adoption (AGENTS.md + ROADMAP item 11).
- Refuted: GetBuffer header-does-not-fit (a 15-byte budget cannot fit any ROP;
  the chain must stop), sorting-before-filtering (correct output; perf-only),
  GetOwningServers-for-a-folder (single store), and the "silent deletion" framing
  of the reconcile GET (the old `continue` retained the row; the fix upgrades it
  to fail-closed propagation).

## PR #2119 review triage — post-`2bd755c` round 2 (2026-12-13)
CodeRabbit's 21 actionable comments on head `2bd755c` (1 review body, 0 new
inline) audited; every finding triaged. Delivered:
- **Sieve `require` scanner** (`rules.rs::take_require_extensions`): recognizes
  declarations ONLY in top-level code — a single left-to-right pass tracks
  multi-line `text:` strings, `/* */` block comments and `#` comments, so a
  `require`-looking line inside a vacation reply or comment is preserved
  verbatim and never merged into the top-level declaration (no per-line
  `contains(';')` rescan). Tests: `require_inside_a_multiline_string_is_preserved`,
  `require_inside_a_block_comment_is_preserved`.
- **Delete + body condition is REFUSED** (`rules.rs`): Sieve's default `:text`
  body test matches EVERY text part while MAPI's PR_BODY is one value, so a
  `discard` translated from a body condition could drop a message MAPI keeps.
  Such a rule is `ST_ERROR` (not rendered), and a `body` test still declares the
  `body` extension. Tests: `delete_rule_with_body_condition_is_refused`,
  `body_condition_requires_the_body_extension`. Case-insensitive Subject/body
  predicates keep the `i;ascii-casemap` under-match, which is CONSERVATIVE (a
  message MAPI would match but Sieve does not is left in place — never
  discarded/mis-filed); a non-ASCII needle is refused. Documented in
  `sieve_comparator`; accepted risk in the PR register.
- **CalDAV multistatus root** (`caldav.rs::body_has_multistatus_root`): the
  shared `report_calendar_query` now requires a real DAV `multistatus` root
  after 207, so an empty/non-DAV body is a typed error, never an authoritative
  empty inventory (a genuinely empty `<multistatus/>` still passes). Test:
  `calendar_query_rejects_an_empty_207_body`.
- **FastTransfer split-range recording** (`fxics.rs::IcsStreamBuilder`):
  `forbidden` ranges are recorded ONLY when `with_forbidden()` is set (the state
  builder that calls `finish_with_parts`); the download builder's `finish()`
  path no longer accumulates O(messages) unused ranges. Test:
  `fixed_size_state_value_is_recorded_as_indivisible`.
- **ROP inventory hardening** (`rops/tests.rs::rop_ids_match_the_spec_table`):
  rejects a duplicate RopId constant value and validates the constant NAME
  against the spec for every value (0x9D kept as the documented exception).
- **Logon / recipient-row wire** (prior-round fixes confirmed + tested):
  `logon_basic` refuses a non-private logon BEFORE creating a session
  (`AccessDenied`), and `encode_recipient_row` appends the StandardPropertyRow
  Flag byte 0x00 after `RecipientColumnCount` even when it is zero
  (`zero_column_recipient_row_carries_the_property_row_flag`). The added byte
  makes `RecipientRowSize` (= `row.len()`) include it; the Execute-budget
  compose test now tolerates the `RopBufferTooSmall` chain-stop tail its
  slightly larger rows can reach (`parse_read_recipients_chain` parses the
  0xFF tail; `execute_chain_stops_at_the_aggregate_response_budget`).
- **Receive-folder seeding watermark** (`session.rs`): a single-row seed must
  NOT advance the full-table refresh watermark `receive_folders_last_adopted_seq`
  (doing so would reject a full snapshot that STARTED earlier and drop the
  custom registrations it carried). Seeds now carry a SEPARATE per-class
  `receive_folders_seed_seq`: a seed fills an absent class or replaces an
  earlier SEED for the same class only when it started later, and never
  overwrites a client registration or a full-refresh adoption. `set_receive_folder`
  / `remove_receive_folder` clear the class's seed ownership; a full refresh
  clears the whole seed map. Legacy-layout replacement
  (`replace_legacy_receive_folder_if_unchanged`) follows the same rule and only
  overwrites a legacy (unresolvable) row. Tests:
  `a_later_seed_replaces_an_earlier_seed_but_not_a_client_row`,
  `a_legacy_replacement_overwrites_a_legacy_row_but_not_a_valid_one`,
  `a_seed_does_not_overwrite_a_refresh_that_started_later`,
  `a_seed_adoption_does_not_invalidate_a_later_refresh`.
- **Handler legacy-layout CAS** (prior round): `seed_receive_folder` uses the
  CAS `replace_mapi_receive_folder_if_unchanged` and adopts the WINNING row when
  a concurrent `SetReceiveFolder` already re-pointed the class
  (`replace_receive_folder_is_a_cas_and_never_clobbers_a_newer_row`).
- **Docs**: AGENTS.md/ROADMAP.md updated — `reserve_replica_gids` is an
  `ON CONFLICT … DO UPDATE` upsert (test `concurrent_replica_gid_reservations_never_overlap`),
  `bytes_contains` uses `memchr::memmem::find`, the Execute `RequestBuffers` is
  the INTACT unexecuted suffix (or the body is rejected), and the receive-folder
  refresh test is `an_older_started_receive_folder_refresh_never_overwrites_a_newer_one`.
Accepted risks (documented, not silent): (a) a completed search population does
NOT emit an [MS-OXCNOTIF] `SearchCompleted` (0x0080) table notification — clients
poll `RopGetSearchCriteria`; (b) `query_events` (the EAS VEVENT path) fails
closed with `CalDavBodyTooLarge` above the 64 MiB body ceiling rather than doing
the etag-inventory + per-resource GET fallback the Tasks/Notes
`query_calendar_components` path uses (rare; no data loss; tracked in ROADMAP);
(c) the Sieve ASCII case-fold under-match above. ACCEPTED residual (not
refuted): the folder-prune "multi-step not retryable" concern is real — a
receive-folder prune is ONE atomic `DELETE … IN (…)` and the mailbox destroy is
idempotent, BUT if the destroy succeeds and the prune then fails, an identical
`RopDeleteFolder` retry resolves the target as `NotFound` before it reaches the
prune, so the stale registration can linger until the next delete/reseed. It is
bounded (affects only `RopGetReceiveFolder` for a now-deleted folder) and is
tracked, not claimed retry-completable. Gate: 2067 lib + 56 + 3 + 10 + 6 + 5 +
10 + 15 + 11 + 10 + 8 + 1 + 8 + 1 doc = 2211 green, clippy `--all-targets
-D warnings` 0, never-crash lints 0, rustfmt clean on all touched files,
release build warning-free.

## PR #2119 review triage — post-`4fce91b` round (2026-12-13)
- Audited all 37 inline findings CodeRabbit posted after `4fce91b` (review
  `6321817371`), including outside-diff-range comments. Fixed 17, documented
  the remainder in the PR risk register (heavy-lift or test-only, none a data
  loss regression). No comment replies (resolve via code/push).
- FIXED (production):
  - `RopSortTable` rejects any flat `Order` > 0x01 (`0x04` maximum-category,
    undefined) with `NoSupport` BEFORE `bump_table_generation`/`sort_rows`
    (`sort_table_rejects_an_invalid_order_byte`).
  - `RopGetPropertiesAll` selects the tag set by HANDLE KIND via the extracted
    `properties_all_tags` (folder → `all_folder_tags`, attachment →
    `all_attachment_tags`, else message), so a Folder handle exposes
    `PR_DISPLAY_NAME`/`PR_CONTAINER_CLASS` (`get_properties_all_uses_the_folder_tag_set_for_a_folder_handle`).
  - `RopGetSearchCriteria` reports `SEARCH_RUNNING` while the initial
    population is in flight (`population_started && !populated`), distinct from
    a STOPped/never-run search (0) and a completed one (`SEARCH_COMPLETE`).
  - `DeleteProperties(NoReplicate)` no longer translates `PR_SUBJECT` into an
    `Email/set {subject:""}` patch (immutable JMAP content, RFC 8621 §4.6);
    it answers per-property `NoSupport` like the other immutable properties
    (`delete_subject_is_no_support_and_issues_no_patch`); the shared delete
    path is exercised through a MUTABLE keyword (`PR_IMPORTANCE`) in
    `delete_properties_no_replicate_delegates_to_delete_properties`.
  - `parse_calendar_multistatus` accepts a self-closing `<multistatus/>` as a
    complete empty snapshot and rejects a `<response>` with a non-2xx
    top-level `<status>` (a failed resource, RFC 4918 §14.24) — both previously
    mis-reported (truncation error / silently dropped event).
  - CalDAV discovery dedups confirmed collection hrefs by normalized path, so
    a response that lists the same collection twice no longer charges the
    row budget twice and trips `CalendarTableTooLarge`.
  - Property/Content restrictions reject the `MV_INSTANCE` (0x2000) marker on
    the value tag (two `0x2003` tags were "compatible" and slipped the 0x1000
    guard) — `property_restriction_rejects_mv_instance_tag`.
  - A Move rule with an inexact body condition is refused (ST_ERROR) like
    Delete: `body :text` matches every text part, so `fileinto` could misfile
    a message MAPI's PR_BODY would not match
    (`move_rule_with_body_condition_is_refused`).
  - Session receive-folder seed: an absent class is NOT inserted when the seed
    STARTED before a full refresh that adopted the table without it (a newer
    refresh's omission = deletion); a seed started after the refresh may fill
    an absent default (`a_seed_does_not_resurrect_a_class_a_newer_refresh_omitted`).
  - `replace_mapi_receive_folder_if_unchanged` drains the `RETURNING`
    statement with `fetch_all` so a failed commit surfaces as a storage error
    instead of being discarded after the first row.
  - `rules.rs`: block-comment close scan advances a char cursor (no per-comment
    String copy, k² → linear); `require` operands are extracted only from the
    operand list (stop at the unquoted `;`, skip `#` comments) so a quoted word
    in a comment is never a Sieve capability (`require_operands_ignore_a_trailing_comment`).
- FIXED (test-only hardening): compose recipient row asserts the
  `StandardPropertyRow` flag byte (one zero-column flag, no trailing bytes);
  message-class length at 254 (pass) / 255 (fail); `0x9D` pinned to the exact
  `(value, name)` pair in `rop_ids_match_the_spec_table` via
  `SPEC_SECTION_ONLY_ROPS`; GID isolation tested by seeding two mailbox
  counters to the SAME value and asserting one advance does not move the other.
- DOCS: AGENTS.md receive-folder prune claim corrected — the prune is atomic
  per delete but NOT globally retry-completable (a retry after a
  destroy-then-prune-failure resolves `NotFound` before pruning; the stale
  registration is bounded and cleared by the next delete/reseed).
- DEFERRED (risk register, not silent): (1) pending-subject bound to handle
  index not message generation; (2) `SaveChangesAttachment` counts the
  retained stream + attachment snapshot toward the compose budget; (3)
  `RopGetReceiveFolderTable` inside the Execute response budget; (4)
  `CopyToStream` installing an empty buffer for an unfetched attachment; (5)
  `RopOpenMessage` via a search-folder handle + advertised parent FID; (6)
  jmap split replies leaving requested ids unaccounted for; (7) oversized
  calendar reads recoverable before the global ceiling; (8) CalDAV GET body
  ETag vs inventory ETag; (9) first-use IPC seeding vs concurrent delete; (10)
  receive-folder registration vs folder-deletion ordering; (11) `GetBuffer`
  retry signal when the next checkpoint atom cannot fit; (12) several
  test-quality items (QueryRows exact-fit 235/234, clamped-page cursor,
  nine-byte QueryRows header, two-property sync exact fit, RopRelease sentinel,
  CopyMessages Folder-handle/messageList fixtures, seek-bookmark cursor move,
  open-both-search-folders). Each is documented in the PR body risk register.

## Session notes — ROADMAP P1 items 12 (EAS surface completeness) + 13 (EWS fidelity & false success) (2026-12-13)
- **Item 12 DELIVERED.** `ValidateCert` ([MS-ASCMD] §2.2.1.22) now does real
  X.509 chain validation (`src/eas_cert.rs`, `rustls-webpki` + `rustls-pki-types`
  + `rustls-native-certs`): parses `<Certificates>`/`<CertificateChain>`/
  `<CheckCRL>` (bounded at `MAX_VALIDATE_CERTIFICATES`=64, `MAX_CERT_BYTES`=64
  KiB), verifies each end-entity against the chain + trust anchors (signature,
  validity, basic constraints, path building, `emailProtection` EKU), and maps
  every `webpki::Error` to §2.2.3.177.18 per-certificate codes. Revocation is
  fail-closed: no CRL/OCSP fetcher (an attacker-supplied CRL DP would be SSRF),
  so `CheckCRL=0` tolerates an unknown status (Status 1) while `CheckCRL=1`
  reports Status 14 — never a fabricated success. IMPORTANT: `Status 1` with
  `CheckCRL=0` means only that the chain validates; it does NOT establish that
  the certificate is unrevoked (no revocation source is consulted). Trust anchors load lazily
  from `GATEWAY_SMIME_CA_BUNDLE` (PEM) or the OS store; an empty anchor set
  reports every chain untrusted. Hardening (post-review re-audit): a
  `<Certificates>` entry whose base64/DER is malformed — including a
  self-closing `<Certificate/>` — is `Status 10` ("certificate format is
  incorrect"), not a chain error; the per-element text buffer stops growing at
  `MAX_CERT_TEXT_BYTES` (128 KiB) so a hostile field cannot allocate an
  unbounded buffer before decode (checked BEFORE `decode_cert_base64`); the
  configured CA bundle is read through `MAX_CA_BUNDLE_BYTES` (16 MiB); `now` is
  a non-panicking `SystemTime` conversion; and the whole parse/validate/render
  runs on `tokio::task::spawn_blocking` (path building and the first-use OS
  trust-store read are CPU/IO work). Both `CheckCRL` (WBXML table) and
  `CheckCrl` (XSD spelling) are accepted. `Find` now emits the 16.1
  `<Find><Response>` shape (§2.2.3.153.2): nested
  `<ExecuteSearch><MailBoxSearchCriterion|GALSearchCriterion>` + `<Options>
  <Range>` (window clamped to `MAX_FIND_WINDOW`=512), KQL
  `subject:/from:/to:/body:` → JMAP `Email/query` (else `text`),
  `<Result><airsync:Class/ServerId/CollectionId>` + `email:*`/`email2:*`/Find
  properties, `<itemoperations:Store>` + `<Range>` + `<Total>`. `Find` status
  codes: a missing criterion is `2`; a non-zero `<Range>` start is served ONLY
  as a continuation of a known `<SearchId>` (an owner-scoped, TTL/capacity-
  bounded cache), so a new search that starts above 0 is `4`
  (`StartWithRangeZero`, emitted inside `<Response>`); a missing
  JMAP/directory backend is `110`; a backend error is `111` (retry later) —
  never a silent empty result. A criterion `CollectionId` scopes the query
  with JMAP `inMailbox`; the response `<Range>` reports the actual window
  (`range_start`..`range_end`, span clamped to `MAX_FIND_WINDOW`) with
  `position` = `range_start`, and `CollectionId` is the scoped folder (else
  the message's first active mailbox). `ServerId` is `em-<jmapId>` (the id
  `Fetch` resolves); each address list is bounded DURING construction by
  `FIND_ADDRESS_MAX`. `ValidateCert` is in the OPTIONS
  command list. Tests: the `src/eas_cert/tests.rs` suite (27, incl. the
  ValidateCert dispatch front-door test) + the Find tests in
  `src/eas/tests.rs` (incl. a Find WBXML round-trip and a full command-grammar
  inventory) + the hostile-range overflow sweep in `src/eas/junk_tests.rs`.
- **Item 13 DELIVERED.** `IncludeMimeContent` was already honored by
  GetItem/FindItem (`fetch_message_mime` → `download_blob_range`, fail-closed,
  base64 `<t:MimeContent>`, page-sum bounded by `max_attachment_bytes`); the
  stale "ignored" comment/log and the unused `requires_mime_validation` are
  removed. `InstallApp`/`UninstallApp` now answer a truthful `ErrorNotSupported`
  instead of a false `Success`. `ExportItems` ([MS-OXWSBTRF] §3.1.4.1) is
  implemented for email items (resolve ItemId → JMAP email → raw RFC 5322 MIME
  via `ews::fetch_message_mime` → the exported item XML carries
  `<t:MimeContent>`, then base64-encoded into `<m:Data>`), so the export
  retains the attachment MIME bytes (the gateway's own `UploadItems` answers
  `ErrorNotSupported`, so this benefits external import tools, not an in-gateway
  round trip); `ews_message_xml_upper_bound` rejects an
  oversized render BEFORE it is built (6× XML-escaping expansion + base64) and
  the raw bytes are summed against `MAX_EXPORT_TOTAL_ENCODED_BYTES`; the
  response id is `<m:ItemId>` (messages namespace), not `<t:ItemId>`; a
  non-email/missing id is a per-item `ErrorItemNotFound` and a backend failure
  is `ErrorServerBusy` (never a silently-omitted item).
  `UploadItems` stays a truthful `ErrorNotSupported` (faithful item-XML import
  incl. attachments is not safe over JMAP; target clients do not use it).
  False-success/false-permanence fix: a GetItem whose JMAP account lookup or
  `Email/get` fails, and a FindItem whose JMAP query fails, now answer
  `ErrorServerBusy` (HTTP 503) instead of `ErrorItemNotFound` (a false "the
  message is gone", which makes the client delete its local copy) or
  `ErrorInternalServerError` (a false permanent fault).
  Tests: 5 in `src/ews/tests.rs` (incl. the GetItem-outage retryable case).
  `GATEWAY_SMIME_CA_BUNDLE` added to docker-compose.yml (optional, empty = OS
  trust store).
- Gate: 2262 tests green (2118 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10
  + 8 + 1 + 8 + 1 doc), `cargo clippy --all-targets -D warnings` 0, the
  never-crash lints 0, rustfmt clean on every touched file.

- PR #2124 round-2 review triage (comments posted after `8a5f73af`): 11 inline
  findings audited against the source; all 11 concurred and fixed (none
  refuted), no comment replies (resolve via code/push). Delivered hardening:
  (1) **Find pagination pins a snapshot** (`FindSnapshot` in `eas.rs`;
  `AppState::find_searches` is a `Cache<String, FindSnapshot>` WEIGHTED BY RETAINED
  BYTES (64 MiB budget), not an entry count). A NEW search (Range 0) records the
  full bounded ordered id list (`MAX_FIND_SNAPSHOT_IDS` 2048) or the pre-rendered
  GAL rows (`MAX_FIND_SNAPSHOT_GAL` = `MAX_FIND_RANGE_INDEX + 1` = 1,000, the most
  a single legal `<Range>` can address, so every legal GAL Range is servable); a
  CONTINUATION (known SearchId, Range start > 0) serves its window from that
  snapshot (`get_emails` by id, reordered) and NEVER re-runs `Email/query`, so a
  concurrent delete/insert cannot shift a numeric offset and skip/repeat rows, and
  `<Total>` stays pinned. A failed FIRST search (Range 0 with no prior snapshot)
  leaves the key ABSENT, so the next continuation answers status 4 and re-primes
  (never a partial snapshot); a failed Range-0 REFRESH of an EXISTING SearchId
  answers status 111 and RETAINS the prior snapshot (the client's last successful
  view — it retries Range 0, it does not continue a failed refresh). A result set
  larger than the cap serves its first cap rows then a deeper page is empty —
  bounded by design.
  `handle_find_mailbox` is 9 args → `#[allow(clippy::too_many_arguments)]`.
  (2) Find `<Range>` end is `start.saturating_add(shown-1)` (`find_response_range`)
  so a `usize::MAX` start with one row cannot overflow-panic.
  (3) `render_find_range_zero` status-4 placement is asserted by PARSING the XML
  (Find/Status 1, Find/Response/Status 4, Store+Total under Response), not a
  flat `contains`; a handler-level test proves an unknown-SearchId non-zero Range
  answers status 4 with ZERO `Email/query` calls plus a Range-0 control that
  reaches the backend (stub JMAP counting Email/query).
  (4) **ExportItems underfetch** — `JmapClient::get_email_strict` returns
  `Ok(None)` ONLY for an explicit `notFound`; an id absent from both `list` and
  `notFound` is a typed `Err` → `ErrorServerBusy` (retryable), never a false
  `ErrorItemNotFound`. ExportItems uses it.
  (5) **ExportItems budget before download** — `fetch_message_mime_bounded` caps
  the blob download at the REMAINING aggregate budget (`export_fetch_cap` returns
  `None` when exhausted → per-item size error WITHOUT fetching), so 100
  over-budget items cannot each pull a full MIME blob just to be discarded.
  (6) `ews_message_xml_upper_bound` adds per-header MARKUP
  (`count_raw_headers × HEADER_MARKUP_BYTES`), so a header block of many short
  fields cannot pass the pre-render check and allocate past the export bound.
  (7) **ValidateCert KeyUsage fail-closed** — `classify_key_usage` is three-state
  (`Allowed`/`Forbidden`/`Malformed`); a KeyUsage extension that cannot be
  decoded is status 10 (malformed), not silently treated as absent (webpki never
  decodes a leaf's KeyUsage, so this is the only check).
  (8) **OS trust-store failure is retryable** — `resolve_native_anchors`: an empty
  `load_native_certs` WITH errors is a typed `Err` (the cache retries after its
  backoff) instead of caching an empty anchor set forever; a genuine empty store
  (no errors) stays trust-nothing.
  Docs: AGENTS ExportItems wording ("attachments survive a later UploadItems" →
  the export retains the MIME bytes; the gateway's own UploadItems is
  `ErrorNotSupported`) and `config.rs` (`GATEWAY_SMIME_CA_BUNDLE` unreadable is a
  retryable Status 17, not "falls back to the system store").
  Tests: `find_continuation_serves_a_stable_snapshot_without_requerying`,
  `find_rejects_nonzero_start_for_unknown_search_id_without_touching_the_backend`,
  `find_response_range_saturates_on_hostile_start`, the parsed
  `render_find_range_zero_places_status_4_in_the_response`,
  `export_items_distinguishes_explicit_not_found_from_unaccounted`,
  `export_fetch_cap_stops_before_downloading_when_budget_is_exhausted`,
  `ews_message_xml_upper_bound_accounts_for_per_header_markup`,
  `malformed_key_usage_value_is_rejected_not_treated_as_absent`,
  `failed_os_trust_store_load_is_retryable_not_cached_empty`.
- Gate: 2282 tests green (2138 lib + 56 + 3 + 10 + 6 + 5 + 10 + 15 + 11 + 10
  + 8 + 1 + 8 + 1 doc), `cargo clippy --all-targets -D warnings` 0, the
  never-crash lints 0, rustfmt clean on every touched file, release build
  warning-free.

## PR #2124 round-3 review triage — EAS surface + EWS fidelity (2026-12-15)
All 22 unresolved CodeRabbit threads (all `resolved=false`, `outdated=false`)
plus the Sonar S3776 complexity finding were re-checked against the source;
22 fixed, 0 refuted. No comment replies (resolve via code/push).
- `src/eas_cert.rs` (ValidateCert, [MS-ASCMD] §2.2.1.22):
  - only a GENUINELY empty `GATEWAY_SMIME_CA_BUNDLE` selects the OS store; a
    whitespace-only value is a literal path and, if it does not exist, fails
    closed (Status 17) rather than falling back to OS roots the operator did not
    select (F2).
  - `parse_request` tracks `depth`/`container_depth`: `<Certificates>` /
    `<CertificateChain>` MUST be direct children of the root (depth 2) and
    `<Certificate>` MUST be a direct child of a container, so a nested
    look-alike element cannot smuggle a certificate (F3).
  - `CheckCRL` is parsed as an XML-Schema `integer` ([MS-ASDTYPE] §2.6): optional
    sign, leading zeros (`01`==1) and char refs (`&#49;`==1) accepted; an empty
    lexical form and any magnitude other than 0/1 rejected — without an integer
    parse, so a long digit string cannot overflow (F4).
  - KeyUsage decode verdicts map to statuses (Forbidden→not-for-signing,
    Malformed→bad-cert-format) (F5); a `spawn_blocking` join failure answers
    global Status 17 (server error), never Status 2 (F6).
- `src/eas.rs` Find ([MS-ASCMD] §2.2.3.143.1 / §2.2.3.153.2):
  - a PRESENT-but-invalid `<Range>` (malformed, or an endpoint above 999) is
    `Status 2`; the default window applies ONLY when `<Range>` is absent (F7).
  - each Find address field is bounded (`FIND_ADDRESS_MAX`) BEFORE the temporary
    `format!` allocation (F10).
  - a continuation requires the snapshot to belong to the SAME store (`is_gal`),
    so a GAL SearchId cannot continue a Mailbox search (F11).
  - a snapshot row that can no longer be served invalidates the snapshot and
    restarts (`Status 4`) instead of a compacted page (F12).
  - a scoped Find resolves a live raw JMAP mailbox id (the value unscoped Find
    advertises) via `query_all_mailboxes` membership; unknown/synthetic/non-mail
    ids stay empty (F13).
  - the first page and the snapshot come from ONE paged `Email/query` id list
    (`JmapClient::query_email_ids_total`, `calculateTotal`, fail-closed), so a
    concurrent insert/delete cannot shift positions; the snapshot is committed
    only when the list was read (failure → retryable Status 111); `<Total>` is
    the number of ids actually served (F14/F15/F17); GAL `<Total>` is the row
    count retained (F18).
  - snapshot publication is generation-ordered (`FIND_SEARCH_SEQ` START ticket +
    compare-and-insert under a `std::sync::Mutex`), so a request that STARTED
    earlier cannot overwrite a newer snapshot (F16).
  - the Find cache is weighted by RETAINED BYTES (`FindSnapshot::retained_bytes`,
    `FIND_CACHE_MAX_BYTES` = 64 MiB) not entry count (F22).
  - the KQL query is TRANSLATED (F43): top-level `AND`/`OR` → a JMAP
    `FilterOperator`, a leading `NOT` → `NOT`, property terms → subject/from/
    to/body, a bare term → text; mixed `AND`/`OR` without parentheses (or an
    empty operand) is untranslatable → `Status 2`; a quoted operator is literal.
  - `<DeepTraversal/>` (F44) widens a scoped search to the folder's descendant
    subtree (mailbox hierarchy, ≤1000 folders); each result reports its ACTUAL
    folder as `CollectionId`, a plain scoped search keeps the requested folder.
- **Find round-4 hardening:**
  - KQL is depth-bounded (`MAX_KQL_NOT_DEPTH` = 32): a hostile `NOT NOT …`
    answers `Status 2`, never a stack overflow. `kql_condition` returns
    `Result<Option<Value>, ()>`: an incomplete property restriction
    (`subject:`/`from:`/`to:`/`body:` with no value) or a bare `NOT`/`AND`/`OR`
    is `Err` (`Status 2`) instead of a silent "no restriction" that broadened
    the search; a `NOT` operand of `AND`/`OR` is a `NOT` condition, not literal
    text.
  - `find_scope_mailboxes` FAILS CLOSED (`Status 111`) when a DeepTraversal
    mailbox listing is incomplete (a mailbox without an id, a dangling parent,
    or the scoped id absent) instead of silently omitting descendants.
  - GAL Find with no `<Range>` uses the GAL default of 100 entries
    (`GAL_DEFAULT_WINDOW`), not the Mailbox 512 (`FindRequest.range_present`).
  - The continuation snapshot is published ONLY after the first page is ready
    (a failed first page publishes nothing); a removed/unknown scoped folder
    replaces the snapshot with an EMPTY one (a later non-zero Range cannot
    continue stale rows); `publish_find_snapshot` returns whether it COMMITTED
    (a losing first page answers `Status 111`); the per-key `find_publish_floor`
    moka cache outlives an invalidated/evicted `find_searches` entry so an
    earlier-started request can never resurrect a stale snapshot; a failed
    continuation invalidates only its OWN generation
    (`invalidate_find_snapshot_if_ticket`/`_below`), never a newer one.
  - `JmapClient::query_email_ids_total` also returns `queryState`; `fetch_find_ids`
    rejects the whole list (`Status 111`) when it changes between pages, so a
    message moved mid-build cannot skip/repeat a row.
  - A DeepTraversal result reports an IN-SCOPE mailbox as its `CollectionId`
    (`FindSnapshot.scope_ids` + `first_active_mailbox_in_scope`), never an
    unrelated folder that merely sorts first.
- `src/jmap.rs`: `BlobFetchError::TooLarge` carries `consumed` (bytes read before
  the cap) and is matched with `..` everywhere (F2); `get_email_strict` (and
  `get_email`) return the row whose id equals the REQUESTED id, never
  `list.pop()` (F21).
- `src/ews_folder_ops.rs`: ExportItems charges the bytes actually consumed on a
  chunked over-budget item so N over-budget items cannot each re-read the cap
  (F20); the render guard passes the item's server_id/change_key (F19).
- `src/email.rs`: `ews_message_xml_upper_bound` takes `server_id`/`change_key` and
  counts them (ItemId Id once, ChangeKey once + ConversationId ChangeKey when a
  thread exists) (F19).
- `docker-compose.yml`: `GATEWAY_SMIME_CA_BUNDLE` is COMMENTED OUT by default so
  an empty env var cannot clear a bundle set in a mounted TOML config; the empty
  form stays available (commented) to override TOML and select the OS store (F1).
Tests: `src/eas/tests.rs` (Find generation ordering, GAL-store mismatch,
missing-row restart, one-snapshot pages, fail-closed snapshot, raw-id
resolution, unknown collection, address bound, retained bytes; updated range
tests; round-4: KQL depth/incomplete-restriction/NOT-in-AND-OR, DeepTraversal
incomplete-hierarchy, GAL default window, unknown-folder empty snapshot,
first-page fetch failure publishes nothing, queryState-change rejection,
in-scope CollectionId) + `src/eas/junk_tests.rs` (hostile Range now Status 2,
no clamp) +
`src/jmap/tests.rs` (get_email_strict selects requested; chunked TooLarge
reports consumed) + `src/email/tests.rs` (identifier-counted bound) +
`src/eas_cert/tests.rs` (leading-zero/`+1`/char-ref CheckCRL, size-cap
boundary). ROADMAP item 12 documents the Find round-3/round-4 behavior.

- PR #2124 post-`3aac250` review triage (comments posted after that commit,
  including outside-diff-range findings): every comment audited against the
  source; the still-relevant ones fixed. Delivered:
  (1) **`ValidateCert` hardening** (`src/eas_cert.rs`): a repeated
  `<Certificates>`/`<CertificateChain>` (open or self-closing) is a protocol
  error, not a silent accumulation; an UNCLOSED element at EOF (e.g. a truncated
  `<CheckCRL>1`) is rejected instead of being read as "flag absent" (which
  validated with `CheckCRL=0`); a malformed block in a CONFIGURED PEM bundle
  (unterminated/empty/invalid-base64/oversized DER, or non-UTF-8) is a typed
  LOAD error (`Status 17`) instead of a silently-dropped entry published as a
  complete anchor set (an empty file with no block is still `Ok(empty)`); and a
  chain intermediate whose KeyUsage forbids `keyCertSign` is rejected `Status 9`
  (webpki ignores KeyUsage, so the path is re-verified with such intermediates
  EXCLUDED — a valid alternate path keeps the success, otherwise the only path
  relied on a CA not valid for signing). Residual (documented): an intermediate
  `x509-cert` cannot parse at all (non-conforming long serial) is KEPT, not
  excluded, because it cannot be proven to lack `keyCertSign` and dropping it
  could break a chain webpki validated.
  (2) **EAS `Find` hardening** (`src/eas.rs`): the synthetic Outbox
  (`CollectionId` "6") resolves to `Ok(None)` BEFORE the live raw-id lookup (a
  transient backend failure there would abort an otherwise-applicable Sync batch
  with `Status 5`); a duplicated `MailBoxSearchCriterion`/`GALSearchCriterion` is
  a protocol error (`maxOccurs="1"`, [MS-ASCMD] §6.7); `NOT` binds to the single
  following operand ([MS-KQL] §2.1.13) so `NOT a OR b` is `(NOT a) OR b`; an
  unquoted `(`/`)` is a protocol error (the splitter has no nesting, so a
  parenthesized group would be mis-split); the GAL snapshot retains
  `MAX_FIND_RANGE_INDEX + 1` (1,000) rows so every legal `<Range>` (endpoint ≤
  999) is servable and a 257-match directory reports 257 (not a truncated 256);
  a scoped continuation whose message has MOVED out of the scoped folder (or out
  of every DeepTraversal in-scope mailbox) restarts at Range 0 (Status 4)
  instead of echoing a folder it left; `fetch_find_ids` requires a `queryState`
  whenever another page is needed (a mid-walk change is detected, not silently
  skipped) and treats an EMPTY page before the reported `total` as an
  inconsistent result set (retry, not a short committed snapshot); and the Find
  START ticket is taken in `handle_find` BEFORE any backend work (so it reflects
  request START order, not account-lookup completion). The per-key publish floor
  is now held by an RAII `FindActiveGuard` and removed only when the last
  in-flight search for that key finishes, so it is bounded by CONCURRENT Find
  operations and capacity pressure can never evict the ordering record an older
  in-flight request needs (`find_publish_floor` is a `DashMap`, not an evicting
  cache).
  (3) **EWS fidelity** (`src/ews.rs`, `src/email.rs`):
  `InstallApp`/`UninstallApp` errors now carry `ResponseClass` + a direct
  `<ResponseCode>` on the operation response element itself ([MS-OXWSCEXT]
  §3.1.4.5.1.2 / §3.1.4.6.1.2 — no `<ResponseMessages>` wrapper, no
  `*ResponseMessage` type); the ExportItems pre-render guard
  (`ews_message_xml_upper_bound`) now counts the EXACT `xml_escape` expansion per
  byte (`xml_escaped_len`) instead of 6× the whole source, so a legitimate ~2 MiB
  ASCII item is no longer falsely rejected as oversized (the post-render
  `export_budget` check still bounds the real buffer).
  (4) **`query_all_mailboxes` strict accounting** (`src/jmap.rs`): each
  `Mailbox/get` page must return EXACTLY the ids its `Mailbox/query` page named
  (same count AND same set), and no id may repeat across the walk — a dropped or
  invented id fails the walk instead of publishing an inventory that silently
  omits a live mailbox (which `reconcile_deferred_folder_prunes` would then
  prune).
  Tests added: `eas_cert/tests.rs` (intermediate-without-keyCertSign → Status 9 +
  control, duplicate containers, truncated `CheckCRL`, malformed PEM block);
  `eas/tests.rs` (Outbox no-backend, duplicate criteria, NOT precedence, paren
  rejection, floor-retained-while-in-flight, 257-match GAL); `email/tests.rs`
  (`xml_escaped_len` matches `xml_escape`, no 6× factor); `ews/tests.rs`
  (InstallApp/UninstallApp direct shape); `jmap/tests.rs` (get-drops-id rejected).
  UNTESTED by a deterministic interleaving: the START-ticket-before-lookup
  ordering (enforced by code order; the floor-retention path is tested, the
  two-concurrent-request ordering is not). See ROADMAP.md row 12 for the
  documented residuals.

## Session notes — ADDITIONAL_TESTS Table B, items B6–B16 (2026-12-16)
- B6–B16 are delivered; `ADDITIONAL_TESTS.md` now carries the requirement →
  change → test mapping and gate evidence. A1 (real Classic Outlook / Android
  acceptance execution) and A2 (digest-pinned live Stalwart qualification
  matrix) remain OPEN.
- OAB hardening (B9/B10): the manifest advertises an immutable
  `oab-<version>-<sha256>.oab` (the payload digest is part of the identity, so
  a version reused by a restarted process never resolves to different bytes);
  `OabCache` retains a bounded snapshot history (8
  entries / one `MAX_OAB_BYTES`) so manifest→data is one snapshot even across a
  refresh; an evicted version is `OabError::SnapshotExpired` (503, retry the
  manifest). Adoption is ordered by a monotonic START ticket
  (`begin_refresh` → `adopt(seq, payload)`), so an older-started directory read
  cannot overwrite a newer snapshot. The no-directory stable empty book is
  cached so its versioned data file resolves.
- Conformance/regression tests added: FXICS marker inventory vs
  `[MS-OXCFXICS]` §2.2.4.1.4; CalDAV oversized-REPORT etag fallback; Find
  failed-refresh retention + 16.1 snapshot; ExportItems/InstallApp snapshots;
  cross-user receive-folder/RSVP/draft-Bcc + auth-cache poisoning/outage;
  anonymous endpoint 401s; storage writer contention; restart durability
  (`tests/persistence_durability.rs`); gated live Find/ExportItems/folder
  round trip.
- Gate: 2,409 green (2,243 lib + 67 bin + 98 integration + 1 doc), clippy
  `--all-targets -D warnings` 0, never-crash lints 0, release warning-free,
  rustfmt clean on touched files. The live test compiles and SKIPs without
  `STALWART_JMAP_URL`/`_USER`/`_PASS`.

## Session notes — ADDITIONAL_TESTS Table A, items A1–A8 (2026-12-16)
- Every item is wired to a GitHub Actions runner. A1 is the one item a runner
  cannot do as written: a hosted Linux runner has neither Classic Outlook for
  Windows nor the Outlook Android app, so the UI matrix in
  `tests/CLASSIC_OUTLOOK_ACCEPTANCE.md` stays MANUAL (`_Not run_`). A1 is
  delivered as the wire-level proxy: the `protocol-acceptance` job in
  `.github/workflows/ci.yml` runs `tests/client_support_policy.sh` (pre-existing)
  plus the recorded-client contract suite
  (`cargo test --bins recorded_client_contract`). Do not describe the UI matrix
  as automated.
- A2: `.github/workflows/live-stalwart.yml` boots
  `stalwartlabs/stalwart:v1.1.0@sha256:f772aa6e…` via
  `tests/stalwart/bootstrap.sh`. The bootstrap starts the image in RECOVERY mode
  (`STALWART_RECOVERY_MODE=1`, `STALWART_RECOVERY_ADMIN`), provisions a domain +
  User account through the JMAP management API (`provision.py`, Argon2id
  credential via `argon2-cffi`), recreates the container WITHOUT recovery mode
  so the default `http` listener on 8080 starts, and writes
  `$WORKDIR/stalwart.env` (`STALWART_JMAP_URL/USER/PASS` + the
  `STALWART_USER/PASS` aliases `tests/jmap_calendar_deploy.rs` reads). The
  container is removed unless `STALWART_KEEP=1`, so the workflow sets it and
  tears down in a separate step. Validated locally against the pinned digest.
- A3: `.github/workflows/coverage.yml` (`cargo llvm-cov` + `diff-cover`).
  `MIN_NEW_CODE_COVERAGE` repo variable enforces; unset = report only.
- A4: `.github/workflows/mutation.yml` (`cargo-mutants` over auth/oab/sync/
  caldav/jmap, **diff-scoped and narrowed to the two small security-critical
  guard files `src/auth.rs`/`src/oab.rs`**: a whole-file sweep is ~1,876
  mutants and a fresh crate copy per mutant (~7 min) does not fit a hosted
  runner, so a PR mutates only its changed lines in those two files via
  `--in-diff` (the weekly run does the same over the last 7 days of commits),
  and `workflow_dispatch` can request an explicit `files` list for a full
  sweep of any module). Counts the diff-scoped mutants with
  `cargo mutants --list` and skips with a notice above `MUTANTS_MAX_LIST`
  (default 25; ~6 min/mutant observed, so 25 fits the 240-min cap) so the
  job never hangs; runs `--in-place -- --locked --lib`
  (incremental builds reuse `target`; a per-mutant crate copy filled the
  runner disk and got a large run cancelled). Fails on a broken baseline/
  timeout; survivors compared to `MUTANTS_MAX_MISSED` (default 200).
- A4 first diff-scoped run (`49935698660`, head `af789d5`): 38 mutants (21
  caught, 8 unviable, 0 timeouts, 9 survivors). All 9 survivors were in
  `src/oab.rs`: `OabError::as_str` (string content), `OabCache::adopt` (the
  `seq < last_adopted_seq` strictness, the `||` between the entry/byte trim
  terms, and the `>` boundaries) and `handle_oab` (whole-function
  `Response::default`). Killed by five tests in `src/oab/tests.rs`:
  `oab_error_strings_are_exact`,
  `adopt_with_the_same_start_ticket_accepts_a_changed_payload`,
  `history_is_trimmed_to_the_entry_cap`,
  `history_is_trimmed_at_the_byte_budget` (nine 8 MiB payloads leave the
  history exactly at the 64 MiB ceiling), and
  `handle_oab_rejects_an_unknown_guid_with_404`.
- A4 re-run (`50010910000`, head `b844468`): 29 caught, 8 unviable, 1
  survivor — the `||`→`&&` trim term. A 9-adopt entry-cap test does not
  expose it because `history` holds the PREVIOUS snapshots (9 adopts leave
  only 8 entries); `history_is_trimmed_to_the_entry_cap` now adopts 12 so an
  untrimmed history exceeds the cap by more than one entry.
- A5: `.github/workflows/performance.yml` + `tests/performance_gate.sh` (p95
  `PERF_P95_MS`, RSS growth `PERF_MAX_RSS_GROWTH_MB`, zero transport errors,
  then records the `hot_paths` Criterion benches).
- A6: `.github/workflows/deployment-connectivity.yml` +
  `tests/deployment_connectivity.sh` (compose publishes `127.0.0.1:8134:8134`
  only, Dockerfile `EXPOSE 8134`, cloudflared targets `localhost:8134` with no
  path restriction for exactly the expected hostname pair, built image reachable
  on loopback and refused on the host's non-loopback IP). The ingress rules are
  validated by `tests/cloudflared_ingress_gate.py`, a strict YAML-subset parser:
  a rule it cannot model (`>-` block scalar, flow mapping, quoted escapes,
  anchor, tag, tab indentation) or that is outside the exact shape (an extra
  `tcp://`/`unix:`/`HTTP://` service, a pathless status rule for a forwarded
  hostname, a terminal catch-all that is missing or not last) FAILS the gate,
  never silently passes. Order is part of the shape: cloudflared uses the FIRST
  matching rule, so a hostname-wide `http_status:404` above the forward makes
  that hostname unreachable even though both rules are individually valid. The operator-run
  `tests/deployment_external_probe.sh` covers the public HTTPS half and has a
  `--self-test` (local HTTP server + a reserved `.invalid` name) that CI runs.
  The container half binds the deployment's own `127.0.0.1:8134`, so run it on
  an isolated host, never on the deployment host; against a live deployment run
  the static half plus the public probe.
  Both tools speak plain HTTP to our own listener on purpose (TLS terminates at
  Cloudflare), so each `http://` literal carries
  `# NOSONAR intentional clear-text probe` with that reason: a clear-text
  hotspot on a loopback/host-interface probe is answered in place, not by
  changing the protocol.
  `A6_SKIP_IMAGE_BUILD=1` runs the static checks only.
- A7: new junk-test modules `src/autodiscover/junk_tests.rs`,
  `src/ecp/junk_tests.rs`, `src/oab/junk_tests.rs`,
  `src/mapi/nspi/junk_tests.rs`, all registered with `#[cfg(test)] mod
  junk_tests;` and run by the normal `cargo test` gate. MAPI Submit/TransportSend
  were already covered by the pre-existing ROP junk sweep.
- A8: the `test` job runs `cargo test --locked --no-fail-fast`; a
  `lockfile-reproducibility` job runs `cargo fetch --locked` +
  `cargo metadata --locked` and asserts `git diff --exit-code -- Cargo.lock
  fuzz/Cargo.lock`.

## Session notes — A2 live Stalwart qualification (2026-12-16)
- The live suite (`.github/workflows/live-stalwart.yml`, digest-pinned
  `stalwartlabs/stalwart:v1.1.0@sha256:f772aa6e…`) is the only place the real
  Stalwart wire contract is exercised. Its first green runner pass (run
  `49869135155`, 14/14 `stalwart_live_contract` + 5/5 `jmap_calendar_deploy`)
  found four production defects the stub/unit suites could not:
  - **Session URL internalization must swap the ORIGIN, not the base.**
    Stalwart advertises `uploadUrl`/`downloadUrl`/`eventSourceUrl` on its PUBLIC
    hostname (`https://mail.example.com/jmap/...`). `internalize_template` used
    to prepend the whole configured base; because the default
    `GATEWAY_JMAP_BASE` carries `/jmap` and the session path also starts with
    `/jmap`, the result was `/jmap/jmap/upload/...` (404). It now parses the base
    and prepends only `scheme://host[:port]`, keeping the session path. A
    non-http(s) base returns `None`.
  - **`Email/get` `bodyProperties` must list `name`/`disposition`/`cid`.**
    RFC 8621 §4.1.4 lets a client restrict body-part properties, and Stalwart
    honors the list LITERALLY. The old list
    (`partId,blobId,size,type,charset,value`) returned `name: null` for every
    attachment, so EAS/EWS attachment names and the inline `Content-ID`
    (`PR_ATTACH_CONTENT_ID`) were lost. All three `Email/get` call sites now use
    `JmapClient::BODY_PROPERTIES`.
  - **`Blob/get` requires `urn:ietf:params:jmap:blob` in `using`** (RFC 9404).
    Without it Stalwart rejects the request, so the active Sieve script could not
    be read. (The live Sieve test skips on a fresh instance with no active
    script; `stalwart_v1_1_contract::get_sieve_script_reads_blob_text` pins the
    capability deterministically.)
  - **Calendar write verification must tolerate server-added fields.**
    Stalwart adds the calendar owner to `participants`; exact object equality
    made a rich event write fail. `values_equivalent` now compares objects as a
    SUBSET of the read-back (every written field must survive; extra server
    fields are fine). Arrays keep exact length so a dropped attendee still
    fails.
- Stalwart's `Email/query` `subject` filter is served from an ASYNCHRONOUS
  full-text index (`inMailbox` is synchronous). A live test that imports a
  message and immediately queries by subject is flaky; poll for a bounded window
  (the `find_export_and_folder_management_backend_roundtrip` test does).
- The live suite's `STALWART_JMAP_*` names are for `stalwart_live_contract`;
  `jmap_calendar_deploy` reads the `STALWART_USER`/`STALWART_PASS` aliases.

## PR #2130 review triage — bounds/OAB/readiness hardening (2026-12-19)
Comments posted after `c6e79334` (inline + outside-diff-range) audited against
the source; every finding below was concurred with and fixed. Delivered:
- **OAB data-file identity is (version, payload digest)** (`src/oab.rs`):
  `data_file_version` parses `oab-<version>-<sha256>.oab` (bounded, hex-checked),
  `versioned_data_file_name` emits it, and `serve_data_file_version` requires
  BOTH to match a retained snapshot. The version is a process-wide counter that
  restarts at 1, so a version-only URL from a previous run could resolve to
  different bytes and the client would download a body whose `Size`/`Hash` it had
  already validated. A stale URL is `SnapshotExpired` (503 + `Retry-After`).
  Tests: `a_reused_version_with_a_different_digest_is_snapshot_expired`,
  `versioned_data_file_for_an_evicted_snapshot_is_retryable` (drives the REAL
  handler through history eviction), the updated manifest/one-snapshot test and
  the junk-name sweep.
- **Contacts Sync page bounded by BYTES as well as COUNT**
  (`contacts::contacts_sync_budget`, `diff_contacts`): the router refuses a body
  past `max_response_bytes`, and a refused reply is never delivered while the
  page's `contact_map` rows + SyncKey are already committed — so the page is
  sized to the ceiling (envelope ≤ 64 KiB or a quarter of a small ceiling, plus
  the mutation responses the handler echoes, passed as `reserved_bytes`). A page
  that cannot hold its first command is a typed error (Status 6), never an
  endless `<MoreAvailable/>`. Tests:
  `contacts_delivery_page_is_bounded_by_the_response_budget`,
  `a_single_contact_over_the_response_budget_is_a_typed_error`.
- **`sqlite_schema.sql` no longer sets per-connection pragmas**: the
  `PRAGMA busy_timeout = 5000` / `foreign_keys = ON` lines overrode the
  configured value on whichever pooled connection ran the schema. Both are set
  through `SqliteConnectOptions` only. Test:
  `init_schema_does_not_override_the_configured_busy_timeout`.
- **EWS push 2xx ack**: an over-ceiling/truncated acknowledgement is `Delivered`
  (bounded + logged), never a delivery failure — the callback accepted the
  notification and the batch watermark advanced. Tests:
  `push_callback_response_body_is_bounded` (at and one past the ceiling),
  `push_callback_ack_is_aborted_before_eof` (a stalled stream returns promptly).
- **CardDAV fallback fails closed**: a per-resource GET that is not 404/410, or
  whose body is unreadable, fails the whole listing (typed `CalDavBodyTooLarge`
  preserved through `.with_context`). Tests:
  `fallback_listing_propagates_an_unreadable_vcard_body`,
  `fallback_listing_succeeds_when_every_vcard_is_readable`.
- **Credential probe bound**: `check_credentials` reads the 2xx session body
  through `read_body_bounded` before decode. Tests:
  `credential_probe_bounds_the_successful_session_body`,
  `credential_probe_error_body_is_bounded_to_a_preview`.
- **Exact-limit tests for every bounded reader** (session / upload ack / download
  declared + chunked / CardDAV declared + chunked / JWKS) and the `chunked_body`
  test helper now emits EXACT sizes (a partial final chunk) so the streaming
  accumulator boundary is testable.
- **`tests/performance_gate.sh`**: disables rate limiting and requires every load
  response to match a pre-load baseline status per endpoint (a 429 previously
  counted as success, so the gate could measure the limiter and still pass).
- **Master category list fails closed on a SHORT `Email/get` batch**
  (`ews::collect_jmap_category_labels`): JMAP answers only the ids that still
  exist, so a batch shorter than requested means a concurrent delete or a
  dropped row. Publishing the union of a partial sample silently truncates the
  master list, which can make the client drop categories, so the shortfall is a
  typed error and the settings read retries. Test:
  `category_list_fails_closed_when_email_get_drops_a_row`.
- **A fail-closed test needs a positive control on the SAME branch.** The MAPI
  attachment fail-closed test now drives a healthy session + a failing blob GET
  (an unroutable base failed the session instead, so the download branch was
  never exercised), and a new control proves an empty blob is a successful
  fetch. The EWS vanished-event test is paired with
  `update_item_preserves_fields_the_request_does_not_name`, which asserts the
  PUT is a PATCH (UID/DTSTART/DTEND/LOCATION/DESCRIPTION survive, only the
  subject changes) — the not-found test alone cannot see a blank template that
  is never written.
- **`carddav::read_body_capped_to` boundary + streaming guard**:
  `body_cap_boundary_is_exact_and_the_streaming_guard_is_live` accepts exactly
  the ceiling and refuses one byte past on BOTH the declared-`Content-Length`
  path and a chunked body with no length.
- REFUTED with evidence: the CardDAV individual-GET path does NOT discard an
  oversized-body error (`get_contact_optional` propagates it, and
  `list_contacts_fallback` fails the whole listing on any non-404/410 status);
  the OAB manifest cannot 304 while the advertised data URL is dead (the
  manifest validator hashes the payload ETag AND the content version, and
  `next_content_version` is monotonic in wall time, so a new version always
  changes the manifest); the readiness calendar-capability probe ALREADY has
  its own deadline (`READINESS_CAPABILITY_TIMEOUT` = 2s, expiry is an
  unhealthy result).
- Deferred (risk register, not silent): `SessionManager::sweep_idle` has no
  test; `list_journal_since_seq` is unbounded (pre-existing, out of scope);
  `RopGetReceiveFolderTable`/non-chunked table encoders remain bounded only by
  the user's own folder count; the OAB versioned filename is unique only within
  ONE process (a cross-process collision is detected by the digest and answered
  `SnapshotExpired`, never served); the router response ceiling can veto an EWS
  delta page after its sync state was committed, so an operator must raise
  `GATEWAY_MAX_RESPONSE_BYTES` (or lower `MaxChangesReturned`) to deliver it.
### Second review on the same head (review `6420849689`)
7 inline + 3 architecture rows; 2 fixed by the round above, 4 refuted, 1
accepted residual, 1 fixed here.
- **FIXED (new test)**: the REPORT branch's individual-GET fallback is now
  pinned, not just read — `carddav::tests::report_listing_propagates_an_oversized_individual_vcard`
  serves a REPORT that omits `<address-data>` for one member and an oversized
  GET for that member, and asserts `list_contacts` answers the typed
  `CalDavBodyTooLarge` (the mutation it catches is `Ok(_) => continue`, which
  would report a live contact as deleted). `fallback_listing_propagates_an_unreadable_vcard_body`
  covers the PROPFIND fallback; the two together cover both listing paths.
- REFUTED (vCard body cap): `contact_vcard_body_cap` already charges the
  RFC 6350 §3.2 fold (ceil(base64/74) × 77 + 1 MiB), and
  `contact_vcard_body_cap_fits_a_max_size_photo` measures a REAL serialized
  vCard rather than re-deriving the formula. The review's arithmetic matches an
  older version of the helper that counted base64 only.
- REFUTED (readiness capability lookup has no deadline): `degraded_surfaces`
  awaits `calendar_surface_degraded`, whose probe runs under
  `READINESS_CAPABILITY_TIMEOUT` (2s) and answers `Err(())` → 503 on expiry.
- REFUTED (probe accepts a JMAP capability when calendars use CalDAV): the
  probe returns `Ok(false)` (usable) whenever `caldav_base` is configured and
  `Ok(true)` (degraded) when `!prefer_jmap_calendar` or `state.jmap_client` is
  `None` (an `email_enabled=false` deployment keeps only the auth client).
- REFUTED (`sqlite_schema.sql` still overrides `busy_timeout`): the pragmas were
  removed; line 9 is the comment that documents why.
- REFUTED (EAS Contacts reply vetoed by the router after its diff committed):
  `contacts::contacts_sync_budget` sizes the page to
  `max_response_bytes - envelope - reserved`, and a first command that cannot
  fit is a typed Status 6 BEFORE any `contact_map`/SyncKey write.
- ACCEPTED: the OAB versioned filename's process-local identity (risk register
  row 7) — a cross-process collision is detected by the digest.
Gate: 2,319 lib + 73 bin + 103 integration/doc = 2,495 green, clippy
`--all-targets -D warnings` 0, never-crash lints 0, rustfmt clean on every
touched file, release build warning-free.

## Session notes — PR #2130 review triage after `18ae78e` (2026-12-20)
Every unresolved, non-outdated review comment on the PR head (every inline
thread plus the outside-diff-range findings) was audited against the source and
deduplicated by root cause: each root cause below was concurred with and fixed
except the two marked REFUTED (already correct, with evidence). No comment
replies (resolve via code/push).
- **CardDAV listing reads** (`src/carddav.rs`): `CarddavClient` gained
  `listing_body_cap` (default `MAX_CARDDAV_BODY_BYTES`, injectable so a test can
  drive the oversized path without a 32 MiB body); `read_body_capped` was
  reduced to `read_body_capped_to(resp, cap)` at every call site (no wrapper).
  A SUCCESSFUL `addressbook-query` REPORT whose aggregate body exceeds the cap
  now DEGRADES to `list_contacts_fallback` (PROPFIND + per-resource GETs): every
  individual card has its own, larger single-resource ceiling, so failing the
  collection forever while the backend keeps sending the same listing is wrong.
  An oversized PROPFIND is still a hard typed refusal. A 2xx with a BLANK vCard
  is a backend fault (`CardDAV GET returned an empty vCard`), never "absent":
  dropping it from a successful listing is indistinguishable from a deleted
  contact, and the EAS diff would report a delete.
- **Contacts photo cap is ONE value on every path** (`src/contacts.rs`): the
  single-card read (`get_contact_vcard_jmap_opt`) bounds its blob with the
  caller's `photo_cap` via `download_blob_capped` — the old unbounded
  `download_blob` accepted an 8-byte image under a 4-byte cap
  (`single_card_read_bounds_the_photo_blob`, control at a cap above the image).
- **EWS `SendItem` of an over-cap draft is PERMANENT** (`src/ews.rs`): the draft
  MIME download is `download_blob_capped`, so a stored draft past the ceiling
  fails identically on every retry — answering the retryable `ErrorServerBusy`
  loops the client forever. It now maps `jmap::BlobTooLarge` to
  `ErrorMessageSizeExceeded` (`send_item_reports_an_oversized_draft_as_a_permanent_size_error`).
- **Readiness distinguishes a timeout from a backend failure** (`src/main.rs`):
  `degraded_surfaces`/`calendar_surface_degraded` return
  `ReadinessProbeError::{Timeout, Backend}` instead of `()`, so a 503 says
  "timed out" only when the deadline expired and "failed" when the backend
  answered with an error (`readiness_fails_when_the_capability_lookup_stalls_past_the_deadline`
  + the existing backend-failure test). Both remain 503 — this is message and
  log fidelity, not a new success branch.
- **The concurrent memory-ceiling test can actually fail** (`tests/concurrent_memory_ceiling.rs`):
  the barrier is `CONCURRENCY` (not one fewer) and the test asserts every stream
  REACHED the cap (`arrived == CONCURRENCY`), so a whole-body reader retains
  `CONCURRENCY × BODY` (64 MiB) against a 32 MiB budget. A barrier of
  `CONCURRENCY - 1` let the streams drain one at a time and the test passed even
  with the bound removed.
- **The wall-clock TTL cache tests are not timing-fragile** (`src/jmap/cache_tests.rs`):
  the population assertion is `1..=N` live entries (a slow runner may expire the
  earliest ones), and only the post-expiry RECLAMATION is exact. The old `== N`
  could flake on a runner stalled for more than the 120 ms TTL.
- **CI correctness** (`.github/workflows/mutation.yml`, `tests/performance_gate.sh`):
  `cargo-mutants --output` names a PARENT directory (it creates `mutants.out`
  inside it), so `--output mutants.out` wrote `mutants.out/mutants.out` and the
  summary read nothing; the flag is gone. The weekly `BASE` is the PARENT of the
  oldest commit in the window (a diff FROM that commit excludes its own changes,
  and a one-commit window mutated nothing), and no commit in the window is an
  explicit empty scope. A failed `cargo mutants --list` now FAILS the job
  instead of being swallowed into "zero mutants". The perf gate distributes
  `PERF_REQUESTS` across workers with `divmod` (the remainder was dropped, and
  `concurrency > requests` ran ZERO iterations so `p95=0` passed), validates both
  inputs are positive and asserts the completed count equals `PERF_REQUESTS`.
- **Live-provisioning honesty** (`tests/stalwart/provision.py`): a JMAP
  method-level failure is `["error", …]` (it does NOT end in `/error`) and is now
  rejected; `x:SystemSettings/set` must acknowledge `updated.singleton` via
  `require_updated` — a `notUpdated` response used to print `provisioned` and
  exit 0 with the defaults unwritten. `tests/stalwart/bootstrap.sh`'s documented
  invocation puts `STALWART_KEEP=1` INSIDE the command substitution (a prefix on
  an assignment-only command does not reach the substituted process, so the
  container was removed before the tests ran).
- REFUTED with evidence: the OAB manifest ETag ALREADY covers the content
  version (`manifest_etag` hashes the payload ETag AND `content_version`, so a
  restart with a byte-identical GAL cannot answer 304 for an expired data URL);
  `sqlite_schema.sql` ALREADY carries only `PRAGMA journal_mode` (the
  `busy_timeout` override was removed; line 9 is the comment saying why).
- ACCEPTED (risk register, not silent): the router response ceiling can still
  veto an EWS mutation whose acknowledgement is rendered AFTER the commit (a
  CalDAV-backed `CreateItem` whose response echoes a huge item; the retry can
  create a second resource). Per-surface pre-render budgets are the fix and are
  tracked in ROADMAP item 18 residual (c); the EAS Sync path now refuses to START
  a collection that cannot fit, so the Contacts-page case is closed.
Gate: 2,512 green (2,333 lib + 76 bin + 3 + 1 + 14 + 6 + 5 + 4 + 10 + 15 + 11 +
16 + 8 + 1 + 8 + 1 doc), `cargo clippy --all-targets -D warnings` 0, never-crash
lints 0, rustfmt clean on every touched file, release build warning-free.

## Session notes — PR #2130 review triage after `d2739e0` (head `58f4d0a`, 2026-12-20)
Audited every review thread created after `d2739e0` (12 unresolved inline) plus
the 2 architecture findings in review `6430771428`; all 12 + both arch findings
concurred and fixed, none refuted, 10 threads resolved via GraphQL, 2 already
resolved. The performance-gate protocol workload is a documented residual.
- **Contacts receipts: refuse the batch BEFORE any write when the receipts alone
  cannot fit.** `apply_contacts_mutations` takes `max_receipt_bytes`;
  `contacts_mutation_receipt_bound(mutations)` (built with the REAL
  `render_contacts_mutation_responses`, an Add using the minted
  `contact-<32hex>` placeholder) > budget → typed `ContactsReceiptBudgetExceeded`
  → EAS Status 6 with NOTHING written. This removes the Status-6-after-writes
  path (a committed write whose receipt the router refused, lost forever). Pinned
  by `eas::tests::contacts_receipt_budget_refuses_the_batch_before_any_write`.
- **EWS email delta: build → measure → THEN commit.** `handle_sync_email_folder_items`
  renders the `SyncFolderItemsResponse`, measures `HttpBody::size_hint().exact()`,
  and answers a retryable `ErrorServerBusy` (503) BEFORE
  `set_ews_sync_state_with_seeds` / the replay cache / the flag baseline. The old
  order committed the state and CACHED the oversized page, so reducing
  `MaxChangesReturned` could never make progress. Pinned by
  `sync_email_folder_items_refuses_an_oversized_page_without_committing_state`
  (asserts the stored SyncState stays unchanged).
- **CardDAV oversized/partial-REPORT fallback: fetch every unserved member and
  pair the body with the GET's OWN ETag.** Track the multiget-served hrefs; every
  PROPFIND member NOT in that set is fetched via `get_contact_optional`, and the
  stored ETag is `get_etag.or(Some(propfind_etag))`. A partial REPORT cannot drop
  a live contact, and a concurrent edit between PROPFIND and GET cannot leave a
  stale revision the next diff suppresses. Pinned by
  `carddav::tests::fallback_listing_fetches_members_the_multiget_report_omits`.
- **`internalize_template` splits the authority on the first of `/ ? #`**, not
  `/` alone — a query-only template (`http://host?upload=/raw/{accountId}`) keeps
  its query when rebased onto the backend origin.
- **Readiness reports `calendar` degradation when the JMAP calendar WRITE gate is
  disabled and there is no CalDAV** (no writable backend). Reads still work, so it
  is degradation, not an outage.
- **Category scan is bounded by BYTES** (`CATEGORY_SCAN_MAX_LABEL_BYTES`, 1 MiB)
  as well as the 1,000-message count; over-budget fails the read closed.
- **Test-validity lessons:** the push-ack ceiling test must pad an `Unsubscribe`
  to EXACTLY the ceiling (require `Unsubscribed`) and one past (require
  `Delivered`) on both declared-length and chunked paths, else a `>`→`>=`
  mutation passes; the models lock-identity test must release contenders on an
  ABSENT key (a seeded entry hides a lookup-then-insert); the main response
  ceiling needs a 2049-vs-2048 (one-past) case, not 4096-vs-2048.
- **Residual (perf gate):** the load workers exercise only `/health/live` +
  Autodiscover; the required concurrent Ping/Sync/MAPI workload needs the A2
  live-Stalwart fixture (EAS Ping long-polls, MAPI is binary). Tracked in
  ADDITIONAL_TESTS.md A5 + ROADMAP item 22, not claimed done.
Gate: 2,523 green (2,342 lib + 78 bin + 3 + 1 + 14 + 6 + 5 + 4 + 10 + 15 + 11 +
16 + 8 + 1 + 8 + 1 doc), `cargo clippy --all-targets -D warnings` 0, never-crash
lints 0, rustfmt clean on every touched file, release build warning-free, CI
run `50653748139` green.

## Session notes — PR #2152 review triage after `f0f7791` (2026-12-25)
- Scope: every thread created after `f0f7791cb8e76687a4771c8eeb13a2bba704e20c`
  (2026-12-24T13:28:54Z), enumerated from BOTH `/pulls/2152/comments`
  (inline, incl. `in_reply_to_id`) and `/pulls/2152/reviews` (CodeRabbit's
  architecture rows live only in the review body). Result: 24 top-level
  threads (10 CodeRabbit inline, 7 code-scanning, 7 CodeAnt) + 5 review-body
  rows = 29 findings, 28 distinct. All concurred with; none refuted.
- Ingress gate (A6) now judges EVERY rule, not just HTTP(S) ones: an extra
  pathless service (`tcp://`, `unix:`, `HTTP://`) is rejected by a trailing
  `else`, a hostname-wide `http_status:404` is rejected because cloudflared
  uses the FIRST match, the hostname-less terminal `http_status:404` must
  exist exactly once and be LAST, and quoted escapes (`"\x68ttp://…"`) are
  refused by the parser instead of read literally. 40 cases.
- `deployment_connectivity.sh` takes `TUNNEL_PORT` from the origin the
  validator already proved; do NOT re-parse the service with a case-sensitive
  regex (it rejected `http://LOCALHOST:8134`, which `urlsplit` normalizes).
- Probe: `route_verdict` returns its own status (a command substitution
  discarded `FETCH_STATUS`, so a diagnostic printed another request's code);
  `expect_verdict` passes `--noproxy '*'` for every self-test request.
- The mutation harness (`/tmp/ingress_mutations.py`) must strip the trailing
  newline when deleting the terminal catch-all: `cloudflared/config.yml` has
  NO final newline, so `replace("  - service: http_status:404\n", "")` is a
  silent no-op and looks like a passing mutation.
- A9: `missing_required_checks` counts only a `name:` under a job id inside
  `jobs:`; the repair's fixers are allowlisted before execution; a no-change
  repair escalates (exit 2) instead of failing the step with nothing filed;
  the push phase runs the `$RUNNER_TEMP` copy of `scripts/ci_autofix.sh`.
- Gate on `84558a3`: `CI` 51733867708, `Coverage` 51733867901, `Deployment
  connectivity` 51733867734, `Performance` 51733867710 all green; 2,563 Rust
  tests, 90 Python cases (40 ingress + 33 A9 + 17 budget), clippy 0, rustfmt
  clean, SonarCloud 0 new issues; PR body rewritten to the §0–§16 compliance
  template with pasted output and both chat follow-ups evidenced (§10.11 and
  §4A.4).

## Session notes — PR #2152 review triage after `8cfd555` (2026-12-25)
- Scope: every thread created after `8cfd555b0171e492a7a2b36dd16e6ffcebf0b901`,
  inline AND outside-diff-range (CodeRabbit's architecture rows live only in the
  review body, so `/pulls/2152/comments` alone is not the enumeration). All
  concurred with; none refuted.
- **A repair is three runners, not two steps.** Step-level scoping is not
  isolation: a branch build script can rewrite anything a later step on the same
  runner executes, including the `$RUNNER_TEMP` copy of the repair script. The
  fixers now run in a `contents: read` job with no `GH_TOKEN` and upload a PATCH;
  a fresh `publish` job applies that patch to the authorized commit with git
  plumbing (no build script runs), validates it (modification-only, `*.rs` or
  `fuzz/Cargo.lock`), compare-and-swaps the destination (`git ls-remote`; a
  deleted ref is NOT recreated) and only then pushes.
- **A push made with the workflow token triggers no workflow**, so the repaired
  head would never be validated (and could not satisfy required checks): the
  triage explicitly dispatches the failed workflow for the branch.
- **Never put `concurrency:` on the triage workflow.** GitHub keeps one running
  and one pending member per group and REPLACES the pending one, so a
  branch-wide group drops a completion that never gets a disposition. Gate the
  record steps on "this is the newest run of this workflow on this branch+event"
  (and, for a PR, still the PR head) instead.
- **A protected default branch cannot receive an automated commit** (GH006: the
  new head has no passing required checks, and the token's push triggers no run
  that could produce them). The lockfile commit is PR-head-only; on the default
  branch a stale lockfile FAILS and escalates. The autofix path refuses the
  default branch as well.
- **cloudflared rejects ANY non-empty origin path**, including a bare `/`
  (`u.Path != ""` in `ingress/ingress.go` `validateIngress`), so the gate now
  refuses `http://localhost:8134/` too; and `originRequest.bastionMode` replaces
  the service with the bastion proxy (`else if r.Service == ServiceBastion ||
  cfg.BastionMode`), so `originRequest` is an allowlist of options that cannot
  change where the request goes.
- **Python's bare `strip()` is not YAML's whitespace.** It also removes U+00A0,
  which YAML keeps in a plain scalar: `path: ^/metrics$` + NBSP passed the gate
  as the exact deny and would never match in cloudflared, leaving the path-less
  forward below it to serve `/metrics`. Every trim in the gate is now
  space/tab-only (`test_a_no_break_space_does_not_make_a_deny_exact`).
- **`curl --max-filesize` only aborts an unknown-length transfer from 8.4.0**
  (its own docs). The probe now refuses an older curl at startup and pins the
  bound (1 MiB + 1 byte → exit 63) plus the integer version comparison
  (8.10 accepted, 8.3 refused) in `--self-test`.
- **A classic branch-protection `PUT` replaces the WHOLE policy.** `--apply` now
  snapshots `/branches/{b}/protection` first and refuses unless
  `BRANCH_PROTECTION_REPLACE=1`; the branch is percent-encoded (`release#1` is a
  valid branch name, an unencoded `#` becomes a fragment); the read-back also
  asserts force pushes/deletions blocked and conversation resolution required.
- **Benchmarks:** clear `target/criterion` after the cache restore (Criterion
  does not delete the output of a benchmark that no longer runs, so a removed
  benchmark looked present); the baseline may only come from a `push` or an
  explicit `workflow_dispatch` on `main`, and `reset_baseline: true` records a
  new baseline without comparing (an accepted slowdown cannot be "fixed" by
  re-running).
- Verification: `scripts/ci_autofix.sh prepare|publish` were exercised against a
  scratch bare repository (valid patch pushed; workflow/add patches refused;
  moved/deleted branch exit 3; default branch and missing token refused; a
  no-change prepare exits 2). Gate: 112 Python cases (50 A9 + 45 ingress + 17
  budget), `bash -n` clean, YAML parses. Rust gates not re-run in this session
  (no toolchain in the sandbox): CI is the evidence.
