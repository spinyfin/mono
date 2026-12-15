#!/bin/bash
#
# Tests for .buildkite/steps/bazel-startup-flags.sh, the one place CI's bazel
# startup options come from: the idle time on every OS, the per-OS startup rc
# file when the checkout has one, and that ci-env.sh takes its startup options
# from here rather than building its own list. Also that the disk-cache GC
# idle delay in .ci.bazelrc stays strictly below that idle time, so GC can
# finish before the server exits. The NativeLink release step's bazel
# invocations — in the mono checkout via ci-env.sh, and in the upstream
# NativeLink checkout via ci_bazel_startup_argv — must carry the CI output
# root and idle timeout.

set -uo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
# shellcheck source=../bazel-startup-flags.sh
source "${workspace}/.buildkite/steps/bazel-startup-flags.sh"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

assert_eq() {
  local expected="$1" actual="$2" msg="$3"
  if [[ "$expected" != "$actual" ]]; then
    fail "${msg}: expected '${expected}', got '${actual}'"
  fi
}

# bazel_duration_to_secs <duration>
# Converts a Bazel duration (integer seconds, or an integer with an s/m/h/d
# suffix) to seconds. Prints nothing and returns 1 on a value this parser
# does not accept.
bazel_duration_to_secs() {
  local raw="$1" n unit
  if [[ "$raw" =~ ^([0-9]+)([smhd])$ ]]; then
    n="${BASH_REMATCH[1]}"
    unit="${BASH_REMATCH[2]}"
  elif [[ "$raw" =~ ^([0-9]+)$ ]]; then
    n="${BASH_REMATCH[1]}"
    unit="s"
  else
    return 1
  fi
  case "$unit" in
    s) echo "$n" ;;
    m) echo $((n * 60)) ;;
    h) echo $((n * 3600)) ;;
    d) echo $((n * 86400)) ;;
    *) return 1 ;;
  esac
}

tmpdir="$(mktemp -d "${TEST_TMPDIR:-/tmp}/bazel-startup-flags.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT
cd "$tmpdir" || exit 1

assert_eq ".ci.darwin.startup.bazelrc" "$(ci_bazel_startup_rc darwin)" "startup rc name"

assert_eq "300" "$CI_BAZEL_MAX_IDLE_SECS" "idle timeout is 5 minutes"

# Disk-cache GC is an idle task scheduled after
# --experimental_disk_cache_gc_idle_delay. The server does not wait for
# idle tasks when --max_idle_secs expires, so the delay parsed from
# .ci.bazelrc must stay strictly below CI_BAZEL_MAX_IDLE_SECS.
rc="${workspace}/.ci.bazelrc"
if [[ ! -f "$rc" ]]; then
  fail ".ci.bazelrc is not in the test runfiles (add //:.ci.bazelrc to data)"
else
  delay_raw="$(sed -n 's/^build:ci --experimental_disk_cache_gc_idle_delay=//p' "$rc")"
  delay_n=$(printf '%s\n' "$delay_raw" | grep -c . || true)
  if [[ "$delay_n" != 1 ]]; then
    fail ".ci.bazelrc must set experimental_disk_cache_gc_idle_delay exactly once, found ${delay_n}"
  else
    delay_secs=""
    if ! delay_secs="$(bazel_duration_to_secs "$delay_raw")"; then
      fail "could not parse experimental_disk_cache_gc_idle_delay=${delay_raw}"
    elif ! [[ "$delay_secs" -lt "$CI_BAZEL_MAX_IDLE_SECS" ]]; then
      fail "disk-cache GC idle delay (${delay_raw} = ${delay_secs}s) must be strictly less than CI_BAZEL_MAX_IDLE_SECS=${CI_BAZEL_MAX_IDLE_SECS} so GC can finish before the server exits"
    fi
  fi
fi

# No startup rc file for the OS: the idle time alone.
assert_eq "--max_idle_secs=300" "$(ci_bazel_startup_flags linux)" "flags without a startup rc"

# With one: the rc file follows, by the relative path the server was started
# with, so the options match those of a server another step started.
: > .ci.linux.startup.bazelrc
assert_eq "--max_idle_secs=300 --bazelrc=.ci.linux.startup.bazelrc" "$(ci_bazel_startup_flags linux)" \
  "flags with a startup rc"
assert_eq "--max_idle_secs=300" "$(ci_bazel_startup_flags darwin)" "another OS's rc file is not used"

# ci-env.sh and mac-app-build-decide.sh both take their startup options from
# this file, and neither writes the idle time itself.
for script in ci-env.sh mac-app-build-decide.sh; do
  path="${workspace}/.buildkite/steps/${script}"
  grep -q 'ci_bazel_startup_flags "\$' "$path" || fail "${script} does not call ci_bazel_startup_flags"
  if grep -v '^[[:space:]]*#' "$path" | grep -q -- '--max_idle_secs='; then
    fail "${script} sets --max_idle_secs itself instead of using bazel-startup-flags.sh"
  fi
done

# --- NativeLink release step: both bazel sites carry output root and idle ---

release_sh="${workspace}/.buildkite/steps/nativelink-release.sh"
worker_sh="${workspace}/tools/remote-execution/nativelink/build-worker.sh"
linux_rc="${workspace}/.ci.linux.startup.bazelrc"
darwin_rc="${workspace}/.ci.darwin.startup.bazelrc"

[[ -f "$release_sh" ]] || fail "nativelink-release.sh is not in the test runfiles"
[[ -f "$worker_sh" ]] || fail "build-worker.sh is not in the test runfiles"
[[ -f "$linux_rc" ]] || fail ".ci.linux.startup.bazelrc is not in the test runfiles"
[[ -f "$darwin_rc" ]] || fail ".ci.darwin.startup.bazelrc is not in the test runfiles"

grep -q 'startup --output_user_root=/mnt/ssd/bazel/output_base' "$linux_rc" \
  || fail ".ci.linux.startup.bazelrc does not set the SSD output_user_root"
grep -q 'startup --output_user_root=/private/var/tmp/bazel_darwin_ci_output_base' "$darwin_rc" \
  || fail ".ci.darwin.startup.bazelrc does not set the Darwin CI output_user_root"

# The shared build/verify branch sources ci-env.sh before its bazel build/test, so those
# invocations go through the bazel() wrapper (idle timeout + startup rc +
# --config=ci-<os>). It must not write the idle time itself.
source_line="$(awk '/source .*ci-env\.sh/ { print NR; exit }' "$release_sh")"
build_case_line="$(awk '/^  build\|verify\)$/ { print NR; exit }' "$release_sh")"
bazel_build_line="$(awk '/bazel build --remote_download_outputs=toplevel/ { print NR; exit }' "$release_sh")"
bazel_test_line="$(awk '/bazel test \/\/tools\/remote-execution/ { print NR; exit }' "$release_sh")"
if [[ -z "$source_line" || -z "$build_case_line" || -z "$bazel_build_line" || -z "$bazel_test_line" ]]; then
  fail "nativelink-release.sh is missing ci-env.sh source, build branch, or bazel build/test"
elif (( source_line <= build_case_line || bazel_build_line <= source_line || bazel_test_line <= source_line )); then
  fail "nativelink-release.sh must source ci-env.sh in the build branch before bazel build/test (source=${source_line} build)=${build_case_line} build=${bazel_build_line} test=${bazel_test_line})"
fi
if grep -v '^[[:space:]]*#' "$release_sh" | grep -q -- '--max_idle_secs='; then
  fail "nativelink-release.sh sets --max_idle_secs itself instead of using ci-env.sh"
fi
if grep -qE '^[[:space:]]*(export[[:space:]]+)?CI_BAZEL_VERIFY_ONLY=1' "$release_sh"; then
  fail "nativelink-release.sh must not select ci-strip"
fi
if grep -qE '^[[:space:]]*(export[[:space:]]+)?CI_REMOTE_EXECUTION_ALLOWED=1' "$release_sh"; then
  fail "nativelink-release.sh must not opt into remote execution"
fi

# The NativeLink checkout build consumes CI_BAZEL_STARTUP_FLAGS via
# ci_bazel_startup_argv (absolute --bazelrc) and must not add --config=ci-*.
grep -q 'ci_bazel_startup_argv' "$worker_sh" \
  || fail "build-worker.sh does not call ci_bazel_startup_argv"
grep -q 'CI_BAZEL_STARTUP_FLAGS' "$worker_sh" \
  || fail "build-worker.sh does not read CI_BAZEL_STARTUP_FLAGS"
grep -q 'nativelink_bazel test' "$worker_sh" \
  || fail "build-worker.sh does not run bazel test through nativelink_bazel"
grep -q 'nativelink_bazel build' "$worker_sh" \
  || fail "build-worker.sh does not run bazel build through nativelink_bazel"
if grep -v '^[[:space:]]*#' "$worker_sh" | grep -q -- '--config=ci-'; then
  fail "build-worker.sh must not pass --config=ci-* into the NativeLink checkout"
fi
if grep -v '^[[:space:]]*#' "$worker_sh" | grep -q -- '--max_idle_secs='; then
  fail "build-worker.sh sets --max_idle_secs itself instead of using CI_BAZEL_STARTUP_FLAGS"
fi

# ci_bazel_startup_argv: unset → empty; relative --bazelrc rewritten against
# <mono_root> so a foreign cwd (the NativeLink checkout) still finds the rc.
unset CI_BAZEL_STARTUP_FLAGS
assert_eq "" "$(ci_bazel_startup_argv "$workspace")" "argv with unset CI_BAZEL_STARTUP_FLAGS"

mono_root="${tmpdir}/mono"
mkdir -p "$mono_root"
cp "$linux_rc" "${mono_root}/.ci.linux.startup.bazelrc"
export CI_BAZEL_STARTUP_FLAGS="--max_idle_secs=300 --bazelrc=.ci.linux.startup.bazelrc"

foreign="${tmpdir}/nativelink-src"
mkdir -p "$foreign"
pushd "$foreign" >/dev/null
argv="$(ci_bazel_startup_argv "$mono_root")"
popd >/dev/null

printf '%s\n' "$argv" | grep -qx -- '--max_idle_secs=300' \
  || fail "rewritten argv missing --max_idle_secs=300: ${argv}"
printf '%s\n' "$argv" | grep -qx -- "--bazelrc=${mono_root}/.ci.linux.startup.bazelrc" \
  || fail "rewritten argv missing absolute --bazelrc: ${argv}"
if printf '%s\n' "$argv" | grep -q -- '--config=ci-'; then
  fail "rewritten argv must not include --config=ci-*: ${argv}"
fi
# The rewritten rc is the one that places the server on the SSD output root.
grep -q 'startup --output_user_root=/mnt/ssd/bazel/output_base' \
  "${mono_root}/.ci.linux.startup.bazelrc" \
  || fail "rewritten --bazelrc does not set the SSD output_user_root"

# Exercise the production invocation code for both sites against a recording
# bazel stub:
#   1. Mono checkout: ci-env.sh's flag setup, execlog setup, _ci_run_bazel()
#      and bazel() wrapper (as sourced by nativelink-release.sh's build branch).
#   2. NativeLink checkout: build-worker.sh's nativelink_startup block and
#      nativelink_bazel() function, invoked from a foreign cwd with script_dir
#      at tools/remote-execution/nativelink under the fake mono root so the
#      relative '../' traversal to mono root is exercised too.
mkdir -p "${mono_root}/.buildkite/steps" "${mono_root}/tools/remote-execution/nativelink"
cp "$darwin_rc" "${mono_root}/.ci.darwin.startup.bazelrc"
cp "${workspace}/.buildkite/steps/bazel-startup-flags.sh" "${mono_root}/.buildkite/steps/bazel-startup-flags.sh"
cp "${workspace}/.buildkite/steps/bazel-step-flags.sh" "${mono_root}/.buildkite/steps/bazel-step-flags.sh"
cp "${workspace}/.buildkite/steps/ci-execlog.sh" "${mono_root}/.buildkite/steps/ci-execlog.sh"

nl_block="${tmpdir}/nativelink-bazel-block.sh"
mono_wrapper="${mono_root}/.buildkite/steps/ci-env-bazel-wrapper.sh"
python3 - "$worker_sh" "$nl_block" "${workspace}/.buildkite/steps/ci-env.sh" "$mono_wrapper" <<'PY'
import sys

worker_path, nl_out, ci_env_path, mono_out = sys.argv[1:5]

worker_src = open(worker_path, encoding="utf-8").read()
nl_start = worker_src.index("nativelink_startup=()")
fn_start = worker_src.index("nativelink_bazel() {", nl_start)
fn_end = worker_src.index("\n}\n", fn_start) + 3
with open(nl_out, "w", encoding="utf-8") as fh:
    fh.write("verify_only=0\n")  # Exercise the release build path.
    fh.write(worker_src[nl_start:fn_end])

ci_env_src = open(ci_env_path, encoding="utf-8").read()

def slice_block(src, start_marker, end_marker, include_end=True):
    s = src.index(start_marker)
    e = src.index(end_marker, s)
    if include_end:
        e += len(end_marker)
    return src[s:e]

flags_block = slice_block(
    ci_env_src,
    'export CI_BAZEL_FLAGS="--config=ci-${OS_TYPE}',
    'ci_export_bazel_step_flags\n',
)
startup_block = slice_block(
    ci_env_src,
    'source "$(dirname "${BASH_SOURCE[0]}")/bazel-startup-flags.sh"',
    'export CI_BAZEL_STARTUP_FLAGS="$BAZEL_STARTUP_FLAGS"\n',
)
run_bazel_fn = slice_block(ci_env_src, "\n_ci_run_bazel() {", "\n}\n").lstrip("\n")
execlog_block = slice_block(
    ci_env_src,
    'source "$(dirname "${BASH_SOURCE[0]}")/ci-execlog.sh"',
    '_ci_execlog_setup "$(dirname "${BASH_SOURCE[0]}")/ci-execlog.sh"\n',
)
bazel_fn = slice_block(ci_env_src, "\nbazel() {", "\n}\n").lstrip("\n")

with open(mono_out, "w", encoding="utf-8") as fh:
    fh.write(flags_block + "\n")
    fh.write(startup_block + "\n")
    fh.write(run_bazel_fn + "\n")
    fh.write(execlog_block + "\n")
    fh.write(bazel_fn + "\n")
PY

stub_bin="${tmpdir}/stub-bin"
mkdir -p "$stub_bin"
stub_bazel="${stub_bin}/bazel"
printf '%s\n' \
  '#!/bin/bash' \
  'printf '\''%s\n'\'' "$*" >> "${RECORDED_BAZEL_ARGV:?}"' \
  'exit 0' > "$stub_bazel"
chmod +x "$stub_bazel"

assert_before_subcmd() {
  local line="$1" subcmd="$2" needle="$3" msg="$4"
  local prefix="${line%% "${subcmd}" *}"
  if [[ "$prefix" == "$line" ]]; then
    fail "${msg}: subcommand '${subcmd}' not found after startup flags in: ${line}"
    return
  fi
  if ! printf '%s\n' "$prefix" | tr ' ' '\n' | grep -qxF -- "$needle"; then
    fail "${msg}: expected '${needle}' before '${subcmd}', got: ${line}"
  fi
}

assert_after_subcmd() {
  local line="$1" subcmd="$2" needle="$3" msg="$4"
  local suffix="${line#*" ${subcmd} "}"
  if [[ "$suffix" == "$line" ]]; then
    fail "${msg}: subcommand '${subcmd}' not found in: ${line}"
    return
  fi
  if ! printf '%s\n' "$suffix" | tr ' ' '\n' | grep -qF -- "$needle"; then
    fail "${msg}: expected '${needle}' after '${subcmd}', got: ${line}"
  fi
}

for os_spec in \
  "linux:/mnt/ssd/bazel/output_base" \
  "darwin:/private/var/tmp/bazel_darwin_ci_output_base"; do
  os_type="${os_spec%%:*}"
  expected_root="${os_spec#*:}"
  recorded_mono="${tmpdir}/recorded-mono-${os_type}"
  recorded_nl="${tmpdir}/recorded-nl-${os_type}"
  : > "$recorded_mono"
  : > "$recorded_nl"

  if ! (
    set -euo pipefail
    unset CI_BAZEL_STARTUP_FLAGS CI_BAZEL_FLAGS CI_BAZEL_STEP_FLAGS \
      CI_BAZEL_VERIFY_ONLY CI_BAZEL_CHECKLEFT CI_REAL_BAZEL \
      CI_EXECLOG_SETUP_DONE CI_EXECLOG_DIR CI_EXECLOG_ROOT CI_EXECLOG_LIB \
      CI_REMOTE_BAZEL_FLAGS
    export PATH="${stub_bin}:${PATH}"
    export OS_TYPE="$os_type"
    export CI_DISK_CACHE_GC_MAX_SIZE="100G"
    export CI_REMOTE_EXECUTION="off"
    export BUILDKITE_JOB_ID="startup-flags-test-${os_type}"
    export TMPDIR="$tmpdir"

    cd "$mono_root"
    # shellcheck disable=SC1090
    source "$mono_wrapper"

    export RECORDED_BAZEL_ARGV="$recorded_mono"
    bazel build --remote_download_outputs=toplevel //tools/remote-execution/nativelink/release-probe:release-probe
    bazel test //tools/remote-execution/nativelink/release-probe:release-probe_test //tools/remote-execution:release_test

    # Child NativeLink checkout build inherits CI_BAZEL_STARTUP_FLAGS,
    # CI_REAL_BAZEL, and the execlog-wrapped PATH from ci-env.sh.
    export RECORDED_BAZEL_ARGV="$recorded_nl"
    script_dir="${mono_root}/tools/remote-execution/nativelink"
    cd "$foreign"
    # shellcheck disable=SC1090
    source "$nl_block"
    nativelink_bazel test -c opt --remote_download_outputs=toplevel //:nativelink
    nativelink_bazel build -c opt --remote_download_outputs=toplevel //:nativelink
  ); then
    fail "${os_type}: production wrapper/nativelink_bazel harness exited non-zero"
    continue
  fi

  mono_count=0
  expected_mono_subcmds=(build test)
  while IFS= read -r line; do
    subcmd="${expected_mono_subcmds[$mono_count]:-}"
    mono_count=$((mono_count + 1))
    assert_before_subcmd "$line" "$subcmd" "--max_idle_secs=300" "mono ${os_type} ${subcmd}"
    assert_before_subcmd "$line" "$subcmd" "--bazelrc=.ci.${os_type}.startup.bazelrc" "mono ${os_type} ${subcmd}"
    assert_after_subcmd "$line" "$subcmd" "--config=ci-${os_type}" "mono ${os_type} ${subcmd}"
    assert_after_subcmd "$line" "$subcmd" "--execution_log_compact_file=" "mono ${os_type} ${subcmd}"
    if printf '%s\n' "$line" | grep -q -- '--config=ci-strip'; then
      fail "mono ${os_type} ${subcmd} must not pass --config=ci-strip: ${line}"
    fi
    grep -q "startup --output_user_root=${expected_root}" "${mono_root}/.ci.${os_type}.startup.bazelrc" \
      || fail "mono ${os_type} startup rc does not set ${expected_root}"
  done < "$recorded_mono"
  assert_eq "2" "$mono_count" "mono ${os_type} recorded bazel invocation count"

  nl_count=0
  expected_nl_subcmds=(test build)
  while IFS= read -r line; do
    subcmd="${expected_nl_subcmds[$nl_count]:-}"
    nl_count=$((nl_count + 1))
    assert_before_subcmd "$line" "$subcmd" "--max_idle_secs=300" "nativelink ${os_type} ${subcmd}"
    assert_before_subcmd "$line" "$subcmd" "--bazelrc=${mono_root}/.ci.${os_type}.startup.bazelrc" "nativelink ${os_type} ${subcmd}"
    if printf '%s\n' "$line" | grep -q -- '--config=ci-'; then
      fail "nativelink ${os_type} ${subcmd} must not pass --config=ci-*: ${line}"
    fi
    if printf '%s\n' "$line" | grep -q -- '--execution_log_compact_file'; then
      fail "nativelink ${os_type} ${subcmd} must bypass the mono execlog PATH shim: ${line}"
    fi
  done < "$recorded_nl"
  assert_eq "2" "$nl_count" "nativelink ${os_type} recorded bazel invocation count"
done

# Outside CI (CI_BAZEL_STARTUP_FLAGS unset, CI_REAL_BAZEL unset): nativelink_bazel
# falls back to bazel on PATH and argv starts directly with the subcommand.
recorded_non_ci="${tmpdir}/recorded-nl-non-ci"
: > "$recorded_non_ci"
if ! (
  set -euo pipefail
  unset CI_BAZEL_STARTUP_FLAGS CI_REAL_BAZEL
  export PATH="${stub_bin}:${PATH}"
  export RECORDED_BAZEL_ARGV="$recorded_non_ci"
  script_dir="${mono_root}/tools/remote-execution/nativelink"
  cd "$foreign"
  # shellcheck disable=SC1090
  source "$nl_block"
  nativelink_bazel build -c opt --remote_download_outputs=toplevel //:nativelink
); then
  fail "nativelink_bazel non-CI invocation exited non-zero"
fi
assert_eq "build -c opt --remote_download_outputs=toplevel //:nativelink" \
  "$(cat "$recorded_non_ci")" \
  "nativelink_bazel with CI_BAZEL_STARTUP_FLAGS unset must start directly with the subcommand"

# An already-absolute --bazelrc is left alone.
export CI_BAZEL_STARTUP_FLAGS="--max_idle_secs=300 --bazelrc=${mono_root}/.ci.linux.startup.bazelrc"
abs_argv="$(ci_bazel_startup_argv "$mono_root")"
printf '%s\n' "$abs_argv" | grep -qx -- "--bazelrc=${mono_root}/.ci.linux.startup.bazelrc" \
  || fail "absolute --bazelrc was rewritten: ${abs_argv}"

# Missing explicit --bazelrc must fail rather than drop the output root.
export CI_BAZEL_STARTUP_FLAGS="--max_idle_secs=300 --bazelrc=.ci.missing.startup.bazelrc"
if missing_out="$(ci_bazel_startup_argv "$mono_root" 2>/dev/null)"; then
  fail "ci_bazel_startup_argv succeeded for a missing --bazelrc: ${missing_out}"
fi

if ((failures > 0)); then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "PASS"
