#!/usr/bin/env bash
# integrity-checkleft.sh — run checkleft over the entire repo (--all).
#
# Unlike checks.sh in the PR pipeline (which scopes to changed paths), this
# step checks the full repo to surface pre-existing violations that per-PR
# diff-scoped runs would miss.
#
# checkleft is invoked via repobin so that the binary runs with the repository
# root as its working directory — same rationale as checks.sh.
set -euo pipefail

# This step may execute its bazel actions on remote workers; ci-env.sh
# decides whether it does (see remote-execution.sh). It qualifies because
# nothing it passes to bazel is a credential. checkleft and
# repobin build the tools they then run, which downloads those outputs as usual.
#
# Use the same shared checkleft step configuration as checks.sh (fastbuild;
# Darwin also pipelined Rust compilation, Linux follows build:linux;
# //tools/checkleft:checkleft_opt keeps Wasmtime in opt via a target-level
# transition). Clippy runs in integrity-bazel. Do not set CI_BAZEL_VERIFY_ONLY.
CI_BAZEL_CHECKLEFT=1
CI_REMOTE_EXECUTION_ALLOWED=1
source "$(dirname "${BASH_SOURCE[0]}")/ci-env.sh"
source "$(dirname "${BASH_SOURCE[0]}")/checkleft-analysis-log.sh"
ci_checkleft_analysis_start

echo "--- [integrity-checkleft] running checkleft --all"
RUST_LOG="${RUST_LOG:-checkleft::runner=info}" CLICOLOR_FORCE=1 bin/checkleft run --all
