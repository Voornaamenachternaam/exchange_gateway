#!/usr/bin/env python3
"""Decide what happens to a finished CI run, and declare which checks protect `main`.

ADDITIONAL_TESTS A9. A finished run is otherwise only visible to whoever opens
the Actions page, so this module turns the run into one of five dispositions and
nothing else:

    resolve   the run passed; close the tracked failure (auto-resolution)
    ignore    an allowlisted non-failure conclusion: cancelled/stale (superseded
              by a newer push), neutral or skipped
    retry     only infrastructure steps failed (setup/checkout/cache/install):
              re-run the failed jobs once, because no repository content is at
              fault
    autofix   only mechanically fixable steps failed (rustfmt drift, the fuzz
              lockfile, clippy's machine-applicable lints) on a same-repository,
              non-default branch: a credential-free job produces a patch, a
              separate runner applies it to the failed commit and pushes it, and
              the gate is then dispatched for the repaired head
    escalate  anything a machine must not decide (a failing test, a compile
              error, a coverage/perf/connectivity budget, a mutant survivor, a
              conclusion this automation does not model, a failure with no
              failing step): file or update one deduplicated issue (or one sticky
              PR comment)

The classification, the body rendering and the branch-protection payload are
pure functions over a small JSON document, so all of it is unit-tested offline
(`ci_outcomes_tests.py`) and the workflow only executes the decision.

Automation is deliberately not allowed to: edit tested code, close a PR, merge,
dismiss a review, or touch a branch it does not own. Every disposition keeps a
link to the run so a human can override with the same facts.

Input document (written by `.github/workflows/ci-triage.yml`):

    {"workflow": "CI", "conclusion": "failure", "event": "pull_request",
     "branch": "feature-x", "default_branch": "main", "same_repo": true,
     "workflow_path": ".github/workflows/ci.yml", "attempt": 1, "url": "...",
     "head_sha": "...",
     "jobs": [{"name": "...", "conclusion": "failure",
               "steps": [{"name": "...", "conclusion": "failure"}]}]}

Usage:
    ci_outcomes.py --decide RUN.json      # disposition as JSON (for the workflow)
    ci_outcomes.py --render RUN.json      # the markdown issue/comment body
    ci_outcomes.py --payload              # branch-protection PUT body
    ci_outcomes.py --check-workflows      # exit 1 if a required check is unnamed
    ci_outcomes.py --dispatch-workflows   # the workflows a new head must dispatch
    ci_outcomes.py --select-pr PULLS.json --repository O/R --head-sha SHA
                  --default-branch main   # the one PR whose head is that commit
"""

from __future__ import annotations

import argparse
import hashlib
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

# The workflows that declare REQUIRED_CHECKS. A push made with the workflow token
# starts NO workflow, so a head created by the lockfile commit or by a mechanical
# repair must have every required workflow dispatched for it - otherwise the new
# head has no required check results and the pull request stays blocked.
# `required_workflows()` re-derives this set from the workflow files, so a check
# moved to another workflow fails the test instead of being silently undispached.
REQUIRED_WORKFLOWS = (
    ".github/workflows/ci.yml",
    ".github/workflows/coverage.yml",
    ".github/workflows/deployment-connectivity.yml",
    ".github/workflows/performance.yml",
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

# Conclusions that carry no failure and need no action. Everything else that is
# not `success` is a failure disposition: `timed_out` is a red gate (GitHub
# reports it instead of `failure`), `startup_failure`/`action_required` mean the
# gate never produced a result, and an unknown value must be escalated rather
# than silently dropped ("a check must be able to say I don't know").
IGNORED_CONCLUSIONS = frozenset({"cancelled", "stale", "neutral", "skipped"})
FAILED_CONCLUSIONS = frozenset({"failure", "timed_out", "startup_failure", "action_required"})

# A step that timed out is a failed step: GitHub reports the run as `timed_out`
# and the step as `timed_out`, never as `failure`.
FAILED_STEP_CONCLUSIONS = frozenset({"failure", "timed_out"})


def _marker(workflow, branch):
    """The dedupe marker for one (workflow, branch), safe to embed in a body.

    The branch name is chosen by whoever opens the pull request, so it must not
    be able to close the HTML comment the marker lives in (`-->`) or split the
    line. The sanitized slug keeps the marker readable; the digest keeps two
    branches whose names differ only outside the slug (e.g. `feature/x` and
    `feature_x`) - and a branch whose name CONTAINS another branch's marker -
    from sharing one tracked item.
    """
    raw = f"{workflow}\x00{branch}"
    digest = hashlib.sha256(raw.encode("utf-8")).hexdigest()[:8]
    slug = re.sub(r"[^A-Za-z0-9._/-]", "_", workflow)
    slug += ":" + re.sub(r"[^A-Za-z0-9._/-]", "_", branch or "default")
    return f"ci-triage:{slug}-{digest}"


def _decision(action, reason, run, fixers=()):
    workflow = str(run.get("workflow") or "unknown")
    branch = str(run.get("branch") or "")
    return {
        "action": action,
        "reason": reason,
        # One tracked item per (workflow, branch): a second failure updates the
        # first instead of filing a new issue.
        "key": _marker(workflow, branch),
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
            if str(step.get("conclusion") or "") in FAILED_STEP_CONCLUSIONS:
                failed.append((job_name, str(step.get("name") or "")))
    return failed


def failing_jobs(run):
    return [
        str(job.get("name") or "")
        for job in run.get("jobs") or []
        if str(job.get("conclusion") or "") in FAILED_CONCLUSIONS
    ]


def unexplained_failed_jobs(run):
    """Failed jobs with no failed step: nothing in the repository explains them."""
    explained = {job for job, _ in failing_steps(run)}
    return [job for job in failing_jobs(run) if job not in explained]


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
    if conclusion in IGNORED_CONCLUSIONS:
        return _decision("ignore", f"{conclusion}: no failure to act on", run)
    if conclusion not in FAILED_CONCLUSIONS:
        # Fail closed: a conclusion this module does not model is not evidence of
        # success, so it must reach a human instead of being dropped.
        return _decision(
            "escalate",
            f"conclusion {conclusion!r} is not one this automation models; a human must decide",
            run,
        )

    failed = failing_steps(run)
    unexplained = unexplained_failed_jobs(run)
    attempt = attempt_of(run)

    if not failed or unexplained:
        # A job that failed without a failing step (cancelled mid-job, runner
        # lost): nothing in the repository explains it, so retry, then escalate.
        # A MIXED run (a mechanical step in one job, an unexplained job next to
        # it) is unexplained too: repairing the formatting would not explain the
        # other job, and the next run would fail again.
        detail = ", ".join(unexplained) if unexplained else "no failing job in the run document"
        if attempt < MAX_ATTEMPTS:
            return _decision(
                "retry",
                f"job failed outside any step (runner or job-level): {detail}",
                run,
            )
        return _decision(
            "escalate",
            f"job failed outside any step twice; needs a human: {detail}",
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
    # A protected default branch cannot receive a direct push: GitHub rejects any
    # push whose new commit has no passing required checks (GH006), and a push
    # made with the workflow token triggers no workflow to produce them. Repairing
    # a PR branch is the only push this automation may make.
    branch = str(run.get("branch") or "")
    default_branch = str(run.get("default_branch") or "")
    writable = (
        bool(run.get("same_repo"))
        and str(run.get("event") or "") in AUTOFIX_EVENTS
        and bool(branch)
        and bool(default_branch)
        and branch != default_branch
    )
    if mechanical and writable:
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
            "(fork, scheduled run, or the protected default branch): run the fix locally",
            run,
            fixers=[" ".join(MECHANICAL_STEPS[step]) for _, step in failed],
        )

    return _decision(
        "escalate",
        "deterministic failure: " + ", ".join(sorted({s for _, s in failed})),
        run,
    )


def _cell(value, limit=200):
    """One markdown cell/span from untrusted text.

    A pull request names its own jobs and steps, so the run document carries text
    the PR author wrote: it must not be able to break the table (`|`), the inline
    code span (a backtick), or the layout (a newline).
    """
    text = re.sub(r"\s+", " ", str(value)).strip()
    text = text.replace("|", "\\|").replace("`", "'")
    return text[:limit] + ("..." if len(text) > limit else "")


def render(run, decision):
    """The issue (or sticky PR comment) body for an escalated failure."""
    lines = [
        f"<!-- {decision['key']} -->",
        f"`{_cell(decision['workflow'])}` failed on `{_cell(decision['branch'] or 'default branch')}`.",
        "",
        f"- Run: {decision['url']}",
        f"- Head: `{decision['head_sha'][:12]}`",
        f"- Attempt: {run.get('attempt') or 1}",
        f"- Why this is a human decision: {_cell(decision['reason'], 500)}",
        "",
        "| Job | Step |",
        "| --- | --- |",
    ]
    failed = failing_steps(run)
    # Render the failed steps AND every job that failed without a step, so a mixed
    # run does not hide the unexplained job behind the step table.
    rows = [f"| {_cell(job)} | {_cell(step)} |" for job, step in failed]
    rows.extend(
        f"| {_cell(job)} | (job failed outside any step) |"
        for job in unexplained_failed_jobs(run)
    )
    if not rows:
        rows = ["| (no job data) | (the run document carries no failed job) |"]
    lines.extend(rows)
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


def declared_checks(workflow_text):
    """Job `name:` values declared by one workflow file.

    Only a `name:` directly under a job id inside `jobs:` counts. A workflow-level
    `name:` (or any other `name:` in the file) is not a check context, so accepting
    one would let a renamed job keep passing this guard.
    """
    declared = set()
    in_jobs = False
    in_job = False
    for line in workflow_text.splitlines():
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
    return declared


def missing_required_checks(workflow_texts):
    """Required checks that no workflow declares as a JOB `name:` (fail-closed)."""
    declared = set()
    for text in workflow_texts:
        declared |= declared_checks(text)
    return [check for check in REQUIRED_CHECKS if check not in declared]


def required_workflows(root):
    """The workflow files that declare a required check, as repo-relative paths.

    Derived, never hand-written: the dispatch list must be exactly the set of
    workflows a required check lives in, or a repaired head is left without one.
    """
    directory = pathlib.Path(root) / ".github" / "workflows"
    found = []
    for path in sorted(directory.glob("*.yml")):
        if declared_checks(path.read_text(encoding="utf-8")) & set(REQUIRED_CHECKS):
            found.append(path.relative_to(pathlib.Path(root)).as_posix())
    return found


def select_pr(pulls, head_sha, repository, default_branch):
    """The number of the one open pull request whose head IS this commit.

    `GET /commits/{sha}/pulls` can return several associated pull requests (the
    same commit can be proposed against more than one base). Picking the first
    would post the triage to an unrelated pull request, so the candidates must
    match the head commit and the base repository; a remaining tie is broken by
    the default branch, and an unresolved tie yields None (no record) rather
    than a guess.
    """
    candidates = [
        pull
        for pull in pulls
        if pull.get("state") == "open"
        and (pull.get("head") or {}).get("sha") == head_sha
        and ((pull.get("base") or {}).get("repo") or {}).get("full_name") == repository
    ]
    if len(candidates) == 1:
        return candidates[0].get("number")
    into_default = [
        pull for pull in candidates if (pull.get("base") or {}).get("ref") == default_branch
    ]
    if len(into_default) == 1:
        return into_default[0].get("number")
    return None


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
    group.add_argument("--select-pr", metavar="PULLS.json")
    parser.add_argument("--repository", help="owner/repo for --select-pr")
    parser.add_argument("--head-sha", help="the run's head commit for --select-pr")
    parser.add_argument("--default-branch", help="the default branch for --select-pr")
    group.add_argument(
        "--dispatch-workflows",
        action="store_true",
        help="print one repo-relative path per workflow that must be dispatched for a new head",
    )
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
    if args.select_pr:
        for name in ("repository", "head_sha", "default_branch"):
            if not getattr(args, name):
                parser.error(f"--select-pr needs --{name.replace('_', '-')}")
        number = select_pr(
            _load(args.select_pr), args.head_sha, args.repository, args.default_branch
        )
        if number is not None:
            print(number)
        return 0
    if args.dispatch_workflows:
        for path in required_workflows(args.root):
            print(path)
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
