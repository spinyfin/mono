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
# Tags were freshly fetched by boss-release-skip.sh. A concurrent publisher
# already built this commit; retain verification and authoritative publication,
# but avoid redundant warming. Explicit draft recovery still warms normally.
if ! ci_boss_resume_draft_enabled && tag="$(ci_boss_head_release_tag)"; then
  echo "release warm skipped: HEAD already carries ${tag}"
else
  buildkite-agent pipeline upload .buildkite/pipeline-boss-release-warm.yml
fi
