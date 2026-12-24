#!/bin/bash
# build-worker.sh -- build the NativeLink binary the workers and hub run.
#
# Both roles build from the pinned spinyfin/nativelink fork commit (see
# ../README.md, "Version and fork changes"). One tree serves the hub, Linux workers,
# and macOS workers; Darwin-only code is cfg-gated on Linux.
#
#   build-worker.sh [--role worker|hub|both] --src <dir> --out <dir> [--prepare-only]
#
#   --role          Which binary's test gate and fixture to run: a worker's
#                   (the default), the hub's, or both. The hub runs on Linux,
#                   so it is built on the hub's host. `both` is Linux only: one
#                   checkout compiles the binary once, runs the hub's and the
#                   worker's gates, and also copies the result to <out>/hub.
#   --src           Checkout to build in. Created if missing: the pinned fork
#                   commit is fetched and stamped. If it exists it must be that
#                   commit with only the build stamp applied; anything different
#                   is an error, never rebuilt over. Keep the directory between
#                   builds to keep bazel's outputs.
#   --out           Where to put the result: the `nativelink` binary and
#                   `nativelink.sha256`.
#   --prepare-only  Stop after the checkout is prepared and verified.
#   --verify-only   Run the release build and role tests, then stop before
#                   staging, signing or publishing any binary.
#
# Run it on a Mac with the Xcode the workers have, for the macOS workers, and
# on a Linux host with the distribution the workers have, for the Linux ones
# and for the hub: the Linux binary links the host's libc. It needs git and
# bazel (bazelisk picks the version the checkout pins) and builds for some tens
# of minutes the first time.
set -euo pipefail

# Pinned fork commit every binary runs, worker or hub. Change these together
# with the version the runbook names; ../tests/config_test.sh keeps it in step.
NATIVELINK_REPOSITORY="https://github.com/spinyfin/nativelink"
NATIVELINK_VERSION="1.8.6"
NATIVELINK_COMMIT="c19612069f4c532a987f18583beb10f0b849c9f9"
# Stable Developer ID identifier. Grants carry across later signed UUIDs by
# this identifier; do not change it per release.
MACOS_SIGNING_IDENTIFIER="com.brianduff.nativelink"

die() {
  echo "build-worker: error: $*" >&2
  exit 1
}

role="worker"
src=""
out=""
prepare_only=0
verify_only=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --role) role="${2:-}"; shift 2 ;;
    --src) src="${2:-}"; shift 2 ;;
    --out) out="${2:-}"; shift 2 ;;
    --prepare-only) prepare_only=1; shift ;;
    --verify-only) verify_only=1; shift ;;
    *) die "unknown argument: $1" ;;
  esac
done
[[ "$role" == "worker" || "$role" == "hub" || "$role" == "both" ]] ||
  die "--role must be worker, hub or both"
[[ -n "$src" ]] || die "--src is required"
[[ "$prepare_only" == 1 || "$verify_only" == 1 || -n "$out" ]] || die "--out is required"

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
platform="$(uname -s)"
# What `nativelink --version` reports for this build: upstream release plus the
# pinned spinyfin fork commit prefix, so a binary says what it runs and an
# upstream release or older patched build can be told apart.
reported_version="${NATIVELINK_VERSION}+spinyfin.${NATIVELINK_COMMIT:0:12}"

# The tests that gate each role/platform build. Neither platform can run all
# of upstream's suites:
#   - macOS: the store's test file does not pass upstream's own lint there, so
#     the store-level tests of stale-entry recovery run on Linux only. The
#     worker-level test, which stages a tree through both paths, runs on both.
#   - Linux worker: the worker's suite has process-control tests that a bazel
#     sandbox on these hosts does not let pass, so its tests are named one by
#     one and filtered.
#   - Linux hub: matches spinyfin/nativelink's Linux CI gate.
hub_linux_tests=(
  //nativelink-service:integration_tests/bytestream_server_test_test
  //nativelink-service:integration_tests/cas_server_test_test
  //nativelink-config:integration_tests/json5_test_test
  //nativelink-config:unit_test
  //nativelink-store:integration_tests/size_partitioning_store_test_test
  //nativelink-store:integration_tests/shard_store_test_test
  //nativelink-store:integration_tests/grpc_store_test_test
  //nativelink-store:integration_tests/grpc_wire_test_test
  //nativelink-store:integration_tests/zstd_store_test_test
  //nativelink-store:integration_tests/compression_store_test_test
  //nativelink-store:unit_test
  //nativelink-util:integration_tests/store_trait_test_test
  //nativelink-util:integration_tests/metrics_test_test
  //nativelink-util:integration_tests/workload_metrics_test_test
  //nativelink-util:integration_tests/workload_admission_test_test
  //nativelink-scheduler:integration_tests/workload_completion_test_test
  //nativelink-scheduler:integration_tests/execution_active_count_test_test
  //nativelink-scheduler:integration_tests/simple_scheduler_state_manager_test_test
  //nativelink-scheduler:integration_tests/worker_running_operations_report_test_test
  //nativelink-service:integration_tests/ac_server_test_test
  //nativelink-service:integration_tests/ac_server_workload_metrics_test_test
  //nativelink-util:integration_tests/cache_size_metrics_test_test
  //nativelink-util:integration_tests/evicting_map_test_test
  //nativelink-store:integration_tests/cache_metrics_store_test_test
  //nativelink-store:integration_tests/cache_metrics_remove_metrics_test_test
  //nativelink-store:integration_tests/cache_events_test_test
  //nativelink-store:integration_tests/filesystem_store_test_test
  //nativelink-store:integration_tests/completeness_checking_store_test_test
  //nativelink-service:integration_tests/hub_cpu_default_test_test
  //nativelink-service:integration_tests/hub_store_lookups_test_test
  //nativelink-scheduler:integration_tests/spot_spillover_test_test
  //nativelink-service:integration_tests/spot_spillover_execution_test_test
  //nativelink-store:integration_tests/filesystem_store_startup_test_test
  //:nativelink_test
  //:nativelink_signal_test
)
worker_darwin_tests=(
  //nativelink-util:integration
  //nativelink-worker:integration
)
worker_linux_tests=(
  //nativelink-store:integration_tests/filesystem_store_test_test
  //nativelink-worker:integration_tests/running_actions_manager_test_test
  --test_arg=download_to_directory
  --test_arg=variant
  --test_arg=forget_if_missing
)

# Each suite is one `bazel test` invocation. A --test_arg applies to every
# target in its invocation, so the Linux worker's filters must never share one
# with the hub's tests: they would silently run almost none of them.
case "${role}-${platform}" in
  hub-Linux) suites=(hub_linux_tests) ;;
  worker-Darwin) suites=(worker_darwin_tests) ;;
  worker-Linux) suites=(worker_linux_tests) ;;
  both-Linux) suites=(worker_linux_tests hub_linux_tests) ;;
  *)
    die "unsupported role/platform combination: ${role} on ${platform}; workers are built on macOS and Linux, the hub on Linux"
    ;;
esac

# Link a distinguishing section into the Developer ID variant only. Code
# signing does not change LC_UUID; without this, the signed worker shares the
# unsigned/ad-hoc UUID and macOS Local Network privacy stores the grant under
# the other identity (TN3179). The bytes are the identifier and team id, so
# the UUID is a pure function of those inputs.
#
# The stamp is a copy-and-append of src/bin/nativelink.rs, not a git checkout
# of the pinned commit, so any fork changes in that file survive restore. The
# pre-stamp copy lives under the checkout's .git so an interrupted (SIGKILL)
# stamped build can be unwound on the next run.
developer_id_rs() {
  echo "$src/src/bin/nativelink.rs"
}

developer_id_backup() {
  echo "$(git -C "$src" rev-parse --absolute-git-dir)/nativelink.rs.pre-stamp"
}

stamp_developer_id() {
  local team="${BOSS_DEVELOPER_TEAM_ID:-}"
  local rs backup
  rs="$(developer_id_rs)"
  backup="$(developer_id_backup)"
  [[ "$team" =~ ^[A-Z0-9]{10}$ ]] ||
    die "BOSS_DEVELOPER_TEAM_ID must be a 10-character Apple team id to stamp the signed Mach-O"
  [[ -f "$rs" ]] || die "missing $rs"
  grep -q NATIVELINK_DEVELOPER_ID "$rs" &&
    die "$rs already contains NATIVELINK_DEVELOPER_ID; refusing to stamp twice"
  # 24-byte identifier, newline, 10-byte team, newline. rustc fails if this drifts.
  [[ ${#MACOS_SIGNING_IDENTIFIER} -eq 24 && ${#team} -eq 10 ]] ||
    die "signed-identity stamp length is not 24+10; update the [u8; N] in stamp_developer_id"
  cp "$rs" "$backup"
  # Edition 2024 treats link_section as an unsafe attribute. #[used] keeps the
  # static in the Mach-O; an exported symbol is not required.
  cat >> "$rs" << EOF

#[used]
#[unsafe(link_section = "__DATA,__nlsign")]
static NATIVELINK_DEVELOPER_ID: [u8; 36] = *b"${MACOS_SIGNING_IDENTIFIER}\\n${team}\\n";
EOF
}

restore_developer_id() {
  local rs backup
  rs="$(developer_id_rs)"
  backup="$(developer_id_backup)"
  [[ -f "$backup" ]] || die "missing pre-stamp copy of src/bin/nativelink.rs; cannot restore"
  cp "$backup" "$rs"
  rm -f "$backup"
}

# A SIGKILL during the stamped Bazel rebuild leaves nativelink.rs stamped and
# the next run would fail the expected_diff check with a generic message.
restore_leftover_developer_id() {
  local rs backup
  rs="$(developer_id_rs)"
  [[ -f "$rs" ]] || return 0
  backup="$(developer_id_backup)"
  if grep -q NATIVELINK_DEVELOPER_ID "$rs"; then
    echo "--- [build-worker] leftover Developer ID stamp in $rs from an interrupted run; restoring the pre-stamp copy" >&2
    if [[ -f "$backup" ]]; then
      cp "$backup" "$rs"
      rm -f "$backup"
    else
      python3 - "$rs" <<'PY' || die "$rs contains a leftover NATIVELINK_DEVELOPER_ID stamp and no pre-stamp copy is available; use a fresh --src"
from pathlib import Path
import re
import sys

path = Path(sys.argv[1])
text = path.read_text()
pattern = (
    r"\n+(?:#\[(?:used|no_mangle|unsafe\([^\]]*\)|link_section[^\]]*)\]\n+)*"
    r"static NATIVELINK_DEVELOPER_ID[\s\S]*\Z"
)
new, n = re.subn(pattern, "\n", text, count=1)
if n != 1:
    sys.exit(1)
path.write_text(new)
PY
    fi
  elif [[ -f "$backup" ]]; then
    rm -f "$backup"
  fi
}

# Gives the binary its version. A Bazel build otherwise reports 0.0.0. Applied
# as a working-tree edit so the checkout verification below covers it, written
# here because the fork's BUILD.bazel omits version.
stamp_version() {
  if [[ "$role" != "worker" ]]; then
    # Compile the real deployment config into the HTTP/2 ByteStream regression.
    # Keep one source of truth for the store stack and compression capability.
    cp "$script_dir/hub.json5" "$1/nativelink-service/tests/data/mono-hub.json5"
    git -C "$1" add --intent-to-add nativelink-service/tests/data/mono-hub.json5
  fi
  printf '%s\n' \
    'diff --git a/BUILD.bazel b/BUILD.bazel' \
    '--- a/BUILD.bazel' \
    '+++ b/BUILD.bazel' \
    '@@ -44,6 +44,8 @@ rust_binary(' \
    '     srcs = [' \
    '         "src/bin/nativelink.rs",' \
    '     ],' \
    '+    # Stamped by build-worker.sh: upstream release and pinned fork commit.' \
    "+    version = \"${reported_version}\"," \
    '     deps = [' \
    '         ":nativelink_lib",' \
    '         "//nativelink-config",' | git -C "$1" apply
  if [[ "$platform" == "Darwin" ]]; then
    python3 -B "$script_dir/release/macos_metadata.py" embed-build "$1/BUILD.bazel" \
      --plist "$script_dir/macos-worker-info.plist"
  fi
}

# The checkout's difference from the pinned commit, as one diff. Comparing
# this with the expected build stamp proves a reused checkout is what it claims.
applied_diff() {
  git -C "$src" diff --no-color --no-ext-diff "$NATIVELINK_COMMIT" --
}

expected_diff() {
  local scratch
  scratch="$(mktemp -d "${TMPDIR:-/tmp}/nativelink-diff.XXXXXX")"
  git -C "$src" worktree add --quiet --detach "$scratch/tree" "$NATIVELINK_COMMIT"
  stamp_version "$scratch/tree"
  git -C "$scratch/tree" diff --no-color --no-ext-diff "$NATIVELINK_COMMIT" --
  git -C "$src" worktree remove --force "$scratch/tree"
  rm -rf "$scratch"
}

if [[ ! -e "$src" ]]; then
  echo "--- [build-worker] fetching NativeLink ${reported_version} (${NATIVELINK_COMMIT})"
  mkdir -p "$src"
  git -C "$src" init --quiet
  git -C "$src" fetch --quiet --depth 1 "$NATIVELINK_REPOSITORY" "$NATIVELINK_COMMIT"
  git -C "$src" checkout --quiet --detach FETCH_HEAD
  stamp_version "$src"
fi

[[ -d "$src/.git" || -f "$src/.git" ]] || die "$src is not a git checkout"
head="$(git -C "$src" rev-parse HEAD)"
[[ "$head" == "$NATIVELINK_COMMIT" ]] ||
  die "$src is at $head, not the pinned ${NATIVELINK_COMMIT}; use a fresh --src"
restore_leftover_developer_id
[[ -z "$(git -C "$src" status --porcelain --untracked-files=all | grep -v -E '^ [MA] ' || true)" ]] ||
  die "$src has untracked, staged or deleted files; use a fresh --src"
# Materialize both sides so a failed producer fails the recipe as well. Process
# substitution hides that exit status and needs /dev/fd access in sandboxes.
verify_dir="$(mktemp -d "${TMPDIR:-/tmp}/nativelink-verify.XXXXXX")"
trap 'rm -rf "$verify_dir"' EXIT
expected_diff > "$verify_dir/expected"
applied_diff > "$verify_dir/applied"
if ! diff "$verify_dir/expected" "$verify_dir/applied" > /dev/null; then
  die "$src does not differ from the pinned commit ${NATIVELINK_COMMIT} by exactly the ${role} ${platform} build stamp for ${reported_version}; use a fresh --src"
fi
rm -rf "$verify_dir"
trap - EXIT
echo "--- [build-worker] $src is ${reported_version} (${role} on ${platform})"

if [[ "$prepare_only" == 1 ]]; then
  exit 0
fi

# In CI, nativelink-release.sh exports CI_BAZEL_STARTUP_FLAGS. Apply those
# startup options (SSD output root and 5-minute idle timeout) so this checkout
# does not start a second Bazel server under ~/.cache/bazel. Relative --bazelrc
# paths are resolved against the mono checkout this script lives in: this
# NativeLink tree has no .ci.<os>.startup.bazelrc. Do not pass --config=ci-*;
# this stays a plain local build. Outside CI (variable unset) the invocation
# is unchanged.
nativelink_startup=()
if [[ -n "${CI_BAZEL_STARTUP_FLAGS:-}" ]]; then
  _nl_mono_root="$(cd "$script_dir/../../.." && pwd)"
  # shellcheck source=../../../.buildkite/steps/bazel-startup-flags.sh
  source "${_nl_mono_root}/.buildkite/steps/bazel-startup-flags.sh"
  _nl_argv="$(ci_bazel_startup_argv "$_nl_mono_root")"
  while IFS= read -r _nl_flag; do
    [[ -n "$_nl_flag" ]] && nativelink_startup+=("$_nl_flag")
  done <<< "$_nl_argv"
  unset _nl_mono_root _nl_flag _nl_argv
fi
nativelink_bazel() {
  # CI_REAL_BAZEL bypasses ci-env.sh's execlog PATH shim so this upstream build
  # writes no mono execution log; fall back to bazel on PATH outside CI.
  local bazel_bin="${CI_REAL_BAZEL:-}"
  if [[ -z "$bazel_bin" ]]; then
    bazel_bin="$(command -v bazel)"
  fi
  if [[ "$verify_only" == 1 && -n "${NATIVELINK_VERIFY_LOCKED:-}" ]]; then
    # Keep the source lock in the supervisor and build script, but never in
    # Bazel clients or their idle servers. subprocess closes inherited fds.
    python3 -c 'import subprocess, sys; sys.exit(subprocess.call(sys.argv[1:], close_fds=True))' \
      "$bazel_bin" ${nativelink_startup[@]+"${nativelink_startup[@]}"} "$@"
  else
    "$bazel_bin" ${nativelink_startup[@]+"${nativelink_startup[@]}"} "$@"
  fi
}

echo "--- [build-worker] building and running the tests for ${role} on ${platform}"
(
  cd "$src"
  # Signing credentials are used only after Bazel has produced the binary.
  unset BOSS_DEVELOPER_ID_P12_BASE64 BOSS_DEVELOPER_ID_P12_PASSWORD
  unset BOSS_CODESIGN_KEYCHAIN_PASSWORD APP_STORE_CONNECT_PRIVATE_KEY
  # The invocations share one output base and build configuration, so
  # //:nativelink compiles in the first and is up to date afterwards.
  for suite in "${suites[@]}"; do
    # macOS's bash has no namerefs.
    eval "suite_args=(\"\${${suite}[@]}\")"
    nativelink_bazel test -c opt --remote_download_outputs=toplevel "${suite_args[@]}" //:nativelink
  done
)
[[ "$verify_only" != 1 ]] || exit 0

mkdir -p "$out"
stage="$(mktemp -d "$out/.build.XXXXXX")"
stamped_developer_id=0
stamped_output_present=0
cleanup() {
  if [[ "$stamped_output_present" == 1 ]]; then
    rm -f "$src/bazel-bin/nativelink"
    stamped_output_present=0
  fi
  if [[ "$stamped_developer_id" == 1 ]]; then
    restore_developer_id
    stamped_developer_id=0
  fi
  rm -rf -- "$stage"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
install -m 755 "$src/bazel-bin/nativelink" "$stage/nativelink"
reported="$("$stage/nativelink" --version)"
[[ "$reported" == "nativelink ${reported_version}" ]] ||
  die "the binary reports '${reported}', expected 'nativelink ${reported_version}'"
if [[ "$platform" == "Darwin" ]]; then
  # A release built with Nix once linked a library by its /nix/store path and
  # did not start on a Mac without Nix. A source build links the system copy;
  # check rather than assume.
  if otool -L "$stage/nativelink" | grep -q '/nix/store'; then
    die "the binary links a /nix/store library and will not start on a worker"
  fi
  # Keep the unsigned Mach-O so its LC_UUID can be compared with the signed
  # variant. Signing does not change LC_UUID, so a re-sign of this file would
  # share the ad-hoc worker's identity.
  install -m 755 "$stage/nativelink" "$stage/nativelink.unsigned"
  echo "--- [build-worker] rebuilding the Developer ID variant with a distinct LC_UUID"
  stamp_developer_id
  stamped_developer_id=1
  stamped_output_present=1
  (
    cd "$src"
    unset BOSS_DEVELOPER_ID_P12_BASE64 BOSS_DEVELOPER_ID_P12_PASSWORD
    unset BOSS_CODESIGN_KEYCHAIN_PASSWORD APP_STORE_CONNECT_PRIVATE_KEY
    nativelink_bazel build -c opt --remote_download_outputs=toplevel //:nativelink
  )
  restore_developer_id
  stamped_developer_id=0
  install -m 755 "$src/bazel-bin/nativelink" "$stage/nativelink"
  # Remove the unsigned stamped output from bazel-bin so it cannot collide with
  # the signed release's LC_UUID if this Mac is also a worker.
  rm -f "$src/bazel-bin/nativelink"
  stamped_output_present=0
  reported="$("$stage/nativelink" --version)"
  [[ "$reported" == "nativelink ${reported_version}" ]] ||
    die "the signed variant reports '${reported}', expected 'nativelink ${reported_version}'"
  if otool -L "$stage/nativelink" | grep -q '/nix/store'; then
    die "the signed variant links a /nix/store library and will not start on a worker"
  fi
  # Reuse Boss's Developer ID identity/keychain handling, with a stable tool
  # identifier. No unsigned output is published when signing fails.
  bash "$script_dir/../../boss/installer/sign-boss-app.sh" \
    sign-tool "$stage/nativelink" "$MACOS_SIGNING_IDENTIFIER"
  python3 "$script_dir/release/macho_uuid.py" check \
    --signed "$stage/nativelink" --unsigned "$stage/nativelink.unsigned"
  python3 -B "$script_dir/release/macos_metadata.py" verify "$stage/nativelink"
  (cd "$stage" && shasum -a 256 nativelink > nativelink.sha256)
else
  (cd "$stage" && sha256sum nativelink > nativelink.sha256)
fi
mv -f "$stage/nativelink" "$out/nativelink"
mv -f "$stage/nativelink.sha256" "$out/nativelink.sha256"
echo "--- [build-worker] built $out/nativelink"
echo "${reported}, sha256 $(cut -d' ' -f1 "$out/nativelink.sha256")"
if [[ "$role" == "both" ]]; then
  mkdir -p "$out/hub"
  cp -p "$out/nativelink" "$out/hub/nativelink"
  cp -p "$out/nativelink.sha256" "$out/hub/nativelink.sha256"
  digest="$(cut -d' ' -f1 "$out/nativelink.sha256")"
  [[ "$(sha256sum "$out/hub/nativelink" | cut -d' ' -f1)" == "$digest" ]] ||
    die "the hub copy differs from the worker binary"
  echo "--- [build-worker] $out/hub/nativelink is identical to $out/nativelink, sha256 $digest"
  echo "The hub and every ${platform} worker must run this exact file: compare the digest after copying it."
elif [[ "$role" == "hub" ]]; then
  echo "The hub must run this exact file: compare the digest after copying it."
else
  echo "Every ${platform} worker must run this exact file: compare the digest after copying it."
fi
