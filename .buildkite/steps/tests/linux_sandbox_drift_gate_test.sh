#!/bin/bash
#
# Shell-level test for the Linux worker sandbox drift gate in .buildkite/steps/ci-env.sh.
#
# Runs the real linux-sandbox-drift.py through the actual gate block extracted
# from ci-env.sh inside a self-contained runfiles fixture tree (no network, no
# production hosts).

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
ci_env="${workspace}/.buildkite/steps/ci-env.sh"
drift_py="${workspace}/.buildkite/steps/linux-sandbox-drift.py"
sandbox_sh="${workspace}/tools/test-sandbox/linux_remote_action_sandbox.sh"

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# Build a self-contained fixture tree with the real drift script and sandbox
# script, plus a runner script containing the exact gate block from ci-env.sh.
fixture="$(mktemp -d "${TEST_TMPDIR:?}/drift-gate.XXXXXX")"
mkdir -p "${fixture}/.buildkite/steps" "${fixture}/tools/test-sandbox" "${fixture}/bin"
cp "$drift_py" "${fixture}/.buildkite/steps/linux-sandbox-drift.py"
cp "$sandbox_sh" "${fixture}/tools/test-sandbox/linux_remote_action_sandbox.sh"

gate_script="${fixture}/.buildkite/steps/run-gate.sh"
python3 -c '
import sys
ci_env, out_path = sys.argv[1], sys.argv[2]
source = open(ci_env, encoding="utf-8").read()
start = source.index("if [[ \"$CI_REMOTE_EXECUTION\" == \"on\" && \"$OS_TYPE\" == \"linux\" ]]; then")
end = source.index("if [[ \"$CI_REMOTE_EXECUTION\" == \"on\" ]]; then", start + 1)
bootstrap = source.index("bazel build //tools/repobin:repobin", start)
assert start < bootstrap, "drift gate must precede repobin bootstrap"
block = source[start:end]
with open(out_path, "w", encoding="utf-8") as fh:
    fh.write("#!/bin/bash\nset -euo pipefail\n")
    fh.write(block)
    fh.write("\necho GATE_CONTINUED\n")
' "$ci_env" "$gate_script"
chmod +x "$gate_script"

# Stub buildkite-agent to record warning annotations without needing the real binary.
annotate_log="${fixture}/annotations.log"
printf '%s\n' \
  '#!/bin/bash' \
  "printf '%s\n' \"\$*\" >> \"${annotate_log}\"" \
  > "${fixture}/bin/buildkite-agent"
chmod +x "${fixture}/bin/buildkite-agent"

# run_gate <os_type> <remote_exec> <urls_mode> [<urls_value>]
# urls_mode is "unset" or "set".
run_gate() {
  local os_type="$1" remote_exec="$2" urls_mode="$3" urls_value="${4:-}"
  local out_file="${fixture}/stdout" err_file="${fixture}/stderr"
  : > "$annotate_log"
  local rc=0
  if [[ "$urls_mode" == "unset" ]]; then
    (
      unset CI_LINUX_SANDBOX_STATUS_URLS
      PATH="${fixture}/bin:${PATH}" \
        OS_TYPE="$os_type" \
        CI_REMOTE_EXECUTION="$remote_exec" \
        BUILDKITE_LABEL="Linux test" \
        BUILDKITE_JOB_ID="job-1" \
        /bin/bash "$gate_script"
    ) > "$out_file" 2> "$err_file" || rc=$?
  else
    (
      PATH="${fixture}/bin:${PATH}" \
        OS_TYPE="$os_type" \
        CI_REMOTE_EXECUTION="$remote_exec" \
        CI_LINUX_SANDBOX_STATUS_URLS="$urls_value" \
        BUILDKITE_LABEL="Linux test" \
        BUILDKITE_JOB_ID="job-1" \
        /bin/bash "$gate_script"
    ) > "$out_file" 2> "$err_file" || rc=$?
  fi
  return "$rc"
}

# 1. Unset, empty, and whitespace-only CI_LINUX_SANDBOX_STATUS_URLS on Linux
#    remote: must expand the Buildkite group, emit the warning naming the
#    variable and runbook, annotate the build, and continue to bootstrap.
for case_label in "unset" "empty" "whitespace"; do
  rc=0
  case "$case_label" in
    unset) run_gate linux on unset || rc=$? ;;
    empty) run_gate linux on set "" || rc=$? ;;
    whitespace) run_gate linux on set "   " || rc=$? ;;
  esac
  if [[ "$rc" -ne 0 ]]; then
    fail "${case_label}: expected exit 0, got ${rc}; stderr=$(cat "${fixture}/stderr")"
  fi
  if ! grep -qF "GATE_CONTINUED" "${fixture}/stdout"; then
    fail "${case_label}: gate did not continue after warning"
  fi
  if ! grep -qxF "^^^ +++" "${fixture}/stdout"; then
    fail "${case_label}: missing Buildkite '^^^ +++' group expander on stdout"
  fi
  if ! grep -qF "CI_LINUX_SANDBOX_STATUS_URLS" "${fixture}/stderr"; then
    fail "${case_label}: warning stderr missing CI_LINUX_SANDBOX_STATUS_URLS"
  fi
  if ! grep -qF "linux-agents-runbook.md" "${fixture}/stderr"; then
    fail "${case_label}: warning stderr missing linux-agents-runbook.md"
  fi
  if ! grep -qF -- "--style warning" "$annotate_log"; then
    fail "${case_label}: missing buildkite-agent warning annotation"
  fi
done

# 2. Set-but-incomplete map: must expand the group, report the missing-hosts
#    diagnostic and drift gate FAILED, and exit 1 before reaching bootstrap.
for bad_map in '{}' '{"empiricist":"http://127.0.0.1:1/sandbox"}'; do
  rc=0
  run_gate linux on set "$bad_map" || rc=$?
  if [[ "$rc" -ne 1 ]]; then
    fail "incomplete map (${bad_map}): expected exit 1, got ${rc}"
  fi
  if grep -qF "GATE_CONTINUED" "${fixture}/stdout"; then
    fail "incomplete map (${bad_map}): must not continue to bootstrap"
  fi
  if ! grep -qxF "^^^ +++" "${fixture}/stdout"; then
    fail "incomplete map (${bad_map}): missing Buildkite '^^^ +++' group expander"
  fi
  if ! grep -qF "must map all four hosts" "${fixture}/stderr"; then
    fail "incomplete map (${bad_map}): stderr missing 'must map all four hosts': $(cat "${fixture}/stderr")"
  fi
  if ! grep -qF "drift gate FAILED" "${fixture}/stderr"; then
    fail "incomplete map (${bad_map}): stderr missing 'drift gate FAILED': $(cat "${fixture}/stderr")"
  fi
done

# 3. Invalid JSON: must expand the group and fail before bootstrap.
rc=0
run_gate linux on set "not json" || rc=$?
if [[ "$rc" -ne 1 ]]; then
  fail "invalid json: expected exit 1, got ${rc}"
fi
if grep -qF "GATE_CONTINUED" "${fixture}/stdout"; then
  fail "invalid json: must not continue to bootstrap"
fi
if ! grep -qxF "^^^ +++" "${fixture}/stdout"; then
  fail "invalid json: missing Buildkite '^^^ +++' group expander"
fi
if ! grep -qF "Expecting value" "${fixture}/stderr"; then
  fail "invalid json: stderr missing JSON decode diagnostic: $(cat "${fixture}/stderr")"
fi

# 4. Non-Linux or non-remote steps: skip the gate completely.
for combo in "linux:off" "darwin:on"; do
  os_t="${combo%%:*}"
  rem="${combo##*:}"
  rc=0
  run_gate "$os_t" "$rem" set "not json" || rc=$?
  if [[ "$rc" -ne 0 ]]; then
    fail "${combo}: expected exit 0, got ${rc}"
  fi
  if ! grep -qF "GATE_CONTINUED" "${fixture}/stdout"; then
    fail "${combo}: expected GATE_CONTINUED"
  fi
  if grep -qF "^^^ +++" "${fixture}/stdout"; then
    fail "${combo}: should not emit expander when gate is skipped"
  fi
  if [[ -s "${fixture}/stderr" ]]; then
    fail "${combo}: unexpected stderr: $(cat "${fixture}/stderr")"
  fi
done

if [[ "$failures" -ne 0 ]]; then
  echo "${failures} assertion(s) failed" >&2
  exit 1
fi
echo "ok"
