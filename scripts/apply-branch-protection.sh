#!/usr/bin/env bash
# Enforce the required checks on a branch (ADDITIONAL_TESTS A9).
#
# Without this, a gate is advisory: `main` had no protection, so a red run
# decorated the PR and nothing stopped the merge.
#
#   --check   (default, offline) prove every required check is declared as a job
#             `name:` in .github/workflows/ and print the payload that would be
#             applied. Safe anywhere, no token.
#   --apply   PUT the protection, read it back and assert it matches. Needs
#             BRANCH_PROTECTION_TOKEN (a token with `administration: write`; the
#             workflow GITHUB_TOKEN cannot manage branch protection).
#
# A PUT replaces the WHOLE classic branch-protection policy, so `--apply` first
# snapshots whatever is already there and refuses to replace it unless
# BRANCH_PROTECTION_REPLACE=1 is set deliberately: otherwise an operator
# following this procedure could silently delete required reviews or push
# restrictions that someone else added.
#
# Environment: BRANCH (default main), GITHUB_REPOSITORY (required for --apply),
#              BRANCH_PROTECTION_TOKEN (required for --apply),
#              BRANCH_PROTECTION_REPLACE (1 = replace an existing policy),
#              GITHUB_API_URL (default https://api.github.com).
set -euo pipefail

mode="${1:---check}"
branch="${BRANCH:-main}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
api="${GITHUB_API_URL:-https://api.github.com}"
# `release#1` is a valid branch name: percent-encode the whole value so it stays
# ONE path segment (an unencoded `#` would turn the rest of the URL into a
# fragment, and a `/` would add a path segment).
branch_path="$(jq -rn --arg b "${branch}" '$b|@uri')"

python3 "${root}/tests/ci_outcomes.py" --check-workflows --root "${root}"
python3 "${root}/tests/ci_outcomes.py" --payload | jq .

case "${mode}" in
  --check)
    echo "check passed: every required check is declared by a workflow job (nothing applied)"
    ;;
  --apply)
    : "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required for --apply}"
    : "${BRANCH_PROTECTION_TOKEN:?BRANCH_PROTECTION_TOKEN (administration:write) is required for --apply}"
    payload="$(python3 "${root}/tests/ci_outcomes.py" --payload)"
    protection_url="${api}/repos/${GITHUB_REPOSITORY}/branches/${branch_path}/protection"
    # The branch is percent-encoded in the URL, never in a filename: a 220-byte
    # branch name encodes to more than NAME_MAX (255), and the snapshot write would
    # fail before the PUT. Short fixed names inside a private temp directory.
    workdir="$(mktemp -d)"
    snapshot="${workdir}/protection-before.json"
    readback="${workdir}/protection-readback.json"

    # A full PUT replaces every control, so an existing policy is never replaced
    # silently: snapshot it, then require an explicit, reviewed opt-in.
    existing_status="$(curl -sS -o "${snapshot}" -w '%{http_code}' \
      -H "Authorization: Bearer ${BRANCH_PROTECTION_TOKEN}" \
      -H "Accept: application/vnd.github+json" \
      "${protection_url}")"
    case "${existing_status}" in
      404)
        echo "no existing protection on ${branch}; applying the required checks"
        ;;
      200)
        if [[ "${BRANCH_PROTECTION_REPLACE:-0}" != "1" ]]; then
          echo "::error::${branch} already has a branch-protection policy. A PUT replaces ALL of it (required PR reviews, push restrictions, admin enforcement), so this refuses to continue. Review the snapshot at ${snapshot} and re-run with BRANCH_PROTECTION_REPLACE=1 to replace it deliberately."
          exit 1
        fi
        echo "::notice::replacing the existing protection on ${branch}; the previous policy is saved at ${snapshot}"
        ;;
      *)
        echo "::error::cannot read the existing protection of ${branch} (HTTP ${existing_status}); refusing to replace it blind"
        exit 1
        ;;
    esac

    curl -sS --fail-with-body -X PUT \
      -H "Authorization: Bearer ${BRANCH_PROTECTION_TOKEN}" \
      -H "Accept: application/vnd.github+json" \
      -H "X-GitHub-Api-Version: 2022-11-28" \
      "${protection_url}" \
      -d "${payload}" > /dev/null
    echo "protection applied to ${branch}"

    curl -sS --fail-with-body \
      -H "Authorization: Bearer ${BRANCH_PROTECTION_TOKEN}" \
      -H "Accept: application/vnd.github+json" \
      "${protection_url}" > "${readback}"

    expected="$(printf '%s' "${payload}" | jq -c '.required_status_checks.contexts | sort')"
    actual="$(jq -c '.required_status_checks.contexts | sort' "${readback}")"
    if [[ "${expected}" != "${actual}" ]]; then
      echo "::error::read-back mismatch: expected ${expected}, got ${actual}"
      exit 1
    fi
    strict="$(jq -r '.required_status_checks.strict' "${readback}")"
    if [[ "${strict}" != "true" ]]; then
      echo "::error::read-back says strict=${strict}; a stale branch must re-run the gate"
      exit 1
    fi
    # Verify the rest of the policy too: the read-back is the only evidence that
    # what was applied is what the payload promised.
    for expected_flag in "allow_force_pushes:false" "allow_deletions:false" "required_conversation_resolution:true"; do
      field="${expected_flag%%:*}"
      want="${expected_flag##*:}"
      got="$(jq -r ".${field}.enabled" "${readback}")"
      if [[ "${got}" != "${want}" ]]; then
        echo "::error::read-back says ${field}.enabled=${got}, expected ${want}"
        exit 1
      fi
    done
    echo "verified: $(jq -r '.required_status_checks.contexts | length' "${readback}") required checks, strict=true, force pushes and deletions blocked, conversation resolution required"
    ;;
  *)
    echo "usage: $0 [--check|--apply]" >&2
    exit 2
    ;;
esac
