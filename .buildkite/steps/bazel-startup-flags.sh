#!/bin/bash
# bazel-startup-flags.sh -- the bazel startup options every CI invocation uses.
#
# Sourced by ci-env.sh, by mac-app-build-decide.sh (which runs bazel without
# the rest of ci-env.sh), by nativelink/build-worker.sh when CI_BAZEL_STARTUP_FLAGS
# is set, and by their tests; defines functions only, no side effects.
#
# Why one place: Bazel starts a new server, and leaves the old one running for
# its whole idle time, whenever the startup options differ from those of the
# server already running for the same output base. A step that built its own
# list would leave two servers on the agent, and would discard the first
# one's loaded packages.

# Idle time after which a CI bazel server exits: 5 minutes, for every pipeline
# and OS, so idle servers on shared CI hosts (e.g. 16 GB Macs that also run
# remote-execution workers) release their memory. Builds arrive often enough
# that a longer idle window keeps nearly every server alive permanently. Local
# builds default to 2 hours via `startup --max_idle_secs=7200` in the root
# .bazelrc. CI passes the flag on the command line so it overrides that local
# default; startup options can't be selected via --config.
#
# Disk-cache GC is an idle task scheduled after
# --experimental_disk_cache_gc_idle_delay in .ci.bazelrc (1m). The server
# does not wait for idle tasks when this TTL expires, so that delay must
# stay strictly below this value or GC starts at the same moment the
# server shuts down and never finishes.
CI_BAZEL_MAX_IDLE_SECS=300

# ci_bazel_startup_rc <os_type>
#
# Prints the path, relative to the repository root, of the startup rc file for
# <os_type> (`uname -s` in lower case). The file may not exist.
ci_bazel_startup_rc() {
  printf '.ci.%s.startup.bazelrc\n' "$1"
}

# ci_bazel_startup_flags <os_type>
#
# Prints the startup options as one space-separated line: the idle time and,
# when the OS has a startup rc file in the current directory, that file.
ci_bazel_startup_flags() {
  local rc flags="--max_idle_secs=${CI_BAZEL_MAX_IDLE_SECS}"
  rc="$(ci_bazel_startup_rc "$1")"
  if [[ -f "$rc" ]]; then
    flags="$flags --bazelrc=$rc"
  fi
  printf '%s\n' "$flags"
}

# ci_bazel_startup_argv <mono_root>
#
# Prints the words in CI_BAZEL_STARTUP_FLAGS, one per line, with any relative
# --bazelrc= path rewritten to an absolute path under <mono_root>. The NativeLink
# release build runs bazel inside an upstream checkout that has no
# .ci.<os>.startup.bazelrc; Bazel fails on a missing explicit --bazelrc, so the
# relative path ci-env.sh exported must be resolved against the mono checkout
# that produced the flags. Prints nothing when CI_BAZEL_STARTUP_FLAGS is unset
# or empty so a non-CI invocation is unchanged. Fails if a rewritten rc file
# is missing.
ci_bazel_startup_argv() {
  local mono_root="$1" flag rc
  [[ -n "${CI_BAZEL_STARTUP_FLAGS:-}" ]] || return 0
  # shellcheck disable=SC2086 # CI_BAZEL_STARTUP_FLAGS is a word list by design.
  for flag in ${CI_BAZEL_STARTUP_FLAGS}; do
    case "$flag" in
      --bazelrc=*)
        rc="${flag#--bazelrc=}"
        if [[ "$rc" != /* ]]; then
          rc="${mono_root%/}/${rc}"
        fi
        if [[ ! -f "$rc" ]]; then
          echo "ci_bazel_startup_argv: --bazelrc file does not exist: ${rc}" >&2
          return 1
        fi
        printf '%s\n' "--bazelrc=${rc}"
        ;;
      *)
        printf '%s\n' "$flag"
        ;;
    esac
  done
}
