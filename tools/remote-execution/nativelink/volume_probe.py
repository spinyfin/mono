#!/usr/bin/env python3
"""Bounded filesystem probes; never wait for a killed, kernel-blocked child."""

import os
import signal
import subprocess
import time


class Probe:
    def __init__(self, path, timeout=2, command=None):
        self.path = path
        self.timeout = timeout
        self.command = command or ["/usr/bin/stat", "-f", "%i", path]
        self.child = None
        self.started = 0
        self.last_success = 0
        self.created = time.time()
        self.up = False
        # "ok" (exit 0), "error" (the stat answered with a failure, such as a
        # missing directory), "timeout" (no answer in time, or a child that
        # is still blocked) or "unavailable" (the probe could not be launched,
        # so nothing was checked). Only a timeout means the volume itself is
        # stalled; "unavailable" means the volume was not checked at all.
        self.kind = "none"
        self.last_response = 0
        self.duration = 0
        self.pending = False

    def start(self):
        # A SIGKILL may remain pending in the kernel. Retain that child and
        # never accumulate replacements while it is still alive.
        if self.child is not None:
            if self.child.poll() is None:
                self.up = False
                self.kind = "timeout"
                return
            self.child = None
        self.started = time.monotonic()
        self.pending = True
        try:
            self.child = subprocess.Popen(
                self.command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL, start_new_session=True, cwd="/",
            )
        except OSError:
            self.up = False
            self.kind = "unavailable"
            self.pending = False

    def poll(self):
        if not self.pending:
            return
        result = self.child.poll()
        self.duration = time.monotonic() - self.started
        if result is not None:
            self.up = result == 0
            self.kind = "ok" if self.up else "error"
            self.last_response = time.time()
            if self.up:
                self.last_success = time.time()
            self.child = None
            self.pending = False
        elif self.duration >= self.timeout:
            self.up = False
            self.kind = "timeout"
            self.pending = False
            try:
                os.killpg(self.child.pid, signal.SIGKILL)
            except OSError:
                # ESRCH, or EPERM on macOS when the group is only a zombie.
                pass
            # No wait(), communicate(), or Popen context manager here.

    def status(self):
        return dict(path=self.path, up=self.up, last_success=self.last_success,
                    kind=self.kind, last_response=self.last_response,
                    observed_since=self.created,
                    duration=self.duration)


def sweep(probes):
    for probe in probes:
        probe.start()
    while any(probe.pending for probe in probes):
        for probe in probes:
            probe.poll()
        time.sleep(0.01)


def escape_label_value(value):
    # The exposition format escapes only backslash, double quote and newline.
    return str(value).replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def metric_labels(**labels):
    return ",".join(f'{key}="{escape_label_value(value)}"' for key, value in labels.items())
