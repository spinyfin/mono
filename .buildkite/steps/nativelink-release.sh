#!/usr/bin/env bash
# NativeLink release jobs run only from trusted main builds.
set -euo pipefail
set +x
[[ "${BUILDKITE:-}" == true && "${BUILDKITE_BRANCH:-}" == main && "${BUILDKITE_PULL_REQUEST:-false}" == false ]] || {
  echo 'NativeLink releases require a main-branch Buildkite build' >&2
  exit 1
}
repo="${BUILDKITE_BUILD_CHECKOUT_PATH:?}"
release="${repo}/tools/remote-execution/nativelink/release"
# Manual Buildkite builds can carry BUILDKITE_COMMIT=HEAD. Name the actual
# checked-out commit, not that symbolic request.
commit="$(git -C "$repo" rev-parse HEAD)"
version="${BUILDKITE_BUILD_NUMBER:?}-${commit}"
[[ "$version" =~ ^[0-9]+-[a-f0-9]{40}$ ]] || { echo 'Invalid release version' >&2; exit 1; }
artifacts="${repo}/nativelink-artifacts/${version}"
export PYTHONDONTWRITEBYTECODE=1
case "${1:-}" in
  select)
    mode=binary
    if [[ "${NATIVELINK_RELEASE:-}" != 1 ]]; then
      changed="$(git -C "$repo" diff --name-only --no-renames HEAD^ HEAD)"
      mode="$(printf '%s\n' "$changed" | python3 "$release/selection.py")"
    fi
    [[ "$mode" != none ]] || exit 0
    export NATIVELINK_RELEASE_VERSION="$version"
    pipeline=pipeline-nativelink-release.yml
    [[ "$mode" != config ]] || pipeline=pipeline-nativelink-config-release.yml
    buildkite-agent pipeline upload "${repo}/.buildkite/${pipeline}"
    ;;
  build)
    target="${2:?platform required}"
    case "$(uname -s)-$(uname -m)" in
      Darwin-arm64) actual=darwin-arm64 ;;
      Linux-x86_64) actual=linux-x86_64 ;;
      *) echo 'Unsupported NativeLink build host' >&2; exit 1 ;;
    esac
    [[ "$actual" == "$target" ]] || { echo 'Wrong NativeLink build platform' >&2; exit 1; }
    # Probe build/test below go through ci-env.sh's bazel() wrapper: CI startup
    # flags (SSD --output_user_root and --max_idle_secs=300) and --config=ci-<os>
    # (SSD disk and repository caches). Leave CI_BAZEL_STEP_FLAGS unset: the
    # probe build/test below pass no -c; default fastbuild keeps the repobin
    # bootstrap and probe on one analysis cache. Do not set
    # CI_REMOTE_EXECUTION_ALLOWED: this step stays a local build. Execlogs are
    # uploaded via artifact_paths on the step.
    source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
    # The patched-source key gives each recipe its own persistent checkout;
    # ordinary Bazel action caches remain enabled across releases.
    recipe="$(python3 -c 'import hashlib,pathlib,sys; p=pathlib.Path(sys.argv[1]); h=hashlib.sha256(); [h.update(f.read_bytes()) for f in [p/"build-worker.sh", p/"macos-worker-info.plist", p/"release/macos_metadata.py", *sorted((p/"patches").glob("*.patch"))]]; print(h.hexdigest())' "${release}/..")"
    source_dir="${HOME}/.cache/nativelink-release/${target}/${recipe}"
    binaries="${repo}/nativelink-build/${version}/${target}"
    mkdir -p "$(dirname "$source_dir")" "$binaries"
    if [[ "$target" == darwin-arm64 ]]; then
      source "${repo}/.buildkite/steps/boss-signing-env.sh"
      load_signing_settings
      with_signing_env bash "${release}/../build-worker.sh" --src "$source_dir" --out "$binaries"
    else
      bash "${release}/../build-worker.sh" --src "$source_dir" --out "$binaries"
    fi
    bazel build --remote_download_outputs=toplevel //tools/remote-execution/nativelink/release-probe:release-probe
    bazel test //tools/remote-execution/nativelink/release-probe:release-probe_test //tools/remote-execution:release_test
    cp "${repo}/bazel-bin/tools/remote-execution/nativelink/release-probe/release-probe" "${binaries}/release-probe"
    cp "${source_dir}/LICENSE" "${binaries}/LICENSE"
    python3 "$release/bundle.py" pack --repo "$repo" --binaries "$binaries" \
      --output "$artifacts" --version "$version" --platform "$target"
    buildkite-agent artifact upload "nativelink-artifacts/${version}/${target}.tar.gz"
    buildkite-agent artifact upload "nativelink-artifacts/${version}/${target}.tar.gz.sha256"
    ;;
  deploy)
    [[ "$(hostname -s)" == headcrash ]] || { echo 'Rollout controller must run on headcrash' >&2; exit 1; }
    mode="${2:-binary}"
    [[ "$mode" == binary || "$mode" == config ]] || { echo 'Invalid rollout mode' >&2; exit 1; }
    # A release is selected by this build's immutable artifact path and step.
    for target in darwin-arm64 linux-x86_64; do
      if [[ "$mode" == config ]]; then
        python3 "$release/bundle.py" pack --repo "$repo" --mode config \
          --output "$artifacts" --version "$version" --platform "$target"
        continue
      fi
      step=nativelink-build-linux
      [[ "$target" != darwin-arm64 ]] || step=nativelink-build-darwin
      buildkite-agent artifact download "nativelink-artifacts/${version}/${target}.tar.gz*" "$repo" --step "$step"
    done
    source "${repo}/.buildkite/steps/boss-signing-env.sh"
    credentials="$(mktemp -d "${TMPDIR:-/tmp}/nativelink-credentials.XXXXXXXX")"
    trap 'rm -rf -- "$credentials"' EXIT
    umask 077
    deploy_key="$(_read_secret NATIVELINK_DEPLOY_SSH_KEY)"
    known_hosts="$(_read_secret NATIVELINK_DEPLOY_KNOWN_HOSTS)"
    team="$(_read_secret BOSS_DEVELOPER_TEAM_ID)"
    [[ -n "$deploy_key" && -n "$known_hosts" && -n "$team" ]] || {
      echo 'Missing NativeLink deployment key, pinned host keys or Apple team ID' >&2
      exit 1
    }
    printf '%s\n' "$deploy_key" >"${credentials}/identity"
    printf '%s\n' "$known_hosts" >"${credentials}/known_hosts"
    unset deploy_key known_hosts NATIVELINK_DEPLOY_SSH_KEY NATIVELINK_DEPLOY_KNOWN_HOSTS
    python3 "$release/controller.py" deploy --artifacts "$artifacts" --mode "$mode" \
      --identity "${credentials}/identity" --known-hosts "${credentials}/known_hosts" --team "$team"
    ;;
  *) echo 'usage: nativelink-release.sh select|build <platform>|deploy [binary|config]' >&2; exit 1 ;;
esac
