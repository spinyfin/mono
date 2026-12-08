#!/usr/bin/env bash
set -euo pipefail
exec python3 -B "${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}/tools/remote-execution/buildkite-metrics/test_buildkite_metrics.py"
