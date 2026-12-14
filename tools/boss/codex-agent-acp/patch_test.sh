#!/bin/bash
# Run the compiled patch test next to a sibling codex-cli so lookup is real.
set -euo pipefail
bin="$1"
runtime="${TEST_TMPDIR:?}/runtime"
mkdir -p "${runtime}"
cp "${bin}" "${runtime}/patch-test"
printf '#!/bin/sh\necho sibling\n' >"${runtime}/codex-cli"
chmod 755 "${runtime}/patch-test" "${runtime}/codex-cli"
exec "${runtime}/patch-test"
