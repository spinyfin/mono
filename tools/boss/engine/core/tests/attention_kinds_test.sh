#!/usr/bin/env bash
set -euo pipefail
exec python3 "$TEST_SRCDIR/${TEST_WORKSPACE:-_main}/tools/boss/engine/core/tests/attention_kinds_test.py"
