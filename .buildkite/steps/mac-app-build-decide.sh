#!/usr/bin/env bash
# mac-app-build-decide.sh — decide whether this build runs mac-app-build.
#
# mac-app-build needs an agent on the macos-arm64 queue for as long as its
# bazel actions take, and a build whose changes are not inputs of the macOS app
# or the installer learns nothing from it. This step runs on any agent, asks
# mac_app_build_decision.py (which has the rule and the reasons for it), and
# then gives the build exactly one step that reports mac-app-build:
#
#   - the real one, pipeline-mac-app-build.yml, unchanged, on a Mac; or
#   - pipeline-mac-app-build-skipped.yml, a step that only says it was
#     skipped and runs on any agent.
#
# Both report the required `buildkite/mono/mac-app-build` commit status, so the
# check resolves either way. Branch protection accepts that status from
# Buildkite alone, which is why a skip is a step that passes rather than a
# status posted from here. Both have the key `mac-app-build-branch`, because
# `mac-app-build` is taken in every build by the step in pipeline.yml, even
# where its `if` excludes it.
#
# pipeline.yml runs this step only for builds that may skip. Builds of the
# default branch, merge-queue branches, release branches and tags have the real
# step in pipeline.yml itself (or the mac-app-build-release copy uploaded by
# boss-release-decide) and never get here.
#
# It fails open. Unless the decision is an explicit `skip`, the real step is
# uploaded: when the decision cannot be made, when anything here fails, and when
# the job is stopped (cancelled or timed out) before it has chosen. The job
# fails only if it could not upload a step at all; it is then retried, and a
# retry that finds the step already there does nothing.
set -uo pipefail

steps_dir="$(dirname "${BASH_SOURCE[0]}")"

STEP_KEY="mac-app-build-branch"
RUN_PIPELINE=".buildkite/pipeline-mac-app-build.yml"
SKIPPED_PIPELINE=".buildkite/pipeline-mac-app-build-skipped.yml"

# 1 once the build has a step that reports mac-app-build, whoever uploaded it.
settled=0
decision_pid=""
decision_file=""

log() {
  echo "[mac-app-build-decide] $*"
}

annotate() {
  local style="$1" message="$2"
  buildkite-agent annotate --style "$style" --context "mac-app-build-decide" "$message" || true
}

step_exists() {
  buildkite-agent step get id --step "$STEP_KEY" > /dev/null 2>&1
}

# upload <pipeline file>
#
# A rejected upload still leaves the build settled if the step is there: an
# earlier attempt of this job uploaded it and the check for that was missed.
upload() {
  if ! buildkite-agent pipeline upload "$1" && ! step_exists; then
    return 1
  fi
  settled=1
}

# run_in_full <why>
#
# Gives the build the real mac-app-build step unless it already has one.
run_in_full() {
  ((settled)) && return 0
  log "mac-app-build runs in full: $1"
  upload "$RUN_PIPELINE"
}

# Every way out of this script comes through here, so a build never ends up
# without a mac-app-build step because this script stopped early.
on_exit() {
  local status=$?
  trap - EXIT TERM INT
  if [[ -n "$decision_pid" ]]; then
    kill "$decision_pid" 2> /dev/null || true
  fi
  [[ -z "$decision_file" ]] || rm -f "$decision_file"
  if ((!settled)); then
    echo "^^^ +++"
    if run_in_full "the decision step stopped (exit status ${status}) before it had chosen"; then
      annotate warning "mac-app-build-decide stopped before it had chosen (exit status ${status}), so mac-app-build runs in full."
      # A signal still ends the job as stopped; anything else has been handled.
      ((status > 128)) || status=0
    else
      log "error: could not upload ${RUN_PIPELINE}; this build has no mac-app-build step"
      ((status != 0)) || status=1
    fi
  fi
  exit "$status"
}
trap on_exit EXIT
# Buildkite stops a job with SIGTERM and kills it a few seconds later. `exit`
# runs on_exit at once because the decision is waited for with `wait`, which a
# trapped signal interrupts.
trap 'exit 143' TERM
trap 'exit 130' INT

echo "--- [mac-app-build-decide] deciding"

if step_exists; then
  log "this build already has a ${STEP_KEY} step, uploaded by an earlier attempt; nothing to do"
  settled=1
  exit 0
fi

# The decision runs `bazel query` against this checkout's bazel server, the one
# the other steps on this agent use, so it must start bazel the way they do:
# same startup options (see bazel-startup-flags.sh), and after releasing a
# server that an earlier job left holding its command lock (see
# bazel-server-lock.sh). A lock that cannot be released would make the query
# wait until it timed out, so that runs the step in full straight away.
# shellcheck source=bazel-startup-flags.sh
source "${steps_dir}/bazel-startup-flags.sh"
# shellcheck source=bazel-server-lock.sh
source "${steps_dir}/bazel-server-lock.sh"
os_type="$(uname -s | tr '[:upper:]' '[:lower:]')"
CI_BAZEL_STARTUP_FLAGS="$(ci_bazel_startup_flags "$os_type")"
export CI_BAZEL_STARTUP_FLAGS
# shellcheck disable=SC2086 # CI_BAZEL_STARTUP_FLAGS is a word list by design.
if ! ci_bazel_release_stale_lock "$(ci_bazel_startup_rc "$os_type")" "$(pwd -P)" $CI_BAZEL_STARTUP_FLAGS; then
  annotate warning "mac-app-build-decide could not decide: this agent's bazel server is held by an earlier command that could not be stopped. mac-app-build runs in full."
  run_in_full "this agent's bazel server is held by an earlier command" || exit 1
  exit 0
fi

decision_file="$(mktemp "${TMPDIR:-/tmp}/mac-app-build-decision.XXXXXX")"
python3 "${steps_dir}/mac_app_build_decision.py" --output "$decision_file" &
decision_pid=$!
decision_status=0
wait "$decision_pid" || decision_status=$?
decision_pid=""

verdict=""
summary=""
detail=""
if ((decision_status == 0)); then
  {
    IFS= read -r verdict
    IFS= read -r summary
    IFS= read -r detail
  } < "$decision_file" || true
fi

case "$verdict" in
  skip)
    log "mac-app-build ${summary}"
    if upload "$SKIPPED_PIPELINE"; then
      annotate info "mac-app-build was ${summary}. The mac-app-build-decide step lists the changed files it compared with Bazel's dependency graph."
      exit 0
    fi
    run_in_full "could not upload ${SKIPPED_PIPELINE}" || exit 1
    ;;
  run)
    run_in_full "${summary#runs in full: }" || exit 1
    ;;
  *)
    echo "^^^ +++"
    annotate warning "mac-app-build-decide could not decide whether this build needs mac-app-build, so it runs in full. ${detail:-The decision exited with status ${decision_status} and gave no verdict.}"
    run_in_full "no decision (${detail:-the decision exited with status ${decision_status}})" || exit 1
    ;;
esac
