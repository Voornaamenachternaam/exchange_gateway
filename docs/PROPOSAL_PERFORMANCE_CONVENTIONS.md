# Proposal — performance & "dependency/Rust-first" conventions in `AGENTS.md`

**Status:** APPLIED. The §6 text is now in `docs/AGENTS.md`, the §8 sentence in
`docs/ROADMAP.md`, and the §7 edits in `.github/PULL_REQUEST_TEMPLATE.md`
(same PR #2150). Also applied earlier in that PR: the `Performance.md`
toolchain label (`1.99.1` → `1.100.1`) and the unused-dependency cleanup — see
§10 items 2 and 3. Two deliberate additions to the pasted §6b text are recorded
in §11.

**Date:** 2026-12-23
**Pinned toolchain:** Rust 1.100.1 (`Cargo.toml` `rust-version`), edition 2024.

## 1. What was asked

Add a rule to `docs/AGENTS.md` that tells agents to:

- tune Rust code for speed (SIMD/SWAR, latency, throughput) instead of settling
  for default code;
- minimise allocations and copying (reuse buffers, in-place string/byte
  conversions);
- use zero-cost abstractions and iterators;

**and**, before writing custom code, first use high-quality dependencies and
the standard library. Check whether `ROADMAP.md` already says this, and if so
decide whether to move it into `AGENTS.md`.

Extended to cover the PR template: make the same expectations visible at review
time (measured before/after numbers and the dependency decision), not only in
the agent-memory file.

## 2. What the repository already contains

| Where | What it says | Verdict |
| --- | --- | --- |
| `docs/ROADMAP.md` §2 "Resolution conventions" (`:36-45`) | **E** existing dependencies → **N** new high-quality dependencies → **R** Rust 1.100.1 API / zero-cost idioms → **C** custom code | **Already covers the dependency/Rust-first half**, in its most complete form |
| `docs/AGENTS.md:21` | "Precedence for gaps: existing deps → new quality deps → Rust 1.100.1 std → custom code." | One-line summary of the same rule |
| `docs/AGENTS.md:64` (Hygiene) | "new deps are the highest-quality available and documented in the PR" | Dependency *quality* is already a review rule |
| `docs/Performance.md` | Full audit: ranked recommendations, a "Rust 1.100.1-specific opportunities" table (`Cow`, `Vec::extract_if`, `write!` into `String`, `sort_by` vs `sort_by_key`, `str::from_utf8` + `to_owned`, `LazyLock`/`const`), and a retained Criterion result table | **Evidence and technique catalogue, but not an operative rule** — it is a retrospective, and it is not referenced from `AGENTS.md` |
| `.github/workflows/ci.yml:92-96` | Criterion smoke run with `--save-baseline baseline` | A bench harness exists; nothing requires *using* it for a claim |
| `docs/ROADMAP.md` gap 22 | Load gate must produce "comparative benchmarks with retained result tables, latency/throughput/RSS budgets" | A deployment gate row, not a coding convention |

Parts of the requested text are **already implemented in the tree**, which shows
the conventions are workable here:

- `src/util.rs:143` `normalize_email` — ASCII fast path + `Cow<'_, str>`
  (`Performance.md` P3-2, delivered).
- `src/eas.rs:733` — `memchr::memmem` keeps the EAS body walk O(n)
  (`Performance.md` C6, delivered); `src/mapi/restrict.rs:1135` uses the same
  crate for its substring test.
- `src/attachment.rs:994` — `let _ = write!(xml, …)` appending into a reused
  `String` instead of `push_str(&format!(…))` (P1-8, delivered).
- `src/wbxml.rs:1433` — `std::str::from_utf8(bytes)?.to_owned()` (one copy)
  instead of `String::from_utf8(bytes.to_vec())` (two copies).

## 3. The actual gap

The dependency/Rust-first rule exists twice already. **The performance half
exists nowhere as a rule.** `Performance.md` describes yesterday's audit;
`AGENTS.md` never tells an agent that a hot path must be tuned, that per-item
allocation is a defect, or that SIMD/SWAR is expected practice. So the proposal
is: *keep* the existing E/N/R/C text where it is, and *add* a new performance
section that is shaped by this repository's constraints rather than pasted
verbatim.

The PR template has the same half-gap. Its §6 already demands a numeric row per
changed transform / hot path — but only for **bounds** (max input, worst-case
output, peak allocation, complexity). Nothing asks for a measured before/after
on a claimed speedup, and §2's per-file inventory has no place to record that a
dependency was preferred over custom code. §7 explains the change.

## 4. Decision on "move it to `AGENTS.md`"

**Decision: keep `ROADMAP.md` §2 where it is (do not move it), promote an
expanded version into `AGENTS.md`, and cross-link both ways.**

Reasons:

1. `ROADMAP.md` §3's "Required resolution" column cites the letters **E**,
   **N**, **R**, **C** as the required remedy — gap 14's row literally ends
   "… or use bounded Moka caches with expiry/capacity (**E**)." Moving the
   definitions out would leave that cell dangling.
2. `ROADMAP.md` is the gap register ("what is outstanding"); §2 is the ordering
   applied to a *gap*. `AGENTS.md` is the operative memory an agent reads on
   every task. Each file needs the rule in its own idiom.
3. `AGENTS.md:21` already carries the one-liner, so the rule is not *absent*
   from the agent file — it is under-specified. The fix is expansion plus a
   pointer to the canonical long form, not duplication of the rationale.

To keep the two copies from drifting (see `AGENTS.md` "Docs/constants in sync"),
the proposal makes `ROADMAP.md` §2 the canonical long form and has `AGENTS.md`
state the rule in imperative form with a link — it does not restate §2's
motivation prose.

## 5. Conflicts the pasted text would create (must be resolved first)

These are why the text below is not a verbatim copy of the request.

1. **"SIMD" vs `unsafe_code = "forbid"`.** `Cargo.toml:124` forbids `unsafe` in
   this crate. Hand-written SIMD needs `core::arch` intrinsics or
   `#[target_feature]` (both `unsafe`), and portable `std::simd` is not stable on
   a stable toolchain. A rule saying "use SIMD" would be unimplementable here.
   The honest, usable form: SIMD arrives via (a) crates that do runtime
   dispatch internally — `memchr` is already a dependency and already used; (b)
   loops the optimizer can auto-vectorize; (c) **SWAR in safe integer code**
   (`u64`/`u128` mask tricks), which needs no `unsafe` at all.
2. **Do not add `-C target-cpu=native`.** The release image (`Dockerfile`) must
   run on any x86-64/arm64 host; a native-tuned binary would crash with SIGILL
   elsewhere. The portable equivalent is a runtime-dispatch dependency, plus
   `target-cpu` only per deployment if an operator opts in.
3. **Precedence.** "Prioritise speed" must be explicitly subordinate to "Never
   crash" and "Untrusted input & resource bounds". A faster path that drops a
   `MAX_*` cap, skips a length check, or converts a fail-closed error into a
   partial success is a defect. Likewise `[profile.release]
   overflow-checks = false` is deliberate — an agent must not "optimise" by
   flipping safety knobs, nor flip them back.
4. **`.expect()` on `fmt::Write` would fail the gate.** The never-crash lint set
   (`-D clippy::expect_used`) forbids it; the accepted idiom in this tree is
   `let _ = write!(…)` (`src/attachment.rs:994`). `Performance.md`'s "`let _ =
   ` or `.expect()` is idiomatic" note is half-wrong for this repo and must not
   be copied.
5. **"In-place string/byte conversions" maps to `unsafe` in several cases.**
   `String::as_mut_vec`, `String::from_utf8_unchecked`, `Vec::set_len` are all
   `unsafe` (see 1). The safe toolset has to be named explicitly.
6. **Version numbers in prose drift.** "Rust v1.100.1" duplicates
   `Cargo.toml` `rust-version`, and `Performance.md` had drifted from it (its
   headings and tables said 1.99.1 until this PR corrected them; the audit's
   measurement provenance is preserved by the version note at the top of that
   file). Refer to "the pinned toolchain" instead of a number.
7. **Unqualified "prioritise speed" invites premature optimisation.** `#[inline]`
   sprinkling, `lto = "fat"`, `Box<dyn>` evasion — all need a measurement, and
   CI already provides the harness (`ci.yml:92-96`) plus a retained-results
   convention (`Performance.md` "Scope and evidence standard").

## 6. Paste-ready text

### 6a. Replace `AGENTS.md:21`

```markdown
- Precedence for gaps: existing deps → new high-quality deps → pinned-toolchain
  std / zero-cost idioms → custom code (canonical text: `ROADMAP.md` §2;
  performance rules: "Performance" below).
```

### 6b. New section — insert after `## Concurrency, lifecycle & multi-request invariants`, before `## General review checklist`

Positioning is deliberate: the cross-cutting sections then read in precedence
order — crash safety, hostile-input bounds, concurrency, performance.

```markdown
## Performance — dependency-first, Rust-first, then measured speed
Sync latency is part of correctness (a delta must fit inside the client's
timeout), but speed never outranks "Never crash" or "Untrusted input & resource
bounds": an optimisation that removes a cap, a validation or a fail-closed
check is a defect, not a win.

- **E → N → R → C, in that order.** Reuse crates already in the tree (`memchr`,
  `bytes`, `smallvec`, `phf`, `const-hex`, `itertools`, `quick-xml`,
  `roxmltree`, `serde_json`, `dashmap`, `moka`); add a maintained crate only
  where those cannot do it; use the pinned toolchain's std and zero-cost idioms
  next; write bespoke byte-scanning, parsing or encoding code last. A PR that
  adds custom scanning/parsing must say why the existing crate could not.
- **Hot paths do not allocate per iteration.** Per-request middleware,
  per-item render (`sync_delta_application_data`), per-element WBXML codec and
  per-attendee normalisation are hot. Name the reused buffer, or state the
  upper bound on allocations. Safe in-place tools: `write!`/`writeln!` into an
  existing `String` with `let _ =` (never `.expect()` — never-crash lint),
  `String::into_bytes`, `str::from_utf8(bytes)?.to_owned()` (one copy, not
  `String::from_utf8(bytes.to_vec())`), `Vec::retain`/`drain`/`extract_if`,
  `Cow<'_, str>` to borrow when nothing changes, `SmallVec` for small bounded
  working sets, `Bytes`/`BytesMut` to slice without copying, and `Arc<T>`
  returns instead of cloning session/config structs. `as_mut_vec`,
  `from_utf8_unchecked` and `set_len` are `unsafe` → forbidden.
- **Zero-cost abstractions, not boxed ones.** Return `impl Iterator`/`&[T]`,
  take `&str`/`&[u8]` in internal signatures, do not `Box<dyn Iterator>` or
  `.clone()` inside closures, do not use `sort_by_key` where the key allocates
  (`sort_by` comparing borrowed fields), and hoist constants out of loops into
  `const`/`LazyLock`/`phf` instead of rebuilding `Vec`/`String`/`format!` per
  call.
- **SIMD/SWAR within the safety policy.** Hand-written SIMD is out of scope:
  `unsafe_code = "forbid"` blocks `core::arch` and `#[target_feature]`, and
  `std::simd` is not stable. What is expected: (a) byte/substring scans go
  through `memchr` (`memmem`, `memchr_iter`), which dispatches to SIMD at
  runtime — the EAS body walk and restrict matcher already do; (b) write scans
  as loops over slices/`chunks_exact(8)` that LLVM can auto-vectorise, with no
  per-byte `String`/`Vec` growth; (c) when `memchr` cannot express the scan
  (ASCII class testing, case folding, newline counting), use SWAR on
  `u64`/`u128` — safe arithmetic, portable, and often already vectorised. Never
  add `-C target-cpu=native`: the release image must run on any x86-64/arm64
  host (runtime dispatch gives the same win portably).
- **Measure before claiming.** Every speedup lands with a
  `benches/hot_paths.rs` case (or an extension of one) and a retained table
  (baseline vs after, same machine, same profile, `black_box`-guarded) in the
  PR and, for anything structural, in `docs/Performance.md`. No timing claim
  from an unretained run — that is the standard `Performance.md` already sets.
- **Do not fight the build profile.** `lto = "thin"`, `codegen-units = 1`,
  `opt-level = 3`, `overflow-checks = false` are chosen values. A change to any
  of them needs a measurement and a portability check; a local `#[inline]`
  sweep needs one too (binary bloat costs instruction cache).
- **A new dependency is an audit.** Record the verified-latest version, why the
  existing crates fail, and audit it on untrusted paths per "Untrusted input &
  resource bounds"; conversely, do not keep a direct dependency nothing calls
  (Hygiene).
- **Perf changes keep both gates green.** The never-crash lint set, the bound
  boundary tests and the bench smoke run must still pass; a micro-optimisation
  that deletes a boundary test or a `MAX_*` check is rejected.
```

### 6c. Two one-line additions (so the new section is actually enforced)

In `## General review checklist`, add:

```markdown
- **Hot-path cost.** Does the changed hot path allocate per iteration, rebuild a
  constant, clone a shared struct, or scan bytes without `memchr`? If a speedup
  is claimed, where is the measured before/after table?
```

In `## Definition of Done`, extend item 4 ("Gate evidence") with:

```markdown
   plus, for any performance-touching change, the `benches/hot_paths.rs` case and
   the retained baseline-vs-after table.
```

## 7. `PULL_REQUEST_TEMPLATE.md` changes

The template is the enforcement point: `AGENTS.md` states the rule, the PR
template makes a reviewer see the evidence. It already has §6 (bounds) and
§6A/§6B (concurrency, multi-request), so the missing piece is exactly the new
material — **measured** speed/allocation deltas and the dependency record. Every
edit below preserves the existing numbering: the template forbids authors from
reordering sections, so new content uses the established letter suffix (`§6C`)
and existing bullets are *extended*, never renumbered.

Template section numbers (§0–§16, §6A–§6C) are quoted as the template's own;
this proposal's sections are numbered by its headings.

### 7a. Amend the header rules and §0 merge blockers

Rule 6 (`:18`) becomes:

```markdown
6. Every changed data transform / hot path has a numeric row in §6, and every
   claimed speedup or allocation reduction has a baseline-vs-after row in §6C.
```

Add to §0 (after the §6B bullet):

```markdown
- [ ] §6C has a baseline-vs-after row for every claimed speedup / allocation
      reduction (or a justified NOT APPLICABLE).
```

### 7b. New §6C — insert after §6B, before §7

```markdown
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
```

### 7c. §2 diff inventory — record the dependency decision

Add one column to the §2 table so "dependencies before custom code" is visible
per PR:

```markdown
| File | +/- | Purpose | Public API? | DB schema? | Config/env? | Wire/protocol? | New dep / E→N→R→C |
```

and add a note beneath the table (it currently has none):

```markdown
<!-- The last cell is `none` or `<crate> <version> — why E/N/R/C chose it`
     (ROADMAP.md §2). A file that adds bespoke byte-scanning, parsing or
     encoding must justify here why the existing crate (memchr / quick-xml /
     roxmltree / serde_json / …) could not do it. -->
```

The §2 table row template also needs the extra cell:

```markdown
| | | | | | | | |
```

### 7d. §10 gate evidence — add the bench block

Append to the §10 code block, before the CI line:

```text
# cargo bench --locked --bench hot_paths -- --save-baseline before   (on base)
# cargo bench --locked --bench hot_paths -- --baseline before        (on head)
<output: the changed case's time/throughput lines from both runs>
```

### 7e. §14 documentation

Add:

```markdown
- [ ] `Performance.md` updated if a structural performance change landed; `AGENTS.md` "Performance" consulted for the rules applied.
```

### 7f. §15 reviewer verification

Add:

```markdown
- [ ] Reviewer confirms §6C numbers are real (command reproducible, same profile) and the case drives the changed path; and that §2 records the E→N→R→C dependency decision.
```

### 7g. Decisions baked into the template edits

- **Conditional, not unconditional.** A §6C row for every PR would be noise and
  would train authors to paste `NOT APPLICABLE`. It is required exactly when a
  speed/allocation claim is made, with the template's own
  `NOT APPLICABLE: <reason>` convention for the rest.
- **No bench gate in CI.** `.github/workflows/ci.yml:92-96` already saves a
  criterion baseline, but a shared hosted runner is too noisy for a pass/fail
  threshold; making it a gate would produce flaky reds and pressure authors to
  weaken the test. The retained table is a review artifact, matching
  `Performance.md`'s evidence standard and ROADMAP gap 22's "retained result
  tables".
- **The template cannot enforce `memchr`-vs-hand-rolled.** §2's last column can
  only require the author to state the decision, which is what the reviewer
  needs; an automated check would need an allow/edit-distance analysis that does
  not exist.

## 8. Optional, minimal `ROADMAP.md` touch

One sentence in §2, so the two files point at each other and cannot drift:

```markdown
Performance rules (allocation-free hot paths, SIMD/SWAR policy, measurement) are
in `AGENTS.md` → "Performance"; the E/N/R/C letters above remain the canonical,
roadmap-facing form.
```

Nothing is deleted from `ROADMAP.md`. The §3 cells that cite **E**/**N**/**R**/**C**
stay valid.

## 9. What would change if this is accepted

| File | Change | Location |
| --- | --- | --- |
| `docs/AGENTS.md` | Expand the precedence one-liner, add cross-links | line 21 |
| `docs/AGENTS.md` | New `## Performance …` section | after the concurrency section, before the review checklist |
| `docs/AGENTS.md` | One review-checklist bullet, one DoD clause | "General review checklist", DoD item 4 |
| `.github/PULL_REQUEST_TEMPLATE.md` | Extend rule 6; add a §0 blocker | `:18`, §0 |
| `.github/PULL_REQUEST_TEMPLATE.md` | New §6C (perf claims), after §6B | §6B→§7 boundary |
| `.github/PULL_REQUEST_TEMPLATE.md` | §2 dependency column, §10 bench block, §14 bullet, §15 checkbox | as in §7 above |
| `docs/ROADMAP.md` | One cross-reference sentence | §2 |

No source code, `Cargo.toml`, or CI change is implied.

Note: `.gitignore:22` ignores `*.md` while `docs/*.md` is already tracked, so a
new `docs/*.md` file needs `git add -f` (this proposal included). Editing an
already-tracked `.md` file is unaffected — including
`.github/PULL_REQUEST_TEMPLATE.md`, which `.gitignore` re-includes explicitly
(`!/.github/PULL_REQUEST_TEMPLATE.md`, `:24`).

## 10. Open items

1. **DONE in this PR — text applied.** `docs/AGENTS.md` (line-21 precedence
   bullet, new "Performance" section, review-checklist bullet, DoD item 4),
   `docs/ROADMAP.md` §2 cross-reference, and `.github/PULL_REQUEST_TEMPLATE.md`
   (rule 6, §0 blocker, §6C, §2 column, §10 bench block, §14 bullet, §15
   checkbox).
2. **DONE in this PR — `Performance.md` version.** Every `1.99.1` label is now
   `1.100.1`, matching `Cargo.toml` `rust-version`. The audit ran on 1.99.1, so
   a "Version note" at the top of the file records that the numbers and pasted
   gate outputs are the original run and were not re-measured — a version bump
   must not silently rewrite measurement provenance.
3. **DONE in this PR — unused dependencies.** Re-verified every direct and dev
   dependency by identifier across `src/`, `tests/`, `benches/`, `build.rs`
   (the `Performance.md` P3-5 list is stale: `flate2`, `axum-extra`, `base64ct`,
   `bstr`, `itoa`, `ryu` were already removed; `tower` is used by
   `src/main.rs`, `memchr` by three files, `rustls-webpki` by `src/eas_cert.rs`
   through its `webpki` crate name). Two dev-dependencies were genuinely
   unreferenced:
   - `pretty_assertions` — removed.
   - `tokio-test` — **not a plain removal.** It was never named in code, but it
     silently enabled `tokio/test-util`, which `#[tokio::test(start_paused =
     true)]` (`src/mapi/handler/tests.rs:810`) needs; deleting it alone broke
     the lib-test build (E0599 `start_paused`). It is replaced by an explicit
     `tokio = { features = ["test-util"] }` dev-dependency, so the feature is
     now declared instead of arriving as a side effect of a dead crate.
4. Whether to add `-W clippy::perf` as an explicit lint: it is warn-by-default,
   and `ci.yml` already runs `clippy --all-targets -- -D warnings`, so it is
   already enforced. No change recommended; noted so nobody adds a redundant
   flag later.
5. **DECIDED — §6C "allocations / op" stays manual.** `benches/hot_paths.rs`
   measures time only (Criterion 0.8). Instrumenting it with a counting global
   allocator (`stats_alloc`/`dhat`) would add a per-allocation cost to the very
   hot path being measured and perturb the timings the table exists to report,
   for a number a reviewer can already derive from the §6 worst-case row. The
   §6C cell therefore cites the §6 row (or a per-case `Vec::capacity`
   assertion); if allocation regression tracking is wanted later, it belongs in
   a separate `--features bench-alloc` bench binary, not in `hot_paths`.

## 11. Deviations from the pasted text (recorded, not silent)

Two additions were made while applying §6b; both are verifiable in the tree and
neither changes a rule:

1. The SIMD/SWAR bullet names the two precedent sites it refers to
   (`src/eas.rs:733`, `src/mapi/restrict.rs:1135`) instead of saying "already do",
   so a reader can check the claim.
2. The "a new dependency is an audit" bullet records the `tokio-test` lesson from
   this PR (§10.3): a dev-dependency that exists only to toggle a feature is
   replaced by that feature on the real crate, not kept as a dead crate.
