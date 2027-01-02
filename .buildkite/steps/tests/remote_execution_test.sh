#!/bin/bash
#
# Tests for .buildkite/steps/remote-execution.sh, the library ci-env.sh uses to
# decide whether a step's bazel actions execute on remote workers.
#
# `nc` and `curl` are stubbed with shell functions: the hermetic test sandbox
# has no network and its PATH does not carry them, and a stub is also what
# lets the test make the endpoint answer or not and see how it was probed.

set -euo pipefail

workspace="${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}"
# shellcheck source=../remote-execution.sh
source "${workspace}/.buildkite/steps/remote-execution.sh"

# Cases not about priority run with the switch off, so they do not depend on
# the default in remote-execution.sh.
CI_REMOTE_EXECUTION_PRIORITY=0

# Production retries for 180s. Tests that are not about the retry window
# fail on the first probe; an unexpected sleep is a bug in those cases.
CI_REMOTE_PROBE_RETRY_WINDOW_SECS=0
_ci_remote_sleep() {
  fail "_ci_remote_sleep called with $1; this test's retry window is 0"
}

failures=0
fail() {
  echo "FAIL: $*" >&2
  failures=$((failures + 1))
}

# expect_equal <expected> <actual> <description>
expect_equal() {
  if [[ "$1" != "$2" ]]; then
    fail "$3: expected '$1', got '$2'"
  fi
}

endpoint="grpc://executor.test:50051"

# ---------------------------------------------------------------------------
# ci_remote_endpoint_host_port: splitting the endpoint for the probe.
# ---------------------------------------------------------------------------

# expect_host_port <expected> <endpoint>
expect_host_port() {
  local actual
  if ! actual="$(ci_remote_endpoint_host_port "$2" 2> /dev/null)"; then
    fail "endpoint '$2': expected '$1', call failed"
    return
  fi
  expect_equal "$1" "$actual" "endpoint '$2'"
}

expect_host_port "executor.test 50051" "$endpoint"
expect_host_port "executor.test 443" "grpcs://executor.test:443"
expect_host_port "100.64.0.7 50051" "grpc://100.64.0.7:50051"
expect_host_port "::1 50051" "grpc://[::1]:50051"

# expect_malformed <endpoint>: fails, prints nothing on stdout, and sets the
# reason without repeating the value (CI logs are public; the endpoint is host
# configuration).
expect_malformed() {
  local stdout
  if ci_remote_endpoint_host_port "$1" > "${TEST_TMPDIR}/endpoint-output"; then
    fail "endpoint '$1': expected failure"
    return
  fi
  stdout="$(cat "${TEST_TMPDIR}/endpoint-output")"
  expect_equal "" "$stdout" "malformed endpoint stdout"
  if [[ "$CI_REMOTE_EXECUTION_REASON" != *"CI_BAZEL_REMOTE_EXECUTOR must have the form"* ]]; then
    fail "endpoint '$1': missing configuration reason"
  fi
  if [[ -n "$1" && "$CI_REMOTE_EXECUTION_REASON" == *"$1"* ]]; then
    fail "endpoint '$1': the reason repeats the endpoint"
  fi
}

expect_malformed "executor.test:50051"
expect_malformed "http://executor.test:50051"
expect_malformed "grpc://executor.test"
expect_malformed "grpc://:50051"
expect_malformed "grpc://executor.test:port"
expect_malformed "grpc://executor.test:50051/instance"
expect_malformed "grpc://executor test:50051"
expect_malformed "grpc://:"

# ---------------------------------------------------------------------------
# ci_remote_execution_decide: the four conditions.
# ---------------------------------------------------------------------------

nc_calls="${TEST_TMPDIR:?}/nc-calls"
nc_status=0
nc_seq="${TEST_TMPDIR:?}/nc-seq"
: > "$nc_seq"
nc() {
  printf '%s\n' "$*" >> "$nc_calls"
  local st="$nc_status"
  if [[ -s "$nc_seq" ]]; then
    st="$(head -n 1 "$nc_seq")"
    tail -n +2 "$nc_seq" > "${nc_seq}.next"
    mv "${nc_seq}.next" "$nc_seq"
  fi
  return "$st"
}

# The status request. curl_http is the HTTP status the endpoint answers with;
# 000 is what curl prints when nothing answered. A timeout is curl exit 28;
# curl_fail_exit overrides that for other failures (reset, TLS, …).
curl_calls="${TEST_TMPDIR:?}/curl-calls"
curl_http=200
curl_fail_exit=""
# curl_seq is a file of answers, one per request, consumed first; it works
# across the command substitutions the watchdog loops run probes in. Once it
# is empty, curl_http applies.
curl_seq="${TEST_TMPDIR:?}/curl-seq"
: > "$curl_seq"
curl() {
  printf '%s\n' "$*" >> "$curl_calls"
  local answer="$curl_http"
  if [[ -s "$curl_seq" ]]; then
    answer="$(head -n 1 "$curl_seq")"
    tail -n +2 "$curl_seq" > "${curl_seq}.next"
    mv "${curl_seq}.next" "$curl_seq"
  fi
  printf '%s' "$answer"
  if [[ -n "$curl_fail_exit" ]]; then
    return "$curl_fail_exit"
  fi
  if [[ "$answer" == "000" ]]; then
    return 28
  fi
  return 0
}

# decide <os_type> <allowed> <endpoint> <nc_status> [<arch>]: runs the decision
# in this shell (it reports through globals) with a clean slate and the given
# inputs. <arch> defaults to the architecture of each platform's agents.
decide() {
  local arch="${5:-}"
  if [[ -z "$arch" ]]; then
    case "$1" in
      darwin) arch=arm64 ;;
      *) arch=x86_64 ;;
    esac
  fi
  : > "$nc_calls"
  : > "$curl_calls"
  nc_status="$4"
  CI_REMOTE_EXECUTION_ALLOWED="$2"
  CI_BAZEL_REMOTE_EXECUTOR="$3"
  CI_REMOTE_EXECUTION="stale"
  CI_REMOTE_BAZEL_FLAGS="stale"
  CI_BAZEL_VERIFY_ONLY_FLAGS="stale"
  ci_remote_execution_decide "$1" "$arch" 2> /dev/null
}

# expect_local <description>: off, no flags of any kind. Used for a step
# that has not opted in.
expect_local() {
  expect_equal "off" "$CI_REMOTE_EXECUTION" "$1: CI_REMOTE_EXECUTION"
  expect_equal "" "$CI_REMOTE_BAZEL_FLAGS" "$1: CI_REMOTE_BAZEL_FLAGS"
  expect_equal "" "$CI_BAZEL_VERIFY_ONLY_FLAGS" "$1: CI_BAZEL_VERIFY_ONLY_FLAGS"
  if [[ -z "$CI_REMOTE_EXECUTION_REASON" ]]; then
    fail "$1: no reason given"
  fi
}

# expect_unavailable <description> <reason substring>: decide returned
# non-zero, no flags, and a reason describing the configuration or probe failure.
expect_unavailable() {
  expect_equal "off" "$CI_REMOTE_EXECUTION" "$1: CI_REMOTE_EXECUTION"
  expect_equal "" "$CI_REMOTE_BAZEL_FLAGS" "$1: CI_REMOTE_BAZEL_FLAGS"
  expect_equal "" "$CI_BAZEL_VERIFY_ONLY_FLAGS" "$1: CI_BAZEL_VERIFY_ONLY_FLAGS"
  if [[ "$CI_REMOTE_EXECUTION_REASON" != *"$2"* ]]; then
    fail "$1: expected a reason containing '$2', got '${CI_REMOTE_EXECUTION_REASON}'"
  fi
}

# A step that did not opt in stays on the agent even on a Mac with a working
# endpoint, and the endpoint is not even probed. This is what keeps a step that
# passes credentials to bazel off the workers until its script opts in.
decide darwin 0 "$endpoint" 0 || fail "not opted in: decide failed"
expect_local "not opted in"
expect_equal "" "$(cat "$nc_calls")" "not opted in: endpoint probed"
expect_equal "" "$(cat "$curl_calls")" "not opted in: status requested"

unset CI_REMOTE_EXECUTION_ALLOWED
: > "$nc_calls"
CI_BAZEL_REMOTE_EXECUTOR="$endpoint"
ci_remote_execution_decide darwin arm64 || fail "allowed unset: decide failed"
expect_local "allowed unset"

# Only the exact value 1 opts in.
decide darwin true "$endpoint" 0 || fail "allowed=true: decide failed"
expect_local "allowed=true"

# Opted-in steps require workers and an endpoint; no probe is made when
# the configuration is missing or the platform is unsupported.
for platform in "linux aarch64" "freebsd x86_64" "linux unknown"; do
  os="${platform% *}"
  arch="${platform#* }"
  if decide "$os" 1 "$endpoint" 0 "$arch"; then
    fail "$platform: decide succeeded"
  fi
  expect_unavailable "$platform" "no remote workers"
  expect_equal "" "$(cat "$nc_calls")" "$platform: endpoint probed"
done
CI_REMOTE_EXECUTION_ALLOWED=1
if ci_remote_execution_decide linux; then
  fail "linux, no arch: decide succeeded"
fi
expect_unavailable "linux, no arch" "no remote workers"
if decide darwin 1 "" 0; then
  fail "no endpoint: decide succeeded"
fi
expect_unavailable "no endpoint" "does not set CI_BAZEL_REMOTE_EXECUTOR"
unset CI_BAZEL_REMOTE_EXECUTOR
if ci_remote_execution_decide darwin arm64; then
  fail "endpoint unset: decide succeeded"
fi
expect_unavailable "endpoint unset" "does not set CI_BAZEL_REMOTE_EXECUTOR"

# All four conditions hold.
decide darwin 1 "$endpoint" 0 || fail "remote: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "remote: CI_REMOTE_EXECUTION"
expect_equal \
  "--config=ci-remote --remote_executor=${endpoint} --remote_cache=${endpoint}" \
  "$CI_REMOTE_BAZEL_FLAGS" "remote: CI_REMOTE_BAZEL_FLAGS"
expect_equal "--remote_download_minimal" "$CI_BAZEL_VERIFY_ONLY_FLAGS" "remote: CI_BAZEL_VERIFY_ONLY_FLAGS"
expect_equal "-z -G ${CI_REMOTE_PROBE_TIMEOUT_SECS} executor.test 50051" "$(cat "$nc_calls")" "remote: probe command"
expect_equal \
  "--silent --output /dev/null --max-time ${CI_REMOTE_STATUS_TIMEOUT_SECS} --write-out %{http_code} http://executor.test:50051/status" \
  "$(cat "$curl_calls")" "remote: status request"

# The endpoint does not answer: the step fails, and nothing is asked of an
# endpoint that did not even accept a connection.
if decide darwin 1 "$endpoint" 1; then
  fail "unreachable: decide succeeded"
fi
expect_unavailable "unreachable" "did not accept a connection"
expect_equal "" "$(cat "$curl_calls")" "unreachable: status requested"
if [[ "$CI_REMOTE_EXECUTION_REASON" != *"executor.test port 50051"* ]]; then
  fail "unreachable: the reason does not name the executor: ${CI_REMOTE_EXECUTION_REASON}"
fi

# The endpoint accepts a connection and then says nothing (curl exit 28).
# That is a process that has stopped answering, and a bazel command sent to
# it would wait without a per-RPC deadline, so the step fails.
curl_http=000
if decide darwin 1 "$endpoint" 0; then
  fail "silent: decide succeeded"
fi
expect_unavailable "silent" "did not answer a status request"
if decide linux 1 "$endpoint" 0; then
  fail "linux silent: decide succeeded"
fi
expect_unavailable "linux silent" "did not answer a status request"

# The endpoint answers that a store has failed or stalled.
curl_http=503
if decide darwin 1 "$endpoint" 0; then
  fail "unhealthy: decide succeeded"
fi
expect_unavailable "unhealthy" "503"

# An endpoint that answers but serves no status page on this port (an executor
# set up before the page was put there) is used as before: an answer of any
# other kind proves the process is serving, and nothing more can be asked.
curl_http=404
decide darwin 1 "$endpoint" 0 || fail "no status page: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "no status page: CI_REMOTE_EXECUTION"

# A probe that fails for any reason other than a timeout (reset, empty reply,
# TLS, HTTP/2-only listener) is treated the same way. Today's 1.6.6 hubs have
# no status page on the client port; only curl exit 28 means the process
# accepted a connection and then said nothing.
curl_http=000
curl_fail_exit=52
decide darwin 1 "$endpoint" 0 || fail "curl 52: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "curl 52: CI_REMOTE_EXECUTION"
if [[ "$CI_REMOTE_EXECUTION_REASON" != *"curl exit 52"* ]]; then
  fail "curl 52: the reason does not name the curl exit: ${CI_REMOTE_EXECUTION_REASON}"
fi
curl_fail_exit=35
decide darwin 1 "$endpoint" 0 || fail "curl 35: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "curl 35: CI_REMOTE_EXECUTION"
curl_fail_exit=""
curl_http=200

# So is any endpoint on an agent that has no curl: the connection is then all
# there is to go on, as it was before the status request existed.
command() {
  if [[ "$1" == "-v" && "$2" == "curl" ]]; then
    return 1
  fi
  builtin command "$@"
}
curl_http=000
decide darwin 1 "$endpoint" 0 || fail "no curl: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "no curl: CI_REMOTE_EXECUTION"
expect_equal "" "$(cat "$curl_calls")" "no curl: curl was run"
unset -f command
curl_http=200

# The URL of the status request: https for a TLS endpoint, and an IPv6 literal
# bracketed again (it is bare for nc).
: > "$curl_calls"
expect_equal "200" "$(ci_remote_endpoint_status "grpcs://executor.test:443" "executor.test" 443)" "status of a TLS endpoint"
expect_equal "200" "$(ci_remote_endpoint_status "grpc://[::1]:50051" "::1" 50051)" "status of an IPv6 endpoint"
expect_equal \
  "https://executor.test:443/status http://[::1]:50051/status" \
  "$(awk '{ print $NF }' "$curl_calls" | tr '\n' ' ' | sed 's/ $//')" "status request URLs"
curl_http=000
expect_equal "timeout" "$(ci_remote_endpoint_status "$endpoint" "executor.test" 50051)" "status timeout"
curl_fail_exit=56
expect_equal "curl:56" "$(ci_remote_endpoint_status "$endpoint" "executor.test" 50051)" "status curl 56"
curl_fail_exit=""
curl_http=200

# A Linux x86-64 agent: the Linux config, and the probe uses the connect
# timeout flag of the Linux nc. Everything else is the same decision.
decide linux 1 "$endpoint" 0 || fail "linux remote: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "linux remote: CI_REMOTE_EXECUTION"
expect_equal \
  "--config=ci-remote-linux --remote_executor=${endpoint} --remote_cache=${endpoint}" \
  "$CI_REMOTE_BAZEL_FLAGS" "linux remote: CI_REMOTE_BAZEL_FLAGS"
expect_equal "--remote_download_minimal" "$CI_BAZEL_VERIFY_ONLY_FLAGS" "linux remote: CI_BAZEL_VERIFY_ONLY_FLAGS"
expect_equal "-z -w ${CI_REMOTE_PROBE_TIMEOUT_SECS} executor.test 50051" "$(cat "$nc_calls")" "linux remote: probe command"
if [[ "$CI_REMOTE_EXECUTION_REASON" != *"Linux workers"* ]]; then
  fail "linux remote: the reason does not name the Linux workers: ${CI_REMOTE_EXECUTION_REASON}"
fi

if decide linux 1 "$endpoint" 1; then
  fail "linux unreachable: decide succeeded"
fi
expect_unavailable "linux unreachable" "did not accept a connection"

if decide linux 1 "" 0; then
  fail "linux, no endpoint: decide succeeded"
fi
expect_unavailable "linux, no endpoint" "does not set CI_BAZEL_REMOTE_EXECUTOR"

decide linux 0 "$endpoint" 0 || fail "linux, not opted in: decide failed"
expect_local "linux, not opted in"
expect_equal "" "$(cat "$nc_calls")" "linux, not opted in: endpoint probed"

# A malformed endpoint is an error, not a quiet local build.
if decide darwin 1 "executor.test:50051" 0; then
  fail "malformed endpoint: decide succeeded"
fi
expect_unavailable "malformed endpoint" "CI_BAZEL_REMOTE_EXECUTOR must have the form"

# ---------------------------------------------------------------------------
# Retry window: an unreachable or unhealthy executor is retried with backoff
# and then fails the step. A probe that succeeds inside the window yields
# remote flags. Sleep is stubbed; a fake clock advances by the sleep argument.
# ---------------------------------------------------------------------------

sleep_calls="${TEST_TMPDIR:?}/sleep-calls"
retry_now=0
retry_sleep() {
  printf '%s\n' "$1" >> "$sleep_calls"
  retry_now=$((retry_now + $1))
}
retry_clock() {
  printf '%s\n' "$retry_now"
}

with_retry_window() {
  CI_REMOTE_PROBE_RETRY_WINDOW_SECS="$1"
  CI_REMOTE_PROBE_RETRY_INITIAL_SECS=5
  CI_REMOTE_PROBE_RETRY_MAX_SECS=30
  retry_now=1000
  : > "$sleep_calls"
  _ci_remote_sleep() { retry_sleep "$1"; }
  _ci_remote_now() { retry_clock; }
}

restore_no_retry() {
  CI_REMOTE_PROBE_RETRY_WINDOW_SECS=0
  _ci_remote_sleep() {
    fail "_ci_remote_sleep called with $1; this test's retry window is 0"
  }
  _ci_remote_now() {
    date +%s
  }
}

# First probe fails, second succeeds: a hub restart that finishes inside the
# window. The step executes remotely.
with_retry_window 180
printf '%s\n' 1 0 > "$nc_seq"
curl_http=200
decide darwin 1 "$endpoint" 1 || fail "retry then ready: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "retry then ready: CI_REMOTE_EXECUTION"
expect_equal \
  "--config=ci-remote --remote_executor=${endpoint} --remote_cache=${endpoint}" \
  "$CI_REMOTE_BAZEL_FLAGS" "retry then ready: CI_REMOTE_BAZEL_FLAGS"
expect_equal "5" "$(cat "$sleep_calls")" "retry then ready: backoff"
restore_no_retry
: > "$nc_seq"

# Always unreachable: the window is exhausted, decide fails, no bazel flags,
# and the step never proceeds to a local build.
with_retry_window 20
: > "$nc_seq"
if decide darwin 1 "$endpoint" 1; then
  fail "retry exhausted: decide succeeded"
fi
expect_unavailable "retry exhausted" "did not accept a connection"
if [[ -z "$(cat "$sleep_calls")" ]]; then
  fail "retry exhausted: the probe was not retried"
fi
if [[ "$CI_REMOTE_EXECUTION_REASON" != *"20s retry window"* ]]; then
  fail "retry exhausted: the reason does not name the window: ${CI_REMOTE_EXECUTION_REASON}"
fi
restore_no_retry

# A silent hub that stays silent through the window also fails the step.
with_retry_window 20
curl_http=000
if decide darwin 1 "$endpoint" 0; then
  fail "retry silent: decide succeeded"
fi
expect_unavailable "retry silent" "did not answer a status request"
restore_no_retry
curl_http=200

# A 503 that recovers inside the window yields remote flags.
with_retry_window 180
printf '%s\n' 503 200 > "$curl_seq"
decide darwin 1 "$endpoint" 0 || fail "retry 503 then 200: decide failed"
expect_equal "on" "$CI_REMOTE_EXECUTION" "retry 503 then 200: CI_REMOTE_EXECUTION"
expect_equal "5" "$(cat "$sleep_calls")" "retry 503 then 200: backoff"
restore_no_retry
: > "$curl_seq"
curl_http=200

# ---------------------------------------------------------------------------
# Remote execution priority: one switch, and a value for each build type.
# ---------------------------------------------------------------------------

# decide_build <os_type> [<variable>=<value>...]: the decision for a build with
# only these Buildkite variables set, whatever this test itself runs under.
# Leaves the priority flag that would be sent, or nothing, in priority_flags.
decide_build() {
  local os="$1" setting flag
  shift
  unset BUILDKITE_GITHUB_EVENT BUILDKITE_BRANCH BUILDKITE_TAG BUILDKITE_PULL_REQUEST BUILDKITE_PIPELINE_DEFAULT_BRANCH BUILDKITE_REPO BUILDKITE_SOURCE
  for setting in "$@"; do
    printf -v "${setting%%=*}" '%s' "${setting#*=}"
  done
  decide "$os" 1 "$endpoint" 0 || fail "$os $*: decide failed"
  priority_flags=""
  for flag in $CI_REMOTE_BAZEL_FLAGS; do
    [[ "$flag" != *priority* ]] || priority_flags="${priority_flags:+$priority_flags }$flag"
  done
}

# expect_priority <value> [<variable>=<value>...]: with the switch on, both
# platforms send exactly this value. With it off, or set to anything but 1,
# they send none, and the other flags are the same.
expect_priority() {
  local value="$1" os off_flags
  shift
  for os in darwin linux; do
    for CI_REMOTE_EXECUTION_PRIORITY in 0 "" true; do
      decide_build "$os" "$@"
      expect_equal "" "$priority_flags" "$os $*: priority with the switch at '$CI_REMOTE_EXECUTION_PRIORITY'"
      off_flags="$CI_REMOTE_BAZEL_FLAGS"
    done
    CI_REMOTE_EXECUTION_PRIORITY=1
    decide_build "$os" "$@"
    expect_equal "--remote_execution_priority=${value}" "$priority_flags" "$os $*: priority with the switch on"
    expect_equal "${off_flags} ${priority_flags}" "$CI_REMOTE_BAZEL_FLAGS" "$os $*: the other flags"
    [[ "$CI_REMOTE_EXECUTION_REASON" == *"priority ${value} "* ]] || fail "$os $*: the log line does not name the priority"
  done
  CI_REMOTE_EXECUTION_PRIORITY=0
}

# Merge queue builds first.
expect_priority 20 BUILDKITE_GITHUB_EVENT=merge_group BUILDKITE_BRANCH=gh-readonly-queue/main/pr-7-abc BUILDKITE_PULL_REQUEST=false
expect_priority 20 BUILDKITE_GITHUB_EVENT=merge_group BUILDKITE_BRANCH=any-name BUILDKITE_PULL_REQUEST=7
expect_priority 20 BUILDKITE_BRANCH=gh-readonly-queue/main/pr-7-abc BUILDKITE_PULL_REQUEST=false
expect_priority 20 BUILDKITE_BRANCH=trunk-merge/pr-7/abc BUILDKITE_PULL_REQUEST=false
expect_priority 20 BUILDKITE_BRANCH=trunk-merge/pr-7/abc BUILDKITE_PULL_REQUEST=8

# Then main and releases.
expect_priority 10 BUILDKITE_BRANCH=main BUILDKITE_PULL_REQUEST=false
expect_priority 10 BUILDKITE_BRANCH=trunk BUILDKITE_PIPELINE_DEFAULT_BRANCH=trunk BUILDKITE_PULL_REQUEST=false
expect_priority 10 BUILDKITE_BRANCH=release-1.2 BUILDKITE_PULL_REQUEST=false
expect_priority 10 BUILDKITE_BRANCH=v1.2 BUILDKITE_TAG=v1.2 BUILDKITE_PULL_REQUEST=false

# Then pull requests: also one from a branch called main, and a branch whose
# pull request does not exist yet, or a build that says nothing about itself.
expect_priority 5 BUILDKITE_GITHUB_EVENT=pull_request BUILDKITE_BRANCH=my-feature BUILDKITE_PULL_REQUEST=7
expect_priority 5 BUILDKITE_BRANCH=main BUILDKITE_PULL_REQUEST=7
expect_priority 5 BUILDKITE_BRANCH=release-next BUILDKITE_PULL_REQUEST=7
expect_priority 5 BUILDKITE_BRANCH=my-feature BUILDKITE_PULL_REQUEST=false
expect_priority 5

# The cases above assign the switch after the script was sourced. These set it,
# or leave it unset, before sourcing, as an agent's environment would.

# expect_sourced_priority <value, or "" for no flag> <environment value, or
# "unset"> [<variable>=<value>...]: both platforms, remote execution on.
expect_sourced_priority() {
  local expected="" environment="$2" os actual
  [[ -z "$1" ]] || expected="--remote_execution_priority=$1"
  shift 2
  for os in darwin linux; do
    actual="$(
      if [[ "$environment" == "unset" ]]; then
        unset CI_REMOTE_EXECUTION_PRIORITY
      else
        CI_REMOTE_EXECUTION_PRIORITY="$environment"
      fi
      source "${workspace}/.buildkite/steps/remote-execution.sh"
      decide_build "$os" "$@"
      printf '%s %s' "$CI_REMOTE_EXECUTION" "$priority_flags"
    )"
    expect_equal "on ${expected}" "$actual" "$os $*: sourced with the switch ${environment} in the environment"
  done
}

merge_queue_build=(BUILDKITE_GITHUB_EVENT=merge_group BUILDKITE_BRANCH=any-name BUILDKITE_PULL_REQUEST=7)

# On by default.
expect_sourced_priority 20 unset "${merge_queue_build[@]}"
expect_sourced_priority 10 unset BUILDKITE_BRANCH=main BUILDKITE_PULL_REQUEST=false
expect_sourced_priority 10 unset BUILDKITE_BRANCH=release-1.2 BUILDKITE_PULL_REQUEST=false
expect_sourced_priority 5 unset BUILDKITE_BRANCH=my-feature BUILDKITE_PULL_REQUEST=7

# 0 in the environment turns it off.
expect_sourced_priority "" 0 "${merge_queue_build[@]}"
expect_sourced_priority "" 0 BUILDKITE_BRANCH=main BUILDKITE_PULL_REQUEST=false
expect_sourced_priority "" 0 BUILDKITE_BRANCH=my-feature BUILDKITE_PULL_REQUEST=7

# The switch does not send anything for a step that stays on the agent.
CI_REMOTE_EXECUTION_PRIORITY=1
decide linux 0 "$endpoint" 0 || fail "priority on, not opted in: decide failed"
expect_local "priority on, not opted in"
CI_REMOTE_EXECUTION_PRIORITY=0

# ---------------------------------------------------------------------------
# Merge-requested PR priority: live `gh api` label check when step starts.
# ---------------------------------------------------------------------------

fake_gh_bin="${TEST_TMPDIR:?}/fake-gh-bin"
gh_calls="${TEST_TMPDIR:?}/gh-calls"
mkdir -p "$fake_gh_bin"
printf '%s\n' \
  '#!/bin/bash' \
  'printf '\''%s\n'\'' "$*" >> "${GH_CALLS_FILE}"' \
  'if [[ -n "${GH_STUB_STDERR:-}" ]]; then printf '\''%s\n'\'' "${GH_STUB_STDERR}" >&2; fi' \
  'if [[ "${GH_STUB_EXIT:-0}" -ne 0 ]]; then exit "${GH_STUB_EXIT}"; fi' \
  'if [[ -n "${GH_STUB_LABELS:-}" ]]; then printf '\''%s\n'\'' "${GH_STUB_LABELS}"; fi' \
  > "${fake_gh_bin}/gh"
chmod +x "${fake_gh_bin}/gh"

# decide_label_build <os> <expected_priority> <expected_type> <stderr_substr_or_empty> <env_var=val...>
decide_label_build() {
  local os="$1" expected_priority="$2" expected_type="$3" expect_stderr="$4" stderr_file flag
  shift 4
  stderr_file="${TEST_TMPDIR:?}/label-stderr"
  : > "$gh_calls"
  : > "$stderr_file"
  unset BUILDKITE_GITHUB_EVENT BUILDKITE_BRANCH BUILDKITE_TAG BUILDKITE_PULL_REQUEST BUILDKITE_PIPELINE_DEFAULT_BRANCH BUILDKITE_REPO BUILDKITE_SOURCE
  local setting
  for setting in "$@"; do
    printf -v "${setting%%=*}" '%s' "${setting#*=}"
  done
  CI_REMOTE_EXECUTION_PRIORITY=1
  CI_REMOTE_EXECUTION_ALLOWED=1
  CI_BAZEL_REMOTE_EXECUTOR="$endpoint"
  nc_status=0
  curl_http=200
  local arch=x86_64
  [[ "$os" != darwin ]] || arch=arm64
  GH_CALLS_FILE="$gh_calls" PATH="${fake_gh_bin}:${PATH}" \
    ci_remote_execution_decide "$os" "$arch" 2> "$stderr_file" \
    || fail "$os label test ($expected_type): decide failed"
  priority_flags=""
  for flag in $CI_REMOTE_BAZEL_FLAGS; do
    [[ "$flag" != *priority* ]] || priority_flags="${priority_flags:+$priority_flags }$flag"
  done
  expect_equal "--remote_execution_priority=${expected_priority}" "$priority_flags" \
    "$os label test ($expected_type): priority"
  if [[ "$CI_REMOTE_EXECUTION_REASON" != *"priority ${expected_priority} (${expected_type} build)"* ]]; then
    fail "$os label test: expected reason naming priority ${expected_priority} (${expected_type} build), got '${CI_REMOTE_EXECUTION_REASON}'"
  fi
  if [[ -n "$expect_stderr" ]]; then
    if ! grep -q "$expect_stderr" "$stderr_file"; then
      fail "$os label test: expected stderr containing '${expect_stderr}', got '$(cat "$stderr_file")'"
    fi
  elif [[ -s "$stderr_file" ]]; then
    fail "$os label test ($expected_type): unexpected stderr '$(cat "$stderr_file")'"
  fi
}

pr_label_vars=(
  BUILDKITE_GITHUB_EVENT=pull_request
  BUILDKITE_BRANCH=my-feature
  BUILDKITE_PULL_REQUEST=42
  BUILDKITE_REPO=https://github.com/spinyfin/mono.git
)

for os in darwin linux; do
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="high-priority" \
    decide_label_build "$os" 15 pull-request-high "" "${pr_label_vars[@]}"
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="critical-priority" \
    decide_label_build "$os" 30 pull-request-critical "" "${pr_label_vars[@]}"
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS=$'critical-priority\nmerge-requested' \
    decide_label_build "$os" 30 pull-request-critical "" "${pr_label_vars[@]}"
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS=$'critical-priority\nhigh-priority' \
    decide_label_build "$os" 30 pull-request-critical "" "${pr_label_vars[@]}"
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS=$'high-priority\nmerge-requested' \
    decide_label_build "$os" 20 pull-request-merge-requested "" "${pr_label_vars[@]}"
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS=$'critical-priority\nmerge-requested\nhigh-priority' \
    decide_label_build "$os" 30 pull-request-critical "" "${pr_label_vars[@]}"
  expect_equal "api repos/spinyfin/mono/issues/42/labels?per_page=100 --jq .[].name" \
    "$(cat "$gh_calls")" "$os combined priorities: one gh call"
  # Marked PR -> priority 20, own build type name.
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS=$'bug\nmerge-requested\nenhancement' \
    decide_label_build "$os" 20 pull-request-merge-requested "" "${pr_label_vars[@]}"
  expect_equal "api repos/spinyfin/mono/issues/42/labels?per_page=100 --jq .[].name" \
    "$(cat "$gh_calls")" "$os marked PR: gh call"

  # Marked PR with SSH remote URL.
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="merge-requested" \
    decide_label_build "$os" 20 pull-request-merge-requested "" \
    BUILDKITE_GITHUB_EVENT=pull_request BUILDKITE_BRANCH=my-feature BUILDKITE_PULL_REQUEST=99 \
    BUILDKITE_REPO=git@github.com:spinyfin/mono.git

  # Unmarked PR (empty labels, and lookalike labels) -> priority 5, no warning.
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="" \
    decide_label_build "$os" 5 pull-request "" "${pr_label_vars[@]}"
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS=$'merge-requested-old\nnot-merge-requested' \
    decide_label_build "$os" 5 pull-request "" "${pr_label_vars[@]}"

  # Unreadable PR: gh exits non-zero, times out (exit 124), bad repo -> priority 5 + log, never fails.
  GH_STUB_EXIT=1 GH_STUB_STDERR="HTTP 502" GH_STUB_LABELS="" \
    decide_label_build "$os" 5 pull-request "could not read labels for PR #42" "${pr_label_vars[@]}"
  GH_STUB_EXIT=124 GH_STUB_STDERR="" GH_STUB_LABELS="" \
    decide_label_build "$os" 5 pull-request "timed out" "${pr_label_vars[@]}"
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="merge-requested" \
    decide_label_build "$os" 5 pull-request "could not determine GitHub repository" \
    BUILDKITE_GITHUB_EVENT=pull_request BUILDKITE_BRANCH=my-feature BUILDKITE_PULL_REQUEST=42 \
    BUILDKITE_REPO=not-a-github-url

  # Builds that must NOT consult GitHub labels and must keep their priority.
  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="merge-requested" \
    decide_label_build "$os" 20 merge-queue "" \
    BUILDKITE_GITHUB_EVENT=merge_group BUILDKITE_BRANCH=gh-readonly-queue/main/pr-42 BUILDKITE_PULL_REQUEST=42 \
    BUILDKITE_REPO=https://github.com/spinyfin/mono.git
  expect_equal "" "$(cat "$gh_calls")" "$os merge-queue: must not call gh"

  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="merge-requested" \
    decide_label_build "$os" 10 main-or-release "" \
    BUILDKITE_BRANCH=main BUILDKITE_PULL_REQUEST=false \
    BUILDKITE_REPO=https://github.com/spinyfin/mono.git
  expect_equal "" "$(cat "$gh_calls")" "$os main: must not call gh"

  GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="merge-requested" \
    decide_label_build "$os" 5 pull-request "" \
    BUILDKITE_BRANCH=my-feature BUILDKITE_PULL_REQUEST=false \
    BUILDKITE_REPO=https://github.com/spinyfin/mono.git
  expect_equal "" "$(cat "$gh_calls")" "$os branch without PR: must not call gh"

  for src in ui api schedule; do
    GH_STUB_EXIT=0 GH_STUB_STDERR="" GH_STUB_LABELS="merge-requested" \
      decide_label_build "$os" 5 pull-request "" \
      "${pr_label_vars[@]}" BUILDKITE_SOURCE="$src"
    expect_equal "" "$(cat "$gh_calls")" "$os source=${src}: must not call gh"
  done
done

# Missing `gh` binary: falls back to priority 5 and logs without failing.
CI_REMOTE_EXECUTION_PRIORITY=1
CI_REMOTE_EXECUTION_ALLOWED=1
CI_BAZEL_REMOTE_EXECUTOR="$endpoint"
BUILDKITE_GITHUB_EVENT=pull_request
BUILDKITE_BRANCH=my-feature
BUILDKITE_PULL_REQUEST=42
BUILDKITE_REPO=https://github.com/spinyfin/mono.git
unset BUILDKITE_SOURCE
# Use bare ci_remote_pr_has_label with command() override to hide gh hermetically.
command() {
  if [[ "$1" == "-v" && "$2" == "gh" ]]; then
    return 1
  fi
  builtin command "$@"
}
if ci_remote_pr_has_label 42 merge-requested; then
  fail "missing gh: expected unreadable return 1"
fi
unset -f command
expect_equal "gh is not installed" "$CI_REMOTE_LABEL_CHECK_ERROR" "missing gh error reason"
CI_REMOTE_EXECUTION_PRIORITY=0

# ci_remote_build_type stays pure (never calls gh even for a marked PR).
: > "$gh_calls"
BUILDKITE_PULL_REQUEST=42
BUILDKITE_BRANCH=my-feature
BUILDKITE_REPO=https://github.com/spinyfin/mono.git
expect_equal "pull-request" "$(GH_CALLS_FILE="$gh_calls" PATH="${fake_gh_bin}:${PATH}" ci_remote_build_type)" \
  "ci_remote_build_type stays pure"
expect_equal "" "$(cat "$gh_calls")" "ci_remote_build_type must not call gh"

# A requested build. The rc files alone decide what a developer's or agent's
# command sends: nothing, unless it passes --config=requested.
rc_lines() {
  grep -hvE '^[[:space:]]*#' "${workspace}/.bazelrc" "${workspace}/.ci.bazelrc" | grep -E -- "$1" || true
}
priority_lines="$(rc_lines '--remote_execution_priority')"
expect_equal "build:requested --remote_execution_priority=40" "$priority_lines" \
  "the only rc line that sends a priority"
expect_equal "" "$(rc_lines '--config[= ]requested([[:space:]]|$)')" "rc lines that select the requested config"

# 30 stays free for a broken-main fix, between a requested build and every
# level CI sends; a pull request build still beats one that sends nothing.
requested_priority="${priority_lines##*=}"
((requested_priority > CI_REMOTE_PRIORITY_BROKEN_MAIN_FIX &&
  CI_REMOTE_PRIORITY_BROKEN_MAIN_FIX > CI_REMOTE_PRIORITY_MERGE_QUEUE &&
  CI_REMOTE_PRIORITY_MERGE_QUEUE > CI_REMOTE_PRIORITY_MAIN_OR_RELEASE &&
  CI_REMOTE_PRIORITY_MAIN_OR_RELEASE > CI_REMOTE_PRIORITY_PULL_REQUEST &&
  CI_REMOTE_PRIORITY_PULL_REQUEST > 0)) || fail "the priority levels are out of order"

# ---------------------------------------------------------------------------
# ci_remote_failure_reason: telling an executor that failed from an action
# that failed. The first and the last two of the five executor failures are
# what Bazel 9.1.0 printed against NativeLink 1.8.6; the two between are
# NativeLink 1.8.6's messages as its source formats them.
# ---------------------------------------------------------------------------

# expect_failure_reason <expected substring, or "" for none> <log text>
expect_failure_reason() {
  local log reason
  log="$(mktemp "${TEST_TMPDIR:?}/bazel-log.XXXXXX")"
  printf '%s\n' "$2" > "$log"
  if reason="$(ci_remote_failure_reason "$log")"; then
    if [[ -z "$1" ]]; then
      fail "a log that shows no executor failure was given the reason '${reason}': $2"
    elif [[ "$reason" != *"$1"* ]]; then
      fail "expected a reason containing '$1', got '${reason}'"
    fi
  elif [[ -n "$1" ]]; then
    fail "no reason for a log that shows an executor failure: $2"
  fi
}

expect_failure_reason "no worker that could run an action" \
  "ERROR: BUILD.bazel:10:8: Executing genrule //:slow failed: (Exit 34): Remote Execution Failure:
Failed Precondition: Action cannot be scheduled, no worker is connected to the scheduler. No capable worker has been connected for 120s."
expect_failure_reason "lost its worker" \
  "Failed Precondition: The worker running this action was lost 7 times, more than max_worker_loss_retries (6); the action is likely what takes the worker down (OOM-killed pod, eviction). Give it a memory reservation or raise the pool's memory limit before retrying. for operation_id: 0eae26f4, maybe_worker_id: None"
expect_failure_reason "retried an action until it gave up" \
  "Failed Precondition: Job cancelled because it attempted to execute too many times 4 > 3 times for operation_id: 0eae26f4, maybe_worker_id: None"
expect_failure_reason "connection to the remote executor failed" \
  "ERROR: BUILD.bazel:10:8: Executing genrule //:slow failed: (Exit 34): UNAVAILABLE: io exception"
expect_failure_reason "did not answer when the build started" \
  "ERROR: BUILD.bazel:4:8: Executing genrule //:quick failed: Failed to query remote execution capabilities: DEADLINE_EXCEEDED: CallOptions deadline exceeded after 59.999937875s. Name resolution delay 0.000000000 seconds. [closed=[], open=[[buffered_nanos=60000624500, waiting_for_connection]]]"
# An action that ran on a worker and failed, a test that failed, and a test
# that timed out are the change's own business.
expect_failure_reason "" \
  "ERROR: BUILD.bazel:10:8: Compiling Rust rlib engine failed: (Exit 1): process_wrapper failed: error executing Rustc command"
expect_failure_reason "" "//tools/boss/engine:engine_lib_test FAILED in 12.3s"
expect_failure_reason "" "//tools/boss/engine:engine_lib_test TIMEOUT in 300.1s"
if ci_remote_failure_reason "${TEST_TMPDIR}/no-such-log" > /dev/null; then
  fail "a missing log was given a reason"
fi

# ---------------------------------------------------------------------------
# Status watchdog: the same probe as the start-of-step retry, repeated
# while bazel runs. A silent hub (timeout) or a stalled store (503) stops
# the command; other probe failures do not.
# ---------------------------------------------------------------------------

CI_REMOTE_ENDPOINT_HOST_PORT="executor.test 50051"
CI_BAZEL_REMOTE_EXECUTOR="$endpoint"
curl_http=200
curl_fail_exit=""
: > "$curl_calls"
expect_equal "0 200" "$(ci_remote_watchdog_observe "$endpoint" 2)" "watchdog observe: a 200 resets the count"
curl_http=000
expect_equal "3 timeout" "$(ci_remote_watchdog_observe "$endpoint" 2)" "watchdog observe: a silent hub counts as stuck"
reason="$(ci_remote_watchdog_verdict "$endpoint" 7)"
if [[ "$reason" != 8$'\n'*"executor.test port 50051"*"did not answer a status request"* ]]; then
  fail "watchdog verdict: timeout reason was '${reason}'"
fi
curl_http=503
expect_equal "3 503" "$(ci_remote_watchdog_observe "$endpoint" 2)" "watchdog observe: a 503 counts as stuck"
reason="$(ci_remote_watchdog_verdict "$endpoint" 7)"
if [[ "$reason" != 8$'\n'*"status 503"* ]]; then
  fail "watchdog verdict: 503 reason was '${reason}'"
fi
curl_http=000
curl_fail_exit=52
expect_equal "0 curl:52" "$(ci_remote_watchdog_observe "$endpoint" 2)" "watchdog observe: curl 52 resets the count"
curl_fail_exit=""
curl_http=404
expect_equal "0 404" "$(ci_remote_watchdog_observe "$endpoint" 2)" "watchdog observe: HTTP 404 resets the count"
curl_http=200

# A hub we cannot connect to is not stuck: Bazel falls back, and a
# --config=dev-local / off-network build must not be killed.
nc_status=1
: > "$curl_calls"
expect_equal "0 unreachable" "$(ci_remote_watchdog_observe "$endpoint" 2)" "watchdog observe: an unreachable hub resets the count"
expect_equal "" "$(cat "$curl_calls")" "watchdog observe unreachable: curl was run"
nc_status=0

# The loop signals the bazel pid when a tick is stuck. Interval 0 so the
# test does not wait the production 15 s.
CI_REMOTE_WATCHDOG_INTERVAL_SECS=0
sleep 30 &
watch_pid=$!
reason_file="${TEST_TMPDIR:?}/watchdog-reason"
rm -f "$reason_file"
curl_http=000
ci_remote_watchdog_loop "$watch_pid" "$reason_file" "$endpoint"
wait "$watch_pid" 2>/dev/null || true
if kill -0 "$watch_pid" 2>/dev/null; then
  kill -KILL "$watch_pid" 2>/dev/null || true
  fail "watchdog loop: the process was still running after a silent hub"
fi
if [[ ! -s "$reason_file" ]] || ! grep -q "did not answer a status request" "$reason_file"; then
  fail "watchdog loop: missing reason file: $(cat "$reason_file" 2>/dev/null)"
fi
curl_http=200

# Consecutive rule: one bad tick (503 or timeout) does not stop a command.
# Only CI_REMOTE_WATCHDOG_CONSECUTIVE_BAD in a row does, and any other answer
# resets the run.
CI_REMOTE_WATCHDOG_INTERVAL_SECS=0
CI_REMOTE_WATCHDOG_CONSECUTIVE_BAD=3

# verdict_run <bad so far> <codes...>: one counted probe per code; prints the
# final count, and "STOP" if a reason was produced on any step.
verdict_run() {
  local bad="$1" code out stopped=""
  shift
  : > "$curl_seq"
  printf '%s\n' "$@" > "$curl_seq"
  for code in "$@"; do
    out="$(ci_remote_watchdog_verdict "$endpoint" "$bad" 2> /dev/null)"
    bad="${out%%$'\n'*}"
    [[ "$out" == *$'\n'* ]] && stopped=" STOP"
  done
  echo "${bad}${stopped}"
}
expect_equal "1" "$(verdict_run 0 503)" "consecutive: one 503"
expect_equal "2" "$(verdict_run 0 503 503)" "consecutive: N-1 503s"
expect_equal "0" "$(verdict_run 0 503 503 200)" "consecutive: 503s then 200 resets"
expect_equal "3 STOP" "$(verdict_run 0 503 503 503)" "consecutive: N 503s stop"
expect_equal "3 STOP" "$(verdict_run 0 000 000 000)" "consecutive: N timeouts stop"
expect_equal "3 STOP" "$(verdict_run 0 503 000 503)" "consecutive: mixed 503 and timeout count together"
expect_equal "1" "$(verdict_run 0 503 503 200 503)" "consecutive: the count restarts after a good tick"
# A non-stuck answer (HTTP 404) also ends the run; an unreachable hub is
# never counted at all.
expect_equal "0" "$(verdict_run 0 503 503 404)" "consecutive: a non-stuck answer resets"
nc_status=1
expect_equal "0" "$(verdict_run 0 503 503 503 503)" "consecutive: an unreachable hub never stops"
nc_status=0
# The stop reason names the run length, and every bad tick is logged.
: > "$curl_seq"
printf '%s\n' 503 > "$curl_seq"
verdict_text="$(ci_remote_watchdog_verdict "$endpoint" 2 2> "${TEST_TMPDIR}/verdict-stderr")"
if [[ "$verdict_text" != *"status 503"*"3 consecutive bad status checks"* ]]; then
  fail "consecutive: stop reason was '${verdict_text}'"
fi
if ! grep -q "bad status check (503), 3 of 3" "${TEST_TMPDIR}/verdict-stderr"; then
  fail "consecutive: bad tick was not logged: $(cat "${TEST_TMPDIR}/verdict-stderr")"
fi

# loop_runs <codes...>: run the step-level loop against a command that
# lives 1 s; prints "stopped" if the loop wrote a reason, else "kept".
loop_runs() {
  local rf="${TEST_TMPDIR}/consecutive-reason" target
  rm -f "$rf"
  printf '%s\n' "$@" > "$curl_seq"
  sleep 1 &
  target=$!
  ci_remote_watchdog_loop "$target" "$rf" "$endpoint" 2> /dev/null
  kill -KILL "$target" 2> /dev/null || true
  wait "$target" 2> /dev/null || true
  if [[ -s "$rf" ]]; then echo stopped; else echo kept; fi
}
expect_equal "kept" "$(loop_runs 503)" "loop: one 503 then 200 does not stop"
expect_equal "kept" "$(loop_runs 503 503)" "loop: N-1 503s then 200 do not stop"
expect_equal "kept" "$(loop_runs 000 000)" "loop: N-1 timeouts then 200 do not stop"
expect_equal "stopped" "$(loop_runs 503 503 503)" "loop: N consecutive 503s stop"
expect_equal "stopped" "$(loop_runs 000 000 000)" "loop: N consecutive timeouts stop"
if ! grep -q "3 consecutive bad status checks" "${TEST_TMPDIR}/consecutive-reason"; then
  fail "loop: reason line was '$(cat "${TEST_TMPDIR}/consecutive-reason")'"
fi
nc_status=1
expect_equal "kept" "$(loop_runs 503 503 503 503)" "loop: an unreachable hub never stops"
nc_status=0
: > "$curl_seq"
unset CI_REMOTE_WATCHDOG_CONSECUTIVE_BAD
expect_equal "8" "$(remote_status_stuck_after "")" "default limit"
expect_equal "8" "$(remote_status_stuck_after "0")" "default limit for 0"
expect_equal "8" "$(remote_status_stuck_after "x")" "default limit for junk"
expect_equal "5" "$(remote_status_stuck_after "5")" "configured limit"
curl_http=200

# SIGTERM diagnostic: the immediate line names the executor with no probe,
# so a silent hub cannot use up Buildkite's cancel grace period. A short
# probe then amends the reason.
CI_BAZEL_REMOTE_EXECUTOR="$endpoint"
CI_REMOTE_ENDPOINT_HOST_PORT="executor.test 50051"
: > "$curl_calls"
msg="$(ci_remote_sigterm_reason_immediate)"
if [[ "$msg" != *"SIGTERM"* ]] || [[ "$msg" != *"executor.test port 50051"* ]]; then
  fail "sigterm immediate: '${msg}'"
fi
expect_equal "" "$(cat "$curl_calls")" "sigterm immediate: curl was run"
curl_http=000
msg="$(ci_remote_sigterm_reason)"
if [[ "$msg" != *"SIGTERM"* ]] || [[ "$msg" != *"executor.test port 50051"* ]] || [[ "$msg" != *"did not answer a status request"* ]]; then
  fail "sigterm reason (timeout): '${msg}'"
fi
if [[ "$msg" != *"within ${CI_REMOTE_SIGTERM_PROBE_TIMEOUT_SECS}s"* ]]; then
  fail "sigterm reason (timeout) must use the short probe budget: '${msg}'"
fi
curl_http=200
msg="$(ci_remote_sigterm_reason)"
if [[ "$msg" != *"SIGTERM"* ]] || [[ "$msg" != *"then returned 200"* ]]; then
  fail "sigterm reason (healthy): '${msg}'"
fi
unset CI_BAZEL_REMOTE_EXECUTOR
unset CI_REMOTE_ENDPOINT_HOST_PORT
msg="$(ci_remote_sigterm_reason_immediate)"
if [[ "$msg" != *"SIGTERM while remote execution was on"* ]] || [[ "$msg" == *"executor.test"* ]]; then
  fail "sigterm immediate (no endpoint): '${msg}'"
fi
CI_BAZEL_REMOTE_EXECUTOR="$endpoint"
CI_REMOTE_ENDPOINT_HOST_PORT="executor.test 50051"
curl_http=200

# Bazel clients started outside the shell wrapper (repobin, checkleft) are
# still signalled. A sibling sleep is not. `ps` is denied in the hermetic
# sandbox, so the process table is a stub the test fills in.
mkdir -p "${TEST_TMPDIR:?}/fake-bin" "${TEST_TMPDIR:?}/ps-rows"
printf '%s\n' '#!/bin/bash' 'trap "exit 0" TERM' 'while true; do sleep 1; done' \
  > "${TEST_TMPDIR}/fake-bin/bazel"
chmod +x "${TEST_TMPDIR}/fake-bin/bazel"
ps() {
  printf '%s %s %s\n' "$$" "$PPID" "$0"
  local row
  for row in "${TEST_TMPDIR}/ps-rows"/*; do
    [[ -e "$row" ]] || continue
    cat "$row"
  done
}
"${TEST_TMPDIR}/fake-bin/bazel" &
fake_bazel=$!
sleep 60 &
fake_other=$!
printf '%s %s %s\n' "$fake_bazel" "$$" "${TEST_TMPDIR}/fake-bin/bazel" \
  > "${TEST_TMPDIR}/ps-rows/bazel"
printf '%s %s %s\n' "$fake_other" "$$" "sleep 60" \
  > "${TEST_TMPDIR}/ps-rows/sleep"
ci_remote_signal_bazel_clients "$$"
wait "$fake_bazel" 2> /dev/null || true
if kill -0 "$fake_bazel" 2> /dev/null; then
  kill -KILL "$fake_bazel" 2> /dev/null || true
  kill -KILL "$fake_other" 2> /dev/null || true
  fail "signal_bazel_clients: the bazel child was still running"
fi
if ! kill -0 "$fake_other" 2> /dev/null; then
  fail "signal_bazel_clients: a non-bazel child was signalled"
fi
kill -KILL "$fake_other" 2> /dev/null || true
wait "$fake_other" 2> /dev/null || true
rm -f "${TEST_TMPDIR}/ps-rows/bazel" "${TEST_TMPDIR}/ps-rows/sleep"

# Step-level loop: a silent hub stops bazel descendants of the root pid.
CI_REMOTE_WATCHDOG_INTERVAL_SECS=0
"${TEST_TMPDIR}/fake-bin/bazel" &
tree_bazel=$!
printf '%s %s %s\n' "$tree_bazel" "$$" "${TEST_TMPDIR}/fake-bin/bazel" \
  > "${TEST_TMPDIR}/ps-rows/bazel"
reason_file="${TEST_TMPDIR:?}/watchdog-tree-reason"
rm -f "$reason_file"
curl_http=000
ci_remote_watchdog_loop_tree "$$" "$reason_file" "$endpoint"
wait "$tree_bazel" 2> /dev/null || true
if kill -0 "$tree_bazel" 2> /dev/null; then
  kill -KILL "$tree_bazel" 2> /dev/null || true
  fail "watchdog loop tree: the bazel child was still running after a silent hub"
fi
if [[ ! -s "$reason_file" ]] || ! grep -q "did not answer a status request" "$reason_file"; then
  fail "watchdog loop tree: missing reason file: $(cat "$reason_file" 2>/dev/null)"
fi
curl_http=200
rm -f "${TEST_TMPDIR}/ps-rows/bazel"
unset -f ps

# The step-level watchdog (covers bazel clients repobin/checkleft launch)
# and the SIGTERM trap live in ci-env.sh; this file holds the functions they
# call. Pin the contracts those call sites depend on.
lib="${workspace}/.buildkite/steps/remote-execution.sh"
if ! grep -q 'ci_remote_watchdog_loop_tree()' "$lib"; then
  fail "remote-execution.sh must define ci_remote_watchdog_loop_tree"
fi
if ! grep -q 'ci_remote_wait_until_ready()' "$lib"; then
  fail "remote-execution.sh must define ci_remote_wait_until_ready"
fi
if ! grep -q 'CI_REMOTE_PROBE_RETRY_WINDOW_SECS="${CI_REMOTE_PROBE_RETRY_WINDOW_SECS:-180}"' "$lib"; then
  fail "start-of-step probe retry window must default to 180s"
fi
if ! grep -q 'CI_REMOTE_SIGTERM_PROBE_TIMEOUT_SECS="${CI_REMOTE_SIGTERM_PROBE_TIMEOUT_SECS:-3}"' "$lib"; then
  fail "SIGTERM probe budget must default to 3s so it fits in Buildkite's cancel grace period"
fi
if ! grep -q 'ci_remote_sigterm_reason_immediate' "$lib"; then
  fail "remote-execution.sh must define ci_remote_sigterm_reason_immediate"
fi
if ! grep -q 'tools/remote-execution/remote-status.sh' "$lib"; then
  fail "remote-execution.sh must source the shared remote-status helper"
fi

# ---------------------------------------------------------------------------
# The real .ci.bazelrc defines the config the flags select.
# ---------------------------------------------------------------------------

real_rc="${workspace}/.ci.bazelrc"
for line in \
  "build:ci --noremote_local_fallback" \
  "build:ci-remote --grpc_keepalive_time=30s" \
  "build:ci-remote --grpc_keepalive_timeout=20s" \
  "build:ci-remote --noremote_local_fallback" \
  "build:ci-remote --remote_cache_compression" \
  "test:ci-remote --config=remote-tests"; do
  if ! grep -qxF -- "$line" "$real_rc"; then
    fail ".ci.bazelrc lacks the line '${line}'"
  fi
done
for line in \
  "build:ci-remote-linux --grpc_keepalive_time=30s" \
  "build:ci-remote-linux --grpc_keepalive_timeout=20s" \
  "build:ci-remote-linux --noremote_local_fallback" \
  "build:ci-remote-linux --remote_cache_compression" \
  "build:ci-remote-linux --remote_default_exec_properties=OSFamily=linux" \
  "test:ci-remote-linux --config=remote-tests"; do
  if ! grep -qxF -- "$line" "$real_rc"; then
    fail ".ci.bazelrc lacks the line '${line}'"
  fi
done
# Neither remote config names a test strategy of its own. Each selects
# `remote-tests`, whose single `remote` strategy linux_policy_source_test pins:
# a strategy line here could add a local fallback, and on Linux a test that
# fell back would run with no sandbox around it at all.
if grep -qE -- "^[a-z]+:ci-remote(-linux)? .*strategy" "$real_rc"; then
  fail ".ci.bazelrc must not name a strategy for ci-remote or ci-remote-linux"
fi
# Neither remote config may change the disk cache: a remote step has to be
# able to read what a step that built on the agent left there.
if grep -qE -- "^[a-z]+:ci-remote(-linux)? .*--disk_cache" "$real_rc"; then
  fail ".ci.bazelrc must not change --disk_cache for ci-remote or ci-remote-linux"
fi
# The endpoint is host configuration and must not be written into the repo.
if grep -qE -- "--remote_(executor|cache)=" "$real_rc"; then
  fail ".ci.bazelrc must not name a remote endpoint"
fi
# CI configs must not re-enable Bazel's per-action local fallback.
if grep -vE '^[[:space:]]*#' "$real_rc" | grep -Fq -- '--remote_local_fallback'; then
  fail ".ci.bazelrc must not pass --remote_local_fallback"
fi

# Reject a local strategy only when it follows remote in the same list.
# Single-strategy local actions remain intentional exceptions.
strategy_has_local_fallback() {
  awk '
    /^[[:space:]]*#/ { next }
    {
      for (i = 2; i <= NF; i++) {
        if ($i ~ /^#/) break
        if ($i !~ /^--(strategy|spawn_strategy)=/) continue
        value = $i
        sub(/^--(strategy|spawn_strategy)=/, "", value)
        sub(/^[^=]*=/, "", value)
        count = split(value, strategies, ",")
        remote = 0
        for (j = 1; j <= count; j++) {
          if (remote && strategies[j] ~ /^(local|sandboxed|standalone|linux-sandbox|processwrapper-sandbox|worker|dynamic)$/)
            found = 1
          if (strategies[j] == "remote") remote = 1
        }
      }
    }
    END { exit !found }
  '
}

# Exercise the predicate with every forbidden successor, both flag forms,
# comments, remote-only execution, and the actual explicitly local rules.
for strategy in local sandboxed standalone linux-sandbox processwrapper-sandbox worker dynamic; do
  for flag in --strategy=TestRunner= --spawn_strategy=; do
    if ! printf '%s\n' "build:ci ${flag}remote,${strategy}" | strategy_has_local_fallback; then
      fail "strategy audit missed remote,${strategy} in ${flag}"
    fi
  done
done
for line in \
  "build:macos --strategy=TestRunner=local" \
  "test:linux --strategy=TestRunner=linux-sandbox" \
  "test:remote-tests --strategy=TestRunner=remote" \
  "# build:ci --spawn_strategy=remote,local"; do
  if printf '%s\n' "$line" | strategy_has_local_fallback; then
    fail "strategy audit rejected an intentional rule: $line"
  fi
done
if strategy_has_local_fallback < "$real_rc"; then
  fail ".ci.bazelrc lists a local strategy after remote"
fi
# Unconditional rules and these configs are reachable from CI. Developer
# configs are deliberately outside the CI policy.
ci_rules="$(awk '
  /^[[:space:]]*#/ { next }
  {
    split($1, selector, ":")
    config = selector[2]
    if (config == "" || config == "ci" || config ~ /^ci-/ ||
        config == "macos" || config == "linux" || config == "remote-tests")
      print
  }
' "${workspace}/.bazelrc")"
if printf '%s\n' "$ci_rules" | strategy_has_local_fallback; then
  fail ".bazelrc CI configs list a local strategy after remote"
fi
for line in \
  "build:macos --strategy=TestRunner=local" \
  "test:linux --strategy=TestRunner=linux-sandbox"; do
  if ! printf '%s\n' "$ci_rules" | grep -qxF -- "$line"; then
    fail "strategy audit must cover the explicit local rule: $line"
  fi
done

# ci-env.sh fails the step when decide fails; it has no local-fallback path.
env_sh="${workspace}/.buildkite/steps/ci-env.sh"
if grep -q 'CI_REMOTE_EXECUTION_FELL_BACK' "$env_sh" "$lib"; then
  fail "CI must not keep a whole-step local-fallback flag"
fi
if grep -q 'built on its agent' "$env_sh"; then
  fail "ci-env.sh must not annotate a local fallback"
fi
if ! grep -q 'could not use remote execution:' "$env_sh"; then
  fail "ci-env.sh must annotate configuration and availability failures neutrally"
fi
# macOS agents run these scripts with /bin/bash 3.2, which treats a single
# quote in a ${var:-default} word as starting a quoted string and fails to
# parse the file. Keep default text in ci-env.sh apostrophe-free. Command
# substitutions such as ${var:-$(tr '[:upper:]' ...)} in remote-execution.sh
# are a different construct and are covered by bash -n.
if grep -E '\$\{[A-Za-z_][A-Za-z0-9_]*:-[^}$(]*'\''[^}]*\}' "$env_sh"; then
  fail "ci-env.sh: apostrophe inside \${var:-default} is not parseable by bash 3.2"
fi
if ! bash -n "$env_sh"; then
  fail "ci-env.sh does not parse under bash -n"
fi
if ! bash -n "$lib"; then
  fail "remote-execution.sh does not parse under bash -n"
fi

if [[ "$failures" -ne 0 ]]; then
  echo "${failures} assertion(s) failed" >&2
  exit 1
fi
echo "ok"
