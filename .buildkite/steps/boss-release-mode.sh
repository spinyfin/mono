#!/usr/bin/env bash
# Matches pipeline.yml's release decision condition.
ci_boss_release_build() {
  [[ "${BUILDKITE_BRANCH:-}" == main && "${BOSS_SIGNING_PREFLIGHT:-}" != 1 && "${NATIVELINK_GRAFANA_PUBLISH:-}" != 1 ]] || return 1
  case "${BUILDKITE_SOURCE:-}" in
    schedule | ui | api) return 0 ;;
    *) return 1 ;;
  esac
}
