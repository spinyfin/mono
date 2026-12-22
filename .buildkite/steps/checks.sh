#!/usr/bin/env bash
# checks.sh — CHECKS.yaml runner (checkleft, no-generated-artifacts, etc.).
# Scoped to what changed — checkleft classifies the environment automatically.
# Ordinary changes stay diff-scoped; CHECKS config changes follow up with
# --all through checkleft-run.sh.
#
# checkleft is invoked via repobin (bin/checkleft) rather than `bazel run` so
# that the binary runs with the repository root as its working directory.
# `bazel run` sets the process cwd to the Bazel runfiles tree, which causes
# checkleft to miss CHECKS.* config files; repobin builds the target and then
# execs the binary directly, preserving the caller's cwd.
set -euo pipefail

# This step may execute its bazel actions on remote workers; ci-env.sh
# decides whether it does (see remote-execution.sh). It qualifies because
# nothing it passes to bazel is a credential. checkleft and
# repobin build the tools they then run, which downloads those outputs as usual.
#
# Use the shared checkleft step configuration (fastbuild + pipelined Rust
# compilation) across repobin bootstrap and checkleft provisioning so Bazel
# retains its analysis cache. Clippy runs in bazel-build-test instead.
# bin/checkleft points at //tools/checkleft:checkleft_opt, whose
# target-level transition keeps checkleft's embedded Wasmtime/Cranelift runtime
# compiled in opt (~17x faster per
# docs/investigations/checkleft-lib-test-wasm-compile-timeout.md) without
# switching the top-level configuration.
# Do not set CI_BAZEL_VERIFY_ONLY: ci-strip is not used here.
CI_BAZEL_CHECKLEFT=1
CI_REMOTE_EXECUTION_ALLOWED=1
steps_dir="$(dirname "${BASH_SOURCE[0]}")"
source "${steps_dir}/ci-env.sh"
source "${steps_dir}/checkleft-analysis-log.sh"
source "${steps_dir}/checkleft-run.sh"
ci_checkleft_analysis_start

ci_run_checks_with_scope_guard "$steps_dir"
