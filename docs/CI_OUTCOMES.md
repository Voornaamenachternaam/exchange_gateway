# CI outcomes — enforcement, triage and self-repair (A9)

A gate that nobody reads is a log, not a gate. This page says exactly what
happens to a finished run, what repairs itself, and what a human must decide.

## 1. Enforcement (`main` cannot move on a red gate)

`main` had no protection: `required_status_checks.enforcement_level` was `off`,
there were no rulesets, so a failing gate decorated a pull request and blocked
nothing.

The required checks are declared once, in `tests/ci_outcomes.py`
(`REQUIRED_CHECKS`), and applied by `scripts/apply-branch-protection.sh`:

```bash
bash scripts/apply-branch-protection.sh --check    # offline: every name is a real job
BRANCH_PROTECTION_TOKEN=<admin token> \
  GITHUB_REPOSITORY=owner/repo \
  bash scripts/apply-branch-protection.sh --apply  # PUT, then read back and assert
```

`--check` is offline and token-free, and it fails when a required check name no
longer matches a workflow job `name:`. `--apply` needs a token with
`administration: write` (the workflow `GITHUB_TOKEN` cannot manage branch
protection) and asserts the read-back: the exact context set and `strict: true`
(a stale branch must re-run the gate before it can merge).

`.github/workflows/repo-hardening.yml` runs `--check` on every dispatch and
weekly (so a rename is caught), and `--apply` only when a maintainer dispatches
it with `apply: true`.

Required: `CI`'s test job, the A8 locked-dependency job, the A1 wire-level
acceptance job, coverage, the A6 connectivity job and the A5 performance job.
Not required, on purpose: `Fuzz` (nightly and label-gated), `Mutation testing`
(label-gated), `Live Stalwart qualification` (weekly).

## 2. Triage (`.github/workflows/ci-triage.yml`)

Triggered by `workflow_run: completed` for `CI`, `Coverage`,
`Deployment connectivity`, `Performance`, `Mutation testing` and `Fuzz`. The
decision is a pure function (`tests/ci_outcomes.py`, unit-tested in
`tests/ci_outcomes_tests.py`); the workflow only executes it.

| Disposition | When | What happens |
| --- | --- | --- |
| `resolve` | the run passed | the tracked issue is closed; the sticky PR comment is marked resolved |
| `ignore` | `cancelled`/`stale` (superseded by a newer push), `neutral`, `skipped` | nothing, deliberately |
| `retry` | **only** infrastructure steps failed (set up, checkout, toolchain install, cache, dependency fetch) | `gh run rerun --failed`, once: a second failure escalates |
| `autofix` | **only** mechanically fixable steps failed — `cargo fmt`, the fuzz lockfile, `clippy --fix` — on a same-repository, non-scheduled branch | `scripts/ci_autofix.sh` repairs, commits, pushes **without `[skip ci]`**, and the push re-runs the gate |
| `escalate` | everything else: a failing test, a compile error, a coverage/perf/connectivity budget, a mutant survivor | one deduplicated issue (branch runs) or one sticky PR comment (PR runs) naming the failing job and step |

Deduplication is by a marker in the body: `ci-triage:<workflow>:<branch>`. A
second failure of the same workflow on the same branch updates the same item
instead of filing a new one.

### What the automation is not allowed to do

- edit tested code (only `cargo fmt` / `clippy --fix` / `fuzz/Cargo.lock`);
- push to a branch it does not own (fork or scheduled run → escalate);
- push an empty commit when a repair changes nothing (`ci_autofix.sh` exits 2);
- push when the branch has moved since the failed run (it exits 3, a no-op:
  the newer head gets its own triage);
- close a pull request, merge, dismiss a review or approve anything.

The script checks out the **default branch** for the decision logic, so a
failing branch never supplies the code that decides what to do with it.

## 3. Gaps this closes, and how they are pinned

| Gap | Where it is fixed | Test that fails if it regresses |
| --- | --- | --- |
| A red gate blocked nothing | `scripts/apply-branch-protection.sh`, `repo-hardening.yml` | `RepositoryMatchTest.test_every_required_check_matches_the_repository`, `test_a_renamed_check_is_reported` |
| A failure was never filed or retried | `ci-triage.yml` + `tests/ci_outcomes.py` | `ClassifyTest.*`, `RenderTest.*` |
| A lockfile fix landed with `[skip ci]` | `ci.yml` (commit moved after the gates, no skip marker) | the triage test that every gate workflow is watched |
| Fuzzing only compiled | `fuzz.yml` (`cargo fuzz run`, nightly + `run-fuzz`) | `test_the_triage_workflow_watches_every_gate_workflow` |
| Benchmarks were recorded, never compared | `tests/bench_budget.py` + `performance.yml` | `bench_budget_tests.py` |

## 4. Operating it

- A new gate workflow must be added to the `workflows:` list in
  `ci-triage.yml`; the unit test fails otherwise.
- A renamed job must be updated in `REQUIRED_CHECKS`; `--check` and the unit
  test fail otherwise.
- To bootstrap or replace the benchmark baseline, run the `Performance` workflow
  on `main` once: the artifact `performance` of the latest green `main` run is
  what the next run compares against.
- To triage by hand, reproduce the decision:
  `python3 tests/ci_outcomes.py --decide run.json`.
