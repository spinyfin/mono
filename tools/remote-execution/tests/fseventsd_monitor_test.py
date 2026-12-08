#!/usr/bin/env python3
"""Tests for the fseventsd monitoring on the Macs.

Covers fseventsd_exporter.py (parsing ps and top, the bounded prefix counter,
the CPU bound on the stream, the exposition), fseventsd_clients.py (the
root-only census), the installer's plan, the Prometheus scrape job, and that
the dashboard, the alert rules and the runbook name only what the exporter
emits. Nothing here subscribes to FSEvents or runs ps, top or lsmp.
"""

import importlib.util
import json
import os
import plistlib
import re
import sys
import tempfile
import threading
import time
import types
import unittest
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"] / "tools/remote-execution"


def load(relative, name, **modules):
    """Import a script by path; `modules` stand in for imports the host lacks."""
    saved = {key: sys.modules.get(key) for key in modules}
    sys.modules.update(modules)
    try:
        spec = importlib.util.spec_from_file_location(name, ROOT / relative)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        for key, value in saved.items():
            if value is None:
                del sys.modules[key]
            else:
                sys.modules[key] = value


sys.path.insert(0, str(ROOT / "fseventsd"))

exporter = load("fseventsd/fseventsd_exporter.py", "fseventsd_exporter")
clients = load("fseventsd/fseventsd_clients.py", "fseventsd_clients")
watchdog = load("fseventsd/fseventsd_watchdog.py", "fseventsd_watchdog")
installer = load("fseventsd/install-fseventsd-monitor.py", "install_fseventsd_monitor")
watchdog_installer = load("fseventsd/install-fseventsd-watchdog.py", "install_fseventsd_watchdog")
yaml_stub = types.SimpleNamespace(safe_load=None, safe_dump=None)
scrape = load("nativelink/volume-scrape-config.py", "scrape_config", yaml=yaml_stub)
# The preview imports the shared Grafana client from its own directory.
sys.path.insert(0, str(ROOT / "grafana"))
preview = load("grafana/preview-fseventsd-alerts.py", "preview_fseventsd_alerts", yaml=yaml_stub)

# `top -l 1 -pid 103 -stats pid,mem,cmprs,threads,ports,faults,pageins,msgsent,msgrecv`
# on anaplian, 2026-11-30 (macOS 27.2.1), with top's summary lines above the table.
TOP_OUTPUT = """Processes: 612 total, 14 running, 598 sleeping, 2944 threads
2026/11/30 22:41:07
Load Avg: 20.55, 22.34, 21.80
PhysMem: 15G used (2301M wired, 3817M compressor), 213M unused.

PID  MEM CMPRS #TH #PORTS FAULTS   PAGEINS MSGSENT  MSGRECV
103  27M 22M   11  130    28368968 761     19429322 3062552
"""
# `ps -o lstart=,rss=,time= -p 103` on determinist, same day.
PS_OUTPUT = "Thu Nov 19 23:42:05 2026     10928 621:52.03\n"

# Composed from lsmp's own format strings (macOS 27): only root can produce the
# real thing for fseventsd. A receive right with three other tasks holding send
# rights to it, send rights with a named receiver (queue limit and messages
# waiting after the arrow; Finder's queue is full), one that cannot be named.
LSMP_OUTPUT = """Process (103) : fseventsd
  name      ipc-object    rights     flags   boost  reqs  recv  send sonce oref  qlimit  msgcount  context            identifier  type
---------   ----------  ----------  -------- -----  ---- ----- ----- ----- ----  ------  --------  ------------------ ----------- ------------
0x00000103  0x9a3b1c2d  send        --------        ---            2                                                  0x00000000  TASK-CONTROL SELF (103) fseventsd
0x00000203  0x9a3b1d3d  recv        --------     0  ---      1               Y        5         0  0x0000000000000000
                  +     send        --------        ---            1         <-                                       0x00001a03  (412) Finder
                  +     send        --------        ---            1         <-                                       0x00002b07  (9120) Google Chrome Helper
                  +     send        --------        ---            1         <-                                       0x00002c07  (9121) Google Chrome Helper
0x00000307  0x9a3b2e4d  send        --------        ---            3        ->        6         0  0x0000000000000000 0x00000707  (1) launchd
0x00000403  0x9a3b2f5d  send        --------        D--            1        ->       16        16  0x0000000000000000 0x00003c03  (412) Finder
0x00000407  0x9a3b2f6d  send        --------        D--            1        ->       16         3  0x0000000000000000 0x00003d03  (9120) Google Chrome Helper
0x00000503  0x9a3b306d  send        --------        ---            1
                                             0x00000000  (-) Unknown Process
0x00000603  0x9a3b317d  send        --------        ---            1        ->       16         0  0x0000000000000000 0x00000a03  (103) fseventsd
"""

# Lines of `log stream --style compact --predicate 'subsystem == "com.apple.fsevents"'`
# from determinist and rascal on 2026-11-30, below the two lines it starts with.
LOG_LINES = """Filtering the log data using "subsystem == "com.apple.fsevents""
Timestamp               Ty Process[PID:TID]
2026-11-30 22:31:34.038 E  fseventsd[103:3572340] [com.apple.fsevents:daemon] fsevent_add_client: no bundle id available for pid 90209
2026-11-30 22:31:36.502 E  fseventsd[103:3572340] [com.apple.fsevents:daemon] fsevent_add_client: no bundle id available for pid 90209
2026-11-30 22:32:17.118 E  fseventsd[103:3572340] [com.apple.fsevents:daemon] fsevent_add_client: no bundle id available for pid 90983
2026-11-30 22:59:07.586 E  fseventsd[103:b5d] [com.apple.fsevents:daemon] fseventsd_realpath: err(2): [No such file or directory]
2026-11-30 22:59:07.586 E  fseventsd[103:b5d] [com.apple.fsevents:daemon] handle_vfs_event: Could not resolve nofirmlink  path, fallback to mount_point[<private>] dev[16777229]
2026-11-30 23:01:46.484 E  codex-aarch64-apple-darwin[18776:3a222aa] [com.apple.fsevents:client] FSEventsPurgeEventsForDeviceUpToEventId: f2d_purge_events_for_device_up_to_event_id_rpc() failed: 5
2026-11-30 23:02:27.612 E  fseventsd[103:971] [com.apple.fsevents:daemon] event table has grown too large. (filled 196608 / mask 0x3ffff)
2026-11-30 20:02:27.101 E  fseventsd[103:9ae] [com.apple.fsevents:daemon] event logs in <private> with volume UUID [<private>] and f_flags[0x4909080] out of sync with volume.  destroying old logs. (-6
2026-11-30 20:02:59.330 E  fseventsd[103:9ae] [com.apple.fsevents:daemon] disk logger: failed to open output file <private> (No such file or directory). mount point <private>
2026-11-30 20:03:00.012 E  fseventsd[103:9ae] [com.apple.fsevents:daemon] disk_logger_callback: Assign to global disk logger - mount_point[<private>], di->dev[16777232] sfs.f_fsid.val[0][16777232]
2026-11-30 20:41:50.220 E  fseventsd[103:9ae] [com.apple.fsevents:daemon] Events arrived for <private> after an unmount request! Re-initializing.
2026-11-30 20:41:50.221 E  fseventsd[103:9ae] [com.apple.fsevents:daemon] volume <private> does not support logging (flags 0x2864).
"""

GIB = 1 << 30


class FakeStream:
    """Stands in for EventStream: no FSEvents, CPU set by the test."""

    def __init__(self, on_batch, latency=1.0):
        self.on_batch, self.latency = on_batch, latency
        self.running = False
        self.cpu_seconds = 0.0
        self.errors = 0
        self.starts = self.stops = 0

    def start(self):
        self.running = True
        self.starts += 1
        return True

    def stop(self):
        self.running = False
        self.stops += 1

    @staticmethod
    def current_event_id():
        return 9315372219


def monitor(config=None, sample=lambda: None, now=None):
    clock = (lambda: now[0]) if now else time.time
    defaults = {
        "clients_file": "/nonexistent/clients.json",
        "watchdog_file": "/nonexistent/watchdog.json",
    }
    return exporter.Monitor(dict(defaults, **(config or {})),
                            stream_class=FakeStream, sample=sample, clock=clock)


def samples(text):
    """{'name{labels}': float} for every sample line of an exposition."""
    return {line.rsplit(" ", 1)[0]: float(line.rsplit(" ", 1)[1])
            for line in text.splitlines() if line and not line.startswith("#")}


class ParsingTest(unittest.TestCase):
    def test_sizes_are_binary_and_tolerate_top_suffixes(self):
        self.assertEqual(exporter.parse_size("0B"), 0)
        self.assertEqual(exporter.parse_size("4032K"), 4032 << 10)
        self.assertEqual(exporter.parse_size("27M"), 27 << 20)
        self.assertEqual(exporter.parse_size("19G"), 19 * GIB)
        self.assertEqual(exporter.parse_size("1376K+"), 1376 << 10)
        self.assertIsNone(exporter.parse_size("N/A"))
        self.assertIsNone(exporter.parse_size(""))

    def test_counts_take_the_total_of_threads_and_running(self):
        self.assertEqual(exporter.parse_count("8/1"), 8)
        self.assertEqual(exporter.parse_count("130"), 130)
        self.assertIsNone(exporter.parse_count("N/A"))

    def test_cpu_time_in_every_form_ps_prints(self):
        self.assertAlmostEqual(exporter.parse_cpu_time("0:23.47"), 23.47)
        self.assertAlmostEqual(exporter.parse_cpu_time("621:52.03"), 621 * 60 + 52.03)
        self.assertAlmostEqual(exporter.parse_cpu_time("10:21:52"), 10 * 3600 + 21 * 60 + 52)
        self.assertAlmostEqual(exporter.parse_cpu_time("1-02:03:04"), 86400 + 2 * 3600 + 3 * 60 + 4)

    def test_top_table_is_read_below_its_summary(self):
        self.assertEqual(exporter.parse_top(TOP_OUTPUT), {
            "phys_footprint_bytes": 27 << 20,
            "compressed_bytes": 22 << 20,
            "threads": 11,
            "ports": 130,
            "page_faults_total": 28368968,
            "pageins_total": 761,
            "mach_messages_sent_total": 19429322,
            "mach_messages_received_total": 3062552,
        })
        self.assertEqual(exporter.parse_top(""), {})
        self.assertEqual(exporter.parse_top("PID  MEM\n"), {})

    def test_ps_gives_a_start_time_that_does_not_move(self):
        figures = exporter.parse_ps(PS_OUTPUT)
        self.assertEqual(figures["resident_bytes"], 10928 * 1024)
        self.assertAlmostEqual(figures["cpu_seconds_total"], 621 * 60 + 52.03)
        # Whole seconds from an absolute date: the same on every sample, so a
        # change of this gauge is a restart and nothing else.
        self.assertEqual(time.localtime(figures["start_time_seconds"])[:6], (2026, 11, 19, 23, 42, 5))
        self.assertEqual(exporter.parse_ps(PS_OUTPUT), figures)
        self.assertEqual(exporter.parse_ps(""), {})
        self.assertEqual(exporter.parse_ps("garbage"), {})

    def test_sample_combines_the_tools_and_survives_their_failure(self):
        calls = []

        def run(argv):
            calls.append(argv)
            return {"pgrep": "103\n", "ps": PS_OUTPUT, "top": TOP_OUTPUT}[os.path.basename(argv[0])]

        figures = exporter.sample_process(run)
        self.assertEqual(figures["pid"], 103)
        self.assertEqual(figures["phys_footprint_bytes"], 27 << 20)
        self.assertEqual(figures["resident_bytes"], 10928 * 1024)
        self.assertEqual([os.path.basename(argv[0]) for argv in calls], ["pgrep", "ps", "top"])
        self.assertIn("103", calls[1])
        self.assertIn(exporter.TOP_STATS, calls[2])
        # No fseventsd, or tools that print nothing: no figures, no exception.
        self.assertIsNone(exporter.sample_process(lambda argv: ""))
        self.assertEqual(exporter.sample_process(
            lambda argv: "103\n" if argv[0].endswith("pgrep") else ""), {"pid": 103})
        # pgrep and ps work but top fails or prints garbage: the process is
        # known, the footprint is not.
        for top in ("", "not top output\n"):
            figures = exporter.sample_process(lambda argv: {
                "pgrep": "103\n", "ps": PS_OUTPUT, "top": top}[os.path.basename(argv[0])])
            self.assertEqual(figures["pid"], 103)
            self.assertNotIn("phys_footprint_bytes", figures)


def feed(counter, events):
    """Add {directory: count}: `count` events for files in each directory."""
    for directory, count in events.items():
        counter.add([directory + b"/file%d" % index for index in range(count)])


class PrefixCounterTest(unittest.TestCase):
    WORK = b"/Users/ci/nativelink/v1.8/work"
    STORE = b"/Users/ci/nativelink/v1.8/store"
    CACHE = b"/Volumes/ssd/bazel/disk_cache"

    def counter(self, **settings):
        return exporter.PrefixCounter(**dict(dict(min_events=10), **settings))

    def window(self, counter, events):
        feed(counter, events)
        return counter.evaluate()

    def actions(self, window, count=2, events=300):
        """Action directories: new names every window, as a worker makes them."""
        return {self.WORK + b"/action-%d-%d/exec" % (window, slot): events for slot in range(count)}

    def test_every_event_is_counted_exactly_once(self):
        counter = self.counter()
        busy = {self.WORK + b"/a1/exec": 600, self.STORE + b"/content": 300,
                self.CACHE + b"/cas/ab": 200, b"/private/tmp/x/y": 50,
                b"/private/var/folders/zz/abc/T": 40, b"/opt/homebrew/var/log": 5}
        for _ in range(4):
            self.window(counter, busy)
            self.assertEqual(sum(counter.counts.values()), counter.total)
        self.assertEqual(counter.total, 4 * sum(busy.values()))

    def test_a_busy_prefix_is_exported_after_two_windows_from_zero(self):
        counter = self.counter()
        steady = {self.CACHE + b"/cas/ab": 300, b"/private/tmp/x": 100}
        self.assertEqual(self.window(counter, {**steady, **self.actions(0)}), [])
        before = dict(counter.counts)
        self.assertEqual(before[b"/Users/ci"], 600)
        promoted = self.window(counter, {**steady, **self.actions(1)})
        self.assertEqual(sorted(promoted), [self.WORK, self.CACHE + b"/cas/ab"])
        # Exported from zero: what it carried before stays where it was counted.
        self.assertEqual(counter.counts[self.WORK], 0)
        self.assertEqual(counter.counts[b"/Users/ci"], 1200)
        self.assertEqual(counter.counts[b"/Volumes/ssd"], 600)
        self.window(counter, {**steady, **self.actions(2)})
        self.assertEqual(counter.counts[self.WORK], 600)
        self.assertEqual(counter.counts[self.CACHE + b"/cas/ab"], 300)
        self.assertEqual(counter.counts[b"/Users/ci"], 1200)
        self.assertEqual(counter.counts[b"/Volumes/ssd"], 600)

    def test_users_and_volumes_are_exported_on_first_sight_and_capped(self):
        counter = self.counter()
        counter.add([b"/Volumes/ssd/bazel/repo_cache/x", b"/Users/ci/.zsh_history",
                     b"/Users/Shared/x/y", b"/Volumes/ssd", b"/Users/.localized"])
        self.assertEqual(counter.counts[b"/Volumes/ssd"], 1)
        self.assertEqual(counter.counts[b"/Users/ci"], 1)
        self.assertEqual(counter.counts[b"/Users/Shared"], 1)
        # A mount point or a file directly in /Users is not below a user or volume.
        self.assertEqual(counter.counts[exporter.OTHER], 2)
        counter.add([b"/Volumes/image-%d/file" % index for index in range(40)])
        roots = [label for label in counter.counts if label.count(b"/") == 2
                 and label.startswith((b"/Users/", b"/Volumes/"))]
        self.assertEqual(len(roots), counter.MAX_ROOTS)
        self.assertEqual(sum(counter.counts.values()), counter.total)

    def test_counters_never_decrease(self):
        counter = self.counter()
        busy = {self.STORE + b"/content": 400, b"/Library/Logs/x": 100}
        last = {}
        for window in range(6):
            self.window(counter, {**busy, **self.actions(window)})
            for label, value in last.items():
                self.assertGreaterEqual(counter.counts[label], value, label)
            last = dict(counter.counts)

    def test_a_chain_of_single_children_collapses_to_the_informative_prefix(self):
        counter = self.counter()
        for window in range(4):
            self.window(counter, {self.STORE + b"/content": 300, **self.actions(window, events=350)})
        exported = set(counter.counts) - {exporter.OTHER} - set(exporter.LEAVES)
        # .../nativelink and .../v1.8 are carried entirely by lasting children,
        # and .../store by its one child: none is a label. .../work is: its
        # children do not last. The user is there from the first event.
        self.assertEqual(exported, {b"/Users/ci", self.WORK, self.STORE + b"/content"})

    def test_lasting_children_are_exported_instead_of_their_parent(self):
        counter = self.counter()
        bases = {b"/Volumes/ssd/bazel/output_base/abc123/execroot/_main": 600,
                 b"/Volumes/ssd/bazel/output_base/def456/external/rules": 400}
        for _ in range(3):
            self.window(counter, bases)
        exported = set(counter.counts) - {exporter.OTHER} - set(exporter.LEAVES)
        self.assertEqual(exported, {b"/Volumes/ssd",
                                    b"/Volumes/ssd/bazel/output_base/abc123/execroot",
                                    b"/Volumes/ssd/bazel/output_base/def456/external"})

    def test_short_lived_children_stay_with_their_parent(self):
        counter = self.counter()
        for window in range(40):
            self.window(counter, self.actions(window, count=4, events=100))
        self.assertIn(self.WORK, counter.counts)
        self.assertFalse([label for label in counter.counts if b"action-" in label])
        # A directory that then stays busy under the same parent is still not
        # exported: the parent is known to churn.
        for _ in range(5):
            self.window(counter, {self.WORK + b"/long-running": 400})
        self.assertNotIn(self.WORK + b"/long-running", counter.counts)
        self.assertEqual(sum(counter.counts.values()), counter.total)

    def test_a_directory_named_by_a_uuid_is_never_exported(self):
        counter = self.counter()
        # One long-running action, alone on a quiet host, before the worker's
        # directory has had enough children to be known to churn.
        action = self.WORK + b"/b7b1c7c7-4b70-410d-8c2e-d31c31a24b04"
        for _ in range(5):
            self.window(counter, {action + b"/work/bazel-out": 900, b"/private/tmp/x": 100})
        self.assertNotIn(action, counter.counts)
        self.assertEqual(counter.counts[self.WORK], 3 * 900)
        # A hash that is not a UUID (a Bazel output base) is a lasting name.
        base = b"/Volumes/ssd/bazel/output_base/0123456789abcdef0123456789abcdef"
        for _ in range(3):
            self.window(counter, {base + b"/execroot/_main": 500, base + b"/external/x": 500})
        self.assertIn(base + b"/execroot", counter.counts)

    def test_depth_is_measured_below_the_user_or_volume(self):
        counter = self.counter()
        deep = b"/Volumes/ssd/bazel/output_base/abc123/execroot/_main/bazel-out/k8/bin"
        for _ in range(3):
            self.window(counter, {deep: 900, b"/Volumes/ssd/bazel/output_base/def456/external/x": 100})
        labels = [label for label in counter.counts if label.startswith(b"/Volumes")]
        self.assertTrue(labels)
        # /Volumes/<volume> plus four components at most.
        self.assertTrue(all(label.count(b"/") <= 6 for label in labels), labels)
        self.assertIn(b"/Volumes/ssd/bazel/output_base/abc123/execroot", labels)

    def test_other_trees_reach_three_components(self):
        counter = self.counter()
        for _ in range(3):
            self.window(counter, {b"/opt/homebrew/var/log/deep/er": 500, b"/Library/Caches/x/y/z": 500})
        self.assertIn(b"/opt/homebrew/var", counter.counts)
        self.assertIn(b"/Library/Caches/x", counter.counts)
        self.assertTrue(all(label.count(b"/") <= 3 for label in counter.counts
                            if not label.startswith((b"/Users", b"/Volumes"))))

    def test_temporary_trees_are_one_bucket_each(self):
        counter = self.counter()
        for window in range(4):
            self.window(counter, {b"/private/var/folders/zz/abcdef/T/build-%d" % window: 800,
                                  b"/private/tmp/mono-test.x/y": 200})
        self.assertEqual(counter.counts[b"/private/var/folders"], 3200)
        self.assertEqual(counter.counts[b"/private/tmp"], 800)
        self.assertEqual(set(counter.counts), {exporter.OTHER, *exporter.LEAVES})

    def test_the_data_volume_spelling_is_the_same_place(self):
        counter = self.counter()
        for window in range(3):
            self.window(counter, {b"/System/Volumes/Data" + self.WORK + b"/a-%d" % window: 500,
                                  self.WORK + b"/b-%d" % window: 500})
        self.assertEqual(counter.counts[self.WORK], 1000)
        self.assertFalse([label for label in counter.counts if label.startswith(b"/System")])
        # A sibling that merely starts with the same characters is not it.
        label, _ = counter._resolve(b"/System/Volumes/Database/x")
        self.assertEqual(label, exporter.OTHER)

    def test_the_number_of_labels_is_bounded(self):
        counter = self.counter(max_prefixes=8, share=0.001)
        for _ in range(6):
            self.window(counter, {b"/Users/ci/project-%d/src" % index: 100 for index in range(30)})
        self.assertEqual(len(counter.counts), 8)
        self.assertEqual(sum(counter.counts.values()), counter.total)

    def test_a_quiet_window_teaches_nothing(self):
        counter = self.counter(min_events=200)
        for _ in range(5):
            self.assertEqual(self.window(counter, {self.WORK + b"/a1": 50}), [])
        self.assertEqual(set(counter.counts), {exporter.OTHER, *exporter.LEAVES, b"/Users/ci"})

    def test_a_one_window_burst_is_not_exported(self):
        counter = self.counter()
        steady = {self.CACHE + b"/cas/ab": 500}
        self.window(counter, {**steady, b"/Users/ci/one-off/tree": 5000})
        for _ in range(3):
            self.window(counter, steady)
        self.assertFalse([label for label in counter.counts if b"one-off" in label])

    def test_an_overlong_path_is_never_a_label(self):
        counter = self.counter()
        for _ in range(3):
            self.window(counter, {b"/Users/ci/" + b"x" * 300 + b"/src": 500})
        self.assertTrue(all(len(label) <= counter.MAX_LABEL_BYTES for label in counter.counts))

    def test_a_full_parent_table_does_not_make_a_fanout_directory_lasting(self):
        counter = self.counter()
        counter.MAX_PARENTS = 5
        for index in range(counter.MAX_PARENTS):
            counter._children[b"/Users/filler/dir-%d" % index] = set()
        for window in range(4):
            self.window(counter, {b"/Users/ci/churn/job-%d-%d/exec" % (window, slot): 300
                                  for slot in range(counter.FANOUT + 10)})
        self.assertEqual(len(counter._children), counter.MAX_PARENTS)
        self.assertEqual([label for label in counter.counts if b"/churn/" in label], [])

    def test_working_tables_are_bounded(self):
        counter = self.counter()
        counter.MAX_CANDIDATES, counter.MAX_CACHE, counter.MAX_PARENTS = 50, 50, 10
        for window in range(3):
            counter.add([b"/Users/ci/tree-%d/dir-%d/file" % (window, index) for index in range(500)])
            self.assertLessEqual(len(counter._candidates), 50)
            self.assertLessEqual(len(counter._cache), 50)
            counter.evaluate()
            self.assertLessEqual(len(counter._children), 10)
            self.assertTrue(all(len(names) <= counter.FANOUT + 1 for names in counter._children.values()))
        self.assertEqual(sum(counter.counts.values()), counter.total)


class MonitorTest(unittest.TestCase):
    CREATED_FILE, REMOVED_FILE, RENAMED = 0x100 | 0x10000, 0x200 | 0x10000, 0x800
    DROPPED = 0x1 | 0x2

    def test_kinds_and_drops_are_counted_from_the_flags(self):
        watched = monitor()
        watched.on_batch([b"/Users/ci/a/f1", b"/Users/ci/a/f2", b"/Users/ci/a/f3", b"/"],
                         [self.CREATED_FILE, self.CREATED_FILE | 0x1000, self.REMOVED_FILE,
                          self.DROPPED], 42)
        self.assertEqual(watched.kinds["created"], 2)
        self.assertEqual(watched.kinds["modified"], 1)
        self.assertEqual(watched.kinds["removed"], 1)
        self.assertEqual(watched.drops, {"must_scan_subdirs": 1, "user_dropped": 1, "kernel_dropped": 0})
        self.assertEqual(watched.prefixes.total, 4)
        self.assertEqual(watched.latest_event_id, 42)

    def test_metrics_carry_the_process_the_host_and_the_prefixes(self):
        now = [1796100000.0]
        figures = dict(exporter.parse_ps(PS_OUTPUT), pid=103, **exporter.parse_top(TOP_OUTPUT))
        watched = monitor(sample=lambda: figures, now=now)
        watched.tick()
        watched.on_batch([b"/private/tmp/x/f"] * 3, [self.CREATED_FILE] * 3, 7)
        got = samples(watched.metrics())
        self.assertEqual(got["fseventsd_up"], 1)
        self.assertEqual(got["fseventsd_monitor_footprint_up"], 1)
        self.assertEqual(got["fseventsd_pid"], 103)
        self.assertEqual(got["fseventsd_phys_footprint_bytes"], 27 << 20)
        self.assertEqual(got["fseventsd_compressed_bytes"], 22 << 20)
        self.assertEqual(got["fseventsd_resident_bytes"], 10928 * 1024)
        self.assertEqual(got["fseventsd_start_time_seconds"], figures["start_time_seconds"])
        self.assertEqual(got["fseventsd_event_ids_total"], 9315372219)
        self.assertEqual(got["fseventsd_monitor_last_sample_timestamp_seconds"], now[0])
        self.assertGreater(got["fseventsd_monitor_host_memory_bytes"], 0)
        self.assertEqual(got["fseventsd_monitor_stream_up"], 1)
        self.assertEqual(got['fseventsd_monitor_events_total{prefix="/private/tmp"}'], 3)
        self.assertEqual(got['fseventsd_monitor_events_total{prefix="other"}'], 0)
        self.assertEqual(got['fseventsd_monitor_events_by_kind_total{kind="created"}'], 3)
        self.assertEqual(got['fseventsd_monitor_stream_drops_total{reason="user_dropped"}'], 0)
        self.assertEqual(got["fseventsd_monitor_prefixes"], 3)

    def test_a_running_fseventsd_without_a_footprint_is_reported(self):
        figures = dict(exporter.parse_ps(PS_OUTPUT), pid=103)
        watched = monitor(sample=lambda: figures)
        watched.tick()
        got = samples(watched.metrics())
        self.assertEqual(got["fseventsd_up"], 1)
        self.assertEqual(got["fseventsd_monitor_footprint_up"], 0)
        self.assertNotIn("fseventsd_phys_footprint_bytes", got)

    def test_a_missing_fseventsd_reports_down_without_stale_figures(self):
        watched = monitor(sample=lambda: None)
        watched.tick()
        got = samples(watched.metrics())
        self.assertEqual(got["fseventsd_up"], 0)
        self.assertEqual(got["fseventsd_monitor_footprint_up"], 0)
        self.assertNotIn("fseventsd_phys_footprint_bytes", got)
        self.assertNotIn("fseventsd_start_time_seconds", got)

    def test_label_values_are_escaped(self):
        watched = monitor()
        watched.prefixes.counts[b'/Users/ci/we"ird\\dir\nname'] = 5
        watched.prefixes.counts[b"/Users/ci/\xff\xfe"] = 1
        text = watched.metrics()
        self.assertIn('prefix="/Users/ci/we\\"ird\\\\dir\\nname"} 5', text)
        for line in text.splitlines():
            if not line.startswith("#"):
                self.assertRegex(line, r'^[a-z_]+(\{[a-z]+="(?:[^"\\\n]|\\.)*"\})? [0-9.e+-]+$')

    def test_the_stream_starts_on_the_first_sample_and_can_be_disabled(self):
        watched = monitor()
        self.assertFalse(watched.stream.running)
        watched.tick()
        self.assertTrue(watched.stream.running)
        disabled = monitor({"stream": False})
        disabled.tick()
        disabled.tick()
        self.assertEqual(disabled.stream.starts, 0)
        self.assertEqual(samples(disabled.metrics())["fseventsd_monitor_stream_up"], 0)

    def test_the_stream_is_stopped_when_it_costs_too_much_cpu_and_resumes(self):
        now = [1000.0]
        watched = monitor({"max_cpu_fraction": 0.25, "throttle_seconds": 600}, now=now)
        watched.tick()
        # 10 s of CPU in a 60 s interval is under a quarter of a core.
        now[0] += 60
        watched.stream.cpu_seconds += 10
        watched.tick()
        self.assertTrue(watched.stream.running)
        # 30 s in the next 60 s is over it.
        now[0] += 60
        watched.stream.cpu_seconds += 30
        watched.tick()
        self.assertFalse(watched.stream.running)
        self.assertEqual(watched.throttles, 1)
        self.assertEqual(samples(watched.metrics())["fseventsd_monitor_throttles_total"], 1)
        # It stays stopped for the whole pause, then is subscribed again.
        now[0] += 540
        watched.tick()
        self.assertFalse(watched.stream.running)
        now[0] += 60
        watched.tick()
        self.assertTrue(watched.stream.running)
        self.assertEqual(watched.stream.starts, 2)

    def test_a_failing_stream_does_not_stop_the_process_figures(self):
        class Broken(FakeStream):
            def start(self):
                raise OSError("no FSEvents here")

            @staticmethod
            def current_event_id():
                raise OSError("no FSEvents here")

        watched = exporter.Monitor({}, stream_class=Broken, sample=lambda: {"pid": 103})
        watched.tick()
        got = samples(watched.metrics())
        self.assertEqual(got["fseventsd_pid"], 103)
        self.assertEqual(got["fseventsd_monitor_stream_up"], 0)
        self.assertNotIn("fseventsd_event_ids_total", got)

    def test_the_root_census_is_served_only_while_fresh(self):
        now = [5000.0]
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "clients.json")
            watched = monitor({"clients_file": path, "clients_max_age": 1800}, now=now)
            self.assertNotIn("fseventsd_client_ports", watched.metrics())
            census = {"timestamp": 4000.0, "fseventsd_pid": 103,
                      "clients": {"Finder": {"processes": 1, "ports": 2},
                                  "bazel(mono)": {"processes": 4, "ports": 9, "queued": 7}}}
            Path(path).write_text(json.dumps(census))
            got = samples(watched.metrics())
            self.assertEqual(got['fseventsd_client_ports{process="bazel(mono)"}'], 9)
            self.assertEqual(got['fseventsd_client_processes{process="bazel(mono)"}'], 4)
            self.assertEqual(got['fseventsd_client_ports{process="Finder"}'], 2)
            self.assertEqual(got['fseventsd_client_queued_messages{process="bazel(mono)"}'], 7)
            self.assertEqual(got['fseventsd_client_queued_messages{process="Finder"}'], 0)
            self.assertEqual(got["fseventsd_clients_timestamp_seconds"], 4000.0)
            now[0] = 4000.0 + 1801
            self.assertNotIn("fseventsd_client_ports", watched.metrics())
            now[0] = 5000.0
            for broken in ("", "[]", '{"timestamp": "soon"}', '{"timestamp": 4000, "clients": {"x": 1}}'):
                Path(path).write_text(broken)
                self.assertNotIn("fseventsd_client_ports", watched.metrics())

    def test_the_census_is_capped(self):
        now = [100.0]
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "clients.json")
            Path(path).write_text(json.dumps({"timestamp": 100.0, "clients": {
                f"process-{index}": {"processes": 1, "ports": index} for index in range(500)}}))
            watched = monitor({"clients_file": path}, now=now)
            names = [key for key in samples(watched.metrics()) if key.startswith("fseventsd_client_ports")]
            self.assertEqual(len(names), exporter.MAX_CLIENT_NAMES)
            self.assertIn('fseventsd_client_ports{process="process-499"}', names)

    def test_metrics_are_served_on_loopback_and_nothing_else_is(self):
        watched = monitor({"sample_interval": 3600, "port": 0, "listen_address": "",
                           "log_stream": False})
        _monitor, server = exporter.start(watched.config, watched)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            url = f"http://127.0.0.1:{server.server_address[1]}"
            with urllib.request.urlopen(url + "/metrics", timeout=10) as response:
                self.assertEqual(response.status, 200)
                self.assertIn("text/plain", response.headers["Content-Type"])
                self.assertIn("fseventsd_up", response.read().decode())
            with self.assertRaises(urllib.error.HTTPError) as refused:
                urllib.request.urlopen(url + "/", timeout=10)
            self.assertEqual(refused.exception.code, 404)
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual(server.server_address[0], "127.0.0.1")


class LogFollowerTest(unittest.TestCase):
    def follow(self, lines, names=None, seconds_apart=0.5):
        looked_up, now = [], [0.0]

        def lookup(pid):
            looked_up.append(pid)
            return (names or {}).get(pid, "exited")

        follower = exporter.LogFollower(lookup=lookup, clock=lambda: now[0])
        for line in lines.splitlines():
            now[0] += seconds_apart
            follower.handle(line)
        return follower, looked_up

    def test_messages_are_counted_by_kind(self):
        follower, _ = self.follow(LOG_LINES)
        events, _registrations, _up = follower.snapshot()
        self.assertEqual(events, {
            "event_table_too_large": 1,
            "mount_path_unresolved": 1,
            "disk_logger_open_failed": 1,
            "event_logs_out_of_sync": 1,
            "events_after_unmount": 1,
            "volume_without_logging": 1,
            "client_purge_failed": 1,
            "client_register_failed": 0,
            # fseventsd_realpath and disk_logger_callback.
            "other": 2,
        })

    def test_every_kind_is_exported_from_zero(self):
        got = samples(monitor().metrics())
        for name, _phrase in exporter.LOG_EVENTS:
            self.assertEqual(got[f'fseventsd_log_events_total{{event="{name}"}}'], 0)
        self.assertEqual(got["fseventsd_monitor_log_stream_up"], 0)

    def test_registrations_are_counted_by_command_with_one_lookup_per_process(self):
        follower, looked_up = self.follow(LOG_LINES, {"90209": "node", "90983": "codex-aarch64-apple-darwin"})
        self.assertEqual(follower.snapshot()[1], {"node": 2, "codex-aarch64-apple-darwin": 1})
        self.assertEqual(looked_up, ["90209", "90983"])
        watched = monitor()
        watched.log = follower
        got = samples(watched.metrics())
        self.assertEqual(got['fseventsd_client_registrations_total{process="node"}'], 2)
        self.assertEqual(got['fseventsd_log_events_total{event="event_table_too_large"}'], 1)

    def test_a_pid_seen_again_much_later_is_looked_up_again(self):
        line = ("2026-11-30 22:31:34.038 E  fseventsd[103:3572340] [com.apple.fsevents:daemon] "
                "fsevent_add_client: no bundle id available for pid 4242\n")
        _follower, looked_up = self.follow(line * 3, seconds_apart=1)
        self.assertEqual(looked_up, ["4242"])
        # Pids are reused within minutes on a host that runs thousands of actions.
        _follower, looked_up = self.follow(line * 3, seconds_apart=60)
        self.assertEqual(looked_up, ["4242"] * 3)

    def test_the_set_of_command_names_is_bounded(self):
        line = ("2026-11-30 22:31:34.038 E  fseventsd[103:3572340] [com.apple.fsevents:daemon] "
                "fsevent_add_client: no bundle id available for pid %d")
        follower, _ = self.follow("\n".join(line % pid for pid in range(1000, 1100)),
                                  {str(pid): f"tool-{pid}" for pid in range(1000, 1100)})
        registrations = follower.snapshot()[1]
        self.assertEqual(len(registrations), follower.MAX_NAMES + 1)
        self.assertEqual(registrations["other"], 100 - follower.MAX_NAMES)
        self.assertEqual(sum(registrations.values()), 100)
        self.assertLessEqual(len(follower._names), follower.MAX_PIDS)

    def test_a_command_name_is_a_safe_label(self):
        path = "/Users/ci/nativelink/v1.8/work/abc/work/external/node darwin/bin/no\"de\n"
        self.assertEqual(exporter.process_name(7, run=lambda argv: path), "no_de")
        self.assertEqual(exporter.process_name(7, run=lambda argv: ""), "exited")
        self.assertEqual(exporter.process_name(7, run=lambda argv: "(codex-aarch64-ap)\n"), "codex-aarch64-ap")
        self.assertEqual(exporter.process_name(7, run=lambda argv: "/usr/bin/" + "x" * 90 + "\n"), "x" * 40)
        calls = []
        exporter.process_name(4242, run=lambda argv: calls.append(argv) or "node\n")
        self.assertEqual(calls, [["/bin/ps", "-o", "comm=", "-p", "4242"]])

    def test_lines_that_are_not_fseventsd_messages_are_ignored(self):
        follower, looked_up = self.follow("\n".join([
            "", "Timestamp               Ty Process[PID:TID]",
            "2026-11-30 22:56:14.111 Df kernel[0:3a0345f] (apfs) handle_revert_to_snapshot:8236: disk3s1"]))
        events, registrations, _up = follower.snapshot()
        self.assertEqual(sum(events.values()), 0)
        self.assertEqual(registrations, {})
        self.assertEqual(looked_up, [])


class ClientsTest(unittest.TestCase):
    def test_peers_are_counted_by_process_name(self):
        found = clients.census(LSMP_OUTPUT, own_pid=103)
        self.assertEqual(found, {
            "Finder": {"processes": 1, "ports": 2, "queued": 16},
            "Google Chrome Helper": {"processes": 2, "ports": 3, "queued": 3},
            "launchd": {"processes": 1, "ports": 1, "queued": 0},
        })
        # The process with messages waiting comes first.
        self.assertEqual(list(found), ["Finder", "Google Chrome Helper", "launchd"])

    def test_output_without_named_peers_is_an_empty_census(self):
        self.assertEqual(clients.census("", own_pid=103), {})
        self.assertEqual(clients.census("task_for_pid() failed: (null)\n", own_pid=103), {})

    def test_the_census_feeds_the_exporter(self):
        now = [200.0]
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "clients.json")
            clients.write({"timestamp": 200.0, "fseventsd_pid": 103,
                           "clients": clients.census(LSMP_OUTPUT, own_pid=103)}, path)
            self.assertEqual(os.stat(path).st_mode & 0o777, 0o644)
            got = samples(monitor({"clients_file": path}, now=now).metrics())
            self.assertEqual(got['fseventsd_client_processes{process="Google Chrome Helper"}'], 2)
            self.assertEqual(got['fseventsd_client_queued_messages{process="Finder"}'], 16)

    def test_it_is_marked_root_only_and_only_reads(self):
        text = (ROOT / "fseventsd/fseventsd_clients.py").read_text()
        self.assertTrue(text.split('"""')[1].startswith("ROOT ONLY"))
        self.assertIn("os.geteuid() != 0", text)
        self.assertNotRegex(text, r"\b(kill|killall|launchctl|kickstart)\b")
        self.assertEqual(exporter.DEFAULTS["clients_file"], clients.OUTPUT)


class WatchdogTest(unittest.TestCase):
    MIB = 1 << 20

    def test_footprint_measurement_matches_exporter(self):
        self.assertEqual(watchdog.parse_top(TOP_OUTPUT)["phys_footprint_bytes"],
                         exporter.parse_top(TOP_OUTPUT)["phys_footprint_bytes"])
        self.assertEqual(watchdog.parse_top(TOP_OUTPUT)["compressed_bytes"],
                         exporter.parse_top(TOP_OUTPUT)["compressed_bytes"])
        for text in ("0B", "4032K", "27M", "512M", "19G", "1376K+", "N/A", ""):
            self.assertEqual(watchdog.parse_size(text), exporter.parse_size(text), text)
        calls = []

        def run(argv):
            calls.append(argv)
            return {"pgrep": "103\n", "top": TOP_OUTPUT}[os.path.basename(argv[0])]

        got = watchdog.sample_process(run)
        self.assertEqual(got, {"pid": 103, "phys_footprint_bytes": 27 * self.MIB,
                               "compressed_bytes": 22 * self.MIB})
        self.assertEqual([os.path.basename(argv[0]) for argv in calls], ["pgrep", "top"])
        self.assertIsNone(watchdog.sample_process(lambda argv: ""))

    def test_under_or_at_threshold_does_not_restart(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            kills = []
            logs = []
            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "state_file": state_path}
            for footprint in (37 * self.MIB, 512 * self.MIB):
                result = watchdog.run_once(
                    config,
                    sample=lambda fp=footprint: {"pid": 103, "phys_footprint_bytes": fp},
                    kill=lambda: kills.append(1) or (0, ""),
                    clock=lambda: 1796100000.0,
                    log=logs.append,
                )
                self.assertEqual(result["action"], "ok")
                self.assertEqual(result["state"]["restarts_total"], 0)
                self.assertEqual(result["state"]["rate_limited"], 0)
            self.assertEqual(kills, [])
            self.assertEqual(logs, [])
            self.assertEqual(os.stat(state_path).st_mode & 0o777, 0o644)

    def test_over_threshold_restarts_verifies_recovery_and_logs_before_after(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            samples_seq = iter([
                {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                # Still exiting on first poll, then absent, then relaunched with new PID.
                {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                None,
                {"pid": 4821, "phys_footprint_bytes": 6 * self.MIB},
            ])
            kills = []
            logs = []
            mono = [0.0]

            def fake_sleep(seconds):
                mono[0] += seconds

            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "verify_timeout_seconds": 5.0, "verify_poll_seconds": 0.25,
                      "state_file": state_path}
            result = watchdog.run_once(
                config,
                sample=lambda: next(samples_seq),
                kill=lambda: kills.append("killall") or (0, ""),
                clock=lambda: 1796100000.0,
                mono=lambda: mono[0],
                sleep=fake_sleep,
                log=logs.append,
            )
            self.assertEqual(result["action"], "restarted")
            self.assertEqual(kills, ["killall"])
            state = result["state"]
            self.assertEqual(state["restarts_total"], 1)
            self.assertEqual(state["last_restart_timestamp_seconds"], 1796100000.0)
            self.assertEqual(state["last_restart_before_bytes"], 600 * self.MIB)
            self.assertEqual(state["last_restart_after_bytes"], 6 * self.MIB)
            self.assertEqual(state["rate_limited"], 0)
            self.assertEqual(state["rate_limited_total"], 0)
            self.assertEqual(len(logs), 1)
            self.assertIn("pid 103 -> 4821", logs[0])
            self.assertIn("600.0 MiB", logs[0])
            self.assertIn("6.0 MiB", logs[0])
            self.assertIn("512.0 MiB", logs[0])

    def test_repeated_breaches_within_rate_limit_window_alert_without_looping(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            now = [1796100000.0]
            kills = []
            logs = []
            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "verify_timeout_seconds": 5.0, "verify_poll_seconds": 0.25,
                      "state_file": state_path}

            # 1. First breach triggers a restart.
            first_seq = iter([
                {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                {"pid": 204, "phys_footprint_bytes": 5 * self.MIB},
            ])
            first = watchdog.run_once(
                config, sample=lambda: next(first_seq),
                kill=lambda: kills.append(now[0]) or (0, ""),
                clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(first["action"], "restarted")
            self.assertEqual(len(kills), 1)

            # 2. Breach 3 minutes later is suppressed and raises an alert.
            now[0] += 180
            second = watchdog.run_once(
                config, sample=lambda: {"pid": 204, "phys_footprint_bytes": 550 * self.MIB},
                kill=lambda: kills.append(now[0]) or (0, ""),
                clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(second["action"], "rate_limited")
            self.assertEqual(len(kills), 1)
            self.assertEqual(second["state"]["restarts_total"], 1)
            self.assertEqual(second["state"]["rate_limited"], 1)
            self.assertEqual(second["state"]["rate_limited_total"], 1)
            self.assertEqual(second["state"]["last_rate_limited_timestamp_seconds"], now[0])
            self.assertIn("ALERT:", logs[-1])
            self.assertIn("rate-limited", logs[-1])

            # 3. Another breach 3 minutes after that still does not loop.
            now[0] += 180
            third = watchdog.run_once(
                config, sample=lambda: {"pid": 204, "phys_footprint_bytes": 700 * self.MIB},
                kill=lambda: kills.append(now[0]) or (0, ""),
                clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(third["action"], "rate_limited")
            self.assertEqual(len(kills), 1)
            self.assertEqual(third["state"]["restarts_total"], 1)
            self.assertEqual(third["state"]["rate_limited"], 1)
            self.assertEqual(third["state"]["rate_limited_total"], 2)

            # 4. A healthy check clears the active gauge while keeping the counter.
            now[0] += 180
            healthy = watchdog.run_once(
                config, sample=lambda: {"pid": 204, "phys_footprint_bytes": 30 * self.MIB},
                kill=lambda: kills.append(now[0]) or (0, ""),
                clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(healthy["action"], "ok")
            self.assertEqual(healthy["state"]["rate_limited"], 0)
            self.assertEqual(healthy["state"]["rate_limited_total"], 2)

            # 5. Once the 30-minute window has elapsed, another breach restarts cleanly.
            now[0] = 1796100000.0 + 1800
            again_seq = iter([
                {"pid": 204, "phys_footprint_bytes": 580 * self.MIB},
                {"pid": 309, "phys_footprint_bytes": 6 * self.MIB},
            ])
            again = watchdog.run_once(
                config, sample=lambda: next(again_seq),
                kill=lambda: kills.append(now[0]) or (0, ""),
                clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(again["action"], "restarted")
            self.assertEqual(len(kills), 2)
            self.assertEqual(again["state"]["restarts_total"], 2)
            self.assertEqual(again["state"]["rate_limited"], 0)
            self.assertEqual(again["state"]["rate_limited_total"], 2)

    def test_restart_failure_records_error_and_prevents_spin(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            logs = []
            mono = [0.0]
            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "verify_timeout_seconds": 1.0, "verify_poll_seconds": 0.5,
                      "state_file": state_path}
            # fseventsd never comes back with a new PID.
            result = watchdog.run_once(
                config,
                sample=lambda: {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                kill=lambda: (0, ""),
                clock=lambda: 1796100000.0,
                mono=lambda: mono[0],
                sleep=lambda s: mono.__setitem__(0, mono[0] + s),
                log=logs.append,
            )
            self.assertEqual(result["action"], "restart_failed")
            self.assertEqual(result["state"]["restarts_total"], 0)
            self.assertEqual(result["state"]["restart_failures_total"], 1)
            self.assertEqual(result["state"]["last_restart_timestamp_seconds"], 1796100000.0)
            self.assertIn("ERROR:", logs[-1])

            # Non-zero killall exit also records a failure without crashing.
            state_path2 = os.path.join(directory, "state2.json")
            config2 = dict(config, state_file=state_path2)
            result2 = watchdog.run_once(
                config2,
                sample=lambda: {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                kill=lambda: (1, "No matching processes"),
                clock=lambda: 1796100000.0,
                log=logs.append,
            )
            self.assertEqual(result2["action"], "restart_failed")
            self.assertEqual(result2["state"]["restart_failures_total"], 1)
            self.assertIn("killall fseventsd failed", logs[-1])

    def test_failed_pre_restart_write_aborts_without_killall(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            kills = []
            logs = []
            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "state_file": state_path}

            def boom(_state, _path):
                raise OSError("disk full")

            with self.assertRaises(OSError):
                watchdog.run_once(
                    config,
                    sample=lambda: {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                    kill=lambda: kills.append("killall") or (0, ""),
                    clock=lambda: 1796100000.0, log=logs.append, persist=boom,
                )
            self.assertEqual(kills, [])
            self.assertTrue(any("persist restart-attempt timestamp" in line for line in logs))
            self.assertFalse(os.path.exists(state_path))

    def test_resumes_from_persisted_pending_restart_attempt(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "verify_timeout_seconds": 1.0, "verify_poll_seconds": 0.5,
                      "state_file": state_path}
            pending = watchdog.empty_state(config)
            pending.update({
                "timestamp": 1796100000.0,
                "last_restart_timestamp_seconds": 1796100000.0,
                "last_restart_before_bytes": 600 * self.MIB,
                "pending_restart_old_pid": 103,
                "last_action": "restart_pending",
            })
            watchdog.write_state(pending, state_path)
            kills = []
            credited = watchdog.run_once(
                config,
                sample=lambda: {"pid": 204, "phys_footprint_bytes": 6 * self.MIB},
                kill=lambda: kills.append("killall") or (0, ""),
                clock=lambda: 1796100180.0, log=lambda _: None,
            )
            self.assertEqual(credited["action"], "restarted")
            self.assertEqual(kills, [])
            self.assertEqual(credited["state"]["restarts_total"], 1)
            self.assertEqual(credited["state"]["pending_restart_old_pid"], 0)
            self.assertEqual(credited["state"]["last_action"], "restarted")
            self.assertEqual(credited["state"]["last_restart_timestamp_seconds"], 1796100000.0)

            failed_path = os.path.join(directory, "pending-fail.json")
            failed_pending = dict(pending, pending_restart_old_pid=103)
            watchdog.write_state(failed_pending, failed_path)
            config_fail = dict(config, state_file=failed_path)
            mono = [0.0]
            failed = watchdog.run_once(
                config_fail,
                sample=lambda: {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                kill=lambda: kills.append("killall") or (0, ""),
                clock=lambda: 1796100180.0,
                mono=lambda: mono[0],
                sleep=lambda s: mono.__setitem__(0, mono[0] + s),
                log=lambda _: None,
            )
            self.assertEqual(failed["action"], "restart_failed")
            self.assertEqual(kills, [])
            self.assertEqual(failed["state"]["restart_failures_total"], 1)
            self.assertEqual(failed["state"]["last_action"], "restart_failed")
            # Cooldown from the pending timestamp still suppresses another kill.
            later = watchdog.run_once(
                config_fail,
                sample=lambda: {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                kill=lambda: kills.append("killall") or (0, ""),
                clock=lambda: 1796100180.0, log=lambda _: None,
            )
            self.assertEqual(later["action"], "rate_limited")
            self.assertEqual(kills, [])

    def test_missing_process_or_footprint_and_dry_run_take_no_destructive_action(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            kills = []
            logs = []
            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "state_file": state_path}
            for sample_value in (None, {"pid": 103}):
                result = watchdog.run_once(
                    config, sample=lambda v=sample_value: v,
                    kill=lambda: kills.append(1) or (0, ""),
                    clock=lambda: 1796100000.0, log=logs.append,
                )
                self.assertEqual(result["action"], "unavailable")
            self.assertEqual(kills, [])

            dry_state = os.path.join(directory, "dry.json")
            dry = watchdog.run_once(
                dict(config, state_file=dry_state),
                sample=lambda: {"pid": 103, "phys_footprint_bytes": 900 * self.MIB},
                kill=lambda: kills.append(1) or (0, ""),
                clock=lambda: 1796100000.0, dry_run=True, log=logs.append,
            )
            self.assertEqual(dry["action"], "restart")
            self.assertEqual(kills, [])
            self.assertFalse(os.path.exists(dry_state))
            self.assertIn("DRY RUN:", logs[-1])

    def test_unavailable_health_is_shared_by_exporter_and_installer(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            steps = watchdog_installer.plan(root=root)
            for key in ("plist_path", "script_path"):
                steps[key].parent.mkdir(parents=True, exist_ok=True)
                steps[key].touch()
            steps["script_path"].chmod(0o755)
            now = [1796100000.0]
            config = {"state_file": str(steps["state_file"])}
            watched = monitor({"watchdog_file": str(steps["state_file"]),
                               "watchdog_plist": str(steps["plist_path"]),
                               "watchdog_script": str(steps["script_path"])}, now=now)
            def verify():
                return installer.verify_host(
                    watchdog_steps=steps, now=lambda: now[0],
                    check_launchctl=lambda: (True, ""),
                    fetch_metrics=lambda _: watched.metrics() + "fseventsd_up 1\n")
            for count in range(1, 4):
                state = watchdog.run_once(config, sample=lambda: None,
                                          clock=lambda: now[0], log=lambda _: None)["state"]
                self.assertEqual(state["consecutive_measurement_failures"], count)
                self.assertEqual(samples(watched.metrics())["fseventsd_watchdog_up"],
                                 1 if count == 1 else 0)
                if count == 1:
                    verify()
                else:
                    with self.assertRaisesRegex(RuntimeError, "cannot measure"):
                        verify()
                now[0] += 180
            watchdog.run_once(config, sample=lambda: {"pid": 103, "phys_footprint_bytes": 1},
                              clock=lambda: now[0], log=lambda _: None)
            verify()
            steps["plist_path"].unlink()
            self.assertEqual(samples(watched.metrics())["fseventsd_watchdog_installed"], 0)
            # Overriding only state still checks the default installation paths.
            from unittest.mock import patch
            with patch.object(exporter.os.path, "isfile", return_value=False) as isfile:
                self.assertFalse(monitor({"watchdog_file": str(steps["state_file"])}).watchdog_installed())
                isfile.assert_called_with(exporter.DEFAULTS["watchdog_plist"])

    def test_invalid_and_incomplete_state_never_reports_healthy(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "state.json"
            plist = Path(directory) / "wd.plist"
            script = Path(directory) / "wd.py"
            plist.touch()
            script.touch()
            watched = monitor({"watchdog_file": str(path), "watchdog_plist": str(plist),
                               "watchdog_script": str(script)}, now=[1000.0])
            for overrides in ({"last_action": ""}, {"last_action": "restart_pending"},
                              {"last_action": "restart_failed"}, {"timestamp": 1},
                              {"timestamp": float("nan")}, {"timestamp": 2000},
                              {"last_action": "unavailable"}):
                state = dict(watchdog.empty_state(watchdog.DEFAULTS),
                             timestamp=1000.0, last_action="ok")
                state.update(overrides)
                path.write_text(json.dumps(state))
                with self.subTest(overrides=overrides):
                    self.assertEqual(samples(watched.metrics())["fseventsd_watchdog_up"], 0)
                    with self.assertRaises(RuntimeError):
                        watchdog.check_state_file(path, wait_seconds=0, clock=lambda: 1000.0)

    def test_force_kill_targets_old_pid_and_tolerates_exit_race(self):
        from unittest.mock import patch
        import errno
        import signal
        with patch.object(watchdog.os, "kill") as kill:
            self.assertEqual(watchdog.force_kill_fseventsd(103), (0, ""))
            kill.assert_called_once_with(103, signal.SIGKILL)
        with patch.object(watchdog.os, "kill", side_effect=OSError(errno.ESRCH, "gone")):
            self.assertEqual(watchdog.force_kill_fseventsd(103), (0, ""))
        with patch.object(watchdog.os, "kill", side_effect=PermissionError("denied")):
            self.assertEqual(watchdog.force_kill_fseventsd(103)[0], 1)


    def test_watchdog_state_feeds_exporter_and_corrupt_state_is_tolerated(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            config = {"threshold_bytes": 512 * self.MIB, "min_restart_interval_seconds": 1800,
                      "state_file": state_path}
            # Absent state file: exporter always emits fseventsd_watchdog_up=0,
            # while omitting per-run counters until a state file exists.
            # Pin plist/script to missing temp paths: Mac remote workers have
            # the real LaunchDaemon installed, and linux-sandbox still sees
            # those host paths.
            now = [1796100180.0]
            watched = monitor({
                "watchdog_file": state_path,
                "watchdog_plist": os.path.join(directory, "absent.plist"),
                "watchdog_script": os.path.join(directory, "absent.py"),
            }, now=now)
            absent = samples(watched.metrics())
            self.assertEqual(absent["fseventsd_watchdog_up"], 0)
            self.assertEqual(absent["fseventsd_watchdog_installed"], 0)
            self.assertNotIn("fseventsd_watchdog_restarts_total", watched.metrics())

            plist = Path(directory) / "installed.plist"
            script = Path(directory) / "installed.py"
            plist.touch()
            script.touch()
            watched = monitor({"watchdog_file": state_path, "watchdog_plist": str(plist),
                               "watchdog_script": str(script)}, now=now)

            # After a restart and a rate-limited breach, exporter serves every metric.
            seq = iter([
                {"pid": 103, "phys_footprint_bytes": 600 * self.MIB},
                {"pid": 204, "phys_footprint_bytes": 5 * self.MIB},
            ])
            watchdog.run_once(config, sample=lambda: next(seq), kill=lambda: (0, ""),
                              clock=lambda: 1796100000.0, log=lambda _: None)
            watchdog.run_once(config, sample=lambda: {"pid": 204, "phys_footprint_bytes": 550 * self.MIB},
                              kill=lambda: (0, ""), clock=lambda: 1796100180.0, log=lambda _: None)
            got = samples(watched.metrics())
            self.assertEqual(got["fseventsd_watchdog_restarts_total"], 1)
            self.assertEqual(got["fseventsd_watchdog_last_restart_timestamp_seconds"], 1796100000.0)
            self.assertEqual(got["fseventsd_watchdog_rate_limited"], 1)
            self.assertEqual(got["fseventsd_watchdog_rate_limited_total"], 1)
            self.assertEqual(got["fseventsd_watchdog_restart_failures_total"], 0)
            self.assertEqual(got["fseventsd_watchdog_last_check_timestamp_seconds"], 1796100180.0)
            self.assertEqual(got["fseventsd_watchdog_threshold_bytes"], 512 * self.MIB)
            self.assertEqual(got["fseventsd_watchdog_up"], 1)

            # Explicit plist/script paths: removing the plist drops installed & up to 0
            # immediately even while state.json is fresh.
            plist_path = os.path.join(directory, "wd.plist")
            script_path = os.path.join(directory, "wd.py")
            Path(plist_path).write_text("<plist/>")
            Path(script_path).write_text("#!/usr/bin/env python3\n")
            with_paths = monitor({"watchdog_file": state_path,
                                  "watchdog_plist": plist_path,
                                  "watchdog_script": script_path}, now=now)
            self.assertEqual(samples(with_paths.metrics())["fseventsd_watchdog_up"], 1)
            os.unlink(plist_path)
            uninstalled = samples(with_paths.metrics())
            self.assertEqual(uninstalled["fseventsd_watchdog_installed"], 0)
            self.assertEqual(uninstalled["fseventsd_watchdog_up"], 0)

            # Stale state (watchdog disabled/crashed) keeps last-check visible
            # but forces the active rate-limited gauge to 0.
            now = [1796100180.0 + exporter.DEFAULTS["watchdog_max_age"] + 1]
            stale = samples(monitor({"watchdog_file": state_path}, now=now).metrics())
            self.assertEqual(stale["fseventsd_watchdog_up"], 0)
            self.assertEqual(stale["fseventsd_watchdog_rate_limited"], 0)
            self.assertEqual(stale["fseventsd_watchdog_rate_limited_total"], 1)
            self.assertEqual(stale["fseventsd_watchdog_last_check_timestamp_seconds"], 1796100180.0)

            # Corrupt JSON sets fseventsd_watchdog_up=0 and is recovered on the next check.
            for broken in ("", "[]", '{"restarts_total": "many"}'):
                Path(state_path).write_text(broken)
                broken_samples = samples(watched.metrics())
                self.assertEqual(broken_samples["fseventsd_watchdog_up"], 0)
                self.assertNotIn("fseventsd_watchdog_restarts_total", watched.metrics())
            recovered = watchdog.run_once(
                config, sample=lambda: {"pid": 204, "phys_footprint_bytes": 30 * self.MIB},
                kill=lambda: (0, ""), clock=lambda: 1796100360.0, log=lambda _: None)
            self.assertEqual(recovered["action"], "ok")
            now[0] = 1796100360.0
            self.assertEqual(samples(watched.metrics())["fseventsd_watchdog_restarts_total"], 0)

    def test_proc_rusage_fast_path_skips_top_and_falls_back_on_eperm(self):
        calls = []

        def run(argv):
            calls.append(os.path.basename(argv[0]))
            return {"pgrep": "103\n", "top": TOP_OUTPUT}[os.path.basename(argv[0])]

        direct = watchdog.sample_process(
            run=run,
            rusage=lambda pid: {"phys_footprint_bytes": 640 * self.MIB,
                                "resident_bytes": 48 * self.MIB} if pid == 103 else {},
        )
        self.assertEqual(direct, {"pid": 103, "phys_footprint_bytes": 640 * self.MIB,
                                  "resident_bytes": 48 * self.MIB})
        self.assertEqual(calls, ["pgrep"])

        calls.clear()
        fallback = watchdog.sample_process(run=run, rusage=lambda _pid: {})
        self.assertEqual(fallback, {"pid": 103, "phys_footprint_bytes": 27 * self.MIB,
                                    "compressed_bytes": 22 * self.MIB})
        self.assertEqual(calls, ["pgrep", "top"])

    def test_hysteresis_holds_rate_limited_until_clear_threshold_and_sigkill_escalates(self):
        with tempfile.TemporaryDirectory() as directory:
            state_path = os.path.join(directory, "state.json")
            now = [1796100000.0]
            mono = [0.0]
            signals = []
            logs = []
            config = {
                "threshold_bytes": 512 * self.MIB,
                "clear_threshold_bytes": 384 * self.MIB,
                "min_restart_interval_seconds": 1800,
                "sigterm_grace_seconds": 15.0,
                "verify_timeout_seconds": 30.0,
                "verify_poll_seconds": 5.0,
                "state_file": state_path,
            }
            # 1. Wedged fseventsd ignores SIGTERM for 15s, then SIGKILL respawns it.
            samples_seq = iter([
                {"pid": 103, "phys_footprint_bytes": 20 * 1024 * self.MIB,
                 "resident_bytes": 4500 * self.MIB},
                {"pid": 103, "phys_footprint_bytes": 20 * 1024 * self.MIB},
                {"pid": 103, "phys_footprint_bytes": 20 * 1024 * self.MIB},
                {"pid": 103, "phys_footprint_bytes": 20 * 1024 * self.MIB},
                {"pid": 103, "phys_footprint_bytes": 20 * 1024 * self.MIB},
                {"pid": 512, "phys_footprint_bytes": 6 * self.MIB},
            ])
            first = watchdog.run_once(
                config,
                sample=lambda: next(samples_seq),
                kill=lambda: signals.append("TERM") or (0, ""),
                force_kill=lambda pid: signals.append(("KILL", pid)) or (0, ""),
                clock=lambda: now[0],
                mono=lambda: mono[0],
                sleep=lambda s: mono.__setitem__(0, mono[0] + s),
                log=logs.append,
            )
            self.assertEqual(first["action"], "restarted")
            self.assertEqual(signals, ["TERM", ("KILL", 103)])
            self.assertTrue(any("escalated to SIGKILL" in line for line in logs))
            self.assertTrue(any("rss 4500.0 MiB" in line for line in logs))

            # 2. Breach inside cooldown sets rate_limited=1.
            now[0] += 180
            suppressed = watchdog.run_once(
                config,
                sample=lambda: {"pid": 512, "phys_footprint_bytes": 540 * self.MIB},
                kill=lambda: (0, ""), clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(suppressed["state"]["rate_limited"], 1)
            self.assertEqual(suppressed["state"]["rate_limited_total"], 1)

            # 3. Dipping to 450 MiB (above 384 MiB clear threshold) holds rate_limited=1
            #    without incrementing rate_limited_total.
            now[0] += 180
            in_band = watchdog.run_once(
                config,
                sample=lambda: {"pid": 512, "phys_footprint_bytes": 450 * self.MIB},
                kill=lambda: (0, ""), clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(in_band["action"], "ok")
            self.assertEqual(in_band["state"]["rate_limited"], 1)
            self.assertEqual(in_band["state"]["rate_limited_total"], 1)

            # 4. Dropping to 384 MiB clears rate_limited=0.
            now[0] += 180
            cleared = watchdog.run_once(
                config,
                sample=lambda: {"pid": 512, "phys_footprint_bytes": 384 * self.MIB},
                kill=lambda: (0, ""), clock=lambda: now[0], log=logs.append,
            )
            self.assertEqual(cleared["action"], "ok")
            self.assertEqual(cleared["state"]["rate_limited"], 0)

    def test_watchdog_is_root_only_and_matches_exporter_state_path(self):
        text = (ROOT / "fseventsd/fseventsd_watchdog.py").read_text()
        self.assertTrue(text.split('"""')[1].startswith("ROOT ONLY"))
        self.assertIn("os.geteuid() != 0", text)
        self.assertEqual(exporter.DEFAULTS["watchdog_file"], watchdog.DEFAULT_STATE_FILE)


class DeploymentTest(unittest.TestCase):
    def test_the_install_plan_keeps_everything_under_the_home_directory(self):
        home = Path("/Users/ci")
        steps = installer.plan(home, "198.51.100.7", overrides={"depth": 3})
        self.assertEqual(steps["config"], {"port": 9112, "listen_address": "198.51.100.7", "depth": 3})
        self.assertEqual(steps["plist_path"],
                         home / "Library/LaunchAgents/com.brianduff.fseventsd-monitor.plist")
        job = steps["job"]
        self.assertEqual(job["Label"], "com.brianduff.fseventsd-monitor")
        self.assertEqual(job["ProgramArguments"], [
            "/usr/bin/python3",
            "/Users/ci/.local/lib/fseventsd-monitor/fseventsd_exporter.py",
            "/Users/ci/.local/lib/fseventsd-monitor/fseventsd-monitor.json"])
        self.assertTrue(job["KeepAlive"] and job["RunAtLoad"])
        self.assertTrue(job["StandardErrorPath"].startswith("/Users/ci/Library/Logs/fseventsd-monitor/"))
        plistlib.loads(plistlib.dumps(job))
        # Every key the installer may write is one the exporter reads.
        self.assertLessEqual(set(steps["config"]), set(exporter.DEFAULTS))
        self.assertEqual(installer.PORT, exporter.DEFAULTS["port"])

    def test_unified_installer_discovers_address_and_fails_loudly_when_watchdog_missing(self):
        text = (ROOT / "fseventsd/install-fseventsd-monitor.py").read_text()
        self.assertIn('f"gui/{os.getuid()}"', text)
        self.assertIn("os.setuid(uid)", text)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            home = root / "Users/ci"
            home.mkdir(parents=True)
            node_args = root / "node_exporter.args"
            node_args.write_text("--web.listen-address=198.51.100.42:9100\n")
            self.assertEqual(
                installer.discover_listen_address(home, node_exporter_args_paths=(node_args,)),
                "198.51.100.42",
            )
            cfg_dir = home / ".local/lib/fseventsd-monitor"
            cfg_dir.mkdir(parents=True)
            (cfg_dir / "fseventsd-monitor.json").write_text(
                json.dumps({"listen_address": "198.51.100.99", "port": 9112})
            )
            self.assertEqual(
                installer.discover_listen_address(home, node_exporter_args_paths=(node_args,)),
                "198.51.100.99",
            )
            self.assertEqual(
                installer.discover_listen_address(
                    home, explicit="198.51.100.7", node_exporter_args_paths=(node_args,)
                ),
                "198.51.100.7",
            )

            wd_steps = watchdog_installer.plan(root=root)
            repo_wd = ROOT / "fseventsd/fseventsd_watchdog.py"
            good_metrics = (
                "fseventsd_up 1\n"
                "fseventsd_pid 103\n"
                "fseventsd_watchdog_installed 1\n"
                "fseventsd_watchdog_up 1\n"
            )

            # 1. Missing plist fails loudly.
            with self.assertRaisesRegex(RuntimeError, "NOT installed"):
                installer.verify_host(
                    watchdog_steps=wd_steps, repo_watchdog_script=repo_wd,
                    now=1796100100.0, fetch_metrics=lambda _p: good_metrics,
                    check_launchctl=lambda: (True, ""),
                )

            # 2. Plist present, script missing or drifted fails loudly.
            wd_steps["plist_path"].parent.mkdir(parents=True, exist_ok=True)
            wd_steps["plist_path"].write_text("<plist/>")
            wd_steps["script_path"].parent.mkdir(parents=True, exist_ok=True)
            wd_steps["script_path"].write_text("#!/usr/bin/env python3\n# outdated\n")
            wd_steps["script_path"].chmod(0o755)
            with self.assertRaisesRegex(RuntimeError, "differs from repository copy"):
                installer.verify_host(
                    watchdog_steps=wd_steps, repo_watchdog_script=repo_wd,
                    now=1796100100.0, fetch_metrics=lambda _p: good_metrics,
                    check_launchctl=lambda: (True, ""),
                )

            # 3. Matching script, but state missing / stale / restart_failed fails loudly.
            wd_steps["script_path"].write_bytes(repo_wd.read_bytes())
            wd_steps["script_path"].chmod(0o755)
            with self.assertRaisesRegex(RuntimeError, "state file .* is missing"):
                installer.verify_host(
                    watchdog_steps=wd_steps, repo_watchdog_script=repo_wd,
                    now=1796100100.0, fetch_metrics=lambda _p: good_metrics,
                    check_launchctl=lambda: (True, ""),
                )

            wd_steps["state_file"].parent.mkdir(parents=True, exist_ok=True)
            wd_steps["state_file"].write_text(
                json.dumps({"timestamp": 1796099000.0, "last_action": "ok"})
            )
            with self.assertRaisesRegex(RuntimeError, "is stale"):
                installer.verify_host(
                    watchdog_steps=wd_steps, repo_watchdog_script=repo_wd,
                    now=1796100100.0, fetch_metrics=lambda _p: good_metrics,
                    check_launchctl=lambda: (True, ""),
                )

            wd_steps["state_file"].write_text(
                json.dumps({"timestamp": 1796100090.0, "last_action": "restart_failed"})
            )
            with self.assertRaisesRegex(RuntimeError, "restart_failed"):
                installer.verify_host(
                    watchdog_steps=wd_steps, repo_watchdog_script=repo_wd,
                    now=1796100100.0, fetch_metrics=lambda _p: good_metrics,
                    check_launchctl=lambda: (True, ""),
                )

            # 4. Exporter reporting fseventsd_watchdog_up=0 fails loudly.
            wd_steps["state_file"].write_text(
                json.dumps({"timestamp": 1796100090.0, "last_action": "ok"})
            )
            with self.assertRaisesRegex(RuntimeError, "fseventsd_watchdog_up != 1"):
                installer.verify_host(
                    watchdog_steps=wd_steps, repo_watchdog_script=repo_wd,
                    now=1796100100.0,
                    fetch_metrics=lambda _p: good_metrics.replace("fseventsd_watchdog_up 1",
                                                                  "fseventsd_watchdog_up 0"),
                    check_launchctl=lambda: (True, ""),
                )

            # 5. Healthy installation passes cleanly.
            verified = installer.verify_host(
                watchdog_steps=wd_steps, repo_watchdog_script=repo_wd,
                now=1796100100.0, fetch_metrics=lambda _p: good_metrics,
                check_launchctl=lambda: (True, ""),
            )
            self.assertIn("fseventsd_watchdog_up 1", verified)

    def test_the_root_daemon_runs_only_the_root_owned_copy(self):
        with (ROOT / "fseventsd/com.brianduff.fseventsd-clients.plist").open("rb") as source:
            job = plistlib.load(source)
        self.assertEqual(job["Label"], "com.brianduff.fseventsd-clients")
        self.assertEqual(job["ProgramArguments"],
                         ["/usr/bin/python3", "/usr/local/libexec/fseventsd-monitor/fseventsd_clients.py"])
        self.assertEqual(job["StartInterval"], 300)
        # The exporter must not call a census stale between two runs.
        self.assertGreater(exporter.DEFAULTS["clients_max_age"], 2 * job["StartInterval"])

    def test_the_watchdog_install_plan_uses_root_owned_system_paths(self):
        steps = watchdog_installer.plan()
        self.assertEqual(steps["script_path"], Path("/usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py"))
        self.assertEqual(steps["config_path"], Path("/usr/local/libexec/fseventsd-monitor/fseventsd-watchdog.json"))
        self.assertEqual(steps["plist_path"], Path("/Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist"))
        self.assertEqual(steps["state_file"], Path(watchdog.DEFAULT_STATE_FILE))
        self.assertEqual(steps["config"], {
            "threshold_bytes": 512 << 20,
            "clear_threshold_bytes": 384 << 20,
            "min_restart_interval_seconds": 1800,
            "sigterm_grace_seconds": watchdog.DEFAULTS["sigterm_grace_seconds"],
            "verify_timeout_seconds": watchdog.DEFAULTS["verify_timeout_seconds"],
            "state_file": watchdog.DEFAULT_STATE_FILE,
        })
        self.assertEqual(steps["state_wait_attempts"],
                         watchdog_installer.state_wait_attempts(steps["config"]))
        self.assertGreater(steps["state_wait_attempts"] * watchdog_installer.STATE_WAIT_POLL_SECONDS,
                           steps["config"]["verify_timeout_seconds"])
        job = steps["job"]
        self.assertGreater(exporter.DEFAULTS["watchdog_max_age"], 2 * job["StartInterval"])
        self.assertEqual(job["Label"], "com.brianduff.fseventsd-watchdog")
        self.assertEqual(job["ProgramArguments"], [
            "/usr/bin/python3",
            "/usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py",
            "/usr/local/libexec/fseventsd-monitor/fseventsd-watchdog.json",
        ])
        self.assertTrue(job["RunAtLoad"])
        self.assertEqual(job["StartInterval"], 180)
        self.assertEqual(job["StandardErrorPath"], "/private/var/log/fseventsd-watchdog.log")
        plistlib.loads(plistlib.dumps(job))
        self.assertLessEqual(set(steps["config"]), set(watchdog.DEFAULTS))

        custom = watchdog_installer.plan(threshold_mb=768, clear_threshold_mb=512,
                                         min_restart_interval_minutes=45,
                                         check_interval_seconds=300)
        self.assertEqual(custom["config"]["threshold_bytes"], 768 << 20)
        self.assertEqual(custom["config"]["clear_threshold_bytes"], 512 << 20)
        self.assertEqual(custom["config"]["min_restart_interval_seconds"], 2700)
        self.assertEqual(custom["job"]["StartInterval"], 300)
        for bad in ({"threshold_mb": 0}, {"clear_threshold_mb": 600},
                    {"min_restart_interval_minutes": -1}, {"check_interval_seconds": 30}):
            with self.assertRaises(ValueError):
                watchdog_installer.plan(**bad)

        # wait_for_completed_state ignores restart_pending until final outcome,
        # and raises on restart_failed.
        with tempfile.TemporaryDirectory() as directory:
            sf = Path(directory) / "state.json"
            states = iter([
                {"timestamp": 200.0, "last_action": "restart_pending"},
                {"timestamp": 205.0, "last_action": "restarted"},
            ])
            sf.write_text(json.dumps(next(states)))
            completed = watchdog_installer.wait_for_completed_state(
                sf, 100.0, 5, Path("/var/log/wd.log"),
                sleep=lambda _s: sf.write_text(json.dumps(next(states))),
            )
            self.assertEqual(completed["last_action"], "restarted")
            sf.write_text(json.dumps({"timestamp": 300.0, "last_action": "restart_failed"}))
            with self.assertRaisesRegex(RuntimeError, "restart_failed"):
                watchdog_installer.wait_for_completed_state(
                    sf, 100.0, 2, Path("/var/log/wd.log"), sleep=lambda _s: None
                )

            sf.write_text(json.dumps({"timestamp": 400.0, "last_action": "unavailable",
                                      "consecutive_measurement_failures": 2}))
            with self.assertRaisesRegex(RuntimeError, "cannot measure"):
                watchdog_installer.wait_for_completed_state(
                    sf, 100.0, 2, Path("/var/log/wd.log"), sleep=lambda _s: None)

        text = (ROOT / "fseventsd/install-fseventsd-watchdog.py").read_text()
        self.assertTrue(text.split('"""')[1].startswith("ROOT ONLY"))
        self.assertIn("os.geteuid() != 0", text)

    def test_the_scrape_job_follows_the_mac_inventory(self):
        config = {"global": {"scrape_interval": "15s"}, "scrape_configs": [
            {"job_name": "node", "static_configs": [
                {"targets": ["127.0.0.1:9100"], "labels": {"instance": "hub", "platform": "linux"}},
                {"targets": ["198.51.100.7:9100"], "labels": {"instance": "rascal", "platform": "macos"}},
                {"targets": ["198.51.100.8:9100"], "labels": {"instance": "skaffen", "platform": "macos"}}]},
            {"job_name": "fseventsd", "static_configs": [{"targets": ["stale:1"]}]}]}
        result = scrape.configure(config, job="fseventsd", port=installer.PORT,
                                  scrape_interval="30s", scrape_timeout="10s")
        self.assertEqual([job["job_name"] for job in result["scrape_configs"]], ["node", "fseventsd"])
        self.assertEqual(result["scrape_configs"][1], {
            "job_name": "fseventsd", "scrape_interval": "30s", "scrape_timeout": "10s",
            "static_configs": [
                {"targets": ["198.51.100.7:9112"], "labels": {"instance": "rascal"}},
                {"targets": ["198.51.100.8:9112"], "labels": {"instance": "skaffen"}}]})
        self.assertEqual(result["global"], config["global"])
        # The volume probe's job is still what the helper prepares by default,
        # and the two jobs do not replace each other.
        both = scrape.configure(result)
        self.assertEqual([job["job_name"] for job in both["scrape_configs"]],
                         ["node", "fseventsd", "nativelink-volume"])
        self.assertEqual(both["scrape_configs"][2]["static_configs"][0]["targets"], ["198.51.100.7:9111"])
        # The runbook passes the port the installer writes and these intervals.
        readme = (ROOT / "README.md").read_text()
        self.assertIn(f"--job fseventsd --port {installer.PORT} --scrape-interval 30s --scrape-timeout 10s",
                      readme)


def emitted_metrics():
    """Every metric name the exporter can emit."""
    now = [100.0]
    with tempfile.TemporaryDirectory() as directory:
        clients_path = os.path.join(directory, "clients.json")
        Path(clients_path).write_text(json.dumps(
            {"timestamp": 100.0, "clients": {"x": {"processes": 1, "ports": 1, "queued": 0}}}))
        watchdog_path = os.path.join(directory, "watchdog.json")
        Path(watchdog_path).write_text(json.dumps(watchdog.empty_state(watchdog.DEFAULTS)))
        figures = dict(exporter.parse_ps(PS_OUTPUT), pid=103, **exporter.parse_top(TOP_OUTPUT))
        watched = monitor({"clients_file": clients_path, "watchdog_file": watchdog_path},
                          sample=lambda: figures, now=now)
        watched.tick()
        return set(re.findall(r"^# TYPE (\S+)", watched.metrics(), re.M))


class GrafanaTest(unittest.TestCase):
    dashboard = json.loads((ROOT / "grafana/dashboards/mac-fseventsd.json").read_text())
    alerts = (ROOT / "grafana/alerting/mac-fseventsd.yaml").read_text()
    readme = (ROOT / "README.md").read_text()

    def expressions(self):
        return [target["expr"] for panel in self.dashboard["panels"]
                for target in panel.get("targets", [])]

    def test_the_dashboard_is_provisionable_and_complete(self):
        self.assertEqual(self.dashboard["uid"], "mac-fseventsd")
        ids = [panel["id"] for panel in self.dashboard["panels"]]
        self.assertEqual(len(ids), len(set(ids)))
        for panel in self.dashboard["panels"]:
            if panel["type"] != "row":
                self.assertTrue(panel["targets"] and panel["description"], panel["title"])
                self.assertEqual(panel["datasource"]["uid"], "PBFA97CFB590B2093")
        joined = "\n".join(self.expressions())
        # The panel set the monitoring exists for.
        for needed in ("fseventsd_phys_footprint_bytes", "fseventsd_compressed_bytes",
                       "fseventsd_resident_bytes", "changes(fseventsd_start_time_seconds",
                       "fseventsd_watchdog_up",
                       "fseventsd_watchdog_restarts_total",
                       "fseventsd_watchdog_last_restart_timestamp_seconds",
                       "fseventsd_watchdog_last_check_timestamp_seconds",
                       "fseventsd_watchdog_rate_limited",
                       "fseventsd_watchdog_rate_limited_total",
                       "fseventsd_watchdog_restart_failures_total",
                       "fseventsd_monitor_events_total", "fseventsd_event_ids_total",
                       "fseventsd_client_ports", "fseventsd_client_queued_messages",
                       "fseventsd_monitor_cpu_seconds_total",
                       "fseventsd_log_events_total", "fseventsd_client_registrations_total",
                       "fseventsd_monitor_stream_drops_total"):
            self.assertIn(needed, joined)
        by_host = [panel for panel in self.dashboard["panels"] if panel.get("repeat") == "instance"]
        self.assertEqual(len(by_host), 1)
        self.assertIn("topk(10, sum by (prefix)", by_host[0]["targets"][0]["expr"])

    def test_dashboard_and_alerts_use_only_metrics_the_exporter_emits(self):
        emitted = emitted_metrics()
        rules = "\n".join(line for line in self.alerts.splitlines() if not line.lstrip().startswith("#"))
        used = set(re.findall(r"\bfseventsd_[a-z_]+", "\n".join(self.expressions()) + rules))
        self.assertTrue(used)
        self.assertEqual(used - emitted, set())

    def test_alert_rules_follow_the_provisioning_conventions(self):
        self.assertIn("apiVersion: 1", self.alerts)
        self.assertIn("folder: NativeLink", self.alerts)
        self.assertIn("datasourceUid: PBFA97CFB590B2093", self.alerts)
        self.assertNotIn("executionErrorState", self.alerts)
        uids = re.findall(r"^\s+- uid: (\S+)", self.alerts, re.M)
        self.assertEqual(uids, ["mac-fseventsd-footprint-high", "mac-fseventsd-event-table-overflow",
                                "mac-fseventsd-monitor-missing", "mac-fseventsd-watchdog-missing",
                                "mac-fseventsd-watchdog-rate-limited"])
        self.assertEqual(re.findall(r"^\s+execErrState:\s*(\S+)", self.alerts, re.M), ["Alerting"] * 5)
        # Missing monitoring and missing watchdog both fail closed on noData.
        self.assertEqual(re.findall(r"^\s+noDataState:\s*(\S+)", self.alerts, re.M),
                         ["OK", "OK", "Alerting", "Alerting", "OK"])
        # The overflow rule reads the counter the exporter keeps for that one message.
        self.assertIn('fseventsd_log_events_total{event="event_table_too_large"}', self.alerts)
        self.assertIn("event_table_too_large", dict(exporter.LOG_EVENTS))
        self.assertIn(preview.OVERFLOW_SERIES, self.alerts)
        self.assertIn(preview.WATCHDOG_RATE_LIMITED_SERIES, self.alerts)
        self.assertIn(preview.WATCHDOG_RESTART_FAILURES_SERIES, self.alerts)
        self.assertEqual(set(re.findall(r"dashboardUid: (\S+)", self.alerts)), {"mac-fseventsd"})
        panels = {panel["id"]: panel for panel in self.dashboard["panels"]}
        for panel_id in re.findall(r"panelId: (\d+)", self.alerts):
            self.assertIn(panels[int(panel_id)]["type"], ("timeseries", "stat"))
        self.assertIn("fseventsd_phys_footprint_bytes / fseventsd_monitor_host_memory_bytes", self.alerts)
        # The threshold in the rule is the one the dashboard draws.
        self.assertIn("- 0.125", self.alerts)
        drawn = panels[4]["fieldConfig"]["defaults"]["thresholds"]["steps"][-1]["value"]
        self.assertEqual(drawn, 0.125)

    def test_the_preview_replaces_every_source_series(self):
        expressions = [" ".join(block.split()) for block in
                       re.findall(r"expr: >-\n((?:\s{16,}.*\n)+)", self.alerts)]
        self.assertEqual(len(expressions), 5)
        rules = {uid: {"data": [{"model": {"expr": expr}}]} for uid, expr in zip(
            ("mac-fseventsd-footprint-high", "mac-fseventsd-event-table-overflow",
             "mac-fseventsd-monitor-missing", "mac-fseventsd-watchdog-missing",
             "mac-fseventsd-watchdog-rate-limited"), expressions)}
        cases = list(preview.cases(rules))
        self.assertEqual(len(cases), len(preview.FOOTPRINT_CASES) + len(preview.OVERFLOW_CASES)
                         + len(preview.MONITOR_CASES) + len(preview.WATCHDOG_MISSING_CASES)
                         + len(preview.WATCHDOG_RATE_LIMITED_CASES))
        for _rule, name, expr, _expected in cases:
            # Nothing of the live series is left: the preview cannot read production.
            self.assertNotRegex(expr, r"\bfseventsd_(?!preview_absent)", name)
            self.assertNotIn('up{job="fseventsd"}', expr, name)
        outcomes = {name: expected for _rule, name, _expr, expected in cases}
        self.assertEqual(outcomes["exactly an eighth of RAM, 2 GB of 16 GB"], 0)
        self.assertEqual(outcomes["just over an eighth, 2.1 GB of 16 GB"], 1)
        self.assertEqual(outcomes["no overflow message in the last hour"], 0)
        self.assertEqual(outcomes["one overflow message"], 1)
        self.assertEqual(outcomes["healthy"], 0)
        self.assertEqual(outcomes["scrape failed"], 1)
        self.assertEqual(outcomes["exporter scrapeable and sampling, but top gave no footprint"], 1)
        self.assertEqual(outcomes["watchdog installed and fresh"], 0)
        self.assertEqual(outcomes["watchdog never installed (fseventsd_watchdog_up is 0, no state file)"], 1)
        self.assertEqual(outcomes["old exporter without fseventsd_watchdog_up series"], 1)
        self.assertEqual(outcomes["watchdog state stale (>900 s old)"], 1)
        self.assertEqual(outcomes["watchdog healthy, no rate-limit hits"], 0)
        self.assertEqual(outcomes["watchdog currently suppressing a restart"], 1)
        self.assertEqual(outcomes["watchdog suppressed a restart in the last hour"], 1)
        self.assertEqual(outcomes["watchdog restart failed in the last hour"], 1)
        self.assertEqual(outcomes["watchdog restart failure at the window edge"], 1)
        self.assertEqual(preview.synthetic("fseventsd_up == bool 0", {"fseventsd_up": "vector(0)"}),
                         "vector(0) == bool 0")

    def test_no_address_is_written_into_the_repository(self):
        files = [ROOT / "grafana/dashboards/mac-fseventsd.json", ROOT / "grafana/alerting/mac-fseventsd.yaml",
                 ROOT / "grafana/preview-fseventsd-alerts.py", *sorted(path for path in (ROOT / "fseventsd").iterdir() if path.is_file())]
        self.assertGreaterEqual(len(files), 7)
        for path in files:
            found = set(re.findall(r"\b\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}\b", path.read_text()))
            self.assertEqual(found - {"127.0.0.1"}, set(), path.name)

    def test_the_runbook_covers_install_root_setup_and_grafana(self):
        self.assertIn("## fseventsd monitoring", self.readme)
        for needed in (
                "install-fseventsd-monitor.py",
                "install-fseventsd-monitor.py --check",
                "com.brianduff.fseventsd-monitor",
                "volume-scrape-config.py",
                "promtool check config",
                "preview-fseventsd-alerts.py",
                "/etc/grafana/nativelink-dashboards/",
                "grafana/README.md",
                "prometheus/prometheus.yml",
                "/etc/grafana/provisioning/alerting/mac-fseventsd.yaml",
                # The root-only collector: every sudo command is written out.
                "sudo install -o root -g wheel -m 755",
                "/usr/local/libexec/fseventsd-monitor/fseventsd_clients.py",
                "sudo launchctl bootstrap system /Library/LaunchDaemons/com.brianduff.fseventsd-clients.plist",
                "fseventsd_clients.py --print",
                # The root-only watchdog + unified rollout across all six Macs.
                "install-fseventsd-watchdog.py",
                "com.brianduff.fseventsd-watchdog",
                'fseventsd_watchdog.py" --dry-run',
                "/private/var/db/fseventsd-watchdog/state.json",
                "sudo launchctl bootout system/com.brianduff.fseventsd-watchdog",
                "mac-fseventsd-watchdog-missing",
                "mac-fseventsd-watchdog-rate-limited",
                "for host in zakalwe arbitrary rascal determinist anaplian skaffen; do"):
            self.assertIn(needed, self.readme)
        for name in sorted(path.name for path in (ROOT / "fseventsd").iterdir() if path.is_file()):
            self.assertIn(f"`fseventsd/{name}`", self.readme, name)


if __name__ == "__main__":
    unittest.main()
