#!/usr/bin/env bash
# Apply the mechanical repairs a `ci_outcomes` decision names, verify the repair
# produced a real change, push it, and let the push re-run the gate.
#
# ADDITIONAL_TESTS A9. Only `cargo fmt`, `cargo fetch --manifest-path
# fuzz/Cargo.toml` and `cargo clippy --fix` are ever executed here: everything
# else must be escalated, because a machine must not rewrite tested code.
#
# Usage: ci_autofix.sh DECISION.json RUN.json
# Exit status: 0 pushed (the push re-runs the gate), 2 no change -> escalate,
#              3 the branch moved (the newer head gets its own triage),
#              1 anything else.
set -euo pipefail

decision="${1:?decision json}"
run="${2:?run json}"

repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"
branch="$(jq -r '.branch // empty' "${run}")"
head_sha="$(jq -r '.head_sha // empty' "${run}")"
same_repo="$(jq -r '.same_repo // false' "${run}")"

if [ -z "${branch}" ] || [ "${branch}" = "null" ]; then
  echo "::error::the run has no branch to repair"
  exit 1
fi
if [ "${same_repo}" != "true" ]; then
  echo "::error::refusing to push to ${branch}: the head repository is not ${repo}"
  exit 1
fi

mapfile -t fixers < <(jq -r '.fixers[]?' "${decision}")
if [ "${#fixers[@]}" -eq 0 ]; then
  echo "::error::the decision named no fixer"
  exit 1
fi

git config user.name "github-actions[bot]"
git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
git fetch --no-tags origin "refs/heads/${branch}:refs/remotes/origin/${branch}"
git checkout -B "${branch}" "refs/remotes/origin/${branch}"
if [ -n "${head_sha}" ] && [ "${head_sha}" != "null" ] && [ "$(git rev-parse HEAD)" != "${head_sha}" ]; then
  echo "::notice::${branch} moved since the failed run (${head_sha}); the newer head gets its own triage"
  exit 3
fi

for fixer in "${fixers[@]}"; do
  echo "running: ${fixer}"
  # The fixers are fixed argv strings from tests/ci_outcomes.py, never input.
  # shellcheck disable=SC2086
  ${fixer}
done

if git diff --quiet && git diff --cached --quiet; then
  # A repair that changes nothing means the failure needs a human: pushing an
  # empty commit would hide the failure behind a new head.
  echo "::error::the mechanical repair produced no change; escalating instead"
  exit 2
fi

git add -A
git commit -m "ci: apply the mechanical repair for the failed gate"

# No `[skip ci]`: the pushed head must get its own full run, or the fix lands
# on a commit no gate ever saw (the defect this loop exists to remove).
git push origin "HEAD:${branch}"
echo "pushed $(git rev-parse HEAD) to ${branch}; that push re-runs the gate"
