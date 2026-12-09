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
6. Every changed data transform / hot path has a numeric row in §6.
7. Every accepted risk is in §11 with justification and tracking. "None"
   requires a justification.
8. Do NOT open the PR until every MERGE BLOCKER box in §0 is ticked.
-->

## 0. MERGE BLOCKERS — all must be ticked
- [ ] §1–§15 are filled with real content (no blanks, no unjustified N/A).
- [ ] §4 has one row per requirement bullet.
- [ ] §6 has one numeric row per changed transform / hot path.
- [ ] §7 and §10 contain PASTED output, not assertions.
- [ ] §11 lists every accepted risk (or "none" + justification).
- [ ] §12 is explicit and non-empty.
- [ ] §16 reviewer verification is complete before merge.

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
| File | +/- | Purpose | Public API? | DB schema? | Config/env? | Wire/protocol? |
|---|---|---|---|---|---|---|
| | | | | | | |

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
| Input | Source | Max size assumed | Bound / parse guard | Failure mode (typed error?) |
|---|---|---|---|---|
| | | | | |

## 6. Resource & performance analysis — one numeric row per changed transform / hot path
| Path (file::fn) | Max input | Worst-case OUTPUT = f(input) | Expansion factor | Peak allocation | Time complexity | Loop/recursion bound | Pinning test |
|---|---|---|---|---|---|---|---|
| | | | | | | | |
<!-- You MUST state worst-case output as a function of input and the expansion
     factor. A cap on INPUT is NOT a cap on OUTPUT; a size check after the
     buffer is built does NOT bound it. A non-transform row must read
     `NOT APPLICABLE: <reason>` and be confirmed by a reviewer. -->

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

## 8. Fail-closed / atomicity / idempotency — per write path
| Write path | Transaction / ordering | Failure mode | Retry idempotent? | Test |
|---|---|---|---|---|
| | | | | |
<!-- A backend/storage error MUST become a typed error, never partial success or
     Ok(empty). State the exact behavior and the test that proves it. -->

## 9. Spec fidelity
| Wire shape / status / field | Spec | Section | In-repo spec file | Test |
|---|---|---|---|---|
| | | | | |
<!-- Cite the exact [MS-*] section for every wire/status/type change. -->

## 10. Gate evidence — PASTE real output
```text
# cargo test — paste every "test result:" line
<output>

# cargo clippy --all-targets -- -D warnings
<output>

# never-crash lints (see §7)
<output>

# cargo build --release
<output>

# rustfmt --edition 2024 --check <touched files>
<output>
```

## 11. Risk register — cannot be empty
| Risk | Decision (fixed / accepted / deferred) | Justification | Why not fixed now | Owner | Tracking |
|---|---|---|---|---|---|
| | | | | | |
<!-- If truly none: write "none" and justify with what was checked. -->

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
- [ ] Other docs: (list)

## 15. Author sign-off
<!-- Ticking attests every section is accurate and every forbidden word is
     backed by evidence. -->
- [ ] I re-read the ENTIRE `git diff` and completed §4–§12 against it.

## 16. Reviewer verification — reviewer fills; required before merge
- [ ] Independently re-ran the §10 gates; output matches.
- [ ] Spot-checked §5/§6 numbers against the code (the input→output bound is real).
- [ ] Confirmed every `NOT APPLICABLE` in §4–§6 is justified.
- [ ] Reviewed §11; no silent acceptances remain.
- [ ] Decision: Approve / Request changes — (rationale)
