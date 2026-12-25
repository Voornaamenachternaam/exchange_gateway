#!/usr/bin/env bash
# Repair a mechanical gate failure and push it, in two deliberately separate
# phases (ADDITIONAL_TESTS A9):
#
#   prepare  checks out the failing branch, runs the mechanical fixers, and
#            commits. It must run with NO credential in its environment: it
#            executes code from the branch (cargo/rustfmt build scripts), so a
#            token reachable from here would be a privilege escalation.
#   push     pushes the prepared commit. It runs no branch code, so it is the
#            only phase that receives a token.
#
# Only `cargo fmt`, `cargo fetch --manifest-path fuzz/Cargo.toml` and
# `cargo clippy --fix` are ever executed: everything else is escalated, because
# a machine must not rewrite tested code.
#
# Usage: ci_autofix.sh prepare DECISION.json RUN.json
#        ci_autofix.sh push RUN.json
# Exit status: 0 ok, 2 the repair changed nothing -> escalate, 3 the branch moved
#              (no-op: the newer head gets its own triage), 1 anything else.
set -euo pipefail

mode="${1:?prepare|push}"
head_file="/tmp/ci-autofix-head"

case "${mode}" in
  prepare)
    decision="${2:?decision json}"
    run="${3:?run json}"
    repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"
    branch="$(jq -r '.branch // empty' "${run}")"
    failed_sha="$(jq -r '.head_sha // empty' "${run}")"
    same_repo="$(jq -r '.same_repo // false' "${run}")"

    if [[ -z "${branch}" || "${branch}" == "null" ]]; then
      echo "::error::the run has no branch to repair"
      exit 1
    fi
    if [[ "${same_repo}" != "true" ]]; then
      echo "::error::refusing to touch ${branch}: the head repository is not ${repo}"
      exit 1
    fi

    mapfile -t fixers < <(jq -r '.fixers[]?' "${decision}")
    if [[ "${#fixers[@]}" -eq 0 ]]; then
      echo "::error::the decision named no fixer"
      exit 1
    fi
    # The decision file is produced by tests/ci_outcomes.py, but this script also
    # accepts one from whoever runs it, so the commands are allowlisted here too:
    # an unlisted string is refused rather than executed.
    allowed=(
      "cargo fmt --all"
      "cargo fetch --manifest-path fuzz/Cargo.toml"
      "cargo clippy --fix --all-targets --allow-dirty --allow-staged"
    )
    for fixer in "${fixers[@]}"; do
      permitted=false
      for candidate in "${allowed[@]}"; do
        [[ "${fixer}" == "${candidate}" ]] && permitted=true
      done
      if [[ "${permitted}" != true ]]; then
        echo "::error::refusing to run a fixer that is not allowlisted: ${fixer}"
        exit 1
      fi
    done

    git config user.name "github-actions[bot]"
    git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
    git fetch --no-tags origin "refs/heads/${branch}:refs/remotes/origin/${branch}"
    git checkout -B "${branch}" "refs/remotes/origin/${branch}"
    if [[ -n "${failed_sha}" && "${failed_sha}" != "null" && "$(git rev-parse HEAD)" != "${failed_sha}" ]]; then
      echo "::notice::${branch} moved since the failed run (${failed_sha}); the newer head gets its own triage"
      exit 3
    fi

    for fixer in "${fixers[@]}"; do
      echo "running: ${fixer}"
      # Allowlisted above against the three fixed strings, so the word split below
      # cannot introduce anything that was not checked.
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
    git commit -q -m "ci: apply the mechanical repair for the failed gate"
    git rev-parse HEAD > "${head_file}"
    echo "prepared $(cat "${head_file}") for ${branch}"
    ;;
  push)
    run="${2:?run json}"
    branch="$(jq -r '.branch // empty' "${run}")"
    token="${GH_TOKEN:?GH_TOKEN is required to push}"
    if [[ -z "${branch}" || "${branch}" == "null" ]]; then
      echo "::error::no branch to push to"
      exit 1
    fi
    if [[ ! -s "${head_file}" ]]; then
      echo "::error::no prepared commit at ${head_file}"
      exit 1
    fi
    sha="$(cat "${head_file}")"
    if [[ ! "${sha}" =~ ^[0-9a-f]{40}$ ]]; then
      echo "::error::the prepared commit '${sha}' is not a commit id"
      exit 1
    fi
    # The token travels in an environment-provided git config value: not in argv
    # and not on disk, and only for this one push.
    auth="$(printf 'x-access-token:%s' "${token}" | base64 -w0)"
    GIT_CONFIG_COUNT=1 \
      GIT_CONFIG_KEY_0="http.https://github.com/.extraheader" \
      GIT_CONFIG_VALUE_0="AUTHORIZATION: basic ${auth}" \
      git push origin "${sha}:refs/heads/${branch}"
    echo "pushed ${sha} to ${branch}; that push re-runs the gate"
    ;;
  *)
    echo "usage: $0 prepare DECISION.json RUN.json | push RUN.json" >&2
    exit 2
    ;;
esac
