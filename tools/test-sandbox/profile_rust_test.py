#!/usr/bin/env python3
"""Summarize repeated libtest JSON logs and Bazel JSON execution logs.

Run the test through Bazel with --runs_per_test=3, --test_env=RUSTC_BOOTSTRAP=1,
--test_arg=-Z, --test_arg=unstable-options, --test_arg=--format=json and
--test_arg=--report-time. These runtime flags only enable libtest reporting.
Keep caches enabled. Copy the completed target's testlogs before the next run.
"""

import argparse
import collections
import json
from pathlib import Path
import re
import statistics


def distribution(values):
    values = list(values)
    return {
        "min": round(min(values), 3),
        "median": round(statistics.median(values), 3),
        "max": round(max(values), 3),
        "spread": round(max(values) - min(values), 3),
        "stdev": round(statistics.pstdev(values), 3),
        "total": round(sum(values), 3),
    }


def read_cases(logs):
    runs = collections.defaultdict(dict)
    for path in sorted(logs.glob("shard_*/test.log")):
        match = re.fullmatch(r"shard_(\d+)_of_(\d+)_run_(\d+)_of_(\d+)", path.parent.name)
        if not match:
            raise ValueError(f"expected repeated sharded test logs: {path}")
        shard, shards, run, repeats = map(int, match.groups())
        cases = {}
        suite = None
        for line in path.read_text().splitlines():
            if not line.startswith("{ "):
                continue
            event = json.loads(line)
            if event["type"] == "test" and event["event"] != "started":
                name = event["name"]
                if event["event"] != "ok" or name in cases:
                    raise ValueError(f"failed, ignored, or repeated case in {path}: {name}")
                cases[name] = event["exec_time"]
            if event["type"] == "suite" and event["event"] == "ok":
                suite = event
        if suite is None or suite["passed"] != len(cases) or suite["failed"] or suite["ignored"]:
            raise ValueError(f"incomplete suite: {path}")
        runs[run][shard] = {
            "cases": cases,
            "suite_seconds": suite["exec_time"],
            "enumerated": suite["passed"] + suite["filtered_out"],
        }
    if not runs:
        raise ValueError(f"no test logs in {logs}")
    if set(runs) != set(range(1, repeats + 1)):
        raise ValueError("missing repetition")
    inventory = None
    samples = collections.defaultdict(list)
    for run, results in runs.items():
        if set(results) != set(range(1, shards + 1)):
            raise ValueError(f"missing shard in run {run}")
        names = [name for result in results.values() for name in result["cases"]]
        if len(set(names)) != len(names):
            raise ValueError(f"duplicate case across shards in run {run}")
        if any(result["enumerated"] != len(names) for result in results.values()):
            raise ValueError(f"partition does not cover the enumerated suite in run {run}")
        if inventory is not None and set(names) != inventory:
            raise ValueError(f"inventory changed in run {run}")
        inventory = set(names)
        for result in results.values():
            for name, seconds in result["cases"].items():
                samples[name].append(seconds)
    return runs, samples


def read_spawns(path):
    text = path.read_text()
    decoder = json.JSONDecoder()
    offset = 0
    while offset < len(text):
        if text[offset].isspace():
            offset += 1
            continue
        record, offset = decoder.raw_decode(text, offset)
        yield record


def summarize(runs, samples, spawns):
    execution = collections.defaultdict(dict)
    xml = []
    for spawn in spawns:
        command = spawn.get("commandArgs", [""])[0]
        if command.endswith("generate-xml.sh"):
            xml.append(spawn)
        elif command.endswith("test-setup.sh"):
            env = {entry["name"]: entry["value"] for entry in spawn["environmentVariables"]}
            run, shard = int(env["TEST_RUN_NUMBER"]), int(env["TEST_SHARD_INDEX"]) + 1
            if shard in execution[run]:
                raise ValueError(f"repeated execution for run {run} shard {shard}")
            execution[run][shard] = spawn
    report = {"inventory": len(samples), "runs": {}}
    for run, shards in sorted(runs.items()):
        if set(execution[run]) != set(shards):
            raise ValueError(f"execution log missing shards for run {run}")
        actions = execution[run]
        if any(action["cacheHit"] or action["exitCode"] for action in actions.values()):
            raise ValueError("timing comparison requires successful executed actions")
        wall = {shard: float(action["metrics"]["executionWallTime"][:-1]) for shard, action in actions.items()}
        report["runs"][run] = {
            "action_seconds": distribution(wall.values()),
            "suite_seconds": distribution(s["suite_seconds"] for s in shards.values()),
            "case_seconds": sum(sum(s["cases"].values()) for s in shards.values()),
            "wrapper_seconds": distribution(wall[i] - s["suite_seconds"] for i, s in shards.items()),
            "queue_seconds": distribution(float(a["metrics"].get("queueTime", "0s")[:-1]) for a in actions.values()),
            "shard_action_seconds": {i: round(t, 3) for i, t in sorted(wall.items())},
        }
    report["xml"] = {
        metric: distribution(float(a["metrics"].get(metric, "0s")[:-1]) for a in xml)
        for metric in ("executionWallTime", "queueTime")
    }
    report["dominant_cases"] = {
        name: [round(t, 3) for t in values]
        for name, values in sorted(samples.items(), key=lambda pair: (-statistics.median(pair[1]), pair[0]))[:20]
    }
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--logs", type=Path, required=True)
    parser.add_argument("--execution-log", type=Path, required=True)
    parser.add_argument("--before-logs", type=Path)
    parser.add_argument("--write-weights", type=Path)
    args = parser.parse_args()
    runs, samples = read_cases(args.logs)
    if args.before_logs:
        _, before = read_cases(args.before_logs)
        if samples.keys() != before.keys():
            raise ValueError(f"inventory changed: added={samples.keys() - before.keys()}, removed={before.keys() - samples.keys()}")
    if args.write_weights:
        # Keep the expensive cases only. Unmeasured/new cases always participate
        # using the mean cost of the remainder; timings never define inventory.
        medians = {name: statistics.median(values) for name, values in samples.items()}
        small = [seconds for seconds in medians.values() if seconds < 0.5]
        profile = {
            "default_ms": max(1, round(statistics.mean(small) * 1000)) if small else 1,
            "tests": {name: max(100, round(seconds * 10) * 100) for name, seconds in sorted(medians.items()) if seconds >= 0.5},
        }
        args.write_weights.write_text(json.dumps(profile, indent=2) + "\n")
    print(json.dumps(summarize(runs, samples, read_spawns(args.execution_log)), indent=2))


if __name__ == "__main__":
    main()
