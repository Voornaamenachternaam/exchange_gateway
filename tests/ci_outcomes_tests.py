"""Tests for `ci_outcomes` (ADDITIONAL_TESTS A9).

Every test names the mutation it catches; the two *_matches_the_repository
tests are the ones that fail when a workflow is renamed and the gate, the
required-check list or the fixer map silently stops matching reality.
"""

from __future__ import annotations

import json
import pathlib
import re
import unittest

import ci_outcomes as co

ROOT = pathlib.Path(__file__).resolve().parent.parent
TRIAGE_WORKFLOW = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")


def job_block(name):
    """The YAML text of one job (from `  <name>:` to the next job at that indent)."""
    start = TRIAGE_WORKFLOW.index(f"\n  {name}:\n")
    rest = TRIAGE_WORKFLOW[start + 1 :]
    lines = rest.splitlines()
    kept = [lines[0]]
    for line in lines[1:]:
        if re.match(r"^  [\w.-]+:\s*$", line):
            break
        kept.append(line)
    return "\n".join(kept)


def step_blocks(text):
    """Split a job's `steps:` list into one text block per `- name:` entry."""
    blocks = []
    current = None
    for line in text.splitlines():
        if re.match(r"^\s{6}- ", line) or re.match(r"^\s{6}-\s", line):
            if current:
                blocks.append("\n".join(current))
            current = [line]
        elif current is not None:
            current.append(line)
    if current:
        blocks.append("\n".join(current))
    return blocks


def run_doc(conclusion="failure", event="pull_request", same_repo=True, attempt=1, jobs=None, branch="feature-x", workflow="CI", default_branch="main"):
    return {
        "workflow": workflow,
        "conclusion": conclusion,
        "event": event,
        "branch": branch,
        "default_branch": default_branch,
        "same_repo": same_repo,
        "attempt": attempt,
        "url": "https://github.com/o/r/actions/runs/1",
        "head_sha": "0123456789abcdef0123",
        "jobs": jobs if jobs is not None else [],
    }


def job(name, conclusion, failing_steps=()):
    steps = [{"name": "Checkout code", "conclusion": "success"}]
    steps.extend({"name": step, "conclusion": "failure"} for step in failing_steps)
    steps.append({"name": "Run cargo test", "conclusion": "success"})
    return {"name": name, "conclusion": conclusion, "steps": steps}


class ClassifyTest(unittest.TestCase):
    def test_a_passing_run_resolves_the_tracked_failure(self):
        # Catches: dropping the resolve branch, which would leave a closed-out
        # issue open forever after a green run.
        self.assertEqual(co.classify(run_doc(conclusion="success"))["action"], "resolve")

    def test_cancelled_and_stale_runs_are_ignored(self):
        # Catches: treating a superseded run as a failure (one issue per push).
        for conclusion in ("cancelled", "stale"):
            with self.subTest(conclusion=conclusion):
                self.assertEqual(co.classify(run_doc(conclusion=conclusion))["action"], "ignore")

    def test_neutral_and_skipped_are_not_failures(self):
        # Catches: filing an issue for a job that was skipped on purpose.
        for conclusion in ("neutral", "skipped"):
            with self.subTest(conclusion=conclusion):
                self.assertEqual(co.classify(run_doc(conclusion=conclusion))["action"], "ignore")

    def test_an_unmodelled_conclusion_is_escalated_not_dropped(self):
        # Catches: reading an unknown (or empty) conclusion as "no failure", which
        # silently drops the run - the opposite of a fail-closed triage.
        for conclusion in ("", "weird-future-conclusion"):
            with self.subTest(conclusion=conclusion):
                decision = co.classify(run_doc(conclusion=conclusion))
                self.assertEqual(decision["action"], "escalate")
                self.assertIn("not one this automation models", decision["reason"])

    def test_a_timed_out_run_gets_a_failure_disposition(self):
        # Catches: GitHub reporting a timed-out gate as `timed_out` instead of
        # `failure`, which used to return `ignore` and leave the gate untriaged.
        timed_out = [{"name": "J", "conclusion": "timed_out", "steps": [{"name": "Run cargo test", "conclusion": "timed_out"}]}]
        decision = co.classify(run_doc(conclusion="timed_out", attempt=2, jobs=timed_out))
        self.assertEqual(decision["action"], "escalate")
        self.assertIn("Run cargo test", decision["reason"])
        infra = [{"name": "J", "conclusion": "timed_out", "steps": [{"name": "Checkout code", "conclusion": "timed_out"}]}]
        self.assertEqual(co.classify(run_doc(conclusion="timed_out", jobs=infra))["action"], "retry")

    def test_a_startup_failure_is_a_failure_disposition(self):
        # Catches: `startup_failure`/`action_required` being ignored, so a gate
        # that never ran looked like a run with nothing to do.
        for conclusion in ("startup_failure", "action_required"):
            with self.subTest(conclusion=conclusion):
                decision = co.classify(run_doc(conclusion=conclusion, attempt=2))
                self.assertEqual(decision["action"], "escalate")

    def test_infrastructure_only_failure_is_retried_once(self):
        # Catches: escalating a runner/tooling break as a code defect.
        decision = co.classify(run_doc(jobs=[job("J", "failure", ["Checkout code"])]))
        self.assertEqual(decision["action"], "retry")
        self.assertIn("infrastructure", decision["reason"])

    def test_infrastructure_failure_twice_escalates(self):
        # Catches: an unbounded retry loop.
        decision = co.classify(run_doc(attempt=2, jobs=[job("J", "failure", ["Checkout code"])]))
        self.assertEqual(decision["action"], "escalate")

    def test_job_failed_outside_any_step_is_retried_then_escalated(self):
        # Catches: calling a runner loss "success" (no failing step to match).
        jobs = [{"name": "J", "conclusion": "failure", "steps": [{"name": "Run cargo test", "conclusion": "success"}]}]
        self.assertEqual(co.classify(run_doc(jobs=jobs))["action"], "retry")
        self.assertEqual(co.classify(run_doc(attempt=2, jobs=jobs))["action"], "escalate")

    def test_formatting_drift_on_a_writable_branch_is_autofixed(self):
        # Catches: filing an issue for `cargo fmt` drift, which the machine can
        # repair without judgement.
        decision = co.classify(run_doc(jobs=[job("J", "failure", ["Run cargo fmt"])]))
        self.assertEqual(decision["action"], "autofix")
        self.assertEqual(decision["fixers"], ["cargo fmt --all"])

    def test_fuzz_lockfile_drift_is_autofixed(self):
        # Catches: dropping the lockfile repair, which made the old workflow
        # commit with [skip ci] instead.
        decision = co.classify(run_doc(event="push", jobs=[job("J", "failure", ["Validate fuzz lockfile"])]))
        self.assertEqual(decision["action"], "autofix")
        self.assertEqual(decision["fixers"], ["cargo fetch --manifest-path fuzz/Cargo.toml"])

    def test_fork_and_scheduled_runs_are_never_written_to(self):
        # Catches: pushing to a branch this repository does not own.
        for kwargs in ({"same_repo": False}, {"event": "schedule"}):
            with self.subTest(**kwargs):
                decision = co.classify(run_doc(jobs=[job("J", "failure", ["Run cargo fmt"])], **kwargs))
                self.assertEqual(decision["action"], "escalate")
                self.assertIn("not writable", decision["reason"])
                self.assertEqual(decision["fixers"], ["cargo fmt --all"])

    def test_the_protected_default_branch_is_never_pushed_to(self):
        # Catches: an autofix push to `main`, which GitHub rejects with GH006
        # (the new commit has no passing required checks) and which the workflow
        # token cannot re-trigger; the repair must escalate instead.
        for event in ("push", "pull_request"):
            with self.subTest(event=event):
                decision = co.classify(
                    run_doc(event=event, branch="main", jobs=[job("J", "failure", ["Run cargo fmt"])])
                )
                self.assertEqual(decision["action"], "escalate")
                self.assertIn("protected default branch", decision["reason"])
                self.assertEqual(decision["fixers"], ["cargo fmt --all"])

    def test_an_unknown_default_branch_is_not_written_to(self):
        # Catches: guessing the branch is writable when the run document does not
        # say which branch is protected (fail closed).
        for default_branch in ("", None):
            with self.subTest(default_branch=default_branch):
                decision = co.classify(
                    run_doc(default_branch=default_branch, jobs=[job("J", "failure", ["Run cargo fmt"])])
                )
                self.assertEqual(decision["action"], "escalate")

    def test_a_mixed_mechanical_and_unexplained_job_is_not_autofixed(self):
        # Catches: repairing the formatting in one job while another job failed
        # with no failing step, which would hide the unexplained failure behind a
        # new head that fails again.
        jobs = [
            job("J", "failure", ["Run cargo fmt"]),
            {"name": "K", "conclusion": "failure", "steps": [{"name": "Run cargo test", "conclusion": "success"}]},
        ]
        decision = co.classify(run_doc(jobs=jobs))
        self.assertEqual(decision["action"], "retry")
        self.assertIn("K", decision["reason"])
        self.assertEqual(co.classify(run_doc(attempt=2, jobs=jobs))["action"], "escalate")

    def test_mixed_mechanical_and_real_failures_escalate(self):
        # Catches: auto-pushing a formatting fix over an unexplained test
        # failure, which would hide the failure behind a new head.
        jobs = [job("J", "failure", ["Run cargo fmt", "Run cargo test"])]
        decision = co.classify(run_doc(jobs=jobs))
        self.assertEqual(decision["action"], "escalate")
        self.assertEqual(decision["fixers"], [])

    def test_test_failure_escalates(self):
        # Catches: any auto-fix path that could touch tested code.
        decision = co.classify(run_doc(jobs=[job("J", "failure", ["Run cargo test"])]))
        self.assertEqual(decision["action"], "escalate")
        self.assertIn("Run cargo test", decision["reason"])

    def test_an_unreadable_attempt_never_causes_a_retry_loop(self):
        # Catches: `int("x")` crashing the triage step, or a garbage attempt
        # being read as 1 and retried forever.
        doc = run_doc(jobs=[job("J", "failure", ["Checkout code"])])
        doc["attempt"] = "not-a-number"
        self.assertEqual(co.attempt_of(doc), co.MAX_ATTEMPTS)
        self.assertEqual(co.classify(doc)["action"], "escalate")
        doc["attempt"] = None
        self.assertEqual(co.attempt_of(doc), 1)

    def test_dedupe_key_ignores_the_run_and_tracks_workflow_and_branch(self):
        # Catches: one issue per push instead of one per (workflow, branch).
        first = co.classify(run_doc(jobs=[job("J", "failure", ["Run cargo test"])]))
        second = co.classify(
            run_doc(branch="feature-x", jobs=[job("J", "failure", ["Run cargo test"])], workflow="CI")
        )
        other = co.classify(
            run_doc(branch="feature-y", jobs=[job("J", "failure", ["Run cargo test"])])
        )
        self.assertEqual(first["key"], second["key"])
        self.assertNotEqual(first["key"], other["key"])
        self.assertTrue(first["key"].startswith("ci-triage:CI:feature-x-"))
        # The marker is written into an HTML comment, so a hostile branch name
        # must not be able to close it, and two branches whose names differ only
        # outside the slug must not share a tracked item.
        hostile = co.classify(
            run_doc(branch="x-->#pwned", jobs=[job("J", "failure", ["Run cargo test"])])
        )
        self.assertNotIn("-->", hostile["key"])
        self.assertNotIn("\n", hostile["key"])
        self.assertNotEqual(
            co.classify(run_doc(branch="feature/x", jobs=[job("J", "failure", ["Run cargo test"])]))["key"],
            co.classify(run_doc(branch="feature_x", jobs=[job("J", "failure", ["Run cargo test"])]))["key"],
        )


class RenderTest(unittest.TestCase):
    def test_body_carries_the_marker_the_run_link_and_the_failing_steps(self):
        # Catches: a body without the dedupe marker, which would make every run
        # file a new issue.
        run = run_doc(jobs=[job("Run cargo test, clippy, fmt, and fuzz check", "failure", ["Run cargo test"])])
        body = co.render(run, co.classify(run))
        self.assertIn(co.classify(run)["key"], body)
        self.assertIn("https://github.com/o/r/actions/runs/1", body)
        self.assertIn("| Run cargo test, clippy, fmt, and fuzz check | Run cargo test |", body)
        self.assertIn("closes by itself", body)

    def test_body_lists_the_repair_commands_when_it_cannot_write(self):
        # Catches: an escalation that leaves the reader without the fix command.
        run = run_doc(same_repo=False, jobs=[job("J", "failure", ["Run cargo fmt"])])
        body = co.render(run, co.classify(run))
        self.assertIn("cargo fmt --all", body)

    def test_body_escapes_a_branch_supplied_job_name(self):
        # Catches: a pull request naming a job `a | b` (or with a backtick or a
        # newline) breaking out of the table/code span and writing arbitrary
        # markdown into the issue body.
        doc = run_doc(
            jobs=[job("a | b\n## injected", "failure", ["step `x` | y"])],
            workflow="CI` | `x",
        )
        body = co.render(doc, co.classify(doc))
        self.assertIn("| a \\| b ## injected |", body)
        self.assertNotIn("| a | b", body)
        self.assertNotIn("\n## injected", body)
        self.assertNotIn("`x`", body)

    def test_body_reports_a_job_that_failed_outside_any_step(self):
        # Catches: an empty table for a job-level failure.
        jobs = [{"name": "J", "conclusion": "failure", "steps": []}]
        run = run_doc(attempt=2, jobs=jobs)
        self.assertIn("(job failed outside any step)", co.render(run, co.classify(run)))

    def test_body_lists_the_unexplained_job_next_to_a_failed_step(self):
        # Catches: the mixed run whose body lists only the failed step, hiding the
        # job that failed outside any step from the human who must decide.
        jobs = [
            job("J", "failure", ["Run cargo test"]),
            {"name": "K", "conclusion": "failure", "steps": [{"name": "Run cargo test", "conclusion": "success"}]},
        ]
        run = run_doc(attempt=2, jobs=jobs)
        body = co.render(run, co.classify(run))
        self.assertIn("| J | Run cargo test |", body)
        self.assertIn("| K | (job failed outside any step) |", body)


class PayloadTest(unittest.TestCase):
    def test_payload_requires_every_check_and_blocks_force_pushes(self):
        # Catches: a protection body that drops a check or allows force pushes.
        payload = co.github_payload()
        self.assertEqual(sorted(payload["required_status_checks"]["contexts"]), sorted(co.REQUIRED_CHECKS))
        self.assertTrue(payload["required_status_checks"]["strict"])
        self.assertFalse(payload["allow_force_pushes"])
        self.assertFalse(payload["allow_deletions"])

    def test_payload_is_json_serialisable(self):
        # Catches: a non-serialisable value reaching the curl call.
        json.dumps(co.github_payload())


class RepositoryMatchTest(unittest.TestCase):
    def test_every_required_check_matches_the_repository(self):
        # Catches: renaming a job (or adding a check to the list) so that the
        # branch would be protected by a check name that never reports.
        texts = co.workflow_texts(ROOT)
        self.assertEqual(co.missing_required_checks(texts), [])

    def test_a_renamed_check_is_reported(self):
        # Catches: a checker that always passes (the failure mode of A6's old
        # line regex): the required name is absent, so it must be reported.
        texts = co.workflow_texts(ROOT)
        with_repo = co.missing_required_checks(texts)
        self.assertEqual(with_repo, [])
        renamed = [t.replace("name: Run cargo test, clippy, fmt, and fuzz check", "name: cargo gate") for t in texts]
        self.assertEqual(
            co.missing_required_checks(renamed), ["Run cargo test, clippy, fmt, and fuzz check"]
        )

    def test_every_mechanical_step_name_exists_in_a_workflow(self):
        # Catches: the fixer map rotting away from the step names it matches,
        # which would silently turn every autofix into an escalation.
        blob = "\n".join(co.workflow_texts(ROOT))
        for step in co.MECHANICAL_STEPS:
            with self.subTest(step=step):
                self.assertIn(f"name: {step}", blob)

    def test_the_branch_derived_marker_is_never_interpolated_into_a_shell_script(self):
        # Catches: `key="${{ steps.decide.outputs.key }}"` inside a `run:` block.
        # The key embeds the head branch name, which a fork PR author chooses, so
        # interpolating it would be command injection.
        blob = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")
        self.assertNotIn("${{ steps.decide.outputs.key }}", blob)
        self.assertIn('key="$(cat /tmp/key.txt)"', blob)

    def test_the_triage_job_may_push_and_rerun(self):
        # Catches: dropping `contents: write` (the autofix push fails) or
        # `actions: write` (`gh run rerun` fails) from the triage workflow.
        blob = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")
        for permission in ("contents: write", "actions: write", "issues: write", "pull-requests: write"):
            with self.subTest(permission=permission):
                self.assertIn(permission, blob)

    def test_the_token_is_scoped_to_the_steps_that_need_it(self):
        # Catches: GH_TOKEN in a job env, which would put a write-scoped token in
        # the environment of the step that runs branch code (cargo/clippy).
        blob = TRIAGE_WORKFLOW
        self.assertNotIn("\n    env:\n      GH_TOKEN", blob)
        self.assertIn("persist-credentials: false", blob)
        self.assertEqual(blob.count("          persist-credentials: false"), 3)

    def test_the_repair_runs_in_a_credential_free_job(self):
        # Catches: running `prepare` (which executes branch build scripts) in a job
        # that holds the token or a write permission, which is a privilege
        # escalation no step-level scoping can prevent.
        repair = job_block("repair")
        self.assertIn('bash "${RUNNER_TEMP}/ci_autofix.sh" prepare', repair)
        self.assertNotIn("GH_TOKEN: ${{", repair)
        self.assertNotIn("contents: write", repair)
        self.assertNotIn("actions: write", repair)
        self.assertNotIn("issues: write", repair)

    def test_the_publish_job_runs_no_branch_code(self):
        # Catches: pushing from the runner that executed branch code, where a
        # branch-controlled build script can replace the script the token-bearing
        # step executes.
        publish = job_block("publish")
        self.assertIn('bash "${RUNNER_TEMP}/ci_autofix.sh" publish', publish)
        self.assertNotIn("ci_autofix.sh\" prepare", publish)
        self.assertIn("actions/download-artifact", publish)
        self.assertIn("GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}", publish)

    def test_every_record_change_is_gated_on_the_newest_run(self):
        # Catches: an older run closing a newer failure's issue (or reopening one
        # after the newer head went green) - the branch concurrency group used to
        # serialise these but never ordered them by commit.
        markers = ("gh issue create", "gh issue comment", "gh issue close", "issues/comments/")
        checked = 0
        for block in step_blocks(job_block("triage")):
            if "Report an automation failure" in block:
                continue
            if any(marker in block for marker in markers):
                checked += 1
                with self.subTest(job="triage", step=block.splitlines()[0]):
                    self.assertIn("env.RUN_IS_CURRENT == 'true'", block)
        for block in step_blocks(job_block("publish")):
            if "Report an automation failure" in block:
                continue
            if any(marker in block for marker in markers):
                checked += 1
                with self.subTest(job="publish", step=block.splitlines()[0]):
                    self.assertIn("env.NO_CHANGE == 'true'", block)
        # 2 issue steps + 2 PR-comment steps in triage, 1 issue + 1 comment in publish.
        self.assertEqual(checked, 6)

    def test_the_triage_workflow_has_no_concurrency_group(self):
        # Catches: a branch-wide `concurrency:` group, which REPLACES a pending run
        # (GitHub keeps one pending member), so that completion never gets a
        # disposition. Exclusivity must be logical, not a queue.
        self.assertNotIn("\nconcurrency:", TRIAGE_WORKFLOW)

    def test_the_repair_push_is_a_compare_and_swap(self):
        # Catches: publishing over a moved or deleted branch (the owner's stop, or
        # a newer head that has its own triage) and recreating a deleted ref.
        script = (ROOT / "scripts" / "ci_autofix.sh").read_text(encoding="utf-8")
        publish = script.split("  publish)")[1]
        self.assertIn('git ls-remote origin "refs/heads/${branch}"', publish)
        self.assertIn('"${remote_sha}" != "${failed_sha}"', publish)
        self.assertIn("no longer exists", publish)

    def test_the_repaired_head_is_dispatched_for_validation(self):
        # Catches: relying on the push to re-run the gate. A push made with the
        # workflow token triggers no workflow, so the repaired head would never be
        # validated and could not satisfy required checks.
        publish = job_block("publish")
        self.assertIn("/dispatches", publish)
        self.assertIn('"${branch}"', publish)

    def test_the_new_workflows_pin_third_party_actions_to_a_commit(self):
        # Catches: `uses: dtolnay/rust-toolchain@master`, a moving ref (S7637).
        offenders = []
        for path in ("ci-triage.yml", "fuzz.yml", "repo-hardening.yml"):
            for line in (ROOT / ".github" / "workflows" / path).read_text(encoding="utf-8").splitlines():
                match = re.search(r"uses:\s*'?([\w.-]+)/[\w.-]+@([^'\s]+)", line)
                if not match or match.group(1) == "actions":
                    continue
                ref = match.group(2)
                if not re.fullmatch(r"[0-9a-f]{40}", ref):
                    offenders.append(f"{path}: {line.strip()}")
        self.assertEqual(offenders, [])

    def test_a_workflow_level_name_does_not_satisfy_a_required_check(self):
        # Catches: `name: CI` at the top of ci.yml satisfied the "CI" required check
        # after the job's own `name:` was renamed, leaving `main` unprotected.
        text = (
            "name: Run cargo test, clippy, fmt, and fuzz check\n"
            "on:\n  push:\n\n"
            "jobs:\n  test:\n    runs-on: ubuntu-latest\n"
        )
        missing = co.missing_required_checks([text])
        self.assertIn("Run cargo test, clippy, fmt, and fuzz check", missing)


    def test_a_job_name_under_jobs_still_satisfies_a_required_check(self):
        text = (
            "name: CI\non:\n  push:\n\n"
            "jobs:\n  test:\n    name: Locked dependency set (A8)\n    runs-on: ubuntu-latest\n"
        )
        missing = co.missing_required_checks([text])
        self.assertNotIn("Locked dependency set (A8)", missing)


    def test_the_repair_script_allowlists_exactly_the_mechanical_steps(self):
        # Catches: the script runs `.fixers[]` verbatim, so a decision file handed to
        # it by anyone could run an arbitrary command. The allowlist may not drift
        # from MECHANICAL_STEPS, or a legitimate repair would be refused.
        script = (ROOT / "scripts" / "ci_autofix.sh").read_text(encoding="utf-8")
        for command in co.MECHANICAL_STEPS.values():
            self.assertIn('"' + " ".join(command) + '"', script)


    def test_a_no_change_repair_escalates_instead_of_failing_silently(self):
        # Catches: exit 2 from prepare failing the step while every escalate step was
        # keyed on action == 'escalate', so no issue and no comment were ever filed.
        publish = job_block("publish")
        self.assertIn("no_change=true", TRIAGE_WORKFLOW)
        self.assertIn("NO_CHANGE: ${{ needs.repair.outputs.no_change }}", publish)
        self.assertIn("env.NO_CHANGE == 'true'", publish)
        self.assertIn("needs.repair.result != 'success'", publish)

    def test_the_branch_is_percent_encoded_as_one_path_segment(self):
        # Catches: `release#1` (a valid branch name) putting the rest of the URL in
        # the fragment, so the protection call addressed the wrong path.
        script = (ROOT / "scripts" / "apply-branch-protection.sh").read_text(encoding="utf-8")
        self.assertIn('branch_path="$(jq -rn --arg b "${branch}" \'$b|@uri\')"', script)
        self.assertIn("branches/${branch_path}/protection", script)
        self.assertNotIn("branches/${branch}/protection", script)

    def test_an_existing_protection_is_snapshotted_and_not_replaced_silently(self):
        # Catches: a full PUT that deletes required reviews, push restrictions and
        # admin enforcement that someone else added, while the operator sees a
        # "verified" success for the checks it did set.
        script = (ROOT / "scripts" / "apply-branch-protection.sh").read_text(encoding="utf-8")
        self.assertIn("protection-before.json", script)
        self.assertIn("BRANCH_PROTECTION_REPLACE", script)
        self.assertIn('if [[ "${BRANCH_PROTECTION_REPLACE:-0}" != "1" ]]', script)
        self.assertIn("404)", script)

    def test_the_read_back_verifies_more_than_the_check_names(self):
        # Catches: a read-back that only checks contexts and strict, leaving force
        # pushes, deletions or a dropped conversation-resolution requirement unseen.
        script = (ROOT / "scripts" / "apply-branch-protection.sh").read_text(encoding="utf-8")
        for field in ("allow_force_pushes", "allow_deletions", "required_conversation_resolution"):
            with self.subTest(field=field):
                self.assertIn(f"{field}:", script)

    def test_the_admin_token_job_checks_out_the_default_branch(self):
        # Catches: `apply` exposed BRANCH_PROTECTION_TOKEN to a script from the ref a
        # maintainer dispatched from, so a feature-branch script could exfiltrate it.
        workflow = (ROOT / ".github" / "workflows" / "repo-hardening.yml").read_text(
            encoding="utf-8"
        )
        self.assertEqual(workflow.count("ref: ${{ github.event.repository.default_branch }}"), 2)
        self.assertEqual(workflow.count("persist-credentials: false"), 2)


    def test_the_repair_script_is_staged_outside_the_repository(self):
        # Catches: `prepare` checks the failing branch out, replacing the working
        # tree - including the repair script - so every phase must run the copy
        # staged from the default-branch checkout instead.
        self.assertIn(
            'install -m 0755 scripts/ci_autofix.sh "${RUNNER_TEMP}/ci_autofix.sh"',
            TRIAGE_WORKFLOW,
        )
        self.assertEqual(TRIAGE_WORKFLOW.count('install -m 0755 scripts/ci_autofix.sh'), 2)
        self.assertIn('bash "${RUNNER_TEMP}/ci_autofix.sh" prepare', TRIAGE_WORKFLOW)
        self.assertIn('bash "${RUNNER_TEMP}/ci_autofix.sh" publish', TRIAGE_WORKFLOW)
        self.assertNotIn("bash scripts/ci_autofix.sh", TRIAGE_WORKFLOW)

    def test_the_repair_script_holds_no_token_while_it_runs_branch_code(self):
        # Catches: moving the token into `prepare`, which executes code taken from
        # the branch under repair.
        blob = (ROOT / "scripts" / "ci_autofix.sh").read_text(encoding="utf-8")
        prepare = blob.split("  publish)")[0]
        self.assertNotIn("GH_TOKEN", prepare)
        self.assertIn("GH_TOKEN", blob.split("  publish)")[1])
        self.assertIn(r"^[0-9a-f]{40}$", blob)

    def test_the_repair_only_touches_rust_sources_and_the_fuzz_lockfile(self):
        # Catches: a repair (whose patch a branch build script could have written)
        # adding a workflow, a script or any other file to the pushed commit.
        script = (ROOT / "scripts" / "ci_autofix.sh").read_text(encoding="utf-8")
        self.assertIn("*.rs | fuzz/Cargo.lock)", script)
        self.assertEqual(script.count("repair_path_allowed"), 3)

    def test_the_triage_workflow_watches_every_gate_workflow(self):
        # Catches: adding a gate workflow that never reaches the triage loop.
        blob = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")
        for workflow in ("CI", "Coverage", "Deployment connectivity", "Performance", "Mutation testing", "Fuzz"):
            with self.subTest(workflow=workflow):
                self.assertIn(f'"{workflow}"', blob)


if __name__ == "__main__":
    unittest.main()


class RequiredWorkflowDispatchTest(unittest.TestCase):
    """A head created by a token push must have every required gate dispatched."""

    def test_the_constant_matches_the_workflows_that_declare_a_required_check(self):
        # Catches: a required check moving to another workflow while the dispatch
        # list keeps pointing at the old one, leaving the repaired head blocked.
        self.assertEqual(list(co.REQUIRED_WORKFLOWS), co.required_workflows(ROOT))

    def test_every_dispatched_workflow_can_be_dispatched(self):
        # Catches: listing a workflow that has no `workflow_dispatch`, whose
        # dispatch call would 404 and fail the publish job after the push.
        for path in co.REQUIRED_WORKFLOWS:
            with self.subTest(path=path):
                text = (ROOT / path).read_text(encoding="utf-8")
                self.assertIn("workflow_dispatch", text)

    def test_the_cli_prints_the_same_list(self):
        # Catches: the workflow reading a different list than the constant.
        import contextlib
        import io

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(co.main(["--dispatch-workflows", "--root", str(ROOT)]), 0)
        self.assertEqual(out.getvalue().split(), list(co.REQUIRED_WORKFLOWS))

    def test_the_publish_job_dispatches_every_required_workflow(self):
        # Catches: dispatching only the workflow that failed, which leaves the
        # other required checks with no result on the repaired head.
        publish = job_block("publish")
        self.assertIn("--dispatch-workflows", publish)
        self.assertIn("/dispatches", publish)
        self.assertNotIn('jq -r \'.workflow_path\' /tmp/run.json', publish)

    def test_the_lockfile_push_dispatches_the_required_workflows(self):
        # Catches: the lockfile commit pushed with the workflow token carrying no
        # check result at all, so the pull request stays blocked.
        ci = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
        self.assertIn("--dispatch-workflows", ci)
        self.assertIn("steps.lockfile.outputs.pushed == 'true'", ci)
        self.assertIn("actions: write", ci)

    def test_a_fork_run_with_no_pull_requests_resolves_the_pr_from_the_commit(self):
        # Catches: `pull_requests: []` leaving a fork failure with no destination.
        self.assertIn("/commits/${head_sha}/pulls", TRIAGE_WORKFLOW)

    def test_the_protection_snapshot_name_does_not_grow_with_the_branch(self):
        # Catches: a 220-byte branch name percent-encoding into a filename longer
        # than NAME_MAX, so the snapshot write failed before the PUT.
        script = (ROOT / "scripts" / "apply-branch-protection.sh").read_text(encoding="utf-8")
        self.assertIn('workdir="$(mktemp -d)"', script)
        self.assertNotIn("/tmp/protection-before-${branch_path}", script)

    def test_the_repair_only_reports_supersession_after_a_successful_lookup(self):
        # Catches: a fetch failure (network, credential) exiting 3 as "superseded",
        # which skips the escalation a failed repair must produce.
        script = (ROOT / "scripts" / "ci_autofix.sh").read_text(encoding="utf-8")
        self.assertIn('git ls-remote --exit-code origin "refs/heads/${branch}"', script)
        self.assertIn('if [[ "${lookup}" -eq 2 ]]', script)

    def test_the_repair_push_carries_an_expected_sha_lease(self):
        # Catches: a plain push recreating a branch the owner deleted between the
        # check and the push.
        script = (ROOT / "scripts" / "ci_autofix.sh").read_text(encoding="utf-8")
        self.assertIn('--force-with-lease="refs/heads/${branch}:${failed_sha}"', script)


class SelectPrTest(unittest.TestCase):
    """`GET /commits/{sha}/pulls` may list several PRs; only one is the run's."""

    SHA = "a" * 40

    def pull(self, number, sha=SHA, state="open", repo="o/r", base="main"):
        return {
            "number": number,
            "state": state,
            "head": {"sha": sha},
            "base": {"ref": base, "repo": {"full_name": repo}},
        }

    def test_the_single_matching_open_pull_request_is_selected(self):
        self.assertEqual(co.select_pr([self.pull(7)], self.SHA, "o/r", "main"), 7)

    def test_a_pull_request_for_another_commit_is_not_selected(self):
        # Catches: posting the triage to a PR that merely shares the base repo.
        pulls = [self.pull(7, sha="b" * 40)]
        self.assertIsNone(co.select_pr(pulls, self.SHA, "o/r", "main"))

    def test_a_pull_request_in_another_repository_is_not_selected(self):
        # Catches: a fork's own PR entry (base repo = the fork) being used.
        pulls = [self.pull(7, repo="fork/r")]
        self.assertIsNone(co.select_pr(pulls, self.SHA, "o/r", "main"))

    def test_a_closed_pull_request_is_not_selected(self):
        pulls = [self.pull(7, state="closed")]
        self.assertIsNone(co.select_pr(pulls, self.SHA, "o/r", "main"))

    def test_two_candidates_are_broken_by_the_default_branch(self):
        # Catches: `[0]` picking the release-branch PR for a main failure.
        pulls = [self.pull(8, base="release/1"), self.pull(9, base="main")]
        self.assertEqual(co.select_pr(pulls, self.SHA, "o/r", "main"), 9)

    def test_an_unresolvable_tie_yields_no_number(self):
        # Catches: guessing between two equally valid destinations.
        pulls = [self.pull(8, base="release/1"), self.pull(9, base="release/2")]
        self.assertIsNone(co.select_pr(pulls, self.SHA, "o/r", "main"))

    def test_the_cli_prints_the_number(self):
        import contextlib
        import io
        import json
        import tempfile

        with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as handle:
            json.dump([self.pull(11)], handle)
            path = handle.name
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = co.main([
                "--select-pr", path, "--repository", "o/r",
                "--head-sha", self.SHA, "--default-branch", "main",
            ])
        self.assertEqual(code, 0)
        self.assertEqual(out.getvalue().strip(), "11")


class DispatchListStagingTest(unittest.TestCase):
    """The publish job must not run branch code to build the dispatch list."""

    def test_the_list_is_derived_before_the_branch_is_checked_out(self):
        # Catches: `publish` replacing the workspace with the failed commit, so the
        # next step ran the BRANCH's ci_outcomes.py with this job's write token.
        publish = job_block("publish")
        derive = publish.index("--dispatch-workflows")
        checkout = publish.index('ci_autofix.sh" publish')
        self.assertLess(derive, checkout)
        self.assertIn('install -m 0755 tests/ci_outcomes.py "${RUNNER_TEMP}/ci_outcomes.py"', publish)
        self.assertIn('mapfile -t workflows < "${RUNNER_TEMP}/dispatch.txt"', publish)

    def test_an_empty_dispatch_list_fails_the_step(self):
        # Catches: `done < <(cmd)` swallowing a list-generation failure, so the
        # loop ran zero times and the step still succeeded.
        publish = job_block("publish")
        self.assertNotIn("done < <(python3 tests/ci_outcomes.py", publish)
        self.assertIn('if [[ "${#workflows[@]}" -eq 0 ]]', publish)


class CoverageDispatchTest(unittest.TestCase):
    def test_new_code_coverage_runs_on_a_dispatched_head(self):
        # Catches: the triage dispatching Coverage for a pushed head, where the
        # diff step was pull_request-only, so the required check passed unmeasured.
        text = (ROOT / ".github" / "workflows" / "coverage.yml").read_text(encoding="utf-8")
        self.assertIn(
            "if: github.event_name == 'pull_request' || github.event_name == 'workflow_dispatch'",
            text,
        )
        self.assertIn(
            "COMPARE_BRANCH: ${{ github.base_ref || github.event.repository.default_branch }}",
            text,
        )
        self.assertIn('--compare-branch "origin/${COMPARE_BRANCH}"', text)
