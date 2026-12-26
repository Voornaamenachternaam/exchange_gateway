# CI outcomes — enforcement, triage and self-repair (A9)

A gate that nobody reads is a log, not a gate. This page says exactly what
happens to a finished run, what repairs itself, and what a human must decide.

## 1. Enforcement (`main` cannot move on a red gate, once it is applied)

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

**This is a declaration plus an offline proof, not a live guarantee.** The
repository declares the checks and `--check` proves every name is a real job, but
`main` is protected only after an administrator runs `--apply` (with a token this
repository's workflows do not hold) and the read-back asserts the policy. Until
that has happened for a given repository, a red gate blocks nothing; the live
`--apply` is therefore an operator step, verified by its own read-back, not by
this document.

`--check` is offline and token-free, and it fails when a required check name no
longer matches a workflow job `name:`. `--apply` needs a token with
`administration: write` (the workflow `GITHUB_TOKEN` cannot manage branch
protection) and asserts the read-back: the exact context set, `strict: true`, and
that force pushes and deletions are blocked while conversation resolution is
required.

**`--apply` never replaces an existing policy silently.** A `PUT` on
`/branches/{branch}/protection` replaces the WHOLE classic policy, so the script
first snapshots whatever is there to `/tmp/protection-before-<branch>.json` and
refuses to continue unless `BRANCH_PROTECTION_REPLACE=1` is set deliberately.
Without that guard an operator following this procedure would delete required PR
reviews or push restrictions that someone else added, while the read-back
reported success for the checks it did set. The branch is percent-encoded as one
path segment (`release#1` is a valid branch name).

`.github/workflows/repo-hardening.yml` runs `--check` on every dispatch and
weekly (so a rename is caught), and `--apply` only when a maintainer dispatches
it with `apply: true`.

Required: `CI`'s test job, the A8 locked-dependency job, the A1 wire-level
acceptance job, coverage, the A6 connectivity job and the A5 performance job.
Not required, on purpose: `Fuzz` (nightly and label-gated), `Mutation testing`
(label-gated), `Live Stalwart qualification` (weekly). A check that does not run
for every pull request cannot be required — an ordinary PR would have no result
to merge on.

## 2. Triage (`.github/workflows/ci-triage.yml`)

Triggered by `workflow_run: completed` for `CI`, `Coverage`,
`Deployment connectivity`, `Performance`, `Mutation testing` and `Fuzz`. The
decision is a pure function (`tests/ci_outcomes.py`, unit-tested in
`tests/ci_outcomes_tests.py`); the workflow only executes it.

| Disposition | When | What happens |
| --- | --- | --- |
| `resolve` | the run passed | the tracked issue is closed; the sticky PR comment is marked resolved |
| `ignore` | an allowlisted non-failure conclusion: `cancelled`/`stale` (superseded by a newer push), `neutral`, `skipped` | nothing, deliberately |
| `retry` | **only** infrastructure steps failed (set up, checkout, toolchain install, cache, dependency fetch) — including a `timed_out` run whose timed-out step is one of them — or a job failed outside any step (a `startup_failure`/`action_required` run reports no jobs at all) | `gh run rerun --failed`, once: a second failure of the same shape escalates |
| `autofix` | **only** mechanically fixable steps failed — `cargo fmt`, the fuzz lockfile, `clippy --fix` — on a same-repository, non-default branch, and every failed job has a failed step | `repair` produces a patch with **no credential**, `publish` applies it to the failed commit on a fresh runner, pushes, and **every required workflow** is dispatched for the repaired head (a token push starts none, and the push invalidated all of them) |
| `escalate` | everything else: a failing test, a compile error, a coverage/perf/connectivity budget, a mutant survivor, a `timed_out` run whose timed-out step is real work, an unexplained failure on the second attempt, or a conclusion this automation does not model | one deduplicated issue (branch runs) or one sticky PR comment (PR runs) naming the failing job and step |

A `timed_out` run is a failed gate: GitHub reports it instead of `failure`, and
the step that timed out carries `timed_out` as its conclusion. An unrecognised
conclusion is escalated rather than ignored — a check must be able to say "I
don't know".

Deduplication is by a marker in the body:
`ci-triage:<workflow>:<branch-slug>-<digest>`. A second failure of the same
workflow on the same branch updates the same item instead of filing a new one.
The branch name is chosen by whoever opens the pull request, so it is slugged
(anything outside `A-Za-z0-9._/-` becomes `_`) and the marker carries an
8-character SHA-256 prefix of the raw `(workflow, branch)` pair: a branch named
`x-->` cannot close the HTML comment the marker lives in, and two branches whose
names differ only outside the slug (`feature/x` vs `feature_x`) cannot share a
tracked item.

### Only the newest run changes a record

Every step that creates, updates or closes a record is gated on
`RUN_IS_CURRENT`: this run must be the newest run of the same workflow on the
same branch and event (and, for a PR, still be the PR's head commit).

A run's `pull_requests` list is empty for some runs (notably fork-origin
`pull_request` runs). The PR is then resolved from the head commit
(`GET /repos/{owner}/{repo}/commits/{sha}/pulls`), so a fork failure gets its
sticky comment instead of no record at all; repair stays disabled for forks
(`SAME_REPO`). That association can list several pull requests (one commit may be
proposed against more than one base), so the choice is not "the first open one":
`ci_outcomes.select_pr` requires the open PR whose `head.sha` is exactly the run's
commit and whose base repository is this repository, breaks a remaining tie with
the default branch, and returns nothing when the tie cannot be broken — no record
is better than a record on the wrong pull request. An older
success must not close a newer failure's issue, and an older failure must not
reopen one after the newer head went green. The branch-issue path additionally
requires `SAME_REPO`, so a fork run can never close an internal issue.

The workflow has **no `concurrency:` group**. GitHub keeps one running and one
pending member per group and REPLACES the pending one, so a branch-wide group
would drop a completion that never gets a disposition. Exclusivity is logical
(newest run wins) and the repair push is a compare-and-swap.

### What the automation is not allowed to do

- edit tested code (only `cargo fmt` / `clippy --fix` / `fuzz/Cargo.lock`);
- push to a branch it does not own (fork or scheduled run → escalate);
- push to the **default branch** (a protected branch rejects a new commit whose
  required checks have not passed — GH006 — and the workflow token triggers no
  run that could produce them) → escalate with the fix command;
- push an empty commit when a repair changes nothing (`ci_autofix.sh` exits 2);
- push when the branch has moved since the failed run (it exits 3, a no-op: the
  newer head gets its own triage) or when the branch was deleted (it is NOT
  recreated — the owner's stop wins, and the push carries an
  `--force-with-lease` of the failed commit so a deletion between the check and
  the push is not undone); exit 3 is reported **only** when a lookup succeeded
  and proved the branch moved or is gone — a fetch or lookup failure exits 1 and
  escalates instead of passing as "superseded";
- run anything but the three allowlisted fixers: `prepare` re-checks every
  command against `cargo fmt --all` / `cargo fetch --manifest-path
  fuzz/Cargo.toml` / `cargo clippy --fix ...` and refuses the rest, so a
  decision file handed to the script cannot run arbitrary code;
- publish anything but a **modification of an existing `*.rs` file or
  `fuzz/Cargo.lock`**: `publish` rejects an added, deleted, renamed or chmod-ed
  file and any other path, so a branch build script cannot smuggle a workflow or
  a script into the pushed commit;
- leave a failure unfiled: a repair that changes nothing (exit 2) or does not
  complete sets `no_change`, the escalate steps fire on it as well as on
  `escalate`, and the triage run is left red so the Actions list shows it too;
- close a pull request, merge, dismiss a review or approve anything.

The decision is made from a checkout of the **default branch**, so a failing
branch never supplies the code that decides what to do with it.

### Why the repair runs on three runners

`prepare` runs `cargo fmt` / `clippy --fix`, so it executes code from the branch
being repaired (build scripts, proc macros). Staging the script outside the
checkout is not enough: a branch build script can rewrite anything that a later
step on the same runner executes, including the staged copy. The token and the
branch therefore never share a runner:

1. `triage` — decides, retries, files/resolves the record. Runs no branch code.
   Holds `actions: write` (rerun/dispatch), `issues: write`,
   `pull-requests: write` and `contents: read`.
2. `repair` — `persist-credentials: false`, `contents: read`, no `GH_TOKEN` in
   the job env, and no write permission at all. It checks the branch out, runs
   the allowlisted fixers, and uploads a patch of the diff as an artifact.
3. `publish` — a fresh runner that checks out the **default branch**, fetches the
   authorized failed commit, applies the patch with git plumbing (no build script
   runs), validates every changed path, compare-and-swaps the destination and
   pushes. This is the only job with the token. Because `publish` leaves the
   workspace holding the **failed commit's tree**, everything a later step needs
   is staged outside it first: the repair script and the dispatch list
   (`ci_outcomes.py --dispatch-workflows`) are copied to `$RUNNER_TEMP` before the
   checkout, and the dispatch step reads them from there — otherwise it would run
   the branch's own `tests/ci_outcomes.py` with this job's write token.

The push is made with the workflow token, which does not trigger workflows, so
`publish` explicitly dispatches **every required workflow** for the repaired head
(a list that is read with `mapfile`, so a failed generation fails the step instead
of dispatching nothing)
— the push invalidated all of them, not only the one that failed, and the list is
derived from `REQUIRED_CHECKS` (`ci_outcomes.py --dispatch-workflows`), so a check
that moves to another workflow cannot be left undispached. The same applies to
the lockfile commit `ci.yml` pushes: that step dispatches the required workflows
too, so the commit it creates is validated. A maintainer must still confirm the
PR's checks/merge readiness after a repair.

`test_the_token_is_scoped_to_the_steps_that_need_it`,
`test_the_repair_runs_in_a_credential_free_job`,
`test_the_publish_job_runs_no_branch_code`,
`test_the_repair_script_holds_no_token_while_it_runs_branch_code` and
`test_the_repair_only_touches_rust_sources_and_the_fuzz_lockfile` fail if that
separation is broken.

Because the fetch in `prepare` is unauthenticated, the repository must be
public (this one is); in a private repository the fetch fails and the run
escalates, which is the safe direction.

Third-party actions in the new workflows are pinned to a commit SHA
(`test_the_new_workflows_pin_third_party_actions_to_a_commit`), and
`cargo-fuzz` is installed by pinned `cargo install` rather than an installer
action.

## 3. Gaps this closes, and how they are pinned

| Gap | Where it is fixed | Test that fails if it regresses |
| --- | --- | --- |
| A red gate blocked nothing | `scripts/apply-branch-protection.sh`, `repo-hardening.yml` | `RepositoryMatchTest.test_every_required_check_matches_the_repository`, `test_a_renamed_check_is_reported` |
| A failure was never filed or retried | `ci-triage.yml` + `tests/ci_outcomes.py` | `ClassifyTest.*`, `RenderTest.*` |
| A `timed_out` gate was ignored | `ci_outcomes.FAILED_CONCLUSIONS`/`FAILED_STEP_CONCLUSIONS` | `test_a_timed_out_run_gets_a_failure_disposition` |
| A mixed run was autofixed over an unexplained failure | `ci_outcomes.unexplained_failed_jobs` | `test_a_mixed_mechanical_and_unexplained_job_is_not_autofixed` |
| A lockfile fix landed with `[skip ci]` | `ci.yml` (commit moved after the gates, no skip marker, PR heads only) | the triage test that every gate workflow is watched |
| A direct push to the protected default branch | `ci.yml` (refuses a stale lockfile there), `ci_outcomes.classify` (autofix refuses the default branch) | `test_the_protected_default_branch_is_never_pushed_to` |
| Fuzzing only compiled | `fuzz.yml` (`cargo fuzz run`, nightly + `run-fuzz`) | `test_the_triage_workflow_watches_every_gate_workflow` |
| Benchmarks were recorded, never compared | `tests/bench_budget.py` + `performance.yml` | `bench_budget_tests.py` |
| A removed benchmark looked present in a cached result directory | `performance.yml` (`rm -rf target/criterion` before `cargo bench`) | the budget's vanished-benchmark case |
| The benchmark compared two different machines (same commit: +118.9%, then -9.1%) | `performance.yml` measures the default branch's head revision **on the same runner, in the same job**, and compares that with the candidate | `bench_budget_tests.NamedBaselineTest.*` |
| A missing `actions` permission or a failed baseline lookup passed as "no baseline" | `performance.yml` no longer calls the API for the baseline; a fetch that cannot measure it fails the gate | `bench_budget_tests.NamedBaselineTest.test_a_missing_named_baseline_is_an_error_not_a_bootstrap` |
| A fork's `main` branch supplied the baseline | the baseline revision is the default branch's head, fetched by ref | `bench_budget_tests.NamedBaselineTest.test_two_names_in_one_tree_are_collected_separately` |
| The repair step held a write token while it ran branch code | the `repair` job (no token, `contents: read`) + `ci_autofix.sh`'s `prepare`/`publish` split on two runners | `test_the_repair_runs_in_a_credential_free_job`, `test_the_repair_script_holds_no_token_while_it_runs_branch_code` |
| The push step would run a branch-supplied script (the repair checkout replaces the tree) | the trusted copy staged in `$RUNNER_TEMP` before `prepare`, and the separate `publish` runner | `test_the_repair_script_is_staged_outside_the_repository`, `test_the_publish_job_runs_no_branch_code` |
| A branch name reached a shell as code | `/tmp/key.txt` (the marker is read as data) | `test_the_branch_derived_marker_is_never_interpolated_into_a_shell_script` |
| An older run closed a newer failure's record | `RUN_IS_CURRENT` on every record step | `test_every_record_change_is_gated_on_the_newest_run` |
| A pending triage run was replaced by the concurrency group | no `concurrency:` block | `test_the_triage_workflow_has_no_concurrency_group` |
| The publisher could recreate a deleted branch | `ci_autofix.sh publish` (`git ls-remote` compare-and-swap) | `test_the_repair_push_is_a_compare_and_swap` |
| The repaired head was never validated | the dispatch step in `publish` (every required workflow) | `test_the_publish_job_dispatches_every_required_workflow` |
| The lockfile commit had no check result | `ci.yml` dispatches the required workflows for the pushed head | `test_the_lockfile_push_dispatches_the_required_workflows` |
| A fork run with `pull_requests: []` had no destination | the PR resolved from the head commit in `ci-triage.yml` | `test_a_fork_run_with_no_pull_requests_resolves_the_pr_from_the_commit` |
| A fetch failure passed as "branch superseded" | `ci_autofix.sh` (`git ls-remote --exit-code`, exit 2 = gone, anything else = escalate) | `test_the_repair_only_reports_supersession_after_a_successful_lookup` |
| A deletion between the check and the push was undone | `ci_autofix.sh publish` (`--force-with-lease=<ref>:<failed sha>`) | `test_the_repair_push_carries_an_expected_sha_lease` |
| A long branch name made the protection snapshot unreadable | `apply-branch-protection.sh` (`mktemp -d`, short fixed names) | `test_the_protection_snapshot_name_does_not_grow_with_the_branch` |
| `--apply` replaced an existing protection policy | `apply-branch-protection.sh` (snapshot + `BRANCH_PROTECTION_REPLACE=1`) | `test_an_existing_protection_is_snapshotted_and_not_replaced_silently` |

## 4. Operating it

- A new gate workflow must be added to the `workflows:` list in
  `ci-triage.yml`; the unit test fails otherwise.
- A renamed job must be updated in `REQUIRED_CHECKS`; `--check` and the unit
  test fail otherwise.
- **Benchmark baseline.** The baseline is the head revision of the default
  branch, measured **on the same runner in the same job** as the candidate (two
  `--save-baseline` names in one Criterion directory): a hosted runner is not a
  fixed machine, and comparing an artifact recorded by another run rejected
  unchanged code. A run that *is* the default branch's head records the baseline
  and has nothing to compare against; a run that cannot fetch the baseline
  revision fails rather than passing unmeasured. `reset_baseline: true` records a
  new baseline deliberately, without comparing.
- **Branch protection.** `--apply` refuses to replace an existing policy; review
  the printed snapshot path (`<mktemp dir>/protection-before.json`) and re-run with
  `BRANCH_PROTECTION_REPLACE=1` only when the replacement is intended.
- **To triage by hand**, reproduce the decision from the same document the
  workflow builds (a raw run response is NOT enough — classification needs the
  job steps):

  ```bash
  gh api "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID"      > /tmp/run-raw.json
  gh api "repos/$GITHUB_REPOSITORY/actions/runs/$RUN_ID/jobs" > /tmp/jobs-raw.json
  jq -s --arg repo "$GITHUB_REPOSITORY" --arg default_branch main \
     --arg workflow_path "$(jq -r .path /tmp/run-raw.json)" '
     .[0] as $run | {workflow: $run.name, conclusion: $run.conclusion,
       event: $run.event, branch: $run.head_branch, default_branch: $default_branch,
       workflow_path: $workflow_path, head_sha: $run.head_sha, url: $run.html_url,
       attempt: ($run.run_attempt // 1),
       same_repo: (($run.head_repository.full_name // "") == $repo),
       jobs: [.[1].jobs[] | {name: .name, conclusion: .conclusion,
         steps: [.steps[]? | {name: .name, conclusion: .conclusion}]}]}' \
     /tmp/run-raw.json /tmp/jobs-raw.json > /tmp/run.json
  python3 tests/ci_outcomes.py --decide /tmp/run.json
  ```

  `same_repo` is derived exactly as the workflow derives it (a fork PR therefore
  reproduces `escalate`, not `autofix`). A run whose `pull_requests` list is empty
  needs the PR resolved from `head_sha` first, as the workflow does:

  ```bash
  gh api "repos/$GITHUB_REPOSITORY/commits/$(jq -r .head_sha /tmp/run-raw.json)/pulls" \
    --jq '[.[] | select(.state == "open")][0].number // empty'
  ```
