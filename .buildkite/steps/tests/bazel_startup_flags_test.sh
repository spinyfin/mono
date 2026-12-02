#!/bin/bash
#
# Tests for .buildkite/steps/bazel-startup-flags.sh, the one place CI's bazel
# startup options come from: the idle time on every OS, the per-OS startup rc
# file when the checkout has one, and that ci-env.sh takes its startup options
# from here rather than building its own list. Also that the disk-cache GC
# idle delay in .ci.bazelrc stays strictly below that idle time, so GC can
# finish before the server exits.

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

if ((failures > 0)); then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "PASS"
