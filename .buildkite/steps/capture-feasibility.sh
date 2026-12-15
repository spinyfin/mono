#!/usr/bin/env bash
# Gated fleet capture feasibility probe pipeline steps.
# Ships inert until a main build is started with CAPTURE_FEASIBILITY=1 and the
# repo owner approves the block step.
set -euo pipefail
set +x

[[ "${BUILDKITE:-}" == true ]] || { echo 'Capture feasibility jobs require Buildkite' >&2; exit 1; }
[[ "${BUILDKITE_BRANCH:-}" == main && "${BUILDKITE_PULL_REQUEST:-false}" == false ]] || {
  echo 'Capture feasibility jobs require a main-branch Buildkite build' >&2
  exit 1
}
[[ "${CAPTURE_FEASIBILITY:-}" == 1 ]] || {
  echo 'Capture feasibility jobs require CAPTURE_FEASIBILITY=1' >&2
  exit 1
}

repo="${BUILDKITE_BUILD_CHECKOUT_PATH:?}"
# Manual Buildkite builds can carry BUILDKITE_COMMIT=HEAD. Name the actual
# checked-out commit, not that symbolic request.
commit="$(git -C "$repo" rev-parse HEAD)"
version="${BUILDKITE_BUILD_NUMBER:?}-${commit}"
[[ "$version" =~ ^[0-9]+-[a-f0-9]{40}$ ]] || { echo 'Invalid capture feasibility version' >&2; exit 1; }
artifacts="${repo}/capture-feasibility-artifacts/${version}"
export PYTHONDONTWRITEBYTECODE=1

case "${1:-}" in
  select)
    export CAPTURE_FEASIBILITY_VERSION="$version"
    buildkite-agent pipeline upload "${repo}/.buildkite/pipeline-capture-feasibility.yml"
    ;;
  build)
    case "$(uname -s)-$(uname -m)" in
      Darwin-arm64) ;;
      *) echo 'Boss.app feasibility build requires a Darwin-arm64 agent' >&2; exit 1 ;;
    esac
    # No credentials are passed to this build; remote macOS execution is safe.
    CI_REMOTE_EXECUTION_ALLOWED=1
    source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"

    echo "--- :package: [capture-feasibility] preparing app packaging"
    "${repo}/tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh"

    build_report="$(mktemp -d "${TMPDIR:-/tmp}/capture-feasibility-bep.XXXXXX")"
    ci_set_exit_trap "rm -rf -- $(printf '%q' "${build_report}")"

    echo "--- :bazel: [capture-feasibility] building Boss.app"
    bazel build --remote_download_outputs=toplevel \
      --build_event_json_file="${build_report}/events.json" \
      --nobuild_event_json_file_path_conversion \
      //tools/boss/app-macos:Boss

    zip_path="$(python3 -B "${repo}/.buildkite/steps/boss-release-output.py" --allow-non-opt "${build_report}/events.json")"
    [[ -f "${zip_path}" ]] || { echo "Boss.zip not found at ${zip_path}" >&2; exit 1; }

    echo "--- :package: [capture-feasibility] packaging capture artifacts"
    mkdir -p "${artifacts}"
    cp "${zip_path}" "${artifacts}/Boss.zip"
    python3 -B -c '
import hashlib
from pathlib import Path
import sys

src = Path(sys.argv[1])
dst = Path(sys.argv[2])
digest = hashlib.sha256(src.read_bytes()).hexdigest()
dst.write_text(f"{digest}  {src.name}\n", encoding="utf-8")
' "${artifacts}/Boss.zip" "${artifacts}/Boss.zip.sha256"

    buildkite-agent artifact upload "capture-feasibility-artifacts/${version}/Boss.zip"
    buildkite-agent artifact upload "capture-feasibility-artifacts/${version}/Boss.zip.sha256"
    ;;
  run)
    [[ "$(hostname -s)" == headcrash ]] || {
      echo 'Capture feasibility driver must run on headcrash' >&2
      exit 1
    }
    mkdir -p "${artifacts}"
    buildkite-agent artifact download "capture-feasibility-artifacts/${version}/Boss.zip" "$repo" \
      --step capture-feasibility-build-boss
    buildkite-agent artifact download "capture-feasibility-artifacts/${version}/Boss.zip.sha256" "$repo" \
      --step capture-feasibility-build-boss

    python3 -B -c '
import hashlib
from pathlib import Path
import sys

src = Path(sys.argv[1])
expected = Path(sys.argv[2]).read_text(encoding="utf-8").split()[0]
actual = hashlib.sha256(src.read_bytes()).hexdigest()
if actual != expected:
    raise SystemExit(f"Boss.zip checksum mismatch: expected {expected}, got {actual}")
' "${artifacts}/Boss.zip" "${artifacts}/Boss.zip.sha256"

    source "${repo}/.buildkite/steps/boss-signing-env.sh"
    credentials="$(mktemp -d "${TMPDIR:-/tmp}/capture-feasibility-creds.XXXXXX")"
    trap 'rm -rf -- "$credentials"' EXIT
    umask 077
    deploy_key="$(_read_secret NATIVELINK_DEPLOY_SSH_KEY)"
    known_hosts="$(_read_secret NATIVELINK_DEPLOY_KNOWN_HOSTS)"
    [[ -n "$deploy_key" && -n "$known_hosts" ]] || {
      echo 'Missing NativeLink deployment SSH key or pinned host keys' >&2
      exit 1
    }
    printf '%s\n' "$deploy_key" >"${credentials}/identity"
    printf '%s\n' "$known_hosts" >"${credentials}/known_hosts"
    unset deploy_key known_hosts NATIVELINK_DEPLOY_SSH_KEY NATIVELINK_DEPLOY_KNOWN_HOSTS

    python3 -B "${repo}/tools/capture-service/feasibility/run_probe.py" \
      --hosts-json "${repo}/tools/remote-execution/nativelink/release/hosts.json" \
      --boss-zip "${artifacts}/Boss.zip" \
      --identity "${credentials}/identity" \
      --known-hosts "${credentials}/known_hosts" \
      --output-dir "${artifacts}/reports"
    ;;
  *)
    echo 'usage: capture-feasibility.sh select|build|run' >&2
    exit 1
    ;;
esac
