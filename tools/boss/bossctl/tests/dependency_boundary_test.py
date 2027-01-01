#!/usr/bin/env python3
"""Guard bossctl's production dependency closure against the engine.

`bossctl` must stay an ordinary client of the typed engine API. Linking the
engine library, its runtime, `engine/app`, or the work database would put
bossctl back at the end of the engine build and let it bypass the API. The
first input is the forbidden targets found in bossctl's production closure
and must be empty. The second is the same query over a target that does link
the engine and must be non-empty, so an empty first result cannot be a
broken query.
"""

import pathlib
import sys


def labels(path: str) -> set[str]:
    return {line.strip() for line in pathlib.Path(path).read_text().splitlines() if line.strip()}


def main() -> int:
    forbidden = labels(sys.argv[1])
    positive_control = labels(sys.argv[2])

    if forbidden:
        print(
            "ERROR: bossctl's production targets must not depend on the engine library, "
            "engine runtime, engine/app, or the work database:",
            file=sys.stderr,
        )
        for label in sorted(forbidden):
            print(f"  {label}", file=sys.stderr)
        print(
            "\nUse the engine's typed client API or a leaf crate instead. "
            "If the edge is intentional, change the guard deliberately.",
            file=sys.stderr,
        )
        return 1

    if not positive_control:
        print(
            "ERROR: the positive control is empty. The forbidden-dependency query no longer "
            "finds the engine library it is supposed to detect, so the empty bossctl result "
            "proves nothing. Fix the query rather than trusting it.",
            file=sys.stderr,
        )
        return 1

    print("OK: bossctl's production closure contains no engine library, runtime, app, or work database.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
