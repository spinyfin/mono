"""The CPU reservation on the largest Rust compiles must be one the fleet can serve.

An action that asks for more `cpu_count` than any worker of its operating
system offers is never scheduled and fails after `unsatisfiable_action_timeout_s`.
A value that only one worker can satisfy would funnel every reserved compile
onto that worker. Both are checked against the worker inventory the release
installs, so lowering a host's slots cannot silently strand the reservation.
"""

import json
import os
from pathlib import Path
import re
import unittest

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
REMOTE_EXECUTION = REPO / "tools/remote-execution"

# Reserved compiles must have at least this many workers to run on, so one
# slow or drained host cannot stall them.
MIN_ELIGIBLE_WORKERS = 2


def reserved_cpus():
    text = (REMOTE_EXECUTION / "rust_compile_reservation.bzl").read_text()
    match = re.search(r'^LARGE_RUST_COMPILE_CPUS = "(\d+)"$', text, re.MULTILINE)
    assert match, "LARGE_RUST_COMPILE_CPUS must be a plain quoted integer"
    return int(match[1])


class RustCompileReservationTests(unittest.TestCase):
    def setUp(self):
        hosts = json.loads((REMOTE_EXECUTION / "nativelink/release/hosts.json").read_text())["hosts"]
        self.pools = {"darwin": [], "linux": []}
        for host in hosts:
            self.pools[host["platform"].split("-")[0]].append(host)

    def test_reservation_is_at_least_one_cpu(self):
        self.assertGreaterEqual(reserved_cpus(), 1)

    def test_every_operating_system_has_workers_that_can_serve_it(self):
        cpus = reserved_cpus()
        for family, hosts in self.pools.items():
            eligible = [h["name"] for h in hosts if h["slots"] >= cpus]
            with self.subTest(family=family):
                self.assertGreaterEqual(
                    len(eligible), MIN_ELIGIBLE_WORKERS,
                    f"{cpus} CPUs can be served by only {eligible} of "
                    f"{[(h['name'], h['slots']) for h in hosts]}")

    def test_the_reservation_does_not_need_every_slot_of_a_worker(self):
        # A worker whose whole capacity is one reserved compile could never run
        # it alongside anything else, which is a different trade-off from the one
        # the reservation is meant to make.
        cpus = reserved_cpus()
        for family, hosts in self.pools.items():
            for host in hosts:
                if host["slots"] >= cpus:
                    with self.subTest(host=host["name"]):
                        self.assertGreater(host["slots"], cpus)


if __name__ == "__main__":
    unittest.main()
