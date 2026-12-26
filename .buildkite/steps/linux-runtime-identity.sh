# shellcheck shell=bash
# linux-runtime-identity.sh -- choose the Linux test key for one CI step.
#
# Sourced by ci-env.sh (and by its test); defines functions only, no side
# effects. A step that executes remotely on Linux uses one of two keys:
#
#   shared    every Linux worker that can take work reported its tools, so
#             tests are keyed by the worker pool and shared between agents.
#             CI_LINUX_RUNTIME_CHECK is set and each Bazel call checks the workers.
#   per-host  the pool could not be identified, so tests are keyed by this
#             agent's own fingerprint. Correct, but not shared between agents.
#
# The choice is exported and kept by scripts that source ci-env.sh again. Only
# the per-call check changes it, when a worker that was not there to be recorded
# can now take work.

# ci_linux_runtime_select <os_type> <remote_execution>
#
# Sets and exports CI_LINUX_RUNTIME_KEY, MONO_LINUX_WORKER_RUNTIME (empty for
# per-host) and, for shared, CI_LINUX_RUNTIME_CHECK and CI_LINUX_RUNTIME_HOSTS.
# Always returns 0.
ci_linux_runtime_select() {
  if [[ "$1" != "linux" || "$2" != "on" ]]; then
    unset CI_LINUX_RUNTIME_KEY CI_LINUX_RUNTIME_CHECK CI_LINUX_RUNTIME_HOSTS MONO_LINUX_WORKER_RUNTIME
    return 0
  fi
  if [[ -n "${CI_LINUX_RUNTIME_KEY:-}" ]]; then
    return 0
  fi
  local checker output
  checker="$(pwd -P)/tools/remote-execution/nativelink/linux_worker_runtime.py"
  # Keep the report in the environment: only its contents enter test inputs,
  # never a submitting host's temporary filename or absolute checkout path.
  if output="$(python3 "$checker" collect --with-hosts)" && [[ -n "$output" ]]; then
    export CI_LINUX_RUNTIME_CHECK="$checker"
    _ci_linux_runtime_record "$output"
    echo "[ci-env] shared Linux test keys are ON: every Linux worker that can take work reported its tools."
    return 0
  fi
  _ci_linux_runtime_per_host
  local message="shared Linux test keys are OFF for this step: ${output:-the collector failed; see the error above}. Using this agent's own fingerprint."
  echo "[ci-env] ${message}"
  _ci_linux_runtime_annotate "$message"
  return 0
}

# ci_linux_runtime_check
#
# Run before each Bazel call of a shared step, outside Bazel so a cached test cannot skip it.
# Fails on drift. When a worker joined that this step's key does not describe,
# records the newly derived key, or falls back to per-host, so that the call
# about to start never runs under the old one.
ci_linux_runtime_check() {
  local update
  update="$(python3 "$CI_LINUX_RUNTIME_CHECK" check)" || return $?
  case "$update" in
    "") ;;
    per-host)
      _ci_linux_runtime_per_host
      _ci_linux_runtime_annotate "shared Linux test keys were turned OFF part way through this step, because the workers changed and could not all be identified."
      ;;
    *) _ci_linux_runtime_record "$update" ;;
  esac
}

# _ci_linux_runtime_record <observed hosts line, newline, identity line>
_ci_linux_runtime_record() {
  local newline=$'\n'
  export CI_LINUX_RUNTIME_KEY=shared
  export CI_LINUX_RUNTIME_HOSTS="${1%%"$newline"*}" MONO_LINUX_WORKER_RUNTIME="${1#*"$newline"}"
}

_ci_linux_runtime_per_host() {
  unset CI_LINUX_RUNTIME_CHECK CI_LINUX_RUNTIME_HOSTS
  export CI_LINUX_RUNTIME_KEY=per-host MONO_LINUX_WORKER_RUNTIME=""
}

_ci_linux_runtime_annotate() {
  command -v buildkite-agent > /dev/null 2>&1 || return 0
  buildkite-agent annotate --style warning --context "ci-linux-runtime-key-${BUILDKITE_JOB_ID:-unset}" \
    "${BUILDKITE_LABEL:-A step}: $1 See \`.buildkite/linux-agents-runbook.md\`, \"Shared Linux test keys\"." || true
}
