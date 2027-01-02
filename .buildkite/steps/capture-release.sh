#!/usr/bin/env bash
# Gated capture-service release and fleet rollout.
# Ships inert until a main build is started with CAPTURE_RELEASE=1 and the
# repo owner approves the block step. Does not stop NativeLink.
set -euo pipefail
set +x

[[ "${BUILDKITE:-}" == true ]] || { echo 'Capture release jobs require Buildkite' >&2; exit 1; }
[[ "${BUILDKITE_BRANCH:-}" == main && "${BUILDKITE_PULL_REQUEST:-false}" == false ]] || {
  echo 'Capture release jobs require a main-branch Buildkite build' >&2
  exit 1
}
[[ "${CAPTURE_RELEASE:-}" == 1 ]] || {
  echo 'Capture release jobs require CAPTURE_RELEASE=1' >&2
  exit 1
}

repo="${BUILDKITE_BUILD_CHECKOUT_PATH:?}"
commit="$(git -C "$repo" rev-parse HEAD)"
build_version="${BUILDKITE_BUILD_NUMBER:?}-${commit}"
[[ "$build_version" =~ ^[0-9]+-[a-f0-9]{40}$ ]] || { echo 'Invalid capture release version' >&2; exit 1; }
export PYTHONDONTWRITEBYTECODE=1
export CAPTURE_DEPLOY_DIR="${repo}/tools/capture-service/deploy"
export NATIVELINK_RELEASE_DIR="${repo}/tools/remote-execution/nativelink/release"
CONFIG="${repo}/tools/capture-service/release.toml"
RELEASE_LOG_PREFIX="capture-release"
IDENTIFIERS_SERVICE="com.brianduff.capture-service"
IDENTIFIERS_RUNNER="com.brianduff.capture-runner"
IDENTIFIERS_HELPER="com.brianduff.capture-helper"

copy_binary() {
  local src="$1" dest="$2"
  if [[ -d "$src" ]]; then
    local nested
    nested="$(find "$src" -type f -perm -111 | head -1)"
    [[ -n "$nested" ]] || { echo "No executable in $src" >&2; exit 1; }
    cp "$nested" "$dest"
  else
    cp "$src" "$dest"
  fi
  chmod 0755 "$dest"
}

case "${1:-}" in
  select)
    export CAPTURE_RELEASE_VERSION="$build_version"
    buildkite-agent pipeline upload "${repo}/.buildkite/pipeline-capture-release.yml"
    ;;
  prepare)
    echo "--- :rocket: [capture-release] prepare"
    tag="$(bin/release prepare --config "${CONFIG}")"
    if [[ -z "${tag}" ]]; then
      echo "[capture-release] prepare produced no tag" >&2
      exit 1
    fi
    echo "[capture-release] prepared ${tag}"
    ;;
  build)
    case "$(uname -s)-$(uname -m)" in
      Darwin-arm64) ;;
      *) echo 'Capture-service release build requires a Darwin-arm64 agent' >&2; exit 1 ;;
    esac
    # Do not set CI_REMOTE_EXECUTION_ALLOWED: this step signs on the Mac agent.
    CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"
    source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
    release_tag || exit 1
    tag="${RELEASE_TAG}"
    version="${tag#capture-v}"
    artifacts="${repo}/capture-artifacts/${version}"
    binaries="${repo}/capture-build/${version}/darwin-arm64"
    mkdir -p "$binaries" "$artifacts"

    echo "--- :bazel: [capture-release] building signed darwin-arm64 bundle"
    bazel build --remote_download_outputs=toplevel -c opt \
      //tools/capture-service:capture-service \
      //tools/capture-service/runner:capture-runner \
      //tools/capture-service/macos:capture-helper \
      //tools/cube:cube

    copy_binary "$(binary_path //tools/capture-service:capture-service)" "${binaries}/capture-service"
    copy_binary "$(binary_path //tools/capture-service/runner:capture-runner)" "${binaries}/capture-runner"
    copy_binary "$(binary_path //tools/capture-service/macos:capture-helper)" "${binaries}/capture-helper"
    copy_binary "$(binary_path //tools/cube:cube)" "${binaries}/cube"

    echo "--- :lock: [capture-release] signing standalone tools"
    source "${repo}/.buildkite/steps/boss-signing-env.sh"
    load_signing_settings
    signer="${repo}/tools/boss/installer/sign-boss-app.sh"
    with_signing_env bash "$signer" sign-tool "${binaries}/capture-service" "$IDENTIFIERS_SERVICE"
    with_signing_env bash "$signer" sign-tool "${binaries}/capture-runner" "$IDENTIFIERS_RUNNER"
    with_signing_env bash "$signer" sign-tool "${binaries}/capture-helper" "$IDENTIFIERS_HELPER"

    bazel_pin="$(tr -d '[:space:]' < "${repo}/.bazelversion")"
    [[ -n "$bazel_pin" ]] || { echo 'Could not read .bazelversion' >&2; exit 1; }
    jj_pin_file="${repo}/tools/capture-service/deploy/jj-version"
    [[ -f "$jj_pin_file" ]] || { echo "Missing reviewed jj pin file: $jj_pin_file" >&2; exit 1; }
    jj_pin="$(tr -d '[:space:]' < "$jj_pin_file")"
    [[ -n "$jj_pin" ]] || { echo "Could not read required jj version from $jj_pin_file" >&2; exit 1; }
    host_jj="$(jj --version 2>/dev/null | awk '{print $NF; exit}' || true)"
    [[ "$host_jj" == "$jj_pin" ]] || {
      echo "Build agent jj version (${host_jj:-missing}) does not match pinned version ${jj_pin} from ${jj_pin_file}" >&2
      exit 1
    }
    cube_pin="$("${binaries}/cube" --version 2>/dev/null | awk '{print $NF; exit}' || true)"
    [[ -n "$cube_pin" ]] || { echo 'Could not determine bundled cube version' >&2; exit 1; }
    python3 -B -c '
import json, sys
from pathlib import Path
Path(sys.argv[1]).write_text(json.dumps({
    "bazel": sys.argv[2],
    "jj": sys.argv[3],
    "cube": sys.argv[4],
    "helper": "com.brianduff.capture-helper",
}, indent=2) + "\n")
' "${binaries}/prerequisites.json" "$bazel_pin" "$jj_pin" "$cube_pin"

    echo "--- :package: [capture-release] packing bundle"
    python3 -B "${repo}/tools/capture-service/deploy/controller.py" pack \
      --repo "$repo" --binaries "$binaries" --output "$artifacts" --version "$version" \
      --prerequisites "${binaries}/prerequisites.json"
    asset="${artifacts}/capture-service-${version}-darwin-arm64.tar.gz"
    [[ -f "$asset" ]] || { echo "Packed archive missing: $asset" >&2; exit 1; }

    echo "--- :arrow_up: [capture-release] uploading release assets"
    bin/release upload --config "${CONFIG}" --tag "${tag}" \
      --asset "capture-service-${version}-darwin-arm64.tar.gz=${asset}"
    buildkite-agent artifact upload "capture-artifacts/${version}/capture-service-${version}-darwin-arm64.tar.gz"
    buildkite-agent artifact upload "capture-artifacts/${version}/capture-service-${version}-darwin-arm64.tar.gz.sha256"
    ;;
  publish)
    RELEASE_LOG_PREFIX="capture-release"
    source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
    release_tag || exit 1
    echo "--- :rocket: [capture-release] publish"
    bin/release publish --config "${CONFIG}" --tag "${RELEASE_TAG}"
    ;;
  deploy)
    [[ "$(hostname -s)" == headcrash ]] || {
      echo 'Capture rollout controller must run on headcrash' >&2
      exit 1
    }
    RELEASE_LOG_PREFIX="capture-release"
    CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"
    source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
    release_tag || exit 1
    tag="${RELEASE_TAG}"
    version="${tag#capture-v}"
    artifacts="${repo}/capture-artifacts/${version}"
    mkdir -p "$artifacts"
    buildkite-agent artifact download \
      "capture-artifacts/${version}/capture-service-${version}-darwin-arm64.tar.gz" "$repo" \
      --step capture-release-build-darwin
    buildkite-agent artifact download \
      "capture-artifacts/${version}/capture-service-${version}-darwin-arm64.tar.gz.sha256" "$repo" \
      --step capture-release-build-darwin

    echo "--- :bazel: [capture-release] building hub diagnose binary"
    bazel build --remote_download_outputs=toplevel -c opt //tools/capture-service:capture-service
    diagnose="$(binary_path //tools/capture-service:capture-service)"

    source "${repo}/.buildkite/steps/boss-signing-env.sh"
    credentials="$(mktemp -d "${TMPDIR:-/tmp}/capture-release-creds.XXXXXXXX")"
    trap 'rm -rf -- "$credentials"' EXIT
    umask 077
    deploy_key="$(_read_secret NATIVELINK_DEPLOY_SSH_KEY)"
    known_hosts="$(_read_secret NATIVELINK_DEPLOY_KNOWN_HOSTS)"
    team="$(_read_secret BOSS_DEVELOPER_TEAM_ID)"
    ca_cert="$(_read_secret CAPTURE_TLS_CA_CERT)"
    ca_key="$(_read_secret CAPTURE_TLS_CA_KEY)"
    engine_cert="$(_read_secret CAPTURE_TLS_ENGINE_CERT)"
    engine_key="$(_read_secret CAPTURE_TLS_ENGINE_KEY)"
    [[ -n "$deploy_key" && -n "$known_hosts" && -n "$team" ]] || {
      echo 'Missing NativeLink deployment key, pinned host keys or Apple team ID' >&2
      exit 1
    }
    [[ -n "$ca_cert" && -n "$ca_key" && -n "$engine_cert" && -n "$engine_key" ]] || {
      echo 'Missing capture TLS CA or engine client material' >&2
      exit 1
    }
    printf '%s\n' "$deploy_key" >"${credentials}/identity"
    printf '%s\n' "$known_hosts" >"${credentials}/known_hosts"
    printf '%s\n' "$ca_cert" >"${credentials}/ca.pem"
    printf '%s\n' "$ca_key" >"${credentials}/ca-key.pem"
    printf '%s\n' "$engine_cert" >"${credentials}/engine-client.pem"
    printf '%s\n' "$engine_key" >"${credentials}/engine-client-key.pem"
    chmod 0600 "${credentials}/identity" "${credentials}/ca-key.pem" "${credentials}/engine-client-key.pem"
    unset deploy_key known_hosts ca_cert ca_key engine_cert engine_key \
      NATIVELINK_DEPLOY_SSH_KEY NATIVELINK_DEPLOY_KNOWN_HOSTS \
      CAPTURE_TLS_CA_CERT CAPTURE_TLS_CA_KEY CAPTURE_TLS_ENGINE_CERT CAPTURE_TLS_ENGINE_KEY

    echo "--- :rocket: [capture-release] rolling out to darwin-arm64 hosts"
    python3 -B "${repo}/tools/capture-service/deploy/controller.py" deploy \
      --artifacts "$artifacts" \
      --identity "${credentials}/identity" \
      --known-hosts "${credentials}/known_hosts" \
      --team "$team" \
      --tls-dir "$credentials" \
      --diagnose-bin "$diagnose"
    ;;
  *)
    echo 'usage: capture-release.sh select|prepare|build|publish|deploy' >&2
    exit 1
    ;;
esac
