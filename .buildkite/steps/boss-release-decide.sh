#!/usr/bin/env bash
# No Bazel bootstrap or secrets on the no-op path. A confirmed already-released
# HEAD, a scheduled NoRelevantChanges HEAD, or a scheduled unpublished draft
# for HEAD uploads nothing. Unknown release state falls through to the
# release fragment (verification with distinct keys, warm, and publish) and
# the authoritative release prepare.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-skip.sh"
buildkite-agent pipeline upload .buildkite/pipeline-verify.yml
