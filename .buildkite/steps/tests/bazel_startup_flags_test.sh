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

# The build branch sources ci-env.sh before its bazel build/test, so those
# invocations go through the bazel() wrapper (idle timeout + startup rc +
# --config=ci-<os>). It must not write the idle time itself.
source_line="$(awk '/source .*ci-env\.sh/ { print NR; exit }' "$release_sh")"
build_case_line="$(awk '/^  build\)$/ { print NR; exit }' "$release_sh")"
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
if grep -qE '^CI_BAZEL_VERIFY_ONLY=1' "$release_sh"; then
  fail "nativelink-release.sh must not select ci-strip"
fi
if grep -qE '^CI_REMOTE_EXECUTION_ALLOWED=1' "$release_sh"; then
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

# Simulate both invocation sites with a recording bazel: the mono wrapper
# (startup flags as ci-env.sh exports them from the checkout) and the
# NativeLink checkout (rewritten argv).
recorded="${tmpdir}/recorded-bazel-argv"
stub_bazel="${tmpdir}/stub-bazel"
printf '%s\n' '#!/bin/bash' "printf '%s\\n' \"\$*\" >> \"${recorded}\"" 'exit 0' > "$stub_bazel"
chmod +x "$stub_bazel"

: > "$recorded"
# Mono checkout: cwd has the relative startup rc, matching ci-env.sh.
pushd "$mono_root" >/dev/null
# shellcheck disable=SC2086
"$stub_bazel" $(ci_bazel_startup_flags linux) build --remote_download_outputs=toplevel //tools/remote-execution/nativelink/release-probe:release-probe
"$stub_bazel" $(ci_bazel_startup_flags linux) test //tools/remote-execution/nativelink/release-probe:release-probe_test //tools/remote-execution:release_test
popd >/dev/null

# NativeLink checkout: relative --bazelrc does not exist here.
export CI_BAZEL_STARTUP_FLAGS="--max_idle_secs=300 --bazelrc=.ci.linux.startup.bazelrc"
pushd "$foreign" >/dev/null
startup_words=()
_nl_argv="$(ci_bazel_startup_argv "$mono_root")"
while IFS= read -r flag; do
  [[ -n "$flag" ]] && startup_words+=("$flag")
done <<< "$_nl_argv"
"$stub_bazel" "${startup_words[@]}" test -c opt --remote_download_outputs=toplevel //:nativelink
"$stub_bazel" "${startup_words[@]}" build -c opt --remote_download_outputs=toplevel //:nativelink
popd >/dev/null

invocations=0
while IFS= read -r line; do
  invocations=$((invocations + 1))
  printf '%s\n' "$line" | grep -q -- '--max_idle_secs=300' \
    || fail "invocation missing --max_idle_secs=300: ${line}"
  printf '%s\n' "$line" | grep -q -- '--bazelrc=' \
    || fail "invocation missing --bazelrc: ${line}"
  rc_path="$(printf '%s\n' "$line" | tr ' ' '\n' | sed -n 's/^--bazelrc=//p' | head -1)"
  if [[ "$rc_path" != /* ]]; then
    rc_path="${mono_root}/${rc_path}"
  fi
  [[ -f "$rc_path" ]] || fail "invocation --bazelrc is not a file: ${rc_path} (${line})"
  grep -q 'startup --output_user_root=/mnt/ssd/bazel/output_base' "$rc_path" \
    || fail "invocation --bazelrc does not set the SSD output_user_root: ${rc_path}"
  if printf '%s\n' "$line" | grep -q -- '--config=ci-'; then
    fail "invocation must not pass --config=ci-*: ${line}"
  fi
done < "$recorded"
[[ "$invocations" == 4 ]] || fail "expected 4 recorded bazel invocations, got ${invocations}"

# NativeLink invocations must use the absolute rc; a relative path would miss
# the file in that checkout and Bazel would refuse to start.
native_lines="$(sed -n '3,4p' "$recorded")"
printf '%s\n' "$native_lines" | grep -q -- "--bazelrc=${mono_root}/.ci.linux.startup.bazelrc" \
  || fail "NativeLink invocations must pass an absolute --bazelrc: ${native_lines}"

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
