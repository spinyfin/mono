#!/usr/bin/env bash
# Mutation tests for the compilation ownership guard, then the guard itself over
# the real core and app compile closures.
# Arguments: the source_ownership binary and the genquery graph.
set -euo pipefail

runfiles="$TEST_SRCDIR/${TEST_WORKSPACE:-_main}"
tests="$runfiles/tools/boss/engine/core/tests"

SOURCE_OWNERSHIP_TOOL="$runfiles/$1" python3 "$tests/compilation_ownership_test.py"
python3 "$tests/compilation_ownership.py" \
  --tool "$runfiles/$1" \
  --graph "$runfiles/$2" \
  --root "$runfiles"
