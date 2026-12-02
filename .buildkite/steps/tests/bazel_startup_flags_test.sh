#!/bin/bash
#
# Tests for .buildkite/steps/bazel-startup-flags.sh, the one place CI's bazel
# startup options come from: the idle time on every OS, the per-OS startup rc
# file when the checkout has one, and that ci-env.sh takes its startup options
# from here rather than building its own list.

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

tmpdir="$(mktemp -d "${TEST_TMPDIR:-/tmp}/bazel-startup-flags.XXXXXX")"
trap 'rm -rf "$tmpdir"' EXIT
cd "$tmpdir" || exit 1

assert_eq ".ci.darwin.startup.bazelrc" "$(ci_bazel_startup_rc darwin)" "startup rc name"

assert_eq "300" "$CI_BAZEL_MAX_IDLE_SECS" "idle timeout is 5 minutes"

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
