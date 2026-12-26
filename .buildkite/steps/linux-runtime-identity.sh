# shellcheck shell=bash
# linux-runtime-identity.sh -- choose the Linux test key for one CI step.
#
# Sourced by ci-env.sh (and by its test); defines functions only, no side
# effects. A step that executes remotely on Linux uses one of two keys:
#
#   shared    every Linux worker that can take work reported its tools, so
#             tests are keyed by the worker pool and shared between agents.
#             CI_LINUX_RUNTIME_CHECK is set and each Bazel call checks for drift.
#   per-host  the pool could not be identified, so tests are keyed by this
#             agent's own fingerprint. Correct, but not shared between agents.
#
# The choice is exported and kept for the whole step, including scripts that
# source ci-env.sh again: a step never changes key part way through.

# ci_linux_runtime_select <os_type> <remote_execution>
#
# Sets and exports CI_LINUX_RUNTIME_KEY, MONO_LINUX_WORKER_RUNTIME (empty for
# per-host) and, for shared, CI_LINUX_RUNTIME_CHECK. Always returns 0.
ci_linux_runtime_select() {
  if [[ "$1" != "linux" || "$2" != "on" ]]; then
    unset CI_LINUX_RUNTIME_KEY CI_LINUX_RUNTIME_CHECK MONO_LINUX_WORKER_RUNTIME
    return 0
  fi
  if [[ -n "${CI_LINUX_RUNTIME_KEY:-}" ]]; then
    return 0
  fi
  local checker output
  checker="$(pwd -P)/tools/remote-execution/nativelink/linux_worker_runtime.py"
  # Keep the report in the environment: only its contents enter test inputs,
  # never a submitting host's temporary filename or absolute checkout path.
  if output="$(python3 "$checker" collect)" && [[ -n "$output" ]]; then
    export CI_LINUX_RUNTIME_KEY=shared CI_LINUX_RUNTIME_CHECK="$checker" MONO_LINUX_WORKER_RUNTIME="$output"
    echo "[ci-env] shared Linux test keys are ON: every Linux worker that can take work reported its tools."
    return 0
  fi
  unset CI_LINUX_RUNTIME_CHECK
  export CI_LINUX_RUNTIME_KEY=per-host MONO_LINUX_WORKER_RUNTIME=""
  local message="shared Linux test keys are OFF for this step: ${output:-the collector failed; see the error above}. Using this agent's own fingerprint."
  echo "[ci-env] ${message}"
  if command -v buildkite-agent > /dev/null 2>&1; then
    buildkite-agent annotate --style warning --context "ci-linux-runtime-key-${BUILDKITE_JOB_ID:-unset}" \
      "${BUILDKITE_LABEL:-A step}: ${message} See \`.buildkite/linux-agents-runbook.md\`, \"Shared Linux test keys\"." || true
  fi
  return 0
}
