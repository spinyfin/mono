#!/usr/bin/env bash
# boss-signing-preflight.sh — on-demand check that a Mac in the release pool
# can sign and notarize Boss.app. Signs nothing that ships, pushes no tag and
# creates no release.
#
# Runs only in a build created with BOSS_SIGNING_PREFLIGHT=1 (see pipeline.yml),
# which also keeps the release step out of that build:
#
#   bk build create -p mono -b main -e BOSS_SIGNING_PREFLIGHT=1
#
# It does exactly what boss-release.sh does before `release prepare`: reads the
# signing settings from the Buildkite secrets, imports the Developer ID
# identity into a keychain that exists only for this job, makes a trial
# signature with it, and asks Apple's notary service to accept the notary
# credentials. Whichever Mac in the pool picks the job up, the result is the
# same, because nothing it uses is installed on the Mac.
#
# See tools/boss/docs/boss-app-signing.md.
set -euo pipefail
set +x

# shellcheck source=boss-signing-env.sh
source "$(dirname "${BASH_SOURCE[0]}")/boss-signing-env.sh"

echo "--- [boss-signing-preflight] checking the signing identity and notary credentials"
echo "[boss-signing-preflight] agent: $(hostname -s 2>/dev/null || uname -n) ($(uname -sm))"

load_signing_settings
SIGN_TOOL="tools/boss/installer/sign-boss-app.sh"
with_signing_env "${SIGN_TOOL}" preflight --notary

echo "[boss-signing-preflight] ok: this Mac can sign and notarize a Boss release from the Buildkite secrets alone"
