#!/usr/bin/env bash
# No Bazel bootstrap or secrets on the no-op path. Unknown release state
# falls through to all verification and the authoritative release prepare.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-skip.sh"
buildkite-agent pipeline upload .buildkite/pipeline-verify.yml
