#!/usr/bin/env python3
"""Report what a Bazel build ran, from its execution log.

    bazel build ... --execution_log_json_file=/tmp/run.json
    action_times.py /tmp/run.json [more.json ...] [--match TEXT] [--top N]

For each log it prints the actions that were executed (not served from a
cache), slowest first, and totals for the build:

    worker seconds  the execution time of every executed action, added up.
                    This is the work the build caused, whatever ran in
                    parallel.
    queue seconds   how long those actions waited for a remote worker.

`--match` keeps only the rows whose target or mnemonic contains TEXT; the
totals still cover the whole build. Elapsed time and critical path are not in
this log: Bazel prints them at the end of the build.
"""

import argparse
import json
import pathlib
import sys

# The times Bazel records for one spawn, in the order they are shown.
COLUMNS = (
    ("queueTime", "queue"),
    ("setupTime", "setup"),
    ("executionWallTime", "execute"),
    ("processOutputsTime", "outputs"),
    ("totalTime", "total"),
)


def read_spawns(path):
    """Yield the spawns in a `--execution_log_json_file` log.

    The file is a run of JSON objects with nothing between them, so it is not
    one JSON document and has to be decoded object by object.
    """
    text = pathlib.Path(path).read_text()
    decoder = json.JSONDecoder()
    pos = 0
    while True:
        while pos < len(text) and text[pos].isspace():
            pos += 1
        if pos == len(text):
            return
        spawn, pos = decoder.raw_decode(text, pos)
        yield spawn


def seconds(spawn, metric):
    """Return one of a spawn's times in seconds, or 0.0 if it has none."""
    value = spawn.get("metrics", {}).get(metric, "0s")
    return float(value.removesuffix("s"))


def summarize(path):
    """Return the executed actions of one build and their totals."""
    executed = []
    cached = 0
    for spawn in read_spawns(path):
        if spawn.get("cacheHit"):
            cached += 1
            continue
        row = {
            "mnemonic": spawn.get("mnemonic", ""),
            "target": spawn.get("targetLabel", ""),
            "runner": spawn.get("runner", ""),
        }
        row.update((name, seconds(spawn, metric)) for metric, name in COLUMNS)
        executed.append(row)
    executed.sort(key=lambda row: -row["execute"])
    return {
        "file": str(path),
        "executed": len(executed),
        "cache_hits": cached,
        "worker_seconds": sum(row["execute"] for row in executed),
        "queue_seconds": sum(row["queue"] for row in executed),
        "actions": executed,
    }


def render(summary, match, top):
    out = [
        f"{summary['file']}: {summary['executed']} executed, {summary['cache_hits']} from cache, "
        f"worker seconds {summary['worker_seconds']:.1f}, queue seconds {summary['queue_seconds']:.1f}"
    ]
    rows = [row for row in summary["actions"] if match in row["target"] or match in row["mnemonic"]]
    if rows:
        out.append("".join(f"{name:>9}" for _, name in COLUMNS) + "  action")
    for row in rows[:top]:
        times = "".join(f"{row[name]:9.1f}" for _, name in COLUMNS)
        out.append(f"{times}  {row['mnemonic']} {row['target']} ({row['runner']})")
    if len(rows) > top:
        out.append(f"{'':45}  ({len(rows) - top} more)")
    return "\n".join(out)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("logs", nargs="+", type=pathlib.Path, help="files written by --execution_log_json_file")
    parser.add_argument("--match", default="", metavar="TEXT", help="list only actions whose target or mnemonic has TEXT")
    parser.add_argument("--top", type=int, default=15, help="actions listed per log (default 15)")
    parser.add_argument("--json", action="store_true", help="print the summaries as JSON")
    args = parser.parse_args(argv)
    try:
        summaries = [summarize(path) for path in args.logs]
    except (OSError, ValueError) as error:
        print(f"action_times: {error}", file=sys.stderr)
        return 1
    if args.json:
        print(json.dumps(summaries, indent=1, sort_keys=True))
    else:
        print("\n\n".join(render(summary, args.match, args.top) for summary in summaries))
    return 0


if __name__ == "__main__":
    sys.exit(main())
