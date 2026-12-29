"""Enforce that `__fixture_control` and `*FixtureControl` stay restricted to
provider seam definitions and testonly fixture adapter crates.
"""

import os
from pathlib import Path
import re
import sys

SYMBOL_PATTERN = re.compile(
    r"\b(?:__fixture_control|LiveWorkerFixtureControl|RunCostFixtureControl|"
    r"CoordinatorFixtureControl|BuildInfoFixtureControl)\b"
)

# Provider files that define (and delegate their own `*_for_test` wrappers to)
# their own fixture control handle.
ALLOWLISTED_SUFFIXES = (
    "tools/boss/engine/live-worker-state/src/lib.rs",
    "tools/boss/engine/core/src/run_cost_adapter.rs",
    "tools/boss/engine/dispatch/src/coordinator.rs",
    "tools/boss/engine/dispatch/src/coordinator/config.rs",
    "tools/boss/engine/dispatch/src/coordinator/launch.rs",
    "tools/boss/engine/worker-settings/src/build_info.rs",
)

SCAN_DIRS = (
    "tools/boss/engine/app/src",
    "tools/boss/engine/live-worker-state/src",
    "tools/boss/engine/dispatch/src",
    "tools/boss/engine/worker-settings/src",
)

SINGLE_FILES = (
    "tools/boss/engine/core/src/run_cost_adapter.rs",
)


def is_allowlisted(rel_path: str) -> bool:
    return rel_path in ALLOWLISTED_SUFFIXES


def main() -> int:
    runfiles_dir = Path(os.environ.get("TEST_SRCDIR", "."))
    workspace = os.environ.get("TEST_WORKSPACE", "_main")
    root = runfiles_dir / workspace
    if not root.exists():
        print(f"ERROR: runfiles root does not exist: {root}", file=sys.stderr)
        return 1

    violations = []
    scanned = 0

    def check_file(path: Path) -> None:
        nonlocal scanned
        rel = path.relative_to(root).as_posix()
        if is_allowlisted(rel):
            return
        scanned += 1
        text = path.read_text(encoding="utf-8")
        for lineno, line in enumerate(text.splitlines(), start=1):
            if SYMBOL_PATTERN.search(line):
                violations.append(f"{rel}:{lineno}: {line.strip()}")

    for scan_dir in SCAN_DIRS:
        base = root / scan_dir
        if not base.exists():
            print(f"ERROR: expected scan directory missing: {base}", file=sys.stderr)
            return 1
        for path in sorted(base.rglob("*.rs")):
            check_file(path)

    for single in SINGLE_FILES:
        path = root / single
        if not path.exists():
            print(f"ERROR: expected file missing: {path}", file=sys.stderr)
            return 1
        check_file(path)

    if scanned == 0:
        print("ERROR: scanned zero source files", file=sys.stderr)
        return 1

    if violations:
        print(
            "ERROR: production source references test-only fixture control seam:",
            file=sys.stderr,
        )
        for v in violations:
            print(f"  {v}", file=sys.stderr)
        return 1

    print(f"OK: scanned {scanned} production source files with zero fixture-control leaks")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
