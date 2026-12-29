#!/bin/bash
#
# Tests for .buildkite/steps/bazel-step-flags.sh, the library ci-env.sh uses
# to pick analysis-affecting flags that tool-install shares with the step's
# main bazel command. Calls ci_export_bazel_step_flags and bazel_verify_only
# to check that wiring. Also greps the step scripts that source ci-env.sh so a
# verify-only step cannot forget CI_BAZEL_VERIFY_ONLY=1 and a checkleft or
# release step cannot forget --compilation_mode=opt.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
flags_sh="${workspace}/.buildkite/steps/bazel-step-flags.sh"
# shellcheck source=../bazel-step-flags.sh
source "$flags_sh"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# Run the resolver in a subshell so cases cannot leak VERIFY_ONLY / CHECKLEFT /
# STEP_FLAGS into each other. Each optional argument is a VAR=value assignment.
resolve_with() {
  (
    unset CI_BAZEL_VERIFY_ONLY CI_BAZEL_CHECKLEFT CI_BAZEL_STEP_FLAGS CI_BAZEL_REAL_BUILD_IDENTITY OS_TYPE
    local assign
    for assign in "$@"; do
      export "${assign?}"
    done
    # shellcheck source=../bazel-step-flags.sh
    source "$flags_sh"
    ci_resolve_bazel_step_flags
  )
}

expect_resolve() {
  local expected="$1" what="$2"
  shift 2
  local actual
  if ! actual="$(resolve_with "$@")"; then
    fail "${what}: expected success with output '${expected}', command failed"
    return
  fi
  if [[ "$actual" != "$expected" ]]; then
    fail "${what}: expected '${expected}', got '${actual}'"
  fi
}

expect_resolve "--compilation_mode=fastbuild" "default (unspecified)"
expect_resolve "--config=ci-strip --compilation_mode=fastbuild --@rules_rust//rust/settings:pipelined_compilation=true --//tools/boss/installer:placeholder_build_identity=true" \
  "CI_BAZEL_VERIFY_ONLY=1 on Darwin matches bazel_verify_only" \
  "CI_BAZEL_VERIFY_ONLY=1" "OS_TYPE=darwin"
expect_resolve "--config=ci-strip --compilation_mode=fastbuild --//tools/boss/installer:placeholder_build_identity=true" \
  "CI_BAZEL_VERIFY_ONLY=1 on Linux omits pipelined compilation" \
  "CI_BAZEL_VERIFY_ONLY=1" "OS_TYPE=linux"
# The off switch drops only the placeholder build identity and nothing else.
expect_resolve "--config=ci-strip --compilation_mode=fastbuild --@rules_rust//rust/settings:pipelined_compilation=true" \
  "CI_BAZEL_REAL_BUILD_IDENTITY=1 restores the real build identity on Darwin" \
  "CI_BAZEL_VERIFY_ONLY=1" "CI_BAZEL_REAL_BUILD_IDENTITY=1" "OS_TYPE=darwin"
expect_resolve "--config=ci-strip --compilation_mode=fastbuild" \
  "CI_BAZEL_REAL_BUILD_IDENTITY=1 on Linux still omits pipelined compilation" \
  "CI_BAZEL_VERIFY_ONLY=1" "CI_BAZEL_REAL_BUILD_IDENTITY=1" "OS_TYPE=linux"
# Only verify-only steps get the placeholder: checkleft and release steps build
# binaries that may ship, and an explicit step flag set is used as given.
expect_resolve "--compilation_mode=fastbuild --@rules_rust//rust/settings:pipelined_compilation=true" \
  "CI_BAZEL_CHECKLEFT=1 on Darwin selects shared fastbuild + pipelined configuration" \
  "CI_BAZEL_CHECKLEFT=1" "OS_TYPE=darwin"
expect_resolve "--compilation_mode=fastbuild" \
  "CI_BAZEL_CHECKLEFT=1 on Linux selects fastbuild without pipelined compilation" \
  "CI_BAZEL_CHECKLEFT=1" "OS_TYPE=linux"
expect_resolve "--compilation_mode=opt" \
  "explicit CI_BAZEL_STEP_FLAGS wins" \
  "CI_BAZEL_STEP_FLAGS=--compilation_mode=opt"
expect_resolve "--compilation_mode=opt" \
  "explicit CI_BAZEL_STEP_FLAGS wins over VERIFY_ONLY" \
  "CI_BAZEL_VERIFY_ONLY=1" "CI_BAZEL_STEP_FLAGS=--compilation_mode=opt"
expect_resolve "--compilation_mode=opt" \
  "explicit CI_BAZEL_STEP_FLAGS wins over CHECKLEFT" \
  "CI_BAZEL_CHECKLEFT=1" "CI_BAZEL_STEP_FLAGS=--compilation_mode=opt"

# --- ci-env.sh wiring ---------------------------------------------------------
# Execute the real configure and flag blocks in a fresh bash. Stub only the
# disk measurement helper so its arguments and cap propagation are observable.
# Also call the real bazel_verify_only body to check its opt-in guard.

steps="${workspace}/.buildkite/steps"
env_sh="${steps}/ci-env.sh"

flag_fixture="$(mktemp -d "${TEST_TMPDIR:?}/flag-block.XXXXXX")"
cp "$flags_sh" "${flag_fixture}/bazel-step-flags.sh"
{
  printf '%s\n' 'set -euo pipefail'
  printf '%s\n' \
    'ci_disk_cache_gc_configure() {' \
    '  printf "configure=%s\n" "$*"' \
    '  CI_DISK_CACHE_GC_MAX_SIZE=137G' \
    '}'
  sed -n '/^CI_BAZELRC=/,/^fi$/p' "$env_sh"
  sed -n '/^export CI_BAZEL_FLAGS="--config=ci-${OS_TYPE}/,/^ci_export_bazel_step_flags$/p' "$env_sh"
  printf '%s\n' \
    'printf "ci=%s\n" "$CI_BAZEL_FLAGS"' \
    'printf "repobin=%s\n" "$REPOBIN_BAZEL_FLAGS"' \
    'printf "build=%s\n" "$REPOBIN_BAZEL_BUILD_FLAGS"' \
    'printf "step=%s\n" "$CI_BAZEL_STEP_FLAGS"'
} > "${flag_fixture}/ci-env.sh"

base_flags="--config=ci-linux --experimental_disk_cache_gc_max_size=137G"
verify_step_flags_linux="--config=ci-strip --compilation_mode=fastbuild --//tools/boss/installer:placeholder_build_identity=true"
verify_step_flags_darwin="--config=ci-strip --compilation_mode=fastbuild --@rules_rust//rust/settings:pipelined_compilation=true --//tools/boss/installer:placeholder_build_identity=true"
default_step_flags="--compilation_mode=fastbuild"

# env -i prevents inherited functions or flags from masking missing wiring.
# The child shell enforces errexit independently of expect_exports' conditional.
export_with() {
  env -i PATH="$PATH" OS_TYPE=linux \
    "$@" bash "${flag_fixture}/ci-env.sh"
}

# Both platforms must reach configure with the real rc path and retain its cap.
for os in linux darwin; do
  if output="$(export_with "OS_TYPE=$os")"; then
    configure_args="$(printf '%s\n' "$output" | sed -n 's/^configure=//p')"
    if [[ "$configure_args" != "$os .ci.bazelrc" ]]; then
      fail "$os configure arguments: expected '$os .ci.bazelrc', got '$configure_args'"
    fi
    actual_flags="$(printf '%s\n' "$output" | sed -n 's/^ci=//p')"
    expected_flags="--config=ci-${os} --experimental_disk_cache_gc_max_size=137G ${default_step_flags}"
    if [[ "$actual_flags" != "$expected_flags" ]]; then
      fail "$os configured cap: expected '$expected_flags', got '$actual_flags'"
    fi
  else
    fail "$os configure and flag blocks failed"
  fi
done

expect_exports() {
  local what="$1" expected_ci="$2" expected_repobin="$3" expected_build="$4" expected_step="$5"
  shift 5
  local output actual_ci actual_repobin actual_build actual_step
  if ! output="$(export_with "$@")"; then
    fail "${what}: ci-env.sh flag block failed"
    return
  fi
  actual_ci="$(printf '%s\n' "$output" | sed -n 's/^ci=//p')"
  actual_repobin="$(printf '%s\n' "$output" | sed -n 's/^repobin=//p')"
  actual_build="$(printf '%s\n' "$output" | sed -n 's/^build=//p')"
  actual_step="$(printf '%s\n' "$output" | sed -n 's/^step=//p')"
  if [[ "$actual_ci" != "$expected_ci" ]]; then
    fail "${what}: CI_BAZEL_FLAGS expected '${expected_ci}', got '${actual_ci}'"
  fi
  if [[ "$actual_repobin" != "$expected_repobin" ]]; then
    fail "${what}: REPOBIN_BAZEL_FLAGS expected '${expected_repobin}', got '${actual_repobin}'"
  fi
  if [[ "$actual_build" != "$expected_build" ]]; then
    fail "${what}: REPOBIN_BAZEL_BUILD_FLAGS expected '${expected_build}', got '${actual_build}'"
  fi
  if [[ "$actual_step" != "$expected_step" ]]; then
    fail "${what}: CI_BAZEL_STEP_FLAGS expected '${expected_step}', got '${actual_step}'"
  fi
}

# VERIFY_ONLY appends ci-strip to the build flags; query-safe REPOBIN_BAZEL_FLAGS
# keeps the pre-append set so `bazel query` does not see a build-only config.
# export_with defaults OS_TYPE=linux, so Linux omits pipelined compilation.
expect_exports "VERIFY_ONLY exports (Linux)" \
  "${base_flags} ${verify_step_flags_linux}" \
  "$base_flags" \
  "$verify_step_flags_linux" \
  "$verify_step_flags_linux" \
  "CI_BAZEL_VERIFY_ONLY=1"
expect_exports "VERIFY_ONLY exports (Darwin)" \
  "--config=ci-darwin --experimental_disk_cache_gc_max_size=137G ${verify_step_flags_darwin}" \
  "--config=ci-darwin --experimental_disk_cache_gc_max_size=137G" \
  "$verify_step_flags_darwin" \
  "$verify_step_flags_darwin" \
  "OS_TYPE=darwin" "CI_BAZEL_VERIFY_ONLY=1"

# Default (no opt-in) must not inject ci-strip: release steps share CI_BAZEL_FLAGS.
expect_exports "default exports" \
  "${base_flags} ${default_step_flags}" \
  "$base_flags" \
  "$default_step_flags" \
  "$default_step_flags"

# bazel_verify_only must refuse to run unless the step opted in before source.
eval "$(sed -n '/^bazel_verify_only()/,/^}/p' "$env_sh")"
verify_only_stderr="$(mktemp "${TEST_TMPDIR:?}/verify-only-stderr.XXXXXX")"
bazel_called=0
bazel() {
  bazel_called=1
}
unset CI_BAZEL_VERIFY_ONLY
if bazel_verify_only test //... > /dev/null 2> "$verify_only_stderr"; then
  fail "bazel_verify_only must return non-zero when CI_BAZEL_VERIFY_ONLY is unset"
fi
if (( bazel_called != 0 )); then
  fail "bazel_verify_only invoked bazel without the opt-in"
fi
if ! grep -q 'CI_BAZEL_VERIFY_ONLY=1' "$verify_only_stderr"; then
  fail "bazel_verify_only without opt-in: stderr must name the missing opt-in, got $(cat "$verify_only_stderr")"
fi
unset -f bazel

assert_before_source() {
  local script="$1" pattern="$2" what="$3"
  local file="${steps}/${script}"
  local assign_line source_line
  assign_line="$(awk -v pat="$pattern" '$0 ~ pat { print NR; exit }' "$file")"
  source_line="$(awk '/source .*ci-env\.sh/ { print NR; exit }' "$file")"
  if [[ -z "$assign_line" || -z "$source_line" ]]; then
    fail "${what}: missing '${pattern}' or ci-env.sh source in ${script}"
    return
  fi
  if (( assign_line >= source_line )); then
    fail "${what}: ${script} sets flags at line ${assign_line} after sourcing ci-env.sh at line ${source_line}"
  fi
}

assert_absent() {
  local script="$1" pattern="$2" what="$3"
  local rc=0
  grep -qE -e "$pattern" -- "${steps}/${script}" || rc=$?
  if (( rc == 0 )); then
    fail "${what}: ${script} must not contain '${pattern}'"
  elif (( rc >= 2 )); then
    fail "${what}: grep error (exit ${rc}) checking ${script} for '${pattern}'"
  fi
}

for script in bazel-build-test.sh mac-app-build.sh integrity-bazel.sh verify-boss-tag-cache.sh; do
  assert_before_source "$script" '^CI_BAZEL_VERIFY_ONLY=1' \
    "verify-only step ${script} must set CI_BAZEL_VERIFY_ONLY=1 before sourcing"
  assert_absent "$script" '^CI_BAZEL_STEP_FLAGS=' \
    "verify-only step ${script} should rely on VERIFY_ONLY, not an explicit STEP_FLAGS override"
done

for script in checks.sh integrity-checkleft.sh; do
  assert_before_source "$script" '^CI_BAZEL_CHECKLEFT=1' \
    "checkleft step ${script} must set CI_BAZEL_CHECKLEFT=1 before sourcing"
  assert_absent "$script" '^CI_BAZEL_STEP_FLAGS=' \
    "checkleft step ${script} must use CI_BAZEL_CHECKLEFT=1, not an explicit STEP_FLAGS override"
  assert_absent "$script" '^CI_BAZEL_VERIFY_ONLY=1' \
    "checkleft step ${script} must not select ci-strip"
  assert_absent "$script" 'CI_BAZEL_FLAGS=' \
    "checkleft step ${script} must not mutate CI_BAZEL_FLAGS after ci-env.sh (would switch configuration between bootstrap, provisioning, and lint)"
  assert_absent "$script" 'REPOBIN_BAZEL_BUILD_FLAGS=' \
    "checkleft step ${script} must not mutate REPOBIN_BAZEL_BUILD_FLAGS after ci-env.sh (would switch configuration between bootstrap, provisioning, and lint)"
  assert_absent "$script" 'CHECKLEFT_TIMING_BASE_REF' \
    "checkleft step ${script} must not accept a measurement-only --base-ref override in the PR/integrity gate"
  assert_absent "$script" '--base-ref' \
    "checkleft step ${script} must not pass --base-ref; change detection stays automatic"
done

# Check the resolved mode; the ci-env.sh wiring assertions above verify which
# consumers receive these flags.
checkleft_darwin="$(resolve_with "CI_BAZEL_CHECKLEFT=1" "OS_TYPE=darwin")"
if [[ "$checkleft_darwin" != *"--compilation_mode=fastbuild"* || "$checkleft_darwin" != *"--@rules_rust//rust/settings:pipelined_compilation=true"* ]]; then
  fail "checkleft Darwin flags must include fastbuild and pipelined_compilation=true; got '${checkleft_darwin}'"
fi
checkleft_linux="$(resolve_with "CI_BAZEL_CHECKLEFT=1" "OS_TYPE=linux")"
if [[ "$checkleft_linux" != *"--compilation_mode=fastbuild"* || "$checkleft_linux" == *"--@rules_rust//rust/settings:pipelined_compilation="* ]]; then
  fail "checkleft Linux flags must include fastbuild and omit pipelined_compilation; got '${checkleft_linux}'"
fi

# REPOBIN.toml must dispatch checkleft through the opt-transitioned wrapper so
# Wasmtime stays optimized while checkleft CI steps stay on one fastbuild config.
repobin_toml="${workspace}/REPOBIN.toml"
for tool in checkleft checks; do
  actual_target="$(awk -v hdr="[tools.${tool}]" '
    $0 == hdr { in_sec = 1; next }
    /^\[/ { in_sec = 0 }
    in_sec && /^target[[:space:]]*=/ {
      sub(/^target[[:space:]]*=[[:space:]]*"/, "")
      sub(/".*$/, "")
      print
      exit
    }
  ' "$repobin_toml")"
  if [[ "$actual_target" != "//tools/checkleft:checkleft_opt" ]]; then
    fail "REPOBIN.toml [tools.${tool}] must target //tools/checkleft:checkleft_opt, got '${actual_target}'"
  fi
done

for script in boss-release.sh checkleft-release.sh release-release.sh \
  changelog-release.sh spoke-release.sh repobin-release.sh; do
  assert_before_source "$script" '^CI_BAZEL_STEP_FLAGS="--compilation_mode=opt"' \
    "release step ${script} must set opt before sourcing"
  assert_absent "$script" '^CI_BAZEL_VERIFY_ONLY=1' \
    "release step ${script} must not select ci-strip"
done

# The Boss.app compile must not override ci-remote's --noremote_local_fallback.
# A remote failure after `prepare` has pushed the tag fails the step; retry
# once the executor is healthy.
BOSS_SHAKE_APP_ID=app
BOSS_SHAKE_INSTALLATION_ID=inst
BOSS_SHAKE_PRIVATE_KEY_PEM=key
ci_boss_release_build_flags
for flag in "${BUILD_FLAGS[@]}"; do
  if [[ "$flag" == "--remote_local_fallback" ]]; then
    fail "ci_boss_release_build_flags must not pass --remote_local_fallback"
  fi
done
has_toplevel=0
for flag in "${BUILD_FLAGS[@]}"; do
  if [[ "$flag" == "--remote_download_outputs=toplevel" ]]; then
    has_toplevel=1
  fi
done
if ((has_toplevel != 1)); then
  fail "ci_boss_release_build_flags must still download toplevel outputs for signing"
fi

# No CI step script may pass --remote_local_fallback (the human-only
# developer flag). --noremote_local_fallback is a different flag.
for script in "$steps"/*.sh; do
  [[ -f "$script" ]] || continue
  if grep -vE '^[[:space:]]*#' "$script" | grep -Fq -- '--remote_local_fallback'; then
    fail "${script##*/} passes --remote_local_fallback"
  fi
done

# Worker test verification must not build unrelated wildcard targets (such as
# Boss.app and the unsigned installer). The separate build entries still cover
# those artifacts. Parse shell words so a flag after `--` cannot satisfy this.
python3 -c '
import json
import shlex
import sys

with open(sys.argv[1]) as source:
    contracts = json.load(source)
for job, runs in contracts.items():
    for run in runs:
        words = shlex.split(run["command"])
        if words[:2] != ["bazel", "test"]:
            continue
        options = words[2:words.index("--")] if "--" in words else words[2:]
        if "--build_tests_only" not in options:
            raise SystemExit(f"{job}: test verification must use --build_tests_only")
' "${workspace}/BOSS_CI_VERIFICATION.json" || fail "worker test verification builds unrelated targets"

if ((failures > 0)); then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "ok"
