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


def run_doc(conclusion="failure", event="pull_request", same_repo=True, attempt=1, jobs=None, branch="feature-x", workflow="CI"):
    return {
        "workflow": workflow,
        "conclusion": conclusion,
        "event": event,
        "branch": branch,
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
        for conclusion in ("neutral", "skipped", ""):
            with self.subTest(conclusion=conclusion):
                self.assertEqual(co.classify(run_doc(conclusion=conclusion))["action"], "ignore")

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
        self.assertTrue(first["key"].startswith("ci-triage:CI:"))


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

    def test_body_reports_a_job_that_failed_outside_any_step(self):
        # Catches: an empty table for a job-level failure.
        jobs = [{"name": "J", "conclusion": "failure", "steps": []}]
        run = run_doc(attempt=2, jobs=jobs)
        self.assertIn("(job failed outside any step)", co.render(run, co.classify(run)))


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
        # Catches: GH_TOKEN in the job env, which would put a write-scoped token
        # in the environment of the step that runs branch code (cargo/clippy).
        blob = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")
        self.assertNotIn("\n    env:\n      GH_TOKEN", blob)
        self.assertIn("persist-credentials: false", blob)
        prepare = blob.index('bash "${RUNNER_TEMP}/ci_autofix.sh" prepare')
        push = blob.index('bash "${RUNNER_TEMP}/ci_autofix.sh" push')
        self.assertLess(prepare, push)

    def test_the_repair_script_holds_no_token_while_it_runs_branch_code(self):
        # Catches: moving the token into `prepare`, which executes code taken from
        # the branch under repair.
        blob = (ROOT / "scripts" / "ci_autofix.sh").read_text(encoding="utf-8")
        prepare = blob.split("  push)")[0]
        self.assertNotIn("GH_TOKEN", prepare)
        self.assertIn("GH_TOKEN", blob.split("  push)")[1])
        self.assertIn(r"^[0-9a-f]{40}$", blob)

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
        # Catches: exit 2 from prepare failed the step while every escalate step was
        # keyed on action == 'escalate', so no issue and no comment were ever filed.
        workflow = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")
        self.assertIn("no_change=true", workflow)
        self.assertIn("steps.repair.outputs.no_change == 'true'", workflow)
        self.assertIn("steps.repair.outputs.no_change != 'true'", workflow)


    def test_the_admin_token_job_checks_out_the_default_branch(self):
        # Catches: `apply` exposed BRANCH_PROTECTION_TOKEN to a script from the ref a
        # maintainer dispatched from, so a feature-branch script could exfiltrate it.
        workflow = (ROOT / ".github" / "workflows" / "repo-hardening.yml").read_text(
            encoding="utf-8"
        )
        self.assertEqual(workflow.count("ref: ${{ github.event.repository.default_branch }}"), 2)
        self.assertEqual(workflow.count("persist-credentials: false"), 2)


    def test_the_push_phase_runs_a_script_staged_outside_the_repository(self):
        # Catches: `prepare` checks the failing branch out, replacing the working
        # tree - including the repair script - so `push` (which holds the token)
        # must run the copy staged from the default-branch checkout instead.
        workflow = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")
        self.assertIn('install -m 0755 scripts/ci_autofix.sh "${RUNNER_TEMP}/ci_autofix.sh"', workflow)
        self.assertIn('bash "${RUNNER_TEMP}/ci_autofix.sh" prepare', workflow)
        self.assertIn('bash "${RUNNER_TEMP}/ci_autofix.sh" push', workflow)
        self.assertNotIn("bash scripts/ci_autofix.sh pull", workflow)

    def test_the_triage_workflow_watches_every_gate_workflow(self):
        # Catches: adding a gate workflow that never reaches the triage loop.
        blob = (ROOT / ".github" / "workflows" / "ci-triage.yml").read_text(encoding="utf-8")
        for workflow in ("CI", "Coverage", "Deployment connectivity", "Performance", "Mutation testing", "Fuzz"):
            with self.subTest(workflow=workflow):
                self.assertIn(f'"{workflow}"', blob)


if __name__ == "__main__":
    unittest.main()
