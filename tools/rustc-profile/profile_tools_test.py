#!/usr/bin/env python3
"""The profile readers must attribute time to the right query and action."""

import importlib.util
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest

SLIM_BIN = None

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

    def __init__(self, page_size=None, use_refs=False):
        header = struct.pack("<I", summarizer.FORMAT_VERSION)
        self.strings = bytearray(b"MMSD" + header)
        self.events = bytearray(b"MMES" + header)
        self.index = bytearray(b"MMSI" + header)
        self.ids = {}
        self.page_size = page_size
        self.use_refs = use_refs

    def string(self, text):
        """Store a string and return its id, which is its address."""
        if text not in self.ids:
            self.ids[text] = len(self.strings) + summarizer.FIRST_REGULAR_STRING_ID
            self.strings += text.encode() + bytes([summarizer.STRING_TERMINATOR])
        return self.ids[text]

    def event_string(self, label, key):
        """Store an event id, optionally referencing a separately stored key."""
        if not key:
            return self.string(label)
        if not self.use_refs:
            return self.string(f"{label}{summarizer.ARG_SEPARATOR}{key}")
        key_id = self.string(key)
        cache_key = (label, key_id)
        if cache_key not in self.ids:
            self.ids[cache_key] = len(self.strings) + summarizer.FIRST_REGULAR_STRING_ID
            self.strings += (
                f"{label}{summarizer.ARG_SEPARATOR}".encode()
                + bytes([summarizer.STRING_REF_TAG])
                + struct.pack("<Q", key_id)
                + bytes([summarizer.STRING_TERMINATOR])
            )
        return self.ids[cache_key]

    def interval(self, label, key, start, end, thread=1):
        """Record a query that ran on `key` from `start` to `end` seconds."""
        event_id = self.event_string(label, key)
        start *= SECOND
        end *= SECOND
        upper = ((start >> 32) << 16) | (end >> 32)
        self.events += summarizer.EVENT.pack(
            self.string(QUERY_KIND), event_id, thread, start & 0xFFFF_FFFF, end & 0xFFFF_FFFF, upper
        )

    def _pages(self, stream):
        if self.page_size is None:
            return [stream]
        return [stream[i : i + self.page_size] for i in range(0, len(stream), self.page_size)]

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
            for page in self._pages(stream):
                data += bytes([tag]) + struct.pack("<I", len(page)) + page
        path.write_bytes(data)


class SummarizerTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "fixture.mm_profdata"
        self.ref_path = Path(temp.name) / "fixture-paged-refs.mm_profdata"
        self._write_fixture(self.path)
        self._write_fixture(self.ref_path, page_size=13, use_refs=True)

    @staticmethod
    def _write_fixture(path, page_size=None, use_refs=False):
        writer = ProfileWriter(page_size=page_size, use_refs=use_refs)
        # rustc records an interval when it ends, so inner ones come first.
        # `slow` runs for 100 s, 40 s of it in two trait proofs.
        writer.interval("evaluate_obligation", OBLIGATION % "Hub", 10, 40)
        writer.interval("evaluate_obligation", OBLIGATION % "Leaf", 50, 60)
        writer.interval("check_coroutine_obligations", "fixture::a::slow", 0, 100)
        # `fast` proves the same thing as `slow` did, in 10 s of its 50 s.
        writer.interval("evaluate_obligation", OBLIGATION % "Hub", 110, 120)
        writer.interval("check_coroutine_obligations", "fixture::b::fast", 100, 150)
        writer.write(path)

    def test_self_time_excludes_the_queries_inside(self):
        for path in (self.path, self.ref_path):
            with self.subTest(path=path.name):
                summary = summarizer.summarize(path)
                self.assertEqual(summary["wall_seconds"], 150)
                labels = summary["labels"]
                self.assertEqual(labels["evaluate_obligation"]["self_seconds"], 50)
                self.assertEqual(labels["evaluate_obligation"]["count"], 3)
                self.assertEqual(labels["check_coroutine_obligations"]["self_seconds"], 100)
                self.assertEqual(labels["check_coroutine_obligations"]["total_seconds"], 150)

    def test_callers_names_the_function_that_asked(self):
        for path in (self.path, self.ref_path):
            with self.subTest(path=path.name):
                summary = summarizer.summarize(path, callers_of=["evaluate_obligation"])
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
        for path in (self.path, self.ref_path):
            with self.subTest(path=path.name):
                summary = summarizer.summarize(path, items_for=["evaluate_obligation"])
                self.assertEqual(
                    summary["items"]["evaluate_obligation"],
                    [
                        {"item": "<Hub as std::marker::Send> where ['a: 'b]", "self_seconds": 40, "count": 2},
                        {"item": "<Leaf as std::marker::Send> where ['a: 'b]", "self_seconds": 10, "count": 1},
                    ],
                )

    def test_within_keeps_only_one_functions_work(self):
        for path in (self.path, self.ref_path):
            with self.subTest(path=path.name):
                summary = summarizer.summarize(path, items_for=["evaluate_obligation"], within="b::fast")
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


class SlimSelfProfileTest(unittest.TestCase):
    def test_slim_preserves_target_and_caller_keys_and_drops_unrelated_keys(self):
        temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(temp.cleanup)
        raw_dir = Path(temp.name) / "raw"
        out_dir = Path(temp.name) / "out"
        raw_dir.mkdir()
        writer = ProfileWriter(page_size=19, use_refs=True)
        writer.interval("unrelated_query", "fixture::noise::big_key", 1, 5)
        writer.interval("evaluate_obligation", OBLIGATION % "Hub", 10, 40)
        writer.interval("check_coroutine_obligations", "fixture::a::slow", 0, 100)
        writer.interval("QueryCacheHitCount_dummy", "ignored", 100, 101)
        # Real QueryCacheHitCount event with kind=QueryCacheHitCount
        eid = writer.string("layout_of")
        writer.events += summarizer.EVENT.pack(
            writer.string("QueryCacheHitCount"), eid, 1, 1, 0, 0xFFFF
        )
        writer.write(raw_dir / "fixture.mm_profdata")

        proc = subprocess.run([SLIM_BIN, str(raw_dir), str(out_dir)], check=True, capture_output=True, text=True)
        slim = out_dir / "fixture.mm_profdata"
        self.assertTrue(slim.exists())
        self.assertIn("dropped_cache_hits: 1", (out_dir / "fixture.filter_stats.txt").read_text())
        self.assertIn("dropped_cache_hits: 1", proc.stderr)

        summary = summarizer.summarize(
            slim,
            items_for=["evaluate_obligation", "unrelated_query"],
            callers_of=["evaluate_obligation"],
            within="a::slow",
        )
        self.assertEqual(
            summary["items"]["evaluate_obligation"],
            [{"item": "<Hub as std::marker::Send> where ['a: 'b]", "self_seconds": 30, "count": 1}],
        )
        self.assertEqual(summary["items"]["unrelated_query"], [])
        self.assertEqual(
            summary["callers"]["evaluate_obligation"]["items"],
            {"check_coroutine_obligations(fixture::a::slow)": {"self_seconds": 30, "count": 1}},
        )
        self.assertEqual(summary["labels"]["unrelated_query"]["self_seconds"], 4)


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
    SLIM_BIN = sys.argv.pop(1)
    unittest.main()
