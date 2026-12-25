#!/usr/bin/env python3
"""Decide what happens to a finished CI run, and declare which checks protect `main`.

ADDITIONAL_TESTS A9. A finished run is otherwise only visible to whoever opens
the Actions page, so this module turns the run into one of five dispositions and
nothing else:

    resolve   the run passed; close the tracked failure (auto-resolution)
    ignore    cancelled/stale (superseded by a newer push) or a non-failure
    retry     only infrastructure steps failed (setup/checkout/cache/install):
              re-run the failed jobs once, because no repository content is at
              fault
    autofix   only mechanically fixable steps failed (rustfmt drift, the fuzz
              lockfile, clippy's machine-applicable lints) on a same-repository
              branch: apply the fix, push it, then re-run
    escalate  anything a machine must not decide (a failing test, a compile
              error, a coverage/perf/connectivity budget, a mutant survivor):
              file or update one deduplicated issue (or one sticky PR comment)

The classification, the body rendering and the branch-protection payload are
pure functions over a small JSON document, so all of it is unit-tested offline
(`ci_outcomes_tests.py`) and the workflow only executes the decision.

Automation is deliberately not allowed to: edit tested code, close a PR, merge,
dismiss a review, or touch a branch it does not own. Every disposition keeps a
link to the run so a human can override with the same facts.

Input document (written by `.github/workflows/ci-triage.yml`):

    {"workflow": "CI", "conclusion": "failure", "event": "pull_request",
     "branch": "feature-x", "same_repo": true, "attempt": 1, "url": "...",
     "head_sha": "...", "jobs": [{"name": "...", "conclusion": "failure",
                                  "steps": [{"name": "...", "conclusion": "failure"}]}]}

Usage:
    ci_outcomes.py --decide RUN.json      # disposition as JSON (for the workflow)
    ci_outcomes.py --render RUN.json      # the markdown issue/comment body
    ci_outcomes.py --payload              # branch-protection PUT body
    ci_outcomes.py --check-workflows      # exit 1 if a required check is unnamed
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import sys

# Job names that must pass before `main` can move. Each one is asserted to exist
# in a workflow file by `missing_required_checks` (a rename therefore fails the
# gate instead of silently unprotecting the branch).
REQUIRED_CHECKS = (
    "Run cargo test, clippy, fmt, and fuzz check",
    "Locked dependency set (A8)",
    "Supported-client protocol acceptance (A1 wire-level proxy)",
    "cargo-llvm-cov (overall + new code)",
    "Loopback-only exposure + tunnel target",
    "Latency, throughput and memory stability",
)

# Attempt 1 may be retried once; a second failure of the same shape escalates.
MAX_ATTEMPTS = 2

# Steps whose failure says nothing about the repository: the runner, the network
# or a tool download broke. A run that failed ONLY here is retried, never filed.
INFRA_STEPS = frozenset(
    {
        "Set up job",
        "Complete job",
        "Checkout code",
        "Setup Rust toolchain",
        "Install Rust toolchain",
        "Install Rust toolchain and Clippy",
        "Install cargo-llvm-cov",
        "Cache cargo registry and build artifacts",
        "Fetch root project dependencies",
        "Post job cleanup",
    }
)

# Steps a machine may repair without judgement, mapped to the command that does
# it. `Workflow` refuses the disposition when the repair produces no diff.
MECHANICAL_STEPS = {
    "Run cargo fmt": ("cargo", "fmt", "--all"),
    "Generate or update fuzz lockfile": ("cargo", "fetch", "--manifest-path", "fuzz/Cargo.toml"),
    "Validate fuzz lockfile": ("cargo", "fetch", "--manifest-path", "fuzz/Cargo.toml"),
    "Run cargo clippy": ("cargo", "clippy", "--fix", "--all-targets", "--allow-dirty", "--allow-staged"),
}

# The only events whose branch this automation may push to (never a schedule,
# never a release, never a fork).
AUTOFIX_EVENTS = frozenset({"push", "pull_request"})


def _decision(action, reason, run, fixers=()):
    workflow = str(run.get("workflow") or "unknown")
    branch = str(run.get("branch") or "")
    return {
        "action": action,
        "reason": reason,
        # One tracked item per (workflow, branch): a second failure updates the
        # first instead of filing a new issue.
        "key": f"ci-triage:{workflow}:{branch or 'default'}",
        "fixers": list(fixers),
        "workflow": workflow,
        "branch": branch,
        "url": str(run.get("url") or ""),
        "head_sha": str(run.get("head_sha") or ""),
    }


def failing_steps(run):
    """Every (job, step) pair whose conclusion is a failure, in run order."""
    failed = []
    for job in run.get("jobs") or []:
        job_name = str(job.get("name") or "")
        for step in job.get("steps") or []:
            if str(step.get("conclusion") or "") == "failure":
                failed.append((job_name, str(step.get("name") or "")))
    return failed


def failing_jobs(run):
    return [
        str(job.get("name") or "")
        for job in run.get("jobs") or []
        if str(job.get("conclusion") or "") == "failure"
    ]


def attempt_of(run):
    """The run attempt, never guessed low: an unreadable value means "no retry"."""
    raw = run.get("attempt")
    if raw is None:
        return 1
    try:
        return int(raw)
    except (TypeError, ValueError):
        return MAX_ATTEMPTS


def classify(run):
    """The single disposition for a finished run. Ordered: first match wins."""
    conclusion = str(run.get("conclusion") or "")
    if conclusion == "success":
        return _decision("resolve", "the run passed", run)
    if conclusion in {"cancelled", "stale"}:
        return _decision("ignore", f"{conclusion}: superseded by a newer run", run)
    if conclusion != "failure":
        return _decision("ignore", f"conclusion {conclusion!r} carries no failure", run)

    failed = failing_steps(run)
    attempt = attempt_of(run)

    if not failed:
        # A job that failed without a failing step (cancelled mid-job, runner
        # lost): nothing in the repository explains it, so retry, then escalate.
        if attempt < MAX_ATTEMPTS:
            return _decision("retry", "job failed outside any step (runner or job-level)", run)
        return _decision(
            "escalate",
            "job failed outside any step twice; needs a human",
            run,
        )

    if all(step in INFRA_STEPS for _, step in failed):
        if attempt < MAX_ATTEMPTS:
            return _decision(
                "retry",
                "only infrastructure steps failed: " + ", ".join(sorted({s for _, s in failed})),
                run,
            )
        return _decision(
            "escalate",
            "infrastructure steps failed on both attempts: " + ", ".join(sorted({s for _, s in failed})),
            run,
        )

    mechanical = all(step in MECHANICAL_STEPS for _, step in failed)
    same_repo = bool(run.get("same_repo")) and str(run.get("event") or "") in AUTOFIX_EVENTS
    if mechanical and same_repo:
        commands = []
        for _, step in failed:
            command = " ".join(MECHANICAL_STEPS[step])
            if command not in commands:
                commands.append(command)
        return _decision(
            "autofix",
            "only mechanically fixable steps failed: " + ", ".join(sorted({s for _, s in failed})),
            run,
            fixers=commands,
        )
    if mechanical:
        return _decision(
            "escalate",
            "mechanically fixable, but the branch is not writable by this automation "
            "(fork or scheduled run): run the fix locally",
            run,
            fixers=[" ".join(MECHANICAL_STEPS[step]) for _, step in failed],
        )

    return _decision(
        "escalate",
        "deterministic failure: " + ", ".join(sorted({s for _, s in failed})),
        run,
    )


def render(run, decision):
    """The issue (or sticky PR comment) body for an escalated failure."""
    lines = [
        f"<!-- {decision['key']} -->",
        f"`{decision['workflow']}` failed on `{decision['branch'] or 'default branch'}`.",
        "",
        f"- Run: {decision['url']}",
        f"- Head: `{decision['head_sha'][:12]}`",
        f"- Attempt: {run.get('attempt') or 1}",
        f"- Why this is a human decision: {decision['reason']}",
        "",
        "| Job | Step |",
        "| --- | --- |",
    ]
    failed = failing_steps(run)
    if failed:
        lines.extend(f"| {job} | {step} |" for job, step in failed)
    else:
        lines.extend(f"| {job} | (job failed outside any step) |" for job in failing_jobs(run))
    if decision.get("fixers"):
        lines.extend(["", "Commands that repair this class of failure locally:", "", "```", *decision["fixers"], "```"])
    lines.extend(
        [
            "",
            "This issue closes by itself when the same workflow next succeeds on this branch; "
            "the automation never edits tested code, closes a PR or merges.",
        ]
    )
    return "\n".join(lines)


def github_payload():
    """The `PUT /branches/{branch}/protection` body that enforces REQUIRED_CHECKS."""
    return {
        "required_status_checks": {"strict": True, "contexts": list(REQUIRED_CHECKS)},
        "enforce_admins": False,
        "required_pull_request_reviews": None,
        "restrictions": None,
        "required_linear_history": False,
        "allow_force_pushes": False,
        "allow_deletions": False,
        "required_conversation_resolution": True,
    }


JOB_ID = re.compile(r"^  ([\w.-]+):\s*$")
JOB_NAME = re.compile(r"^    name: (\S.*?)\s*$")


def missing_required_checks(workflow_texts):
    """Required checks that no workflow declares as a JOB `name:` (fail-closed).

    Only a `name:` directly under a job id inside `jobs:` counts. A workflow-level
    `name:` (or any other `name:` in the file) is not a check context, so accepting
    one would let a renamed job keep passing this guard.
    """
    declared = set()
    for text in workflow_texts:
        in_jobs = False
        in_job = False
        for line in text.splitlines():
            if not line.strip() or line.lstrip().startswith("#"):
                continue
            if not line.startswith(" "):
                in_jobs = line.startswith("jobs:")
                in_job = False
                continue
            if not in_jobs:
                continue
            if JOB_ID.match(line):
                in_job = True
                continue
            name = JOB_NAME.match(line) if in_job else None
            if name:
                declared.add(name.group(1).strip("'\""))
    return [check for check in REQUIRED_CHECKS if check not in declared]


def _load(path):
    return json.loads(pathlib.Path(path).read_text(encoding="utf-8"))


def workflow_texts(root):
    return [
        path.read_text(encoding="utf-8")
        for path in sorted((pathlib.Path(root) / ".github" / "workflows").glob("*.yml"))
    ]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--decide", metavar="RUN.json")
    group.add_argument("--render", metavar="RUN.json")
    group.add_argument("--payload", action="store_true")
    group.add_argument("--check-workflows", action="store_true")
    parser.add_argument("--root", default=".", help="repository root (default: .)")
    args = parser.parse_args(argv)

    if args.payload:
        print(json.dumps(github_payload()))
        return 0
    if args.check_workflows:
        missing = missing_required_checks(workflow_texts(args.root))
        if missing:
            print("::error::required checks with no workflow job name: " + ", ".join(missing))
            return 1
        print(f"all {len(REQUIRED_CHECKS)} required checks are declared by a workflow job")
        return 0

    run = _load(args.decide or args.render)
    decision = classify(run)
    if args.decide:
        print(json.dumps(decision, indent=2))
        return 0
    print(render(run, decision))
    return 0


if __name__ == "__main__":
    sys.exit(main())
