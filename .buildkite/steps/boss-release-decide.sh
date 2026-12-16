#!/usr/bin/env bash
# No Bazel bootstrap or secrets on the no-op path. Before the skip logic runs
# (which exits when HEAD needs no release), queue the non-blocking GitHub mirror
# step whenever any R2-shipped release in boss/latest.json is still a GitHub
# draft so scheduled builds keep retrying until GitHub catches up.
# A confirmed already-released HEAD or a scheduled NoRelevantChanges HEAD
# uploads no verification or release jobs. Unshipped drafts and unknown release
# state fall through to pipeline-verify.yml and authoritative `release prepare`.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/boss-head-release-tag.sh"
ci_boss_require_release_destination
ci_boss_queue_pending_github_mirror "tools/boss/release.toml"
source "$(dirname "${BASH_SOURCE[0]}")/boss-release-skip.sh"
buildkite-agent pipeline upload .buildkite/pipeline-verify.yml
