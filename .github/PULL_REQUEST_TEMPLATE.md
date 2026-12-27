# Pull Request — Required Compliance Record

<!--
STRICT TEMPLATE. Every section is REQUIRED. A PR that violates any rule below
is NOT reviewable and must be returned or closed.

1. Do NOT delete, reorder, or merge sections.
2. Do NOT leave a field blank, and do NOT write "-", "N/A", "tbd", "later",
   "see above", or "as needed". If a field truly does not apply, write
   `NOT APPLICABLE: <specific, verifiable reason>` — a reviewer MUST confirm it.
3. Paste REAL command output for every gate. An assertion ("tests pass") is
   rejected; evidence must show counts and exit status.
4. The words "exhaustive", "complete", "perfect", "verified", "robust",
   "safe", "fully" are FORBIDDEN unless immediately followed by the matrix and
   evidence that justify them.
5. Every requirement bullet maps to a code symbol AND a named test. A
   requirement with no test is `TEST MISSING` and must be justified in §11.
6. Every changed data transform / hot path has a numeric row in §6, and every
   claimed speedup or allocation reduction has a baseline-vs-after row in §6C.
7. Every accepted risk is in §11 with justification, tracking and a reviewer
   sign-off. "None" requires a justification.
8. Do NOT open the PR until every MERGE BLOCKER box in §0 is ticked.
9. Every review finding is triaged in §16 (fixed / refuted with evidence /
   duplicate) and every thread is resolved with a reply.
10. §6A/§6B are required when the diff touches a shared cache/registry/
    background task or a client flow spanning more than one request.
-->

## 0. MERGE BLOCKERS — all must be ticked
- [ ] §1–§16 are filled with real content (no blanks, no unjustified N/A).
- [ ] §4 has one row per requirement bullet.
- [ ] §6 has one numeric row per changed transform / hot path.
- [ ] §6A has one row per shared cache/registry/background task (or a justified NOT APPLICABLE).
- [ ] §6B has one row per client flow spanning more than one request (or a justified NOT APPLICABLE).
- [ ] §6C has a baseline-vs-after row for every claimed speedup / allocation reduction (or a justified NOT APPLICABLE).
- [ ] §7 codec-lint attestation (A1) is ticked when any file in the codec set changed (or a justified NOT APPLICABLE).
- [ ] §7 and §10 contain PASTED output, not assertions.
- [ ] §11 lists every accepted risk (or "none" + justification) with a reviewer sign-off.
- [ ] §12 is explicit and non-empty.
- [ ] CI is green on the head commit; the run URL is pasted in §10.
- [ ] Every review finding is triaged in §16 and every thread is resolved with a reply.
- [ ] §15 reviewer verification is complete before merge.
- [ ] §16 has no unresolved review finding.

## 1. Identity & scope
| Field | Value |
|---|---|
| Roadmap / issue item(s) | |
| ROADMAP.md revision (commit) | |
| Base commit | |
| Head commit | |
| Author / agent | |
| Date | |
| In scope | |
| Explicitly OUT of scope | |

## 2. Diff inventory — one row per changed file
| File | +/- | Purpose | Public API? | DB schema? | Config/env? | Wire/protocol? | New dep / E→N→R→C |
|---|---|---|---|---|---|---|---|
| | | | | | | | |
<!-- The last cell is `none` or `<crate> <version> — why E/N/R/C chose it`
     (ROADMAP.md §2). A file that adds bespoke byte-scanning, parsing or
     encoding must justify here why the existing crate (memchr / quick-xml /
     roxmltree / serde_json / …) could not do it. -->

## 3. Summary
<!-- Plain language: what changed, why, and the user-visible effect. -->

## 4. Requirement → change → test — one row per requirement bullet
| # | Requirement (verbatim bullet) | Change (file::symbol) | Test name(s) | Observable asserted |
|---|---|---|---|---|
| | | | | |
<!-- Any requirement without a test: mark TEST MISSING and justify in §11. -->

## 5. Untrusted-input inventory
<!-- Enumerate EVERY external input this diff parses/uses (JMAP/CalDAV/
     CardDAV/SMTP/HTTP/EAS/WBXML/MAPI ROPs/headers/bodies). The backend is NOT
     trusted: message/calendar/contact content is attacker-authored. -->
| Input | Source | Max size assumed | Response-body bound before decode/retain | Bound / parse guard | Failure mode (typed error?) |
|---|---|---|---|---|---|
| | | | | | |

## 6. Resource & performance analysis — one numeric row per changed transform / hot path
| Path (file::fn) | Max input | Worst-case OUTPUT = f(input) | Expansion factor | Peak allocation | Time complexity | Loop/recursion bound | Pinning test |
|---|---|---|---|---|---|---|---|
| | | | | | | | |
<!-- You MUST state worst-case output as a function of input and the expansion
     factor. A cap on INPUT is NOT a cap on OUTPUT; a size check after the
     buffer is built does NOT bound it. A non-transform row must read
     `NOT APPLICABLE: <reason>` and be confirmed by a reviewer. -->

## 6A. Concurrency, ordering & lifecycle — one row per shared cache / registry / background task
| Component | Writers/readers | Ordering rule (single-flight / generation / timestamp / lock) | Early-exit/panic cleanup | Restart path | Deterministic interleaving test |
|---|---|---|---|---|---|
| | | | | | |
<!-- A stress loop is NOT a deterministic interleaving test. Use a barrier,
     test hook or loom model. A task that exits early MUST remove or mark its
     registry entry so a later acquire starts a fresh task. -->
- [ ] No older external read can overwrite a newer cached result.
- [ ] Every await in a credential-holding task is raced against its cancellation token.
- [ ] A task that returns early removes/marks its registry entry so a later acquire restarts it.
- [ ] A registry insert cannot land after its owner's teardown.
- [ ] The test forces the interleaving with a barrier/hook/loom model; a stress loop alone is not accepted.

## 6B. Multi-request client flows — one row per flow spanning more than one request
| Flow (e.g. manifest→data, discovery→fetch, list→get) | Requests | Snapshot/version pin | Idempotency | Test |
|---|---|---|---|---|
| | | | | |
<!-- The second request MUST serve the same immutable snapshot/version or be
     idempotent. Re-reading mutable state for the second half is a finding. -->

## 6C. Performance claims — baseline vs after (one row per claimed speedup / allocation reduction)
| Path (file::fn) | Bench case (`benches/hot_paths.rs`) | Baseline | After | Δ | Throughput | Allocations / op | Machine + profile | Retained table |
|---|---|---|---|---|---|---|---|---|
| | | | | | | | | |
<!-- `NOT APPLICABLE: <reason>` is accepted for a PR that claims no speedup and
     touches no hot path. A claim with no retained numbers is REJECTED: a
     "looks faster" or an unretained bench run is not evidence (Performance.md,
     "Scope and evidence standard"). Paste the exact command used. -->
- [ ] Command pasted (same machine, same profile, `black_box`-guarded):
- [ ] The benchmark case exercises the CHANGED path (a case that would pass with the change reverted is a finding).
- [ ] No per-iteration allocation was added on the changed hot path; the reused buffer / bound is named:
- [ ] No `unsafe`/`core::arch`/`#[target_feature]` and no `-C target-cpu=native` was introduced (see §7).
- [ ] `docs/Performance.md` updated for a structural change; otherwise `NOT APPLICABLE: no structural change`.

## 7. Never-crash & hostile-input attestation (PASTE evidence)
- [ ] No `unwrap()/expect()/panic!/unreachable!/todo!/unimplemented!/unsafe` in non-test code.
      Paste: `grep -rnE '\.(unwrap|expect)\(|panic!|unreachable!|todo!|unimplemented!|unsafe' <changed files>` → (output)
      Paste: `cargo clippy --lib --bins -- -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic -D clippy::unreachable -D clippy::todo -D clippy::unimplemented` → (output)
- [ ] Every `MAX_*`/cap has boundary tests at the limit AND one past. Names:
- [ ] Every allocation bound asserts the produced size (not just "doesn't crash"). Names:
- [ ] Third-party crates on untrusted paths audited:
      | Crate | Version | Audited code (file:line) | Panic/alloc findings | Wrapper / mitigation |
      |---|---|---|---|---|
- [ ] All external bytes handled with checked/saturating arithmetic, `get()` not `[i]`, char-boundary slicing, bounded loops/recursion.
- [ ] **Codec lint policy (A1)** — every changed codec module (`AGENTS.md` → "Codec modules — strict lint policy") still starts with
      `#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects, clippy::cast_possible_truncation)]`,
      is at 0 under it, and has no production `#[allow]` (the only accepted opt-out is on a child `#[cfg(test)] mod tests;`).
      Paste: `grep -nE 'clippy::(indexing_slicing|arithmetic_side_effects|cast_possible_truncation)' <changed codec files>` → (output; every hit is the file's `#![deny(...)]` or a `cfg(test)` module allow)
      Paste: `cargo clippy --lib --bins -- -D warnings` → (output; this compiles out `cfg(test)`, so it is the production gate)
- [ ] Test validity: for each new guard/cancel/teardown test, state the mutation that must make it fail and the mechanism asserted (handler path / resolver path / live count), not just the end state.
      | Test | Mutation that must make it fail | Asserted mechanism |
      |---|---|---|
- [ ] Exact-limit semantics: if a limit is also the truncation signal, test exactly at the limit with an unknown total and state whether `len == limit` is complete or truncated.

## 8. Fail-closed / atomicity / idempotency — per write path
| Write path | Transaction / ordering | Failure mode | Retry idempotent? | Test |
|---|---|---|---|---|
| | | | | |
<!-- A backend/storage error MUST become a typed error, never partial success or
     Ok(empty). State the exact behavior and the test that proves it. -->

## 9. Spec fidelity
| Wire shape / status / field | Spec | Section | Spec quote / required value | Code value | In-repo spec file | Test |
|---|---|---|---|---|---|---|
| | | | | | | |
<!-- Cite the exact [MS-*] section for every wire/status/type change. -->
- [ ] Every derived field (serial, version, count, sort key, offset, checksum) has a row with the exact spec quote and the code's value.
- [ ] The produced bytes are parsed by an independent spec-based parser/test, not the builder's inverse.
- [ ] Every MUST clause the code deviates from is in §11 with its spec section.

## 10. Gate evidence — PASTE real output
```text
# cargo test — paste every "test result:" line
<output>

# cargo clippy --all-targets -- -D warnings
<output>

# never-crash lints (see §7)
<output>

# codec lint attributes (A1) — required when a codec file is in the diff
grep -n 'clippy::indexing_slicing' <changed codec files>
<output>

# cargo build --release
<output>

# rustfmt --edition 2024 --check <touched files>
<output>

# cargo bench --locked --bench hot_paths -- --save-baseline before   (on base)
# cargo bench --locked --bench hot_paths -- --baseline before        (on head)
<output: the changed case's time/throughput lines from both runs>

# CI on the head commit (paste run URL + status)
<output>

# new-code coverage (tool + %)
<output>
```

## 11. Risk register — cannot be empty
| Risk | Decision (fixed / accepted / deferred) | Justification | Why not fixed now | Owner | Tracking | Reviewer sign-off |
|---|---|---|---|---|---|---|
| | | | | | | |
<!-- If truly none: write "none" and justify with what was checked. No accepted
     risk may be a concurrency-ordering race without (a) a serialization/
     generation argument and (b) a named reviewer sign-off. -->

## 12. What was NOT verified
<!-- Explicit and non-empty. "Nothing" requires justification with coverage proof. -->

## 13. Deployment impact — every line must be answered
- [ ] Cloudflare Zero-Trust routes: NONE / (describe exact route changes)
- [ ] Stalwart v1.1.0 configuration: NONE / (describe exact changes)
- [ ] `docker-compose.yml`, placeholders, redacted values untouched; no `.env` file used.
- [ ] Client compatibility assessed (Classic Outlook 2408 / Outlook Android 5.2645.1).
- [ ] JMAP used where possible; every non-JMAP path justified: (list + reason)

## 14. Documentation
- [ ] `ROADMAP.md` row updated.
- [ ] `AGENTS.md` updated if a new invariant/convention was introduced.
- [ ] Grepped the repo for old limits/names touched by this diff and updated every comment/doc.
- [ ] `Performance.md` updated if a structural performance change landed; `AGENTS.md` "Performance" consulted for the rules applied.

## 15. Reviewer verification
- [ ] Reviewer confirms §4 and §6 match the diff.
- [ ] Reviewer confirms §6A/§6B interleavings and multi-request pins are correct.
- [ ] Reviewer confirms §7 tests can fail (the named mutation would break them).
- [ ] Reviewer confirms any changed codec module still carries the A1 `#![deny(...)]` set and has no production `#[allow]`.
- [ ] Reviewer confirms §9 derived fields and MUST clauses.
- [ ] Reviewer confirms §11 risks and sign-offs.
- [ ] Reviewer confirms §6C numbers are real (command reproducible, same profile) and the case drives the changed path; and that §2 records the E→N→R→C dependency decision.

## 16. Merge readiness & review triage
| Root cause | Source comment(s) | Decision (fixed / refuted with evidence / duplicate) | Evidence / commit |
|---|---|---|---|
| | | | |
<!-- Deduplicate by root cause: one row per root cause, listing every source
     comment. A bot summary that only says a human reviewer is needed is not
     itself a finding. -->
- [ ] No unresolved review finding remains; every thread has a reply and is resolved.
- [ ] CI is green on the head commit (run URL in §10).
- [ ] §0 blockers confirmed by a reviewer.

