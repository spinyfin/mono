#!/bin/bash
#
# Guard test for TESTBRIDGE_TEST_ONLY in macos_direct_test_runner.template.sh.
#
# Bazel communicates `bazel test --test_filter=...` to the test as
# TESTBRIDGE_TEST_ONLY. The direct macOS XCTest runner used to ignore that
# variable and run the whole bundle. This test drives the generated runner for
# :macos_xctest_filter_fixture with the variable set or cleared explicitly so
# this guard's own invocation cannot leak a filter into the case under test.

set -euo pipefail

runfiles_root="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
runner_rel="tools/test-sandbox/macos_xctest_filter_fixture"

if [[ ! -x "${runfiles_root}/${runner_rel}" ]]; then
  printf 'fixture runner not found at %s\n' "${runfiles_root}/${runner_rel}" >&2
  exit 1
fi

failures=0

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  failures=$((failures + 1))
}

# Usage: run_runner <filter> [fail_env] [crash_env]
# Empty filter means unset TESTBRIDGE_TEST_ONLY. Captures combined output in
# $out, status in $status.
run_runner() {
  local filter="$1"
  local fail_env="${2:-}"
  local crash_env="${3:-}"

  status=0
  out=$(
    cd "${runfiles_root}"
    export TEST_PREMATURE_EXIT_FILE="${premature_file}"
    export TEST_TMPDIR="${case_tmp}"
    unset COVERAGE
    unset LLVM_PROFILE_FILE
    unset COVERAGE_MANIFEST
    unset COVERAGE_OUTPUT_FILE

    if [[ -n "${filter}" ]]; then
      export TESTBRIDGE_TEST_ONLY="${filter}"
    else
      unset TESTBRIDGE_TEST_ONLY
    fi

    if [[ -n "${fail_env}" ]]; then
      export MONO_XCTEST_FIXTURE_FAIL="${fail_env}"
    else
      unset MONO_XCTEST_FIXTURE_FAIL
    fi

    export MONO_XCTEST_FIXTURE_CRASH="${crash_env}"
    "./${runner_rel}" 2>&1
  ) || status=$?
}

executed_count() {
  printf '%s\n' "$1" | sed -n 's/.*Executed \([0-9][0-9]*\) test.*/\1/p' | tail -1
}

ran_cases() {
  # xctest may print '-[Class method]' or '-[Module.Class method]'. Drop a
  # leading module so inventory comparisons stay class-and-method.
  printf '%s\n' "$1" | sed -n "s/^Test Case '-\\[\\([^]]*\\)\\]' started\\./\\1/p" | sed 's/.*\.//' | sort
}

premature_file="${TEST_TMPDIR:?}/premature_exit"
case_tmp="${TEST_TMPDIR:?}/case_tmp"
mkdir -p "${case_tmp}"

# --- Case 1: no filter -> the whole fixture runs and succeeds. ---------------
rm -f "${premature_file}"
run_runner ""
if [[ ${status} -ne 0 ]]; then
  fail "unfiltered run exited ${status}; expected 0. Output:
${out}"
elif [[ "$(executed_count "${out}")" != "4" ]]; then
  fail "unfiltered run should execute all 4 fixture tests, got $(executed_count "${out}"). Output:
${out}"
elif [[ -e "${premature_file}" ]]; then
  fail "unfiltered success must remove TEST_PREMATURE_EXIT_FILE"
fi

inventory="$(ran_cases "${out}")"
expected_inventory=$'AlphaTests testOne\nAlphaTests testTwo\nBetaTests testOnly\nFailTests testFails'
if [[ "${inventory}" != "${expected_inventory}" ]]; then
  fail "unfiltered inventory was:
${inventory}
expected:
${expected_inventory}"
fi

# --- Case 2: a class filter restricts the run. -------------------------------
rm -f "${premature_file}"
run_runner "AlphaTests"
if [[ ${status} -ne 0 ]]; then
  fail "class filter exited ${status}; expected 0. Output:
${out}"
else
  actual="$(ran_cases "${out}")"
  expected=$'AlphaTests testOne\nAlphaTests testTwo'
  if [[ "${actual}" != "${expected}" ]]; then
    fail "TESTBRIDGE_TEST_ONLY=AlphaTests should run exactly AlphaTests testOne and testTwo, ran:
${actual}
Output:
${out}"
  fi
  if [[ "$(executed_count "${out}")" != "2" ]]; then
    fail "class filter should execute 2 tests, got $(executed_count "${out}"). Output:
${out}"
  fi
fi

# --- Case 3: a method filter restricts the run to one case. ------------------
rm -f "${premature_file}"
run_runner "AlphaTests/testOne"
if [[ ${status} -ne 0 ]]; then
  fail "method filter exited ${status}; expected 0. Output:
${out}"
else
  actual="$(ran_cases "${out}")"
  expected=$'AlphaTests testOne'
  if [[ "${actual}" != "${expected}" ]]; then
    fail "TESTBRIDGE_TEST_ONLY=AlphaTests/testOne should run exactly that method, ran:
${actual}
Output:
${out}"
  fi
  if [[ "$(executed_count "${out}")" != "1" ]]; then
    fail "method filter should execute 1 test, got $(executed_count "${out}"). Output:
${out}"
  fi
fi

# --- Case 3a: a Swift module prefix is accepted by the pinned xctest. --------
rm -f "${premature_file}"
run_runner "MacOSXCTestFilterFixture.AlphaTests"
if [[ ${status} -ne 0 ]]; then
  fail "module-prefixed class filter exited ${status}; expected 0. Output:
${out}"
else
  actual="$(ran_cases "${out}")"
  expected=$'AlphaTests testOne\nAlphaTests testTwo'
  if [[ "${actual}" != "${expected}" ]]; then
    fail "TESTBRIDGE_TEST_ONLY=MacOSXCTestFilterFixture.AlphaTests should run AlphaTests, ran:
${actual}
Output:
${out}"
  fi
fi

# --- Case 3b: comma-separated identifiers select a union of classes. ---------
rm -f "${premature_file}"
run_runner "AlphaTests,BetaTests"
if [[ ${status} -ne 0 ]]; then
  fail "comma-separated filter exited ${status}; expected 0. Output:
${out}"
else
  actual="$(ran_cases "${out}")"
  expected=$'AlphaTests testOne\nAlphaTests testTwo\nBetaTests testOnly'
  if [[ "${actual}" != "${expected}" ]]; then
    fail "TESTBRIDGE_TEST_ONLY=AlphaTests,BetaTests should run those three methods, ran:
${actual}
Output:
${out}"
  fi
fi

# --- Case 4: a filter matching nothing must fail loudly, never pass. ---------
rm -f "${premature_file}"
run_runner "NoSuchClass"
if [[ ${status} -eq 0 ]]; then
  fail "a filter matching no tests must not report success. Output:
${out}"
elif ! printf '%s\n' "${out}" | grep -q "matched none of the tests"; then
  fail "a filter matching no tests must explain why it failed. Output:
${out}"
elif ! printf '%s\n' "${out}" | grep -q "NoSuchClass"; then
  fail "a filter matching no tests must name the filter. Output:
${out}"
elif [[ -n "$(ran_cases "${out}")" ]]; then
  fail "a filter matching no tests must not execute fixture cases. Output:
${out}"
elif ! printf '%s\n' "${out}" | grep -q "Executed 0 tests"; then
  fail "xctest itself executed 0 tests for an unknown class (it does not fail on its own); the runner must still fail. Output:
${out}"
fi

# --- Case 5: unsupported syntax must fail and must not run the bundle. -------
rm -f "${premature_file}"
run_runner "AlphaTests*"
if [[ ${status} -eq 0 ]]; then
  fail "unsupported filter syntax must not report success. Output:
${out}"
elif ! printf '%s\n' "${out}" | grep -q "is not supported"; then
  fail "unsupported filter syntax must explain that it is not supported. Output:
${out}"
elif ! printf '%s\n' "${out}" | grep -q "AlphaTests\\*"; then
  fail "unsupported filter syntax must name the filter. Output:
${out}"
elif printf '%s\n' "${out}" | grep -q "Test Suite"; then
  fail "unsupported filter syntax must never fall back to running the bundle. Output:
${out}"
fi

# A dotted method separator is a common mistake for Class/method; refuse it
# rather than treating it as a module-prefixed class.
rm -f "${premature_file}"
run_runner "AlphaTests.testOne"
if [[ ${status} -eq 0 ]]; then
  fail "Class.method filter must not report success. Output:
${out}"
elif ! printf '%s\n' "${out}" | grep -q "is not supported"; then
  fail "Class.method filter must be rejected as unsupported. Output:
${out}"
elif printf '%s\n' "${out}" | grep -q "Test Suite"; then
  fail "Class.method filter must never fall back to running the bundle. Output:
${out}"
fi

# --- Case 6: a genuine failure under a filter is still a failure. ------------
rm -f "${premature_file}"
run_runner "FailTests/testFails" "1"
if [[ ${status} -eq 0 ]]; then
  fail "a failing test under a filter must not report success. Output:
${out}"
elif [[ "$(ran_cases "${out}")" != "FailTests testFails" ]]; then
  fail "failure-under-filter should run only FailTests testFails, ran:
$(ran_cases "${out}")
Output:
${out}"
elif ! printf '%s\n' "${out}" | grep -q "intentional fixture failure"; then
  fail "failure-under-filter must surface the XCTest failure. Output:
${out}"
fi

# --- Case 7: a crash before the summary must retain the crash diagnosis. ----
rm -f "${premature_file}"
run_runner "FailTests/testFails" "" "1"
if [[ ${status} -eq 0 ]]; then
  fail "a crashing test under a filter must not report success. Output:
${out}"
elif [[ "${out}" == *"matched none of the tests"* ]]; then
  fail "a crash must not be misdiagnosed as an empty selection. Output:
${out}"
elif [[ "${out}" != *"intentional fixture crash"* ]]; then
  fail "crash-under-filter must surface the crash diagnostic. Output:
${out}"
elif [[ ! -e "${premature_file}" ]]; then
  fail "a crash must retain TEST_PREMATURE_EXIT_FILE"
fi

if [[ ${failures} -ne 0 ]]; then
  printf '%d case(s) failed\n' "${failures}" >&2
  exit 1
fi

printf 'macos direct XCTest runner honours TESTBRIDGE_TEST_ONLY\n'
