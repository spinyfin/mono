#!/bin/bash
set -euo pipefail
exec python3 "${TEST_SRCDIR:?}/${TEST_WORKSPACE:?}/.buildkite/steps/tests/nativelink_grafana_publish_test.py"