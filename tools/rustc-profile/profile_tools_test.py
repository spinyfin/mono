#!/usr/bin/env python3
"""The profile readers must attribute time to the right query and action."""

import importlib.util
import json
import os
from pathlib import Path
import struct
import tempfile
import unittest

TOOLS = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"] / "tools/rustc-profile"


def load(name):
    spec = importlib.util.spec_from_file_location(name, TOOLS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


summarizer = load("summarize_self_profile")
action_times = load("action_times")

SECOND = 1_000_000_000
QUERY_KIND = "Query"
OBLIGATION = (
    "CanonicalQueryInput { canonical: Canonical { value: ParamEnvAnd { param_env: ParamEnv { "
    "caller_bounds: [Binder { value: OutlivesClause('a, 'b), bound_vars: [] }] }, "
    "value: Binder { value: TraitPredicate(<%s as std::marker::Send>, polarity:Positive), "
    "bound_vars: [] } } } }"
)


class ProfileWriter:
    """Writes the single-file profile layout that rustc produces."""

    def __init__(self):
        header = struct.pack("<I", summarizer.FORMAT_VERSION)
        self.strings = bytearray(b"MMSD" + header)
        self.events = bytearray(b"MMES" + header)
        self.index = bytearray(b"MMSI" + header)
        self.ids = {}

    def string(self, text):
        """Store a string and return its id, which is its address."""
        if text not in self.ids:
            self.ids[text] = len(self.strings) + summarizer.FIRST_REGULAR_STRING_ID
            self.strings += text.encode() + bytes([summarizer.STRING_TERMINATOR])
        return self.ids[text]

    def interval(self, label, key, start, end, thread=1):
        """Record a query that ran on `key` from `start` to `end` seconds."""
        event_id = self.string(f"{label}{summarizer.ARG_SEPARATOR}{key}" if key else label)
        start *= SECOND
        end *= SECOND
        upper = ((start >> 32) << 16) | (end >> 32)
        self.events += summarizer.EVENT.pack(
            self.string(QUERY_KIND), event_id, thread, start & 0xFFFF_FFFF, end & 0xFFFF_FFFF, upper
        )

    def write(self, path):
        metadata = len(self.strings)
        self.strings += b'{"crate_name": "fixture"}' + bytes([summarizer.STRING_TERMINATOR])
        self.index += struct.pack("<QQ", summarizer.METADATA_STRING_ID, metadata)
        data = bytearray(b"MMPD" + struct.pack("<I", summarizer.FORMAT_VERSION))
        for tag, stream in (
            (summarizer.PAGE_STRING_DATA, self.strings),
            (summarizer.PAGE_EVENTS, self.events),
            (summarizer.PAGE_STRING_INDEX, self.index),
        ):
            data += bytes([tag]) + struct.pack("<I", len(stream)) + stream
        path.write_bytes(data)


class SummarizerTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "fixture.mm_profdata"
        writer = ProfileWriter()
        # rustc records an interval when it ends, so inner ones come first.
        # `slow` runs for 100 s, 40 s of it in two trait proofs.
        writer.interval("evaluate_obligation", OBLIGATION % "Hub", 10, 40)
        writer.interval("evaluate_obligation", OBLIGATION % "Leaf", 50, 60)
        writer.interval("check_coroutine_obligations", "fixture::a::slow", 0, 100)
        # `fast` proves the same thing as `slow` did, in 10 s of its 50 s.
        writer.interval("evaluate_obligation", OBLIGATION % "Hub", 110, 120)
        writer.interval("check_coroutine_obligations", "fixture::b::fast", 100, 150)
        writer.write(self.path)

    def test_self_time_excludes_the_queries_inside(self):
        summary = summarizer.summarize(self.path)
        self.assertEqual(summary["wall_seconds"], 150)
        labels = summary["labels"]
        self.assertEqual(labels["evaluate_obligation"]["self_seconds"], 50)
        self.assertEqual(labels["evaluate_obligation"]["count"], 3)
        self.assertEqual(labels["check_coroutine_obligations"]["self_seconds"], 100)
        self.assertEqual(labels["check_coroutine_obligations"]["total_seconds"], 150)

    def test_callers_names_the_function_that_asked(self):
        summary = summarizer.summarize(self.path, callers_of=["evaluate_obligation"])
        callers = summary["callers"]["evaluate_obligation"]
        self.assertEqual(callers["parents"], {"check_coroutine_obligations": {"self_seconds": 50, "count": 3}})
        self.assertEqual(
            callers["items"],
            {
                "check_coroutine_obligations(fixture::a::slow)": {"self_seconds": 40, "count": 2},
                "check_coroutine_obligations(fixture::b::fast)": {"self_seconds": 10, "count": 1},
            },
        )

    def test_items_lists_the_predicates_readably(self):
        summary = summarizer.summarize(self.path, items_for=["evaluate_obligation"])
        self.assertEqual(
            summary["items"]["evaluate_obligation"],
            [
                {"item": "<Hub as std::marker::Send> where ['a: 'b]", "self_seconds": 40, "count": 2},
                {"item": "<Leaf as std::marker::Send> where ['a: 'b]", "self_seconds": 10, "count": 1},
            ],
        )

    def test_within_keeps_only_one_functions_work(self):
        summary = summarizer.summarize(self.path, items_for=["evaluate_obligation"], within="b::fast")
        self.assertEqual(
            summary["items"]["evaluate_obligation"],
            [{"item": "<Hub as std::marker::Send> where ['a: 'b]", "self_seconds": 10, "count": 1}],
        )
        self.assertIn("inside queries on `b::fast`", summarizer.render(summary, top=5))

    def test_another_format_version_is_refused(self):
        data = bytearray(self.path.read_bytes())
        struct.pack_into("<I", data, 4, summarizer.FORMAT_VERSION + 1)
        self.path.write_bytes(data)
        with self.assertRaises(summarizer.ProfileError):
            summarizer.summarize(self.path)


class ActionTimesTest(unittest.TestCase):
    def test_totals_count_executed_actions_only(self):
        temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(temp.cleanup)
        path = Path(temp.name) / "execution.json"

        def spawn(target, cache_hit, queue, execute):
            metrics = {"queueTime": f"{queue}s", "executionWallTime": f"{execute}s", "totalTime": f"{queue + execute}s"}
            return {"mnemonic": "Rustc", "targetLabel": target, "runner": "remote", "cacheHit": cache_hit, "metrics": metrics}

        # Bazel writes the objects one after another, with no separator.
        spawns = [spawn("//a:quick", False, 1.5, 10.0), spawn("//a:cached", True, 0.0, 0.0), spawn("//a:slow", False, 0.5, 90.0)]
        path.write_text("".join(json.dumps(item, indent=1) for item in spawns))

        summary = action_times.summarize(path)
        self.assertEqual((summary["executed"], summary["cache_hits"]), (2, 1))
        self.assertEqual(summary["worker_seconds"], 100.0)
        self.assertEqual(summary["queue_seconds"], 2.0)
        self.assertEqual([row["target"] for row in summary["actions"]], ["//a:slow", "//a:quick"])


if __name__ == "__main__":
    unittest.main()
