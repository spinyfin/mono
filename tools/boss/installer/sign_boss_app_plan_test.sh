#!/bin/bash
#
# Runs `sign-boss-app.sh plan` against the real staged Boss.app (not a mock),
# so a change to the bundle that the signer cannot handle fails here rather
# than in a release: a Mach-O inside a nested bundle, a path it refuses, or
# the engine or a command line tool leaving the set it signs.
#
# `plan` only reads the bundle. The one tool it needs that the test sandbox
# does not provide is plutil, so a stand-in reads the real Info.plist.
#
# No here-documents: the sandbox denies the temp files bash 3.2 backs them
# with.

set -euo pipefail

app="${1:?usage: sign_boss_app_plan_test.sh <Boss.app> <engine path inside it>}"
engine_fragment="${2:?usage: sign_boss_app_plan_test.sh <Boss.app> <engine path inside it>}"

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
signer="${workspace}/tools/boss/installer/sign-boss-app.sh"
fake_tools="${workspace}/tools/boss/installer/testdata/fake_apple_tools.sh"
scratch="${TEST_TMPDIR:?}/sign-boss-app-plan"
readonly BUNDLE_ID="dev.spinyfin.bossmacapp"

mkdir -p "${scratch}/bin" "${scratch}/state"
cp "${fake_tools}" "${scratch}/bin/plutil"
chmod +x "${scratch}/bin/plutil"
export PATH="${scratch}/bin:${PATH}"
export FAKE_STATE="${scratch}/state"

failures=0
fail() {
  failures=$((failures + 1))
  echo "FAIL: $*" >&2
}

plan="${scratch}/plan"
if ! bash "${signer}" plan "${app}" >"${plan}"; then
  echo "FAIL: sign-boss-app.sh cannot plan the signing of the real Boss.app" >&2
  exit 1
fi
echo "signing plan for the staged Boss.app:"
sed 's/^/  /' "${plan}"

if [[ "$(tail -1 "${plan}")" != "bundle"$'\t'"${BUNDLE_ID}"$'\t'"." ]]; then
  fail "the bundle itself must be signed last"
fi

# Everything the release step later runs or the app launches from the bundle.
for required in "${engine_fragment}" Contents/Resources/bin/boss Contents/Resources/bin/bossctl Contents/Resources/bin/claude-agent-acp Contents/Resources/bin/codex-agent-acp Contents/Resources/bin/codex-cli Contents/Resources/bin/codex-code-mode-host Contents/Resources/bin/opencode; do
  if [[ -z "$(awk -F '\t' -v path="${required}" '$1 == "nested" && $3 == path' "${plan}")" ]]; then
    fail "${required} is not in the signing plan"
  fi
done

if [[ -e "${app}/Contents/Resources/bin/claude" ]]; then
  fail "the adapter must use installed Claude, not ship a second CLI"
fi
if [[ -e "${app}/Contents/Resources/bin/codex" ]]; then
  fail "the coordinator Codex CLI must be named codex-cli, not codex"
fi

while IFS=$'\t' read -r kind identifier path; do
  [[ "${kind}" == "nested" ]] || continue
  if [[ "${path}" == Contents/MacOS/* ]]; then
    fail "the main executable is signed with the bundle, not on its own: ${path}"
  fi
  if [[ ! -f "${app}/${path}" ]]; then
    fail "the plan names a file that is not in the bundle: ${path}"
  fi
  if [[ "${identifier}" != "${BUNDLE_ID}."* ]]; then
    fail "${path} would be signed with identifier '${identifier}', outside ${BUNDLE_ID}."
  fi
done <"${plan}"

if [[ "${failures}" -ne 0 ]]; then
  exit 1
fi
echo "PASS"
