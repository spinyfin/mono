#!/usr/bin/env python3
"""Sample Codex database metadata without opening SQLite or following transcripts.

Observed changes are a lower bound on write activity, NOT syscall counts.
Multiple writes between samples coalesce; WAL reuse can overwrite existing bytes.
"""

import argparse
import json
import math
from pathlib import Path
import stat
import time


def positive_seconds(value):
    number = float(value)
    if not math.isfinite(number) or number <= 0:
        raise argparse.ArgumentTypeError("must be finite and positive")
    return number


def snapshot(home):
    """Only lstat database files and locks; never descend into sessions or links."""
    paths = list(home.glob("*.sqlite*"))
    locks = home / "thread-writer-locks"
    if not locks.is_symlink() and locks.is_dir():
        paths.extend(locks.glob("*.lock"))
    result = {}
    for path in paths:
        try:
            info = path.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISREG(info.st_mode):
            result[str(path.relative_to(home))] = (
                info.st_ino, info.st_size, info.st_mtime_ns
            )
    return result


class Sampler:
    def __init__(self, home):
        self.home = home
        self.previous = snapshot(home)
        self.totals = {name: [0, 0, 0] for name in self.previous}
        self.started = time.monotonic()

    def tick(self):
        current = snapshot(self.home)
        for name, info in current.items():
            changes, growth, replacements = self.totals.setdefault(name, [0, 0, 0])
            old = self.previous.get(name)
            if old is None or old != info:
                changes += 1
                if old is None or old[0] != info[0]:
                    growth += info[1]
                    replacements += 1
                else:
                    growth += max(0, info[1] - old[1])
            self.totals[name] = [changes, growth, replacements]
        self.previous = current

    def report(self):
        elapsed = time.monotonic() - self.started
        return {
            "seconds": elapsed,
            "metric": "observed metadata changes, not write syscalls",
            "files": {
                name: {
                    "observed_changes": counts[0],
                    "observed_changes_per_second": counts[0] / elapsed,
                    "positive_size_delta_bytes": counts[1],
                    "positive_size_delta_bytes_per_second": counts[1] / elapsed,
                    "creations_or_replacements": counts[2],
                }
                for name, counts in sorted(self.totals.items())
            },
        }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--home", type=Path, required=True)
    parser.add_argument("--seconds", type=positive_seconds, default=30)
    parser.add_argument("--interval", type=positive_seconds, default=0.05)
    args = parser.parse_args()
    if not args.home.is_dir():
        parser.error("--home must be an existing directory")
    sampler = Sampler(args.home)
    while time.monotonic() - sampler.started < args.seconds:
        remaining = max(0, args.seconds - (time.monotonic() - sampler.started))
        time.sleep(min(args.interval, remaining))
        sampler.tick()
    print(json.dumps(sampler.report(), indent=2))


if __name__ == "__main__":
    main()
