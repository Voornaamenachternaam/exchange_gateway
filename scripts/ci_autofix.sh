#!/usr/bin/env bash
# Repair a mechanical gate failure in two isolated phases (ADDITIONAL_TESTS A9):
#
#   prepare  checks out the failing branch, runs the mechanical fixers and writes
#            the resulting diff as a patch. It executes code from the branch
#            (build scripts, proc macros), so it MUST run with no credential in
#            its environment and on a runner that is thrown away afterwards.
#   publish  applies that patch to the authorized failed commit on a FRESH runner
#            and pushes it. It runs no branch code: the patch is validated (a
#            modification-only diff of Rust sources and fuzz/Cargo.lock), and the
#            destination branch must still be at the failed commit. The token is
#            in scope only here.
#
# Splitting the phases is what keeps the token away from branch code: staging the
# script outside the checkout is not enough, because a branch-controlled build
# script can rewrite anything a later step on the same runner executes.
#
# Only `cargo fmt`, `cargo fetch --manifest-path fuzz/Cargo.toml` and
# `cargo clippy --fix` are ever executed: everything else is escalated, because a
# machine must not rewrite tested code.
#
# Usage: ci_autofix.sh prepare DECISION.json RUN.json PATCH
#        ci_autofix.sh publish RUN.json PATCH
# Exit status: 0 ok, 2 the repair changed nothing -> escalate, 3 the branch was
#              PROVEN to have moved or to be gone (no-op: the newer head gets its
#              own triage), 1 anything else - including a fetch or lookup failure
#              that cannot prove either, which must escalate, not pass silently.
set -euo pipefail

# A repair may only modify these paths. `cargo fmt` and `clippy --fix` rewrite
# Rust sources; the lockfile fixer rewrites fuzz/Cargo.lock. Anything else is not
# a mechanical repair, and the publish phase refuses it even if the prepare phase
# (which ran branch code) produced it.
repair_path_allowed() {
  case "$1" in
    *.rs | fuzz/Cargo.lock) return 0 ;;
    *) return 1 ;;
  esac
}

MAX_PATCH_BYTES=$((8 * 1024 * 1024))

mode="${1:?prepare|publish}"

case "${mode}" in
  prepare)
    decision="${2:?decision json}"
    run="${3:?run json}"
    patch="${4:?patch output path}"
    repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required}"
    branch="$(jq -r '.branch // empty' "${run}")"
    failed_sha="$(jq -r '.head_sha // empty' "${run}")"
    same_repo="$(jq -r '.same_repo // false' "${run}")"
    default_branch="$(jq -r '.default_branch // empty' "${run}")"

    if [[ -z "${branch}" || "${branch}" == "null" ]]; then
      echo "::error::the run has no branch to repair"
      exit 1
    fi
    if [[ "${same_repo}" != "true" ]]; then
      echo "::error::refusing to touch ${branch}: the head repository is not ${repo}"
      exit 1
    fi
    if [[ -z "${default_branch}" || "${branch}" == "${default_branch}" ]]; then
      echo "::error::refusing to repair ${branch}: the default branch is protected and cannot receive an automated push"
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
    if ! git fetch --no-tags origin "refs/heads/${branch}:refs/remotes/origin/${branch}"; then
      # A fetch failure is ambiguous: the branch may be gone, or the network, the
      # credential or the remote may be broken. Only a lookup that SUCCEEDS and
      # finds no ref proves the branch was deleted; everything else is a repair
      # failure that must escalate (exit 3 means "superseded, nothing to do").
      lookup=0
      git ls-remote --exit-code origin "refs/heads/${branch}" > /dev/null 2>&1 || lookup=$?
      if [[ "${lookup}" -eq 2 ]]; then
        echo "::notice::${branch} no longer exists; the newer head gets its own triage"
        exit 3
      fi
      echo "::error::cannot fetch ${branch} (git ls-remote exit ${lookup}); the repair cannot be prepared"
      exit 1
    fi
    git checkout -B "${branch}" "refs/remotes/origin/${branch}"
    # Start from exactly the branch tip: a reused runner must not carry a previous
    # run's edits into this repair's diff.
    git reset --hard --quiet
    git clean -fdq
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

    git add -A
    if git diff --cached --quiet; then
      # A repair that changes nothing means the failure needs a human: pushing an
      # empty commit would hide the failure behind a new head.
      echo "::error::the mechanical repair produced no change; escalating instead"
      exit 2
    fi

    # Only the content of existing files may change; the publish phase re-checks
    # this against the patch, which is the authoritative gate.
    summary="$(git diff --cached --summary)"
    if [[ -n "${summary}" ]]; then
      echo "::error::the repair added, deleted, renamed or chmod-ed a file: ${summary}"
      exit 1
    fi
    while IFS= read -r path; do
      if ! repair_path_allowed "${path}"; then
        echo "::error::the repair touched ${path}, which is not a Rust source or fuzz/Cargo.lock"
        exit 1
      fi
    done < <(git diff --cached --name-only)

    git diff --cached --binary > "${patch}"
    size="$(wc -c < "${patch}")"
    if [[ "${size}" -eq 0 ]]; then
      echo "::error::the prepared patch is empty"
      exit 1
    fi
    if [[ "${size}" -gt "${MAX_PATCH_BYTES}" ]]; then
      echo "::error::the prepared patch is ${size} bytes, above the ${MAX_PATCH_BYTES}-byte cap"
      exit 1
    fi
    echo "prepared a ${size}-byte repair for ${branch} at ${failed_sha}"
    ;;

  publish)
    run="${2:?run json}"
    patch="${3:?patch path}"
    branch="$(jq -r '.branch // empty' "${run}")"
    failed_sha="$(jq -r '.head_sha // empty' "${run}")"
    default_branch="$(jq -r '.default_branch // empty' "${run}")"
    token="${GH_TOKEN:-}"
    if [[ -z "${token}" ]]; then
      echo "::error::GH_TOKEN is required to publish a repair"
      exit 1
    fi

    if [[ -z "${branch}" || "${branch}" == "null" ]]; then
      echo "::error::no branch to push to"
      exit 1
    fi
    if [[ -z "${default_branch}" || "${branch}" == "${default_branch}" ]]; then
      echo "::error::refusing to push to ${branch}: the default branch is protected"
      exit 1
    fi
    if [[ ! "${failed_sha}" =~ ^[0-9a-f]{40}$ ]]; then
      echo "::error::the failed commit '${failed_sha}' is not a commit id"
      exit 1
    fi
    if [[ ! -s "${patch}" ]]; then
      echo "::error::no prepared patch at ${patch}"
      exit 1
    fi
    size="$(wc -c < "${patch}")"
    if [[ "${size}" -gt "${MAX_PATCH_BYTES}" ]]; then
      echo "::error::the prepared patch is ${size} bytes, above the ${MAX_PATCH_BYTES}-byte cap"
      exit 1
    fi

    # Everything up to the push runs no branch code: it checks out the authorized
    # commit's tree and applies a validated diff to it with git plumbing.
    if ! git fetch --no-tags origin "${failed_sha}"; then
      # Same rule as `prepare`: only a lookup that succeeds may report the branch
      # as moved or gone. A failed lookup is a repair failure, not a supersession.
      lookup=0
      remote_sha="$(git ls-remote origin "refs/heads/${branch}" 2> /dev/null | awk '{print $1}')" || lookup=$?
      if [[ "${lookup}" -eq 0 && "${remote_sha}" != "${failed_sha}" ]]; then
        echo "::notice::${failed_sha} is no longer on ${branch}; the newer head gets its own triage"
        exit 3
      fi
      echo "::error::cannot fetch the failed commit ${failed_sha} (git ls-remote exit ${lookup})"
      exit 1
    fi
    # Start from exactly the authorized tree, whatever the runner carried over.
    git checkout --force --detach "${failed_sha}"
    git reset --hard --quiet "${failed_sha}"
    git clean -fdq
    if ! git apply --index --binary --whitespace=nowarn "${patch}"; then
      echo "::error::the prepared patch does not apply to ${failed_sha}"
      exit 1
    fi
    summary="$(git diff --cached --summary)"
    if [[ -n "${summary}" ]]; then
      echo "::error::the repair added, deleted, renamed or chmod-ed a file: ${summary}"
      exit 1
    fi
    while IFS= read -r path; do
      if ! repair_path_allowed "${path}"; then
        echo "::error::refusing to publish a repair that touches ${path}"
        exit 1
      fi
    done < <(git diff --cached --name-only)

    git config user.name "github-actions[bot]"
    git config user.email "41898282+github-actions[bot]@users.noreply.github.com"
    git commit -q -m "ci: apply the mechanical repair for the failed gate"
    new_sha="$(git rev-parse HEAD)"

    # Compare-and-swap on the destination: the branch must still be exactly where
    # the failed run was. A deleted ref stays deleted (the owner's stop wins) and a
    # moved one belongs to a newer head. The check below gives the readable notice;
    # the push itself carries the same expectation as a lease, so the update is
    # atomic - without it a deletion between the check and the push would RECREATE
    # the branch the owner just removed.
    remote_sha="$(git ls-remote origin "refs/heads/${branch}" | awk '{print $1}')"
    if [[ -z "${remote_sha}" ]]; then
      echo "::notice::${branch} no longer exists; not recreating it"
      exit 3
    fi
    if [[ "${remote_sha}" != "${failed_sha}" ]]; then
      echo "::notice::${branch} moved to ${remote_sha}; the newer head gets its own triage"
      exit 3
    fi

    # The token travels in an environment-provided git config value: not in argv
    # and not on disk, and only for this one push.
    auth="$(printf 'x-access-token:%s' "${token}" | base64 -w0)"
    if ! GIT_CONFIG_COUNT=1 \
      GIT_CONFIG_KEY_0="http.https://github.com/.extraheader" \
      GIT_CONFIG_VALUE_0="AUTHORIZATION: basic ${auth}" \
      git push --force-with-lease="refs/heads/${branch}:${failed_sha}" \
        origin "${new_sha}:refs/heads/${branch}"; then
      lookup=0
      remote_sha="$(git ls-remote origin "refs/heads/${branch}" 2> /dev/null | awk '{print $1}')" || lookup=$?
      if [[ "${lookup}" -eq 0 && "${remote_sha}" != "${failed_sha}" ]]; then
        echo "::notice::${branch} moved while publishing (now ${remote_sha:-deleted}); the newer head gets its own triage"
        exit 3
      fi
      echo "::error::the push to ${branch} failed and the branch has not moved (git ls-remote exit ${lookup})"
      exit 1
    fi
    echo "pushed ${new_sha} to ${branch}"
    ;;

  *)
    echo "usage: $0 prepare DECISION.json RUN.json PATCH | publish RUN.json PATCH" >&2
    exit 2
    ;;
esac
