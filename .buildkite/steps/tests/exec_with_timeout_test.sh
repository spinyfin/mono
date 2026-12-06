#!/bin/bash
#
# Smoke-check for .buildkite/steps/exec_with_timeout.py: a successful command
# returns its exit status, a command that overruns the deadline returns 124
# promptly, and an orphaned descendant does not hang the wrapper.
set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
wrapper="${workspace}/.buildkite/steps/exec_with_timeout.py"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

python3 -B -c 'import ast,sys; ast.parse(open(sys.argv[1], encoding="utf-8").read())' "${wrapper}" \
  || fail "exec_with_timeout.py has a syntax error"

out="$(python3 "${wrapper}" 5 echo ok)"
if [[ "${out}" != "ok" ]]; then
  fail "successful command should print stdout, got '${out}'"
fi

set +e
python3 "${wrapper}" 5 true
rc=$?
set -e
if [[ "${rc}" -ne 0 ]]; then
  fail "true should exit 0, got ${rc}"
fi

start="$(python3 -c 'import time; print(time.time())')"
set +e
python3 "${wrapper}" 1 sleep 20 >/dev/null
rc=$?
set -e
elapsed="$(python3 -c "import time; print(time.time() - ${start})")"
if [[ "${rc}" -ne 124 ]]; then
  fail "sleep past the deadline should exit 124, got ${rc}"
fi
python3 -c "import sys; sys.exit(0 if float('${elapsed}') < 8 else 1)" \
  || fail "timeout of sleep 20 took ${elapsed}s; expected a prompt return"

start="$(python3 -c 'import time; print(time.time())')"
set +e
python3 "${wrapper}" 1 sh -c 'sleep 20 & sleep 20' >/dev/null
rc=$?
set -e
elapsed="$(python3 -c "import time; print(time.time() - ${start})")"
if [[ "${rc}" -ne 124 ]]; then
  fail "orphaned sleep should exit 124, got ${rc}"
fi
python3 -c "import sys; sys.exit(0 if float('${elapsed}') < 8 else 1)" \
  || fail "orphaned descendant hung the wrapper for ${elapsed}s"

if [[ "${failures}" -ne 0 ]]; then
  echo "${failures} failure(s)" >&2
  exit 1
fi
echo "PASS"
