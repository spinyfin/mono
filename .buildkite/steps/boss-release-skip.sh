#!/usr/bin/env bash
# Shared early no-op decision; a confirmed no-op exits the caller.
# Cheap already-released / no-relevant-changes skip. ci-env.sh installs
# bin/release via repobin, which builds //tools/release before `prepare` can
# see that the run is a no-op. On a no-op check that build is most of the step.
# Fetch tags first (Buildkite checkouts do not). Skip here when:
#   1. resume-draft (RELEASE_RESUME_DRAFT / CHECKLEFT_RESUME_DRAFT) is not 1,
#   2. tools/boss/release.toml parses cleanly,
#   3. R2's public manifest is readable (404 counts as empty; on error with R2
#      enabled, fall through to `prepare`; with BOSS_RELEASE_R2=0, warn and use
#      GitHub state only),
#   4. and one of:
#        a. HEAD is the highest released version across published GitHub
#           releases and R2's `boss/latest.json` (`releases[0].commit`).
#           Matches `should_skip` AlreadyReleased.
#        b. BUILDKITE_SOURCE=schedule, HEAD is untagged, and `git diff
#           --name-only <latest-released-sha>..HEAD` matches no change_paths
#           from release.toml. Matches `should_skip` NoRelevantChanges.
# A HEAD pinned to an older release, an unshipped draft, a missing release, a
# gh or R2 error, a config parse error, resume-draft, an untagged UI/API HEAD,
# and a scheduled HEAD with release-affecting changes all fall through to
# `bin/release prepare` (or, for decide, to uploading the release fragment).
# shellcheck source=fetch-boss-tags.sh
source "$(dirname "${BASH_SOURCE[0]}")/fetch-boss-tags.sh"
# shellcheck source=boss-head-release-tag.sh
source "$(dirname "${BASH_SOURCE[0]}")/boss-head-release-tag.sh"
if ! ci_fetch_boss_tags; then
  echo "ERROR: failed to fetch boss-v* tags from origin. Refusing to decide a release from stale tags." >&2
  exit 1
fi
if ! ci_boss_load_release_config "tools/boss/release.toml"; then
  ci_boss_early_skip_not_taken "release.toml parse failed"
else
  r2_manifest_ok=1
  if ! ci_boss_load_r2_manifest_if_needed; then
    if ci_boss_r2_enabled; then
      r2_manifest_ok=0
      ci_boss_early_skip_not_taken "r2 manifest error: ${CI_BOSS_R2_ERROR}"
    else
      echo "warning: BOSS_RELEASE_R2=0 and R2 manifest could not be read (${CI_BOSS_R2_ERROR}); continuing with GitHub state only" >&2
      CI_BOSS_R2_MANIFEST_ROWS=""
    fi
  fi

  if (( r2_manifest_ok == 1 )); then
    head_sha="$(ci_boss_git . rev-list -n 1 HEAD 2>/dev/null || true)"
    r2_latest_entry="$(printf '%s\n' "$CI_BOSS_R2_MANIFEST_ROWS" | ci_boss_select_latest_r2_family_entry || true)"
    r2_latest_sha=""
    if [[ -n "$r2_latest_entry" ]]; then
      r2_latest_sha="${r2_latest_entry#*$'\t'}"
    fi

    if tag="$(ci_boss_head_release_tag)"; then
      if ci_boss_resume_draft_enabled; then
        ci_boss_early_skip_not_taken "resume-draft set"
      elif ! ci_boss_load_github_rows_if_needed "${CI_BOSS_RELEASE_REPO}"; then
        ci_boss_early_skip_not_taken "gh error: ${CI_BOSS_GH_STDERR}"
      else
        ci_boss_select_latest_released_tag_and_sha . || true
        if [[ -n "${CI_BOSS_LATEST_RELEASED_TAG}" && "${CI_BOSS_LATEST_RELEASED_TAG}" == "$tag" ]]; then
          echo "$(ci_boss_already_released_skip_message "${CI_BOSS_LATEST_RELEASED_TAG}")"
          exit 0
        fi
        head_draft="$(printf '%s\n' "$CI_BOSS_RELEASE_ROWS" | ci_boss_row_draft_for_tag "$tag")"
        if [[ "$head_draft" == "false" ]] || ci_boss_r2_manifest_contains_tag "$tag"; then
          ci_boss_early_skip_not_taken "newer published release exists"
        else
          ci_boss_early_skip_not_taken "release is a draft"
        fi
      fi
    elif [[ -n "$head_sha" && -n "$r2_latest_sha" && "$head_sha" == "$r2_latest_sha" ]]; then
      if ci_boss_resume_draft_enabled; then
        ci_boss_early_skip_not_taken "resume-draft set"
      elif ! ci_boss_load_github_rows_if_needed "${CI_BOSS_RELEASE_REPO}"; then
        ci_boss_early_skip_not_taken "gh error: ${CI_BOSS_GH_STDERR}"
      else
        ci_boss_select_latest_released_tag_and_sha . || true
        if [[ -n "${CI_BOSS_LATEST_RELEASED_TAG}" && "${CI_BOSS_LATEST_RELEASED_SHA}" == "$head_sha" ]]; then
          echo "$(ci_boss_already_released_skip_message "${CI_BOSS_LATEST_RELEASED_TAG}")"
          exit 0
        fi
      fi
    elif [[ "${BUILDKITE_SOURCE:-}" == "schedule" ]]; then
      ci_boss_try_skip_no_relevant_changes
    fi
  fi
fi
