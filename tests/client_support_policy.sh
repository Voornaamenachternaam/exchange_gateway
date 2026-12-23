#!/usr/bin/env bash
# Keep the supported client architecture consistent across executable code and
# operator guidance. Historical ROADMAPrecords and read-only Performance.md are
# deliberately excluded. New Outlook may be named only as an unsupported client.
set -uo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
failed=0

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  failed=1
}

require() {
  local file=$1
  local text=$2
  grep -Fq -- "$text" "$file" || fail "$file is missing required client contract: $text"
}

require README.md 'Classic Outlook for Windows, Version 2408, Build 16.0.17932.21056, 64-bit'
require README.md 'Outlook Android 5.2645.1'
require README.md '**Unsupported; use Classic Outlook**'
require docs/DEPLOY_RUNBOOK.md '## 5. Add the account in Classic Outlook for Windows'
require docs/DEPLOY_RUNBOOK.md '**Classic Outlook Version 2408 Build 16.0.17932.21056 (64-bit)**'
require docs/DEPLOY_RUNBOOK.md 'MAPI/HTTP mailbox: `/mapi/emsmdb`'
require docs/DEPLOY_RUNBOOK.md 'NSPI address book: `/mapi/nspi`'
require docs/DEPLOY_RUNBOOK.md 'EWS supporting services: `/EWS/Exchange.asmx`'
require docs/DEPLOY_RUNBOOK.md '**New Outlook for Windows must not be used for this account.**'
require docs/DEPLOY_RUNBOOK.md 'Android remains a separate EAS path'
require docs/CLOUDFLARED_SETUP.md '**Use Classic Outlook for Windows, not New Outlook.**'
require docs/CLOUDFLARED_SETUP.md 'Classic Outlook uses MAPI `NotificationWait`, not EAS'
require docs/AGENTS.md 'Classic Outlook for Windows Version 2408 Build 16.0.17932.21056 (64-bit)'
require docs/AGENTS.md 'Outlook Android 5.2645.1'
require docs/AGENTS.md 'Toolchain: Rust 1.100.1'
require docs/ROADMAP.md '**The requested use-case is not ready for deployment.**'
require tests/CLASSIC_OUTLOOK_ACCEPTANCE.md 'Version 2408, Build'
require tests/CLASSIC_OUTLOOK_ACCEPTANCE.md '16.0.17932.21056, 64-bit'
require tests/CLASSIC_OUTLOOK_ACCEPTANCE.md '**NOT PRODUCTION-APPROVED until evidence is supplied**'
require tests/OUTLOOK_CLOUDFLARE_SMOKE.md 'CLASSIC_OUTLOOK_ACCEPTANCE.md'
require .github/workflows/ci.yml 'Run supported-client policy check'
require .github/workflows/ci.yml 'tests/client_support_policy.sh'

# The old product/build claims must not survive outside historical audit files.
if git grep -n -E '20251205004\.10|5\.2641\.1|parse_new_outlook_windows_option_matrix' -- \
    ':!AUDIT.md' ':!Performance.md' ':!exchange_protocols' \
    ':!tests/client_support_policy.sh' | grep -q .; then
  fail 'obsolete New Outlook product/build or Windows EAS fixture claim remains'
fi

# New Outlook cannot become a supported protocol target in production code.
if git grep -n -i -E 'new[[:space:]]+outlook' -- src docker-compose.yml cloudflared/config.yml | grep -q .; then
  fail 'New Outlook reference found in production code/deployment configuration'
fi

# Android is EAS-only in this deployment. Match explicit connection claims,
# not a list that happens to contain both Android and Classic protocol names.
if git grep -n -E 'Android.{0,60}(connects?|uses?) (via |over |through )?MAPI/HTTP|Android.{0,60}MAPI/HTTP (client|surface)|MAPI/HTTP.{0,40}(for|to) Android' -- \
    src README.md docs/DEPLOY_RUNBOOK.md docs/CLOUDFLARED_SETUP.md docker-compose.yml \
    cloudflared/config.yml docs/AGENTS.md | grep -q .; then
  fail 'Android is incorrectly described as a MAPI/HTTP client'
fi

if grep -Fq 'Add the account in New Outlook' docs/DEPLOY_RUNBOOK.md; then
  fail 'New Outlook onboarding returned to the deployment runbook'
fi
if grep -Fq 'Classic Outlook for Windows cannot reach this EAS endpoint' docs/CLOUDFLARED_SETUP.md; then
  fail 'New Outlook limitation was incorrectly assigned to Classic Outlook'
fi

# Ensure acceptance cannot be silently marked successful without evidence.
if grep -Eq '^\| Result \| \*\*(PASS|PASSED|PRODUCTION-APPROVED)' tests/CLASSIC_OUTLOOK_ACCEPTANCE.md; then
  fail 'acceptance matrix was marked approved without an evidence-backed review'
fi

if (( failed != 0 )); then
  exit 1
fi
printf 'PASS: Classic Outlook is the only supported Windows target; New Outlook is explicitly rejected.\n'
printf 'PASS: Android EAS, Classic POX/MAPI/HTTP/EWS/NSPI/OAB, and acceptance evidence are documented.\n'
