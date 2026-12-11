#!/usr/bin/env bash
# No Bazel bootstrap or secrets on the no-op path. A confirmed already-released
# HEAD or a scheduled NoRelevantChanges HEAD uploads nothing. Drafts and
# unknown release state fall through to the release fragment (verification
# with distinct keys, warm, and publish) and authoritative release prepare.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-skip.sh"
buildkite-agent pipeline upload .buildkite/pipeline-verify.yml
