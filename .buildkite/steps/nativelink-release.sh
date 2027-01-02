#!/usr/bin/env bash
# Release and pre-merge verification share the same build and test recipe.
set -euo pipefail
set +x
[[ "${BUILDKITE:-}" == true ]] || { echo 'NativeLink jobs require Buildkite' >&2; exit 1; }
if [[ "${1:-}" == verify-result ]]; then
  # Run the required reporter even after a failed dependency: otherwise
  # Buildkite leaves its GitHub status pending instead of reporting failure.
  for step in nativelink-verify-linux nativelink-verify-darwin; do
    outcome="$(buildkite-agent step get outcome --step "$step")"
    [[ "$outcome" == passed ]] || {
      echo "NativeLink verification failed: ${step} outcome=${outcome}" >&2
      exit 1
    }
  done
  exit 0
fi
if [[ "${1:-}" != verify ]]; then
  [[ "${BUILDKITE_BRANCH:-}" == main && "${BUILDKITE_PULL_REQUEST:-false}" == false ]] || {
    echo 'NativeLink releases require a main-branch Buildkite build' >&2
    exit 1
  }
fi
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
      mode="$(printf '%s\n' "$changed" | python3 "$release/selection.py" "$repo")"
    fi
    [[ "$mode" != none ]] || exit 0
    export NATIVELINK_RELEASE_VERSION="$version"
    if [[ "$mode" == config ]]; then
      # Config rollouts keep their own approval gate, so worker_policy.py does
      # not render this pipeline.
      buildkite-agent pipeline upload "${repo}/.buildkite/pipeline-nativelink-config-release.yml"
    else
      python3 "$release/worker_policy.py" pipeline "${repo}/.buildkite/pipeline-nativelink-release.yml" | buildkite-agent pipeline upload
    fi
    ;;
  build|verify)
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
    # Releases retain recipe-specific sources; verification has a bounded,
    # separately locked source path and keeps the same Bazel output base.
    recipe="$(python3 -c 'import hashlib,pathlib,sys; p=pathlib.Path(sys.argv[1]); h=hashlib.sha256(); [h.update(f.read_bytes()) for f in [p/"build-worker.sh", p/"hub.json5", p/"macos-worker-info.plist", p/"release/macos_metadata.py"]]; print(h.hexdigest())' "${release}/..")"
    source_dir="${HOME}/.cache/nativelink-release/${target}/${recipe}"
    if [[ "${1}" == verify ]]; then
      source_dir="${HOME}/.cache/nativelink-verify/${target}/source"
    fi
    source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
    echo "--- :bazel: [nativelink-release] ${1} NativeLink ${target}"
    binaries="${repo}/nativelink-build/${version}/${target}"
    mkdir -p "$(dirname "$source_dir")" "$binaries"
    if [[ "${1}" == verify ]]; then
      # Never load credentials or sign outputs from a PR, including on macOS.
      # Hold source.lock only around build-worker.sh so long-lived Bazel servers
      # for the agent checkout (started by ci-env.sh or release-probe) cannot
      # inherit the lock fd and outlive the job.
      python3 "${repo}/.buildkite/steps/nativelink_verify_source.py" \
        "$source_dir" "$recipe" bash -euo pipefail -c '
          role=worker
          [[ "$3" != linux-x86_64 ]] || role=both
          bash "${1}/../build-worker.sh" --verify-only --role "$role" --src "$2"
        ' _ "$release" "$source_dir" "$target"
    elif [[ "$target" == darwin-arm64 ]]; then
      source "${repo}/.buildkite/steps/boss-signing-env.sh"
      load_signing_settings
      with_signing_env bash "${release}/../build-worker.sh" --src "$source_dir" --out "$binaries"
    else
      # One compile: this also writes ${binaries}/hub/nativelink for bundle.py.
      bash "${release}/../build-worker.sh" --role both --src "$source_dir" --out "$binaries"
    fi
    echo "--- :bazel: [nativelink-release] building release probe"
    bazel build --remote_download_outputs=toplevel //tools/remote-execution/nativelink/release-probe:release-probe
    echo "--- :test_tube: [nativelink-release] testing release probe"
    # Include failed/timed-out test.log in the job log, including flushed case
    # timings and the pre-deadline Python stacks from release_test.
    bazel test //tools/remote-execution/nativelink/release-probe:release-probe_test //tools/remote-execution:release_test --test_output=errors
    [[ "${1}" != verify ]] || exit 0
    echo "--- :package: [nativelink-release] packaging and uploading release assets"
    cp "${repo}/bazel-bin/tools/remote-execution/nativelink/release-probe/release-probe" "${binaries}/release-probe"
    cp "${source_dir}/LICENSE" "${binaries}/LICENSE"
    python3 "$release/bundle.py" pack --repo "$repo" --binaries "$binaries" \
      --output "$artifacts" --version "$version" --platform "$target"
    buildkite-agent artifact upload "nativelink-artifacts/${version}/${target}.tar.gz"
    buildkite-agent artifact upload "nativelink-artifacts/${version}/${target}.tar.gz.sha256"
    ;;
  deploy)
    exec python3 "$release/worker_policy.py" bash "${repo}/.buildkite/steps/nativelink-release.sh" deploy-inner "${2:-binary}"
    ;;
  deploy-inner)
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
    python3 "$release/controller.py" deploy --ci-policy --artifacts "$artifacts" --mode "$mode" \
      --identity "${credentials}/identity" --known-hosts "${credentials}/known_hosts" --team "$team"
    ;;
  record-release|deploy-hub)
    [[ "$(hostname -s)" == headcrash ]] || { echo 'Rollout controller must run on headcrash' >&2; exit 1; }
    buildkite-agent artifact download "nativelink-artifacts/${version}/linux-x86_64.tar.gz*" "$repo" --step nativelink-build-linux
    source "${repo}/.buildkite/steps/boss-signing-env.sh"
    credentials="$(mktemp -d)"
    trap 'rm -rf -- "$credentials"' EXIT
    umask 077
    deploy_key="$(_read_secret NATIVELINK_DEPLOY_SSH_KEY)"
    known_hosts="$(_read_secret NATIVELINK_DEPLOY_KNOWN_HOSTS)"
    [[ -n "$deploy_key" && -n "$known_hosts" ]] || {
      echo 'Missing NativeLink deployment key or pinned host keys' >&2
      exit 1
    }
    printf '%s\n' "$deploy_key" >"${credentials}/identity"
    printf '%s\n' "$known_hosts" >"${credentials}/known_hosts"
    unset deploy_key known_hosts NATIVELINK_DEPLOY_SSH_KEY NATIVELINK_DEPLOY_KNOWN_HOSTS
    python3 "$release/controller.py" "${1}" --artifacts "$artifacts" \
      --identity "${credentials}/identity" --known-hosts "${credentials}/known_hosts"
    ;;
  *) echo 'usage: nativelink-release.sh select|build <platform>|verify <platform>|verify-result|deploy [binary|config]|deploy-hub|record-release' >&2; exit 1 ;;
esac
