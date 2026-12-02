#!/usr/bin/env bash
# checks.sh — CHECKS.yaml runner (checkleft, no-generated-artifacts, etc.).
# Scoped to what changed — checkleft classifies the environment automatically.
# --all is manual-only, for catching/fixing pre-existing violations.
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
# compilation) across repobin bootstrap, checkleft provisioning, and lint/rust's
# aspect build + artifact query so Bazel never discards its analysis cache
# mid-step. bin/checkleft points at //tools/checkleft:checkleft_opt, whose
# target-level transition keeps checkleft's embedded Wasmtime/Cranelift runtime
# compiled in opt (~17x faster per
# docs/investigations/checkleft-lib-test-wasm-compile-timeout.md) without
# switching the top-level configuration.
# Do not set CI_BAZEL_VERIFY_ONLY: ci-strip is not used here.
CI_BAZEL_CHECKLEFT=1
CI_REMOTE_EXECUTION_ALLOWED=1
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
source "$(dirname "${BASH_SOURCE[0]}")/checkleft-analysis-log.sh"
ci_checkleft_analysis_start

echo "--- [checks] running checks"
# checkleft already defaults --show-progress off outside an interactive
# terminal (see should_show_progress in tools/checkleft/src/main.rs), which
# covers CI. Leave it on auto rather than forcing it, so the log stays
# readable and the automated log-excerpt collector can find the failure.
# Retain per-check elapsed_ms in real CI logs for configuration/cache regressions.
# Manual timing builds can pin the diff base so a shared-crate comparison does
# not change when main advances; ordinary PR checks use automatic detection.
checkleft_args=()
if [[ -n "${CHECKLEFT_TIMING_BASE_REF:-}" ]]; then
  checkleft_args+=(--base-ref "$CHECKLEFT_TIMING_BASE_REF")
fi
RUST_LOG="${RUST_LOG:-checkleft::runner=info}" CLICOLOR_FORCE=1 bin/checkleft run ${checkleft_args[@]+"${checkleft_args[@]}"}
